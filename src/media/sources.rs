use super::*;
use tl::enums as e;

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
        return Source::new(
            chat,
            id,
            msg.media().context(NO_MEDIA)?,
            msg.text(),
            json!({"msg_id":id,"topic_id":message_topic(&msg)}),
        );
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
    profiles(account, peer, t, 1)
        .await?
        .pop()
        .context("PHOTO_NOT_FOUND: profile photo unavailable")
}
pub(super) async fn profiles(
    account: &Account,
    peer: grammers_client::session::types::PeerRef,
    t: &Value,
    limit: usize,
) -> Result<Vec<Source>> {
    let chat = peer.id.bot_api_dialog_id().context(INVALID)?;
    let index = t["profile_photo_index"].as_u64().context(INVALID)?;
    let mut photos = account.client.iter_profile_photos(peer);
    let mut rows = Vec::new();
    for i in 0..index.checked_add(limit as u64).context(INVALID)? {
        let Some(photo) = photos.next().await? else {
            break;
        };
        if i >= index {
            rows.push(Source::new(
                chat,
                0,
                photo.into(),
                "",
                json!({"profile_photo_index":i}),
            )?)
        }
    }
    Ok(rows)
}
pub(super) async fn feed(
    app: &App,
    account: &Account,
    limit: usize,
    cursor: &Value,
) -> Result<(Vec<Source>, Option<String>)> {
    let (state, mut skip): (Option<String>, usize) = if cursor.is_null() {
        (None, 0)
    } else {
        let token = cursor
            .as_str()
            .filter(|s| s.len() <= 4096)
            .context(INVALID)?;
        serde_json::from_str(token).context(INVALID)?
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
                        return Ok((items, Some(json!([state, offset]).to_string())));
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
            next = Some(json!([res.state, 0]).to_string())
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
    let offset = if a["cursor"].is_null() {
        0
    } else {
        a["cursor"]
            .as_str()
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|i| *i > 0)
            .context(INVALID)?
    };
    let mut it = account
        .client
        .search_messages(peer)
        .filter(e::MessagesFilter::InputMessagesFilterPhotos)
        .offset_id(offset);
    let mut items = Vec::new();
    let mut cursor = None;
    for _ in 0..500 {
        let Some(m) = it.next().await? else {
            cursor = None;
            break;
        };
        let date = m.date().as_second();
        if date < start {
            cursor = None;
            break;
        }
        cursor = Some(m.id().to_string());
        if date > end || crate::record::chat_id(&m.raw) != Some(chat) || m.id() <= 0 {
            continue;
        }
        let actual = message_topic(&m);
        if topic.is_some() && topic != actual || !app.config.allows(chat, actual) {
            continue;
        }
        if let Some(media @ Media::Photo(_)) = m.media() {
            items.push(Source::new(
                chat,
                m.id(),
                media,
                m.text(),
                json!({"msg_id":m.id(),"topic_id":actual,"date":date}),
            )?);
            if items.len() == limit {
                break;
            }
        }
    }
    Ok((items, cursor))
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
            Source::new(
                chat,
                id,
                msg.media().context(NO_MEDIA)?,
                msg.text(),
                json!({"msg_id":id,"topic_id":actual}),
            )
        })
        .collect())
}
