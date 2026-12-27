//! Account-scoped MTProto updates and independent, bounded mirror refreshes.
use std::{sync::Arc, time::Duration};

use anyhow::Result;
use chrono::Utc;
use grammers_client::{
    InvocationError,
    client::UpdateStream,
    peer::PeerMap,
    session::types::PeerId,
    tl::{enums as e, types as t},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::{
    Account, App, Config,
    events::Events,
    mirror::{self, Mirror},
    record,
};

mod live;
mod refresh;
pub use refresh::refresh;

#[derive(Clone)]
struct Sink {
    label: String,
    me: i64,
    config: Arc<Config>,
    mirror: Mirror,
    events: Events,
}

impl Sink {
    fn new(app: &App, account: &Account) -> Self {
        Self {
            label: account.label.clone(),
            me: account.user_id,
            config: app.config.clone(),
            mirror: app.mirror.clone(),
            events: app.events.clone(),
        }
    }

    fn known_chat(&self, id: i64) -> Result<Value> {
        Ok(self.mirror.lock()?.query_row(
            "SELECT title, username, chat_type, is_forum FROM chats WHERE account=? AND chat_id=?",
            params![self.label,id],
            |r| Ok(json!({"id":id,"title":r.get::<_,Option<String>>(0)?,
                "username":r.get::<_,Option<String>>(1)?,"chat_type":r.get::<_,Option<String>>(2)?,
                "is_forum":r.get::<_,Option<bool>>(3)?})),
        ).optional()?.unwrap_or_else(||json!({"id":id})))
    }

    // Only the actual peer and topic in this message may authorize ingestion.
    fn message(&self, chat: &Value, raw: &e::Message) -> Option<Value> {
        let id = record::chat_id(raw)?;
        if raw.id() <= 0
            || chat["id"] != id
            || !self
                .config
                .allows(id, record::topic_in(raw, chat["is_forum"] == true))
        {
            return None;
        }
        let mut row = record::contextual(raw, Some(chat), Some(self.me));
        for (src, dst) in [
            ("pinned", "is_pinned"),
            ("reply_to", "reply_to_id"),
            ("edit_date", "edit_date_utc"),
            ("sender", "sender_name"),
        ] {
            row[dst] = row[src].clone();
        }
        Some(row)
    }

    fn topics_key(&self, chat: i64) -> String {
        format!("topics:{}:{chat}", self.label)
    }

    fn draft(&self, db: &Connection, u: &t::UpdateDraftMessage) -> Result<()> {
        let chat = record::signed(&u.peer);
        let topic = u.top_msg_id;
        if u.saved_peer_id.is_some() || !self.config.allows(chat, topic) {
            return Ok(());
        }
        let tid = topic.unwrap_or_default();
        match &u.draft {
            e::DraftMessage::Message(d) if !d.message.is_empty() => {
                let reply = match &d.reply_to {
                    Some(e::InputReplyTo::Message(r)) => Some(r.reply_to_msg_id),
                    _ => None,
                };
                mirror::upsert(
                    db,
                    "drafts",
                    &[
                        ("account", self.label.clone().into()),
                        ("chat_id", chat.into()),
                        ("topic_id", tid.into()),
                    ],
                    &json!({"text":record::text(&d.message),"reply_to_id":reply,"date_utc":record::iso(d.date)}),
                )?;
            }
            _ => {
                db.execute(
                    "DELETE FROM drafts WHERE account=? AND chat_id=? AND topic_id=?",
                    params![self.label, chat, tid],
                )?;
            }
        }
        Ok(())
    }
}

fn mute_until(e::PeerNotifySettings::Settings(s): &e::PeerNotifySettings) -> Option<bool> {
    s.mute_until.map(|t| i64::from(t) > Utc::now().timestamp())
}

fn channel(id: i64) -> i64 {
    PeerId::channel_unchecked(id).bot_api_dialog_id_unchecked()
}

pub async fn listen(app: App, account: Account, mut updates: UpdateStream) {
    let sink = Sink::new(&app, &account);
    let mut checkpoint = Instant::now();
    loop {
        let (update, _, peers) = match updates.next_raw().await {
            Ok(msg) => msg,
            Err(InvocationError::Dropped(_)) => break,
            Err(_) => {
                tracing::warn!("Telegram update stream temporarily unavailable");
                sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        use e::Update as U;
        match update {
            U::TranscribedAudio(_) | U::TranscribedAudioFile(_) => {
                crate::speech::update(&sink.label, &update)
            }
            U::NewMessage(_)
            | U::NewChannelMessage(_)
            | U::EditMessage(_)
            | U::EditChannelMessage(_)
            | U::DeleteMessages(_)
            | U::DeleteChannelMessages(_)
            | U::MessageReactions(_)
            | U::ReadHistoryInbox(_)
            | U::ReadHistoryOutbox(_)
            | U::ReadChannelInbox(_)
            | U::ReadChannelOutbox(_)
            | U::ReadChannelDiscussionInbox(_)
            | U::EditForumTopic(_)
            | U::PinnedForumTopic(_)
            | U::PinnedForumTopics(_)
            | U::DialogUnreadMark(_)
            | U::DialogPinned(_)
            | U::DraftMessage(_)
            | U::NotifySettings(_)
            | U::PinnedMessages(_)
            | U::PinnedChannelMessages(_) => {
                let dst = sink.clone();
                // Await each commit so a later edit or deletion cannot overtake the original.
                if !matches!(
                    tokio::task::spawn_blocking(move || dst.receive(&update, Some(&peers))).await,
                    Ok(Ok(()))
                ) {
                    tracing::warn!("Failed to ingest Telegram update");
                }
            }
            _ => {}
        }
        if checkpoint.elapsed() >= Duration::from_secs(30) {
            if updates.sync_update_state().await.is_err() {
                tracing::warn!("Could not checkpoint Telegram updates");
            }
            checkpoint = Instant::now();
        }
    }
    let _ = updates.sync_update_state().await;
}

#[cfg(test)]
mod tests;
