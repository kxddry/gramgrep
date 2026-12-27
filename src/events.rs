//! The broadcast channel serves live consumers. Long polls use the replay buffer
//! so that a slow or disconnected caller can resume at an exact sequence.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use grammers_client::session::types::{PeerId, PeerRef};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, broadcast},
    time::{Instant, timeout_at},
};

use crate::{
    Account, App, Output,
    catalog::{Event, Peer, Wait},
};

const CAPACITY: usize = 2000;

#[derive(Clone)]
pub struct Events(Arc<Bus>);

struct Bus {
    boot_id: String,
    ring: Mutex<VecDeque<Arc<Value>>>,
    changed: Notify,
    live: broadcast::Sender<Value>,
    watches: broadcast::Sender<(DateTime<Utc>, Arc<Value>)>,
    speech: crate::speech::State,
}

impl Default for Events {
    fn default() -> Self {
        Self::new()
    }
}

impl Events {
    pub fn new() -> Self {
        Self(Arc::new(Bus {
            boot_id: hex::encode(rand::random::<[u8; 6]>()),
            ring: Mutex::new(VecDeque::with_capacity(CAPACITY)),
            changed: Notify::new(),
            live: broadcast::Sender::new(CAPACITY),
            watches: broadcast::Sender::new(CAPACITY),
            speech: Default::default(),
        }))
    }

    pub fn boot_id(&self) -> &str {
        &self.0.boot_id
    }

    pub fn last_seq(&self) -> u64 {
        let ring = self.0.ring.lock().unwrap();
        ring.back().map_or(0, |event| seq(event))
    }

    // Delivery can lag behind watch creation. Telegram's message date is
    // unsuitable here, particularly for edits of older messages.
    pub(crate) fn subscribe_watches(&self) -> broadcast::Receiver<(DateTime<Utc>, Arc<Value>)> {
        self.0.watches.subscribe()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.0.live.subscribe()
    }

    pub(crate) fn speech(&self) -> &crate::speech::State {
        &self.0.speech
    }

    pub(crate) fn previous_reaction(&self, label: &str, chat: i64, id: i32) -> Option<Value> {
        self.0
            .ring
            .lock()
            .unwrap()
            .iter()
            .rev()
            .map(Arc::as_ref)
            .find(|row| {
                row["kind"] == "reaction"
                    && row["account"] == label
                    && row["chat_id"] == chat
                    && row["msg_id"] == id
            })
            .cloned()
    }

    pub fn publish(&self, mut event: Value) {
        let temporary = crate::speech::temporary(&event);
        if event["is_deleted"] == true && event["kind"] != "delete" {
            return;
        }
        let Some(fields) = event.as_object_mut() else {
            return;
        };
        // A message row may also contain contact details, locations, file
        // credentials and cached speech. Keep only the public event fields.
        fields.retain(|key, value| match key.as_str() {
            "account" | "kind" | "service" | "chat_id" | "chat_type" | "chat_title"
            | "chat_username" | "msg_id" | "topic_id" | "date_utc" | "sender_id"
            | "sender_name" | "sender_username" | "sender_bot" | "out" | "addressed"
            | "reply_to_id" | "text" | "media_type" | "ttl_period" => scalar(value),
            "media" => value.as_object_mut().is_some_and(|media| {
                media.retain(|k, v| {
                    matches!(
                        k.as_str(),
                        "kind" | "source_id" | "ttl_seconds" | "ttl_period"
                    ) && scalar(v)
                        && (!temporary || k != "source_id")
                });
                !media.is_empty()
            }),
            "reactions" | "recent_reactions" => value.as_array_mut().is_some_and(|rows| {
                rows.retain_mut(|row| {
                    row.as_object_mut().is_some_and(|entry| {
                        entry.retain(|k, v| {
                            matches!(
                                k.as_str(),
                                "emoji"
                                    | "count"
                                    | "chosen"
                                    | "peer_id"
                                    | "date"
                                    | "my"
                                    | "big"
                                    | "unread"
                            ) && scalar(v)
                        });
                        !entry.is_empty()
                    })
                });
                true
            }),
            _ => false,
        });
        if let Some(name) = fields.get("chat_username").and_then(Value::as_str) {
            let name = name.trim().trim_start_matches('@');
            if name.is_empty() {
                fields.remove("chat_username");
            } else {
                fields.insert("chat_username".into(), json!(name));
            }
        }
        let mut ring = self.0.ring.lock().unwrap();
        fields.insert(
            "seq".into(),
            json!(ring.back().map_or(0, |event| seq(event)) + 1),
        );
        if ring.len() == CAPACITY {
            ring.pop_front();
        }
        let published = Arc::new(event.clone());
        ring.push_back(published.clone());
        // Keep replay and broadcast in identical order across account tasks.
        let _ = self.0.live.send(event);
        let _ = self.0.watches.send((Utc::now(), published));
        drop(ring);
        self.0.changed.notify_waiters();
    }

    async fn poll(&self, filter: Filter<'_>, allowed: impl Fn(i64, Option<i32>) -> bool) -> Value {
        let mut cursor = filter.cursor;
        let deadline = Instant::now() + filter.timeout;
        let mut quiet = None;
        let mut events = Vec::new();
        let mut gap = false;
        let settled = loop {
            // Register before taking the snapshot, including the final scan on timeout.
            let changed = self.0.changed.notified();
            let count = events.len();
            {
                let ring = self.0.ring.lock().unwrap();
                if let Some(first) = ring.front() {
                    let base = seq(first) - 1;
                    gap |= cursor < base;
                    let start = cursor.saturating_sub(base).min(ring.len() as u64) as usize;
                    for event in ring.range(start..) {
                        cursor = seq(event);
                        if filter.matches(event, &allowed) {
                            let mut row = event.as_ref().clone();
                            if !filter.include_text {
                                row.as_object_mut().unwrap().remove("text");
                            }
                            events.push(row);
                            if events.len() == filter.limit {
                                break;
                            }
                        }
                    }
                }
            }
            let now = Instant::now();
            if events.len() > count {
                if filter.settle.is_zero() {
                    break true;
                }
                if events.len() == filter.limit {
                    break false;
                }
                quiet = Some(now + filter.settle);
            }
            let until = deadline.min(quiet.unwrap_or(deadline));
            if now >= until {
                break quiet == Some(until);
            }
            let _ = timeout_at(until, changed).await;
        };
        json!({
            "boot_id": self.boot_id(), "last_seq": cursor, "reset": filter.reset, "gap": gap,
            "settled": settled, "events": events,
        })
    }
}

fn scalar(value: &Value) -> bool {
    matches!(value, Value::Bool(_) | Value::Number(_) | Value::String(_))
}

fn seq(event: &Value) -> u64 {
    event["seq"].as_u64().unwrap()
}

// Numeric selectors can match cached events offline. A leading '+' denotes
// a phone number and always requires account-specific resolution.
pub(crate) fn numeric_peer(peer: &Peer) -> Result<Option<i64>> {
    let id = match peer {
        Peer::Id(id) => *id,
        Peer::Name(raw) => {
            let name = raw.trim();
            ensure!(!name.is_empty(), "INVALID_ARGUMENT: empty peer");
            let digits = name.strip_prefix('-').unwrap_or(name);
            if !digits.bytes().all(|c| c.is_ascii_digit()) {
                return Ok(None);
            }
            name.parse().context("INVALID_ARGUMENT: invalid peer")?
        }
    };
    ensure!(
        PeerId::from_bot_api_dialog_id(id).is_some(),
        "INVALID_ARGUMENT: invalid peer"
    );
    Ok(Some(id))
}

// wait and watch bypass App::one. Observe failures against the account
// used for resolution, even when the requested account was a wildcard.
fn resolved_id(app: &App, account: &Account, result: Result<PeerRef>) -> Result<i64> {
    result
        .inspect_err(|error| app.rpc_error(account, error))?
        .id
        .bot_api_dialog_id()
        .context("INVALID_ARGUMENT: invalid peer")
}

pub(crate) async fn lookup_peer(app: &App, label: &str, peer: &Peer) -> Result<i64> {
    let account = app.account(label)?;
    let result = crate::session::resolve(app, &account, peer).await;
    resolved_id(app, &account, result)
}

pub(crate) fn event_kinds(kinds: Option<&[Event]>) -> Result<&[Event]> {
    let kinds = kinds.unwrap_or(&[Event::New]);
    ensure!(
        !kinds.is_empty(),
        "INVALID_ARGUMENT: kinds must be a non-empty list"
    );
    Ok(kinds)
}

struct Filter<'a> {
    account: Option<&'a str>,
    chat_id: Option<i64>,
    kinds: Vec<Event>,
    cursor: u64,
    reset: bool,
    settle: Duration,
    timeout: Duration,
    limit: usize,
    include_text: bool,
}

impl<'a> Filter<'a> {
    async fn new(app: &'a App, args: &'a Wait) -> Result<Self> {
        // Snapshot the tail before resolving usernames. A future cursor must
        // not swallow events arriving during the call, including after restart.
        let tail = app.events.last_seq();
        let reset = args
            .boot_id
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id != app.events.boot_id());
        let after = args.after_seq.unwrap_or(-1);
        ensure!(after >= -1, "INVALID_ARGUMENT: invalid after_seq");
        let cursor = match after {
            -1 => tail,
            _ if reset => 0,
            n => (n as u64).min(tail),
        };
        // Bound comparisons per event while the replay buffer is locked.
        let mut kinds = Vec::new();
        for kind in event_kinds(args.kinds.as_deref())? {
            if !kinds.contains(kind) {
                kinds.push(*kind);
            }
        }
        let mut account = args.account.as_deref().filter(|label| *label != "all");
        if let Some(label) = account {
            ensure!(
                app.config.labels.iter().any(|a| a == label),
                "UNKNOWN_ACCOUNT: use a label from health"
            );
        }
        let chat_id = match &args.chat {
            None => None,
            Some(chat) => {
                let id = if let Some(id) = numeric_peer(chat)? {
                    id
                } else {
                    let label = account.unwrap_or(&app.config.default_account);
                    account = Some(label);
                    lookup_peer(app, label, chat).await?
                };
                ensure!(
                    app.config.visible(id),
                    "ACCESS_DENIED: chat is outside the allowlist"
                );
                Some(id)
            }
        };
        let max_timeout =
            (app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as f64 - 5.0).clamp(1.0, 90.0);
        let timeout = args.timeout.unwrap_or(30.0).clamp(0.1, max_timeout);
        let settle = args.settle_sec.unwrap_or(0.0).clamp(0.0, timeout);
        Ok(Self {
            account,
            chat_id,
            kinds,
            cursor,
            reset,
            settle: Duration::from_secs_f64(settle),
            timeout: Duration::from_secs_f64(timeout),
            limit: args.limit.unwrap_or(50).clamp(1, 200) as usize,
            include_text: args.include_text.unwrap_or(true),
        })
    }

    fn matches(&self, event: &Value, allowed: &impl Fn(i64, Option<i32>) -> bool) -> bool {
        let Some(chat) = event["chat_id"].as_i64() else {
            return false;
        };
        let topic = event["topic_id"]
            .as_i64()
            .and_then(|id| i32::try_from(id).ok())
            .filter(|id| *id > 0);
        (event["topic_id"].is_null() || topic.is_some())
            && self.chat_id.is_none_or(|id| id == chat)
            && self
                .account
                .is_none_or(|account| event["account"] == account)
            && self.kinds.iter().any(|kind| event["kind"] == kind.as_str())
            && allowed(chat, topic)
    }
}

pub(crate) async fn wait(app: &App, args: &Wait) -> Result<Output> {
    let filter = Filter::new(app, args).await?;
    let label = filter.account;
    let result = app
        .events
        .poll(filter, |chat, topic| app.config.allows(chat, topic))
        .await;
    let mut meta = json!({"returned": result["events"].as_array().unwrap().len()});
    if let Some(label) = label {
        meta["account"] = json!(label);
    }
    Ok(Output::new(result).with_meta(meta))
}

#[cfg(test)]
mod tests;
