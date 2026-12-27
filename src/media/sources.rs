use super::*;
use grammers_client::{media::Photo, session::types::PeerKind};
use tl::enums as e;

const MAX_PHOTO_SCAN: usize = 500;

fn message(
    chat: i64,
    msg: &grammers_client::message::Message,
    topic: Option<i32>,
) -> Result<Source> {
    let mut info = json!({"msg_id":msg.id(),"topic_id":topic});
    if let e::Message::Message(m) = &msg.raw
        && let Some(ttl) = m.ttl_period.filter(|&s| s > 0)
    {
        info["ttl_period"] = json!(ttl);
    }
    Source::new(
        chat,
        msg.id(),
        msg.media().context(NO_MEDIA)?,
        msg.text(),
        info,
    )
}

fn story(chat: i64, x: tl::types::StoryItem) -> Result<Source> {
    ensure!(x.id > 0, "{INVALID}");
    Source::new(
        chat,
        -x.id,
        Media::from_raw(x.media).context(NO_MEDIA)?,
        x.caption.as_deref().unwrap_or(""),
        json!({"story_id":x.id,"date":x.date,"expire_date":x.expire_date}),
    )
}

pub(super) async fn fetch(app: &App, account: &Account, t: &Value) -> Result<Source> {
    let peer = session::resolve(app, account, &t["chat"]).await?;
    let chat = peer.id.bot_api_dialog_id().context(INVALID)?;
    if !t["msg_id"].is_null() {
        let id = positive(&t["msg_id"])?;
        let topic = t
            .get("topic_id")
            .filter(|v| !v.is_null())
            .map(positive)
            .transpose()?;
        let msg = session::verified(app, account, peer, id, topic).await?;
        return message(chat, &msg, message_topic(&msg));
    }
    app.config.require(chat, None)?;
    if !t["story_id"].is_null() {
        let id = positive(&t["story_id"])?;
        let e::stories::Stories::Stories(result) = account
            .client
            .invoke(&tl::functions::stories::GetStoriesById {
                peer: peer.into(),
                id: vec![id],
            })
            .await?;
        for entry in result.stories {
            if let e::StoryItem::Item(x) = entry
                && x.id == id
            {
                return story(chat, *x);
            }
        }
        bail!("STORY_NOT_FOUND: story unavailable");
    }
    profiles(app, account, peer, t, 1)
        .await?
        .pop()
        .context("PHOTO_NOT_FOUND: profile photo unavailable")
}
pub(super) async fn profiles(
    app: &App,
    account: &Account,
    peer: grammers_client::session::types::PeerRef,
    t: &Value,
    limit: usize,
) -> Result<Vec<Source>> {
    let chat = peer.id.bot_api_dialog_id().context(INVALID)?;
    let index = t["profile_photo_index"].as_u64().context(INVALID)?;
    let photos = if peer.id.kind() == PeerKind::User {
        // The user API supports an exact offset. The grammers iterator
        // always starts at zero, even when only one old photo is requested.
        let response = account
            .client
            .invoke(&tl::functions::photos::GetUserPhotos {
                user_id: peer.into(),
                offset: index.try_into().context(INVALID)?,
                max_id: 0,
                limit: limit.try_into().context(INVALID)?,
            })
            .await?;
        match response {
            e::photos::Photos::Photos(p) => p.photos,
            e::photos::Photos::Slice(p) => p.photos,
        }
    } else {
        ensure!(index < MAX_PHOTO_SCAN as u64, INVALID);
        app.charge(&account.label, "search", Some(chat))?;
        let mut it = account
            .client
            .search_messages(peer)
            .filter(e::MessagesFilter::InputMessagesFilterChatPhotos)
            .limit(MAX_PHOTO_SCAN);
        let mut skip = index;
        let mut photos = Vec::new();
        while let Some(m) = it.next().await? {
            if crate::record::chat_id(&m.raw) != Some(chat) {
                continue;
            }
            if let Some(e::MessageAction::ChatEditPhoto(change)) = m.action() {
                if skip > 0 {
                    skip -= 1;
                } else {
                    photos.push(change.photo.clone());
                    if photos.len() == limit {
                        break;
                    }
                }
            }
        }
        photos
    };
    photos
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(i, photo)| {
            Source::new(
                chat,
                0,
                Photo::from_raw(photo).into(),
                "",
                json!({"profile_photo_index":index + i as u64}),
            )
        })
        .collect()
}

// Keep Telegram offsets server-side. The last scanned photo can belong to
// a disallowed topic, and feed state belongs to one Telegram identity.
fn position(app: &App, scope: &Value, cursor: &Value) -> Result<Value> {
    if cursor.is_null() {
        return Ok(Value::Null);
    }
    app.positions(scope, Some(cursor.as_str().context(INVALID)?))?
        .remove("media")
        .context(INVALID)
}

fn save_position(app: &App, scope: Value, position: Value) -> String {
    app.save_page(scope, [("media".to_owned(), position)].into())
}

pub(super) async fn feed(
    app: &App,
    account: &Account,
    limit: usize,
    cursor: &Value,
) -> Result<(Vec<Source>, Option<String>)> {
    let scope = json!(["media:feed", account.label, account.user_id]);
    let (state, mut skip): (Option<String>, usize) = if cursor.is_null() {
        (None, 0)
    } else {
        serde_json::from_value(position(app, &scope, cursor)?).context(INVALID)?
    };
    let res = account
        .client
        .invoke(&tl::functions::stories::GetAllStories {
            next: state.is_some(),
            hidden: false,
            state: state.clone(),
        })
        .await?;
    let mut items = Vec::new();
    let mut next = None;
    if let e::stories::AllStories::Stories(res) = res {
        let mut offset = 0usize;
        for e::PeerStories::Stories(peer) in res.peer_stories {
            let Some(chat) = PeerId::from(peer.peer).bot_api_dialog_id() else {
                continue;
            };
            if !app.config.allows(chat, None) {
                continue;
            }
            for entry in peer.stories {
                if let e::StoryItem::Item(x) = entry
                    && let Ok(source) = story(chat, *x)
                {
                    if items.len() == limit {
                        return Ok((
                            items,
                            Some(save_position(app, scope, json!([state, offset]))),
                        ));
                    }
                    offset += 1;
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    items.push(source);
                }
            }
        }
        if res.has_more {
            ensure!(res.state.len() <= 4096, INVALID);
            next = Some(save_position(app, scope, json!([res.state, 0])))
        }
    }
    Ok((items, next))
}
fn bound(v: &Value, end: bool) -> Result<i64> {
    if v.is_null() {
        return Ok(if end { i64::MAX } else { i64::MIN });
    }
    let s = v.as_str().context(INVALID)?;
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .context(INVALID)?
            .and_utc()
            .timestamp()
            + if end { 86399 } else { 0 });
    }
    Ok(chrono::DateTime::parse_from_rfc3339(s)
        .context(INVALID)?
        .timestamp())
}
pub(super) async fn photos(
    app: &App,
    account: &Account,
    a: &Value,
    limit: usize,
) -> Result<(Vec<Source>, Option<String>)> {
    let start = bound(&a["from_date"], false)?;
    let end = bound(&a["to_date"], true)?;
    ensure!(start <= end, "{INVALID}");
    let peer = session::resolve(app, account, &a["chat"]).await?;
    let chat = peer.id.bot_api_dialog_id().context(INVALID)?;
    let topic = a
        .get("topic_id")
        .filter(|v| !v.is_null())
        .map(positive)
        .transpose()?;
    if topic.is_some() {
        app.config.require(chat, topic)?;
    }
    let scope = json!([
        "media:photos",
        account.label,
        account.user_id,
        chat,
        topic,
        start,
        end
    ]);
    let offset = if a["cursor"].is_null() {
        0
    } else {
        positive(&position(app, &scope, &a["cursor"])?)?
    };
    app.charge(&account.label, "search", Some(chat))?;
    let mut it = account
        .client
        .search_messages(peer)
        .filter(e::MessagesFilter::InputMessagesFilterPhotos)
        .offset_id(offset);
    let mut items = Vec::new();
    let mut cursor = None;
    for _ in 0..MAX_PHOTO_SCAN {
        let Some(m) = it.next().await? else {
            cursor = None;
            break;
        };
        let date = m.date().as_second();
        if date < start {
            cursor = None;
            break;
        }
        if crate::record::chat_id(&m.raw) != Some(chat) || m.id() <= 0 {
            continue;
        }
        cursor = Some(m.id());
        if date > end {
            continue;
        }
        let actual = message_topic(&m);
        if topic.is_some() && topic != actual || !app.config.allows(chat, actual) {
            continue;
        }
        if matches!(&m.raw, e::Message::Message(raw) if matches!(raw.media, Some(e::MessageMedia::Photo(_))))
        {
            let mut item = message(chat, &m, actual)?;
            item.info["date"] = json!(date);
            items.push(item);
            if items.len() == limit {
                break;
            }
        }
    }
    Ok((items, cursor.map(|id| save_position(app, scope, json!(id)))))
}

fn message_topic(m: &grammers_client::message::Message) -> Option<i32> {
    use grammers_client::peer::Peer;
    let forum = match m.peer() {
        Some(Peer::Group(g)) => matches!(&g.raw,e::Chat::Channel(c) if c.forum),
        Some(Peer::Channel(c)) => c.raw.forum,
        _ => false,
    };
    crate::record::topic_in(&m.raw, forum)
}

// Resolve and fetch one peer at a time, keeping per-item failures in input order.
pub(super) async fn group(
    app: &App,
    account: &Account,
    targets: &[Value],
) -> Result<Vec<Result<Source>>> {
    let first = &targets[0];
    let peer = session::resolve(app, account, &first["chat"]).await?;
    let chat = peer.id.bot_api_dialog_id().context(INVALID)?;
    let stories = first["story_id"].is_number();
    let key = if stories { "story_id" } else { "msg_id" };
    let ids = targets
        .iter()
        .map(|t| positive(&t[key]))
        .collect::<Result<Vec<_>>>()?;
    let mut unique = ids.clone();
    unique.sort_unstable();
    unique.dedup();
    if stories {
        app.config.require(chat, None)?;
        let e::stories::Stories::Stories(result) = account
            .client
            .invoke(&tl::functions::stories::GetStoriesById {
                peer: peer.into(),
                id: unique,
            })
            .await?;
        return Ok(ids
            .iter()
            .map(|id| {
                let x = result
                    .stories
                    .iter()
                    .find_map(|s| match s {
                        e::StoryItem::Item(x) if x.id == *id => Some(x),
                        _ => None,
                    })
                    .context("STORY_NOT_FOUND: story unavailable")?;
                story(chat, *x.clone())
            })
            .collect());
    }
    app.charge(&account.label, "history", Some(chat))?;
    let messages = account.client.get_messages_by_id(peer, &unique).await?;
    Ok(ids
        .into_iter()
        .zip(targets)
        .map(|(id, t)| {
            let msg = messages
                .iter()
                .flatten()
                .find(|m| m.id() == id && crate::record::chat_id(&m.raw) == Some(chat))
                .context("MESSAGE_NOT_FOUND: message unavailable")?;
            let actual = message_topic(msg);
            ensure!(
                t["topic_id"].is_null() || actual == Some(positive(&t["topic_id"])?),
                "TOPIC_ACCESS_DENIED: message outside requested topic"
            );
            app.config.require(chat, actual)?;
            message(chat, msg, actual)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn group_photo_scan_is_bounded_before_fetching() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(Default::default(), &root.path().join("test.env"))?;
        let app = App::start(cfg, true).await?;
        let account = Account::offline("default", 77);
        let peer = PeerId::chat(55).unwrap().to_ambient_ref();
        let args = json!({"profile_photo_index":MAX_PHOTO_SCAN});
        let err = profiles(&app, &account, peer, &args, 1)
            .await
            .err()
            .unwrap();
        assert_eq!(err.to_string(), INVALID);
        Ok(())
    }

    #[tokio::test]
    async fn private_scan_offsets_are_opaque_and_scoped() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(Default::default(), &root.path().join("test.env"))?;
        let app = App::start(cfg, true).await?;
        let scope = json!(["media:photos", "a", 77, -55, 13, 0, 5000]);
        let hidden = json!(1234567890);
        let cursor = json!(save_position(&app, scope.clone(), hidden.clone()));
        assert_ne!(cursor, json!("1234567890"));
        assert_eq!(position(&app, &scope, &cursor)?, hidden);
        assert!(position(&app, &scope, &json!("1234567890")).is_err());
        for other in [
            json!(["media:photos", "a", 78, -55, 13, 0, 5000]),
            json!(["media:photos", "a", 77, -55, 14, 0, 5000]),
            json!(["media:photos", "a", 77, -55, 13, 1, 5000]),
            json!(["media:feed", "a", 77]),
        ] {
            assert!(position(&app, &other, &cursor).is_err());
        }
        Ok(())
    }
}
