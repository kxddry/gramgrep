use super::*;
use rusqlite::params;

const MAX_READ_PAGES: usize = 8;

fn requested(args: &Value) -> Result<(Vec<&str>, Option<i32>)> {
    let parts = if args["what"].is_null() {
        vec!["history"]
    } else {
        let values = args["what"]
            .as_array()
            .context("INVALID_ARGUMENT: what must be an array")?;
        ensure!(
            !values.is_empty(),
            "INVALID_ARGUMENT: select at least one receipt"
        );
        let mut parts = Vec::new();
        for v in values {
            let part = v.as_str().unwrap_or_default();
            ensure!(
                matches!(part, "history" | "mentions" | "reactions") && !parts.contains(&part),
                "INVALID_ARGUMENT: choose history, mentions and reactions once each"
            );
            parts.push(part);
        }
        parts
    };
    let max_id = optional_id(&args["max_id"])?;
    ensure!(
        max_id.is_none() || parts.contains(&"history"),
        "INVALID_ARGUMENT: max_id only applies to history"
    );
    Ok((parts, max_id))
}

async fn read_limit(op: &Mutation<'_>, chat: Target, explicit: Option<i32>) -> Result<i32> {
    if let Some(mid) = explicit {
        session::verified(op.app, op.account, chat.peer, mid, chat.topic).await?;
        return Ok(mid);
    }
    let top = if chat.topic.is_some() {
        chat.topic_top
    } else {
        op.app
            .charge(&op.account.label, "dialogs", Some(chat.cid))?;
        let e::messages::PeerDialogs::Dialogs(page) = op
            .account
            .client
            .invoke(&rpc::GetPeerDialogs {
                peers: vec![
                    t::InputDialogPeer {
                        peer: chat.peer.into(),
                    }
                    .into(),
                ],
            })
            .await?;
        page.dialogs.iter().find_map(|dialog| match dialog {
            e::Dialog::Dialog(d) if PeerId::from(&d.peer) == chat.peer.id => Some(d.top_message),
            _ => None,
        })
    };
    top.filter(|mid| *mid > 0)
        .context("MESSAGE_NOT_FOUND: cannot verify latest message, specify max_id")
}

async fn read(op: &Mutation<'_>, chat: Target, part: &str, max_id: Option<i32>) -> Result<()> {
    if part == "history" {
        let max_id = max_id.context("MESSAGE_NOT_FOUND: missing history limit")?;
        return op
            .app
            .audited(async {
                if let Some(topic) = chat.topic {
                    op.toggle(&rpc::ReadDiscussion {
                        peer: chat.peer.into(),
                        msg_id: topic,
                        read_max_id: max_id,
                    })
                    .await?;
                } else if chat.peer.id.kind() == PeerKind::Channel {
                    op.toggle(&channels::ReadHistory {
                        channel: chat.peer.into(),
                        max_id,
                    })
                    .await?;
                } else {
                    op.apply(&rpc::ReadHistory {
                        peer: chat.peer.into(),
                        max_id,
                    })
                    .await?;
                }
                Ok(())
            })
            .await;
    }
    for _ in 0..MAX_READ_PAGES {
        let peer = chat.peer.into();
        let top_msg_id = chat.topic;
        let e::messages::AffectedHistory::History(result) = op
            .app
            .audited(async {
                match part {
                    "mentions" => op.apply(&rpc::ReadMentions { peer, top_msg_id }).await,
                    "reactions" => {
                        op.apply(&rpc::ReadReactions {
                            peer,
                            top_msg_id,
                            saved_peer_id: None,
                        })
                        .await
                    }
                    _ => bail!("INVALID_ARGUMENT: unknown receipt"),
                }
            })
            .await?;
        if result.offset == 0 {
            return Ok(());
        }
    }
    bail!("READ_INCOMPLETE: more Telegram pages remain")
}

// Apply only fully acknowledged parts. A sparse local history cannot establish a
// new unread count for a partially-read topic, so invalidate the cached snapshot.
fn patch(
    mirror: &crate::mirror::Mirror,
    label: &str,
    cid: i64,
    topic: Option<i32>,
    part: &str,
    max_id: Option<i32>,
) -> Result<()> {
    mirror.update(label, |tx, changes| {
        changes.push(Change::Chat(cid));
        let key = format!("topics:{label}:{cid}");
        let column = match part {
            "history" => "unread_count",
            "mentions" => "unread_mentions_count",
            "reactions" => "unread_reactions_count",
            _ => bail!("INVALID_ARGUMENT: unknown receipt"),
        };
        if part == "history" {
            let mid = max_id.context("MESSAGE_NOT_FOUND: missing history limit")?;
            tx.execute(
                "DELETE FROM sync_state WHERE key=?1 AND EXISTS (
                SELECT 1 FROM topics WHERE account=?2 AND chat_id=?3 AND (?4 IS NULL OR topic_id=?4)
                AND unread_count>0 AND coalesce(read_inbox_max_id,0)<?5
                AND (top_message_id IS NULL OR top_message_id>?5))",
                params![key, label, cid, topic, mid],
            )?;
            tx.execute(
                "UPDATE topics SET read_inbox_max_id=max(coalesce(read_inbox_max_id,0),?1),
                unread_count=CASE WHEN top_message_id<=?1 THEN 0 ELSE unread_count END
                WHERE account=?2 AND chat_id=?3 AND (?4 IS NULL OR topic_id=?4)",
                params![mid, label, cid, topic],
            )?;
            if topic.is_none() {
                tx.execute("UPDATE chats SET read_inbox_max_id=max(coalesce(read_inbox_max_id,0),?1),unread_mark=0,
                    unread_count=CASE WHEN last_msg_id<=?1 THEN 0 ELSE unread_count END
                    WHERE account=?2 AND chat_id=?3", params![mid,label,cid])?;
            }
        } else {
            tx.execute(&format!("UPDATE topics SET {column}=0 WHERE account=?1 AND chat_id=?2 AND (?3 IS NULL OR topic_id=?3)"),
                params![label,cid,topic])?;
            if topic.is_none() {
                tx.execute(
                    &format!("UPDATE chats SET {column}=0 WHERE account=? AND chat_id=?"),
                    params![label, cid],
                )?;
            }
        }
        if let Some(tid) = topic {
            tx.execute(
                "DELETE FROM sync_state WHERE key=? AND NOT EXISTS (
                SELECT 1 FROM topics WHERE account=? AND chat_id=? AND topic_id=?)",
                params![key, label, cid, tid],
            )?;
            tx.execute(&format!("UPDATE chats SET {column}=(
                SELECT coalesce(sum({column}),0) FROM topics WHERE account=?1 AND chat_id=?2)
                WHERE account=?1 AND chat_id=?2 AND EXISTS (SELECT 1 FROM sync_state WHERE key=?3 AND value='1')"),
                params![label,cid,key])?;
        }
        Ok(())
    })
}

fn partial(
    error: anyhow::Error,
    parts: &[&str],
    completed: usize,
    max_id: Option<i32>,
) -> anyhow::Error {
    let (done, pending) = parts.split_at(completed);
    with_detail(
        error,
        json!({"completed":done,"pending":pending,"max_id":max_id}),
    )
}

pub(super) async fn mark_read(
    op: &Mutation<'_>,
    chat: Target,
    args: &Value,
    data: &mut Value,
) -> Result<()> {
    let (parts, requested) = requested(args)?;
    let max_id = if parts.contains(&"history") {
        Some(read_limit(op, chat, requested).await?)
    } else {
        None
    };
    for (i, part) in parts.iter().enumerate() {
        let action = format!("mark_read_{part}");
        let receipt = Mutation {
            action: &action,
            ..*op
        };
        if let Err(error) = read(&receipt, chat, part, max_id).await {
            return Err(partial(error, &parts, i, max_id));
        }
        op.inbox_change(patch(
            &op.app.mirror,
            &op.account.label,
            chat.cid,
            chat.topic,
            part,
            max_id,
        ));
    }
    data["completed"] = json!(parts);
    data["max_id"] = json!(max_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_receipts_keep_flood_wait_and_pending_parts() {
        let rpc = grammers_client::sender::RpcError {
            code: 420,
            name: "FLOOD_WAIT".into(),
            value: Some(7),
            caused_by: None,
        };
        let err = partial(
            InvocationError::Rpc(rpc).into(),
            &["history", "mentions", "reactions"],
            1,
            Some(99),
        );
        let result = crate::failure(&err);
        assert_eq!(result["error"]["retry_after_sec"], 7);
        assert_eq!(
            result["error"]["detail"],
            json!({"completed":["history"],"pending":["mentions","reactions"],"max_id":99})
        );
    }

    #[test]
    fn history_only_accepts_a_verified_positive_limit() {
        assert_eq!(requested(&json!({})).unwrap(), (vec!["history"], None));
        for bad in [
            json!({"what":[]}),
            json!({"what":["mentions","mentions"]}),
            json!({"what":["all"]}),
            json!({"what":["reactions"],"max_id":7}),
            json!({"max_id":0}),
        ] {
            assert!(requested(&bad).is_err());
        }
    }

    #[test]
    fn receipt_preserves_unrelated_topics_and_incomplete_counts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mirror = crate::mirror::Mirror::open(dir.path())?;
        mirror.upsert_chat(
            "a",
            &json!({"id":7,"unread_count":7,"unread_mentions_count":3,"is_forum":true}),
        )?;
        mirror.lock()?.execute_batch("
            INSERT INTO topics(account,chat_id,topic_id,top_message_id,unread_count,unread_mentions_count)
                VALUES ('a',7,1,55,2,1),('a',7,3,44,5,2);
            INSERT INTO sync_state VALUES ('topics:a:7','1',datetime('now'));")?;
        patch(&mirror, "a", 7, Some(3), "history", Some(44))?;
        patch(&mirror, "a", 7, Some(3), "mentions", None)?;
        let counts = || -> Result<(i32, i32)> {
            Ok(mirror.lock()?.query_row("SELECT unread_count,unread_mentions_count FROM chats WHERE account='a' AND chat_id=7", [],
                |row|Ok((row.get(0)?,row.get(1)?)))?)
        };
        assert_eq!(counts()?, (2, 1));
        patch(&mirror, "a", 7, Some(1), "history", Some(54))?;
        assert_eq!(counts()?, (2, 1));
        assert_eq!(
            mirror.lock()?.query_row(
                "SELECT count(*) FROM sync_state WHERE key='topics:a:7'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        Ok(())
    }
}
