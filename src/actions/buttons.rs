use super::*;
use grammers_client::message::Message;
use std::collections::{HashMap, HashSet};

#[derive(Debug, PartialEq)]
enum Button<'a> {
    Callback(&'a [u8]),
    Reply(&'a str),
    Unsupported,
}

fn select<'a>(markup: &'a e::ReplyMarkup, args: &Value) -> Result<Button<'a>> {
    let label = args["button"].as_str();
    let data = args["callback_data"].as_str();
    let hex = args["callback_hex"].as_str();
    ensure!(
        [label, data, hex].iter().flatten().count() == 1,
        "INVALID_ARGUMENT: choose one button label, callback_data or callback_hex"
    );
    let bytes = hex
        .map(hex::decode)
        .transpose()
        .context("INVALID_ARGUMENT: invalid callback_hex")?;
    let payload = bytes.as_deref().or_else(|| data.map(str::as_bytes));
    let mut found = Vec::new();
    match markup {
        e::ReplyMarkup::ReplyInlineMarkup(kb) => {
            for e::KeyboardInlineButtonRow::Row(row) in &kb.rows {
                for e::KeyboardInlineButton::Button(key) in &row.buttons {
                    let callback = match &key.r#type {
                        e::InlineButtonType::Callback(cb) => Some(cb),
                        _ => None,
                    };
                    if label == Some(&key.text)
                        || callback.is_some_and(|cb| payload == Some(&cb.data))
                    {
                        found.push(match callback {
                            Some(cb) if !cb.requires_password => Button::Callback(&cb.data),
                            _ => Button::Unsupported,
                        });
                    }
                }
            }
        }
        e::ReplyMarkup::ReplyKeyboardMarkup(kb) => {
            for e::KeyboardButtonRow::Row(row) in &kb.rows {
                for e::KeyboardButton::Button(key) in &row.buttons {
                    if label == Some(&key.text) {
                        found.push(match key.r#type {
                            e::ButtonType::Default => Button::Reply(&key.text),
                            _ => Button::Unsupported,
                        });
                    }
                }
            }
        }
        _ => {}
    }
    ensure!(
        found.len() == 1,
        "BUTTON_NOT_FOUND: missing or ambiguous button on current keyboard"
    );
    Ok(found.remove(0))
}

fn reply(peer: PeerRef, topic: Option<i32>, text: &str) -> rpc::SendMessage {
    let reply_to = topic.filter(|t| *t != 1).map(|id| {
        t::InputReplyToMessage {
            reply_to_msg_id: id,
            top_msg_id: Some(id),
            reply_to_peer_id: None,
            quote_text: None,
            quote_entities: None,
            quote_offset: None,
            monoforum_peer_id: None,
            todo_item_id: None,
            poll_option: None,
            quote_rich: None,
        }
        .into()
    });
    rpc::SendMessage {
        peer: peer.into(),
        message: text.to_owned(),
        reply_to,
        random_id: rand::random(),
        no_webpage: true,
        silent: false,
        background: false,
        clear_draft: false,
        noforwards: false,
        update_stickersets_order: false,
        invert_media: false,
        allow_paid_floodskip: false,
        reply_markup: None,
        entities: None,
        schedule_date: None,
        schedule_repeat_period: None,
        send_as: None,
        quick_reply_shortcut: None,
        effect: None,
        allow_paid_stars: None,
        suggested_post: None,
        rich_message: None,
    }
}

pub(super) async fn click(
    op: &Mutation<'_>,
    src: Target,
    msg: &Message,
    args: &Value,
    out: &mut Value,
) -> Result<()> {
    let keyboard = msg
        .reply_markup()
        .context("BUTTON_NOT_FOUND: no current keyboard")?;
    match select(&keyboard, args)? {
        Button::Callback(payload) => {
            let e::messages::BotCallbackAnswer::Answer(answer) = op
                .apply(&rpc::GetBotCallbackAnswer {
                    peer: src.peer.into(),
                    msg_id: msg.id(),
                    data: Some(payload.to_vec()),
                    game: false,
                    password: None,
                })
                .await?;
            out["keyboard"] = json!("inline");
            out["message"] = json!(record::text(answer.message.as_deref().unwrap_or_default()));
            out["alert"] = json!(answer.alert);
        }
        Button::Reply(text) => {
            grant(op.app, "send")?;
            let forum = src.topic.is_some()
                || msg
                    .peer()
                    .is_some_and(|p| record::peer(p)["is_forum"] == true);
            let topic = record::topic_in(&msg.raw, forum);
            ensure!(
                src.topic.is_none() || src.topic == topic,
                "TOPIC_ACCESS_DENIED: reply topic mismatch"
            );
            op.app.config.require(src.cid, topic)?;
            let request = reply(src.peer, topic, text);
            let result = op.apply(&request).await.map_err(messages::send_error)?;
            messages::confirmed(&result, &[request.random_id])?;
            out["keyboard"] = json!("reply");
            out["sent"] = json!(true);
        }
        Button::Unsupported => bail!(
            "UNSUPPORTED_BUTTON: only plain replies or callbacks without passwords are allowed"
        ),
    }
    Ok(())
}

fn votes(media: &t::MessageMediaPoll, options: &Value) -> Result<Vec<Vec<u8>>> {
    let e::Poll::Poll(poll) = &media.poll;
    let e::PollResults::Results(results) = &media.results;
    ensure!(!poll.closed, "POLL_CLOSED: poll is closed");
    let options = options
        .as_array()
        .context("INVALID_ARGUMENT: use an array of poll answer tokens")?;
    ensure!(
        poll.multiple_choice || options.len() <= 1,
        "INVALID_ARGUMENT: this poll accepts only one answer"
    );
    if poll.quiz || poll.revoting_disabled {
        let chosen = results
            .results
            .iter()
            .flatten()
            .any(|e::PollAnswerVoters::Voters(v)| v.chosen);
        ensure!(
            !options.is_empty() && !chosen,
            "INVALID_ARGUMENT: this poll forbids retracting or changing votes"
        );
    }
    let mut answers = HashMap::new();
    for answer in &poll.answers {
        let e::PollAnswer::Answer(answer) = answer else {
            bail!("INVALID_ARGUMENT: unverifiable poll answer")
        };
        let token = match std::str::from_utf8(&answer.option) {
            Ok(s)
                if !s.is_empty()
                    && !s.starts_with("hex:")
                    && !s.chars().any(char::is_control)
                    && record::text(s) == s =>
            {
                s.to_owned()
            }
            _ => format!("hex:{}", hex::encode(&answer.option)),
        };
        ensure!(
            answers.insert(token, &answer.option).is_none(),
            "INVALID_ARGUMENT: ambiguous poll answers"
        );
    }
    let mut seen = HashSet::new();
    options
        .iter()
        .map(|value| {
            let token = value
                .as_str()
                .context("INVALID_ARGUMENT: use poll answer tokens")?;
            ensure!(
                seen.insert(token),
                "INVALID_ARGUMENT: duplicate poll answer"
            );
            Ok((*answers
                .get(token)
                .context("INVALID_ARGUMENT: unknown poll answer")?)
            .clone())
        })
        .collect()
}

pub(super) async fn vote(
    op: &Mutation<'_>,
    src: Target,
    msg: &mut Message,
    options: &Value,
    out: &mut Value,
) -> Result<()> {
    let msg_id = msg.id();
    let e::Message::Message(t::Message {
        media: Some(e::MessageMedia::Poll(media)),
        ..
    }) = &mut msg.raw
    else {
        bail!("NO_POLL: target has no poll")
    };
    let options = votes(media, options)?;
    out["retracted"] = json!(options.is_empty());
    let result = op
        .apply(&rpc::SendVote {
            peer: src.peer.into(),
            msg_id,
            options,
        })
        .await?;
    let e::Poll::Poll(original) = &media.poll;
    for update in updates(&result) {
        if let e::Update::MessagePoll(change) = update
            && change.poll_id == original.id
            && change.msg_id.is_none_or(|id| id == msg_id)
            && change
                .peer
                .as_ref()
                .is_none_or(|p| PeerId::from(p) == src.peer.id)
            && change
                .poll
                .as_ref()
                .is_none_or(|e::Poll::Poll(p)| p.id == original.id)
        {
            if let Some(poll) = &change.poll {
                media.poll = poll.clone();
            }
            media.results = change.results.clone();
            cache(
                op.app
                    .mirror
                    .upsert_messages(&op.account.label, &[record::message(msg)]),
            );
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inline(buttons: Vec<e::InlineButtonType>) -> e::ReplyMarkup {
        let buttons = buttons
            .into_iter()
            .map(|kind| {
                t::KeyboardInlineButton {
                    style: None,
                    text: "Confirm".into(),
                    r#type: kind,
                }
                .into()
            })
            .collect();
        t::ReplyInlineMarkup {
            force_reply: false,
            rows: vec![t::KeyboardInlineButtonRow { buttons }.into()],
        }
        .into()
    }

    fn callback(password: bool) -> e::InlineButtonType {
        t::InlineButtonTypeCallback {
            requires_password: password,
            data: vec![255, 1],
        }
        .into()
    }

    #[test]
    fn exact_unique_callback_only() {
        let markup = inline(vec![callback(false)]);
        assert_eq!(
            select(&markup, &json!({"callback_hex":"ff01"})).unwrap(),
            Button::Callback(&[255, 1])
        );
        for args in [
            json!({"button":"confirm"}),
            json!({"callback_hex":"f"}),
            json!({"callback_data":"ff01"}),
            json!({"button":"Confirm","callback_hex":"ff01"}),
        ] {
            assert!(select(&markup, &args).is_err());
        }
        let label = json!({"button":"Confirm"});
        assert!(
            select(
                &inline(vec![callback(false), e::InlineButtonType::Buy]),
                &label
            )
            .is_err()
        );
        for kind in [
            callback(true),
            e::InlineButtonType::Buy,
            e::InlineButtonType::Game,
        ] {
            assert_eq!(
                select(&inline(vec![kind]), &label).unwrap(),
                Button::Unsupported
            );
        }
    }

    #[test]
    fn reply_key_is_literal_and_stays_in_topic() {
        let label = "**literal**";
        for kind in [
            e::ButtonType::Default,
            e::ButtonType::RequestPhone,
            e::ButtonType::RequestGeoLocation,
        ] {
            let plain = matches!(kind, e::ButtonType::Default);
            let key = t::KeyboardButton {
                text: label.into(),
                style: None,
                r#type: kind,
            };
            let kb = t::ReplyKeyboardMarkup {
                resize: false,
                single_use: false,
                selective: false,
                persistent: false,
                force_reply: false,
                placeholder: None,
                rows: vec![
                    t::KeyboardButtonRow {
                        buttons: vec![key.into()],
                    }
                    .into(),
                ],
            }
            .into();
            assert_eq!(
                select(&kb, &json!({"button":label})).unwrap(),
                if plain {
                    Button::Reply(label)
                } else {
                    Button::Unsupported
                }
            );
        }
        let peer = PeerId::channel(10).unwrap().to_ambient_ref();
        let request = reply(peer, Some(7), label);
        assert!(request.entities.is_none() && !request.clear_draft && request.no_webpage);
        assert_eq!(request.message, label);
        assert!(
            matches!(request.reply_to,Some(e::InputReplyTo::Message(h)) if h.top_msg_id==Some(7) && h.reply_to_msg_id==7)
        );
        assert!(reply(peer, Some(1), label).reply_to.is_none());
    }

    fn poll() -> t::MessageMediaPoll {
        let text = || {
            t::TextWithEntities {
                text: "option".into(),
                entities: vec![],
            }
            .into()
        };
        let answers = [vec![255], b"ff".to_vec(), vec![0], b"hex:ff".to_vec()]
            .into_iter()
            .map(|option| {
                t::PollAnswer {
                    option,
                    text: text(),
                    media: None,
                    added_by: None,
                    date: None,
                }
                .into()
            })
            .collect();
        t::MessageMediaPoll {
            poll: t::Poll {
                id: 1,
                closed: false,
                public_voters: false,
                multiple_choice: true,
                quiz: false,
                open_answers: false,
                revoting_disabled: false,
                shuffle_answers: false,
                hide_results_until_close: false,
                creator: false,
                subscribers_only: false,
                question: text(),
                answers,
                close_period: None,
                close_date: None,
                countries_iso2: None,
                hash: 0,
            }
            .into(),
            results: t::PollResults {
                min: false,
                has_unread_votes: false,
                can_view_stats: false,
                results: None,
                total_voters: None,
                recent_voters: None,
                solution: None,
                solution_entities: None,
                solution_media: None,
            }
            .into(),
            attached_media: None,
        }
    }

    #[test]
    fn votes_use_current_opaque_tokens_and_revote_policy() {
        let mut media = poll();
        let args = json!(["hex:ff", "ff", "hex:00", "hex:6865783a6666"]);
        assert_eq!(
            votes(&media, &args).unwrap(),
            [vec![255], b"ff".to_vec(), vec![0], b"hex:ff".to_vec()]
        );
        assert!(votes(&media, &json!([])).unwrap().is_empty());
        for bad in [
            Value::Null,
            json!(["ff", "ff"]),
            json!(["absent"]),
            json!([1]),
        ] {
            assert!(votes(&media, &bad).is_err());
        }
        let e::Poll::Poll(p) = &mut media.poll;
        p.multiple_choice = false;
        assert!(votes(&media, &args).is_err());
        let e::Poll::Poll(p) = &mut media.poll;
        p.quiz = true;
        assert!(votes(&media, &json!([])).is_err());
        let e::Poll::Poll(p) = &mut media.poll;
        p.quiz = false;
        p.revoting_disabled = true;
        let e::PollResults::Results(r) = &mut media.results;
        r.results = Some(vec![
            t::PollAnswerVoters {
                chosen: true,
                correct: false,
                option: vec![0],
                voters: None,
                recent_voters: None,
            }
            .into(),
        ]);
        assert!(votes(&media, &json!(["ff"])).is_err());
        let e::Poll::Poll(p) = &mut media.poll;
        p.closed = true;
        assert!(
            votes(&media, &json!(["ff"]))
                .unwrap_err()
                .to_string()
                .starts_with("POLL_CLOSED:")
        );
    }
}
