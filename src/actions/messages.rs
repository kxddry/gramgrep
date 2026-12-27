use super::*;
use delivery::RESTRICTED;
use grammers_client::{message::Message, peer::Peer};
use std::{collections::HashSet, time::Instant};

const MAX_TARGETS: usize = 100;
fn targets(args: &Value, action: &str) -> Result<Vec<i32>> {
    let extra: &[&str] = match action {
        "forward" => &[
            "msg_ids",
            "to_chat",
            "to_topic_id",
            "silent",
            "hide_author",
            "hide_caption",
        ],
        "delete" => &["msg_ids", "revoke"],
        "edit" => &["text", "parse_mode", "link_preview"],
        "pin" => &["silent"],
        "unpin" => &[],
        "vote_poll" => &["options"],
        "click_button" => &["button", "callback_data", "callback_hex"],
        _ => bail!("INVALID_ARGUMENT: unsupported message action"),
    };
    fields(args, &[&["topic_id", "msg_id"][..], extra].concat())?;
    if action == "forward" {
        ensure!(
            !args["to_chat"].is_null(),
            "INVALID_ARGUMENT: forward requires to_chat"
        );
        ensure!(
            args["hide_caption"] != true || args["hide_author"] == true,
            "INVALID_ARGUMENT: hide_caption requires hide_author"
        );
    }
    if !args["msg_id"].is_null() {
        ensure!(
            args["msg_ids"].is_null(),
            "INVALID_ARGUMENT: choose msg_id or msg_ids"
        );
        return Ok(vec![id(&args["msg_id"])?]);
    }
    let list = args["msg_ids"]
        .as_array()
        .context("INVALID_ARGUMENT: message ID required")?;
    ensure!(
        (1..=MAX_TARGETS).contains(&list.len()),
        "INVALID_ARGUMENT: supply 1-100 message IDs"
    );
    let ids = list.iter().map(id).collect::<Result<Vec<_>>>()?;
    ensure!(
        ids.iter().collect::<HashSet<_>>().len() == ids.len(),
        "INVALID_ARGUMENT: duplicate message IDs"
    );
    Ok(ids)
}

async fn fetch(op: &Mutation<'_>, src: Target, ids: &[i32]) -> Result<Vec<Message>> {
    if let [mid] = ids {
        return Ok(vec![
            session::verified(op.app, op.account, src.peer, *mid, src.topic).await?,
        ]);
    }
    // grammers uses channels.getMessages for channels, messages.getMessages for the
    // shared private/group namespace and returns entries in input order.
    op.app.charge(&op.account.label, "history", Some(src.cid))?;
    let rows = op.account.client.get_messages_by_id(src.peer, ids).await?;
    ensure!(
        rows.len() == ids.len(),
        "MESSAGE_NOT_FOUND: incomplete message list"
    );
    rows.into_iter()
        .zip(ids)
        .map(|(row, mid)| {
            let msg = row
                .filter(|m| !matches!(m.raw, e::Message::Empty(_)))
                .context("MESSAGE_NOT_FOUND: missing message")?;
            ensure!(
                msg.id() == *mid && msg.peer_id() == src.peer.id,
                "PEER_MISMATCH: unexpected message"
            );
            // General has no reply header. Target::resolve verified the topic on this peer.
            let actual = record::topic_in(&msg.raw, src.topic.is_some());
            ensure!(
                src.topic.is_none() || src.topic == actual,
                "TOPIC_ACCESS_DENIED: message belongs to another topic"
            );
            op.app.config.require(src.cid, actual)?;
            Ok(msg)
        })
        .collect()
}

fn forwardable(msg: &Message) -> Result<()> {
    ensure!(
        !matches!(&msg.raw, e::Message::Message(m) if m.noforwards),
        "{RESTRICTED}"
    );
    let protected = match msg.peer() {
        Some(Peer::Channel(c)) => c.raw.noforwards,
        Some(Peer::Group(g)) => match &g.raw {
            e::Chat::Channel(c) => c.noforwards,
            e::Chat::Chat(c) => c.noforwards,
            _ => true,
        },
        _ => msg.peer_id().kind() != PeerKind::User,
    };
    ensure!(!protected, "{RESTRICTED}");
    Ok(())
}

async fn dispatch_forward(
    op: &Mutation<'_>,
    src: Target,
    args: &Value,
    ids: Vec<i32>,
) -> Result<Output> {
    let dest = Target::resolve(
        op.app,
        op.account,
        &args["to_chat"],
        optional_id(&args["to_topic_id"])?,
    )
    .await?;
    for msg in fetch(op, src, &ids).await? {
        forwardable(&msg)?;
    }
    // Private chats carry their forwarding policy on userFull, not User.
    if src.peer.id.kind() == PeerKind::User && src.cid != op.account.user_id {
        op.app.charge(&op.account.label, "history", Some(src.cid))?;
        let e::users::UserFull::Full(info) = op
            .account
            .client
            .invoke(&grammers_client::tl::functions::users::GetFullUser {
                id: src.peer.into(),
            })
            .await?;
        let e::UserFull::Full(user) = info.full_user;
        ensure!(user.id == src.cid, "PEER_MISMATCH: unexpected private chat");
        ensure!(
            !user.noforwards_my_enabled && !user.noforwards_peer_enabled,
            "{RESTRICTED}"
        );
    }
    let request = rpc::ForwardMessages {
        from_peer: src.peer.into(),
        to_peer: dest.peer.into(),
        top_msg_id: dest.topic.filter(|t| *t != 1),
        random_id: ids.iter().map(|_| rand::random()).collect(),
        id: ids,
        silent: args["silent"] == true,
        drop_author: args["hide_author"] == true,
        drop_media_captions: args["hide_caption"] == true,
        background: false,
        with_my_score: false,
        noforwards: false,
        allow_paid_floodskip: false,
        from_ephemeral: false,
        reply_to: None,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        video_timestamp: None,
        allow_paid_stars: None,
        suggested_post: None,
    };
    if src.cid != dest.cid {
        op.app.charge(&op.account.label, "write", Some(dest.cid))?;
    }
    let result = op.apply(&request).await?;
    let forwarded =
        delivery::confirm(&result, &request.random_id, dest, delivery::Kind::Forward)?.ids;
    Ok(Output::new(json!({
        "action": "forward", "chat_id":src.cid, "msg_ids":request.id,
        "to_chat":dest.cid, "to_topic_id":dest.topic, "hide_author":request.drop_author,
        "hide_caption":request.drop_media_captions, "forwarded_ids":forwarded
    })))
}

fn edit_body(args: &Value) -> Result<(String, Vec<e::MessageEntity>)> {
    let (text, entities) = crate::compose::format_body(args)?;
    ensure!(
        !text.is_empty(),
        "INVALID_ARGUMENT: edit requires non-empty text"
    );
    Ok((text, entities.unwrap_or_default()))
}

async fn edit(op: &Mutation<'_>, src: Target, mid: i32, args: &Value) -> Result<()> {
    let (text, entities) = edit_body(args)?;
    let started = Instant::now();
    let result = op
        .apply(&rpc::EditMessage {
            peer: src.peer.into(),
            id: mid,
            message: Some(text),
            entities: Some(entities),
            no_webpage: args["link_preview"] == false,
            invert_media: false,
            media: None,
            reply_markup: None,
            schedule_date: None,
            schedule_repeat_period: None,
            quick_reply_shortcut_id: None,
            rich_message: None,
        })
        .await?;
    for update in updates(&result) {
        let raw = match update {
            e::Update::EditMessage(m) => &m.message,
            e::Update::EditChannelMessage(m) => &m.message,
            _ => continue,
        };
        if let e::Message::Message(m) = raw
            && m.id == mid
            && PeerId::from(&m.peer_id) == src.peer.id
            && src
                .topic
                .is_none_or(|tid| Some(tid) == record::topic_in(raw, true))
        {
            let mut row = record::raw(raw);
            if m.out && m.from_id.is_none() && src.peer.id.kind() == PeerKind::User {
                row["sender_id"] = json!(op.account.user_id);
            }
            if let Some(tid) = src.topic {
                row["topic_id"] = json!(tid);
            }
            cache(
                op.app
                    .mirror
                    .upsert_snapshot(&op.account.label, &[row], started),
            );
        }
    }
    Ok(())
}

fn revoke(kind: PeerKind, value: &Value) -> Result<bool> {
    if kind == PeerKind::Channel {
        ensure!(
            *value != false,
            "INVALID_ARGUMENT: channel and supergroup deletion affects everyone"
        );
        Ok(true)
    } else {
        Ok(*value == true)
    }
}

pub(super) async fn run(
    app: &App,
    account: &Account,
    args: &Value,
    tool: &'static str,
    action: &str,
) -> Result<Output> {
    grant(app, tool)?;
    let ids = targets(args, action)?;
    let src = Target::resolve(app, account, &args["chat"], optional_id(&args["topic_id"])?).await?;
    let op = Mutation {
        app,
        account,
        tool,
        action,
        cid: Some(src.cid),
    };
    if action == "forward" {
        return dispatch_forward(&op, src, args, ids).await;
    }
    let started = Instant::now();
    let mut messages = fetch(&op, src, &ids).await?;
    let msg = &mut messages[0];
    let mut data = json!({"action":action,"chat_id":src.cid,"msg_ids":ids});
    match action {
        "delete" => {
            let revoke = revoke(src.peer.id.kind(), &args["revoke"])?;
            if src.peer.id.kind() == PeerKind::Channel {
                op.apply(&channels::DeleteMessages {
                    channel: src.peer.into(),
                    id: ids.clone(),
                })
                .await?;
            } else {
                op.apply(&rpc::DeleteMessages {
                    id: ids.clone(),
                    revoke,
                })
                .await?;
            }
            data["revoked"] = json!(revoke);
            cache(app.mirror.delete(&account.label, src.cid, &ids));
        }
        "edit" => edit(&op, src, msg.id(), args).await?,
        "pin" | "unpin" => {
            let pinned = action == "pin";
            op.apply(&rpc::UpdatePinnedMessage {
                peer: src.peer.into(),
                id: msg.id(),
                unpin: !pinned,
                pm_oneside: false,
                silent: args["silent"] != false,
            })
            .await?;
            data["pinned"] = json!(pinned);
            cache(app.mirror.set_pinned(&account.label, src.cid, &ids, pinned));
        }
        "click_button" => buttons::click(&op, src, msg, args, &mut data).await?,
        "vote_poll" => buttons::vote(&op, src, msg, &args["options"], &mut data, started).await?,
        _ => bail!("INVALID_ARGUMENT: unsupported message action"),
    }
    Ok(Output::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_unique_positive_ids_only() {
        for args in [
            json!({}),
            json!({"msg_ids":[]}),
            json!({"msg_id":1,"msg_ids":[2]}),
            json!({"msg_ids":[1,1]}),
            json!({"msg_ids":[1,0]}),
            json!({"msg_id":-2}),
            json!({"msg_id":true}),
            json!({"msg_id":2147483648_i64}),
            json!({"msg_ids":(1..=101).collect::<Vec<_>>()}),
        ] {
            assert!(targets(&args, "delete").is_err());
        }
        assert_eq!(
            targets(&json!({"msg_ids":[3,1,2]}), "delete").unwrap(),
            [3, 1, 2]
        );
        assert!(targets(&json!({"msg_ids":[3]}), "edit").is_err());
        assert!(targets(&json!({"msg_id":3,"hide_author":false}), "pin").is_err());
        assert!(
            targets(
                &json!({"msg_id":3,"to_chat":10,"hide_caption":true}),
                "forward"
            )
            .is_err()
        );
        assert!(
            targets(
                &json!({"msg_id":3,"to_chat":10,"hide_caption":true,"hide_author":true}),
                "forward"
            )
            .is_ok()
        );
    }

    #[test]
    fn edit_parsing_and_delete_defaults() {
        assert_eq!(
            edit_body(&json!({"text":"**word**","parse_mode":"md"}))
                .unwrap()
                .0,
            "word"
        );
        assert!(edit_body(&json!({"text":"","parse_mode":"plain"})).is_err());
        assert!(!revoke(PeerKind::User, &Value::Null).unwrap());
        assert!(revoke(PeerKind::Channel, &Value::Null).unwrap());
        assert!(revoke(PeerKind::Channel, &json!(false)).is_err());
    }
}
