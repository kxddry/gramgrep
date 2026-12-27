use crate::{
    Account, App, Output,
    actions::{Target, delivery, optional_id},
    mirror::Change,
    record,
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
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

mod probe;
mod uploads;
pub(crate) use uploads::Uploads;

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
// Telegram sends a message immediately if its schedule is less than ten
// seconds away. The "when online" sentinel is not a wall-clock timestamp.
const MIN_SCHEDULE_LEAD: i64 = 10;
const WHEN_ONLINE: i32 = 0x7fff_fffe;

fn validate_schedule(when: Option<i32>, now: i64) -> Result<()> {
    if let Some(time) = when {
        ensure!(
            time != WHEN_ONLINE && i64::from(time) >= now + MIN_SCHEDULE_LEAD,
            "INVALID_DATE: schedule_at must be at least {MIN_SCHEDULE_LEAD} seconds in the future"
        );
    }
    Ok(())
}

fn schedule(s: &str) -> Result<i32> {
    let raw = s.trim().replace(' ', "T");
    let d = DateTime::parse_from_rfc3339(&raw)
        .or_else(|_| DateTime::parse_from_str(&raw, "%Y-%m-%dT%H:%M%#z"))
        .map(|v| v.to_utc())
        .or_else(|_| {
            raw.parse::<NaiveDateTime>()
                .or_else(|_| NaiveDateTime::parse_from_str(&raw, "%Y-%m-%dT%H:%M"))
                .map(|v| v.and_utc())
        })
        .context("INVALID_DATE: expected ISO-8601 schedule_at")?;
    i32::try_from(d.timestamp()).context("INVALID_DATE: schedule_at out of range")
}
type Body = (String, Option<Vec<e::MessageEntity>>);
pub(crate) fn format_body(a: &Value) -> Result<Body> {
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
pub(crate) fn header(topic: Option<i32>, reply: Option<i32>) -> Option<t::InputReplyToMessage> {
    let thread = topic.filter(|n| *n != 1);
    let reply_to_msg_id = reply.or(thread)?;
    Some(t::InputReplyToMessage {
        reply_to_msg_id,
        top_msg_id: thread.filter(|&tid| tid != reply_to_msg_id),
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
async fn reply_header(
    app: &App,
    account: &Account,
    a: &Value,
    target: &mut Target,
) -> Result<Option<e::InputReplyTo>> {
    let reply = optional_id(&a["reply_to"])?;
    ensure!(
        a["quote_offset"].is_null() || !a["quote"].is_null(),
        "INVALID_ARGUMENT: quote_offset requires quote"
    );
    ensure!(
        reply.is_some() || a["quote"].is_null(),
        "INVALID_ARGUMENT: quote requires reply_to"
    );
    let Some(n) = reply else {
        return Ok(header(target.topic, None).map(Into::into));
    };
    let m = verified(app, account, target.peer, n, target.topic).await?;
    target.topic = target.message_topic(&m);
    let mut h = header(target.topic, reply).context("INVALID_ARGUMENT: missing reply")?;
    if let Some(q) = a["quote"].as_str() {
        let start = quote_start(m.text(), q, &a["quote_offset"])?;
        let end = start + q.encode_utf16().count() as i32;
        let entities: Vec<_> = m
            .fmt_entities()
            .into_iter()
            .flatten()
            .filter_map(|v| clip(v.clone(), start, end))
            .collect();
        h.quote_text = Some(q.to_owned());
        h.quote_offset = Some(start);
        h.quote_entities = (!entities.is_empty()).then_some(entities);
    }
    Ok(Some(h.into()))
}
fn cache_drafts(
    tx: &rusqlite::Connection,
    label: &str,
    rows: &[Value],
    replace: bool,
) -> Result<()> {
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
                tx,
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
            .await
            .map_err(delivery::write_error)?,
        "WRITE_REJECTED: draft not confirmed"
    );
    // Telegram has committed the change. A cache failure must not invite a retry.
    let _ = app.mirror.update(&account.label, |tx, changes| {
        changes.push(Change::Draft);
        cache_drafts(tx, &account.label, &[row], false)
    });
    Ok(())
}
async fn list(app: &App, account: &Account, a: &Value, topic: Option<i32>) -> Result<Output> {
    let filter = if a["chat"].is_null() {
        None
    } else {
        Some(cid(resolve(app, account, &a["chat"]).await?))
    };
    app.charge(&account.label, "draft", filter)?;
    let started = Instant::now();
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
    let _ = app.mirror.snapshot(&account.label, started, |tx, changes| {
        if changes.contains(&Change::Draft) {
            return Ok(());
        }
        cache_drafts(
            tx,
            &account.label,
            &drafts,
            filter.is_none() && topic.is_none() && !app.config.restricted(),
        )
    });
    Ok(Output::new(json!({"drafts":drafts})))
}
pub async fn draft(app: &App, account: &Account, args: &Value) -> Result<Output> {
    let topic = optional_id(&args["topic_id"])?;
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
    let mut target = Target::resolve(app, account, &args["chat"], topic).await?;
    let reply = reply_header(app, account, args, &mut target).await?;
    let (p, topic) = (target.peer, target.topic);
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
    let msg_id =
        optional_id(&a["msg_id"])?.context("INVALID_ARGUMENT: reaction requires msg_id")?;
    let (reaction, labels) = reactions(a)?;
    let removed = labels.is_empty();
    let big = a["big"] == true;
    let target = Target::resolve(app, account, &a["chat"], topic).await?;
    let p = target.peer;
    let msg = verified(app, account, p, msg_id, topic).await?;
    let topic = target.message_topic(&msg);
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
        .await
        .map_err(delivery::send_error)?;
    let mut data = json!({"account":account.label,"chat_id":cid(p),"topic_id":topic,"message_id":msg_id,
        "reacted":!removed,"removed":removed,"reactions":labels,"big":big});
    add_link(&mut data, p, topic, msg_id);
    Ok(Output::new(data))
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
    Ok((response.map_err(delivery::send_error)?, random))
}

fn sent_data(
    account: &str,
    target: Target,
    reply_to: &Value,
    when: Option<i32>,
    receipt: delivery::Receipt<'_>,
    mut videos: Vec<Value>,
) -> Value {
    let delivery::Receipt {
        ids,
        date,
        media,
        scheduled,
    } = receipt;
    let scheduled = scheduled.or_else(|| when.is_none().then_some(false));
    let mut data = json!({
        "sent":true, "account":account, "chat_id":target.cid, "topic_id":target.topic,
        "reply_to":reply_to, "message_id":ids[0], "date":date.map(record::iso),
        "scheduled":scheduled, "draft_cleared":false,
    });
    if scheduled == Some(false) {
        add_link(&mut data, target.peer, target.topic, ids[0]);
    }
    if ids.len() > 1 {
        data["message_ids"] = json!(ids);
        data["album_size"] = json!(ids.len());
    }
    if let Some(time) = when {
        match scheduled {
            Some(true) => data["schedule_at"] = json!(record::iso(date.unwrap_or(time))),
            Some(false) => {
                data["warning"] = json!("Telegram sent this message immediately. Do not resend.")
            }
            None => {
                data["warning"] = json!(
                    "Telegram assigned IDs but did not confirm the schedule. Check scheduled messages before retrying."
                )
            }
        }
    }
    if !videos.is_empty() {
        let mut mismatch = false;
        for v in &mut videos {
            if let Some(i) = v["index"].as_u64().and_then(|n| n.checked_sub(1))
                && let Some(m) = ids.get(i as usize).and_then(|id| media.get(id))
            {
                mismatch |= !probe::verify(v, m);
            }
        }
        if mismatch {
            let warning = data["warning"].as_str().unwrap_or_default();
            data["warning"] = json!(
                format!("{warning} Telegram returned different video metadata. Do not resend.")
                    .trim()
            );
        }
        data["videos"] = json!(videos);
    }
    data
}

// Clearing a draft is a separate, best-effort write. Leave time to return the
// confirmed message IDs even if the draft RPC stalls.
async fn clear_after_send(app: &App, account: &Account, target: Target, budget: Duration) -> bool {
    if budget.is_zero() {
        return false;
    }
    let clear = save(
        app,
        account,
        target.peer,
        target.topic,
        header(target.topic, None).map(Into::into),
        Body::default(),
    );
    let result = app
        .audited(async {
            tokio::time::timeout(budget, clear)
                .await
                .context("WRITE_UNCONFIRMED: draft clear timed out")?
        })
        .await;
    if let Err(err) = result {
        app.rpc_error(account, &err);
        return false;
    }
    true
}

pub async fn send(app: &App, account: &Account, args: &Value) -> Result<Output> {
    let started = Instant::now();
    let topic = optional_id(&args["topic_id"])?;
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
    let when = args["schedule_at"].as_str().map(schedule).transpose()?;
    validate_schedule(when, Utc::now().timestamp())?;
    let mut target = Target::resolve(app, account, &args["chat"], topic).await?;
    let reply = reply_header(app, account, args, &mut target).await?;
    let (p, chat) = (target.peer, target.cid);
    let action = match paths.len() {
        0 => "send_message",
        1 => "send_file",
        _ => "send_album",
    };
    let (staged, _lease) = if paths.is_empty() {
        (uploads::Staged::default(), None)
    } else {
        let prepared = app
            .audited(async {
                app.audit("send", &account.label, chat, "upload")?;
                uploads::prepare(app, account, args, target, paths, started).await
            })
            .await?;
        match prepared {
            uploads::Preparation::Ready(files, lease) => (files, Some(lease)),
            uploads::Preparation::Uploading(progress) => return Ok(Output::new(progress)),
        }
    };
    let mut data = app
        .audited(async {
            ensure!(!app.stop.is_cancelled(), "CANCELLED: server shutting down");
            app.charge(&account.label, "write", Some(chat))?;
            app.audit("send", &account.label, chat, action)?;
            // A resumed album can spend minutes in staging.
            validate_schedule(when, Utc::now().timestamp())?;
            let (response, random) =
                dispatch(account, p, args, reply, body, when, staged.media).await?;
            let receipt = delivery::confirm(&response, &random, target, delivery::Kind::Send)?;
            Ok(sent_data(
                &account.label,
                target,
                &args["reply_to"],
                when,
                receipt,
                staged.videos,
            ))
        })
        .await?;
    if clear {
        let timeout =
            Duration::from_secs(app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64);
        let budget = timeout.saturating_sub(started.elapsed()) / 2;
        data["draft_cleared"] = json!(clear_after_send(app, account, target, budget).await);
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
        for reply in [None, Some(20)] {
            let h = header(Some(20), reply).unwrap();
            assert_eq!((h.reply_to_msg_id, h.top_msg_id), (20, None));
        }
    }

    #[test]
    fn schedule_is_validated_again_after_staging() {
        let when = schedule("2030-01-01T04:05+03:00").unwrap();
        assert_eq!(when, schedule("2030-01-01 01:05").unwrap());
        assert_eq!(when, schedule("2030-01-01T01:05Z").unwrap());
        let now = i64::from(when) - MIN_SCHEDULE_LEAD;
        assert!(validate_schedule(Some(when), now).is_ok());
        assert!(validate_schedule(Some(when), now + 1).is_err());
        assert!(validate_schedule(Some(when), now + 100).is_err());
        assert!(validate_schedule(Some(WHEN_ONLINE), now).is_err());
        assert!(validate_schedule(None, now).is_ok());
    }

    #[test]
    fn scheduled_ids_are_never_linked_to_live_chat_messages() {
        let target = Target::offline(PeerId::channel(10).unwrap(), None);
        let data = |scheduled, when| {
            sent_data(
                "offline",
                target,
                &Value::Null,
                when,
                delivery::Receipt {
                    ids: vec![8],
                    date: Some(42),
                    media: HashMap::new(),
                    scheduled,
                },
                vec![],
            )
        };
        let queued = data(Some(true), Some(42));
        assert!(queued["link"].is_null());
        assert_eq!(queued["schedule_at"], record::iso(42));
        assert!(data(Some(true), None)["link"].is_null());
        let unknown = data(None, Some(42));
        assert!(unknown["link"].is_null() && unknown["scheduled"].is_null());
        assert!(unknown["warning"].is_string());
        let immediate = data(Some(false), Some(42));
        assert_eq!(immediate["link"], "https://t.me/c/10/8");
        assert_eq!(immediate["scheduled"], false);
        assert!(immediate["schedule_at"].is_null() && immediate["warning"].is_string());
    }

    #[tokio::test]
    async fn offline_dispatch_is_attempted_once_and_never_clears_the_draft() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [("TELEGRAM_EXPOSED_TOOLS".into(), "send,draft".into())].into(),
            &dir.path().join("offline.env"),
        )?;
        let app = App::start(cfg, true).await?;
        let account = Account::offline("default", 7);
        let args = json!({"chat":7,"text":"private body","clear_draft":true});
        let err = send(&app, &account, &args).await.err().unwrap();
        let error = crate::failure(&err);
        assert_eq!(error["error"]["code"], "SEND_UNCONFIRMED");
        assert_eq!(error["error"]["detail"]["delivery"], "unknown");
        let log = std::fs::read_to_string(app.config.data_dir.join("audit.jsonl"))?;
        let rows: Vec<Value> = log
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["action"], "send_message");
        assert!(rows[0]["ok"].is_null());
        assert_eq!(rows[1]["ok"], false);
        assert_eq!(rows[0]["id"], rows[1]["id"]);
        assert!(!log.contains("private body"));
        Ok(())
    }

    #[tokio::test]
    async fn failed_clear_is_audited_apart_from_confirmed_delivery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = App::start(
            crate::Config::from_values(Default::default(), &dir.path().join("offline.env"))?,
            true,
        )
        .await?;
        let account = Account::offline("default", 7);
        let target = Target::offline(PeerId::user(7).unwrap(), None);
        app.audited(async {
            app.audit("send", &account.label, 7, "send_message")?;
            assert!(!clear_after_send(&app, &account, target, Duration::from_secs(1)).await);
            Ok(())
        })
        .await?;
        let log = std::fs::read_to_string(app.config.data_dir.join("audit.jsonl"))?;
        let rows: Vec<Value> = log
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), 4);
        assert!(
            rows.iter()
                .any(|r| r["action"] == "clear" && r["ok"] == false)
        );
        assert!(
            rows.iter()
                .any(|r| r["action"] == "send_message" && r["ok"] == true)
        );
        Ok(())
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
            assert!(optional_id(&v).is_err())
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
}
