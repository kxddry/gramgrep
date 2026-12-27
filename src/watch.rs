mod delivery;
mod endpoint;
mod store;
use crate::{
    App, Config, Output,
    catalog::{Direction, Event, Peer, Watch, WatchAction},
    events::{event_kinds, lookup_peer, numeric_peer},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

const MAX_SETTLE_SEC: f64 = 120.0;

struct Rule {
    view: Value,
    url: String,
    secret: String,
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn allowed(cfg: &Config, v: &Value) -> bool {
    let topic = v["topic_id"]
        .as_i64()
        .and_then(|i| i32::try_from(i).ok())
        .filter(|i| *i > 0);
    (v["topic_id"].is_null() || topic.is_some())
        && (v["chat_id"].is_null()
            || v["chat_id"]
                .as_i64()
                .is_some_and(|id| cfg.allows(id, topic)))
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

struct Matcher {
    direction: Direction,
    kinds: Vec<Event>,
    contains: Option<Regex>,
}

impl Matcher {
    // Stored rules can outlive the version that validated the request.
    // Compile the entire filter once on reload or skip the rule.
    fn compile(row: &Value) -> Result<Self> {
        let direction = Direction::deserialize(&row["direction"])?;
        let kinds = Vec::<Event>::deserialize(&row["kinds"])?;
        ensure!(!kinds.is_empty(), "invalid watch kinds");
        let filter = row["contains"].as_str().context("invalid watch filter")?;
        let contains = (!filter.is_empty()).then(|| pattern(filter)).transpose()?;
        Ok(Self {
            direction,
            kinds,
            contains,
        })
    }

    fn matches(&self, row: &Value, event: &Value) -> bool {
        let account = text(event, "account");
        !matches!(account, "" | "*" | "all")
            && account_matches(row, account)
            && ["chat_id", "topic_id", "sender_id"]
                .iter()
                .all(|k| row[*k].is_null() || row[*k] == event[*k])
            && self.kinds.iter().any(|kind| event["kind"] == kind.as_str())
            && match self.direction {
                Direction::Incoming => event["out"] == false,
                Direction::Outgoing => event["out"] == true,
                Direction::All => true,
            }
            && self
                .contains
                .as_ref()
                .is_none_or(|re| event["text"].as_str().is_some_and(|s| re.is_match(s)))
    }
}

async fn peer(app: &App, label: &str, selector: Option<&Peer>) -> Result<Option<i64>> {
    let Some(selector) = selector else {
        return Ok(None);
    };
    if let Some(id) = numeric_peer(selector)? {
        return Ok(Some(id));
    }
    let account = if label == "*" {
        &app.config.default_account
    } else {
        label
    };
    lookup_peer(app, account, selector).await.map(Some)
}
fn maximum(cfg: &Config) -> usize {
    cfg.number("TG_WEBHOOK_MAX_WATCHES", 50)
}

fn action(args: &Watch) -> Result<WatchAction> {
    let action = args.action.unwrap_or(WatchAction::List);
    ensure!(
        action == WatchAction::List || args.include_disabled.is_none(),
        "INVALID_ARGUMENT: include_disabled requires list"
    );
    ensure!(
        matches!(action, WatchAction::Test | WatchAction::Delete) || args.watch_id.is_none(),
        "INVALID_ARGUMENT: watch_id requires test or delete"
    );
    if action != WatchAction::Create {
        ensure!(
            args.name.is_none()
                && args.webhook_url.is_none()
                && args.chat.is_none()
                && args.topic_id.is_none()
                && args.sender.is_none()
                && args.direction.is_none()
                && args.kinds.is_none()
                && args.contains.is_none()
                && args.settle_sec.is_none()
                && args.one_shot.is_none()
                && args.ttl_sec.is_none()
                && args.secret.is_none(),
            "INVALID_ARGUMENT: watch selectors and delivery options require create"
        );
    }
    Ok(action)
}

async fn create(app: &App, args: &Watch, label: &str) -> Result<Output> {
    let cfg = &app.config;
    let direction = args.direction.unwrap_or(Direction::Incoming);
    let kinds = event_kinds(args.kinds.as_deref())?;
    let contains = args.contains.as_deref().unwrap_or_default().trim();
    pattern(contains)?;
    let topic = args.topic_id;
    ensure!(
        topic.is_none_or(|id| id > 0),
        "INVALID_ARGUMENT: invalid topic"
    );
    ensure!(args.ttl_sec != Some(0), "INVALID_ARGUMENT: invalid ttl_sec");
    let url = args
        .webhook_url
        .as_deref()
        .filter(|url| !url.is_empty())
        .context("INVALID_WEBHOOK_URL: invalid destination")?;
    let chat = peer(app, label, args.chat.as_ref()).await?;
    if let Some(id) = chat {
        cfg.require(id, topic)?
    }
    let sender = peer(app, label, args.sender.as_ref()).await?;
    app.charge(label, "write", chat)?;
    app.audit("watch", label, chat.unwrap_or_default(), "create")?;
    endpoint::client(cfg, url).await?;
    let now = Utc::now();
    let expires = args
        .ttl_sec
        .map(|ttl| (now + chrono::TimeDelta::seconds(i64::from(ttl))).to_rfc3339());
    let id = hex::encode(rand::random::<[u8; 6]>());
    let secret = args.secret.as_deref().unwrap_or_default();
    let name: String = args
        .name
        .as_deref()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(120)
        .collect();
    let view = json!({
        "id":id, "name":name, "account":label,
        "chat_id":chat, "topic_id":topic, "sender_id":sender,
        "direction":direction.as_str(), "kinds":kinds, "contains":contains,
        "settle_sec":args.settle_sec.unwrap_or(8.).clamp(0., MAX_SETTLE_SEC),
        "one_shot":args.one_shot.unwrap_or(true),
        "expires_at":expires, "created_at":now.to_rfc3339(),
        "enabled":true, "fired_count":0, "last_fired_at":null,"last_error":null,
        "webhook_url_redacted":endpoint::redact(url), "has_secret":!secret.is_empty()
    });
    let r = Rule {
        view,
        url: url.into(),
        secret: secret.into(),
    };
    let mut db = store::open(&cfg.data_dir)?;
    store::insert(&mut db, &r, maximum(cfg))?;
    let user = if label == "*" { "<account>" } else { label };
    let cid = chat
        .map(|id| id.to_string())
        .unwrap_or_else(|| "<chat_id>".into());
    Ok(Output::new(
        json!({"watch":r.view,"coalesce_key_template":format!("tg:{id}:{user}:{cid}")}),
    ))
}
pub(crate) async fn run(app: &App, args: &Watch) -> Result<Output> {
    ensure!(app.enabled("watch"), "WEBHOOKS_DISABLED: watch disabled");
    let cfg = &app.config;
    let account = args
        .account
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());
    let label = match account.as_deref() {
        None | Some("*" | "all") => "*",
        Some(s) if cfg.labels.iter().any(|label| label == s) => s,
        _ => bail!("UNKNOWN_ACCOUNT: unknown label"),
    };
    match action(args)? {
        WatchAction::List => {
            let rows = store::list(
                &store::open(&cfg.data_dir)?,
                args.include_disabled.unwrap_or(false),
                None,
            )?;
            let views: Vec<_> = rows
                .into_iter()
                .map(|r| r.view)
                .filter(|v| account_matches(v, label) && allowed(cfg, v))
                .collect();
            Ok(Output::new(json!({
                "watches":views,
                "allowed_hosts":endpoint::hosts(cfg),
                "allow_http_loopback":cfg.flag("TG_WEBHOOK_ALLOW_HTTP_LOOPBACK",true),
                "max_watches":maximum(cfg)
            }))
            .with_meta(json!({
                "returned":views.len(),
                "account":if label=="*"{"all"}else{label}
            })))
        }
        WatchAction::Create => create(app, args, label).await,
        action @ (WatchAction::Test | WatchAction::Delete) => {
            let id = args
                .watch_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .context("INVALID_ARGUMENT: missing watch_id")?;
            let r = store::list(&store::open(&cfg.data_dir)?, true, Some(id))?
                .pop()
                .filter(|r| label == "*" || r.view["account"] == label)
                .context("WATCH_NOT_FOUND: unknown watch")?;
            ensure!(allowed(cfg, &r.view), "ACCESS_DENIED: watch outside scope");
            let account = text(&r.view, "account");
            let chat = r.view["chat_id"].as_i64();
            app.charge(account, "write", chat)?;
            if action == WatchAction::Test {
                return delivery::send(app, &r, &[]).await.map(Output::new);
            }
            app.audit("watch", account, chat.unwrap_or_default(), "delete")?;
            let deleted =
                store::open(&cfg.data_dir)?.execute("DELETE FROM watches WHERE id=?", [id])?;
            ensure!(deleted == 1, "WATCH_NOT_FOUND: unknown watch");
            Ok(Output::new(json!({"deleted":true,"watch_id":id})))
        }
    }
}
pub use delivery::dispatch;

#[cfg(test)]
mod tests;
