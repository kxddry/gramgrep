use crate::{Account, App, events::Events, session};
use anyhow::{Context, Result, bail, ensure};
use grammers_client::{
    message::Message,
    session::types::{PeerId, PeerRef},
    tl,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Mutex, time::Duration};
use tokio::{
    sync::broadcast,
    time::{Instant, timeout},
};

mod background;
mod external;
mod telegram;
pub use background::{health, worker};
pub use telegram::update;

#[derive(Default)]
pub(crate) struct State {
    stats: Mutex<background::Stats>,
    flights: Mutex<telegram::Flights>,
    uploads: Mutex<external::Uploads>,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Note {
    Voice,
    Round,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Recording {
    chat: i64,
    id: i32,
    source: i64,
    topic: Option<i32>,
    note: Option<Note>,
}

fn kind(row: &Value) -> &str {
    row["media"]["kind"]
        .as_str()
        .or_else(|| row["media"]["type"].as_str())
        .unwrap_or("")
}
pub(crate) fn temporary(row: &Value) -> bool {
    ["ttl_seconds", "ttl_period", "expires_at", "ttl"]
        .iter()
        .any(|key| !row[*key].is_null() || !row["media"][*key].is_null())
}
impl Recording {
    fn from_row(row: &Value) -> Option<Self> {
        let source = row["media"]["source_id"].as_i64()?;
        let id = i32::try_from(row["id"].as_i64().or_else(|| row["msg_id"].as_i64())?).ok()?;
        let chat = row["chat_id"].as_i64()?;
        PeerId::from_bot_api_dialog_id(chat)?;
        if id <= 0 || source == 0 || temporary(row) || row["is_deleted"] == true {
            return None;
        }
        let topic = match &row["topic_id"] {
            Value::Null => None,
            t => Some(i32::try_from(t.as_i64()?).ok().filter(|id| *id > 0)?),
        };
        Some(Self {
            chat,
            id,
            source,
            topic,
            note: match kind(row) {
                "voice" => Some(Note::Voice),
                "video_note" => Some(Note::Round),
                _ => None,
            },
        })
    }
    // History may have lost a race with a deletion, move or edit. A read
    // without sync may legitimately have no local row at all.
    fn current(self, app: &App, label: &str, required: bool, incoming: bool) -> Result<()> {
        app.config.require(self.chat, self.topic)?;
        let row = app
            .mirror
            .lock()?
            .query_row(
                "SELECT media_json,topic_id,out,is_deleted FROM messages
             WHERE account=? AND chat_id=? AND msg_id=?",
                params![label, self.chat, self.id],
                |r| {
                    Ok(json!({
                        "chat_id":self.chat,"id":self.id,"media":r.get::<_,Option<Value>>(0)?,
                        "topic_id":r.get::<_,Option<i32>>(1)?,"out":r.get::<_,bool>(2)?,
                        "is_deleted":r.get::<_,bool>(3)?
                    }))
                },
            )
            .optional()?;
        ensure!(
            row.as_ref()
                .map_or(!required, |row| { self.matches(row, incoming) }),
            "STALE_RECORDING: recording changed"
        );
        Ok(())
    }
    fn matches(self, row: &Value, incoming: bool) -> bool {
        Recording::from_row(row) == Some(self) && (!incoming || row["out"] == false)
    }
    async fn verify(self, app: &App, a: &Account, incoming: bool) -> Result<(PeerRef, Message)> {
        let peer = session::resolve(app, a, &json!(self.chat)).await?;
        let msg = session::verified(app, a, peer, self.id, self.topic).await?;
        ensure!(
            self.note.is_some() && self.matches(&crate::record::message(&msg), incoming),
            "STALE_RECORDING: recording changed"
        );
        self.current(app, &a.label, incoming, incoming)?;
        Ok((peer, msg))
    }
    fn cached(self, app: &App, a: &Account) -> Result<Option<Value>> {
        app.mirror
            .transcript(&a.label, self.chat, self.id, self.source)
    }
    fn for_read(self, app: &App, a: &Account, timed: bool) -> Result<Option<Value>> {
        Ok(self
            .cached(app, a)?
            .and_then(|data| select(&data, prefer(app), timed)))
    }
    fn save_auto(self, app: &App, label: &str, data: &Value, incoming: bool) -> Result<()> {
        app.config.require(self.chat, self.topic)?;
        app.mirror.save_auto_transcript(
            label,
            self.chat,
            self.id,
            self.source,
            self.topic,
            incoming,
            data,
        )
    }
}
fn clean(s: &str) -> String {
    s.chars().filter(|c| matches!(c,'\n'|'\t') || !(c.is_control() || matches!(c,'\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'|'\u{feff}'))).collect::<String>().trim().to_owned()
}

fn select(data: &Value, prefer_telegram: bool, timed: bool) -> Option<Value> {
    let primary = data["text"].as_str().unwrap_or("").trim();
    let alternate = data["telegram_text"].as_str().unwrap_or("").trim();
    if !timed && (prefer_telegram || primary.is_empty()) && !alternate.is_empty() {
        return Some(json!({"text":alternate,"origin":"telegram","model":"telegram"}));
    }
    if primary.is_empty() || (timed && !data["segments"].as_array().is_some_and(|s| !s.is_empty()))
    {
        return None;
    }
    Some(data.clone())
}
fn prefer(app: &App) -> bool {
    app.config.get("TELEGRAM_TRANSCRIBE_PRIORITY") == Some("telegram")
}

#[allow(clippy::too_many_arguments)]
pub async fn transcribe(
    app: &App,
    account: &Account,
    chat_id: i64,
    msg_id: i32,
    source_id: i64,
    bytes: &[u8],
    mime: &str,
    args: &Value,
) -> Result<Value> {
    ensure!(app.enabled("media"), "TOOL_DISABLED: media");
    let r = Recording {
        chat: chat_id,
        id: msg_id,
        source: source_id,
        topic: None,
        note: None,
    };
    let timed = args["timestamps"] == true;
    let focused = ["at_sec", "start_sec", "end_sec", "frames"]
        .iter()
        .any(|key| !args[*key].is_null());
    ensure!(!focused, "NO_AUDIO: visual_only");
    ensure!(source_id != 0, "INVALID_MEDIA: missing document identity");
    let _upload = external::reserve(&app.events, &account.label, r).await;
    let cached = if args["force"] == true {
        None
    } else {
        r.for_read(app, account, timed)?
    };
    let hit = cached.is_some();
    let data = if let Some(v) = cached {
        v
    } else {
        let v = app
            .audited(external::recognize(
                app, account, r, bytes, mime, timed, false,
            ))
            .await?
            .context("TRANSCRIBE_FAILED")?;
        app.mirror
            .save_transcript(&account.label, r.chat, r.id, r.source, &v)?;
        v
    };
    let mut out = json!({"cached":hit,"model":data.get("model").filter(|v|!v.is_null()).unwrap_or(&data["origin"]),"chat_id":chat_id});
    if msg_id < 0 {
        out["story_id"] = json!(-i64::from(msg_id))
    } else {
        out["msg_id"] = json!(msg_id)
    }
    out["transcript"] = data["text"].clone();
    if timed {
        out["segments"] = data["segments"].clone()
    }
    Ok(out)
}

const READ_REQUESTS: usize = 5;
const READ_WAIT: Duration = Duration::from_secs(5);
const RESPONSE_RESERVE: Duration = Duration::from_secs(1);

struct Budget {
    started: Instant,
    deadline: Option<Instant>,
    used: usize,
}
impl Budget {
    fn remaining(&mut self, timeout: Duration) -> Option<Duration> {
        if self.used >= READ_REQUESTS {
            return None;
        }
        let now = Instant::now();
        let deadline = self.deadline.get_or_insert_with(|| {
            (now + READ_WAIT).min(self.started + timeout.saturating_sub(RESPONSE_RESERVE))
        });
        if *deadline <= now {
            return None;
        }
        self.used += 1;
        Some(*deadline - now)
    }
}
tokio::task_local! { static READ:Mutex<Budget>; }
pub async fn read_scope<T>(f: impl Future<Output = T>) -> T {
    let budget = Budget {
        started: Instant::now(),
        deadline: None,
        used: 0,
    };
    READ.scope(Mutex::new(budget), f).await
}

async fn recognize_on_read(
    app: &App,
    account: &Account,
    r: Recording,
    sync: bool,
) -> Result<Value, Value> {
    // Keep this flight available to other readers until the verified result
    // is in the mirror. Polling Shared consumes the polled handle.
    let flight = telegram::request(app, account, r, false);
    let response = flight.clone().await?;
    let result: Result<Value> = async {
        if let Some(text) = response {
            r.verify(app, account, false).await?;
            let data = json!({"text":text,"origin":"telegram","model":"telegram"});
            if !sync {
                return Ok(data);
            }
            r.save_auto(app, &account.label, &data, false)?;
        }
        r.for_read(app, account, false)?
            .context("STALE_RECORDING: recording changed")
    }
    .await;
    result.map_err(|e| {
        app.rpc_error(account, &e);
        crate::failure(&e)["error"].take()
    })
}

pub async fn enrich(app: &App, account: &Account, row: &mut Value, args: &Value) {
    if !app.config.flag("TELEGRAM_INCLUDE_TRANSCRIPTS", true)
        || !matches!(
            kind(row),
            "voice" | "video_note" | "audio" | "video" | "animation"
        )
    {
        return;
    }
    let Some(r) = Recording::from_row(row) else {
        return;
    };
    if !app.config.allows(r.chat, r.topic) {
        return;
    }
    let sync = args["sync_to_db"] != false;
    let current = || r.current(app, &account.label, sync, false);
    let data = if let Ok(Some(v)) = r.for_read(app, account, false) {
        v
    } else {
        if r.note != Some(Note::Voice)
            || !app.enabled("messages")
            || !app.enabled("media")
            || !app.config.flag("TELEGRAM_TRANSCRIBE_ON_READ", false)
        {
            return;
        }
        if current().is_err() {
            row["transcript_error"] = json!("STALE_RECORDING");
            return;
        }
        let tool_timeout =
            Duration::from_secs(app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64);
        let Some(left) = READ
            .try_with(|b| b.lock().unwrap().remaining(tool_timeout))
            .ok()
            .flatten()
        else {
            row["transcript_skipped"] = json!("limit");
            return;
        };
        match timeout(left, recognize_on_read(app, account, r, sync)).await {
            Ok(Ok(data)) => data,
            Ok(Err(e)) if e["message"] == "PREMIUM_REQUIRED" => return,
            Ok(Err(e)) if e["retry_after_sec"].is_number() || e["code"] == "STALE_RECORDING" => {
                row["transcript_error"] = e["code"].clone();
                return;
            }
            Ok(Err(_)) => {
                row["transcript_error"] = json!("TRANSCRIBE_FAILED");
                return;
            }
            Err(_) => {
                row["transcript_skipped"] = json!("timeout");
                return;
            }
        }
    };
    if current().is_err() {
        row["transcript_error"] = json!("STALE_RECORDING");
        return;
    }
    row["transcript"] = data["text"].clone();
    if args["include"]
        .as_array()
        .is_some_and(|list| list.iter().any(|s| s == "transcript_source"))
    {
        row["transcript_source"] = data["origin"].clone()
    }
}

#[cfg(test)]
mod tests;
