use super::{Rule, allowed, endpoint, matches, store, text};
use crate::App;
use anyhow::{Context, Result, ensure};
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
    sync::broadcast::error::RecvError,
    time::{Instant, sleep},
};

fn payload(r: &Rule, events: &[Arc<Value>]) -> Value {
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
            "reaction" => s.push_str(&format!(":r:{}", last["seq"])),
            kind => s.push_str(&format!(":{kind}:{}", last["seq"])),
        }
        s
    };
    let messages: Vec<_> = events
        .iter()
        .map(|ev| {
            let mut m = json!({});
            for k in [
                "kind",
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
pub(super) async fn send(app: &App, r: &Rule, events: &[Arc<Value>]) -> Result<Value> {
    let data = payload(r, events);
    let id = text(&data, "watch_id");
    let account = text(&data, "account");
    let chat = data["chat_id"].as_i64().unwrap_or_default();
    let test = events.is_empty();
    let action = if test { "test" } else { "fire" };
    let body = serde_json::to_vec(&data)?;
    let mut status = None;
    let mut attempts = 0;
    let mut error = None;
    for delay in [0, 1, 3] {
        if delay > 0 {
            sleep(Duration::from_secs(delay)).await
        }
        ensure!(app.enabled("watch"), "WEBHOOKS_DISABLED: disabled");
        app.audit("watch", account, chat, action)?;
        let Ok((client, url)) = endpoint::client(&app.config, &r.url).await else {
            error = Some("WEBHOOK_SSRF_BLOCKED: destination unavailable".to_string());
            break;
        };
        let current = store::list(&store::open(&app.config.data_dir)?, test, Some(id))?
            .pop()
            .context("WATCH_NOT_FOUND: watch expired or removed")?;
        ensure!(
            current.url == r.url
                && current.secret == r.secret
                && allowed(&app.config, &current.view),
            "ACCESS_DENIED: watch changed"
        );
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
    let outcome = match (test, error.is_none()) {
        (true, true) => "test_ok",
        (true, false) => "test_failed",
        (false, true) => "fire_ok",
        (false, false) => "fire_failed",
    };
    app.audit("watch", account, chat, outcome)?;
    Ok(
        json!({"watch_id":id,"event":data["event"],"delivered":error.is_none(),"status_code":status,"attempts":attempts,"webhook_url_redacted":r.view["webhook_url_redacted"],"error":error}),
    )
}

const MAX_EVENTS: usize = 200;
const MAX_PENDING: usize = 2048;
const CONCURRENCY: usize = 8;
struct Burst {
    first: Instant,
    due: Instant,
    events: Vec<Arc<Value>>,
}
async fn deliver(app: &App, id: String, events: Vec<Arc<Value>>) -> String {
    let result: Result<()> = async {
        let Some(rule) = store::list(&store::open(&app.config.data_dir)?, false, Some(&id))?.pop()
        else {
            return Ok(());
        };
        if allowed(&app.config, &rule.view)
            && events
                .iter()
                .all(|e| allowed(&app.config, e) && matches(&rule.view, e))
        {
            send(app, &rule, &events).await?;
        }
        Ok(())
    }
    .await;
    if result.is_err() {
        tracing::warn!("watch delivery cancelled or unavailable")
    }
    id
}
type Queue = HashMap<(String, String, i64, u64), Burst>;
fn enqueue(
    app: &App,
    db: &rusqlite::Connection,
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
    let Ok(rules) = store::list(db, false, None) else {
        tracing::warn!("watch store unavailable");
        return;
    };
    let now = Instant::now();
    for r in rules {
        let v = &r.view;
        if !allowed(&app.config, v) || !matches(v, &e) {
            continue;
        }
        let settle =
            Duration::from_secs_f64(v["settle_sec"].as_f64().unwrap_or(8.).clamp(0., 120.));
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
        let burst = pending.entry(key.clone()).or_insert_with(|| Burst {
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

pub async fn dispatch(app: App) {
    if !app.enabled("watch") {
        return;
    }
    let mut rx = app.events.subscribe();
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
                Ok(event) => enqueue(&app, &db, Arc::new(event), &mut pending, &mut serial),
                Err(RecvError::Closed) => break,
                Err(RecvError::Lagged(n)) => tracing::warn!(n, "watch events lost"),
            }
        }
        // Serialize deliveries per watch so one-shot rules cannot race across chats.
        while tasks.len() < CONCURRENCY {
            let Some(key) = pending
                .iter()
                .filter(|(k, b)| !busy.contains(&k.0) && b.due <= Instant::now())
                .min_by_key(|(_, b)| b.due)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            let burst = pending.remove(&key).unwrap();
            busy.insert(key.0.clone());
            tasks.push(deliver(&app, key.0, burst.events));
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
        let body = payload(&rule, &[e]);
        assert_eq!(body["replay_key"], "tg:w:a:3:4:r:7");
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
        let mut pending = Queue::new();
        let mut serial = 0;
        for (account, topic) in [("a", 7), ("a", 8), ("b", 7), ("a", 7)] {
            let event = Arc::new(
                json!({"account":account,"chat_id":42,"kind":"new","topic_id":topic,"out":false}),
            );
            enqueue(&app, &db, event, &mut pending, &mut serial);
        }
        assert_eq!(pending.len(), 2);
        let burst = &pending[&("w".into(), "a".into(), 42, 0)];
        assert_eq!(burst.events.len(), 2);
        assert!(burst.due >= burst.first + Duration::from_secs(8));
        Ok(())
    }
}
