//! Never fall back to a normal chat message or reaction for an unavailable story.
use super::*;
use crate::actions::{updates, with_detail};
use grammers_client::tl::functions::stories::SendReaction;

pub(super) fn validate(account: &str, args: &Send) -> Result<Option<i32>> {
    let Some(id) = optional_id(args.reply_story_id)? else {
        return Ok(None);
    };
    ensure!(
        args.account.as_deref() == Some(account)
            && args.reply_to.is_none()
            && args.msg_id.is_none()
            && args.topic_id.is_none()
            && args.schedule_at.is_none()
            && args.file_paths.is_none(),
        "INVALID_ARGUMENT: reply_story_id requires an explicit account and excludes msg_id, reply_to, topic_id, scheduling and albums"
    );
    if args.file_path.is_some() {
        uploads::story_media(args)?;
    }
    Ok(Some(id))
}

fn checked_header(
    peer: PeerRef,
    id: i32,
    stories: &[e::StoryItem],
    now: i64,
) -> Result<t::InputReplyToStory> {
    ensure!(
        stories.iter().any(|entry| matches!(entry,
            e::StoryItem::Item(item) if item.id == id && i64::from(item.expire_date) > now)),
        "STORY_NOT_FOUND: story expired or unavailable"
    );
    Ok(t::InputReplyToStory {
        peer: peer.into(),
        story_id: id,
    })
}

pub(super) async fn active(
    app: &App,
    account: &Account,
    peer: PeerRef,
    id: i32,
) -> Result<t::InputReplyToStory> {
    ensure!(
        peer.id.kind() == PeerKind::User,
        "INVALID_ARGUMENT: reply_story_id requires a user chat"
    );
    app.charge(&account.label, "default", None)?;
    let stories = crate::session::active_stories(account, peer).await?;
    checked_header(peer, id, &stories, Utc::now().timestamp())
}

fn reaction(args: &Send) -> Result<(e::Reaction, Vec<String>)> {
    let (mut values, labels) = reactions(args)?;
    Ok((values.pop().unwrap_or(e::Reaction::Empty), labels))
}

fn unconfirmed(peer: PeerRef, id: i32) -> anyhow::Error {
    with_detail(
        anyhow::anyhow!("SEND_UNCONFIRMED: check the story reaction. Do not resend"),
        json!({"delivery":"unknown","chat_id":cid(peer),"reply_story_id":id}),
    )
}

fn confirm_reaction(
    result: &e::Updates,
    peer: PeerRef,
    id: i32,
    reaction: &e::Reaction,
) -> Result<()> {
    let mut receipts = updates(result).iter().filter_map(|u| match u {
        e::Update::SentStoryReaction(r) if PeerId::from(&r.peer) == peer.id && r.story_id == id => {
            Some(&r.reaction)
        }
        _ => None,
    });
    ensure!(
        receipts.next() == Some(reaction) && receipts.next().is_none(),
        unconfirmed(peer, id)
    );
    Ok(())
}

pub(super) async fn react(app: &App, account: &Account, args: &Send, id: i32) -> Result<Output> {
    let (reaction, labels) = reaction(args)?;
    let target = send_target(app, account, args).await?;
    let story = active(app, account, target.peer, id).await?;
    let request = SendReaction {
        peer: story.peer,
        story_id: story.story_id,
        reaction,
        add_to_recent: false,
    };
    submit(app, account, target, &request).await?;
    let removed = labels.is_empty();
    Ok(Output::new(json!({
        "account":account.label, "chat_id":target.cid, "reply_story_id":id,
        "reacted":!removed, "removed":removed, "reactions":labels
    })))
}

async fn submit(
    app: &App,
    account: &Account,
    target: Target,
    request: &SendReaction,
) -> Result<()> {
    let id = request.story_id;
    ensure!(!app.stop.is_cancelled(), "CANCELLED: server shutting down");
    app.charge(&account.label, "write", Some(target.cid))?;
    app.audit(
        "send",
        &account.label,
        target.cid,
        if request.reaction == e::Reaction::Empty {
            "remove_story_reaction"
        } else {
            "send_story_reaction"
        },
    )?;
    crate::audit::on_dispatch_timeout(unconfirmed(target.peer, id));
    let response = account
        .client
        .invoke(request)
        .await
        .map_err(|err| delivery::send_error_or(err, || unconfirmed(target.peer, id)))?;
    confirm_reaction(&response, target.peer, id, &request.reaction)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn story_reply_checks_the_live_owner_and_expiry() -> Result<()> {
        let peer = PeerId::user(5).unwrap().to_ambient_ref();
        let entry = record::tests::story(27, 10, 20);
        let stories = [entry.into()];
        let header = checked_header(peer, 27, &stories, 19)?;
        assert_eq!(header.story_id, 27);
        assert_eq!(header.peer, peer.into());
        assert!(checked_header(peer, 27, &stories, 20).is_err());
        assert!(checked_header(peer, 28, &stories, 19).is_err());
        let removed = [t::StoryItemDeleted { id: 27 }.into()];
        assert!(checked_header(peer, 27, &removed, 19).is_err());
        Ok(())
    }

    #[test]
    fn story_replies_are_unambiguous() -> Result<()> {
        let base = json!({"chat":5,"account":"work","text":"hello","reply_story_id":27});
        assert_eq!(
            validate("work", &serde_json::from_value(base.clone())?)?,
            Some(27)
        );
        for (key, value) in [
            ("account", Value::Null),
            ("account", json!(" ")),
            ("account", json!("other")),
            ("reply_story_id", json!(0)),
            ("topic_id", json!(1)),
            ("reply_to", json!(27)),
            ("msg_id", json!(27)),
            ("schedule_at", json!("later")),
            ("file_path", json!("doc.pdf")),
            ("file_paths", json!(["one.jpg", "two.jpg"])),
        ] {
            let mut input = base.clone();
            input[key] = value;
            assert!(validate("work", &serde_json::from_value(input)?).is_err());
        }
        Ok(())
    }

    #[test]
    fn story_reply_accepts_one_photo_voice_or_video_with_optional_caption() -> Result<()> {
        for mut raw in [
            json!({"file_path":"photo.jpg"}),
            json!({"file_path":"photo.png","text":"caption","parse_mode":"md"}),
            json!({"file_path":"note.ogg","voice_note":true}),
            json!({"file_path":"clip.mp4","upload_id":"resume"}),
            json!({"file_path":"clip.mov","file_mode":"video"}),
        ] {
            raw["account"] = json!("work");
            raw["chat"] = json!(5);
            raw["reply_story_id"] = json!(27);
            let args = serde_json::from_value(raw)?;
            assert_eq!(validate("work", &args)?, Some(27));
        }
        Ok(())
    }

    #[test]
    fn story_reaction_is_single_and_removal_is_explicit() -> Result<()> {
        let parse = |value: Value, remove: bool| {
            reaction(&serde_json::from_value(json!({
                "account":"work","chat":5,"reply_story_id":27,
                "reaction":value,"remove_reaction":remove
            }))?)
        };
        assert_eq!(
            parse(json!("👍"), false)?,
            (
                t::ReactionEmoji {
                    emoticon: "👍".into()
                }
                .into(),
                vec!["👍".to_owned()]
            )
        );
        assert_eq!(
            parse(json!(["custom:010"]), false)?,
            (
                t::ReactionCustomEmoji { document_id: 10 }.into(),
                vec!["custom:10".to_owned()]
            )
        );
        assert_eq!(parse(Value::Null, true)?, (e::Reaction::Empty, vec![]));
        for invalid in [
            json!(" "),
            json!([]),
            json!(["👍", "👍"]),
            json!(["👍", "❤️"]),
        ] {
            assert!(parse(invalid.clone(), false).is_err());
            assert!(parse(invalid, true).is_err());
        }
        Ok(())
    }

    #[test]
    fn story_reaction_receipt_must_match_owner_id_and_value() -> Result<()> {
        let peer = PeerId::user(5).unwrap().to_ambient_ref();
        let emoji: e::Reaction = t::ReactionEmoji {
            emoticon: "👍".into(),
        }
        .into();
        let update = |user_id, story_id, reaction| {
            e::Update::from(t::UpdateSentStoryReaction {
                peer: t::PeerUser { user_id }.into(),
                story_id,
                reaction,
            })
        };
        let receipt = |updates| {
            t::Updates {
                updates,
                users: vec![],
                chats: vec![],
                date: 0,
                seq: 0,
            }
            .into()
        };
        let sent = update(5, 27, emoji.clone());
        let removed = update(5, 27, e::Reaction::Empty);
        confirm_reaction(&receipt(vec![sent.clone()]), peer, 27, &emoji)?;
        confirm_reaction(
            &receipt(vec![removed.clone()]),
            peer,
            27,
            &e::Reaction::Empty,
        )?;
        for items in [
            vec![],
            vec![update(6, 27, emoji.clone())],
            vec![update(5, 28, emoji.clone())],
            vec![removed.clone()],
            vec![sent, removed],
        ] {
            let err = confirm_reaction(&receipt(items), peer, 27, &emoji).unwrap_err();
            let error = crate::failure(&err);
            assert_eq!(error["error"]["code"], "SEND_UNCONFIRMED");
            assert_eq!(error["error"]["detail"]["delivery"], "unknown");
        }
        Ok(())
    }

    #[tokio::test]
    async fn disconnected_story_reaction_is_audited_once_without_the_emoji() -> Result<()> {
        let (_dir, app, account) = crate::compose::tests::offline().await?;
        let target = Target::offline(PeerId::user(5).unwrap(), None);
        let request = SendReaction {
            peer: target.peer.into(),
            story_id: 27,
            reaction: t::ReactionEmoji {
                emoticon: "👍".into(),
            }
            .into(),
            add_to_recent: false,
        };
        let send = || app.audited(submit(&app, &account, target, &request));
        let error = crate::failure(&send().await.unwrap_err());
        assert_eq!(error["error"]["code"], "SEND_UNCONFIRMED");
        assert_eq!(
            error["error"]["detail"],
            json!({"delivery":"unknown","chat_id":5,"reply_story_id":27})
        );
        app.stop.cancel();
        assert_eq!(
            crate::failure(&send().await.unwrap_err())["error"]["code"],
            "CANCELLED"
        );
        let log = std::fs::read_to_string(app.config.data_dir.join("audit.jsonl"))?;
        assert!(!log.contains("👍"));
        let rows = log
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["action"], "send_story_reaction");
        assert_eq!(rows[0]["id"], rows[1]["id"]);
        assert_eq!(rows[1]["ok"], false);
        Ok(())
    }
}
