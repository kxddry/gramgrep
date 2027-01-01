use super::*;
use Action::{CancelScheduled, SendScheduledNow};
use grammers_client::tl::{Deserializable, Serializable};
use std::time::Duration;

fn entry(account: &Account, action: Action) -> Entry<'_> {
    Entry {
        account,
        action,
        target: Target::offline(PeerId::channel(10).unwrap(), Some(3)),
        scheduled_id: 42,
    }
}

fn peer(channel_id: i64) -> e::Peer {
    t::PeerChannel { channel_id }.into()
}

fn message(channel: i64, topic: i32, id: i32) -> e::Message {
    let mut m = record::tests::fixture(peer(channel), id);
    if topic != 1 {
        let mut h = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
        h.forum_topic = true;
        h.reply_to_msg_id = Some(topic);
        m.reply_to = Some(h.into());
    }
    m.into()
}

fn queue(messages: Vec<e::Message>) -> Messages {
    t::messages::Messages {
        messages,
        chats: vec![],
        users: vec![],
        topics: vec![],
    }
    .into()
}

fn removal(channel: i64, messages: Vec<i32>, sent_messages: Option<Vec<i32>>) -> e::Update {
    t::UpdateDeleteScheduledMessages {
        peer: peer(channel),
        messages,
        sent_messages,
    }
    .into()
}

fn published(channel: i64, topic: i32, mid: i32) -> e::Update {
    let mut raw = message(channel, topic, mid);
    if let e::Message::Message(m) = &mut raw {
        m.from_scheduled = true;
    }
    t::UpdateNewChannelMessage {
        message: raw,
        pts: 1,
        pts_count: 1,
    }
    .into()
}

fn response(updates: Vec<e::Update>) -> e::Updates {
    t::Updates {
        updates,
        users: vec![],
        chats: vec![],
        date: 0,
        seq: 0,
    }
    .into()
}

#[tokio::test]
async fn strict_queue_fields_and_grants_precede_rpc() -> Result<()> {
    let (_dir, app, account) =
        offline("TELEGRAM_EXPOSED_TOOLS=message_action\nTELEGRAM_ALLOWED_CHAT_IDS=7").await?;
    for (input, code) in [
        (
            json!({"action":"cancel_scheduled","chat":7,"scheduled_id":1}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"action":"send_scheduled_now","account":"default","chat":7,"scheduled_id":0}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"action":"cancel_scheduled","account":"other","chat":7,"scheduled_id":1}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"action":"delete","account":"default","chat":7,"scheduled_id":1,"msg_id":1}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"action":"cancel_scheduled","account":"default","chat":7,"msg_id":1}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"action":"cancel_scheduled","account":"default","chat":7,"scheduled_id":1,"revoke":false}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"action":"send_scheduled_now","account":"default","chat":7,"scheduled_id":1,"msg_ids":[1]}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"action":"send_scheduled_now","account":"default","chat":7,"scheduled_id":1}),
            "TOOL_DISABLED",
        ),
        (
            json!({"action":"cancel_scheduled","account":"default","chat":8,"scheduled_id":1}),
            "ACCESS_DENIED",
        ),
    ] {
        let args = serde_json::from_value(input)?;
        let err = message_action(&app, &account, &args).await.err().unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], code);
    }
    assert_eq!(app.limits.snapshot(), json!({}));
    assert!(!app.config.data_dir.join("audit.jsonl").exists());
    Ok(())
}

#[tokio::test]
async fn missing_or_mismatched_entry_never_dispatches() -> Result<()> {
    let (_dir, app, account) = offline("TELEGRAM_EXPOSED_TOOLS=message_action,send").await?;
    for (rows, code) in [
        (vec![], "SCHEDULED_MESSAGE_UNAVAILABLE"),
        (
            vec![message(10, 3, 42), message(10, 3, 42)],
            "SCHEDULED_MESSAGE_UNAVAILABLE",
        ),
        (vec![message(11, 3, 42)], "PEER_MISMATCH"),
        (vec![message(10, 3, 43)], "PEER_MISMATCH"),
        (vec![message(10, 4, 42)], "TOPIC_ACCESS_DENIED"),
        (vec![message(10, 1, 42)], "TOPIC_ACCESS_DENIED"),
    ] {
        for action in [CancelScheduled, SendScheduledNow] {
            let err = entry(&account, action)
                .change(&app, queue(rows.clone()), async {
                    panic!("unverified queue entry reached a mutation")
                })
                .await
                .err()
                .unwrap();
            let error = crate::failure(&err);
            assert_eq!(error["error"]["code"], code);
            if code == "SCHEDULED_MESSAGE_UNAVAILABLE" {
                assert_eq!(error["error"]["detail"]["delivery_state"], "unknown");
            }
        }
    }
    assert_eq!(app.limits.snapshot(), json!({}));
    assert!(!app.config.data_dir.join("audit.jsonl").exists());
    Ok(())
}

#[test]
fn sent_ids_are_per_peer_and_index_even_if_cancellation_loses_race() -> Result<()> {
    let account = Account::offline("work", 7);
    let result = response(vec![
        removal(11, vec![42], Some(vec![76])),
        published(10, 3, 42),
        published(10, 3, 77),
        removal(10, vec![13, 42], Some(vec![42, 77])),
    ]);
    for action in [SendScheduledNow, CancelScheduled] {
        let data = entry(&account, action).confirm(&result)?.data;
        assert_eq!(data["delivery_state"], "sent");
        assert_eq!(data["message_id"], 77);
        assert_eq!(data["scheduled_id"], 42);
        assert_eq!(data["topic_id"], 3);
        assert_eq!(data["account"], "work");
        assert_eq!(data["warning"].is_string(), action == CancelScheduled);
    }
    Ok(())
}

#[test]
fn ambiguous_updates_do_not_confirm_publication() {
    let account = Account::offline("work", 7);
    let send = entry(&account, SendScheduledNow);
    let valid = removal(10, vec![42], Some(vec![77]));
    for updates in [
        vec![],
        vec![published(10, 3, 42)],
        vec![removal(10, vec![42], None)],
        vec![removal(11, vec![42], Some(vec![77]))],
        vec![removal(10, vec![42, 42], Some(vec![75, 77]))],
        vec![removal(10, vec![42, 43], Some(vec![77, 77]))],
        vec![removal(10, vec![42], Some(vec![]))],
        vec![removal(10, vec![42], Some(vec![0]))],
        vec![valid.clone(), valid.clone()],
        vec![valid.clone(), published(11, 3, 77)],
        vec![valid, published(10, 4, 77)],
    ] {
        let err = send.confirm(&response(updates)).err().unwrap();
        let result = crate::failure(&err);
        assert_eq!(result["error"]["code"], "SEND_UNCONFIRMED");
        assert_eq!(result["error"]["detail"]["delivery_state"], "unknown");
        assert_eq!(result["error"]["detail"]["scheduled_id"], 42);
        assert!(result["error"]["detail"].get("message_id").is_none());
    }
    let cancel = entry(&account, CancelScheduled);
    let conflict = response(vec![removal(10, vec![42], None), published(10, 3, 77)]);
    let err = cancel.confirm(&conflict).err().unwrap();
    assert_eq!(crate::failure(&err)["error"]["code"], "WRITE_UNCONFIRMED");
}

#[tokio::test]
async fn confirmed_cancellation_does_not_touch_live_ids() -> Result<()> {
    let (_dir, app, account) = offline("TELEGRAM_EXPOSED_TOOLS=message_action").await?;
    let cancel = entry(&account, CancelScheduled);
    let live_chat = cancel.target.cid;
    app.mirror.upsert_messages(
        &account.label,
        &[json!({"chat_id":live_chat,"id":42,"topic_id":3,"text":"live"})],
    )?;
    let data = app
        .audited(cancel.change(&app, queue(vec![message(10, 3, 42)]), async {
            Ok(response(vec![removal(10, vec![42], None)]))
        }))
        .await?
        .data;
    assert_eq!(data["delivery_state"], "cancelled");
    assert_eq!(data["scheduled_id"], 42);
    assert!(data.get("message_id").is_none());
    let intact = app.mirror.lock()?.query_row(
        "SELECT text FROM messages WHERE account=? AND chat_id=? AND msg_id=42 AND is_deleted=0",
        (&account.label, live_chat),
        |r| r.get::<_, String>(0),
    )?;
    assert_eq!(intact, "live");
    let audit = std::fs::read_to_string(app.config.data_dir.join("audit.jsonl"))?;
    let events = audit
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<Vec<Value>, _>>()?;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["action"], "cancel_scheduled");
    assert_eq!(events[0]["chat_id"], live_chat);
    assert_eq!(events[1]["ok"], true);
    Ok(())
}

#[tokio::test]
async fn only_remaining_queue_entries_are_dispatched() -> Result<()> {
    let (_dir, app, account) = offline("TELEGRAM_EXPOSED_TOOLS=message_action,send").await?;
    let mut dispatched = Vec::new();
    // The same queue ID can exist in every chat. Fifty entries have already
    // left the queue and three should be published immediately.
    for channel in 1..=53 {
        let target = Target::offline(PeerId::channel(channel).unwrap(), Some(3));
        let job = Entry {
            target,
            ..entry(&account, SendScheduledNow)
        };
        let pending = channel > 50;
        let rows = if pending {
            vec![message(channel, 3, 42)]
        } else {
            vec![]
        };
        let result = job
            .change(&app, queue(rows), async {
                dispatched.push(channel);
                Ok(response(vec![removal(channel, vec![42], Some(vec![77]))]))
            })
            .await;
        if pending {
            let data = result?.data;
            assert_eq!(data["chat_id"], target.cid);
            assert_eq!(data["message_id"], 77);
        } else {
            let err = crate::failure(&result.err().unwrap());
            assert_eq!(err["error"]["detail"]["delivery_state"], "unknown");
        }
    }
    assert_eq!(dispatched, [51, 52, 53]);
    Ok(())
}

#[tokio::test]
async fn disconnect_and_racing_removal_never_retry() -> Result<()> {
    let (_dir, app, account) = offline("TELEGRAM_EXPOSED_TOOLS=message_action,send").await?;
    for (failure, code) in [
        (InvocationError::Dropped("offline"), "SEND_UNCONFIRMED"),
        (
            InvocationError::Rpc(
                t::RpcError {
                    error_code: 400,
                    error_message: "MESSAGE_ID_INVALID".into(),
                }
                .into(),
            ),
            "MESSAGE_ID_INVALID",
        ),
        (
            InvocationError::Rpc(
                t::RpcError {
                    error_code: 420,
                    error_message: "FLOOD_WAIT_3".into(),
                }
                .into(),
            ),
            "FLOOD_WAIT",
        ),
    ] {
        let mut calls = 0;
        let result = entry(&account, SendScheduledNow)
            .change(&app, queue(vec![message(10, 3, 42)]), async {
                calls += 1;
                Err(failure)
            })
            .await;
        let err = crate::failure(&result.err().unwrap());
        assert_eq!(calls, 1);
        assert_eq!(err["error"]["code"], code);
        assert_eq!(err["error"]["detail"]["delivery_state"], "unknown");
        assert_eq!(err["error"]["detail"]["scheduled_id"], 42);
        if code == "FLOOD_WAIT" {
            assert_eq!(err["error"]["retry_after_sec"], 3);
        }
    }
    Ok(())
}

#[tokio::test]
async fn dispatch_deadline_preserves_queue_identity() -> Result<()> {
    let (_dir, app, account) = offline("TELEGRAM_EXPOSED_TOOLS=message_action,send").await?;
    for (action, code) in [
        (SendScheduledNow, "SEND_UNCONFIRMED"),
        (CancelScheduled, "WRITE_UNCONFIRMED"),
    ] {
        let op = entry(&account, action).change(
            &app,
            queue(vec![message(10, 3, 42)]),
            std::future::pending(),
        );
        let err = crate::audit::with_deadline(Duration::from_millis(5), app.audited(op))
            .await
            .err()
            .unwrap();
        let result = crate::failure(&err);
        assert_eq!(result["error"]["code"], code);
        let detail = &result["error"]["detail"];
        assert_eq!(detail["delivery_state"], "unknown");
        assert_eq!(detail["scheduled_id"], 42);
        assert_eq!(detail["action"], action.as_str());
        assert_eq!(detail["account"], account.label);
    }
    Ok(())
}
