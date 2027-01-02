use super::*;
use crate::{catalog::Stories, record::story_audience};

mod viewers;

impl People {
    pub(crate) fn validate_story(&self) -> Result<()> {
        if self.action != Some(Person::StoryViewers) {
            ensure!(
                self.story_id.is_none(),
                "INVALID_ARGUMENT: story_id requires story_viewers"
            );
            return Ok(());
        }
        crate::actions::optional_id(self.story_id)?
            .context("INVALID_ARGUMENT: story_viewers requires story_id")?;
        let query = self.query();
        ensure!(
            self.account
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty() && s != "all")
                && (query.is_empty()
                    || query.eq_ignore_ascii_case("me")
                    || query.eq_ignore_ascii_case("self"))
                && self.story_scope.is_none(),
            "INVALID_ARGUMENT: story_viewers requires one explicit account, query=me or omitted and no story_scope"
        );
        Ok(())
    }
}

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

fn story_reaction(r: Option<&e::Reaction>) -> Option<String> {
    r.filter(|r| !matches!(r, e::Reaction::Empty))
        .map(record::reaction)
}

fn add_stories(rows: &mut Vec<Value>, cid: i64, own: bool, items: Vec<e::StoryItem>) {
    for s in items {
        let x = match s {
            e::StoryItem::Item(x) => x,
            e::StoryItem::Skipped(x) if own => {
                rows.push(json!({"peer_id":cid,"id":x.id,"skipped":true,"date_utc":iso(x.date),"expire_date_utc":iso(x.expire_date)}));
                continue;
            }
            _ => continue,
        };
        let views = x.views.as_ref().map(|e::StoryViews::Views(v)| v);
        let mut row = json!({
            "peer_id":cid, "id":x.id, "date_utc":iso(x.date), "expire_date_utc":iso(x.expire_date),
            "caption":x.caption.as_deref().map(record::text), "pinned":x.pinned, "public":x.public,
            "views":views.map(|v| v.views_count)
        });
        if own {
            if let Some(v) = views {
                row["has_viewers"] = json!(v.has_viewers);
            }
            if let Some(audience) = story_audience(&x) {
                row["story_audience"] = json!(audience);
            }
        }
        if let Some(reaction) = story_reaction(x.sent_reaction.as_ref()) {
            row["sent_reaction"] = json!(reaction);
        }
        rows.push(row);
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
pub(crate) fn aliases(app: &App, label: &str, a: &People) -> Result<Output> {
    ensure!(
        a.cursor.is_none(),
        "INVALID_CURSOR: cursor requires contacts or story_viewers"
    );
    let query = a.query().to_lowercase();
    let rows = app.mirror.aliases(label)?;
    let rows = rows.as_array().context("MIRROR_ERROR: invalid aliases")?;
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
    Ok(list(json!({}), "aliases", items, a.limit(), scanned, false))
}

fn contact_offset(cursor: Option<&str>) -> Result<usize> {
    const MAX_OFFSET_DIGITS: usize = 10;
    let cursor = cursor.unwrap_or("0");
    ensure!(
        cursor.len() <= MAX_OFFSET_DIGITS && cursor.bytes().all(|b| b.is_ascii_digit()),
        "INVALID_CURSOR: invalid contacts offset"
    );
    cursor
        .parse()
        .context("INVALID_CURSOR: invalid contacts offset")
}

async fn contacts(app: &App, ac: &Account, a: &People) -> Result<Output> {
    let offset = contact_offset(a.cursor.as_deref())?;
    let max = a.limit();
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
    let query = a.query().to_lowercase();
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
    Ok(Output::new(json!({"contacts":rows})).with_meta(json!({"returned":rows.len(),"scanned":scanned,"truncated":more,"next_cursor":more.then(||(offset+max).to_string())})))
}

async fn feed(app: &App, ac: &Account, max: usize) -> Result<Output> {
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
                add_stories(&mut rows, cid, cid == ac.user_id, x.stories);
            }
        }
    }
    let n = rows.len();
    Ok(list(
        json!({"story_scope":Stories::Feed}),
        "stories",
        rows,
        max,
        n,
        more,
    ))
}

async fn resolve(app: &App, ac: &Account, action: Person, q: &str) -> Result<(PeerRef, i64)> {
    ensure!(
        !q.is_empty() || !matches!(action, Person::Resolve | Person::CommonChats),
        "INVALID_ARGUMENT: query required"
    );
    let peer = PeerArg::Name(if q.is_empty() { "me" } else { q }.to_owned());
    let p = session::resolve(app, ac, &peer).await?;
    let cid = id(p);
    if action != Person::Resolve {
        app.config.require(cid, None)?
    }
    Ok((p, cid))
}

pub(crate) async fn people(app: &App, ac: &Account, a: &People) -> Result<Output> {
    let act = a.action.unwrap_or(Person::Resolve);
    ensure!(
        matches!(act, Person::Contacts | Person::StoryViewers) || a.cursor.is_none(),
        "INVALID_CURSOR: cursor requires contacts or story_viewers"
    );
    ensure!(
        act == Person::Aliases || a.account.as_deref() != Some("all"),
        "INVALID_ARGUMENT: choose one account"
    );
    let q = a.query();
    let max = a.limit();
    let story = a.story_scope.unwrap_or(Stories::Active);
    match act {
        Person::Aliases => aliases(app, &ac.label, a),
        Person::Contacts => contacts(app, ac, a).await,
        Person::StoryViewers => {
            viewers::list(app, ac, a, |request| async move {
                let e::stories::StoryViewsList::List(page) = ac.client.invoke(&request).await?;
                Ok(page)
            })
            .await
        }
        Person::Stories if story == Stories::Feed => feed(app, ac, max).await,
        Person::Profile | Person::Resolve => {
            let (p, cid) = resolve(app, ac, act, q).await?;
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
            if act == Person::Profile {
                full(app, ac, p, &mut c).await?;
                if cid > 0 {
                    c["photos_count"] = json!(ac.client.iter_profile_photos(p).total().await?);
                }
            }
            Ok(Output::new(c))
        }
        Person::CommonChats => {
            let (p, cid) = resolve(app, ac, act, q).await?;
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
        Person::Photos => {
            let (p, cid) = resolve(app, ac, act, q).await?;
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
        Person::Stories => {
            let (p, cid) = resolve(app, ac, act, q).await?;
            let mut rows = vec![];
            let (items, total) = if story == Stories::Active {
                (session::active_stories(ac, p).await?, 0)
            } else {
                let limit = (max + 1).min(200) as i32;
                let e::stories::Stories::Stories(x) = if story == Stories::Pinned {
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
            add_stories(&mut rows, cid, cid == ac.user_id, items);
            Ok(list(
                json!({"story_scope":story}),
                "stories",
                rows,
                max,
                n,
                total > n,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_story_ids_survive_skips_and_viewer_details_stay_private() {
        let mut item = record::tests::story(7, 42, 99);
        item.contacts = true;
        item.sent_reaction = Some(
            t::ReactionEmoji {
                emoticon: "💚".into(),
            }
            .into(),
        );
        item.views = Some(
            t::StoryViews {
                has_viewers: false,
                views_count: 7,
                forwards_count: None,
                reactions_count: None,
                reactions: None,
                recent_viewers: Some(vec![98]),
            }
            .into(),
        );
        let items = vec![
            item.into(),
            t::StoryItemSkipped {
                id: 8,
                date: 50,
                expire_date: 100,
                close_friends: false,
                live: false,
            }
            .into(),
            t::StoryItemDeleted { id: 9 }.into(),
        ];
        let mut rows = vec![];
        add_stories(&mut rows, 10, true, items.clone());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], 7);
        assert_eq!(rows[0]["story_audience"], "contacts");
        assert_eq!(rows[0]["has_viewers"], false);
        assert_eq!(rows[0]["views"], 7);
        assert!(rows[0].get("recent_viewers").is_none());
        assert_eq!(rows[1]["id"], 8);
        assert_eq!(rows[1]["skipped"], true);
        rows.clear();
        add_stories(&mut rows, 21, false, items);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sent_reaction"], "💚");
        assert!(rows[0].get("story_audience").is_none());
        assert!(rows[0].get("has_viewers").is_none());
        assert!(story_reaction(Some(&e::Reaction::Empty)).is_none());
    }

    #[test]
    fn story_audience_requires_an_unambiguous_flag() {
        let mut item = record::tests::story(7, 42, 99);
        assert_eq!(story_audience(&item), None);
        item.public = true;
        assert_eq!(story_audience(&item), Some("everyone"));
        item.close_friends = true;
        assert_eq!(story_audience(&item), None);
        item.public = false;
        assert_eq!(story_audience(&item), Some("close_friends"));
        item.close_friends = false;
        item.selected_contacts = true;
        assert_eq!(story_audience(&item), Some("selected_contacts"));
    }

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
        let args = People {
            action: Some(Person::Contacts),
            limit: Some(1001),
            ..Default::default()
        };
        assert_eq!(args.limit(), 1000);
    }

    #[test]
    fn contact_cursor_is_a_bounded_decimal_offset() -> Result<()> {
        assert_eq!(contact_offset(None)?, 0);
        assert_eq!(contact_offset(Some("0000000042"))?, 42);
        for bad in ["", "+1", "-1", " 1", "1.5", "00000000001", "opaque"] {
            assert!(contact_offset(Some(bad)).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn people_query_defaults_depend_on_the_action() -> Result<()> {
        let (_dir, app, ac) = crate::dialogs::tests::offline("10").await?;
        for action in [None, Some(Person::Resolve), Some(Person::CommonChats)] {
            let args = People {
                action,
                query: Some(" ".into()),
                ..Default::default()
            };
            let error = people(&app, &ac, &args)
                .await
                .err()
                .context("unexpected lookup")?;
            assert_eq!(error.to_string(), "INVALID_ARGUMENT: query required");
        }
        for action in [Person::Profile, Person::Stories, Person::Photos] {
            assert_eq!(resolve(&app, &ac, action, "").await?.1, ac.user_id);
        }
        Ok(())
    }
}
