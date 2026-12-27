use crate::{Account, App, session};
use anyhow::{Context, Result, bail, ensure};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared, WeakShared},
};
use grammers_client::{session::types::PeerId, tl};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    sync::broadcast,
    time::{Instant, timeout},
};

mod background;
mod external;
pub use background::{health, worker};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Recording {
    chat: i64,
    id: i32,
    source: i64,
    topic: Option<i32>,
}

fn kind(row: &Value) -> &str {
    row["media"]["kind"]
        .as_str()
        .or_else(|| row["media"]["type"].as_str())
        .or_else(|| row["media_type"].as_str())
        .unwrap_or("")
}
fn temporary(row: &Value) -> bool {
    ["ttl_seconds", "ttl_period", "expires_at", "ttl"]
        .iter()
        .any(|key| !row[*key].is_null() || !row["media"][*key].is_null())
}
impl Recording {
    fn from_row(row: &Value) -> Option<Self> {
        let source = &row["media"]["source_id"];
        let source = if source.is_null() {
            &row["source_id"]
        } else {
            source
        };
        let source = source.as_i64().or_else(|| source.as_str()?.parse().ok())?;
        let id = i32::try_from(row["id"].as_i64().or_else(|| row["msg_id"].as_i64())?).ok()?;
        if id <= 0 || source == 0 || temporary(row) {
            return None;
        }
        Some(Self {
            chat: row["chat_id"].as_i64()?,
            id,
            source,
            topic: row["topic_id"].as_i64().and_then(|v| v.try_into().ok()),
        })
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
    fn save(self, app: &App, a: &Account, data: &Value) -> Result<()> {
        app.mirror
            .save_transcript(&a.label, self.chat, self.id, self.source, data)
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
    };
    let timed = args["timestamps"] == true;
    let focused = ["at_sec", "start_sec", "end_sec", "frames"]
        .iter()
        .any(|key| !args[*key].is_null());
    let cached = if args["force"] == true {
        None
    } else {
        r.for_read(app, account, timed)?
    };
    let hit = cached.is_some();
    let data = if let Some(v) = cached {
        v
    } else {
        ensure!(!focused, "NO_AUDIO: visual_only");
        ensure!(source_id != 0, "INVALID_MEDIA: missing document identity");
        let v = app
            .audited(external::recognize(
                app, account, r, bytes, mime, timed, false,
            ))
            .await?;
        r.save(app, account, &v)?;
        v
    };
    let mut out = json!({"cached":hit,"model":data.get("model").filter(|v|!v.is_null()).unwrap_or(&data["origin"]),"chat_id":chat_id});
    if msg_id < 0 {
        out["story_id"] = json!(-i64::from(msg_id))
    } else {
        out["msg_id"] = json!(msg_id)
    }
    if focused {
        let start = args["at_sec"]
            .as_f64()
            .or_else(|| args["start_sec"].as_f64())
            .unwrap_or(0.);
        let end = args["end_sec"].as_f64().unwrap_or(f64::INFINITY);
        let segments: Vec<_> = data["segments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| {
                let (Some(a), Some(b)) = (s["start"].as_f64(), s["end"].as_f64()) else {
                    return false;
                };
                b > start
                    && if args["at_sec"].is_number() {
                        a <= start
                    } else {
                        a < end
                    }
            })
            .collect();
        if !segments.is_empty() {
            out["segments"] = json!(segments)
        }
        out["transcribe_skipped"] = json!("visual_only");
    } else {
        out["transcript"] = data["text"].clone();
        if timed {
            out["segments"] = data["segments"].clone()
        }
    }
    Ok(out)
}

type Notice = (String, i64, i32, i64, String);
static UPDATES: LazyLock<broadcast::Sender<Notice>> = LazyLock::new(|| broadcast::channel(128).0);
pub fn update(label: &str, update: &tl::enums::Update) {
    if let tl::enums::Update::TranscribedAudio(u) = update
        && !u.pending
        && let Some(chat) = PeerId::from(u.peer.clone()).bot_api_dialog_id()
    {
        let _ = UPDATES.send((
            label.to_owned(),
            chat,
            u.msg_id,
            u.transcription_id,
            clean(&u.text),
        ));
    }
}

async fn telegram(app: &App, a: &Account, r: Recording) -> Result<String> {
    ensure!(
        matches!(a.client.get_me().await?.raw,tl::enums::User::User(u) if u.premium),
        "PREMIUM_REQUIRED"
    );
    let peer = session::resolve(app, a, &json!(r.chat)).await?;
    let mut rx = UPDATES.subscribe();
    let tl::enums::messages::TranscribedAudio::Audio(result) = a
        .client
        .invoke(&tl::functions::messages::TranscribeAudio {
            peer: peer.into(),
            msg_id: r.id,
        })
        .await?;
    let text = if !result.pending {
        clean(&result.text)
    } else {
        loop {
            let (label, chat, id, tid, text) = rx.recv().await?;
            if label == a.label && chat == r.chat && id == r.id && tid == result.transcription_id {
                break text;
            }
        }
    };
    ensure!(!text.is_empty(), "EMPTY_TRANSCRIPT");
    Ok(text)
}

type Request = BoxFuture<'static, Result<String, Value>>;
type Flights = HashMap<(String, i64, Recording), WeakShared<Request>>;
static FLIGHTS: LazyLock<Mutex<Flights>> = LazyLock::new(Default::default);
fn request(app: &App, a: &Account, r: Recording) -> Shared<Request> {
    let key = (a.label.clone(), a.user_id, r);
    let mut flights = FLIGHTS.lock().unwrap();
    if let Some(active) = flights.get(&key).and_then(WeakShared::upgrade) {
        return active;
    }
    flights.retain(|_, f| f.upgrade().is_some());
    let (app, a) = (app.clone(), a.clone());
    let future = async move {
        telegram(&app, &a, r).await.map_err(|e| {
            app.limits.observe(&a.label, &e);
            crate::failure(&e)["error"].take()
        })
    }
    .boxed()
    .shared();
    flights.insert(key, future.downgrade().unwrap());
    future
}

#[derive(Default)]
struct Budget {
    start: Option<Instant>,
    used: usize,
}
impl Budget {
    fn remaining(&mut self) -> Option<Duration> {
        if self.used >= 5 {
            return None;
        }
        self.used += 1;
        Duration::from_secs(5).checked_sub(self.start.get_or_insert_with(Instant::now).elapsed())
    }
}
tokio::task_local! { static READ:Mutex<Budget>; }
pub async fn read_scope<T>(f: impl Future<Output = T>) -> T {
    READ.scope(Mutex::default(), f).await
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
    let cached = || r.for_read(app, account, false).ok().flatten();
    let data = if let Some(v) = cached() {
        v
    } else {
        if kind(row) != "voice"
            || !app.enabled("media")
            || !app.config.flag("TELEGRAM_TRANSCRIBE_ON_READ", false)
        {
            return;
        }
        let Some(left) = READ
            .try_with(|b| b.lock().unwrap().remaining())
            .unwrap_or(Some(Duration::from_secs(5)))
        else {
            row["transcript_skipped"] = json!("limit");
            return;
        };
        if app.charge(&account.label, "media", Some(r.chat)).is_err() {
            row["transcript_error"] = json!("RATE_LIMITED");
            return;
        }
        let text = match timeout(left, request(app, account, r)).await {
            Ok(Ok(text)) => text,
            Ok(Err(e)) if e["message"] == "PREMIUM_REQUIRED" => return,
            Ok(Err(e)) if e["retry_after_sec"].is_number() => {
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
        };
        let v = json!({"text":text,"origin":"telegram","model":"telegram"});
        if args["sync_to_db"] != false && r.save(app, account, &v).is_ok() {
            cached().unwrap_or(v)
        } else {
            v
        }
    };
    row["transcript"] = data["text"].clone();
    if args["include"]
        .as_array()
        .is_some_and(|list| list.iter().any(|s| s == "transcript_source"))
    {
        row["transcript_source"] = data["origin"].clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timed_cache_never_substitutes_telegram() {
        let data = json!({"text":"external","origin":"external","telegram_text":"alternate","segments":[{"start":0,"end":1,"text":"external"}]});
        assert_eq!(select(&data, true, false).unwrap()["text"], "alternate");
        assert_eq!(select(&data, false, false).unwrap()["text"], "external");
        assert_eq!(select(&data, true, true).unwrap()["text"], "external");
        assert!(select(&json!({"text":"ok","origin":"telegram"}), true, true).is_none());
    }
    #[test]
    fn skips_ephemeral_and_missing_documents() {
        let mut row = json!({"id":4,"chat_id":37,"media":{"type":"voice","source_id":6}});
        assert!(Recording::from_row(&row).is_some());
        row["media"]["ttl_seconds"] = json!(30);
        assert!(Recording::from_row(&row).is_none());
        row["media"] = json!({"type":"voice"});
        assert!(Recording::from_row(&row).is_none());
    }
    #[tokio::test]
    async fn budget_is_scoped_to_one_read() {
        for _ in 0..2 {
            read_scope(async {
                for _ in 0..5 {
                    assert!(READ.with(|b| b.lock().unwrap().remaining()).is_some())
                }
                assert!(READ.with(|b| b.lock().unwrap().remaining()).is_none());
            })
            .await;
        }
    }
    #[tokio::test]
    async fn pending_updates_are_ignored() {
        let mut rx = UPDATES.subscribe();
        let mut notice = tl::types::UpdateTranscribedAudio {
            pending: true,
            peer: tl::types::PeerChat { chat_id: 12 }.into(),
            msg_id: 9,
            transcription_id: 32,
            text: " hello ".into(),
        };
        update("work", &notice.clone().into());
        assert!(rx.try_recv().is_err());
        notice.pending = false;
        update("work", &notice.into());
        assert_eq!(
            rx.try_recv().unwrap(),
            ("work".into(), -12, 9, 32, "hello".into())
        );
    }
}
