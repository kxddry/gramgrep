use super::*;
use crate::catalog::Forward;
use delivery::RESTRICTED;
use grammers_client::{message::Message, peer::Peer};
use std::{collections::HashSet, time::Instant};

const MAX_TARGETS: usize = 100;

fn validate_fields(args: &MessageAction) -> Result<()> {
    use Action::*;
    check_fields!(args, MessageAction {
        chat, account, topic_id;
        scheduled_id => SendScheduledNow | CancelScheduled,
        msg_id => Forward | Delete | Edit | Pin | Unpin | ClickButton | VotePoll,
        msg_ids => Forward | Delete,
        to_chat => Forward,
        to_topic_id => Forward,
        hide_author => Forward,
        hide_caption => Forward,
        silent => Forward | Pin,
        revoke => Delete,
        text => Edit,
        parse_mode => Edit,
        link_preview => Edit,
        options => VotePoll,
        button => ClickButton,
        callback_data => ClickButton,
        callback_hex => ClickButton,
    });
    Ok(())
}

fn targets(msg_id: Option<i32>, msg_ids: Option<&[i32]>) -> Result<Vec<i32>> {
    if let Some(mid) = msg_id {
        ensure!(
            msg_ids.is_none(),
            "INVALID_ARGUMENT: choose msg_id or msg_ids"
        );
        return Ok(vec![id(mid)?]);
    }
    let list = msg_ids.context("INVALID_ARGUMENT: message ID required")?;
    ensure!(
        (1..=MAX_TARGETS).contains(&list.len()),
        "INVALID_ARGUMENT: supply 1-{MAX_TARGETS} message IDs"
    );
    let ids = list.iter().copied().map(id).collect::<Result<Vec<_>>>()?;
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

fn forward_targets(args: &Forward) -> Result<Vec<i32>> {
    ensure!(
        args.hide_caption != Some(true) || args.hide_author == Some(true),
        "INVALID_ARGUMENT: hide_caption requires hide_author"
    );
    targets(args.msg_id, args.msg_ids.as_deref())
}

pub(crate) async fn forward(app: &App, account: &Account, args: &Forward) -> Result<Output> {
    grant(app, Operation::Forward.tool())?;
    dispatch_forward(app, account, args, Operation::Forward).await
}

async fn dispatch_forward(
    app: &App,
    account: &Account,
    args: &Forward,
    operation: Operation,
) -> Result<Output> {
    let ids = forward_targets(args)?;
    let src = Target::resolve(app, account, &args.chat, optional_id(args.topic_id)?).await?;
    let op = Mutation {
        app,
        account,
        operation,
        cid: Some(src.cid),
    };
    let dest = Target::resolve(app, account, &args.to_chat, optional_id(args.to_topic_id)?).await?;
    for msg in fetch(&op, src, &ids).await? {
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
        silent: args.silent.unwrap_or(false),
        drop_author: args.hide_author.unwrap_or(false),
        drop_media_captions: args.hide_caption.unwrap_or(false),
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

fn edit_body(args: &MessageAction) -> Result<(String, Vec<e::MessageEntity>)> {
    let (text, entities) = crate::compose::format_body(args.text.as_deref(), args.parse_mode);
    ensure!(
        !text.is_empty(),
        "INVALID_ARGUMENT: edit requires non-empty text"
    );
    Ok((text, entities.unwrap_or_default()))
}

async fn edit(op: &Mutation<'_>, src: Target, mid: i32, args: &MessageAction) -> Result<()> {
    let (text, entities) = edit_body(args)?;
    let started = Instant::now();
    let result = op
        .apply(&rpc::EditMessage {
            peer: src.peer.into(),
            id: mid,
            message: Some(text),
            entities: Some(entities),
            no_webpage: args.link_preview == Some(false),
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

fn revoke(kind: PeerKind, value: Option<bool>) -> Result<bool> {
    if kind == PeerKind::Channel {
        ensure!(
            value != Some(false),
            "INVALID_ARGUMENT: channel and supergroup deletion affects everyone"
        );
        Ok(true)
    } else {
        Ok(value.unwrap_or(false))
    }
}

fn as_forward(args: &MessageAction) -> Result<Forward> {
    Ok(Forward {
        chat: args.chat.clone(),
        to_chat: args
            .to_chat
            .clone()
            .context("INVALID_ARGUMENT: forward requires to_chat")?,
        account: args.account.clone(),
        msg_id: args.msg_id,
        msg_ids: args.msg_ids.clone(),
        topic_id: args.topic_id,
        to_topic_id: args.to_topic_id,
        silent: args.silent,
        hide_author: args.hide_author,
        hide_caption: args.hide_caption,
    })
}

pub(crate) async fn message_action(
    app: &App,
    account: &Account,
    args: &MessageAction,
) -> Result<Output> {
    let action = args.action;
    let operation = Operation::Message(action);
    grant(app, operation.tool())?;
    validate_fields(args)?;
    if action == Action::Forward {
        return dispatch_forward(app, account, &as_forward(args)?, operation).await;
    }
    if matches!(action, Action::SendScheduledNow | Action::CancelScheduled) {
        return scheduled::run(app, account, args).await;
    }
    let ids = targets(args.msg_id, args.msg_ids.as_deref())?;
    let src = Target::resolve(app, account, &args.chat, optional_id(args.topic_id)?).await?;
    let op = Mutation {
        app,
        account,
        operation,
        cid: Some(src.cid),
    };
    let started = Instant::now();
    let mut messages = fetch(&op, src, &ids).await?;
    let msg = messages
        .first_mut()
        .context("MESSAGE_NOT_FOUND: missing message")?;
    let mut data = json!({"action":action,"chat_id":src.cid,"msg_ids":ids});
    match action {
        Action::Delete => {
            let revoke = revoke(src.peer.id.kind(), args.revoke)?;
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
        Action::Edit => edit(&op, src, msg.id(), args).await?,
        Action::Pin | Action::Unpin => {
            let pinned = action == Action::Pin;
            op.apply(&rpc::UpdatePinnedMessage {
                peer: src.peer.into(),
                id: msg.id(),
                unpin: !pinned,
                pm_oneside: false,
                silent: args.silent.unwrap_or(true),
            })
            .await?;
            data["pinned"] = json!(pinned);
            cache(app.mirror.set_pinned(&account.label, src.cid, &ids, pinned));
        }
        Action::ClickButton => buttons::click(&op, src, msg, args, &mut data).await?,
        Action::VotePoll => {
            buttons::vote(&op, src, msg, args.options.as_deref(), &mut data, started).await?
        }
        Action::Forward | Action::SendScheduledNow | Action::CancelScheduled => {
            unreachable!("handled before fetching live messages")
        }
    }
    Ok(Output::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_unique_positive_ids_only() -> Result<()> {
        assert!(targets(None, None).is_err());
        assert!(targets(None, Some(&[])).is_err());
        assert!(targets(Some(1), Some(&[2])).is_err());
        assert!(targets(None, Some(&[1, 1])).is_err());
        assert!(targets(None, Some(&[1, 0])).is_err());
        assert!(targets(Some(-2), None).is_err());
        for mid in [json!(true), json!(2147483648_i64)] {
            assert!(
                serde_json::from_value::<MessageAction>(json!({
                    "action":"delete","chat":7,"msg_id":mid
                }))
                .is_err()
            );
        }
        let mut ids = (1..=MAX_TARGETS as i32).collect::<Vec<_>>();
        assert_eq!(targets(None, Some(&ids))?, ids);
        ids.push(i32::MAX);
        assert!(targets(None, Some(&ids)).is_err());
        assert_eq!(targets(None, Some(&[3, 1, 2]))?, [3, 1, 2]);
        Ok(())
    }

    #[test]
    fn forbidden_arguments_include_false_and_empty_values() -> Result<()> {
        for bad in [
            json!({"action":"edit","chat":7,"msg_ids":[3]}),
            json!({"action":"pin","chat":7,"msg_id":3,"hide_author":false}),
            json!({"action":"unpin","chat":7,"msg_id":3,"silent":false}),
            json!({"action":"forward","chat":7,"to_chat":9,"msg_id":3,"revoke":false}),
            json!({"action":"delete","chat":7,"msg_id":3,"options":[]}),
            json!({"action":"vote_poll","chat":7,"msg_id":3,"button":""}),
            json!({"action":"click_button","chat":7,"msg_id":3,"link_preview":false}),
        ] {
            assert!(validate_fields(&serde_json::from_value(bad)?).is_err());
        }
        validate_fields(&serde_json::from_value(json!({
            "action":"pin","chat":7,"msg_id":3,"silent":false,"hide_author":null
        }))?)?;
        Ok(())
    }

    #[test]
    fn forwarding_preserves_options_and_requires_attribution_policy() -> Result<()> {
        let mut args: MessageAction = serde_json::from_value(json!({
            "action":"forward","chat":7,"account":"a","topic_id":3,"msg_ids":[3,1],
            "to_topic_id":4,"silent":true,"hide_caption":true
        }))?;
        assert!(as_forward(&args).is_err());
        args.to_chat = Some(crate::catalog::Peer::Name("dest".into()));
        assert!(forward_targets(&as_forward(&args)?).is_err());
        args.hide_author = Some(true);
        validate_fields(&args)?;
        let direct: Forward = serde_json::from_value(json!({
            "chat":7,"account":"a","topic_id":3,"msg_ids":[3,1],"to_chat":"dest",
            "to_topic_id":4,"silent":true,"hide_caption":true,"hide_author":true
        }))?;
        assert_eq!(as_forward(&args)?, direct);
        assert_eq!(forward_targets(&direct)?, [3, 1]);
        Ok(())
    }

    #[tokio::test]
    async fn message_action_grant_checks_both_peers_without_forward_grant() -> Result<()> {
        let (_dir, app, account) =
            offline("TELEGRAM_EXPOSED_TOOLS=message_action\nTELEGRAM_ALLOWED_CHAT_IDS=7").await?;
        for (chat, to_chat) in [(7, 8), (8, 7)] {
            let args = serde_json::from_value(json!({
                "action":"forward","chat":chat,"to_chat":to_chat,"msg_id":1
            }))?;
            let err = forward(&app, &account, &as_forward(&args)?)
                .await
                .err()
                .unwrap();
            assert_eq!(crate::failure(&err)["error"]["code"], "TOOL_DISABLED");
            let err = message_action(&app, &account, &args).await.err().unwrap();
            assert_eq!(crate::failure(&err)["error"]["code"], "ACCESS_DENIED");
        }
        for bad in [
            json!({"action":"forward","chat":7,"to_chat":7,"topic_id":0,"msg_id":1}),
            json!({"action":"forward","chat":"me","to_chat":7,"to_topic_id":-2,"msg_id":1}),
            json!({"action":"forward","chat":8,"to_chat":7,"hide_caption":true,"msg_id":1}),
            json!({"action":"edit","chat":8,"msg_ids":[1],"text":"test"}),
        ] {
            let args = serde_json::from_value(bad)?;
            let err = message_action(&app, &account, &args).await.err().unwrap();
            assert_eq!(crate::failure(&err)["error"]["code"], "INVALID_ARGUMENT");
        }
        assert_eq!(app.limits.snapshot(), json!({}));
        assert!(!app.config.data_dir.join("audit.jsonl").exists());
        Ok(())
    }

    #[test]
    fn edit_parsing_and_delete_defaults() -> Result<()> {
        let args = serde_json::from_value(json!({
            "action":"edit","chat":7,"text":"**word**","parse_mode":"md"
        }))?;
        assert_eq!(edit_body(&args)?.0, "word");
        let empty = serde_json::from_value(json!({
            "action":"edit","chat":7,"text":"","parse_mode":"plain"
        }))?;
        assert!(edit_body(&empty).is_err());
        assert!(!revoke(PeerKind::User, None)?);
        assert!(revoke(PeerKind::Channel, None)?);
        assert!(revoke(PeerKind::Channel, Some(false)).is_err());
        Ok(())
    }
}
