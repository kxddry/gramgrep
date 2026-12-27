use crate::{App, Output};
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::LazyLock,
    time::{Duration, Instant},
};

const MAX_ITEMS: usize = 15;
const MAX_IMAGES: usize = 2;
const MAX_EXPANSION: usize = 4 * 1024 * 1024;
// Space for the enclosing response and timing metadata added by App::call.
const RESERVE: usize = 256;
const PATH: &str = r"[A-Za-z0-9_]{1,64}(?:\.[A-Za-z0-9_-]+|\[-?[0-9]+\])*";
static EXACT: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"^\$({PATH})$")).unwrap());
static INLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\{{\$({PATH})\}}|\$\{{({PATH})\}}")).unwrap());
static PRICE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\$[0-9]+(?:\.[0-9]+)?$").unwrap());

fn lookup<'a>(env: &'a Value, path: &str) -> Result<Option<&'a Value>> {
    let mut parts = path.split(['.', '[', ']']).filter(|p| !p.is_empty());
    let mut v = env
        .get(parts.next().unwrap_or_default())
        .context("BATCH_REF_ERROR: unknown reference")?;
    for part in parts {
        let next = if let Some(a) = v.as_array() {
            part.parse::<isize>()
                .ok()
                .and_then(|i| {
                    if i < 0 {
                        a.len().checked_add_signed(i)
                    } else {
                        Some(i as usize)
                    }
                })
                .and_then(|i| a.get(i))
        } else {
            v.get(part)
        };
        let Some(value) = next else { return Ok(None) };
        v = value;
    }
    Ok(Some(v))
}
fn resolve(v: &mut Value, env: &Value, budget: &mut usize) -> Result<()> {
    match v {
        Value::Array(a) => {
            for x in a {
                resolve(x, env, budget)?
            }
        }
        Value::Object(o) => {
            for x in o.values_mut() {
                resolve(x, env, budget)?
            }
        }
        Value::String(s) => {
            if EXACT.is_match(s) {
                if PRICE.is_match(s) && env.get(s[1..].split('.').next().unwrap()).is_none() {
                    return Ok(());
                }
                let x = lookup(env, &s[1..])?.unwrap_or(&Value::Null);
                *budget = budget
                    .checked_sub(serde_json::to_vec(x)?.len())
                    .context("INVALID_ARGUMENT: oversized reference")?;
                *v = x.clone();
            } else {
                let mut out = String::new();
                let mut pos = 0;
                for cap in INLINE.captures_iter(s) {
                    let m = cap.get(0).unwrap();
                    out.push_str(&s[pos..m.start()]);
                    let x = lookup(env, cap.get(1).or(cap.get(2)).unwrap().as_str())?
                        .unwrap_or(&Value::Null);
                    match x {
                        Value::Null => (),
                        Value::String(t) => out.push_str(t),
                        Value::Number(_) | Value::Bool(_) => out.push_str(&x.to_string()),
                        _ => bail!("BATCH_REF_ERROR: expected scalar"),
                    }
                    ensure!(out.len() <= *budget, "INVALID_ARGUMENT: oversized template");
                    pos = m.end();
                }
                if pos > 0 {
                    out.push_str(&s[pos..]);
                    *budget = budget
                        .checked_sub(out.len())
                        .context("INVALID_ARGUMENT: oversized template")?;
                    *s = out
                }
            }
        }
        _ => (),
    }
    Ok(())
}

fn field<'a>(row: &'a Value, k: &str) -> Option<&'a Value> {
    row.get(k)
        .or_else(|| k.split('.').try_fold(row, |v, p| v.get(p)))
}
fn matches(row: &Value, filter: &Value) -> bool {
    filter.as_object().is_none_or(|fields| {
        fields.iter().all(|(k, cond)| {
            let found = field(row, k);
            let x = found.unwrap_or(&Value::Null);
            let Some(ops) = cond.as_object() else {
                return x == cond;
            };
            ops.iter().all(|(op, y)| match op.as_str() {
                "exists" => y == &Value::Bool(!x.is_null()),
                "ne" => found.is_none() || x != y,
                "in" => found.is_some() && y.as_array().is_some_and(|a| a.contains(x)),
                "contains" => match x {
                    Value::String(s) => s.to_lowercase().contains(
                        &y.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| y.to_string())
                            .to_lowercase(),
                    ),
                    Value::Array(a) => a.contains(y),
                    _ => false,
                },
                _ => {
                    let cmp = if let (Some(a), Some(b)) = (x.as_i64(), y.as_i64()) {
                        Some(a.cmp(&b))
                    } else if let (Some(a), Some(b)) = (x.as_f64(), y.as_f64()) {
                        a.partial_cmp(&b)
                    } else {
                        x.as_str().zip(y.as_str()).map(|(a, b)| a.cmp(b))
                    };
                    cmp.is_some_and(|c| match op.as_str() {
                        "gt" => c.is_gt(),
                        "gte" => c.is_ge(),
                        "lt" => c.is_lt(),
                        "lte" => c.is_le(),
                        _ => false,
                    })
                }
            })
        })
    })
}
fn primary(v: &Value) -> Option<&'static str> {
    [
        "messages", "chats", "results", "drafts", "contacts", "aliases", "photos", "stories",
        "rows",
    ]
    .into_iter()
    .find(|k| v[*k].is_array())
}
fn project(row: &mut Value, fields: &[&str]) {
    if fields.is_empty() || !row.is_object() {
        return;
    }
    let mut out = json!({});
    for k in fields {
        if let Some(v) = field(row, k) {
            out[*k] = v.clone()
        }
    }
    if nonempty(&row["errors"]) {
        out["errors"] = row["errors"].take()
    }
    *row = out;
}
fn nonempty(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Bool(b) => *b,
        _ => true,
    }
}
fn process(mut data: Value, meta: &Value, filter: &Value, fields: &[&str], each: bool) -> Value {
    let key = primary(&data);
    let wrapper = key.is_some() && fields.iter().all(|k| data.get(*k).is_some());
    let list = if let Some(k) = key {
        data[k].as_array_mut()
    } else {
        data.as_array_mut()
    };
    if let Some(rows) = list {
        if filter.is_object() && rows.iter().all(Value::is_object) {
            rows.retain(|r| matches(r, filter))
        }
        if !wrapper {
            for row in rows {
                project(row, fields)
            }
        }
    }
    if wrapper || key.is_none() {
        project(&mut data, fields)
    }
    if data.is_object() {
        for k in [
            "account_errors",
            "account_retry_after_sec",
            "skipped_accounts",
        ] {
            if nonempty(&meta[k]) {
                data[k] = meta[k].clone()
            }
        }
        if nonempty(&meta["account_errors"]) && !meta["retry_after_sec"].is_null() {
            data["retry_after_sec"] = meta["retry_after_sec"].clone()
        }
        if each
            && data.get("account").is_none()
            && meta["account"].is_string()
            && (fields.is_empty() || primary(&data).is_some())
        {
            data["account"] = meta["account"].clone()
        }
    }
    data
}

fn guard(tool: &str, args: &mut Value, preflight: bool) -> Result<()> {
    match tool {
        "sql" | "chats" | "messages" | "search" | "people" => (),
        "health" => ensure!(
            args.as_object().is_some_and(|o| o.is_empty()),
            "INVALID_ARGUMENT: batch health takes no arguments"
        ),
        "media" | "draft" => {
            if let Some(fields) = args.as_object() {
                ensure!(
                    fields.keys().all(|k| match tool {
                        "draft" => matches!(k.as_str(), "chat" | "account" | "action"),
                        _ => matches!(
                            k.as_str(),
                            "chat"
                                | "msg_id"
                                | "action"
                                | "account"
                                | "msg_ids"
                                | "story_id"
                                | "story_ids"
                                | "profile_photo_index"
                                | "targets"
                                | "from_date"
                                | "to_date"
                                | "topic_id"
                                | "limit"
                                | "cursor"
                        ),
                    }),
                    "INVALID_ARGUMENT: unsupported batch argument"
                );
            }
            let default = if tool == "media" { "info" } else { "list" };
            let a = args
                .get("action")
                .map_or(Some(default), Value::as_str)
                .context("BATCH_TOOL_FORBIDDEN: invalid action")?;
            if preflight && (EXACT.is_match(a) || INLINE.is_match(a)) {
                return Ok(());
            }
            let a = a.trim().to_ascii_lowercase();
            ensure!(
                matches!(
                    (tool, a.as_str()),
                    ("media", "info" | "sheet" | "transcribe") | ("draft", "list")
                ),
                "BATCH_TOOL_FORBIDDEN: write action"
            );
            args["action"] = json!(a);
        }
        _ => bail!("BATCH_TOOL_FORBIDDEN: ineligible tool"),
    }
    Ok(())
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    id: String,
    tool: String,
    args: Option<Value>,
    for_each: Option<String>,
    limit: Option<i64>,
    #[serde(default, rename = "where")]
    filter: Value,
    select: Option<Vec<String>>,
    continue_on_error: Option<bool>,
}
impl Step {
    fn validate(&mut self, app: &App) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.id.len())
                && self
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !matches!(self.id.as_str(), "item" | "index"),
            "INVALID_ARGUMENT: invalid step id"
        );
        if !app.enabled(&self.tool)
            && let Some(tool) = self.tool.strip_prefix(&app.config.prefix)
        {
            self.tool = tool.to_owned();
        }
        ensure!(
            app.enabled(&self.tool),
            "BATCH_TOOL_FORBIDDEN: tool disabled"
        );
        let args = self.args.get_or_insert_with(|| json!({}));
        ensure!(args.is_object(), "INVALID_ARGUMENT: expected args object");
        guard(&self.tool, args, true)?;
        ensure!(
            self.for_each.as_ref().is_none_or(|s| EXACT.is_match(s))
                && self
                    .select
                    .as_ref()
                    .is_none_or(|s| s.iter().all(|k| !k.trim().is_empty())),
            "INVALID_ARGUMENT: invalid for_each or select"
        );
        if !self.filter.is_null() {
            for (k, c) in self
                .filter
                .as_object()
                .context("INVALID_ARGUMENT: expected where object")?
            {
                ensure!(!k.trim().is_empty(), "INVALID_ARGUMENT: empty field");
                if let Some(ops) = c.as_object() {
                    ensure!(
                        !ops.is_empty()
                            && ops.iter().all(|(k, v)| match k.as_str() {
                                "exists" => v.is_boolean(),
                                "in" => v.is_array(),
                                "gt" | "gte" | "lt" | "lte" | "ne" | "contains" => true,
                                _ => false,
                            }),
                        "INVALID_ARGUMENT: invalid where operator"
                    );
                }
            }
        }
        Ok(())
    }
}
fn shorten(v: &mut Value, limit: usize) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|v| shorten(v, limit)),
        Value::Object(o) => o.values_mut().for_each(|v| shorten(v, limit)),
        Value::String(s) if s.len() > limit => {
            s.truncate(s.floor_char_boundary(limit));
            s.push_str("…[truncated]");
        }
        _ => (),
    }
}
fn trim(data: &mut Value, order: &[&str], meta: &mut Value, max: usize) -> Result<()> {
    let mut limits = [512, 160, 48].into_iter();
    while serde_json::to_vec(data)?.len() + serde_json::to_vec(meta)?.len() + RESERVE > max {
        meta["truncated"] = json!(true);
        meta["trimmed_for_max_bytes"] = json!(true);
        let mut changed = false;
        for id in order.iter().rev() {
            let Some(v) = data["results"].get_mut(*id) else {
                continue;
            };
            let rows = if let Some(k) = primary(v) {
                v[k].as_array_mut()
            } else {
                v.as_array_mut()
            };
            if let Some(a) = rows.filter(|a| !a.is_empty()) {
                let nested = a
                    .last_mut()
                    .and_then(|v| v.get_mut(primary(v)?))
                    .and_then(Value::as_array_mut);
                let list = if let Some(inner) = nested.filter(|v| v.len() > 1) {
                    inner
                } else {
                    a
                };
                list.truncate(list.len() - 1.max(list.len() / 4));
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }
        if let Some(limit) = limits.next() {
            shorten(data, limit);
            continue;
        }
        if let Some(id) = order
            .iter()
            .rev()
            .find(|id| data["results"].get(**id).is_some())
        {
            data["results"].as_object_mut().unwrap().remove(*id);
        } else if data["errors"].as_array_mut().unwrap().pop().is_none() {
            bail!("BATCH_LIMIT: response too large")
        }
    }
    Ok(())
}
pub async fn run(app: &App, args: &Value) -> Result<Output> {
    let mut steps: Vec<Step> = serde_json::from_value(args["steps"].clone())
        .map_err(|_| anyhow::anyhow!("INVALID_ARGUMENT: invalid batch steps"))?;
    ensure!(
        (1..=8).contains(&steps.len()),
        "INVALID_ARGUMENT: expected 1-8 steps"
    );
    let mut ids = HashSet::new();
    for s in &mut steps {
        s.validate(app)?;
        ensure!(ids.insert(s.id.clone()), "INVALID_ARGUMENT: duplicate id")
    }
    let max = args["max_bytes"]
        .as_i64()
        .unwrap_or(96000)
        .clamp(4096, 200000) as usize;
    let start = Instant::now();
    let timeout = app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55);
    let mut meta = json!({"steps_total":steps.len(),"truncated":false});
    let mut env = json!({});
    let mut errors = vec![];
    let mut images = vec![];
    let mut order = vec![];
    for s in &steps {
        let each = s.for_each.is_some();
        let mut filter = &s.filter;
        let mut items = vec![Value::Null];
        if let Some(source) = &s.for_each {
            let src = lookup(&env, &source[1..])?.context("BATCH_REF_ERROR: missing source")?;
            let rows = if src.is_null() {
                &[][..]
            } else {
                src.as_array()
                    .context("INVALID_ARGUMENT: source must be a list")?
                    .as_slice()
            };
            let pre = filter.as_object().is_some_and(|o| {
                !o.is_empty()
                    && o.keys().all(|k| {
                        rows.iter()
                            .any(|r| r.get(k.split('.').next().unwrap()).is_some())
                    })
            });
            let limit = s
                .limit
                .unwrap_or(MAX_ITEMS as i64)
                .clamp(1, MAX_ITEMS as i64) as usize;
            items = rows
                .iter()
                .filter(|r| !pre || (r.is_object() && matches(r, filter)))
                .take(limit + 1)
                .cloned()
                .collect();
            if pre {
                filter = &Value::Null
            }
            if items.len() > limit {
                items.pop();
                meta["truncated"] = json!(true)
            }
        }
        let fields: Vec<_> = s.select.iter().flatten().map(|k| k.trim()).collect();
        let mut results = vec![];
        for (i, item) in items.into_iter().enumerate() {
            if each {
                env["item"] = item;
                env["index"] = json!(i)
            }
            let mut input = s.args.clone().unwrap();
            let mut budget = MAX_EXPANSION;
            resolve(&mut input, &env, &mut budget)?;
            guard(&s.tool, &mut input, false)?;
            let call = app.call(&s.tool, input);
            let result = if timeout == 0 {
                call.await
            } else {
                let remaining = Duration::from_secs(timeout as u64).saturating_sub(start.elapsed());
                if remaining < Duration::from_secs(3) {
                    meta["stopped_reason"] = json!("timeout_budget");
                    break;
                }
                match tokio::time::timeout(remaining - Duration::from_millis(250), call).await {
                    Ok(r) => r,
                    Err(_) => {
                        meta["stopped_reason"] = json!("timeout_budget");
                        break;
                    }
                }
            };
            match result {
                Err(e) => {
                    let failure = crate::failure(&e);
                    let detail = &failure["error"];
                    let code = detail["code"].as_str().unwrap_or("SUBTOOL_ERROR");
                    let message = detail["message"].as_str().unwrap_or("Subtool failed");
                    if matches!(code, "RATE_LIMITED" | "FLOOD_WAIT")
                        || detail["retry_after_sec"].is_number()
                    {
                        if !each && order.is_empty() {
                            return Err(e);
                        }
                        meta["stopped_reason"] = json!("rate_limited");
                        if detail["retry_after_sec"].is_number() {
                            meta["retry_after_sec"] = detail["retry_after_sec"].clone()
                        }
                        break;
                    }
                    if !s.continue_on_error.unwrap_or(each)
                        || matches!(
                            code,
                            "BATCH_TOOL_FORBIDDEN" | "SQL_DISABLED_WITH_CHAT_ALLOWLIST"
                        )
                    {
                        return Err(e);
                    }
                    let mut err = json!({"step_id":s.id,"code":code,"message":message.trim()});
                    if each {
                        err["index"] = json!(i)
                    }
                    errors.push(err)
                }
                Ok(out) => {
                    results.push(process(out.data, &out.meta, filter, &fields, each));
                    for img in out.images {
                        if images.len() < MAX_IMAGES {
                            images.push(img)
                        } else {
                            meta["images_truncated"] = json!(true);
                            meta["truncated"] = json!(true)
                        }
                    }
                    if out.meta["truncated"] == true {
                        meta["truncated"] = json!(true)
                    }
                    if nonempty(&out.meta["skipped_rate_limited"]) {
                        meta["stopped_reason"] = json!("rate_limited");
                        meta["retry_after_sec"] = out.meta["retry_after_sec"].clone();
                        break;
                    }
                }
            }
        }
        let stop = !meta["stopped_reason"].is_null();
        if stop {
            meta["truncated"] = json!(true)
        }
        if each {
            env.as_object_mut().unwrap().remove("item");
            env.as_object_mut().unwrap().remove("index");
        }
        if !stop || each || !results.is_empty() {
            env[&s.id] = if each {
                Value::Array(results)
            } else {
                results.pop().unwrap_or_default()
            };
            order.push(s.id.as_str());
        }
        if stop {
            break;
        }
    }
    meta["steps_completed"] = json!(order.len());
    meta["returned"] = json!(order.len());
    if !images.is_empty() {
        meta["images_returned"] = json!(images.len())
    }
    let mut data = json!({});
    data["results"] = env;
    data["errors"] = Value::Array(errors);
    trim(&mut data, &order, &mut meta, max)?;
    Ok(Output { data, meta, images })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn references() {
        let mut v = json!(["$2.a[-1]", "{$item.id}/${index}", "$100", "$2.missing"]);
        resolve(
            &mut v,
            &json!({"2":{"a":[true]},"item":{"id":12},"index":3}),
            &mut 1024usize,
        )
        .unwrap();
        assert_eq!(v, json!([true, "12/3", "$100", null]));
    }
    #[test]
    fn projection() {
        let v = process(
            json!({"rows":[{"n":2},{"n":false}],"errors":[1]}),
            &json!({"account_errors":{"a":1}}),
            &json!({"n":{"gte":1}}),
            &["n"],
            false,
        );
        assert_eq!(
            v,
            json!({"rows":[{"n":2}],"errors":[1],"account_errors":{"a":1}})
        )
    }
    #[test]
    fn read_only() {
        for (t, a) in [
            ("draft", "save"),
            ("media", "download"),
            ("send", "list"),
            ("health", "check"),
        ] {
            assert!(guard(t, &mut json!({"action":a}), false).is_err())
        }
    }

    #[test]
    fn response_budget() {
        let mut data = json!({"results":{"a":"x".repeat(9000),"b":"x".repeat(8000)},"errors":[]});
        let mut meta = json!({});
        trim(&mut data, &["a", "b"], &mut meta, 4096).unwrap();
        assert!(data.to_string().len() < 4096);
        assert_eq!(meta["trimmed_for_max_bytes"], true);
    }

    #[tokio::test]
    async fn pipeline() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(Default::default(), &dir.path().join(".env"))?;
        let app = App::start(cfg, true).await?;
        let args = json!({"steps":[
        {"id":"1","tool":"sql","args":{"sql":"select 7 union all select 8"}},
        {"id":"next","tool":"sql","for_each":"$1.rows","args":{"sql":"select ? + ?","params":["$item[0]","$index"]}},
        {"id":"bad","tool":"sql","for_each":"$1.rows","args":{"sql":"$item[0]"}}
        ]});
        let result = app.call("batch", args).await?;
        assert_eq!(result.data["results"]["next"][1]["rows"], json!([[9]]));
        assert_eq!(result.data["errors"][1]["index"], 1);
        assert_eq!(result.meta["steps_completed"], 3);
        Ok(())
    }
}
