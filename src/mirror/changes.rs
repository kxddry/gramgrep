use super::*;

/// Live changes that can race a background RPC. Only committed changes are
/// published, in writer order, before another writer can inspect the log.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Change {
    Chat(i64),
    Message(i64, i32),
    UnscopedDelete(i32),
    Transcript(i64, i32, i64, Instant),
    Draft,
}

impl Mirror {
    pub(crate) fn update<T>(
        &self,
        label: &str,
        apply: impl FnOnce(&Connection, &mut Vec<Change>) -> Result<T>,
    ) -> Result<T> {
        let mut db = self.lock()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut changes = vec![];
        let result = apply(&tx, &mut changes)?;
        let mut edits = self
            .edits
            .lock()
            .map_err(|_| anyhow::anyhow!("MIRROR_ERROR: edit log unavailable"))?;
        tx.commit()?;
        let at = Instant::now();
        for change in changes {
            if edits.len() == RECENT_EDITS {
                edits.pop_front();
            }
            edits.push_back(Edit {
                at,
                account: label.to_owned(),
                change,
            });
        }
        Ok(result)
    }

    pub(crate) fn snapshot(
        &self,
        label: &str,
        started: Instant,
        apply: impl FnOnce(&Connection, &BTreeSet<Change>) -> Result<()>,
    ) -> Result<()> {
        let mut db = self.lock()?;
        let changed = self.changes_since(label, started)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        apply(&tx, &changed)?;
        tx.commit()?;
        Ok(())
    }

    // Call while holding the writer so no commit can race this check.
    pub(super) fn changes_since(&self, label: &str, started: Instant) -> Result<BTreeSet<Change>> {
        let edits = self
            .edits
            .lock()
            .map_err(|_| anyhow::anyhow!("MIRROR_ERROR: edit log unavailable"))?;
        // A wrapped log cannot prove the freshness of any part of the RPC,
        // including its negative results (missing pins, topics, dialogs).
        ensure!(
            edits.len() < RECENT_EDITS || edits[0].at < started,
            "STALE_SNAPSHOT: live update log wrapped, retry the read"
        );
        Ok(edits
            .iter()
            .rev()
            .take_while(|entry| entry.at >= started)
            .filter(|entry| entry.account == label)
            .map(|entry| entry.change)
            .collect())
    }

    pub(crate) fn set_pinned(
        &self,
        label: &str,
        chat: i64,
        ids: &[i32],
        pinned: bool,
    ) -> Result<()> {
        self.update(label, |db, changes| {
            db.execute(
                "UPDATE messages SET is_pinned=? WHERE account=? AND chat_id=? AND is_deleted=0
                        AND msg_id IN (SELECT value FROM json_each(?))",
                params![pinned, label, chat, json!(ids)],
            )?;
            changes.extend(ids.iter().map(|&id| Change::Message(chat, id)));
            Ok(())
        })
    }

    pub(crate) fn save_topics(
        &self,
        label: &str,
        cid: i64,
        rows: &[Value],
        complete: bool,
        started: Instant,
    ) -> Result<()> {
        self.snapshot(label, started, |db, changes| {
            if changes.contains(&Change::Chat(cid)) {
                return Ok(());
            }
            if complete {
                db.execute("DELETE FROM topics WHERE account=? AND chat_id=?", params![label,cid])?;
            }
            for row in rows {
                let tid = row["id"].as_i64().context("INVALID_TOPIC: missing topic ID")?;
                upsert(db, "topics",
                    &[("account", label.to_owned().into()), ("chat_id", cid.into()), ("topic_id", tid.into())],
                    row)?;
            }
            db.execute(
                "INSERT OR REPLACE INTO sync_state(key,value,updated_at) VALUES(?,?,datetime('now'))",
                params![format!("topics:{label}:{cid}"), if complete { "1" } else { "0" }])?;
            if complete {
                db.execute("UPDATE chats SET (unread_count,unread_mentions_count,unread_reactions_count)=(
                    SELECT coalesce(sum(unread_count),0),coalesce(sum(unread_mentions_count),0),coalesce(sum(unread_reactions_count),0)
                    FROM topics WHERE account=?1 AND chat_id=?2) WHERE account=?1 AND chat_id=?2", params![label,cid])?;
            }
            Ok(())
        })
    }
}
