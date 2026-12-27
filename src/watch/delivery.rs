use super::{MAX_SETTLE_SEC, Matcher, Rule, allowed, endpoint, store, text};
use crate::App;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream::FuturesUnordered};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::broadcast::{Receiver, error::RecvError},
    time::{Instant, sleep},
};

fn payload(r: &Rule, events: &[Arc<Value>], boot_id: &str) -> Value {
    let v = &r.view;
    let id = text(v, "id");
    let last = events.last().map(Arc::as_ref).unwrap_or(v);
    let account = text(last, "account");
    let chat = last["chat_id"]
        .as_i64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "*".into());
    let key = format!("tg:{id}:{account}:{chat}");
    let replay = if events.is_empty() {
        format!("tg:{id}:test:{}", hex::encode(rand::random::<[u8; 8]>()))
    } else {
        let mut s = format!("{key}:{}", last["msg_id"]);
        match text(last, "kind") {
            "new" => (),
            "reaction" => s.push_str(&format!(":r:{boot_id}:{}", last["seq"])),
            kind => s.push_str(&format!(":{kind}:{boot_id}:{}", last["seq"])),
        }
        s
    };
    let messages: Vec<_> = events
        .iter()
        .map(|ev| {
            let mut m = json!({});
            for k in [
                "kind",
                "service",
                "msg_id",
                "date_utc",
                "sender_id",
                "sender_name",
                "sender_username",
                "out",
                "text",
                "media_type",
                "topic_id",
                "reply_to_id",
                "reactions",
                "recent_reactions",
            ] {
                if let Some(val) = ev.get(k) {
                    m[k] = val.clone()
                }
            }
            m
        })
        .collect();
    json!({"event":if events.is_empty(){"telegram.watch_test"}else{"telegram.messages"},"account":account,"chat_id":last["chat_id"],"topic_id":last["topic_id"],"chat_title":text(last,"chat_title"),"chat_username":last["chat_username"],"watch_id":id,"watch_name":v["name"],"one_shot":v["one_shot"],"messages":messages,"message_count":events.len(),"coalesce_key":key,"replay_key":replay,"sent_at":chrono::Utc::now().to_rfc3339()})
}
fn signature(secret: &str, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts arbitrary keys");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn same_rule(a: &Rule, b: &Rule) -> bool {
    a.url == b.url
        && a.secret == b.secret
        && [
            "id",
            "created_at",
            "name",
            "account",
            "chat_id",
            "topic_id",
            "sender_id",
            "direction",
            "kinds",
            "contains",
            "settle_sec",
            "one_shot",
            "expires_at",
        ]
        .iter()
        .all(|k| a.view[*k] == b.view[*k])
}

fn recheck(app: &App, rule: &Rule, test: bool) -> Result<()> {
    let id = text(&rule.view, "id");
    let current = store::list(&store::open(&app.config.data_dir)?, test, Some(id))?
        .pop()
        .context("WATCH_NOT_FOUND: watch expired or removed")?;
    ensure!(
        same_rule(&current, rule) && allowed(&app.config, &current.view),
        "ACCESS_DENIED: watch changed"
    );
    Ok(())
}

pub(super) async fn send(app: &App, r: &Rule, events: &[Arc<Value>]) -> Result<Value> {
    let data = payload(r, events, app.events.boot_id());
    let id = text(&data, "watch_id");
    let account = text(&data, "account");
    let chat = data["chat_id"].as_i64().unwrap_or_default();
    let test = events.is_empty();
    let action = if test { "test" } else { "fire" };
    let body = serde_json::to_vec(&data)?;
    recheck(app, r, test)?;
    let mut status = None;
    let mut attempts = 0;
    let mut error = None;
    for delay in [0, 1, 3] {
        if delay > 0 {
            sleep(Duration::from_secs(delay)).await
        }
        ensure!(app.enabled("watch"), "WEBHOOKS_DISABLED: disabled");
        let attempt = app.begin_audit("watch", account, chat, action)?;
        let Ok((client, url)) = endpoint::client(&app.config, &r.url).await else {
            app.audit_outcome(attempt, false);
            error = Some("WEBHOOK_SSRF_BLOCKED: destination unavailable".to_string());
            break;
        };
        // DNS and retries can take seconds. Never switch destinations or send
        // old content after a selector change, expiry or deletion.
        if let Err(e) = recheck(app, r, test) {
            app.audit_outcome(attempt, false);
            return Err(e);
        }
        let mut request = client
            .post(url)
            .header("content-type", "application/json; charset=utf-8")
            .header("X-TG-MCP-Event", text(&data, "event"))
            .header("X-TG-MCP-Watch-Id", id)
            .header("X-TG-MCP-Replay-Key", text(&data, "replay_key"));
        if !r.secret.is_empty() {
            let sig = signature(&r.secret, &body);
            request = request
                .header("X-TG-MCP-Signature", &sig)
                .header("X-Webhook-Signature", &sig)
        }
        attempts += 1;
        status = request
            .body(body.clone())
            .send()
            .await
            .ok()
            .map(|r| r.status().as_u16());
        app.audit_outcome(attempt, matches!(status, Some(200..=299)));
        match status {
            Some(200..=299) => {
                error = None;
                break;
            }
            Some(code) => {
                error = Some(format!("HTTP {code}"));
                if code != 429 && code < 500 {
                    break;
                }
            }
            None => error = Some("webhook request failed".to_string()),
        }
    }
    if !test {
        store::fired(&store::open(&app.config.data_dir)?, id, error.as_deref())?
    }
    Ok(
        json!({"watch_id":id,"event":data["event"],"delivered":error.is_none(),"status_code":status,"attempts":attempts,"webhook_url_redacted":r.view["webhook_url_redacted"],"error":error}),
    )
}

const MAX_EVENTS: usize = 200;
const MAX_PENDING: usize = 2048;
const CONCURRENCY: usize = 8;
struct Burst {
    rule: Arc<Rule>,
    first: Instant,
    due: Instant,
    events: Vec<Arc<Value>>,
}
async fn deliver(app: &App, id: String, burst: Burst) -> String {
    if send(app, &burst.rule, &burst.events).await.is_err() {
        tracing::warn!("watch delivery cancelled or unavailable")
    }
    id
}

struct Active {
    rule: Arc<Rule>,
    created: DateTime<Utc>,
    expires: Option<DateTime<Utc>>,
    settle: Duration,
    matcher: Matcher,
}

impl Active {
    fn new(rule: Rule) -> Result<Self> {
        let view = &rule.view;
        let created = text(view, "created_at").parse()?;
        let expires = match &view["expires_at"] {
            Value::Null => None,
            value => Some(value.as_str().context("invalid watch expiry")?.parse()?),
        };
        let matcher = Matcher::compile(view)?;
        let settle = view["settle_sec"]
            .as_f64()
            .filter(|seconds| (0.0..=MAX_SETTLE_SEC).contains(seconds))
            .context("invalid watch settle_sec")?;
        Ok(Self {
            rule: Arc::new(rule),
            created,
            expires,
            settle: Duration::from_secs_f64(settle),
            matcher,
        })
    }
}

// This read connection never writes. SQLite changes data_version on commits
// from other connections, so bursts need only a cheap version check per event.
#[derive(Default)]
struct Rules {
    version: Option<i64>,
    active: Vec<Active>,
}
impl Rules {
    fn load(&mut self, db: &rusqlite::Connection) -> Result<&[Active]> {
        let version = db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
        if self.version != Some(version) {
            self.active = store::list(db, false, None)?
                .into_iter()
                .filter_map(|r| {
                    Active::new(r)
                        .map_err(|_| tracing::warn!("invalid stored watch"))
                        .ok()
                })
                .collect();
            self.version = Some(version);
        }
        Ok(&self.active)
    }
}

type Queue = HashMap<(String, String, i64, u64), Burst>;
fn enqueue(
    app: &App,
    rules: &[Active],
    published: DateTime<Utc>,
    e: Arc<Value>,
    pending: &mut Queue,
    serial: &mut u64,
) {
    let Some(chat) = e["chat_id"].as_i64() else {
        return;
    };
    if !allowed(&app.config, &e) {
        return;
    }
    let now = Instant::now();
    for active in rules {
        let v = &active.rule.view;
        if published < active.created
            || active.expires.is_some_and(|at| published >= at)
            || !allowed(&app.config, v)
            || !active.matcher.matches(v, &e)
        {
            continue;
        }
        let settle = active.settle;
        let mut key = (
            text(v, "id").to_owned(),
            text(&e, "account").to_owned(),
            chat,
            0,
        );
        if settle.is_zero() {
            *serial += 1;
            key.3 = *serial
        }
        if !pending.contains_key(&key) && pending.len() >= MAX_PENDING {
            tracing::warn!("watch queue full");
            continue;
        }
        if pending
            .get(&key)
            .is_some_and(|b| !same_rule(&b.rule, &active.rule))
        {
            pending.remove(&key);
        }
        let burst = pending.entry(key.clone()).or_insert_with(|| Burst {
            rule: active.rule.clone(),
            first: now,
            due: now,
            events: vec![],
        });
        burst.events.push(e.clone());
        let cap = (settle * 3).max(settle + Duration::from_secs(30));
        burst.due = (now + settle).min(burst.first + cap);
        if burst.events.len() >= MAX_EVENTS {
            let mut full = pending.remove(&key).unwrap();
            full.due = now;
            *serial += 1;
            key.3 = *serial;
            pending.insert(key, full);
        }
    }
}

pub fn dispatch(app: App) -> impl Future<Output = ()> {
    let rx = app.events.subscribe_watches();
    listen(app, rx)
}

async fn listen(app: App, mut rx: Receiver<(DateTime<Utc>, Arc<Value>)>) {
    if !app.enabled("watch") {
        return;
    }
    let mut rules = Rules::default();
    let mut pending = Queue::new();
    let Ok(db) = store::open(&app.config.data_dir) else {
        tracing::error!("watch store unavailable");
        return;
    };
    let mut busy = HashSet::new();
    let mut tasks = FuturesUnordered::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut serial = 0u64;
    loop {
        tokio::select! {
            Some(id) = tasks.next(), if !tasks.is_empty() => { busy.remove(&id); }
            _ = tick.tick() => {}
            msg = rx.recv() => match msg {
                Ok((published,event)) => match rules.load(&db) {
                    Ok(rules) => enqueue(&app, rules, published, event, &mut pending, &mut serial),
                    Err(_) => tracing::warn!("watch store unavailable"),
                },
                Err(RecvError::Closed) => break,
                Err(RecvError::Lagged(n)) => tracing::warn!(n, "watch events lost"),
            }
        }
        // Serialize deliveries per watch so one-shot rules cannot race across chats.
        while tasks.len() < CONCURRENCY {
            let Some(key) = pending
                .iter()
                .filter(|(k, b)| !busy.contains(&k.0) && b.due <= Instant::now())
                .min_by_key(|(_, b)| (b.due, b.events[0]["seq"].as_u64()))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            let burst = pending.remove(&key).unwrap();
            busy.insert(key.0.clone());
            tasks.push(deliver(&app, key.0, burst));
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn signed_payload() {
        let rule = Rule {
            view: json!({"id":"w","account":"*"}),
            url: "http://localhost/private".into(),
            secret: "sensitive".into(),
        };
        let e = Arc::new(
            json!({"account":"a","kind":"reaction","seq":7,"msg_id":4,"chat_id":3,"reactions":[1],"internal":"never"}),
        );
        let body = payload(&rule, std::slice::from_ref(&e), "first");
        assert_eq!(body["replay_key"], "tg:w:a:3:4:r:first:7");
        assert_ne!(
            body["replay_key"],
            payload(&rule, &[e], "second")["replay_key"]
        );
        assert_eq!(body["messages"][0]["reactions"], json!([1]));
        for value in ["private", "sensitive", "never"] {
            assert!(!body.to_string().contains(value))
        }
        assert_eq!(
            signature("key", b"The quick brown fox jumps over the lazy dog"),
            "sha256=f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[tokio::test]
    async fn bursts_respect_topic_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [
                ("TELEGRAM_EXPOSED_TOOLS".into(), "watch".into()),
                ("TELEGRAM_ALLOWED_CHAT_IDS".into(), "42:7".into()),
            ]
            .into(),
            &dir.path().join(".env"),
        )?;
        let app = App::start(cfg, true).await?;
        let mut db = store::open(&app.config.data_dir)?;
        let rule = Rule {
            view: json!({"id":"w","name":"n","account":"*","direction":"incoming","kinds":["new"],"contains":"","settle_sec":8.0,"one_shot":true,"created_at":"2026-01-01T00:00:00Z"}),
            url: "https://example.org/key".into(),
            secret: String::new(),
        };
        store::insert(&mut db, &rule, 1)?;
        let mut rules = Rules::default();
        let active = rules.load(&db)?;
        let mut pending = Queue::new();
        let mut serial = 0;
        enqueue(
            &app,
            active,
            active[0].created - chrono::TimeDelta::seconds(1),
            Arc::new(json!({"account":"a","chat_id":42,"kind":"new","topic_id":7,"out":false})),
            &mut pending,
            &mut serial,
        );
        assert!(pending.is_empty());
        for (account, topic) in [("a", 7), ("a", 8), ("b", 7), ("a", 7)] {
            let event = Arc::new(
                json!({"account":account,"chat_id":42,"kind":"new","topic_id":topic,"out":false}),
            );
            enqueue(
                &app,
                active,
                active[0].created,
                event,
                &mut pending,
                &mut serial,
            );
        }
        assert_eq!(pending.len(), 2);
        let burst = &pending[&("w".into(), "a".into(), 42, 0)];
        assert_eq!(burst.events.len(), 2);
        assert!(burst.due >= burst.first + Duration::from_secs(8));
        recheck(&app, &burst.rule, false)?;
        let writer = store::open(&app.config.data_dir)?;
        writer.execute("UPDATE watches SET contains='changed'", [])?;
        assert!(recheck(&app, &burst.rule, false).is_err());
        let active = rules.load(&db)?;
        assert!(
            active[0]
                .matcher
                .contains
                .as_ref()
                .unwrap()
                .is_match("CHANGED")
        );
        writer.execute(
            "UPDATE watches SET contains='', webhook_url='https://example.org/replaced'",
            [],
        )?;
        assert!(recheck(&app, &burst.rule, false).is_err());
        writer.execute(r#"UPDATE watches SET kinds='["new","unrecognized"]'"#, [])?;
        assert!(rules.load(&db)?.is_empty());
        writer.execute(
            r#"UPDATE watches SET kinds='["new"]', direction='unknown'"#,
            [],
        )?;
        assert!(rules.load(&db)?.is_empty());
        writer.execute(
            "UPDATE watches SET direction='all', settle_sec='invalid'",
            [],
        )?;
        assert!(rules.load(&db)?.is_empty());
        writer.execute("UPDATE watches SET settle_sec=0", [])?;
        assert_eq!(rules.load(&db)?.len(), 1);
        writer.execute("DELETE FROM watches", [])?;
        assert!(rules.load(&db)?.is_empty());
        assert!(recheck(&app, &burst.rule, false).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn early_event_is_delivered_once_with_signed_redacted_payload() -> Result<()> {
        use axum::{Router, body::Bytes, http::HeaderMap, routing::post};
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [("TELEGRAM_EXPOSED_TOOLS".into(), "watch".into())].into(),
            &dir.path().join(".env"),
        )?;
        let app = App::start(cfg, true).await?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}/private-key", listener.local_addr()?);
        let (tx, mut requests) = tokio::sync::mpsc::channel(2);
        let router = Router::new().route(
            "/private-key",
            post(move |headers: HeaderMap, body: Bytes| async move {
                tx.try_send((headers, body)).unwrap();
            }),
        );
        let created = app
            .call(
                "watch",
                json!({"action":"create","chat":42,"webhook_url":url,
            "secret":"test-key","settle_sec":0,"one_shot":true}),
            )
            .await?;
        let id = text(&created.data["watch"], "id").to_owned();
        let ready = dispatch(app.clone());
        for msg in [1, 2] {
            app.events.publish(
                json!({"kind":"new","chat_id":42,"account":"default","msg_id":msg,
                "service":true,"action":{"title":"private"},
                "out":false,"text":"fixture","media":{"source_id":33,"file_reference":"private"}}),
            );
        }
        let db = store::open(&app.config.data_dir)?;
        let verify = async {
            let (headers, body) = requests.recv().await.context("missing POST")?;
            assert_eq!(headers["x-tg-mcp-signature"], signature("test-key", &body));
            let payload: Value = serde_json::from_slice(&body)?;
            assert_eq!(payload["replay_key"], format!("tg:{id}:default:42:1"));
            assert_eq!(payload["messages"][0]["text"], "fixture");
            assert_eq!(payload["messages"][0]["service"], true);
            assert!(payload["messages"][0].get("action").is_none());
            assert!(payload["messages"][0].get("media").is_none());
            assert!(!payload.to_string().contains("private"));
            while !store::list(&db, false, None)?.is_empty() {
                tokio::task::yield_now().await;
            }
            assert_eq!(store::list(&db, true, None)?[0].view["fired_count"], 1);
            assert!(requests.try_recv().is_err());
            let log = std::fs::read_to_string(app.config.data_dir.join("audit.jsonl"))?;
            for value in ["private-key", "test-key", "fixture"] {
                assert!(!log.contains(value));
            }
            let audit = log
                .lines()
                .map(serde_json::from_str::<Value>)
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(audit.len(), 4);
            assert_eq!(audit[0]["action"], "create");
            assert_eq!(audit[0]["id"], audit[1]["id"]);
            assert_eq!(audit[2]["action"], "fire");
            assert_eq!(audit[2]["id"], audit[3]["id"]);
            assert_eq!(audit[3]["ok"], true);
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            _=ready=>anyhow::bail!("dispatcher stopped"),
            _=axum::serve(listener,router)=>anyhow::bail!("test server stopped"),
            result=tokio::time::timeout(Duration::from_secs(5),verify)=>result??,
        }
        Ok(())
    }
}
