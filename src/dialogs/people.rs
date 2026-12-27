use super::*;

pub(super) async fn full(app: &App, ac: &Account, p: PeerRef, c: &mut Value) -> Result<()> {
    match c["type"].as_str() {
        Some("user" | "bot") => {
            let e::users::UserFull::Full(r) = ac
                .client
                .invoke(&f::users::GetFullUser { id: p.into() })
                .await?;
            let e::UserFull::Full(x) = r.full_user;
            ensure!(x.id == id(p), "PEER_MISMATCH: unexpected user");
            c["about"] = json!(x.about.map(|v| record::text(&v)));
            if !app.config.restricted() {
                c["common_chats_count"] = json!(x.common_chats_count);
            }
            c["blocked"] = json!(x.blocked);
            c["personal_channel_id"] = json!(
                x.personal_channel_id
                    .and_then(PeerId::channel)
                    .and_then(PeerId::bot_api_dialog_id)
                    .filter(|n| app.config.visible(*n))
            );
        }
        Some("channel" | "supergroup" | "group") => {
            let e::messages::ChatFull::Full(r) = if c["type"] == "group" {
                ac.client
                    .invoke(&f::messages::GetFullChat {
                        chat_id: p.id.bare_id_unchecked(),
                    })
                    .await?
            } else {
                ac.client
                    .invoke(&f::channels::GetFullChannel { channel: p.into() })
                    .await?
            };
            ensure!(
                r.full_chat.id() == p.id.bare_id_unchecked()
                    && matches!(
                        (&r.full_chat, c["type"].as_str()),
                        (e::ChatFull::Full(_), Some("group"))
                            | (e::ChatFull::ChannelFull(_), Some("supergroup" | "channel"))
                    ),
                "PEER_MISMATCH: unexpected chat profile"
            );
            c["about"] = json!(record::text(&r.full_chat.about()));
            if let e::ChatFull::ChannelFull(x) = r.full_chat {
                c["participants_count"] = json!(x.participants_count);
                c["admins_count"] = json!(x.admins_count);
                c["online_count"] = json!(x.online_count);
                c["banned_count"] = json!(x.banned_count);
                c["slowmode_seconds"] = json!(x.slowmode_seconds);
                c["linked_chat_id"] = json!(
                    x.linked_chat_id
                        .and_then(PeerId::channel)
                        .and_then(PeerId::bot_api_dialog_id)
                        .filter(|n| app.config.visible(*n))
                );
            }
        }
        _ => bail!("INVALID_ARGUMENT: unsupported peer"),
    }
    Ok(())
}

fn matches(c: &Value, q: &str) -> bool {
    q.is_empty()
        || ["title", "username", "phone"]
            .iter()
            .any(|k| c[k].as_str().is_some_and(|s| s.to_lowercase().contains(q)))
        || q.parse::<i64>().is_ok_and(|n| c["id"] == n)
}
fn add_stories(rows: &mut Vec<Value>, cid: i64, items: Vec<e::StoryItem>) {
    for s in items {
        if let e::StoryItem::Item(x) = s {
            rows.push(json!({"peer_id":cid,"id":x.id,"date_utc":iso(x.date),"expire_date_utc":iso(x.expire_date),"caption":x.caption.map(|v|record::text(&v)),"pinned":x.pinned,"public":x.public,"views":x.views.map(|e::StoryViews::Views(v)|v.views_count)}));
        }
    }
}
fn list(
    mut data: Value,
    key: &str,
    mut rows: Vec<Value>,
    max: usize,
    scanned: usize,
    more: bool,
) -> Output {
    let truncated = more || rows.len() > max;
    rows.truncate(max);
    let returned = rows.len();
    data[key] = Value::Array(rows);
    Output::new(data)
        .with_meta(json!({"returned":returned,"scanned":scanned,"truncated":truncated}))
}
pub(crate) fn aliases(app: &App, label: &str, a: &Value) -> Result<Output> {
    ensure!(
        a["cursor"].is_null(),
        "INVALID_CURSOR: cursor requires contacts"
    );
    let q = a["query"].as_str().unwrap_or("").trim();
    let max = limit(a, 50, 200);
    let rows = app.mirror.aliases(label)?;
    let rows = rows.as_array().context("MIRROR_ERROR: invalid aliases")?;
    let query = q.to_lowercase();
    let items: Vec<_> = rows
        .iter()
        .filter(|x| {
            let Some(id) = x["user_id"].as_i64().or(x["chat_id"].as_i64()) else {
                return false;
            };
            app.config.visible(id)
                && (query.is_empty()
                    || id.to_string() == query
                    || ["alias", "username", "first_name", "last_name", "phone"]
                        .iter()
                        .any(|k| {
                            x[k].as_str()
                                .is_some_and(|s| s.to_lowercase().contains(&query))
                        }))
        })
        .cloned()
        .collect();
    let scanned = if app.config.restricted() {
        items.len()
    } else {
        rows.len()
    };
    Ok(list(json!({}), "aliases", items, max, scanned, false))
}

pub async fn people(app: &App, ac: &Account, a: &Value) -> Result<Output> {
    let act = a["action"].as_str().unwrap_or("resolve");
    let q = a["query"].as_str().unwrap_or("").trim();
    let max = limit(a, 50, if act == "contacts" { 1000 } else { 200 });
    ensure!(
        act == "contacts" || a["cursor"].is_null(),
        "INVALID_CURSOR: cursor requires contacts"
    );
    ensure!(
        act == "aliases" || a["account"] != "all",
        "INVALID_ARGUMENT: choose one account"
    );
    if act == "aliases" {
        return aliases(app, &ac.label, a);
    }
    if act == "contacts" {
        let cursor = a["cursor"].as_str().unwrap_or("0");
        ensure!(
            cursor.len() <= 10 && cursor.bytes().all(|b| b.is_ascii_digit()),
            "INVALID_CURSOR: invalid contacts offset"
        );
        let offset = cursor
            .parse::<usize>()
            .context("INVALID_CURSOR: invalid contacts offset")?;
        let users = match ac
            .client
            .invoke(&f::contacts::GetContacts { hash: 0 })
            .await?
        {
            e::contacts::Contacts::Contacts(x) => {
                let contacts: HashSet<_> = x
                    .contacts
                    .into_iter()
                    .map(|e::Contact::Contact(c)| c.user_id)
                    .collect();
                x.users
                    .into_iter()
                    .filter(|u| contacts.contains(&u.id()))
                    .collect()
            }
            _ => vec![],
        };
        session::warm(app, ac, &[], &users).await?;
        let scanned = users.len();
        {
            let mut db = app.mirror.lock()?;
            let tx = db.transaction()?;
            for user in &users {
                if let e::User::User(x) = user
                    && app.config.allows(x.id, None)
                {
                    crate::mirror::upsert(
                        &tx,
                        "contacts",
                        &[
                            ("account", ac.label.clone().into()),
                            ("user_id", x.id.into()),
                        ],
                        &json!({"first_name":x.first_name,"last_name":x.last_name,"username":x.username,"phone":x.phone,"is_bot":x.bot}),
                    )?;
                }
            }
            tx.commit()?;
        }
        let query = q.to_lowercase();
        let mut rows: Vec<_> = users
            .into_iter()
            .filter_map(|u| {
                let e::User::User(x) = &u else { return None };
                if !app.config.allows(x.id, None) {
                    return None;
                }
                let phone = x.phone.clone();
                let mut c = card(ac, &Peer::User(User::from_raw(&ac.client, u)));
                c["name"] = c["title"].clone();
                c["phone"] = json!(phone);
                matches(&c, &query).then_some(c)
            })
            .skip(offset)
            .take(max + 1)
            .collect();
        let more = rows.len() > max;
        let scanned = if app.config.restricted() {
            rows.len()
        } else {
            scanned
        };
        rows.truncate(max);
        return Ok(Output::new(json!({"contacts":rows})).with_meta(json!({"returned":rows.len(),"scanned":scanned,"truncated":more,"next_cursor":more.then(||(offset+max).to_string())})));
    }
    let story = a["story_scope"].as_str().unwrap_or("active");
    if act == "stories" && story == "feed" {
        let mut rows = vec![];
        let mut more = false;
        if let e::stories::AllStories::Stories(r) = ac
            .client
            .invoke(&f::stories::GetAllStories {
                next: false,
                hidden: false,
                state: None,
            })
            .await?
        {
            more = !app.config.restricted() && r.has_more;
            for e::PeerStories::Stories(x) in r.peer_stories {
                let cid = pid(&x.peer);
                if app.config.allows(cid, None) {
                    add_stories(&mut rows, cid, x.stories);
                }
            }
        }
        let n = rows.len();
        return Ok(list(
            json!({"story_scope":story}),
            "stories",
            rows,
            max,
            n,
            more,
        ));
    }
    ensure!(
        !q.is_empty() || !matches!(act, "resolve" | "common_chats"),
        "INVALID_ARGUMENT: query required"
    );
    let p = session::resolve(app, ac, &json!(if q.is_empty() { "me" } else { q })).await?;
    let cid = id(p);
    if act != "resolve" {
        app.config.require(cid, None)?
    }
    match act {
        "profile" | "resolve" => {
            let entity = ac.client.resolve_peer(p).await?;
            let mut c = card(ac, &entity);
            ensure!(c["id"] == cid, "PEER_MISMATCH: unexpected peer");
            c["name"] = c["title"].clone();
            if app.config.allows(cid, None)
                && let Peer::User(u) = entity
                && let e::User::User(x) = u.raw
            {
                c["phone"] = json!(x.phone);
            }
            if act == "profile" {
                full(app, ac, p, &mut c).await?;
                if cid > 0 {
                    c["photos_count"] = json!(ac.client.iter_profile_photos(p).total().await?);
                }
            }
            Ok(Output::new(c))
        }
        "common_chats" => {
            ensure!(cid > 0, "INVALID_ARGUMENT: common_chats requires a user");
            let result = ac
                .client
                .invoke(&f::messages::GetCommonChats {
                    user_id: p.into(),
                    max_id: 0,
                    limit: 100,
                })
                .await?;
            let chats = result.chats();
            session::warm(app, ac, &chats, &[]).await?;
            let n = chats.len();
            let more = matches!(result,e::messages::Chats::Slice(x) if x.count as usize>n);
            let items: Vec<_> = chats
                .into_iter()
                .map(|x| card(ac, &Peer::from_raw(&ac.client, x)))
                .filter(|c| c["id"].as_i64().is_some_and(|n| app.config.visible(n)))
                .collect();
            let n = if app.config.restricted() {
                items.len()
            } else {
                n
            };
            Ok(list(
                json!({}),
                "chats",
                items,
                max,
                n,
                more && !app.config.restricted(),
            ))
        }
        "photos" => {
            let mut it = ac.client.iter_profile_photos(p);
            let mut rows = vec![];
            while rows.len() <= max {
                let Some(photo) = it.next().await? else { break };
                if let Some(e::Photo::Photo(x)) = photo.raw.photo {
                    rows.push(json!({"id":x.id,"date_utc":iso(x.date),"has_video":x.video_sizes.is_some()}));
                }
            }
            let n = rows.len();
            Ok(list(json!({"peer_id":cid}), "photos", rows, max, n, false))
        }
        "stories" => {
            let mut rows = vec![];
            let (items, total) = if story == "active" {
                let e::stories::PeerStories::Stories(r) = ac
                    .client
                    .invoke(&f::stories::GetPeerStories { peer: p.into() })
                    .await?;
                let e::PeerStories::Stories(x) = r.stories;
                ensure!(pid(&x.peer) == cid, "PEER_MISMATCH: unexpected stories");
                (x.stories, 0)
            } else {
                let limit = (max + 1).min(200) as i32;
                let e::stories::Stories::Stories(x) = if story == "pinned" {
                    ac.client
                        .invoke(&f::stories::GetPinnedStories {
                            peer: p.into(),
                            offset_id: 0,
                            limit,
                        })
                        .await?
                } else {
                    ac.client
                        .invoke(&f::stories::GetStoriesArchive {
                            peer: p.into(),
                            offset_id: 0,
                            limit,
                        })
                        .await?
                };
                (x.stories, x.count as usize)
            };
            let n = items.len();
            add_stories(&mut rows, cid, items);
            Ok(list(
                json!({"story_scope":story}),
                "stories",
                rows,
                max,
                n,
                total > n,
            ))
        }
        _ => bail!("INVALID_ARGUMENT: invalid people action"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn contact_query_matches_names_and_exact_numeric_id() {
        let c = json!({"id":1234,"title":"Алиса","username":"Alice","phone":"555"});
        for q in ["алис", "alice", "55", "1234"] {
            assert!(matches(&c, q));
        }
        assert!(!matches(&c, "123"));
    }
    #[test]
    fn contact_limit_is_one_thousand() {
        assert_eq!(limit(&json!({"limit":1001}), 50, 1000), 1000);
    }
}
