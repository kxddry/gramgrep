mod delivery;
mod endpoint;
mod store;
use crate::{App, Config, Output};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::collections::HashSet;

struct Rule {
    view: Value,
    url: String,
    secret: String,
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn allowed(cfg: &Config, v: &Value) -> bool {
    v["chat_id"]
        .as_i64()
        .is_none_or(|id| cfg.allows(id, v["topic_id"].as_i64().and_then(|i| i.try_into().ok())))
}
fn account_matches(v: &Value, label: &str) -> bool {
    label == "*" || v["account"] == "*" || v["account"] == label
}
pub(crate) fn watched(app: &App, label: &str) -> Result<HashSet<i64>> {
    if !app.enabled("watch") {
        return Ok(HashSet::new());
    }
    Ok(
        store::list(&store::open(&app.config.data_dir)?, false, None)?
            .into_iter()
            .filter(|r| account_matches(&r.view, label) && allowed(&app.config, &r.view))
            .filter_map(|r| r.view["chat_id"].as_i64())
            .collect(),
    )
}
fn pattern(s: &str) -> Result<Regex> {
    ensure!(
        s.chars().count() <= 200,
        "INVALID_ARGUMENT: contains exceeds 200 characters"
    );
    let source = if let Some(inner) = s.strip_prefix('/').and_then(|x| x.strip_suffix('/')) {
        ensure!(!inner.is_empty(), "INVALID_REGEX: empty expression");
        // Reject repeated groups containing a repetition. The regex engine also bounds execution.
        let mut stack = vec![false];
        let mut escaped = false;
        let mut class = false;
        let mut repeated = false;
        for ch in inner.chars() {
            if escaped {
                escaped = false;
                repeated = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if class {
                class = ch != ']';
                continue;
            }
            match ch {
                '[' => {
                    class = true;
                    repeated = false
                }
                '(' => {
                    stack.push(false);
                    repeated = false
                }
                ')' if stack.len() > 1 => {
                    repeated = stack.pop().unwrap();
                    *stack.last_mut().unwrap() |= repeated
                }
                '+' | '*' | '{' => {
                    ensure!(!repeated, "INVALID_REGEX: nested repetition");
                    *stack.last_mut().unwrap() = true;
                    repeated = false
                }
                _ => repeated = false,
            }
        }
        inner.to_owned()
    } else {
        regex::escape(s)
    };
    RegexBuilder::new(&source)
        .case_insensitive(true)
        .size_limit(1024 * 1024)
        .build()
        .map_err(|_| anyhow::anyhow!("INVALID_REGEX: invalid contains expression"))
}
fn matches(v: &Value, event: &Value) -> bool {
    account_matches(v, text(event, "account"))
        && ["chat_id", "topic_id", "sender_id"]
            .iter()
            .all(|k| v[*k].is_null() || v[*k] == event[*k])
        && v["kinds"]
            .as_array()
            .is_some_and(|ks| ks.contains(&event["kind"]))
        && match text(v, "direction") {
            "incoming" => event["out"] != true,
            "outgoing" => event["out"] == true,
            "all" => true,
            _ => false,
        }
        && (text(v, "contains").is_empty()
            || pattern(text(v, "contains")).is_ok_and(|re| re.is_match(text(event, "text"))))
}
async fn peer(app: &App, label: &str, v: &Value) -> Result<Option<i64>> {
    if v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(None);
    }
    if let Some(id) = v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()) {
        ensure!(id != 0, "INVALID_ARGUMENT: invalid peer");
        return Ok(Some(id));
    }
    let account = app.account(if label == "*" {
        &app.config.default_account
    } else {
        label
    })?;
    Ok(Some(
        crate::session::resolve(app, account, v)
            .await?
            .id
            .bot_api_dialog_id()
            .context("INVALID_ARGUMENT: invalid peer")?,
    ))
}
fn maximum(cfg: &Config) -> usize {
    cfg.number("TG_WEBHOOK_MAX_WATCHES", 50)
}
async fn create(app: &App, a: &Value, label: &str) -> Result<Output> {
    let cfg = &app.config;
    let direction = a["direction"]
        .as_str()
        .unwrap_or("incoming")
        .trim()
        .to_lowercase();
    ensure!(
        matches!(direction.as_str(), "incoming" | "outgoing" | "all"),
        "INVALID_ARGUMENT: invalid direction"
    );
    let kinds = if a["kinds"].is_null() {
        json!(["new"])
    } else {
        a["kinds"].clone()
    };
    ensure!(
        kinds.as_array().is_some_and(|ks| !ks.is_empty()
            && ks
                .iter()
                .all(|k| matches!(k.as_str(), Some("new" | "edit" | "delete" | "reaction")))),
        "INVALID_ARGUMENT: invalid kinds"
    );
    let contains = text(a, "contains").trim();
    pattern(contains)?;
    let topic = if a["topic_id"].is_null() {
        None
    } else {
        Some(
            a["topic_id"]
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .filter(|n| *n > 0)
                .context("INVALID_ARGUMENT: invalid topic")?,
        )
    };
    let expires = if a["ttl_sec"].is_null() {
        None
    } else {
        Some(
            a["ttl_sec"]
                .as_i64()
                .filter(|n| *n > 0)
                .and_then(chrono::TimeDelta::try_seconds)
                .and_then(|d| Utc::now().checked_add_signed(d))
                .context("INVALID_ARGUMENT: invalid ttl_sec")?
                .to_rfc3339(),
        )
    };
    let chat = peer(app, label, &a["chat"]).await?;
    if let Some(id) = chat {
        cfg.require(id, topic)?
    }
    let sender = peer(app, label, &a["sender"]).await?;
    let url = text(a, "webhook_url");
    app.charge(label, "write", chat)?;
    app.audit("watch", label, chat.unwrap_or_default(), "create")?;
    let result: Result<Output> = async {
        endpoint::client(cfg, url).await?;
        let id = hex::encode(rand::random::<[u8; 6]>());
        let name: String = text(a, "name")
            .chars()
            .filter(|c| {
                !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
            .take(120)
            .collect();
        let view = json!({
            "id":id, "name":name, "account":label,
            "chat_id":chat, "topic_id":topic, "sender_id":sender,
            "direction":direction, "kinds":kinds, "contains":contains,
            "settle_sec":a["settle_sec"].as_f64().unwrap_or(8.).clamp(0.,120.),
            "one_shot":a["one_shot"].as_bool().unwrap_or(true),
            "expires_at":expires, "created_at":Utc::now().to_rfc3339()
        });
        let r = Rule {
            view,
            url: url.into(),
            secret: text(a, "secret").into(),
        };
        let mut db = store::open(&cfg.data_dir)?;
        store::insert(&mut db, &r, maximum(cfg))?;
        let view = store::list(&db, true, Some(&id))?
            .pop()
            .context("WATCH_NOT_FOUND: watch removed")?
            .view;
        let user = if label == "*" { "<account>" } else { label };
        let cid = chat
            .map(|id| id.to_string())
            .unwrap_or_else(|| "<chat_id>".into());
        Ok(Output::new(
            json!({"watch":view,"coalesce_key_template":format!("tg:{id}:{user}:{cid}")}),
        ))
    }
    .await;
    app.audit(
        "watch",
        label,
        chat.unwrap_or_default(),
        if result.is_ok() {
            "create_ok"
        } else {
            "create_failed"
        },
    )?;
    result
}
pub async fn run(app: &App, args: &Value) -> Result<Output> {
    ensure!(app.enabled("watch"), "WEBHOOKS_DISABLED: watch disabled");
    let cfg = &app.config;
    let account = text(args, "account").trim().to_ascii_lowercase();
    let label = match account.as_str() {
        "" | "*" | "all" => "*",
        s if cfg.labels.iter().any(|label| label == s) => s,
        _ => bail!("UNKNOWN_ACCOUNT: unknown label"),
    };
    match args["action"].as_str().unwrap_or("list") {
        "list" => {
            let rows = store::list(
                &store::open(&cfg.data_dir)?,
                args["include_disabled"] == true,
                None,
            )?;
            let views: Vec<_> = rows
                .into_iter()
                .map(|r| r.view)
                .filter(|v| account_matches(v, label) && allowed(cfg, v))
                .collect();
            Ok(Output::new(json!({"watches":views,"allowed_hosts":endpoint::hosts(cfg),"allow_http_loopback":cfg.flag("TG_WEBHOOK_ALLOW_HTTP_LOOPBACK",true),"max_watches":maximum(cfg)})).with_meta(json!({"returned":views.len(),"account":if label=="*"{"all"}else{label}})))
        }
        "create" => create(app, args, label).await,
        act @ ("test" | "delete") => {
            let id = text(args, "watch_id").trim();
            ensure!(!id.is_empty(), "INVALID_ARGUMENT: missing watch_id");
            let r = store::list(&store::open(&cfg.data_dir)?, true, Some(id))?
                .pop()
                .filter(|r| label == "*" || r.view["account"] == label)
                .context("WATCH_NOT_FOUND: unknown watch")?;
            ensure!(allowed(cfg, &r.view), "ACCESS_DENIED: watch outside scope");
            let account = text(&r.view, "account");
            let chat = r.view["chat_id"].as_i64();
            app.charge(account, "write", chat)?;
            if act == "test" {
                return delivery::send(app, &r, &[]).await.map(Output::new);
            }
            app.audit("watch", account, chat.unwrap_or_default(), "delete")?;
            let deleted = store::open(&cfg.data_dir)
                .and_then(|db| Ok(db.execute("DELETE FROM watches WHERE id=?", [id])?));
            app.audit(
                "watch",
                account,
                chat.unwrap_or_default(),
                if matches!(deleted, Ok(1)) {
                    "delete_ok"
                } else {
                    "delete_failed"
                },
            )?;
            ensure!(deleted? == 1, "WATCH_NOT_FOUND: unknown watch");
            Ok(Output::new(json!({"deleted":true,"watch_id":id})))
        }
        _ => bail!("INVALID_ARGUMENT: unsupported watch action"),
    }
}
pub use delivery::dispatch;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selectors() {
        let rule = json!({"account":"*","chat_id":3,"topic_id":5,"sender_id":8,"direction":"incoming","kinds":["edit"],"contains":"/hello [0-9]+/"});
        let mut event = json!({"account":"a","kind":"edit","chat_id":3,"topic_id":5,"sender_id":8,"out":false,"text":"Hello 42"});
        assert!(matches(&rule, &event));
        for key in ["topic_id", "sender_id", "kind", "text", "chat_id"] {
            let mut other = event.clone();
            other[key] = Value::Null;
            assert!(!matches(&rule, &other));
        }
        event["out"] = json!(true);
        assert!(!matches(&rule, &event));
        assert!(pattern("/(a+)+/").is_err());
        assert!(pattern("//").is_err());
    }
    #[tokio::test]
    async fn lifecycle() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = Config::from_values(
            [("TELEGRAM_EXPOSED_TOOLS".into(), "watch".into())].into(),
            &dir.path().join(".env"),
        )?;
        let app = App::start(cfg, true).await?;
        let input = json!({"action":"create","chat":42,"webhook_url":"http://127.0.0.1:8080/private","secret":"sensitive"});
        let view = run(&app, &input).await?.data;
        let id = text(&view["watch"], "id");
        assert!(!id.is_empty());
        assert!(!view.to_string().contains("private"));
        assert!(!view.to_string().contains("sensitive"));
        assert!(watched(&app, "default")?.contains(&42));
        let list = run(&app, &json!({"account":"default"})).await?;
        assert_eq!(list.data["watches"][0], view["watch"]);
        let db = store::open(&app.config.data_dir)?;
        store::fired(&db, id, Some("HTTP 500"))?;
        assert_eq!(store::list(&db, false, None)?.len(), 1);
        store::fired(&db, id, None)?;
        assert!(store::list(&db, false, None)?.is_empty());
        assert_eq!(store::list(&db, true, None)?[0].view["fired_count"], 1);
        run(&app, &json!({"action":"delete","watch_id":id})).await?;
        assert!(store::list(&db, true, None)?.is_empty());
        Ok(())
    }
}
