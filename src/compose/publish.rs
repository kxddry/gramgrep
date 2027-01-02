//! Publish one personal story. Only updateStoryID ties the upload to this request.
use super::*;
use crate::{
    actions::{updates, with_detail},
    catalog::StoryAudience,
};
use grammers_client::tl::functions::stories::{CanSendStory, SendStory};

#[cfg(test)]
mod tests;

const STORY_PERIOD_SECONDS: i32 = 24 * 60 * 60;

pub(super) fn validate(app: &App, account: &Account, args: &Send) -> Result<()> {
    ensure!(
        args.account.as_deref() == Some(&account.label)
            && matches!(&args.chat, crate::catalog::Peer::Name(name) if name == "me"),
        "INVALID_ARGUMENT: publishing a story requires an explicit account and chat=me"
    );
    ensure!(
        !app.config.restricted(),
        "ACCESS_DENIED: a chat allowlist cannot authorize a story audience"
    );
    ensure!(
        args.reply_story_id.is_none()
            && args.reply_to.is_none()
            && args.topic_id.is_none()
            && args.schedule_at.is_none()
            && args.msg_id.is_none()
            && args.reaction.is_none()
            && args.remove_reaction.is_none()
            && args.big.is_none()
            && args.voice_note != Some(true)
            && args.clear_draft.is_none()
            && args.quote.is_none()
            && args.quote_offset.is_none()
            && args.silent.is_none()
            && args.link_preview.is_none(),
        "INVALID_ARGUMENT: story_audience is only for publishing one photo or video with an optional caption"
    );
    uploads::story_media(args)
}

pub(super) async fn check_slot(app: &App, account: &Account) -> Result<()> {
    app.charge(&account.label, "default", None)?;
    let e::stories::CanSendStoryCount::Count(slots) = account
        .client
        .invoke(&CanSendStory {
            peer: e::InputPeer::PeerSelf,
        })
        .await?;
    ensure!(
        slots.count_remains > 0,
        "STORIES_TOO_MUCH: no available story slots"
    );
    Ok(())
}

fn request(audience: StoryAudience, media: e::InputMedia, (caption, entities): Body) -> SendStory {
    let rule = match audience {
        StoryAudience::Everyone => e::InputPrivacyRule::InputPrivacyValueAllowAll,
        StoryAudience::Contacts => e::InputPrivacyRule::InputPrivacyValueAllowContacts,
        StoryAudience::CloseFriends => e::InputPrivacyRule::InputPrivacyValueAllowCloseFriends,
    };
    SendStory {
        peer: e::InputPeer::PeerSelf,
        media,
        caption: (!caption.is_empty()).then_some(caption),
        entities,
        privacy_rules: vec![rule],
        random_id: rand::random(),
        period: Some(STORY_PERIOD_SECONDS),
        pinned: false,
        noforwards: false,
        media_areas: None,
        fwd_modified: false,
        fwd_from_id: None,
        fwd_from_story: None,
        albums: None,
        music: None,
    }
}

pub(super) async fn publish(
    app: &App,
    account: &Account,
    target: Target,
    args: &Send,
    media: e::InputMedia,
    body: Body,
) -> Result<Output> {
    let audience = args
        .story_audience
        .context("INVALID_ARGUMENT: story_audience required")?;
    ensure!(
        target.cid == account.user_id && target.topic.is_none(),
        "PEER_MISMATCH: personal stories require the current account"
    );
    ensure!(!app.stop.is_cancelled(), "CANCELLED: server shutting down");
    let call = request(audience, media, body);
    app.charge(&account.label, "write", Some(target.cid))?;
    app.audit("send", &account.label, target.cid, "publish_story")?;
    crate::audit::on_dispatch_timeout(unconfirmed());
    let response = account
        .client
        .invoke(&call)
        .await
        .map_err(|err| delivery::send_error_or(err, unconfirmed))?;
    confirm(&account.label, target, audience, call.random_id, &response)
}

fn unconfirmed() -> anyhow::Error {
    with_detail(
        anyhow::anyhow!(
            "SEND_UNCONFIRMED: check this account's active stories and audience. Do not resend"
        ),
        json!({"delivery":"unknown"}),
    )
}

// Telegram may include only the ID mapping, only audience flags alongside it,
// or also explicit privacy rules. Report verification only for positive evidence.
fn verify_audience(item: &t::StoryItem, audience: StoryAudience) -> Result<bool> {
    let expected = match audience {
        StoryAudience::Everyone => e::PrivacyRule::PrivacyValueAllowAll,
        StoryAudience::Contacts => e::PrivacyRule::PrivacyValueAllowContacts,
        StoryAudience::CloseFriends => e::PrivacyRule::PrivacyValueAllowCloseFriends,
    };
    // TDLib treats a final disallow-all as an implicit default.
    let rules = item.privacy.as_deref().map(|rules| {
        rules
            .strip_suffix(&[e::PrivacyRule::PrivacyValueDisallowAll])
            .unwrap_or(rules)
    });
    let flagged = item.public || item.contacts || item.close_friends || item.selected_contacts;
    if flagged && record::story_audience(item) != Some(audience.as_str())
        || rules.is_some_and(|rules| rules != [expected])
    {
        return Err(unconfirmed());
    }
    Ok(item.privacy.is_some() || flagged)
}

fn confirm(
    label: &str,
    target: Target,
    audience: StoryAudience,
    random_id: i64,
    result: &e::Updates,
) -> Result<Output> {
    let updates = updates(result);
    let mut ids = updates.iter().filter_map(|u| match u {
        e::Update::StoryId(m) if m.random_id == random_id => Some(m.id),
        _ => None,
    });
    let id = ids.next().ok_or_else(unconfirmed)?;
    if id <= 0 || ids.next().is_some() {
        return Err(unconfirmed());
    }
    let mut story = None;
    for update in updates {
        match update {
            e::Update::StoryId(m) if m.id == id && m.random_id != random_id => {
                return Err(unconfirmed());
            }
            e::Update::Story(s) if s.story.id() == id => {
                let e::StoryItem::Item(item) = &s.story else {
                    return Err(unconfirmed());
                };
                // For personal stories the owner is authoritative even when out is unset.
                if story.is_some()
                    || PeerId::from(&s.peer) != target.peer.id
                    || item
                        .from_id
                        .as_ref()
                        .is_some_and(|p| PeerId::from(p) != target.peer.id)
                    || item.pinned
                    || item.expire_date.checked_sub(item.date) != Some(STORY_PERIOD_SECONDS)
                {
                    return Err(unconfirmed());
                }
                story = Some(item);
            }
            _ => {}
        }
    }
    let mut data = json!({
        "sent":true, "published":true, "delivery_state":"published",
        "account":label, "peer_id":target.cid, "story_id":id,
        "story_audience":audience, "audience_verified":false,
    });
    if let Some(item) = story {
        data["audience_verified"] = json!(verify_audience(item, audience)?);
        data["date_utc"] = json!(record::iso(item.date));
        data["expire_date_utc"] = json!(record::iso(item.expire_date));
        data["pinned"] = json!(item.pinned);
    }
    Ok(Output::new(data))
}
