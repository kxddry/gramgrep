use crate::{
    Account, App, Output, record,
    session::{resolve, verified},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, NaiveDateTime, Utc};
use grammers_client::{
    parsers,
    session::types::{PeerId, PeerKind, PeerRef},
    tl::{enums as e, functions::messages as rpc, types as t},
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

mod probe;
mod uploads;

fn id(a: &Value, key: &str) -> Result<Option<i32>> {
    if a[key].is_null() {
        return Ok(None);
    }
    Ok(Some(
        a[key]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n > 0)
            .context("INVALID_ARGUMENT: expected a positive 32-bit ID")?,
    ))
}
fn cid(p: PeerRef) -> i64 {
    p.id.bot_api_dialog_id_unchecked()
}
fn add_link(data: &mut Value, p: PeerRef, topic: Option<i32>, msg: i32) {
    if p.id.kind() == PeerKind::Channel {
        let channel = p.id.bare_id_unchecked();
        let thread = topic
            .filter(|&n| n > 1)
            .map(|n| format!("{n}/"))
            .unwrap_or_default();
        data["link"] = json!(format!("https://t.me/c/{channel}/{thread}{msg}"));
    }
}
fn iso(seconds: i32) -> Option<String> {
    DateTime::<Utc>::from_timestamp(seconds.into(), 0).map(|d| d.to_rfc3339())
}
fn schedule(s: &str) -> Result<i32> {
    let d = DateTime::parse_from_rfc3339(s)
        .map(|v| v.to_utc())
        .or_else(|_| {
            s.replace(' ', "T")
                .parse::<NaiveDateTime>()
                .map(|v| v.and_utc())
        })
        .context("INVALID_DATE: expected ISO-8601 schedule_at")?;
    i32::try_from(d.timestamp()).context("INVALID_DATE: schedule_at out of range")
}
type Body = (String, Option<Vec<e::MessageEntity>>);
fn format_body(a: &Value) -> Result<Body> {
    let text = a["text"].as_str().unwrap_or_default();
    let (text, entities) = match a["parse_mode"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "none" | "plain" => (text.to_string(), vec![]),
        "md" | "markdown" => parsers::parse_markdown_message(text),
        "html" => parsers::parse_html_message(text),
        _ => bail!("INVALID_ARGUMENT: use plain, html or md"),
    };
    Ok((text, (!entities.is_empty()).then_some(entities)))
}
fn quote_start(original: &str, quote: &str, offset: &Value) -> Result<i32> {
    ensure!(!quote.is_empty(), "INVALID_ARGUMENT: empty quote");
    let start = if offset.is_null() {
        original
            .find(quote)
            .map(|i| original[..i].encode_utf16().count())
    } else {
        offset.as_u64().and_then(|n| usize::try_from(n).ok())
    }
    .context("QUOTE_MISMATCH: quote not found")?;
    ensure!(
        start <= original.len()
            && original
                .encode_utf16()
                .skip(start)
                .take(quote.encode_utf16().count())
                .eq(quote.encode_utf16()),
        "QUOTE_MISMATCH: invalid UTF-16 position"
    );
    Ok(start.try_into()?)
}
fn clip(mut entity: e::MessageEntity, start: i32, end: i32) -> Option<e::MessageEntity> {
    use e::MessageEntity::*;
    let atomic = matches!(entity, CustomEmoji(_));
    let (offset, length) = match &mut entity {
        Bold(v) => (&mut v.offset, &mut v.length),
        Italic(v) => (&mut v.offset, &mut v.length),
        Underline(v) => (&mut v.offset, &mut v.length),
        Strike(v) => (&mut v.offset, &mut v.length),
        Spoiler(v) => (&mut v.offset, &mut v.length),
        CustomEmoji(v) => (&mut v.offset, &mut v.length),
        FormattedDate(v) => (&mut v.offset, &mut v.length),
        _ => return None,
    };
    let left = start.max(*offset);
    let right = end.min(offset.saturating_add(*length));
    if right <= left || atomic && right - left != *length {
        return None;
    }
    *offset = left - start;
    *length = right - left;
    Some(entity)
}
fn header(topic: Option<i32>, reply: Option<i32>) -> Option<t::InputReplyToMessage> {
    let top_msg_id = topic.filter(|n| *n != 1);
    Some(t::InputReplyToMessage {
        reply_to_msg_id: reply.or(top_msg_id)?,
        top_msg_id,
        reply_to_peer_id: None,
        quote_text: None,
        quote_offset: None,
        quote_entities: None,
        monoforum_peer_id: None,
        todo_item_id: None,
        poll_option: None,
        quote_rich: None,
    })
}
async fn destination(
    app: &App,
    account: &Account,
    a: &Value,
    topic: Option<i32>,
) -> Result<PeerRef> {
    ensure!(!a["chat"].is_null(), "INVALID_ARGUMENT: chat required");
    let peer = resolve(app, account, &a["chat"]).await?;
    app.config.require(cid(peer), topic)?;
    if let Some(n) = topic {
        app.charge(&account.label, "history", Some(cid(peer)))?;
        let e::messages::ForumTopics::Topics(res) = account
            .client
            .invoke(&rpc::GetForumTopicsById {
                peer: peer.into(),
                topics: vec![n],
            })
            .await?;
        ensure!(
            res.topics.iter().any(
                |v| matches!(v,e::ForumTopic::Topic(t) if t.id==n && PeerId::from(&t.peer)==peer.id)
            ),
            "TOPIC_MISMATCH: topic not found"
        );
    }
    Ok(peer)
}
async fn reply_header(
    app: &App,
    account: &Account,
    a: &Value,
    p: PeerRef,
    topic: Option<i32>,
) -> Result<Option<e::InputReplyTo>> {
    let reply = id(a, "reply_to")?;
    let mut h = header(topic, reply);
    ensure!(
        a["quote_offset"].is_null() || !a["quote"].is_null(),
        "INVALID_ARGUMENT: quote_offset requires quote"
    );
    ensure!(
        reply.is_some() || a["quote"].is_null(),
        "INVALID_ARGUMENT: quote requires reply_to"
    );
    if let Some(n) = reply {
        let m = verified(app, account, p, n, topic).await?;
        if let Some(q) = a["quote"].as_str() {
            let start = quote_start(m.text(), q, &a["quote_offset"])?;
            let end = start + q.encode_utf16().count() as i32;
            let entities: Vec<_> = m
                .fmt_entities()
                .into_iter()
                .flatten()
                .filter_map(|v| clip(v.clone(), start, end))
                .collect();
            let h = h.as_mut().context("INVALID_ARGUMENT: missing reply")?;
            h.quote_text = Some(q.to_owned());
            h.quote_offset = Some(start);
            h.quote_entities = (!entities.is_empty()).then_some(entities);
        }
    }
    Ok(h.map(Into::into))
}
fn cache_drafts(app: &App, label: &str, rows: &[Value], replace: bool) -> Result<()> {
    let mut db = app.mirror.lock()?;
    let tx = db.transaction()?;
    if replace {
        tx.execute("DELETE FROM drafts WHERE account=?", [label])?;
    }
    for row in rows {
        let chat = row["chat_id"].as_i64().context("missing draft chat")?;
        let topic = row["topic_id"].as_i64().unwrap_or_default();
        if topic == 1 {
            tx.execute(
                "DELETE FROM drafts WHERE account=? AND chat_id=? AND topic_id=0",
                rusqlite::params![label, chat],
            )?;
        }
        if row["text"].is_null() {
            tx.execute(
                "DELETE FROM drafts WHERE account=? AND chat_id=? AND topic_id=?",
                rusqlite::params![label, chat, topic],
            )?;
        } else {
            let mut fields = row.clone();
            fields["reply_to_id"] = row["reply_to"].clone();
            fields["date_utc"] = row["date"].clone();
            crate::mirror::upsert(
                &tx,
                "drafts",
                &[
                    ("account", label.to_owned().into()),
                    ("chat_id", chat.into()),
                    ("topic_id", topic.into()),
                ],
                &fields,
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}
async fn save(
    app: &App,
    account: &Account,
    p: PeerRef,
    topic: Option<i32>,
    reply_to: Option<e::InputReplyTo>,
    (message, entities): Body,
) -> Result<()> {
    let reply = match &reply_to {
        Some(e::InputReplyTo::Message(h)) if Some(h.reply_to_msg_id) != topic => {
            Some(h.reply_to_msg_id)
        }
        _ => None,
    };
    let row = json!({"chat_id":cid(p),"topic_id":topic,"reply_to":reply,"text":(!message.is_empty()).then(||record::text(&message)),"date":Utc::now()});
    app.charge(&account.label, "draft", Some(cid(p)))?;
    app.audit(
        "draft",
        &account.label,
        cid(p),
        if message.is_empty() { "clear" } else { "save" },
    )?;
    ensure!(
        account
            .client
            .invoke(&rpc::SaveDraft {
                no_webpage: false,
                invert_media: false,
                reply_to,
                peer: p.into(),
                message,
                entities,
                media: None,
                effect: None,
                suggested_post: None,
                rich_message: None
            })
            .await?,
        "WRITE_REJECTED: draft not confirmed"
    );
    // Telegram has committed the change. A cache failure must not invite a retry.
    let _ = cache_drafts(app, &account.label, &[row], false);
    Ok(())
}
async fn list(app: &App, account: &Account, a: &Value, topic: Option<i32>) -> Result<Output> {
    let filter = if a["chat"].is_null() {
        None
    } else {
        Some(cid(resolve(app, account, &a["chat"]).await?))
    };
    app.charge(&account.label, "draft", filter)?;
    let (updates, chats, users) = match account.client.invoke(&rpc::GetAllDrafts {}).await? {
        e::Updates::Updates(u) => (u.updates, u.chats, u.users),
        e::Updates::Combined(u) => (u.updates, u.chats, u.users),
        _ => bail!("DRAFT_UNAVAILABLE: incomplete draft list"),
    };
    let mut peers = HashMap::new();
    for c in chats {
        match c {
            e::Chat::Channel(c) => {
                peers.insert(
                    PeerId::channel_unchecked(c.id).bot_api_dialog_id_unchecked(),
                    (
                        c.title,
                        c.username,
                        c.forum,
                        if c.megagroup { "supergroup" } else { "channel" },
                    ),
                );
            }
            e::Chat::Chat(c) => {
                peers.insert(-c.id, (c.title, None, false, "group"));
            }
            _ => {}
        }
    }
    for u in users {
        if let e::User::User(u) = u {
            peers.insert(
                u.id,
                (
                    [u.first_name, u.last_name]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" "),
                    u.username,
                    false,
                    "user",
                ),
            );
        }
    }
    let mut drafts = vec![];
    for u in updates {
        let e::Update::DraftMessage(v) = u else {
            continue;
        };
        if v.saved_peer_id.is_some() {
            continue;
        }
        let e::DraftMessage::Message(d) = v.draft else {
            continue;
        };
        let chat = PeerId::from(v.peer).bot_api_dialog_id_unchecked();
        let info = peers.get(&chat);
        let reply = match d.reply_to {
            Some(e::InputReplyTo::Message(h)) => Some(h),
            _ => None,
        };
        let top = v.top_msg_id.or_else(|| info.filter(|x| x.2).map(|_| 1));
        if filter.is_some_and(|c| c != chat)
            || topic.is_some() && topic != top
            || !app.config.allows(chat, top)
        {
            continue;
        }
        let reply = reply
            .map(|v| v.reply_to_msg_id)
            .filter(|n| *n > 0 && Some(*n) != top);
        drafts.push(json!({"account":account.label,"chat_id":chat,"topic_id":top,"reply_to":reply,
            "text":record::text(&d.message),"date":record::iso(d.date),"chat_title":info.map(|x|record::name(&x.0)),
            "chat_username":info.and_then(|x|x.1.as_deref()).map(record::name),"chat_type":info.map(|x|x.3)}));
    }
    let _ = cache_drafts(
        app,
        &account.label,
        &drafts,
        filter.is_none() && topic.is_none() && !app.config.restricted(),
    );
    Ok(Output::new(json!({"drafts":drafts})))
}
pub async fn draft(app: &App, account: &Account, args: &Value) -> Result<Output> {
    let topic = id(args, "topic_id")?;
    let clear = match args["action"].as_str().unwrap_or("list") {
        "list" => return list(app, account, args, topic).await,
        "clear" => true,
        "save" => false,
        _ => bail!("INVALID_ARGUMENT: unknown draft action"),
    };
    let body = if clear {
        ensure!(
            ["text", "parse_mode", "reply_to"]
                .iter()
                .all(|k| args[*k].is_null()),
            "INVALID_ARGUMENT: clear accepts only a destination"
        );
        Body::default()
    } else {
        format_body(args)?
    };
    ensure!(
        clear || !body.0.is_empty(),
        "INVALID_ARGUMENT: draft text required"
    );
    let p = destination(app, account, args, topic).await?;
    let reply = reply_header(app, account, args, p, topic).await?;
    save(app, account, p, topic, reply, body).await?;
    Ok(Output::new(if clear {
        json!({"cleared":true,"chat_id":cid(p),"topic_id":topic})
    } else {
        json!({"saved":true,"chat_id":cid(p),"topic_id":topic,"reply_to":args["reply_to"]})
    }))
}
fn reactions(a: &Value) -> Result<(Vec<e::Reaction>, Vec<String>)> {
    ensure!(
        [
            "file_path",
            "file_paths",
            "quote",
            "quote_offset",
            "parse_mode",
            "reply_to",
            "schedule_at",
            "upload_id"
        ]
        .iter()
        .all(|k| a[*k].is_null())
            && ["silent", "voice_note", "clear_draft"]
                .iter()
                .all(|k| a[*k] != true)
            && a["link_preview"] != false
            && a["text"].as_str().unwrap_or("").is_empty()
            && a["file_mode"].as_str().unwrap_or("auto") == "auto",
        "INVALID_ARGUMENT: reaction cannot include send options"
    );
    let values = match &a["reaction"] {
        Value::Array(v) => v.as_slice(),
        Value::Null => &[],
        Value::String(s) if s.trim().is_empty() => &[],
        v => std::slice::from_ref(v),
    };
    ensure!(
        if values.is_empty() {
            a["big"] != true
        } else {
            a["remove_reaction"] != true
        },
        "INVALID_ARGUMENT: conflicting reaction options"
    );
    let mut labels = vec![];
    let mut result = vec![];
    for v in values {
        let label = v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("INVALID_ARGUMENT: empty reaction")?;
        let (label, r): (String, e::Reaction) = if let Some(custom) = label.strip_prefix("custom:")
        {
            let document_id = custom
                .trim()
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .context("INVALID_ARGUMENT: invalid custom emoji")?;
            (
                format!("custom:{document_id}"),
                t::ReactionCustomEmoji { document_id }.into(),
            )
        } else {
            (
                label.into(),
                t::ReactionEmoji {
                    emoticon: label.into(),
                }
                .into(),
            )
        };
        if !labels.contains(&label) {
            labels.push(label);
            result.push(r)
        }
        ensure!(labels.len() <= 10, "INVALID_ARGUMENT: too many reactions");
    }
    Ok((result, labels))
}
async fn react(app: &App, account: &Account, a: &Value, topic: Option<i32>) -> Result<Output> {
    let msg_id = id(a, "msg_id")?.context("INVALID_ARGUMENT: reaction requires msg_id")?;
    let (reaction, labels) = reactions(a)?;
    let removed = labels.is_empty();
    let big = a["big"] == true;
    let p = destination(app, account, a, topic).await?;
    verified(app, account, p, msg_id, topic).await?;
    app.charge(&account.label, "write", Some(cid(p)))?;
    app.audit(
        "send",
        &account.label,
        cid(p),
        if removed {
            "remove_reaction"
        } else {
            "send_reaction"
        },
    )?;
    account
        .client
        .invoke(&rpc::SendReaction {
            peer: p.into(),
            msg_id,
            reaction: Some(reaction),
            big,
            add_to_recent: false,
        })
        .await?;
    let mut data = json!({"account":account.label,"chat_id":cid(p),"topic_id":topic,"message_id":msg_id,
        "reacted":!removed,"removed":removed,"reactions":labels,"big":big});
    add_link(&mut data, p, topic, msg_id);
    Ok(Output::new(data))
}
const UNKNOWN: &str = "SEND_UNCONFIRMED: check chat or scheduled messages before retrying";
type Confirmation<'a> = (Vec<i32>, Option<String>, HashMap<i32, &'a e::MessageMedia>);
fn confirmed<'a>(response: &'a e::Updates, random: &[i64], chat: i64) -> Result<Confirmation<'a>> {
    let mut media = HashMap::new();
    let updates = match response {
        e::Updates::UpdateShortSentMessage(s) if random.len() == 1 && s.id > 0 => {
            if let Some(m) = &s.media {
                media.insert(s.id, m);
            }
            return Ok((vec![s.id], iso(s.date), media));
        }
        e::Updates::Updates(u) => &u.updates,
        e::Updates::Combined(u) => &u.updates,
        _ => bail!(UNKNOWN),
    };
    let mut map = HashMap::new();
    for u in updates {
        if let e::Update::MessageId(m) = u
            && random.contains(&m.random_id)
        {
            ensure!(m.id > 0 && map.insert(m.random_id, m.id).is_none(), UNKNOWN);
        }
    }
    let ids = random
        .iter()
        .map(|r| map.get(r).copied().context(UNKNOWN))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        !ids.is_empty() && ids.iter().collect::<HashSet<_>>().len() == ids.len(),
        UNKNOWN
    );
    let mut date = None;
    for u in updates {
        let e::Message::Message(m) = (match u {
            e::Update::NewMessage(v) => &v.message,
            e::Update::NewChannelMessage(v) => &v.message,
            e::Update::NewScheduledMessage(v) => &v.message,
            _ => continue,
        }) else {
            continue;
        };
        if PeerId::from(&m.peer_id).bot_api_dialog_id_unchecked() != chat || !ids.contains(&m.id) {
            continue;
        }
        if m.id == ids[0] {
            date = iso(m.date)
        }
        if let Some(v) = &m.media {
            media.insert(m.id, v);
        }
    }
    Ok((ids, date, media))
}
async fn dispatch(
    account: &Account,
    p: PeerRef,
    a: &Value,
    reply_to: Option<e::InputReplyTo>,
    (message, entities): Body,
    schedule_date: Option<i32>,
    mut media: Vec<e::InputMedia>,
) -> Result<(e::Updates, Vec<i64>)> {
    let peer = p.into();
    let silent = a["silent"] == true;
    let random: Vec<i64> = (0..media.len().max(1)).map(|_| rand::random()).collect();
    let random_id = random[0];
    let response = match media.len() {
        0 => {
            account
                .client
                .invoke(&rpc::SendMessage {
                    peer,
                    reply_to,
                    message,
                    entities,
                    random_id,
                    silent,
                    schedule_date,
                    no_webpage: a["link_preview"] == false,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    reply_markup: None,
                    schedule_repeat_period: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                    suggested_post: None,
                    rich_message: None,
                })
                .await
        }
        1 => {
            account
                .client
                .invoke(&rpc::SendMedia {
                    peer,
                    reply_to,
                    message,
                    entities,
                    random_id,
                    silent,
                    schedule_date,
                    media: media.remove(0),
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    reply_markup: None,
                    schedule_repeat_period: None,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                    suggested_post: None,
                })
                .await
        }
        _ => {
            let mut caption = (message, entities);
            let multi_media = media
                .into_iter()
                .zip(&random)
                .map(|(media, &random_id)| {
                    let (message, entities) = std::mem::take(&mut caption);
                    t::InputSingleMedia {
                        media,
                        random_id,
                        message,
                        entities,
                    }
                    .into()
                })
                .collect();
            account
                .client
                .invoke(&rpc::SendMultiMedia {
                    peer,
                    reply_to,
                    multi_media,
                    silent,
                    schedule_date,
                    background: false,
                    clear_draft: false,
                    noforwards: false,
                    update_stickersets_order: false,
                    invert_media: false,
                    allow_paid_floodskip: false,
                    send_as: None,
                    quick_reply_shortcut: None,
                    effect: None,
                    allow_paid_stars: None,
                })
                .await
        }
    };
    match response {
        Ok(r) => Ok((r, random)),
        Err(err @ grammers_client::InvocationError::Rpc(_)) => Err(err.into()),
        Err(_) => bail!(UNKNOWN),
    }
}
pub async fn send(app: &App, account: &Account, args: &Value) -> Result<Output> {
    let started = std::time::Instant::now();
    let topic = id(args, "topic_id")?;
    if !args["reaction"].is_null() || args["remove_reaction"] == true {
        return react(app, account, args, topic).await;
    }
    ensure!(
        args["msg_id"].is_null() && args["big"] != true,
        "INVALID_ARGUMENT: msg_id and big require reactions"
    );
    let clear = args["clear_draft"] == true;
    ensure!(
        !clear || app.enabled("draft"),
        "TOOL_DISABLED: clear_draft requires draft"
    );
    let body = format_body(args)?;
    let paths = uploads::paths(args)?;
    ensure!(
        !paths.is_empty() || !body.0.is_empty(),
        "INVALID_ARGUMENT: text or file required"
    );
    let when = args["schedule_at"]
        .as_str()
        .map(|s| schedule(s.trim()))
        .transpose()?;
    let p = destination(app, account, args, topic).await?;
    let reply = reply_header(app, account, args, p, topic).await?;
    let chat = cid(p);
    app.charge(&account.label, "write", Some(chat))?;
    app.audit(
        "send",
        &account.label,
        chat,
        match paths.len() {
            0 => "send_message",
            1 => "send_file",
            _ => "send_album",
        },
    )?;
    let mut staged = uploads::Staged::default();
    if !paths.is_empty() {
        match uploads::prepare(app, account, args, p, paths, started).await? {
            Ok(files) => staged = files,
            Err(progress) => return Ok(Output::new(progress)),
        }
    }
    let (response, random) = dispatch(account, p, args, reply, body, when, staged.media).await?;
    let (ids, date, media) = confirmed(&response, &random, chat)?;
    let cleared = clear
        && save(
            app,
            account,
            p,
            topic,
            header(topic, None).map(Into::into),
            Body::default(),
        )
        .await
        .is_ok();
    let mut data = json!({"sent":true,"account":account.label,"chat_id":chat,"topic_id":topic,"reply_to":args["reply_to"],"message_id":ids[0],"date":date,"scheduled":when.is_some(),"draft_cleared":cleared});
    add_link(&mut data, p, topic, ids[0]);
    if ids.len() > 1 {
        data["message_ids"] = json!(ids);
        data["album_size"] = json!(ids.len());
    }
    if let Some(time) = when {
        data["schedule_at"] = json!(iso(time));
    }
    if !staged.videos.is_empty() {
        for v in &mut staged.videos {
            let i = v["index"].as_u64().unwrap() as usize - 1;
            if let Some(m) = media.get(&ids[i])
                && !probe::verify(v, m)
            {
                data["warning"] =
                    json!("Telegram returned different video metadata. Do not resend.");
            }
        }
        data["videos"] = json!(staged.videos);
    }
    Ok(Output::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quote_units_and_boundaries() {
        assert_eq!(quote_start("🚀abc abc", "abc", &Value::Null).unwrap(), 2);
        assert_eq!(quote_start("🚀abc abc", "abc", &json!(6)).unwrap(), 6);
        for bad in [json!(1), json!(3), json!(-1), json!(false)] {
            assert!(quote_start("🚀abc abc", "abc", &bad).is_err());
        }
        let bold = t::MessageEntityBold {
            offset: 1,
            length: 5,
        }
        .into();
        assert_eq!(
            clip(bold, 2, 4),
            Some(
                t::MessageEntityBold {
                    offset: 0,
                    length: 2
                }
                .into()
            )
        );
        let custom = t::MessageEntityCustomEmoji {
            offset: 0,
            length: 2,
            document_id: 10,
        }
        .into();
        assert!(clip(custom, 1, 3).is_none());
    }
    #[test]
    fn general_and_thread_headers() {
        assert!(header(Some(1), None).is_none());
        assert_eq!(header(Some(1), Some(8)).unwrap().top_msg_id, None);
        let h = header(Some(20), Some(30)).unwrap();
        assert_eq!((h.top_msg_id, h.reply_to_msg_id), (Some(20), 30));
        assert_eq!(header(Some(20), None).unwrap().reply_to_msg_id, 20);
    }
    #[test]
    fn formatting_schedule_and_ids() {
        let (text, entities) =
            format_body(&json!({"parse_mode":"html","text":"🚀<b>go</b>"})).unwrap();
        assert_eq!(text, "🚀go");
        assert_eq!(
            entities.unwrap(),
            vec![e::MessageEntity::Bold(t::MessageEntityBold {
                offset: 2,
                length: 2
            })]
        );
        assert_eq!(
            schedule("2027-01-01T04:05:06+03:00").unwrap(),
            schedule("2027-01-01 01:05:06").unwrap()
        );
        assert!(schedule("2100-01-01T00:00:00Z").is_err());
        for v in [json!(true), json!(0), json!(-1), json!(2147483648u64)] {
            assert!(id(&json!({"n":v}), "n").is_err())
        }
    }
    #[test]
    fn reactions_are_distinct_and_exclusive() {
        let (_, v) = reactions(&json!({"reaction":["👍","👍","custom:10"]})).unwrap();
        assert_eq!(v, ["👍", "custom:10"]);
        for a in [
            json!({"reaction":"custom:0"}),
            json!({"reaction":"❤️","text":"hi"}),
            json!({"remove_reaction":true,"big":true}),
            json!({"remove_reaction":true,"reaction":"❤️"}),
        ] {
            assert!(reactions(&a).is_err())
        }
    }
    #[test]
    fn require_complete_unique_confirmations_in_input_order() {
        let response = e::Updates::Updates(t::Updates {
            updates: [(5, 11), (4, 10), (3, 2), (2, 10)]
                .into_iter()
                .map(|(random_id, id)| t::UpdateMessageId { random_id, id }.into())
                .collect(),
            users: vec![],
            chats: vec![],
            date: 0,
            seq: 0,
        });
        assert_eq!(confirmed(&response, &[4, 5], 1).unwrap().0, [10, 11]);
        assert!(confirmed(&response, &[4, 6], 1).is_err());
        assert!(confirmed(&response, &[4, 2], 1).is_err());
    }
}
