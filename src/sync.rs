//! Account-scoped MTProto updates and independent, bounded mirror refreshes.
use std::{sync::Arc, time::Duration};

use anyhow::Result;
use chrono::Utc;
use grammers_client::{
    session::types::PeerId,
    tl::{enums as e, types as t},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::{
    Account, App, Config,
    events::Events,
    mirror::{self, Change, Mirror},
    record,
};

type PeerMap = std::collections::HashMap<i64, (grammers_session::types::PeerRef, Value)>;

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
        self.known_chat_on(&*self.mirror.lock()?, id)
    }

    fn known_chat_on(&self, db: &Connection, id: i64) -> Result<Value> {
        Ok(db.query_row(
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
            || (!self.config.allows(id, None) && chat["is_forum"] != true)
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
        if !self.config.allows(chat, None)
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM chats WHERE account=? AND chat_id=? AND is_forum=1)",
                params![self.label, chat],
                |r| r.get::<_, bool>(0),
            )?
        {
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

pub async fn listen(app: App, account: Account, mut updates: crate::session::Updates) {
    let sink = Sink::new(&app, &account);
    let mut checkpoint = Instant::now();
    loop {
        // The SDK checkpoints a whole batch. A stream yielding single
        // updates could still have unprocessed items in its private buffer.
        let batch = tokio::select! {
            biased;
            _ = app.stop.cancelled() => break,
            result = updates.next() => result,
        };
        let (batch, users, chats) = match batch {
            Ok(batch) => batch,
            Err(error) => {
                app.rpc_error(&account, &error.into());
                tracing::warn!("Telegram update stream ended");
                break;
            }
        };
        if crate::session::warm(&app, &account, &chats, &users)
            .await
            .is_err()
        {
            tracing::warn!("Could not cache Telegram update peers");
            return;
        }
        let peers = crate::dialogs::entities(&account, chats, users);
        let sink = sink.clone();
        let ingested = tokio::task::spawn_blocking(move || -> Result<bool> {
            use e::Update as U;
            let mut inbox_changed = false;
            for (update, _) in batch {
                match update {
                    U::TranscribedAudio(_) | U::TranscribedAudioFile(_) => {
                        crate::speech::update(&sink.events, &sink.label, &update);
                    }
                    _ => {
                        sink.receive(&update, Some(&peers))?;
                        inbox_changed |= matches!(
                            update,
                            U::ReadHistoryInbox(_)
                                | U::ReadChannelInbox(_)
                                | U::ReadChannelDiscussionInbox(_)
                                | U::EditForumTopic(_)
                                | U::PinnedForumTopic(_)
                                | U::PinnedForumTopics(_)
                                | U::DialogUnreadMark(_)
                                | U::DialogPinned(_)
                                | U::NotifySettings(_)
                        );
                    }
                }
            }
            Ok(inbox_changed)
        })
        .await;
        match ingested {
            Ok(Ok(true)) => app.inbox_changed(),
            Ok(Ok(false)) => {}
            _ => {
                // Restart from the last successful checkpoint. Even a failed
                // final item must keep this batch replayable.
                tracing::warn!("Failed to ingest Telegram update");
                return;
            }
        }
        if checkpoint.elapsed() >= Duration::from_secs(30) {
            if updates.sync_update_state().await.is_err() {
                tracing::warn!("Could not checkpoint Telegram updates");
            }
            checkpoint = Instant::now();
        }
    }
    if updates.sync_update_state().await.is_err() {
        tracing::warn!("Could not checkpoint Telegram updates on shutdown");
    }
}

#[cfg(test)]
mod tests;
