//! Evidence returned by a single mutation RPC. Never replay a request to obtain a receipt.
use super::*;
use std::collections::{HashMap, HashSet};

const UNKNOWN: &str =
    "SEND_UNCONFIRMED: check the destination or scheduled messages before retrying";
pub(super) const RESTRICTED: &str =
    "FORWARD_RESTRICTED: Telegram has disabled forwarding for this content";

fn rejected(err: &InvocationError) -> bool {
    matches!(err, InvocationError::Rpc(rpc)
        if (300..500).contains(&rpc.code)
            && !rpc.is("RANDOM_ID_DUPLICATE")
            && !rpc.is("*TIMEOUT")
            && !rpc.is("*TIMED_OUT"))
}

pub(crate) fn send_error(err: InvocationError) -> anyhow::Error {
    send_error_or(err, || {
        with_detail(anyhow::anyhow!(UNKNOWN), json!({"delivery":"unknown"}))
    })
}

pub(crate) fn send_error_or(
    err: InvocationError,
    unconfirmed: impl FnOnce() -> anyhow::Error,
) -> anyhow::Error {
    if err.is("CHAT_FORWARDS_RESTRICTED") {
        anyhow::anyhow!(RESTRICTED)
    } else if rejected(&err) {
        err.into()
    } else {
        unconfirmed()
    }
}

pub(crate) fn write_error(err: InvocationError) -> anyhow::Error {
    if rejected(&err) {
        err.into()
    } else {
        anyhow::anyhow!("WRITE_UNCONFIRMED: check the current state before retrying")
    }
}

#[derive(Debug)]
pub(crate) struct Receipt<'a> {
    pub ids: Vec<i32>,
    pub date: Option<i32>,
    pub media: HashMap<i32, &'a e::MessageMedia>,
    pub scheduled: Option<bool>,
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Send,
    Forward,
}

/// Message IDs are local to a chat and scheduled IDs have their own namespace.
/// Match the request's random IDs first, then validate any accompanying messages.
/// An ID-only acknowledgement confirms assignment but carries no media or date.
pub(crate) fn confirm<'a>(
    result: &'a e::Updates,
    random_ids: &[i64],
    target: Target,
    kind: Kind,
) -> Result<Receipt<'a>> {
    if let e::Updates::UpdateShortSentMessage(s) = result
        && random_ids.len() == 1
        && s.id > 0
    {
        return Ok(Receipt {
            ids: vec![s.id],
            date: Some(s.date),
            media: s.media.iter().map(|m| (s.id, m)).collect(),
            scheduled: Some(false),
        });
    }
    let updates = updates(result);
    let mut matched = HashMap::new();
    let mut ambiguous = false;
    for update in updates {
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
    let incomplete = || {
        let key = match kind {
            Kind::Send => "message_ids",
            Kind::Forward => "forwarded_ids",
        };
        with_detail(
            anyhow::anyhow!(UNKNOWN),
            json!({"delivery":"unknown", (key):ids,"expected":random_ids.len()}),
        )
    };
    if ambiguous || ids.is_empty() || ids.iter().collect::<HashSet<_>>().len() != random_ids.len() {
        return Err(incomplete());
    }
    let mut date = None;
    let mut media = HashMap::new();
    let mut scheduled = None;
    let mut observed = HashSet::new();
    let mut verified = HashSet::new();
    for update in updates {
        let (raw, queued) = match update {
            e::Update::NewMessage(v) => (&v.message, false),
            e::Update::NewChannelMessage(v) => (&v.message, false),
            e::Update::NewScheduledMessage(v) => (&v.message, true),
            _ => continue,
        };
        let e::Message::Message(m) = raw else {
            continue;
        };
        if !ids.contains(&m.id) {
            continue;
        }
        observed.insert(m.id);
        if PeerId::from(&m.peer_id) != target.peer.id
            || target
                .topic
                .is_some_and(|tid| record::topic_in(raw, true) != Some(tid))
        {
            continue;
        }
        if scheduled.is_some_and(|previous| previous != queued) || !verified.insert(m.id) {
            return Err(incomplete());
        }
        scheduled = Some(queued);
        if m.id == ids[0] {
            date = Some(m.date);
        }
        if let Some(value) = &m.media {
            media.insert(m.id, value);
        }
    }
    if observed != verified {
        return Err(incomplete());
    }
    Ok(Receipt {
        ids,
        date,
        media,
        scheduled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target() -> Target {
        Target::offline(PeerId::channel(10).unwrap(), None)
    }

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

    fn new_message(channel_id: i64, topic: i32, queued: bool) -> e::Update {
        use grammers_client::tl::{Deserializable, Serializable};
        let mut message = record::tests::fixture(t::PeerChannel { channel_id }.into(), 5);
        message.date = 123;
        if topic != 1 {
            let mut h = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
            h.forum_topic = true;
            h.reply_to_msg_id = Some(topic);
            message.reply_to = Some(h.into());
        }
        let message = message.into();
        if queued {
            t::UpdateNewScheduledMessage { message }.into()
        } else {
            t::UpdateNewChannelMessage {
                message,
                pts: 1,
                pts_count: 1,
            }
            .into()
        }
    }

    #[test]
    fn same_id_in_a_different_peer_or_topic_does_not_confirm_delivery() {
        let mut destination = target();
        destination.topic = Some(3);
        let e::Updates::Updates(mut result) = ids(&[(7, 5)]) else {
            unreachable!()
        };
        result.updates.push(new_message(11, 3, false));
        result.updates.push(new_message(10, 1, false));
        assert!(confirm(&result.clone().into(), &[7], destination, Kind::Send).is_err());
        result.updates.push(new_message(10, 3, true));
        let response = result.clone().into();
        let receipt = confirm(&response, &[7], destination, Kind::Send).unwrap();
        assert_eq!(receipt.scheduled, Some(true));
        assert_eq!(receipt.date, Some(123));
        result.updates.push(new_message(10, 3, false));
        assert!(confirm(&result.into(), &[7], destination, Kind::Send).is_err());
    }

    #[test]
    fn partial_album_reports_ids_without_accepting_unrelated_updates() {
        let response = ids(&[(7, 5), (21, 6)]);
        let err = confirm(&response, &[7, 8], target(), Kind::Send).unwrap_err();
        assert_eq!(
            crate::failure(&err)["error"]["detail"],
            json!({"expected":2, "delivery":"unknown","message_ids":[5]})
        );
        assert!(confirm(&response, &[7, 7], target(), Kind::Send).is_err());
        let receipt = confirm(&response, &[21, 7], target(), Kind::Send).unwrap();
        assert_eq!(receipt.ids, [6, 5]);
        assert_eq!(receipt.scheduled, None);
        assert!(receipt.media.is_empty());
        let short = t::UpdateShort {
            date: 42,
            update: t::UpdateMessageId {
                random_id: 7,
                id: 5,
            }
            .into(),
        }
        .into();
        assert_eq!(
            confirm(&short, &[7], target(), Kind::Send).unwrap().ids,
            [5]
        );
    }

    #[test]
    fn short_sent_message_only_acknowledges_one_positive_id() {
        let short = |id| {
            t::UpdateShortSentMessage {
                out: true,
                id,
                pts: 1,
                pts_count: 1,
                date: 42,
                entities: None,
                media: None,
                ttl_period: None,
            }
            .into()
        };
        assert_eq!(
            confirm(&short(5), &[7], target(), Kind::Send).unwrap().ids,
            [5]
        );
        assert!(confirm(&short(0), &[7], target(), Kind::Send).is_err());
        assert!(confirm(&short(5), &[7, 8], target(), Kind::Send).is_err());
    }

    #[test]
    fn confirmations_follow_request_order_and_fail_closed() {
        assert_eq!(
            confirm(
                &ids(&[(42, 75), (31, 101), (17, 100)]),
                &[17, 31],
                target(),
                Kind::Forward
            )
            .unwrap()
            .ids,
            [100, 101]
        );
        for updates in [
            ids(&[]),
            ids(&[(17, 100), (32, 101)]),
            ids(&[(17, 100), (31, 100)]),
            ids(&[(17, 100), (31, 0)]),
            ids(&[(17, 100), (17, 111), (31, 101)]),
        ] {
            let error =
                crate::failure(&confirm(&updates, &[17, 31], target(), Kind::Forward).unwrap_err());
            assert_eq!(error["error"]["code"], "SEND_UNCONFIRMED");
            assert_eq!(error["error"]["detail"]["delivery"], "unknown");
            assert_eq!(error["error"]["detail"]["expected"], 2);
        }
    }

    #[test]
    fn account_errors_survive_delivery_and_write_classification() {
        for classify in [send_error, write_error] {
            for (error_code, error_message) in [(401, "SESSION_REVOKED"), (420, "FLOOD_WAIT_42")] {
                let error = classify(InvocationError::Rpc(
                    t::RpcError {
                        error_code,
                        error_message: error_message.into(),
                    }
                    .into(),
                ));
                assert!(matches!(error.downcast_ref::<InvocationError>(),
                    Some(InvocationError::Rpc(rpc)) if rpc.code == error_code));
            }
        }
    }

    #[test]
    fn disconnected_and_duplicate_random_id_are_not_retried() {
        for (code, name, expected) in [
            (400, "RANDOM_ID_DUPLICATE", "SEND_UNCONFIRMED"),
            (500, "TIMEOUT", "SEND_UNCONFIRMED"),
            (400, "BOT_RESPONSE_TIMEOUT", "SEND_UNCONFIRMED"),
            (500, "RPC_CALL_FAIL", "SEND_UNCONFIRMED"),
            (400, "MESSAGE_TOO_LONG", "MESSAGE_TOO_LONG"),
            (400, "CHAT_FORWARDS_RESTRICTED", "FORWARD_RESTRICTED"),
            (420, "FLOOD_WAIT", "FLOOD_WAIT"),
        ] {
            let rpc = grammers_client::sender::RpcError {
                code,
                name: name.into(),
                value: None,
                caused_by: None,
            };
            let err = send_error(InvocationError::Rpc(rpc));
            assert_eq!(crate::failure(&err)["error"]["code"], expected);
        }
        let err = send_error(InvocationError::Dropped("offline"));
        assert_eq!(crate::failure(&err)["error"]["code"], "SEND_UNCONFIRMED");
    }
}
