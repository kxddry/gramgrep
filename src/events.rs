//! The broadcast channel serves live consumers. Long polls use the replay buffer
//! so that a slow or disconnected caller can resume at an exact sequence.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, broadcast},
    time::{Instant, timeout_at},
};

use crate::{App, Output};

const CAPACITY: usize = 2000;

#[derive(Clone)]
pub struct Events(Arc<Bus>);

struct Bus {
    boot_id: String,
    ring: Mutex<VecDeque<Value>>,
    changed: Notify,
    live: broadcast::Sender<Value>,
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
        }))
    }

    pub fn boot_id(&self) -> &str {
        &self.0.boot_id
    }

    pub fn last_seq(&self) -> u64 {
        let ring = self.0.ring.lock().unwrap();
        ring.back().map_or(0, seq)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.0.live.subscribe()
    }

    pub(crate) fn previous_reaction(&self, label: &str, chat: i64, id: i32) -> Option<Value> {
        self.0
            .ring
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|row| {
                row["kind"] == "reaction"
                    && row["account"] == label
                    && row["chat_id"] == chat
                    && row["msg_id"] == id
            })
            .cloned()
    }

    pub fn publish(&self, mut event: Value) {
        let Some(fields) = event.as_object_mut() else {
            return;
        };
        fields.retain(|_, value| !value.is_null());
        if let Some(name) = fields.get("chat_username").and_then(Value::as_str) {
            let name = name.trim().trim_start_matches('@');
            if name.is_empty() {
                fields.remove("chat_username");
            } else {
                fields.insert("chat_username".into(), json!(name));
            }
        }
        let mut ring = self.0.ring.lock().unwrap();
        fields.insert("seq".into(), json!(ring.back().map_or(0, seq) + 1));
        if ring.len() == CAPACITY {
            ring.pop_front();
        }
        ring.push_back(event.clone());
        // Keep replay and broadcast in identical order across account tasks.
        let _ = self.0.live.send(event);
        drop(ring);
        self.0.changed.notify_waiters();
    }

    async fn poll(&self, filter: Filter<'_>, allowed: impl Fn(i64, Option<i32>) -> bool) -> Value {
        let reset = filter
            .boot_id
            .is_some_and(|id| !id.is_empty() && id != self.boot_id());
        let mut cursor = match filter.after_seq {
            -1 => self.last_seq(),
            _ if reset => 0,
            n => n.max(0) as u64,
        };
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
                            let mut row = event.clone();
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
        if events.is_empty() {
            cursor = cursor.min(self.last_seq());
        }
        json!({
            "boot_id": self.boot_id(), "last_seq": cursor, "reset": reset, "gap": gap,
            "settled": settled, "events": events,
        })
    }
}

fn seq(event: &Value) -> u64 {
    event["seq"].as_u64().unwrap()
}

struct Filter<'a> {
    account: Option<&'a str>,
    chat_id: Option<i64>,
    kinds: Vec<String>,
    after_seq: i64,
    boot_id: Option<&'a str>,
    settle: Duration,
    timeout: Duration,
    limit: usize,
    include_text: bool,
}

impl<'a> Filter<'a> {
    fn parse(args: &'a Value, max_timeout: f64) -> Result<Self> {
        let mut kinds = Vec::new();
        if args["kinds"].is_null() {
            kinds.push("new".into());
        } else {
            let entries = args["kinds"]
                .as_array()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("INVALID_ARGUMENT: kinds must be a non-empty list")
                })?;
            for entry in entries {
                let kind = entry
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                ensure!(
                    matches!(kind.as_str(), "new" | "edit" | "delete" | "reaction"),
                    "INVALID_ARGUMENT: expected new, edit, delete or reaction"
                );
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
        }
        let timeout = args["timeout"]
            .as_f64()
            .unwrap_or(30.0)
            .clamp(0.1, max_timeout);
        let settle = args["settle_sec"]
            .as_f64()
            .unwrap_or(0.0)
            .clamp(0.0, timeout);
        Ok(Self {
            account: args["account"].as_str().filter(|a| *a != "all"),
            chat_id: args["chat"].as_i64().or_else(|| {
                let raw = args["chat"].as_str()?.trim();
                if raw.starts_with('+') {
                    None
                } else {
                    raw.parse().ok()
                }
            }),
            kinds,
            after_seq: args["after_seq"].as_i64().unwrap_or(-1),
            boot_id: args["boot_id"].as_str(),
            settle: Duration::from_secs_f64(settle),
            timeout: Duration::from_secs_f64(timeout),
            limit: args["limit"].as_i64().unwrap_or(50).clamp(1, 200) as usize,
            include_text: args["include_text"].as_bool().unwrap_or(true),
        })
    }

    fn matches(&self, event: &Value, allowed: &impl Fn(i64, Option<i32>) -> bool) -> bool {
        let Some(chat) = event["chat_id"].as_i64() else {
            return false;
        };
        let topic = event["topic_id"]
            .as_i64()
            .and_then(|id| i32::try_from(id).ok());
        self.chat_id.is_none_or(|id| id == chat)
            && self
                .account
                .is_none_or(|account| event["account"] == account)
            && self.kinds.iter().any(|kind| event["kind"] == *kind)
            && allowed(chat, topic)
    }
}

pub async fn wait(app: &App, args: &Value) -> Result<Output> {
    let max =
        (app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as f64 - 5.0).clamp(1.0, 90.0);
    let mut filter = Filter::parse(args, max)?;
    if let Some(label) = filter.account {
        ensure!(
            app.config.labels.iter().any(|a| a == label),
            "UNKNOWN_ACCOUNT: use a label from health"
        );
    }
    if let Some(id) = filter.chat_id {
        ensure!(
            app.config.visible(id),
            "ACCESS_DENIED: chat is outside the allowlist"
        );
    } else if !args["chat"].is_null() {
        let account = app.account(filter.account.unwrap_or(&app.config.default_account))?;
        let peer = crate::session::resolve(app, account, &args["chat"]).await?;
        filter.chat_id = Some(peer.id.bot_api_dialog_id().unwrap_or(account.user_id));
        filter.account = Some(&account.label);
    }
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
