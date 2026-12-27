use super::*;
use grammers_client::{
    media::Photo,
    session::types::{PeerKind, PeerRef},
};
use tl::enums as e;

const MAX_PHOTO_SCAN: usize = 500;
const FEED_LIMIT: usize = 50;

// Do not consume a page in the cursor cache until its tiles have been handled.
// The first offset after a scan may itself belong to a disallowed topic.
pub(super) struct Page<'a> {
    pub(super) name: &'static str,
    pub(super) current: Option<&'a str>,
    pub(super) next: Option<Position>,
}

pub(super) struct Position {
    pub(super) scope: Value,
    pub(super) offset: Value,
}

pub(super) enum Listing {
    Feed { limit: usize },
    Photos { limit: usize, start: i64, end: i64 },
    Profiles { limit: usize, index: i32 },
}

impl Listing {
    pub(super) fn select(a: &Media, act: MediaAction) -> Result<Option<Self>> {
        let limit = a.limit.map_or(SHEET_LIMIT, |n| n as usize);
        let dates = a.from_date.is_some() || a.to_date.is_some();
        if matches!(&a.chat, Some(Peer::Name(name)) if matches!(name.as_str(), "feed" | "stories_feed"))
        {
            ensure!(
                !dates && a.topic_id.is_none() && a.selector_count() == 0,
                INVALID
            );
            let max = match act {
                MediaAction::Info => FEED_LIMIT,
                MediaAction::Sheet => SHEET_LIMIT,
                _ => bail!("{INVALID}"),
            };
            ensure!((1..=max).contains(&limit), INVALID);
            return Ok(Some(Self::Feed { limit }));
        }
        if dates {
            ensure!(
                a.selector_count() == 0 && a.chat.is_some() && act == MediaAction::Sheet,
                INVALID
            );
            ensure!((1..=SHEET_LIMIT).contains(&limit), INVALID);
            ensure!(
                a.from_date
                    .iter()
                    .chain(&a.to_date)
                    .all(|s| !s.trim().is_empty()),
                INVALID
            );
            let start =
                crate::history::date(a.from_date.as_deref(), false)?.map_or(i64::MIN, i64::from);
            let end = crate::history::date(a.to_date.as_deref(), true)?.map_or(i64::MAX, i64::from);
            ensure!(start <= end, INVALID);
            return Ok(Some(Self::Photos { limit, start, end }));
        }
        if let (MediaAction::Sheet, Some(index)) = (act, a.profile_photo_index) {
            ensure!(
                a.cursor.is_none() && (1..=SHEET_LIMIT).contains(&limit),
                INVALID
            );
            ensure!(
                a.selector_count() == 1 && a.chat.is_some() && a.topic_id.is_none() && index >= 0,
                INVALID
            );
            return Ok(Some(Self::Profiles { limit, index }));
        }
        Ok(None)
    }

    pub(super) async fn load<'a>(
        self,
        app: &App,
        account: &Account,
        a: &'a Media,
    ) -> Result<(Vec<Source>, Page<'a>)> {
        let current = a.cursor.as_deref();
        let (name, items, next) = match self {
            Self::Feed { limit } => {
                let (items, next) = feed(app, account, limit, current).await?;
                ("stories_feed", items, next)
            }
            Self::Photos { limit, start, end } => {
                let (items, next) = photos(app, account, a, limit, start, end).await?;
                ("chat_photos", items, next)
            }
            Self::Profiles { limit, index } => {
                let (peer, chat) = resolve(app, account, a.chat.as_ref().context(INVALID)?).await?;
                app.config.require(chat, None)?;
                let items = profiles(app, account, peer, index, limit).await?;
                ("profile_photos", items, None)
            }
        };
        Ok((
            items,
            Page {
                name,
                current,
                next,
            },
        ))
    }
}

async fn resolve(app: &App, account: &Account, chat: &Peer) -> Result<(PeerRef, i64)> {
    let peer = session::resolve(app, account, chat).await?;
    let id = peer.id.bot_api_dialog_id().context(INVALID)?;
    app.charge(&account.label, "media", Some(id))?;
    Ok((peer, id))
}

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
        Attachment::from_raw(x.media).context(NO_MEDIA)?,
        x.caption.as_deref().unwrap_or(""),
        json!({"story_id":x.id,"date":x.date,"expire_date":x.expire_date}),
    )
}

pub(super) async fn fetch(app: &App, account: &Account, t: &MediaTarget) -> Result<Source> {
    let (peer, chat) = resolve(app, account, t.chat.as_ref().context(INVALID)?).await?;
    if let Some(id) = t.msg_id {
        let msg = session::verified(app, account, peer, id, t.topic_id).await?;
        return message(chat, &msg, message_topic(&msg));
    }
    app.config.require(chat, None)?;
    if let Some(id) = t.story_id {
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
    profiles(
        app,
        account,
        peer,
        t.profile_photo_index.context(INVALID)?,
        1,
    )
    .await?
    .pop()
    .context("PHOTO_NOT_FOUND: profile photo unavailable")
}
async fn profiles(
    app: &App,
    account: &Account,
    peer: PeerRef,
    index: i32,
    limit: usize,
) -> Result<Vec<Source>> {
    let chat = peer.id.bot_api_dialog_id().context(INVALID)?;
    ensure!(index >= 0, INVALID);
    let photos = if peer.id.kind() == PeerKind::User {
        // The user API supports an exact offset. The grammers iterator
        // always starts at zero, even when only one old photo is requested.
        let response = account
            .client
            .invoke(&tl::functions::photos::GetUserPhotos {
                user_id: peer.into(),
                offset: index,
                max_id: 0,
                limit: limit.try_into().context(INVALID)?,
            })
            .await?;
        match response {
            e::photos::Photos::Photos(p) => p.photos,
            e::photos::Photos::Slice(p) => p.photos,
        }
    } else {
        ensure!((index as usize) < MAX_PHOTO_SCAN, INVALID);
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
                json!({"profile_photo_index":index as usize + i}),
            )
        })
        .collect()
}

// Keep Telegram offsets server-side. The last scanned photo can belong to
// a disallowed topic, and feed state belongs to one Telegram identity.
async fn feed(
    app: &App,
    account: &Account,
    limit: usize,
    cursor: Option<&str>,
) -> Result<(Vec<Source>, Option<Position>)> {
    let scope = json!(["media:feed", account.label, account.user_id]);
    let (state, mut skip): (Option<String>, usize) = if let Some(token) = cursor {
        serde_json::from_value(app.load_media_position(&scope, token)?).context(INVALID)?
    } else {
        (None, 0)
    };
    app.charge(&account.label, "media", None)?;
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
                            Some(Position {
                                scope,
                                offset: json!([state, offset]),
                            }),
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
            next = Some(Position {
                scope,
                offset: json!([res.state, 0]),
            })
        }
    }
    Ok((items, next))
}

async fn photos(
    app: &App,
    account: &Account,
    a: &Media,
    limit: usize,
    start: i64,
    end: i64,
) -> Result<(Vec<Source>, Option<Position>)> {
    let (peer, chat) = resolve(app, account, a.chat.as_ref().context(INVALID)?).await?;
    let topic = a.topic_id;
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
    let offset = if let Some(token) = &a.cursor {
        let offset: i32 =
            serde_json::from_value(app.load_media_position(&scope, token)?).context(INVALID)?;
        ensure!(offset > 0, INVALID);
        offset
    } else {
        0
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
    Ok((
        items,
        cursor.map(|id| Position {
            scope,
            offset: json!(id),
        }),
    ))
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
    targets: &[&MediaTarget],
) -> Result<Vec<Result<Source>>> {
    let first = targets.first().context(INVALID)?;
    let (peer, chat) = resolve(app, account, first.chat.as_ref().context(INVALID)?).await?;
    let stories = first.story_id.is_some();
    let ids = targets
        .iter()
        .map(|t| if stories { t.story_id } else { t.msg_id })
        .collect::<Option<Vec<_>>>()
        .context(INVALID)?;
    // As in session::verified, reject a disallowed explicit topic before
    // fetching. A duplicate id requested in another topic still needs its own
    // check against the message Telegram actually returned.
    let mut unique = ids
        .iter()
        .zip(targets)
        .filter_map(|(&id, t)| {
            (t.topic_id.is_none() || app.config.allows(chat, t.topic_id)).then_some(id)
        })
        .collect::<Vec<_>>();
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
    let messages = if unique.is_empty() {
        Vec::new()
    } else {
        app.charge(&account.label, "history", Some(chat))?;
        account.client.get_messages_by_id(peer, &unique).await?
    };
    Ok(ids
        .into_iter()
        .zip(targets)
        .map(|(id, t)| {
            if t.topic_id.is_some() {
                app.config.require(chat, t.topic_id)?;
            }
            let msg = messages
                .iter()
                .flatten()
                .find(|m| m.id() == id && crate::record::chat_id(&m.raw) == Some(chat))
                .context("MESSAGE_NOT_FOUND: message unavailable")?;
            let actual = message_topic(msg);
            ensure!(
                t.topic_id.is_none() || actual == t.topic_id,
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

    #[test]
    fn photo_dates_match_history_at_fractional_and_naive_boundaries() -> Result<()> {
        for (lower, upper, expected_start, expected_end) in [
            (
                "1970-01-01T01:00:00.001+01:00",
                "1970-01-01T00:00:02.999Z",
                1,
                2,
            ),
            ("1970-01-01T00:00:01.000", "1970-01-01 00:00:02", 1, 2),
            ("1970-01-01", "1970-01-01", 0, 86_399),
        ] {
            let args = Media {
                chat: Some(Peer::Id(-55)),
                from_date: Some(lower.to_owned()),
                to_date: Some(upper.to_owned()),
                ..Default::default()
            };
            let Some(Listing::Photos { start, end, .. }) =
                Listing::select(&args, MediaAction::Sheet)?
            else {
                panic!("expected photo listing")
            };
            assert_eq!((start, end), (expected_start, expected_end));
        }
        Ok(())
    }

    #[tokio::test]
    async fn group_photo_scan_is_bounded_before_fetching() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(Default::default(), &root.path().join("test.env"))?;
        let app = App::start(cfg, true).await?;
        let account = Account::offline("default", 77);
        let peer = PeerId::chat(55).unwrap().to_ambient_ref();
        let err = profiles(&app, &account, peer, MAX_PHOTO_SCAN as i32, 1)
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
        let cursor = app.save_media_position(scope.clone(), hidden.clone());
        assert_ne!(cursor, "1234567890");
        assert_eq!(app.load_media_position(&scope, &cursor)?, hidden);
        assert!(app.load_media_position(&scope, "1234567890").is_err());
        for other in [
            json!(["media:photos", "a", 78, -55, 13, 0, 5000]),
            json!(["media:photos", "a", 77, -55, 14, 0, 5000]),
            json!(["media:photos", "a", 77, -55, 13, 1, 5000]),
            json!(["media:feed", "a", 77]),
        ] {
            assert!(app.load_media_position(&other, &cursor).is_err());
        }
        Ok(())
    }
}
