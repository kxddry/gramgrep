use super::*;
use grammers_client::peer::Role;
use rusqlite::params;

pub(crate) fn snapshot(
    mirror: &crate::mirror::Mirror,
    label: &str,
    cid: i64,
    rows: &[Value],
    complete: bool,
) -> Result<()> {
    let mut db = mirror.lock()?;
    let tx = db.transaction()?;
    let key = format!("topics:{label}:{cid}");
    if complete {
        tx.execute(
            "DELETE FROM topics WHERE account=? AND chat_id=?",
            params![label, cid],
        )?;
    }
    for row in rows {
        let tid = row["id"]
            .as_i64()
            .context("INVALID_TOPIC: missing topic ID")?;
        crate::mirror::upsert(
            &tx,
            "topics",
            &[
                ("account", label.to_owned().into()),
                ("chat_id", cid.into()),
                ("topic_id", tid.into()),
            ],
            row,
        )?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO sync_state(key,value,updated_at) VALUES(?,?,datetime('now'))",
        params![key, if complete { "1" } else { "0" }],
    )?;
    tx.commit()?;
    Ok(())
}

fn cached(
    mirror: &crate::mirror::Mirror,
    label: &str,
    cid: i64,
    top: i64,
) -> Result<Option<(i64, i64)>> {
    let db = mirror.lock()?;
    let (fresh,last,unread,mentions):(bool,i64,i64,i64)=db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_state WHERE key=? AND value='1' AND datetime(updated_at)>=datetime('now','-180 seconds')),
        coalesce(max(top_message_id),0),coalesce(sum(unread_count),0),coalesce(sum(unread_mentions_count),0)
        FROM topics WHERE account=? AND chat_id=?",params![format!("topics:{label}:{cid}"),label,cid],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    Ok((fresh && top > 0 && last >= top).then_some((unread, mentions)))
}

fn unavailable(c: &mut Value) {
    c["unread_count"] = Value::Null;
    c["unread_mentions_count"] = Value::Null;
    c["unread_unverified"] = json!(true);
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
            && let Some((count, mentions)) = cached(
                &app.mirror,
                &ac.label,
                cid,
                c["last_msg_id"].as_i64().unwrap_or_default(),
            )?
        {
            c["unread_count"] = json!(count);
            c["unread_mentions_count"] = json!(mentions);
            return Ok(false);
        }
    }
    unavailable(c);
    let mut seen = HashSet::new();
    let mut topics = vec![];
    let mut total = 0i64;
    let mut mentions = 0i64;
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
                continue;
            };
            ensure!(pid(&x.peer) == cid, "PEER_MISMATCH: unexpected forum topic");
            let top = page
                .messages
                .iter()
                .find(|m| parts(m).is_some_and(|(n, i, _)| n == cid && i == x.top_message));
            let activity = top.and_then(parts).map(|k| k.2);
            let date = if page.order_by_create_date {
                Some(x.date)
            } else {
                activity
            };
            tail = date.map(|d| (d, x.top_message, x.id));
            if !fresh || !app.config.allows(cid, Some(x.id)) {
                continue;
            }
            accurate &= !x.short;
            let e::PeerNotifySettings::Settings(s) = x.notify_settings;
            let muted = s
                .mute_until
                .map(|d| i64::from(d) > chrono::Utc::now().timestamp())
                .unwrap_or(c["is_muted"] == true);
            total += i64::from(x.unread_count);
            mentions += i64::from(x.unread_mentions_count);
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
                && record::topic_in(m, true) == Some(x.id)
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
        snapshot(&app.mirror, &ac.label, cid, &topics, complete)?;
    }
    if complete {
        c["unread_count"] = json!(total);
        c["unread_mentions_count"] = json!(mentions);
        c.as_object_mut().unwrap().remove("unread_unverified");
    }
    let partial = (!complete && whole) || limit.is_some_and(|n| topics.len() > n);
    if let Some(n) = limit {
        topics.truncate(n);
        c["topics"] = Value::Array(topics);
    }
    Ok(partial)
}

async fn decorate(
    app: &App,
    ac: &Account,
    a: &Value,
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
        if a["include_last_message"] == true {
            c["last_message"] = row;
        }
    }
    if c["is_forum"] == true && whole {
        c["raw_dialog_unread_count"] = json!(d.unread_count);
    }
    if c["is_forum"] == true
        && (!whole || d.unread_count > 0)
        && (!has(a, "topics") || a["chat"].is_null())
        && let Err(err) = forum(app, ac, p, c, None, a["sync_to_db"] != false).await
    {
        if matches!(err.downcast_ref::<grammers_client::InvocationError>(),Some(grammers_client::InvocationError::Rpc(rpc)) if rpc.code==420)
            || err.to_string().starts_with("FLOOD_WAIT")
        {
            return Err(err);
        }
        unavailable(c);
    }
    Ok(())
}

pub async fn chats(app: &App, ac: &Account, a: &Value) -> Result<Output> {
    let max = limit(a, 30, 200);
    let key = scope("chats", &ac.label, ac.user_id, a);
    let mut pos = load(&key, a)?;
    let filters = Filters::new(app, ac, a, true).await?;
    if !a["chat"].is_null() {
        ensure!(
            a["account"] != "all",
            "INVALID_ARGUMENT: choose one account"
        );
        ensure!(
            a["cursor"].is_null() || has(a, "saved_dialogs"),
            "INVALID_CURSOR: expected saved_dialogs"
        );
        let p = session::resolve(app, ac, &a["chat"]).await?;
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
        if has(a, "folders") {
            c["folders"] = Value::Array(filters.folders)
        }
        let mut truncated = vec![];
        let mut cursor = None;
        if has(a, "topics") {
            ensure!(
                c["is_forum"] == true,
                "INVALID_ARGUMENT: topics require a forum"
            );
            if forum(app, ac, p, &mut c, Some(max), a["sync_to_db"] != false).await? {
                truncated.push("topics");
            }
        }
        if has(a, "drafts") {
            drafts(app, ac, p, &mut c).await?;
        }
        if [
            "participants",
            "admins",
            "banned",
            "full",
            "stats",
            "saved_tags",
            "saved_dialogs",
        ]
        .iter()
        .any(|k| has(a, k))
        {
            app.config.require(id(p), None)?;
        }
        if has(a, "full") {
            people::full(app, ac, p, &mut c).await?;
        }
        if has(a, "stats") {
            stats(ac, p, &mut c).await?;
        }
        for k in ["participants", "admins", "banned"] {
            if has(a, k) && members(ac, p, &mut c, k, max.min(100)).await? {
                truncated.push(k);
            }
        }
        if has(a, "saved_tags") || has(a, "saved_dialogs") {
            ensure!(id(p) == ac.user_id, "INVALID_ARGUMENT: use Saved Messages");
            if has(a, "saved_tags") {
                tags(ac, &mut c).await?;
            }
            if has(a, "saved_dialogs") && saved(app, ac, &mut c, &mut pos, max.min(100)).await? {
                cursor = Some(save(key, pos));
                truncated.push("saved_dialogs");
            }
        }
        if a["sync_to_db"] != false {
            app.mirror.upsert_chat(&ac.label, &c)?;
        }
        return Ok(Output::new(c).with_meta(json!({"truncated":!truncated.is_empty(),"truncated_sections":truncated,"next_cursor":cursor})));
    }
    let folder_id = match a.get("archived") {
        Some(Value::Null) => None,
        Some(Value::Bool(true)) => Some(1),
        _ => Some(0),
    };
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
        let (ds, msgs, entities, total) = if pos.extras {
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
            (x.dialogs, x.messages, entities(ac, x.chats, x.users), None)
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
                e::messages::Dialogs::Dialogs(x) => {
                    (x.dialogs, x.messages, entities(ac, x.chats, x.users), None)
                }
                e::messages::Dialogs::Slice(x) => (
                    x.dialogs,
                    x.messages,
                    entities(ac, x.chats, x.users),
                    Some(x.count as usize),
                ),
                _ => bail!("DIALOG_STATE_UNAVAILABLE: missing dialogs"),
            }
        };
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
                if anchor == cid {
                    skipping = None;
                }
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
                || !kind_matches(base["type"].as_str().unwrap_or(""), a)
                || (!has(a, "migrated")
                    && (!base["migrated_to"].is_null() || base["deactivated"] == true))
                || base["left"] == true
            {
                continue;
            }
            let mut c = base.clone();
            filters.apply(&mut c, &d);
            if a["unmuted_only"] == true && c["is_muted"] == true {
                continue;
            }
            decorate(app, ac, a, *p, &mut c, &d, (&msgs, &entities)).await?;
            if c["unread_unverified"] == true && app.config.allows(cid, None) {
                unverified.push(cid);
            }
            if !filters.accepts(&c, a) || (a["unread_only"] == true && !unread(&c)) {
                continue;
            }
            if rows.len() == max {
                has_visible_next = true;
                break 'pages;
            }
            if !pos.extras {
                c["in_dialogs"] = json!(c["deactivated"] != true && c["migrated_to"].is_null());
            }
            if has(a, "folders") {
                c["folder_ids"] = json!(
                    filters
                        .folders
                        .iter()
                        .filter(|f| folder_matches(f, &c))
                        .map(|f| &f["id"])
                        .collect::<Vec<_>>()
                );
            }
            if a["sync_to_db"] != false {
                app.mirror.upsert_chat(&ac.label, &c)?;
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
    let mut meta = page_meta(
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
    let mut data = json!({"chats":rows});
    if has(a, "folders") {
        data["folders"] = Value::Array(filters.folders);
    }
    Ok(Output::new(data).with_meta(meta))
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
async fn saved(
    app: &App,
    ac: &Account,
    c: &mut Value,
    pos: &mut Position,
    max: usize,
) -> Result<bool> {
    let r = ac
        .client
        .invoke(&f::messages::GetSavedDialogs {
            exclude_pinned: pos.seen > 0 && !pos.pinned,
            parent_peer: None,
            offset_date: pos.date,
            offset_id: pos.id,
            offset_peer: pos.peer.clone(),
            limit: 100,
            hash: 0,
        })
        .await?;
    let (ds, msgs, peers, total) = match r {
        e::messages::SavedDialogs::Dialogs(x) => {
            (x.dialogs, x.messages, entities(ac, x.chats, x.users), None)
        }
        e::messages::SavedDialogs::Slice(x) => (
            x.dialogs,
            x.messages,
            entities(ac, x.chats, x.users),
            Some(x.count as usize),
        ),
        e::messages::SavedDialogs::NotModified(x) => {
            ensure!(
                x.count == 0,
                "DIALOG_STATE_UNAVAILABLE: missing saved dialogs"
            );
            c["saved_dialogs"] = json!([]);
            return Ok(false);
        }
    };
    let mut rows = vec![];
    let mut after = pos.after.take();
    let mut more = false;
    for d in ds {
        let e::SavedDialog::Dialog(d) = d else {
            continue;
        };
        let cid = pid(&d.peer);
        if let Some((anchor, _)) = after {
            if anchor == cid {
                after = None;
            }
            continue;
        }
        if rows.len() == max {
            if app.config.allows(cid, None) {
                more = true;
                break;
            }
            continue;
        }
        let (p, base) = peers
            .get(&cid)
            .context("DIALOG_STATE_UNAVAILABLE: missing saved peer")?;
        let date = msgs
            .iter()
            .filter_map(parts)
            .find(|&(n, m, _)| n == ac.user_id && m == d.top_message)
            .map_or(0, |t| t.2);
        advance(pos, *p, d.top_message, date, d.pinned);
        if app.config.allows(cid, None) {
            rows.push(json!({"peer_id":cid,"title":base["title"],"top_message":d.top_message,"pinned":d.pinned}));
        }
    }
    ensure!(after.is_none(), "INVALID_CURSOR: saved dialogs changed");
    if !more && pos.pinned {
        pos.pinned = false;
        pos.after = None;
    }
    c["saved_dialogs"] = Value::Array(rows);
    Ok(more || (!app.config.restricted() && total.is_some_and(|t| pos.seen < t)))
}
async fn drafts(app: &App, ac: &Account, p: PeerRef, c: &mut Value) -> Result<()> {
    let out = crate::compose::draft(app, ac, &json!({"action":"list","chat":id(p)})).await?;
    c["drafts"] = out.data["drafts"].clone();
    Ok(())
}
async fn members(ac: &Account, p: PeerRef, c: &mut Value, key: &str, max: usize) -> Result<bool> {
    ensure!(
        id(p) < 0,
        "INVALID_ARGUMENT: participants require a group or channel"
    );
    let mut it = ac.client.iter_participants(p);
    if key == "admins" {
        it = it.filter(e::ChannelParticipantsFilter::ChannelParticipantsAdmins)
    }
    if key == "banned" {
        ensure!(
            c["type"] != "group",
            "INVALID_ARGUMENT: banned list requires a supergroup or channel"
        );
        it = it.filter(t::ChannelParticipantsKicked { q: String::new() }.into());
    }
    let mut rows = vec![];
    while rows.len() <= max {
        let Some(x) = it.next().await? else { break };
        if key == "admins" && !matches!(x.role, Role::Creator(_) | Role::Admin(_)) {
            continue;
        }
        let mut row = card(ac, &Peer::User(x.user));
        row["name"] = row["title"].clone();
        rows.push(row);
    }
    let more = rows.len() > max;
    rows.truncate(max);
    c[key] = Value::Array(rows);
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
async fn tags(ac: &Account, c: &mut Value) -> Result<()> {
    let tags = match ac
        .client
        .invoke(&f::messages::GetSavedReactionTags {
            peer: None,
            hash: 0,
        })
        .await?
    {
        e::messages::SavedReactionTags::NotModified => vec![],
        e::messages::SavedReactionTags::Tags(x) => x.tags,
    };
    c["saved_tags"]=Value::Array(tags.into_iter().map(|e::SavedReactionTag::Tag(x)|{
 let reaction=match x.reaction{e::Reaction::Emoji(x)=>x.emoticon,e::Reaction::CustomEmoji(x)=>format!("custom:{}",x.document_id),e::Reaction::Paid=>"paid".into(),_=>"unknown".into()};
 json!({"reaction":reaction,"title":x.title.map(|v|record::name(&v)),"count":x.count})
 }).collect());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let row = json!({"id":1,"unread_count":7,"unread_mentions_count":2,"top_message_id":66});
        snapshot(&db, "a", -8, &[row], true)?;
        assert_eq!(cached(&db, "a", -8, 66)?, Some((7, 2)));
        assert_eq!(cached(&db, "b", -8, 66)?, None);
        assert_eq!(cached(&db, "a", -8, 67)?, None);
        snapshot(&db, "a", -8, &[], false)?;
        assert_eq!(cached(&db, "a", -8, 66)?, None);
        snapshot(
            &db,
            "a",
            -8,
            &[json!({"id":99,"unread_count":1,"top_message_id":77})],
            true,
        )?;
        assert_eq!(cached(&db, "a", -8, 77)?, Some((1, 0)));
        Ok(())
    }
}
