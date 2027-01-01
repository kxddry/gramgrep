//! An ordinary text message is never a fallback for an unavailable story.
use super::*;
use grammers_client::tl::functions::stories::GetPeerStories;

pub(super) fn validate(args: &Send) -> Result<Option<i32>> {
    let Some(id) = optional_id(args.reply_story_id)? else {
        return Ok(None);
    };
    ensure!(
        args.account.is_some()
            && args.reply_to.is_none()
            && args.topic_id.is_none()
            && args.schedule_at.is_none()
            && args.file_path.is_none()
            && args.file_paths.is_none(),
        "INVALID_ARGUMENT: reply_story_id requires an explicit account and immediate text without reply_to, topic_id or files"
    );
    Ok(Some(id))
}

fn checked_header(
    peer: PeerRef,
    id: i32,
    stories: t::PeerStories,
    now: i64,
) -> Result<e::InputReplyTo> {
    ensure!(
        PeerId::from(&stories.peer) == peer.id,
        "PEER_MISMATCH: unexpected story owner"
    );
    ensure!(
        stories.stories.iter().any(|entry| matches!(entry,
            e::StoryItem::Item(item) if item.id == id && i64::from(item.expire_date) > now)),
        "STORY_NOT_FOUND: story expired or unavailable"
    );
    Ok(t::InputReplyToStory {
        peer: peer.into(),
        story_id: id,
    }
    .into())
}

pub(super) async fn header(
    app: &App,
    account: &Account,
    peer: PeerRef,
    id: i32,
) -> Result<e::InputReplyTo> {
    ensure!(
        app.enabled("people"),
        "TOOL_DISABLED: reply_story_id requires people"
    );
    ensure!(
        peer.id.kind() == PeerKind::User,
        "INVALID_ARGUMENT: story replies require a user chat"
    );
    app.charge(&account.label, "default", None)?;
    let e::stories::PeerStories::Stories(page) = account
        .client
        .invoke(&GetPeerStories { peer: peer.into() })
        .await?;
    let e::PeerStories::Stories(stories) = page.stories;
    checked_header(peer, id, stories, Utc::now().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_client::tl::{Deserializable, Serializable};

    #[test]
    fn story_reply_checks_the_live_owner_and_expiry() -> Result<()> {
        let peer = PeerId::user(5).unwrap().to_ambient_ref();
        let raw = [
            0u32.to_bytes(),
            27i32.to_bytes(),
            10i32.to_bytes(),
            20i32.to_bytes(),
            e::MessageMedia::Empty.to_bytes(),
        ]
        .concat();
        let entry = t::StoryItem::from_bytes(&raw)?;
        let stories = |owner| t::PeerStories {
            peer: t::PeerUser { user_id: owner }.into(),
            max_read_id: None,
            stories: vec![entry.clone().into()],
        };
        let header = checked_header(peer, 27, stories(5), 19)?;
        assert!(
            matches!(header, e::InputReplyTo::Story(h) if h.story_id == 27 && h.peer == peer.into())
        );
        assert!(checked_header(peer, 27, stories(6), 19).is_err());
        assert!(checked_header(peer, 27, stories(5), 20).is_err());
        assert!(checked_header(peer, 28, stories(5), 19).is_err());
        let mut removed = stories(5);
        removed.stories = vec![t::StoryItemDeleted { id: 27 }.into()];
        assert!(checked_header(peer, 27, removed, 19).is_err());
        Ok(())
    }

    #[test]
    fn story_replies_are_unambiguous() -> Result<()> {
        let base = json!({"chat":5,"account":"work","text":"hello","reply_story_id":27});
        assert_eq!(validate(&serde_json::from_value(base.clone())?)?, Some(27));
        for (key, value) in [
            ("account", Value::Null),
            ("reply_story_id", json!(0)),
            ("topic_id", json!(1)),
            ("reply_to", json!(27)),
            ("schedule_at", json!("later")),
            ("file_path", json!("doc.pdf")),
        ] {
            let mut input = base.clone();
            input[key] = value;
            assert!(validate(&serde_json::from_value(input)?).is_err());
        }
        Ok(())
    }
}
