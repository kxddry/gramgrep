use super::*;
use grammers_client::{message::Message, parsers, peer::Peer};
use std::collections::{HashMap, HashSet};

const MAX_TARGETS: usize = 100;
const UNCONFIRMED: &str =
    "SEND_UNCONFIRMED: delivery unknown. Check the destination before retrying.";
const RESTRICTED: &str = "FORWARD_RESTRICTED: Telegram has disabled forwarding for this content";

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

pub(super) fn send_error(err: anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<InvocationError>() {
        None => err, // local rate/audit rejection, never dispatched
        Some(e) if e.is("CHAT_FORWARDS_RESTRICTED") => anyhow::anyhow!(RESTRICTED),
        Some(InvocationError::Rpc(rpc))
            if (300..500).contains(&rpc.code)
                && !rpc.is("RANDOM_ID_DUPLICATE")
                && !rpc.is("*TIMEOUT")
                && !rpc.is("*TIMED_OUT") =>
        {
            err
        }
        _ => with_detail(anyhow::anyhow!(UNCONFIRMED), json!({"delivery":"unknown"})),
    }
}

/// New-message updates can include unrelated sends. Only random IDs from this
/// request establish the order, including for albums with shuffled updates.
pub(super) fn confirmed(result: &e::Updates, random_ids: &[i64]) -> Result<Vec<i32>> {
    if let e::Updates::UpdateShortSentMessage(s) = result
        && random_ids.len() == 1
        && s.id > 0
    {
        return Ok(vec![s.id]);
    }
    let mut matched = HashMap::new();
    let mut ambiguous = false;
    for update in updates(result) {
        if let e::Update::MessageId(m) = update
            && random_ids.contains(&m.random_id)
            && (m.id <= 0 || matched.insert(m.random_id, m.id).is_some())
        {
            ambiguous = true;
        }
    }
    let ids: Vec<_> = random_ids
        .iter()
        .filter_map(|r| matched.get(r).copied())
        .collect();
    if ambiguous || ids.is_empty() || ids.iter().collect::<HashSet<_>>().len() != random_ids.len() {
        return Err(with_detail(
            anyhow::anyhow!(UNCONFIRMED),
            json!({"delivery":"unknown","forwarded_ids":ids,"expected":random_ids.len()}),
        ));
    }
    Ok(ids)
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
    let result = op.apply(&request).await.map_err(send_error)?;
    let forwarded = confirmed(&result, &request.random_id)?;
    Ok(Output::new(json!({
        "action": "forward", "chat_id":src.cid, "msg_ids":request.id,
        "to_chat":dest.cid, "to_topic_id":dest.topic, "hide_author":request.drop_author,
        "hide_caption":request.drop_media_captions, "forwarded_ids":forwarded
    })))
}

fn edit_body(args: &Value) -> Result<(String, Vec<e::MessageEntity>)> {
    let text = args["text"]
        .as_str()
        .context("INVALID_ARGUMENT: edit requires text")?;
    let body = match args["parse_mode"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "none" | "plain" => (text.to_owned(), vec![]),
        "html" => parsers::parse_html_message(text),
        "md" | "markdown" => parsers::parse_markdown_message(text),
        _ => bail!("INVALID_ARGUMENT: use plain, html or md"),
    };
    ensure!(
        !body.0.is_empty(),
        "INVALID_ARGUMENT: edit requires non-empty text"
    );
    Ok(body)
}

async fn edit(op: &Mutation<'_>, src: Target, mid: i32, args: &Value) -> Result<()> {
    let (text, entities) = edit_body(args)?;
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
                    .live_edit(&op.account.label, src.cid, mid, Some(&row)),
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
            let mut row = record::message(msg);
            row["is_pinned"] = json!(pinned);
            row["pinned"] = json!(pinned);
            cache(app.mirror.upsert_messages(&account.label, &[row]));
        }
        "click_button" => buttons::click(&op, src, msg, args, &mut data).await?,
        "vote_poll" => buttons::vote(&op, src, msg, &args["options"], &mut data).await?,
        _ => bail!("INVALID_ARGUMENT: unsupported message action"),
    }
    Ok(Output::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(items: &[(i64, i32)]) -> e::Updates {
        t::Updates {
            updates: items
                .iter()
                .map(|&(random_id, id)| t::UpdateMessageId { random_id, id }.into())
                .collect(),
            users: vec![],
            chats: vec![],
            date: 0,
            seq: 0,
        }
        .into()
    }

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
    fn confirmations_follow_request_order_and_fail_closed() {
        assert_eq!(
            confirmed(&ids(&[(42, 75), (31, 101), (17, 100)]), &[17, 31]).unwrap(),
            [100, 101]
        );
        for updates in [
            ids(&[]),
            ids(&[(17, 100), (32, 101)]),
            ids(&[(17, 100), (31, 100)]),
            ids(&[(17, 100), (31, 0)]),
            ids(&[(17, 100), (17, 111), (31, 101)]),
        ] {
            let error = crate::failure(&confirmed(&updates, &[17, 31]).unwrap_err());
            assert_eq!(error["error"]["code"], "SEND_UNCONFIRMED");
            assert_eq!(error["error"]["detail"]["delivery"], "unknown");
            assert_eq!(error["error"]["detail"]["expected"], 2);
        }
    }

    #[test]
    fn disconnected_and_duplicate_random_id_are_not_retried() {
        for (code, name, expected) in [
            (400, "RANDOM_ID_DUPLICATE", "SEND_UNCONFIRMED"),
            (500, "TIMEOUT", "SEND_UNCONFIRMED"),
            (400, "CHAT_FORWARDS_RESTRICTED", "FORWARD_RESTRICTED"),
            (420, "FLOOD_WAIT", "FLOOD_WAIT"),
        ] {
            let rpc = grammers_client::sender::RpcError {
                code,
                name: name.into(),
                value: None,
                caused_by: None,
            };
            let err = send_error(InvocationError::Rpc(rpc).into());
            assert_eq!(crate::failure(&err)["error"]["code"], expected);
        }
        let err = send_error(InvocationError::Dropped("offline").into());
        assert_eq!(crate::failure(&err)["error"]["code"], "SEND_UNCONFIRMED");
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
