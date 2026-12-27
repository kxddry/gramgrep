use super::*;
use std::collections::{BTreeMap, HashMap};

mod reactions;

impl Sink {
    pub(super) fn receive(&self, update: &e::Update, peers: Option<&PeerMap>) -> Result<()> {
        use e::Update as U;
        match update {
            U::NewMessage(u) => self.live(&u.message, peers, false),
            U::NewChannelMessage(u) => self.live(&u.message, peers, false),
            U::EditMessage(u) => self.live(&u.message, peers, true),
            U::EditChannelMessage(u) => self.live(&u.message, peers, true),
            U::DeleteMessages(u) => self.deleted(None, &u.messages),
            U::DeleteChannelMessages(u) => self.deleted(Some(channel(u.channel_id)), &u.messages),
            U::MessageReactions(u) => self.reaction(u),
            U::DraftMessage(u) => self.mirror.update(&self.label, |tx, changes| {
                // A fresh peer can revoke forum access even when the draft
                // itself is out of scope. Fence older snapshots in both cases.
                changes.push(Change::Draft);
                if let Some(row) = self.ingest_draft(tx, u, peers, Some(changes))? {
                    crate::compose::cache_drafts(tx, &self.label, &[row], false)?;
                }
                Ok(())
            }),
            U::ReadHistoryInbox(u) if u.top_msg_id.is_none() => self.metadata(
                record::signed(&u.peer),
                json!({"read_inbox_max_id":u.max_id,"unread_count":u.still_unread_count}),
            ),
            U::ReadHistoryInbox(u) => self.topic_change(record::signed(&u.peer), u.top_msg_id),
            U::ReadChannelDiscussionInbox(u) => {
                self.topic_change(channel(u.channel_id), Some(u.top_msg_id))
            }
            U::EditForumTopic(u) => self.topic_change(record::signed(&u.peer), Some(u.topic_id)),
            U::PinnedForumTopic(u) => self.topic_change(record::signed(&u.peer), Some(u.topic_id)),
            U::PinnedForumTopics(u) => self.topic_change(record::signed(&u.peer), None),
            U::ReadHistoryOutbox(u) => self.metadata(
                record::signed(&u.peer),
                json!({"read_outbox_max_id":u.max_id}),
            ),
            U::ReadChannelInbox(u) => self.metadata(
                channel(u.channel_id),
                json!({"read_inbox_max_id":u.max_id,"unread_count":u.still_unread_count}),
            ),
            U::ReadChannelOutbox(u) => self.metadata(
                channel(u.channel_id),
                json!({"read_outbox_max_id":u.max_id}),
            ),
            U::DialogUnreadMark(t::UpdateDialogUnreadMark {
                peer: e::DialogPeer::Peer(p),
                unread,
                saved_peer_id: None,
            }) => self.metadata(record::signed(&p.peer), json!({"unread_mark":unread})),
            U::DialogPinned(t::UpdateDialogPinned {
                peer: e::DialogPeer::Peer(p),
                pinned,
                ..
            }) => self.metadata(record::signed(&p.peer), json!({"is_pinned":pinned})),
            U::NotifySettings(t::UpdateNotifySettings {
                peer: e::NotifyPeer::Peer(p),
                notify_settings,
            }) => self.metadata(
                record::signed(&p.peer),
                json!({"is_muted":mute_until(notify_settings)}),
            ),
            U::PinnedMessages(u) => self.pinned(record::signed(&u.peer), &u.messages, u.pinned),
            U::PinnedChannelMessages(u) => {
                self.pinned(channel(u.channel_id), &u.messages, u.pinned)
            }
            _ => Ok(()),
        }
    }

    fn metadata(&self, chat: i64, mut patch: Value) -> Result<()> {
        if self.config.allows(chat, None) {
            patch["id"] = json!(chat);
            self.mirror.update(&self.label, |db, changes| {
                changes.push(Change::Chat(chat));
                Mirror::put_chat(db, &self.label, &patch)?;
                if patch.get("unread_count").is_some() {
                    db.execute(
                        "DELETE FROM sync_state WHERE key=?",
                        [self.topics_key(chat)],
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn pinned(&self, chat: i64, ids: &[i32], pinned: bool) -> Result<()> {
        if self.config.allows(chat, None) {
            self.mirror.set_pinned(&self.label, chat, ids, pinned)?;
        }
        Ok(())
    }

    fn topic_change(&self, chat: i64, topic: Option<i32>) -> Result<()> {
        if self.config.allows(chat, topic) {
            self.mirror.update(&self.label, |db, changes| {
                changes.push(Change::Chat(chat));
                db.execute(
                    "DELETE FROM sync_state WHERE key=?",
                    [self.topics_key(chat)],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    fn live(&self, raw: &e::Message, peers: Option<&PeerMap>, edit: bool) -> Result<()> {
        let Some(cid) = record::chat_id(raw).filter(|id| self.config.visible(*id)) else {
            return Ok(());
        };
        let card = |id: i64| peers?.get(&id).map(|(_, card)| card.clone());
        let peer = card(cid);
        let chat = match &peer {
            Some(p) => p.clone(),
            None => self.known_chat(cid)?,
        };
        let Some(mut row) = self.message(&chat, raw) else {
            if edit {
                self.mirror.live_edit(&self.label, cid, raw.id(), None)?;
            }
            return Ok(());
        };
        let sender = row["sender_id"].as_i64().and_then(card);
        if let Some(s) = &sender {
            row["sender_name"] = s["title"].clone();
            row["sender_username"] = s["username"].clone();
        }
        let saved = self.mirror.update(&self.label, |tx, changes| {
            if let Some(p) = peer {
                Mirror::put_chat(tx, &self.label, &p)?;
            }
            if !Mirror::put_messages(
                tx,
                &self.label,
                std::slice::from_ref(&row),
                &Default::default(),
                edit,
            )? {
                return Ok(false);
            }
            changes.push(Change::Message(cid, raw.id()));
            if !edit {
                changes.push(Change::Chat(cid));
                self.touch(tx, &row, chat["is_forum"] == true)?;
            }
            Ok(true)
        })?;
        if !saved || (edit && matches!(raw,e::Message::Message(m) if m.edit_hide)) {
            return Ok(());
        }
        let out = row["out"] == true;
        // The bus also feeds webhooks. Only share the identity needed to
        // revalidate audio, never contact cards, coordinates or link previews.
        if let Some(media) = row["media"].as_object_mut() {
            media.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "kind" | "source_id" | "ttl_seconds" | "ttl_period"
                )
            });
        }
        self.events.publish(json!({
            "account":self.label,"kind":if edit{"edit"}else{"new"},"chat_id":cid,
            "service":matches!(raw, e::Message::Service(_)),
            "chat_type":chat["chat_type"],"chat_title":chat["title"],"chat_username":chat["username"],
            "msg_id":raw.id(),"topic_id":row["topic_id"],"date_utc":row["date_utc"],
            "sender_id":row["sender_id"],"sender_name":row["sender_name"],"sender_username":row["sender_username"],
            "sender_bot":sender.is_some_and(|s|s["is_bot"]==true),
            "out":out,"addressed":!out && (cid>0 || row["mentioned"]==true),"reply_to_id":row["reply_to_id"],
            "text":row["text"],"media":row["media"],"media_type":row["media"]["kind"],"ttl_period":row["ttl_period"]
        }));
        Ok(())
    }

    fn touch(&self, tx: &Connection, row: &Value, forum: bool) -> Result<()> {
        let chat = row["chat_id"].as_i64().unwrap();
        let id = row["id"].as_i64().unwrap();
        let incoming = row["out"] == false;
        tx.execute(
            "UPDATE chats SET last_msg_id=?3,last_msg_at=?4,last_msg_out=?5,
            unread_count=coalesce(unread_count,0)+(?6 AND ?3>coalesce(read_inbox_max_id,0)),
            history_complete=0 WHERE account=?1 AND chat_id=?2 AND coalesce(last_msg_id,0)<?3",
            params![self.label, chat, id, row["date_utc"], !incoming, incoming],
        )?;
        if forum {
            let topic = row["topic_id"].as_i64();
            let known=tx.execute(
                "UPDATE topics SET
                unread_count=unread_count+(?5 AND ?3>coalesce(read_inbox_max_id,0) AND ?3>coalesce(top_message_id,0)),
                unread_mentions_count=unread_mentions_count+(?5 AND ?7 AND ?3>coalesce(read_inbox_max_id,0) AND ?3>coalesce(top_message_id,0)),
                last_activity_utc=CASE WHEN ?3>coalesce(top_message_id,0) THEN ?4 ELSE last_activity_utc END,
                top_message_id=max(coalesce(top_message_id,0),?3)
                WHERE account=?1 AND chat_id=?2 AND topic_id=?6",
                params![self.label,chat,id,row["date_utc"],incoming,topic,row["mentioned"]==true]
            )?;
            if known == 0 || !row["action"].is_null() {
                tx.execute(
                    "DELETE FROM sync_state WHERE key=?",
                    [self.topics_key(chat)],
                )?;
            } else {
                tx.execute(
                    "UPDATE chats SET (unread_count,unread_mentions_count)=(
                     SELECT sum(unread_count),sum(unread_mentions_count) FROM topics WHERE account=?1 AND chat_id=?2)
                     WHERE account=?1 AND chat_id=?2 AND EXISTS(SELECT 1 FROM sync_state WHERE key=?3 AND value='1')",
                    params![self.label,chat,self.topics_key(chat)]
                )?;
            }
        }
        Ok(())
    }

    fn deleted(&self, channel: Option<i64>, ids: &[i32]) -> Result<()> {
        if channel.is_some_and(|cid| !self.config.visible(cid)) {
            return Ok(());
        }
        // Ordinary dialogs share an ID namespace. A channel never participates
        // in an unscoped deletion, even if its message number happens to match.
        let (groups, known) = self.mirror.update(&self.label, |db, changes| {
            // A direct transcription may exist before the first history page.
            // Its identity is also enough to resolve an ordinary deletion.
            let mut query = db.prepare(
                "WITH ids AS (SELECT value FROM json_each(?3)), candidates AS (
                    SELECT account,chat_id,msg_id FROM messages
                    WHERE account=?1 AND ((?2 IS NULL AND chat_id>?4) OR chat_id=?2)
                    AND msg_id IN ids
                    UNION
                    SELECT account,chat_id,msg_id FROM transcripts
                    WHERE ?2 IS NULL AND account=?1 AND chat_id>?4 AND msg_id IN ids
                )
                SELECT d.msg_id,d.chat_id,CASE WHEN c.is_forum=1 THEN m.topic_id END
                FROM candidates d LEFT JOIN messages m USING(account,chat_id,msg_id)
                LEFT JOIN chats c USING(account,chat_id)
                GROUP BY d.msg_id HAVING count(*)=1",
            )?;
            let known = query
                .query_map(
                    params![self.label, channel, json!(ids), super::channel(1)],
                    |r| {
                        Ok((
                            r.get::<_, i32>(0)?,
                            (r.get::<_, i64>(1)?, r.get::<_, Option<i32>>(2)?),
                        ))
                    },
                )?
                .collect::<rusqlite::Result<HashMap<_, _>>>()?;
            let mut groups = BTreeMap::<i64, Vec<i32>>::new();
            for &id in ids.iter().filter(|&&id| id > 0) {
                let (cid, topic) = known
                    .get(&id)
                    .copied()
                    .unwrap_or((channel.unwrap_or(0), None));
                if !known.contains_key(&id) {
                    // In-flight pages may contain a deletion with no cached peer
                    // or topic. Fence the page even when no event can be exposed.
                    changes.push(match channel {
                        Some(cid) => Change::Message(cid, id),
                        None => Change::UnscopedDelete(id),
                    });
                }
                if self.config.allows(cid, topic) && (cid != 0 || !self.config.restricted()) {
                    groups.entry(cid).or_default().push(id);
                }
            }
            for (&cid, ids) in &groups {
                if cid != 0 {
                    Mirror::mark_deleted(db, changes, &self.label, cid, ids)?;
                }
            }
            Ok((groups, known))
        })?;
        for (cid, ids) in groups {
            let chat = self.known_chat(cid)?;
            for id in ids {
                self.events.publish(json!({"kind":"delete","account":self.label,"chat_id":cid,
                    "msg_id":id,"topic_id":known.get(&id).and_then(|v|v.1),"out":false,"text":"",
                    "chat_type":chat["chat_type"],"chat_title":chat["title"],"chat_username":chat["username"],
                    "date_utc":Utc::now().to_rfc3339()}));
            }
        }
        Ok(())
    }
}
