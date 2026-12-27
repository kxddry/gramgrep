use super::*;
use chrono::{DateTime, NaiveDate};

fn bound(v: &Value, end: bool) -> Result<i32> {
    let Some(s) = v.as_str() else { return Ok(0) };
    let d = if let Ok(day) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        day.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() + if end { 86399 } else { 0 }
    } else {
        DateTime::parse_from_rfc3339(s)
            .context("INVALID_DATE: expected ISO date or timestamp")?
            .timestamp()
    };
    d.try_into()
        .context("INVALID_DATE: outside Telegram date range")
}
fn start(keys: &[Option<(i64, i32, i32)>], after: Option<(i64, i32)>) -> Result<usize> {
    match after {
        None => Ok(0),
        Some(pair) => keys
            .iter()
            .position(|k| k.is_some_and(|(c, m, _)| (c, m) == pair))
            .map(|i| i + 1)
            .context("INVALID_CURSOR: search results changed, restart without cursor"),
    }
}
async fn eligible(
    app: &App,
    ac: &Account,
    a: &Value,
    filters: &Filters,
    peers: &Entities,
    matches: &HashSet<i64>,
) -> Result<HashSet<i64>> {
    if matches.is_empty() || (a["unmuted_only"] != true && filters.selected.is_none()) {
        return Ok(matches.clone());
    }
    let candidates: Vec<_> = matches.iter().map(|n| peers[n].0).collect();
    let mut allowed = HashSet::new();
    for chunk in candidates.chunks(100) {
        app.charge(&ac.label, "peer_dialogs", None)?;
        for d in dialogs(ac, chunk.iter().copied()).await?.dialogs {
            let e::Dialog::Dialog(d) = d else { continue };
            let cid = pid(&d.peer);
            if matches.contains(&cid)
                && let Some((_, c)) = peers.get(&cid)
            {
                let mut c = c.clone();
                filters.apply(&mut c, &d);
                if filters
                    .selected
                    .as_ref()
                    .is_some_and(|v| v["exclude_read"] == true)
                    && c["is_forum"] == true
                {
                    chats::forum(app, ac, peers[&cid].0, &mut c, None, false).await?;
                }
                if filters.accepts(&c, a) {
                    allowed.insert(cid);
                }
            }
        }
    }
    Ok(allowed)
}
pub async fn search(app: &App, ac: &Account, a: &Value) -> Result<Output> {
    let q = a["query"].as_str().unwrap_or("").trim();
    ensure!(!q.is_empty(), "INVALID_ARGUMENT: empty query");
    let name = a["scope"].as_str().unwrap_or("my_chats");
    let max = limit(a, 20, 100);
    let key = scope("search", &ac.label, ac.user_id, a);
    let mut pos = load(&key, a)?;
    let public = name == "public_posts";
    if name != "my_chats" {
        ensure!(
            a["account"] != "all"
                && a["folder"].is_null()
                && a["chat_type"].is_null()
                && a["from_date"].is_null()
                && a["to_date"].is_null()
                && a["unmuted_only"] != true
                && a["exclude_channels"] != true,
            "INVALID_ARGUMENT: these filters require my_chats"
        );
    }
    ensure!(
        public || a["check_only"] != true,
        "INVALID_ARGUMENT: check_only requires public_posts"
    );
    if name == "public_chats" {
        ensure!(
            a["cursor"].is_null(),
            "INVALID_CURSOR: public_chats does not support cursors"
        );
        let e::contacts::Found::Found(r) = ac
            .client
            .invoke(&f::contacts::Search {
                broadcasts: false,
                bots: false,
                q: q.into(),
                limit: 100,
            })
            .await?;
        let peers = entities(ac, r.chats, r.users);
        let scanned = r.results.len();
        let mut seen = HashSet::new();
        let mut out: Vec<_> = r
            .results
            .iter()
            .map(pid)
            .chain(r.my_results.iter().map(pid).filter(|n| {
                *n < 0
                    && peers
                        .get(n)
                        .is_some_and(|(_, c)| c["username"].as_str().is_some_and(|s| !s.is_empty()))
            }))
            .filter(|n| seen.insert(*n) && app.config.visible(*n))
            .filter_map(|n| peers.get(&n).map(|p| p.1.clone()))
            .collect();
        let more = out.len() > max || (!app.config.restricted() && scanned >= 100);
        let scanned = if app.config.restricted() {
            out.len()
        } else {
            scanned
        };
        out.truncate(max);
        return Ok(Output::new(json!({"scope":name,"results":out}))
            .with_meta(json!({"scanned":scanned,"returned":out.len(),"truncated":more})));
    }
    let mut data = json!({"scope":name,"results":[]});
    if public {
        let flood = ac
            .client
            .invoke(&f::channels::CheckSearchPostsFlood {
                query: Some(q.into()),
            })
            .await;
        let s = match flood {
            Ok(e::SearchPostsFlood::Flood(x)) => x,
            Err(err) if err.is("PREMIUM_ACCOUNT_REQUIRED") => {
                data["reason"] = json!("telegram_premium_required");
                return Ok(Output::new(data));
            }
            Err(err) => return Err(err.into()),
        };
        data["quota"] = json!({"query_is_free":s.query_is_free,"remains":s.remains,"total_daily":s.total_daily,"stars_amount":s.stars_amount,"wait_till":s.wait_till.map(iso)});
        if a["check_only"] == true {
            return Ok(Output::new(data));
        }
        if !s.query_is_free && s.remains <= 0 {
            data["reason"] = json!("no_free_search_slots");
            return Ok(Output::new(data));
        }
    }
    let from = bound(&a["from_date"], false)?;
    let to = bound(&a["to_date"], true)?;
    ensure!(
        to == 0 || from <= to,
        "INVALID_DATE: from_date must precede to_date"
    );
    let filters = Filters::new(app, ac, a, false).await?;
    let mut out = vec![];
    let mut scanned = 0;
    let mut more = false;
    let restricted = app.config.restricted();
    let mut resume = None;
    let mut has_visible_next = false;
    'pages: for page in 0..if public { 1 } else { 3 } {
        if page > 0 {
            app.charge(&ac.label, "search", None)?;
        }
        let response = if public {
            ac.client
                .invoke(&f::channels::SearchPosts {
                    query: Some(q.into()),
                    hashtag: None,
                    allow_paid_stars: None,
                    offset_rate: pos.rate,
                    offset_peer: pos.peer.clone(),
                    offset_id: pos.id,
                    limit: 100,
                })
                .await
        } else {
            ac.client
                .invoke(&f::messages::SearchGlobal {
                    broadcasts_only: false,
                    groups_only: false,
                    users_only: false,
                    folder_id: None,
                    community: None,
                    q: q.into(),
                    filter: e::MessagesFilter::InputMessagesFilterEmpty,
                    min_date: from.saturating_sub(1).max(0),
                    max_date: if to == 0 { 0 } else { to.saturating_add(1) },
                    offset_rate: pos.rate,
                    offset_peer: pos.peer.clone(),
                    offset_id: pos.id,
                    limit: 100,
                })
                .await
        };
        let response = match response {
            Err(err) if public && err.is("PREMIUM_ACCOUNT_REQUIRED") => {
                data["reason"] = json!("telegram_premium_required");
                return Ok(Output::new(data));
            }
            r => r?,
        };
        let (messages, peers, next, total) = match response {
            e::messages::Messages::Messages(x) => {
                (x.messages, entities(ac, x.chats, x.users), None, 0)
            }
            e::messages::Messages::Slice(x) => (
                x.messages,
                entities(ac, x.chats, x.users),
                x.next_rate,
                x.count as usize,
            ),
            e::messages::Messages::ChannelMessages(x) => (
                x.messages,
                entities(ac, x.chats, x.users),
                None,
                x.count as usize,
            ),
            _ => bail!("SEARCH_UNAVAILABLE: missing search page"),
        };
        let keys: Vec<_> = messages.iter().map(parts).collect();
        let skip = start(&keys, pos.after)?;
        scanned += messages.len();
        more = !messages.is_empty() && (next.is_some() || pos.seen + messages.len() < total);
        let mut candidates = HashSet::new();
        let mut hits = Vec::new();
        for (i, m) in messages.iter().enumerate().skip(skip) {
            let Some((cid, mid, date)) = keys[i] else {
                continue;
            };
            let Some((_, c)) = peers.get(&cid) else {
                continue;
            };
            if date < from
                || (to != 0 && date > to)
                || !allowed_message(&app.config, c, m)
                || !kind_matches(c["type"].as_str().unwrap_or(""), a)
                || (!public && c["left"] == true)
                || c["deactivated"] == true
                || !c["migrated_to"].is_null()
            {
                continue;
            }
            candidates.insert(cid);
            hits.push((i, m, c, cid, mid));
        }
        let allowed = eligible(app, ac, a, &filters, &peers, &candidates).await?;
        for (i, m, c, cid, mid) in hits {
            if !allowed.contains(&cid) {
                continue;
            }
            if out.len() == max {
                has_visible_next = true;
                break 'pages;
            }
            let mut row = message(ac, m, c, &peers);
            row["chat_title"] = c["title"].clone();
            row["chat_type"] = c["type"].clone();
            row["chat_username"] = c["username"].clone();
            if c["is_forum"] == true && row["topic_id"].is_null() {
                row["topic_id"] = json!(1)
            }
            out.push(row);
            if out.len() == max && restricted {
                resume = Some(Position {
                    after: Some((cid, mid)),
                    ..pos.clone()
                });
            } else if out.len() == max && i + 1 < messages.len() {
                pos.after = Some((cid, mid));
                more = true;
                break 'pages;
            }
        }
        if !more {
            break;
        }
        let (cid, mid, date) = keys
            .iter()
            .rev()
            .flatten()
            .next()
            .copied()
            .context("INVALID_CURSOR: missing search offset")?;
        let peer = peers
            .get(&cid)
            .context("INVALID_CURSOR: missing offset peer")?
            .0
            .into();
        ensure!(
            pos.id != mid || pos.peer != peer || pos.rate != next.unwrap_or(date),
            "INVALID_CURSOR: repeated search page"
        );
        pos = Position {
            peer,
            id: mid,
            rate: next.unwrap_or(date),
            seen: pos.seen + messages.len(),
            ..Default::default()
        };
        if out.len() == max && !restricted {
            break;
        }
    }
    let meta = page_meta(
        key,
        out.len(),
        scanned,
        more.then_some(pos),
        restricted.then_some(resume.filter(|_| has_visible_next)),
    );
    data["results"] = json!(out);
    Ok(Output::new(data).with_meta(meta))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replay_uses_chat_and_message() {
        let k = [Some((1, 2, 3)), Some((4, 2, 3))];
        assert_eq!(start(&k, Some((4, 2))).unwrap(), 2);
        assert!(start(&k, Some((3, 2))).is_err());
    }
    #[test]
    fn inclusive_day() {
        let d = json!("2026-04-04");
        assert_eq!(bound(&d, true).unwrap() - bound(&d, false).unwrap(), 86399);
        assert!(bound(&json!("2026-02-31"), true).is_err());
    }
}
