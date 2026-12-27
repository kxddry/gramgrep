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

/// A discussion thread alone cannot establish that the peer is a forum.
pub(crate) fn draft_topic(forum: bool, top: Option<i32>) -> Option<i32> {
    forum.then_some(top.unwrap_or(1)).filter(|&id| id > 0)
}

pub(crate) fn known_forum(db: &Connection, label: &str, chat: i64) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM chats WHERE account=? AND chat_id=? AND is_forum=1)",
        )?
        .query_row(params![label, chat], |r| r.get(0))?)
}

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

    fn ingest_draft(
        &self,
        db: &Connection,
        u: &t::UpdateDraftMessage,
        peers: Option<&PeerMap>,
        live_changes: Option<&mut Vec<Change>>,
    ) -> Result<Option<Value>> {
        let chat = record::signed(&u.peer);
        if u.saved_peer_id.is_some()
            || u.top_msg_id.is_some_and(|id| id <= 0)
            || !self.config.visible(chat)
        {
            return Ok(None);
        }
        let forum = if matches!(u.peer, e::Peer::Channel(_)) {
            let known = known_forum(db, &self.label, chat)?;
            if let Some((peer, card)) = peers.and_then(|m| m.get(&chat)) {
                if peer.id.bot_api_dialog_id() != Some(chat) || card["id"] != chat {
                    return Ok(None);
                }
                // Later updates, including clears, can omit the peer entirely.
                let reported = card["is_forum"] == true;
                if reported != known {
                    Mirror::put_chat(db, &self.label, &json!({"id":chat,"is_forum":reported}))?;
                    if let Some(changes) = live_changes {
                        changes.push(Change::Chat(chat));
                    }
                }
                reported
            } else {
                known
            }
        } else {
            false
        };
        let topic = draft_topic(forum, u.top_msg_id);
        if !self.config.allows(chat, topic) {
            return Ok(None);
        }
        let mut row = json!({"chat_id":chat,"topic_id":topic});
        if let e::DraftMessage::Message(d) = &u.draft
            && !d.message.is_empty()
        {
            row["text"] = json!(record::text(&d.message));
            row["date"] = json!(record::iso(d.date));
            if let Some(e::InputReplyTo::Message(r)) = &d.reply_to
                && r.reply_to_msg_id > 0
                && Some(r.reply_to_msg_id) != topic
            {
                row["reply_to"] = json!(r.reply_to_msg_id);
            }
        }
        Ok(Some(row))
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
