use super::*;

const TOPIC_PAGES: usize = 20;

impl Pass<'_> {
    pub(super) async fn forums(&self, targets: &[Target], rotation: &mut Rotation) {
        let mut forums: Vec<_> = targets
            .iter()
            .filter(|t| t.chat["is_forum"] == true)
            .collect();
        forums.sort_by_key(|t| (rotation.forums.get(&t.cid), t.priority));
        let mut left = TOPIC_PAGES;
        for t in forums {
            if left == 0 {
                break;
            }
            let result = self.forum(t, &mut left).await;
            if result
                .as_ref()
                .is_err_and(|e| e.is::<crate::rate::Limited>())
            {
                break;
            }
            rotation.forums.insert(t.cid, Started::now());
            if result.is_err() {
                tracing::warn!("Forum refresh incomplete");
            }
        }
    }

    async fn forum(&self, t: &Target, left: &mut usize) -> Result<()> {
        let cid = t.cid;
        let mut topics = Vec::new();
        let mut seen = HashSet::new();
        let mut complete = false;
        let mut offset = (0, 0, 0);
        let mut accurate = self.app.config.allows(cid, None);
        while *left > 0 {
            let started = Started::now();
            let e::messages::ForumTopics::Topics(page) = self
                .rpc(
                    "sync_topics",
                    rpc::GetForumTopics {
                        peer: t.peer.into(),
                        q: None,
                        offset_date: offset.0,
                        offset_id: offset.1,
                        offset_topic: offset.2,
                        limit: PAGE,
                    },
                )
                .await?;
            *left -= 1;
            let mut rows = Vec::new();
            let before = seen.len();
            let mut next = None;
            for topic in page.topics {
                let fresh = seen.insert(topic.id());
                let e::ForumTopic::Topic(x) = topic else {
                    continue;
                };
                ensure!(
                    record::signed(&x.peer) == cid,
                    "PEER_MISMATCH: unexpected forum topic"
                );
                let top = page
                    .messages
                    .iter()
                    .find(|m| m.id() == x.top_message && record::chat_id(m) == Some(cid));
                let activity = top.and_then(date);
                let anchor = if page.order_by_create_date {
                    Some(x.date)
                } else {
                    activity
                };
                next = anchor.map(|date| (date, x.top_message, x.id));
                if !fresh || !self.app.config.allows(cid, Some(x.id)) {
                    continue;
                }
                accurate &= !x.short;
                let muted = mute_until(&x.notify_settings).unwrap_or(t.chat["is_muted"] == true);
                topics.push(json!({"id":x.id,"title":record::name(&x.title),"is_pinned":x.pinned,"is_closed":x.closed,
                    "is_hidden":x.hidden,"is_muted":muted,"top_message_id":x.top_message,"unread_count":x.unread_count,
                    "unread_mentions_count":x.unread_mentions_count,"unread_reactions_count":x.unread_reactions_count,
                    "read_inbox_max_id":x.read_inbox_max_id,"last_activity_utc":activity.map(record::iso)}));
                if activity.is_some_and(|date| i64::from(date) >= self.cutoff)
                    && let Some(row) = top.and_then(|m| self.sink.message(&t.chat, m))
                    && row["topic_id"] == x.id
                {
                    rows.push(row);
                }
            }
            if !rows.is_empty() {
                self.store(move |sink| sink.mirror.upsert_snapshot(&sink.label, &rows, started))
                    .await?;
            }
            if seen.len() >= page.count as usize {
                complete = accurate;
                break;
            }
            let Some(cursor) = next.filter(|v| *v != offset && seen.len() > before) else {
                break;
            };
            offset = cursor;
        }
        self.store(move|sink|{
            dialogs::topic_snapshot(&sink.mirror,&sink.label,cid,&topics,complete)?;
            if complete {
                sink.mirror.lock()?.execute("UPDATE chats SET (unread_count,unread_mentions_count,unread_reactions_count)=(
                    SELECT coalesce(sum(unread_count),0),coalesce(sum(unread_mentions_count),0),coalesce(sum(unread_reactions_count),0)
                    FROM topics WHERE account=?1 AND chat_id=?2) WHERE account=?1 AND chat_id=?2",params![sink.label,cid])?;
            }
            Ok(())
        }).await
    }
}
