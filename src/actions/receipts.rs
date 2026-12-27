use super::*;
use rusqlite::params;

const MAX_READ_PAGES: usize = 8;

fn requested(args: &Triage) -> Result<(&[What], Option<i32>)> {
    let parts = args.what.as_deref().unwrap_or(&[What::History]);
    ensure!(
        !parts.is_empty(),
        "INVALID_ARGUMENT: select at least one receipt"
    );
    for (index, part) in parts.iter().enumerate() {
        ensure!(
            !parts[..index].contains(part),
            "INVALID_ARGUMENT: choose history, mentions and reactions once each"
        );
    }
    let max_id = optional_id(args.max_id)?;
    ensure!(
        max_id.is_none() || parts.contains(&What::History),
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

async fn read_page(
    op: &Mutation<'_>,
    chat: Target,
    part: What,
    max_id: Option<i32>,
) -> Result<i32> {
    let peer = chat.peer.into();
    let top_msg_id = chat.topic;
    let e::messages::AffectedHistory::History(result) = match part {
        What::History => {
            let max_id = max_id.context("MESSAGE_NOT_FOUND: missing history limit")?;
            if let Some(topic) = chat.topic {
                op.toggle(&rpc::ReadDiscussion {
                    peer,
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
                op.apply(&rpc::ReadHistory { peer, max_id }).await?;
            }
            return Ok(0);
        }
        What::Mentions => op.apply(&rpc::ReadMentions { peer, top_msg_id }).await?,
        What::Reactions => {
            op.apply(&rpc::ReadReactions {
                peer,
                top_msg_id,
                saved_peer_id: None,
            })
            .await?
        }
    };
    Ok(result.offset)
}

async fn read(op: &Mutation<'_>, chat: Target, part: What, max_id: Option<i32>) -> Result<()> {
    for _ in 0..MAX_READ_PAGES {
        let offset = op.app.audited(read_page(op, chat, part, max_id)).await?;
        if offset == 0 {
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
    part: What,
    max_id: Option<i32>,
) -> Result<()> {
    mirror.update(label, |tx, changes| {
        changes.push(Change::Chat(cid));
        let key = format!("topics:{label}:{cid}");
        let column = match part {
            What::History => "unread_count",
            What::Mentions => "unread_mentions_count",
            What::Reactions => "unread_reactions_count",
        };
        if part == What::History {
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
    parts: &[What],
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
    args: &Triage,
    data: &mut Value,
) -> Result<()> {
    let (parts, requested) = requested(args)?;
    let max_id = if parts.contains(&What::History) {
        Some(read_limit(op, chat, requested).await?)
    } else {
        None
    };
    for (i, &part) in parts.iter().enumerate() {
        let receipt = Mutation {
            operation: Operation::Receipt(part),
            ..*op
        };
        if let Err(error) = read(&receipt, chat, part, max_id).await {
            return Err(partial(error, parts, i, max_id));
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

    #[tokio::test]
    async fn failed_receipt_stops_at_first_part_and_preserves_audit_name() -> Result<()> {
        let (_dir, app, account) = offline("TELEGRAM_EXPOSED_TOOLS=triage").await?;
        let args = serde_json::from_value(json!({
            "action":"mark_read","chat":7,"what":["reactions","mentions"]
        }))?;
        let err = app
            .audited(triage(&app, &account, &args))
            .await
            .err()
            .unwrap();
        let error = crate::failure(&err);
        assert_eq!(error["error"]["code"], "WRITE_UNCONFIRMED");
        assert_eq!(
            error["error"]["detail"],
            json!({
                "completed":[], "pending":["reactions","mentions"], "max_id":null
            })
        );
        let log = std::fs::read_to_string(app.config.data_dir.join("audit.jsonl"))?;
        let rows: Vec<Value> = log
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["tool"], "triage");
        assert_eq!(rows[0]["action"], "mark_read_reactions");
        assert_eq!(rows[0]["chat_id"], 7);
        assert_eq!(rows[0]["id"], rows[1]["id"]);
        assert!(rows[0]["ok"].is_null());
        assert_eq!(rows[1]["ok"], false);
        Ok(())
    }

    #[test]
    fn incomplete_receipts_keep_flood_wait_and_pending_parts() {
        let rpc = grammers_client::sender::RpcError {
            code: 420,
            name: "FLOOD_WAIT".into(),
            value: Some(7),
            caused_by: None,
        };
        let err = partial(
            delivery::write_error(InvocationError::Rpc(rpc)),
            &[What::History, What::Mentions, What::Reactions],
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
        let args = serde_json::from_value(json!({"action":"mark_read"})).unwrap();
        assert_eq!(
            requested(&args).unwrap(),
            ([What::History].as_slice(), None)
        );
        assert!(
            serde_json::from_value::<Triage>(json!({"action":"mark_read","what":["all"]})).is_err()
        );
        for bad in [
            json!({"action":"mark_read","what":[]}),
            json!({"action":"mark_read","what":["mentions","mentions"]}),
            json!({"action":"mark_read","what":["reactions"],"max_id":7}),
            json!({"action":"mark_read","max_id":0}),
        ] {
            let args = serde_json::from_value(bad).unwrap();
            assert!(requested(&args).is_err());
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
        patch(&mirror, "a", 7, Some(3), What::History, Some(44))?;
        patch(&mirror, "a", 7, Some(3), What::Mentions, None)?;
        let counts = || -> Result<(i32, i32)> {
            Ok(mirror.lock()?.query_row("SELECT unread_count,unread_mentions_count FROM chats WHERE account='a' AND chat_id=7", [],
                |row|Ok((row.get(0)?,row.get(1)?)))?)
        };
        assert_eq!(counts()?, (2, 1));
        patch(&mirror, "a", 7, Some(1), What::History, Some(54))?;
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
