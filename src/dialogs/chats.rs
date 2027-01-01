use super::*;
mod coverage;
mod saved;
use grammers_client::InvocationError;
use rusqlite::params;
use saved::{saved, tags};

impl ChatInfo {
    fn requires_whole_chat(self) -> bool {
        match self {
            Self::Participants
            | Self::Admins
            | Self::Banned
            | Self::Full
            | Self::Coverage
            | Self::Stats
            | Self::SavedTags
            | Self::SavedDialogs => true,
            // Topic and draft lists check each returned item's topic separately.
            Self::Folders | Self::Topics | Self::Drafts | Self::Migrated => false,
        }
    }
}

impl Chats {
    fn folder_id(&self) -> Option<i32> {
        self.archived.map(i32::from)
    }
}

fn cached(
    mirror: &crate::mirror::Mirror,
    label: &str,
    cid: i64,
    top: i64,
) -> Result<Option<(i64, i64, i64)>> {
    let db = mirror.lock()?;
    let (fresh, last, unread, mentions, reactions): (bool, i64, i64, i64, i64) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_state WHERE key=? AND value='1' AND datetime(updated_at)>=datetime('now','-180 seconds')),
        coalesce(max(top_message_id),0), coalesce(sum(unread_count),0),
        coalesce(sum(unread_mentions_count),0), coalesce(sum(unread_reactions_count),0)
        FROM topics WHERE account=? AND chat_id=?",
        params![format!("topics:{label}:{cid}"), label, cid],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    Ok((fresh && top > 0 && last >= top).then_some((unread, mentions, reactions)))
}

fn unavailable(c: &mut Value) {
    c["unread_count"] = Value::Null;
    c["unread_mentions_count"] = Value::Null;
    c["unread_unverified"] = json!(true);
}

fn forum_error(c: &mut Value, err: anyhow::Error) -> Result<()> {
    if crate::rate::is_flood_wait(&err)
        || matches!(err.downcast_ref::<InvocationError>(), Some(InvocationError::Rpc(rpc)) if rpc.code == 401)
    {
        return Err(err);
    }
    unavailable(c);
    Ok(())
}

pub(super) async fn forum(
    app: &App,
    ac: &Account,
    p: PeerRef,
    c: &mut Value,
    limit: Option<usize>,
    sync: bool,
) -> Result<bool> {
    let cid = id(p);
    let whole = app.config.allows(cid, None);
    if whole {
        c["raw_dialog_unread_count"] = c["unread_count"].clone();
        if limit.is_none()
            && let Some((count, mentions, reactions)) = cached(
                &app.mirror,
                &ac.label,
                cid,
                c["last_msg_id"].as_i64().unwrap_or_default(),
            )?
        {
            c["unread_count"] = json!(count);
            c["unread_mentions_count"] = json!(mentions);
            c["unread_reactions_count"] = json!(reactions);
            return Ok(false);
        }
    }
    unavailable(c);
    let started = Instant::now();
    let mut seen = HashSet::new();
    let mut topics: Vec<Value> = vec![];
    let mut offset = (0, 0, 0);
    let mut complete = false;
    let mut accurate = true;
    for _ in 0..10 {
        app.charge(&ac.label, "topics", Some(cid))?;
        let e::messages::ForumTopics::Topics(page) = ac
            .client
            .invoke(&f::messages::GetForumTopics {
                peer: p.into(),
                q: None,
                offset_date: offset.0,
                offset_id: offset.1,
                offset_topic: offset.2,
                limit: 100,
            })
            .await?;
        let before = seen.len();
        let peers = entities(ac, page.chats, page.users);
        let mut tail = None;
        for topic in page.topics {
            let fresh = seen.insert(topic.id());
            let e::ForumTopic::Topic(x) = topic else {
                if !fresh {
                    topics.retain(|row| row["id"] != topic.id());
                }
                continue;
            };
            ensure!(pid(&x.peer) == cid, "PEER_MISMATCH: unexpected forum topic");
            if !fresh {
                continue;
            }
            let top = topic_top(&page.messages, cid, x.id, x.top_message);
            let activity = top.and_then(parts).map(|k| k.2);
            let date = if page.order_by_create_date {
                x.date
            } else {
                activity.unwrap_or(x.date)
            };
            tail = Some((date, x.top_message, x.id));
            if !app.config.allows(cid, Some(x.id)) {
                continue;
            }
            if x.short {
                // A short topic lacks reliable read positions and counters.
                accurate = false;
                continue;
            }
            let e::PeerNotifySettings::Settings(s) = x.notify_settings;
            let muted = s
                .mute_until
                .map(|d| i64::from(d) > chrono::Utc::now().timestamp())
                .unwrap_or(c["is_muted"] == true);
            let mut item = json!({
                "topic_id":x.id,"id":x.id,"title":record::name(&x.title),
                "is_closed":x.closed,"is_pinned":x.pinned,"is_hidden":x.hidden,"is_muted":muted,
                "top_message":x.top_message,"top_message_id":x.top_message,"unread_count":x.unread_count,
                "unread_mentions_count":x.unread_mentions_count,"unread_reactions_count":x.unread_reactions_count,
                "read_inbox_max_id":x.read_inbox_max_id,"read_outbox_max_id":x.read_outbox_max_id,
                "created_at":iso(x.date),"last_activity_utc":activity.map(iso),"last_activity":activity.map(iso)
            });
            if limit.is_some()
                && let Some(m) = top
                && allowed_message(&app.config, c, m)
            {
                let row = message(ac, m, c, &peers);
                item["last_message"] = json!({"id":row["id"],"date":row["date_utc"],"sender":row["sender"],"out":row["out"],"text":row["text"].as_str().unwrap_or_default().chars().take(200).collect::<String>(),"media":row["media"]["kind"]});
            }
            topics.push(item);
        }
        if seen.len() >= page.count as usize {
            complete = accurate;
            break;
        }
        let Some(next) = tail else { break };
        if next == offset || seen.len() == before {
            break;
        }
        offset = next;
    }
    if sync && whole {
        app.mirror
            .save_topics(&ac.label, cid, &topics, complete, started)?;
    }
    if complete {
        for key in [
            "unread_count",
            "unread_mentions_count",
            "unread_reactions_count",
        ] {
            if whole || key != "unread_reactions_count" {
                c[key] = json!(
                    topics
                        .iter()
                        .filter_map(|row| row[key].as_i64())
                        .sum::<i64>()
                );
            }
        }
        c.as_object_mut().unwrap().remove("unread_unverified");
    }
    let partial = !complete || limit.is_some_and(|n| topics.len() > n);
    if let Some(n) = limit {
        topics.truncate(n);
        c["topics"] = Value::Array(topics);
    }
    Ok(partial)
}

fn topic_top(messages: &[e::Message], cid: i64, topic: i32, mid: i32) -> Option<&e::Message> {
    messages.iter().find(|m| {
        m.id() == mid && record::chat_id(m) == Some(cid) && record::topic_in(m, true) == Some(topic)
    })
}

async fn decorate(
    app: &App,
    ac: &Account,
    a: &Chats,
    p: PeerRef,
    c: &mut Value,
    d: &t::Dialog,
    page: (&[e::Message], &Entities),
) -> Result<()> {
    let cid = id(p);
    let whole = app.config.allows(cid, None);
    let (messages, peers) = page;
    if whole {
        c["read_inbox_max_id"] = json!(d.read_inbox_max_id);
        c["read_outbox_max_id"] = json!(d.read_outbox_max_id);
        c["unread_reactions_count"] = json!(d.unread_reactions_count);
    } else {
        unavailable(c);
    }
    if let Some(m) = messages
        .iter()
        .find(|m| parts(m).is_some_and(|(n, i, _)| n == cid && i == d.top_message))
        && allowed_message(&app.config, c, m)
    {
        let row = message(ac, m, c, peers);
        c["last_msg_id"] = json!(d.top_message);
        c["last_msg_at"] = row["date_utc"].clone();
        c["last_msg_out"] = row["out"].clone();
        if a.include_last_message == Some(true) {
            c["last_message"] = row;
        }
    }
    if c["is_forum"] == true && whole {
        c["raw_dialog_unread_count"] = json!(d.unread_count);
    }
    if c["is_forum"] == true
        && (!whole || d.unread_count > 0)
        && (!a.includes(ChatInfo::Topics) || a.chat.is_none())
        && let Err(err) = forum(app, ac, p, c, None, a.sync_to_db.unwrap_or(true)).await
    {
        forum_error(c, err)?;
    }
    Ok(())
}

pub(crate) async fn chats(app: &App, ac: &Account, a: &Chats, replayed: usize) -> Result<Output> {
    let started = Instant::now();
    let max = crate::accounts::page_size(a.limit(), replayed);
    let key = a.cursor_scope(&ac.label, ac.user_id);
    let mut pos = app.dialog_cursors.load(&key, a.cursor.as_deref())?;
    let sync = a.sync_to_db.unwrap_or(true);
    if let Some(chat) = &a.chat {
        ensure!(
            a.account.as_deref() != Some("all"),
            "INVALID_ARGUMENT: choose one account"
        );
        ensure!(
            a.cursor.is_none() || a.includes(ChatInfo::SavedDialogs),
            "INVALID_CURSOR: expected saved_dialogs"
        );
        let p = session::resolve(app, ac, chat).await?;
        app.charge(&ac.label, "peer_dialogs", Some(id(p)))?;
        if a.include.iter().flatten().any(|k| k.requires_whole_chat()) {
            app.config.require(id(p), None)?;
        }
        if a.includes(ChatInfo::SavedTags) || a.includes(ChatInfo::SavedDialogs) {
            ensure!(id(p) == ac.user_id, "INVALID_ARGUMENT: use Saved Messages");
        }
        let filters = Filters::new(app, ac, FilterSource::Chats(a)).await?;
        let mut c = card(ac, &ac.client.resolve_peer(p).await?);
        ensure!(c["id"] == id(p), "PEER_MISMATCH: unexpected chat");
        let page = dialogs(ac, std::iter::once(p)).await?;
        let peers = entities(ac, page.chats, page.users);
        for d in page.dialogs {
            if let e::Dialog::Dialog(d) = d
                && pid(&d.peer) == id(p)
            {
                filters.apply(&mut c, &d);
                decorate(app, ac, a, p, &mut c, &d, (&page.messages, &peers)).await?;
                break;
            }
        }
        if a.includes(ChatInfo::Folders) {
            c["folders"] = Value::Array(filters.folders)
        }
        let mut truncated = vec![];
        let mut cursor = None;
        if a.includes(ChatInfo::Topics) {
            ensure!(
                c["is_forum"] == true,
                "INVALID_ARGUMENT: topics require a forum"
            );
            if forum(app, ac, p, &mut c, Some(max), sync).await? {
                truncated.push(ChatInfo::Topics);
            }
        }
        if a.includes(ChatInfo::Drafts) {
            c["drafts"] =
                Value::Array(crate::compose::list_drafts(app, ac, Some(p), None, sync).await?);
        }
        if a.includes(ChatInfo::Full) {
            people::full(app, ac, p, &mut c).await?;
        }
        if a.includes(ChatInfo::Stats) {
            stats(ac, p, &mut c).await?;
        }
        for k in [ChatInfo::Participants, ChatInfo::Admins, ChatInfo::Banned] {
            if a.includes(k) && members(app, ac, p, &mut c, k, max.min(100)).await? {
                truncated.push(k);
            }
        }
        if a.includes(ChatInfo::SavedTags) {
            app.charge(&ac.label, "peer_dialogs", None)?;
            tags(ac, &mut c).await?;
        }
        if a.includes(ChatInfo::SavedDialogs)
            && saved(app, ac, &mut c, &mut pos, max.min(100)).await?
        {
            cursor = Some(app.dialog_cursors.save(key, pos));
            truncated.push(ChatInfo::SavedDialogs);
        }
        if sync {
            save_card(app, ac, &c, started)?;
        }
        coverage::attach(app, ac, a, std::slice::from_mut(&mut c))?;
        return Ok(Output::new(c).with_meta(json!({"truncated":!truncated.is_empty(),"truncated_sections":truncated,"next_cursor":cursor})));
    }
    let filters = Filters::new(app, ac, FilterSource::Chats(a)).await?;
    let folder_id = a.folder_id();
    let mut rows = vec![];
    let mut scanned = 0;
    let mut more = false;
    let mut unverified = vec![];
    let restricted = app.config.restricted();
    let mut resume = None;
    let mut has_visible_next = false;
    'pages: for page in 0..10 {
        let missing: Vec<_> = filters
            .explicit
            .iter()
            .filter(|(n, _)| !pos.folder_seen.contains(n))
            .take(100)
            .map(|(&n, p)| (n, p.clone()))
            .collect();
        let (ds, msgs, chats, users, total) = if pos.extras {
            if missing.is_empty() {
                more = false;
                break;
            }
            app.charge(&ac.label, "peer_dialogs", None)?;
            let peers = missing
                .iter()
                .map(|(_, peer)| t::InputDialogPeer { peer: peer.clone() }.into())
                .collect();
            let e::messages::PeerDialogs::Dialogs(x) = ac
                .client
                .invoke(&f::messages::GetPeerDialogs { peers })
                .await?;
            (x.dialogs, x.messages, x.chats, x.users, None)
        } else {
            if page > 0 {
                app.charge(&ac.label, "dialogs", None)?;
            }
            let r = ac
                .client
                .invoke(&f::messages::GetDialogs {
                    exclude_pinned: pos.seen > 0 && !pos.pinned,
                    folder_id,
                    offset_date: pos.date,
                    offset_id: pos.id,
                    offset_peer: pos.peer.clone(),
                    limit: 100,
                    hash: 0,
                })
                .await?;
            match r {
                e::messages::Dialogs::Dialogs(x) => (x.dialogs, x.messages, x.chats, x.users, None),
                e::messages::Dialogs::Slice(x) => (
                    x.dialogs,
                    x.messages,
                    x.chats,
                    x.users,
                    Some(pos.page_total(x.count)),
                ),
                _ => bail!("DIALOG_STATE_UNAVAILABLE: missing dialogs"),
            }
        };
        let entities = live_entities(app, ac, chats, users).await?;
        let before = pos.seen;
        let dialogs: Vec<_> = ds
            .into_iter()
            .filter_map(|x| {
                if let e::Dialog::Dialog(d) = x {
                    Some(d)
                } else {
                    None
                }
            })
            .collect();
        let mut skipping = pos.after.take();
        let n = dialogs.len();
        for (i, d) in dialogs.into_iter().enumerate() {
            let cid = pid(&d.peer);
            if let Some((anchor, _)) = skipping {
                if anchor == cid && d.pinned {
                    skipping = None;
                }
                continue;
            }
            if pos.extras && !missing.iter().any(|(n, _)| *n == cid) {
                continue;
            }
            scanned += 1;
            let (p, base) = entities
                .get(&cid)
                .context("DIALOG_STATE_UNAVAILABLE: missing peer")?;
            let date = msgs
                .iter()
                .filter_map(parts)
                .find(|&(c, m, _)| c == cid && m == d.top_message)
                .map_or(0, |t| t.2);
            if filters.explicit.contains_key(&cid) {
                pos.folder_seen.insert(cid);
            }
            if !pos.extras {
                advance(&mut pos, *p, d.top_message, date, d.pinned);
            }
            if !app.config.visible(cid)
                || folder_id.is_some_and(|v| v != d.folder_id.unwrap_or(0))
                || !kind_matches(base["type"].as_str().unwrap_or(""), a.chat_type, false)
                || (!a.includes(ChatInfo::Migrated)
                    && (!base["migrated_to"].is_null() || base["deactivated"] == true))
                || base["left"] == true
            {
                continue;
            }
            let mut c = base.clone();
            filters.apply(&mut c, &d);
            if !filters.accepts(&c, false) {
                continue;
            }
            decorate(app, ac, a, *p, &mut c, &d, (&msgs, &entities)).await?;
            if c["unread_unverified"] == true && c["is_forum"] == true {
                unverified.push(cid);
            }
            if !filters.accepts(&c, true) || (a.unread_only == Some(true) && !unread(&c)) {
                continue;
            }
            if rows.len() == max {
                has_visible_next = true;
                break 'pages;
            }
            if !pos.extras {
                c["in_dialogs"] = json!(c["deactivated"] != true && c["migrated_to"].is_null());
            }
            if a.includes(ChatInfo::Folders) {
                c["folder_ids"] = json!(
                    filters
                        .folders
                        .iter()
                        .filter(|f| folder_matches(f, &c))
                        .map(|f| &f["id"])
                        .collect::<Vec<_>>()
                );
            }
            if sync {
                save_card(app, ac, &c, started)?;
            }
            rows.push(c);
            if rows.len() == max {
                if restricted {
                    resume = Some(pos.clone());
                    continue;
                }
                more = i + 1 < n || total.is_some_and(|t| pos.seen < t);
                if !more && pos.folder_seen.len() < filters.explicit.len() {
                    pos.extras = true;
                    more = true;
                }
                break 'pages;
            }
        }
        ensure!(skipping.is_none(), "INVALID_CURSOR: pinned dialog changed");
        if pos.extras {
            pos.folder_seen.extend(missing.into_iter().map(|(n, _)| n));
        }
        more = pos.seen > before && total.is_some_and(|t| pos.seen < t);
        if !more {
            if pos.folder_seen.len() < filters.explicit.len() {
                pos.extras = true;
                more = true;
                continue;
            }
            break;
        }
        if pos.pinned {
            pos.pinned = false;
            pos.after = None;
        }
    }
    let mut meta = app.dialog_cursors.page_meta(
        key,
        rows.len(),
        scanned,
        more.then_some(pos),
        restricted.then_some(resume.filter(|_| has_visible_next)),
    );
    if !unverified.is_empty() {
        meta["unverified_forums"] = json!(unverified);
        meta["truncated"] = json!(true);
    }
    coverage::attach(app, ac, a, &mut rows)?;
    let mut data = json!({"chats":rows});
    if a.includes(ChatInfo::Folders) {
        data["folders"] = Value::Array(filters.folders);
    }
    Ok(Output::new(data).with_meta(meta))
}

fn save_card(app: &App, ac: &Account, card: &Value, started: Instant) -> Result<()> {
    let cid = card["id"].as_i64().context("PEER_MISMATCH: missing peer")?;
    app.mirror.snapshot(&ac.label, started, |tx, changes| {
        if !changes.contains(&crate::mirror::Change::Chat(cid)) {
            crate::mirror::Mirror::put_chat(tx, &ac.label, card)?;
        }
        Ok(())
    })
}

impl Position {
    fn page_total(&mut self, count: i32) -> usize {
        // After the pinned prefix Telegram can exclude pins from count.
        // seen includes those pins throughout this cursor's lifetime.
        let total = self.total.unwrap_or_default().max(count.max(0) as usize);
        self.total = Some(total);
        total
    }
}

// A pinned top can be older than every regular dialog. Replay a partial pinned
// prefix from zero, then use Telegram's peer/date/message offset for regular rows.
fn advance(pos: &mut Position, p: PeerRef, mid: i32, date: i32, pinned: bool) {
    pos.seen += 1;
    pos.pinned = pinned;
    if pinned {
        pos.after = Some((id(p), mid));
    } else {
        pos.peer = p.into();
        pos.id = mid;
        pos.date = date;
        pos.after = None;
    }
}

// The high-level iterator assumes each participant is a user. A ban can
// target a channel, whose peer is returned in chats instead of users.
fn participant_id(p: e::ChannelParticipant, section: ChatInfo) -> Option<i64> {
    use e::ChannelParticipant as P;
    match p {
        P::Banned(p) if section == ChatInfo::Banned => Some(pid(&p.peer)),
        P::Admin(p) if section != ChatInfo::Banned => Some(p.user_id),
        P::Creator(p) if section != ChatInfo::Banned => Some(p.user_id),
        P::Participant(p) if section == ChatInfo::Participants => Some(p.user_id),
        P::ParticipantSelf(p) if section == ChatInfo::Participants => Some(p.user_id),
        _ => None,
    }
}

async fn members(
    app: &App,
    ac: &Account,
    p: PeerRef,
    c: &mut Value,
    section: ChatInfo,
    max: usize,
) -> Result<bool> {
    let (ids, peers, partial): (Vec<_>, _, _) = match p.id.kind() {
        PeerKind::User => bail!("INVALID_ARGUMENT: participants require a group or channel"),
        PeerKind::Chat => {
            ensure!(
                section != ChatInfo::Banned,
                "INVALID_ARGUMENT: banned list requires a supergroup or channel"
            );
            let chat_id = p.id.bare_id_unchecked();
            let e::messages::ChatFull::Full(page) = ac
                .client
                .invoke(&f::messages::GetFullChat { chat_id })
                .await?;
            let e::ChatFull::Full(group) = page.full_chat else {
                bail!("PEER_MISMATCH: expected a basic group");
            };
            ensure!(group.id == chat_id, "PEER_MISMATCH: unexpected group");
            let e::ChatParticipants::Participants(list) = group.participants else {
                bail!("DIALOG_STATE_UNAVAILABLE: group participants unavailable");
            };
            ensure!(
                list.chat_id == chat_id,
                "PEER_MISMATCH: unexpected group participants"
            );
            let ids = list
                .participants
                .into_iter()
                .filter(|x| {
                    section != ChatInfo::Admins
                        || matches!(
                            x,
                            e::ChatParticipant::Creator(_) | e::ChatParticipant::Admin(_)
                        )
                })
                .map(|x| x.user_id())
                .collect();
            (
                ids,
                live_entities(app, ac, page.chats, page.users).await?,
                false,
            )
        }
        PeerKind::Channel => {
            let filter = match section {
                ChatInfo::Admins => e::ChannelParticipantsFilter::ChannelParticipantsAdmins,
                ChatInfo::Banned => t::ChannelParticipantsKicked { q: String::new() }.into(),
                _ => e::ChannelParticipantsFilter::ChannelParticipantsRecent,
            };
            let result = ac
                .client
                .invoke(&f::channels::GetParticipants {
                    channel: p.into(),
                    filter,
                    offset: 0,
                    limit: (max + 1) as i32,
                    hash: 0,
                })
                .await?;
            match result {
                e::channels::ChannelParticipants::NotModified => (vec![], Entities::new(), false),
                e::channels::ChannelParticipants::Participants(page) => {
                    let partial = page.count.max(0) as usize > page.participants.len();
                    let ids = page
                        .participants
                        .into_iter()
                        .filter_map(|x| participant_id(x, section))
                        .collect();
                    (
                        ids,
                        live_entities(app, ac, page.chats, page.users).await?,
                        partial,
                    )
                }
            }
        }
    };
    let more = partial || ids.len() > max;
    let mut rows = vec![];
    for id in ids.into_iter().take(max) {
        let (_, card) = peers
            .get(&id)
            .context("DIALOG_STATE_UNAVAILABLE: missing participant")?;
        let mut row = card.clone();
        row["name"] = row["title"].clone();
        rows.push(row);
    }
    c[section.as_str()] = Value::Array(rows);
    Ok(more)
}
fn metric(e::StatsAbsValueAndPrev::Prev(x): e::StatsAbsValueAndPrev) -> Value {
    json!({"current":x.current,"previous":x.previous})
}
async fn stats(ac: &Account, p: PeerRef, c: &mut Value) -> Result<()> {
    c["stats"] = match c["type"].as_str() {
        Some("channel") => {
            let e::stats::BroadcastStats::Stats(s) = ac
                .client
                .invoke(&f::stats::GetBroadcastStats {
                    dark: false,
                    channel: p.into(),
                })
                .await?;
            json!({"followers":metric(s.followers),"views_per_post":metric(s.views_per_post),"shares_per_post":metric(s.shares_per_post),"reactions_per_post":metric(s.reactions_per_post)})
        }
        Some("supergroup") => {
            let e::stats::MegagroupStats::Stats(s) = ac
                .client
                .invoke(&f::stats::GetMegagroupStats {
                    dark: false,
                    channel: p.into(),
                })
                .await?;
            json!({"members":metric(s.members),"messages":metric(s.messages),"viewers":metric(s.viewers),"posters":metric(s.posters)})
        }
        _ => bail!("UNSUPPORTED_STATS: stats require a channel or supergroup"),
    };
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use grammers_client::tl::{Deserializable, Serializable};

    #[test]
    fn archived_selects_the_telegram_folder_and_binds_the_cursor() -> Result<()> {
        let cursors = Cursors::default();
        let first: Chats = serde_json::from_value(json!({"limit":1,"include_last_message":true}))?;
        assert_eq!(first.folder_id(), Some(0));
        let token = cursors.save(
            first.cursor_scope("a", 123),
            Position {
                id: 8,
                ..Default::default()
            },
        );
        for (request, expected) in [
            (json!({"limit":2,"sync_to_db":false}), Some(0)),
            (json!({"archived":false}), Some(0)),
            (json!({"archived":true}), Some(1)),
            (json!({"archived":null}), None),
        ] {
            let args: Chats = serde_json::from_value(request)?;
            assert_eq!(args.folder_id(), expected);
            let resume = cursors.load(&args.cursor_scope("a", 123), Some(&token));
            if expected == Some(0) {
                assert_eq!(resume?.id, 8);
            } else {
                assert!(resume.is_err());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn whole_chat_sections_cannot_be_requested_through_a_topic_grant() -> Result<()> {
        let (_dir, app, ac) = crate::dialogs::tests::offline("-1000000000081:7,-19").await?;
        ac.session
            .cache_peer(PeerInfo::Channel {
                id: 81,
                auth: Some(grammers_client::session::types::PeerAuth::from_hash(123)),
                kind: None,
            })
            .await
            .map_err(anyhow::Error::from_boxed)?;
        for section in [
            ChatInfo::Participants,
            ChatInfo::Admins,
            ChatInfo::Banned,
            ChatInfo::Full,
            ChatInfo::Coverage,
            ChatInfo::Stats,
            ChatInfo::SavedTags,
            ChatInfo::SavedDialogs,
        ] {
            let args = Chats {
                chat: Some(PeerArg::Id(-1000000000081)),
                include: Some(vec![ChatInfo::Topics, section]),
                ..Default::default()
            };
            let error = chats(&app, &ac, &args, 0)
                .await
                .err()
                .context("unexpected access")?;
            assert!(
                error.to_string().starts_with("ACCESS_DENIED:"),
                "{section:?}: {error}"
            );
        }
        for section in [ChatInfo::SavedTags, ChatInfo::SavedDialogs] {
            let args = Chats {
                chat: Some(PeerArg::Id(-19)),
                include: Some(vec![section]),
                ..Default::default()
            };
            let error = chats(&app, &ac, &args, 0)
                .await
                .err()
                .context("unexpected access")?;
            assert_eq!(error.to_string(), "INVALID_ARGUMENT: use Saved Messages");
        }
        Ok(())
    }

    #[tokio::test]
    async fn explicit_topics_defer_the_lookup_but_listing_preserves_flood_wait() -> Result<()> {
        let (_dir, app, ac) = crate::dialogs::tests::offline("").await?;
        let peer = PeerId::channel(81).unwrap().to_ambient_ref();
        let dialog = t::Dialog {
            peer: t::PeerChannel { channel_id: 81 }.into(),
            top_message: 42,
            unread_count: 1,
            pinned: false,
            unread_mark: false,
            view_forum_as_messages: false,
            read_inbox_max_id: 0,
            read_outbox_max_id: 0,
            unread_mentions_count: 0,
            unread_reactions_count: 0,
            unread_poll_votes_count: 0,
            notify_settings: t::PeerNotifySettings::from_bytes(&0u32.to_bytes())
                .unwrap()
                .into(),
            pts: None,
            draft: None,
            folder_id: None,
            ttl_period: None,
        };
        let messages =
            [crate::record::tests::fixture(dialog.peer.clone(), dialog.top_message).into()];
        let peers = Entities::new();
        let page = (messages.as_slice(), &peers);
        let wait = grammers_client::InvocationError::Rpc(
            t::RpcError {
                error_code: 420,
                error_message: "FLOOD_WAIT_60".into(),
            }
            .into(),
        );
        app.limits.observe(&ac.label, &wait.into());
        let mut args = Chats {
            chat: Some(PeerArg::Id(id(peer))),
            include: Some(vec![ChatInfo::Topics]),
            include_last_message: Some(true),
            ..Default::default()
        };
        let mut card = json!({"id":id(peer),"is_forum":true});
        decorate(&app, &ac, &args, peer, &mut card, &dialog, page).await?;
        assert_eq!(card["last_message"]["id"], 42);
        args.chat = None;
        let error = decorate(&app, &ac, &args, peer, &mut card, &dialog, page)
            .await
            .unwrap_err();
        assert!(error.is::<crate::rate::Limited>());
        assert_eq!(crate::failure(&error)["error"]["code"], "FLOOD_WAIT");
        Ok(())
    }

    #[test]
    fn forum_lookup_propagates_account_errors_and_marks_unavailable_counts() -> Result<()> {
        let rpc = |error_code, name: &str| {
            anyhow::Error::new(InvocationError::Rpc(
                t::RpcError {
                    error_code,
                    error_message: name.into(),
                }
                .into(),
            ))
            .context("forum topics")
        };
        let mut card = json!({"unread_count":7,"unread_mentions_count":2});
        for (code, name) in [(401, "SESSION_REVOKED"), (420, "FLOOD_WAIT_14")] {
            let err = forum_error(&mut card, rpc(code, name)).unwrap_err();
            assert!(matches!(
                err.downcast_ref::<InvocationError>(),
                Some(InvocationError::Rpc(rpc)) if rpc.code == code
            ));
            if code == 420 {
                assert_eq!(crate::rate::flood_seconds(&err), Some(14));
            }
        }
        forum_error(&mut card, rpc(400, "CHAT_ADMIN_REQUIRED"))?;
        assert_eq!(card["unread_unverified"], true);
        assert!(card["unread_count"].is_null());
        assert!(card["unread_mentions_count"].is_null());
        Ok(())
    }

    #[test]
    fn forum_activity_must_match_chat_and_topic() {
        let mut m = crate::record::tests::fixture(t::PeerChannel { channel_id: 81 }.into(), 12);
        let mut reply = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
        reply.forum_topic = true;
        reply.reply_to_msg_id = Some(7);
        m.reply_to = Some(reply.into());
        let messages = [m.into()];
        assert!(topic_top(&messages, -1000000000081, 7, 12).is_some());
        assert!(topic_top(&messages, -1000000000082, 7, 12).is_none());
        assert!(topic_top(&messages, -1000000000081, 8, 12).is_none());
        assert!(topic_top(&messages, -1000000000081, 7, 13).is_none());
    }

    #[test]
    fn ban_can_target_a_channel_instead_of_a_user() {
        let p = t::ChannelParticipantBanned {
            peer: t::PeerChannel { channel_id: 81 }.into(),
            left: true,
            kicked_by: 3,
            date: 42,
            rank: None,
            banned_rights: t::ChatBannedRights::from_bytes(&0i64.to_bytes())
                .unwrap()
                .into(),
        };
        assert_eq!(
            participant_id(p.clone().into(), ChatInfo::Banned),
            Some(-1000000000081)
        );
        assert_eq!(participant_id(p.into(), ChatInfo::Admins), None);
    }
    #[test]
    fn pinned_prefix_does_not_set_regular_offset() {
        let p = PeerId::user(5).unwrap().to_ambient_ref();
        let mut pos = Position::default();
        advance(&mut pos, p, 9, 10, true);
        assert_eq!(pos.after, Some((5, 9)));
        assert_eq!(pos.date, 0);
        advance(&mut pos, p, 11, 100, false);
        assert_eq!(pos.after, None);
        assert_eq!(pos.date, 100);
        assert_eq!(pos.id, 11);
    }
    #[test]
    fn only_complete_current_snapshot_can_supply_totals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::mirror::Mirror::open(dir.path())?;
        let row = json!({"id":1,"unread_count":7,"unread_mentions_count":2,"unread_reactions_count":4,"top_message_id":66});
        db.save_topics("a", -8, &[row], true, Instant::now())?;
        assert_eq!(cached(&db, "a", -8, 66)?, Some((7, 2, 4)));
        assert_eq!(cached(&db, "b", -8, 66)?, None);
        assert_eq!(cached(&db, "a", -8, 67)?, None);
        db.save_topics("a", -8, &[], false, Instant::now())?;
        assert_eq!(cached(&db, "a", -8, 66)?, None);
        db.save_topics(
            "a",
            -8,
            &[json!({"id":99,"unread_count":1,"top_message_id":77})],
            true,
            Instant::now(),
        )?;
        assert_eq!(cached(&db, "a", -8, 77)?, Some((1, 0, 0)));
        Ok(())
    }
}
