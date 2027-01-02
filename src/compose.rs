use crate::{
    Account, App, Output,
    actions::{Target, delivery, optional_id},
    catalog::{Draft, DraftAction, Either, FileMode, Parse, Send},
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
mod publish;
mod stories;
mod uploads;
pub(crate) use uploads::{ObservedUploadRpc, Uploads};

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
const MAX_REACTIONS: usize = 10;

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
pub(crate) fn format_body(text: Option<&str>, mode: Option<Parse>) -> Body {
    let text = text.unwrap_or_default();
    let (text, entities) = match mode.unwrap_or(Parse::Plain) {
        Parse::Plain => (text.to_owned(), vec![]),
        Parse::Md | Parse::Markdown => parsers::parse_markdown_message(text),
        Parse::Html => parsers::parse_html_message(text),
    };
    (text, (!entities.is_empty()).then_some(entities))
}

struct Reply<'a> {
    id: i32,
    quote: Option<Quote<'a>>,
}
struct Quote<'a> {
    text: &'a str,
    offset: Option<usize>,
}

fn reply_to(
    id: Option<i32>,
    quote: Option<&str>,
    offset: Option<i32>,
) -> Result<Option<Reply<'_>>> {
    let id = optional_id(id)?;
    ensure!(
        offset.is_none() || quote.is_some(),
        "INVALID_ARGUMENT: quote_offset requires quote"
    );
    let Some(id) = id else {
        ensure!(quote.is_none(), "INVALID_ARGUMENT: quote requires reply_to");
        return Ok(None);
    };
    let quote = if let Some(text) = quote {
        ensure!(!text.is_empty(), "INVALID_ARGUMENT: empty quote");
        let offset = offset
            .map(usize::try_from)
            .transpose()
            .context("QUOTE_MISMATCH: invalid UTF-16 position")?;
        Some(Quote { text, offset })
    } else {
        None
    };
    Ok(Some(Reply { id, quote }))
}

fn quote_start(original: &str, quote: &str, offset: Option<usize>) -> Result<i32> {
    let start = offset
        .or_else(|| {
            original
                .find(quote)
                .map(|i| original[..i].encode_utf16().count())
        })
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
    reply: Option<Reply<'_>>,
    target: &mut Target,
) -> Result<Option<e::InputReplyTo>> {
    let Some(reply) = reply else {
        return Ok(header(target.topic, None).map(Into::into));
    };
    let m = verified(app, account, target.peer, reply.id, target.topic).await?;
    target.topic = target.message_topic(&m);
    let mut h = header(target.topic, Some(reply.id)).context("INVALID_ARGUMENT: missing reply")?;
    if let Some(quote) = reply.quote {
        quote.apply(
            &mut h,
            m.text(),
            m.fmt_entities().map_or(&[], Vec::as_slice),
        )?;
    }
    Ok(Some(h.into()))
}
impl Quote<'_> {
    fn apply(
        self,
        h: &mut t::InputReplyToMessage,
        original: &str,
        formatting: &[e::MessageEntity],
    ) -> Result<()> {
        let start = quote_start(original, self.text, self.offset)?;
        let end = start
            .checked_add(self.text.encode_utf16().count().try_into()?)
            .context("QUOTE_MISMATCH: invalid UTF-16 span")?;
        let entities: Vec<_> = formatting
            .iter()
            .filter_map(|v| clip(v.clone(), start, end))
            .collect();
        h.quote_text = Some(self.text.to_owned());
        h.quote_offset = Some(start);
        h.quote_entities = (!entities.is_empty()).then_some(entities);
        Ok(())
    }
}
pub(crate) fn cache_drafts(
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
        // A save or clear without an explicit thread addresses General in a forum.
        let topic = match row["topic_id"].as_i64() {
            Some(id) => id,
            None if PeerId::from_bot_api_dialog_id(chat)
                .is_some_and(|p| p.kind() == PeerKind::Channel)
                && crate::sync::known_forum(tx, label, chat)? =>
            {
                1
            }
            None => 0,
        };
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
fn draft_forum(app: &App, label: &str, peer: PeerId, reported: Option<bool>) -> Result<bool> {
    match reported {
        Some(forum) => Ok(forum),
        None if peer.kind() == PeerKind::Channel => crate::sync::known_forum(
            &*app.mirror.lock()?,
            label,
            peer.bot_api_dialog_id_unchecked(),
        ),
        None => Ok(false),
    }
}

fn cache_forums(tx: &rusqlite::Connection, label: &str, forums: &HashMap<i64, bool>) -> Result<()> {
    for (&chat, &reported) in forums {
        if crate::sync::known_forum(tx, label, chat)? != reported {
            crate::mirror::Mirror::put_chat(tx, label, &json!({"id":chat,"is_forum":reported}))?;
        }
    }
    Ok(())
}

pub(crate) async fn list_drafts(
    app: &App,
    account: &Account,
    chat: Option<PeerRef>,
    topic: Option<i32>,
    sync: bool,
) -> Result<Vec<Value>> {
    let filter = chat.map(cid);
    app.charge(&account.label, "draft", filter)?;
    let started = Instant::now();
    let response = account.client.invoke(&rpc::GetAllDrafts {}).await?;
    draft_rows(app, account, filter, topic, sync, started, response)
}

fn draft_rows(
    app: &App,
    account: &Account,
    filter: Option<i64>,
    topic: Option<i32>,
    sync: bool,
    started: Instant,
    response: e::Updates,
) -> Result<Vec<Value>> {
    let (updates, chats, users) = match response {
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
    let mut forums = HashMap::new();
    for u in updates {
        let e::Update::DraftMessage(v) = u else {
            continue;
        };
        if v.saved_peer_id.is_some() || v.top_msg_id.is_some_and(|id| id <= 0) {
            continue;
        }
        let e::DraftMessage::Message(d) = v.draft else {
            continue;
        };
        let peer = PeerId::from(v.peer);
        let chat = peer.bot_api_dialog_id_unchecked();
        if filter.is_some_and(|c| c != chat) || !app.config.visible(chat) {
            continue;
        }
        let info = peers.get(&chat);
        let forum = draft_forum(app, &account.label, peer, info.map(|x| x.2))?;
        if peer.kind() == PeerKind::Channel && info.is_some() {
            forums.insert(chat, forum);
        }
        let top = crate::sync::draft_topic(forum, v.top_msg_id);
        if topic.is_some() && topic != top || !app.config.allows(chat, top) {
            continue;
        }
        let story = match &d.reply_to {
            Some(e::InputReplyTo::Story(h)) => Some(h.story_id),
            _ => None,
        };
        let reply = match d.reply_to {
            Some(e::InputReplyTo::Message(h)) => Some(h),
            _ => None,
        };
        let reply = reply
            .map(|v| v.reply_to_msg_id)
            .filter(|n| *n > 0 && Some(*n) != top);
        let mut row = json!({"account":account.label,"chat_id":chat,"topic_id":top,"reply_to":reply,
            "text":record::text(&d.message),"date":record::iso(d.date),"chat_title":info.map(|x|record::name(&x.0)),
            "chat_username":info.and_then(|x|x.1.as_deref()).map(record::name),"chat_type":info.map(|x|x.3)});
        if let Some(id) = story {
            row["reply_story_id"] = json!(id);
        }
        drafts.push(row);
    }
    if sync {
        let _ = app.mirror.snapshot(&account.label, started, |tx, changes| {
            if changes.contains(&Change::Draft)
                || forums.keys().any(|id| changes.contains(&Change::Chat(*id)))
            {
                return Ok(());
            }
            cache_forums(tx, &account.label, &forums)?;
            cache_drafts(
                tx,
                &account.label,
                &drafts,
                filter.is_none() && topic.is_none() && !app.config.restricted(),
            )
        });
    }
    Ok(drafts)
}

// A read-back is evidence about the current remote draft, never authority to
// overwrite a newer edit. In a forum a save without a topic targets General.
fn draft_verification(
    rows: &[Value],
    label: &str,
    target: Target,
    text: &str,
    reply: Option<i32>,
) -> &'static str {
    let mut matching = rows.iter().filter(|row| {
        row["account"] == label
            && row["chat_id"] == target.cid
            && (row["topic_id"].as_i64() == target.topic.map(i64::from)
                || target.topic.is_none() && row["topic_id"] == 1)
    });
    let Some(row) = matching.next() else {
        return "missing";
    };
    if matching.next().is_some() {
        return "ambiguous";
    }
    if row["text"] == text
        && row["reply_to"].as_i64() == reply.map(i64::from)
        && row["reply_story_id"].is_null()
    {
        "matched"
    } else {
        "changed"
    }
}

fn followup_budget(app: &App, started: Instant) -> Duration {
    let timeout =
        Duration::from_secs(app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64);
    timeout.saturating_sub(started.elapsed()) / 2
}

pub(crate) async fn draft(app: &App, account: &Account, args: &Draft) -> Result<Output> {
    let started = Instant::now();
    let topic = optional_id(args.topic_id)?;
    let action = args.action.unwrap_or(DraftAction::List);
    if action != DraftAction::Save {
        ensure!(
            args.text.is_none() && args.parse_mode.is_none() && args.reply_to.is_none(),
            "INVALID_ARGUMENT: {} accepts only a destination",
            action.as_str()
        );
    }
    let body = match action {
        DraftAction::List => {
            let chat = match &args.chat {
                Some(chat) => Some(resolve(app, account, chat).await?),
                None => None,
            };
            let drafts = list_drafts(app, account, chat, topic, true).await?;
            return Ok(Output::new(json!({"drafts":drafts})));
        }
        DraftAction::Clear => Body::default(),
        DraftAction::Save => {
            let body = format_body(args.text.as_deref(), args.parse_mode);
            ensure!(!body.0.is_empty(), "INVALID_ARGUMENT: draft text required");
            body
        }
    };
    let chat = args
        .chat
        .as_ref()
        .context("INVALID_ARGUMENT: chat required")?;
    let reply = reply_to(args.reply_to, None, None)?;
    let mut target = Target::resolve(app, account, chat, topic).await?;
    let reply = reply_header(app, account, reply, &mut target).await?;
    let (p, topic) = (target.peer, target.topic);
    let expected = record::text(&body.0);
    save(app, account, p, topic, reply, body).await?;
    if action == DraftAction::Clear {
        return Ok(Output::new(
            json!({"cleared":true,"chat_id":cid(p),"topic_id":topic}),
        ));
    }
    let mut data = json!({"saved":true,"chat_id":cid(p),"topic_id":topic,"reply_to":args.reply_to});
    let check = list_drafts(app, account, Some(p), topic, false);
    let state = match tokio::time::timeout(followup_budget(app, started), check).await {
        Ok(Ok(rows)) => draft_verification(
            &rows,
            &account.label,
            target,
            &expected,
            args.reply_to.filter(|id| Some(*id) != topic),
        ),
        Ok(Err(err)) => {
            app.rpc_error(account, &err);
            data["verification_error"] = crate::failure(&err)["error"].take();
            "unavailable"
        }
        Err(_) => "unavailable",
    };
    data["verification"] = json!(state);
    if state != "matched" {
        data["warning"] = json!(
            "Save acknowledged. Check draft list for this account, chat and topic before any further write. Do not retry automatically."
        );
    }
    Ok(Output::new(data))
}
fn reactions(a: &Send) -> Result<(Vec<e::Reaction>, Vec<String>)> {
    ensure!(
        a.file_path.is_none()
            && a.file_paths.is_none()
            && a.quote.is_none()
            && a.quote_offset.is_none()
            && a.parse_mode.is_none()
            && a.reply_to.is_none()
            && a.schedule_at.is_none()
            && a.upload_id.is_none()
            && a.silent != Some(true)
            && a.voice_note != Some(true)
            && a.clear_draft != Some(true)
            && a.link_preview != Some(false)
            && a.text.as_deref().is_none_or(str::is_empty)
            && a.file_mode.unwrap_or(FileMode::Auto) == FileMode::Auto,
        "INVALID_ARGUMENT: reaction cannot include send options"
    );
    let values: &[String] = match a.reaction.as_ref() {
        None => &[],
        Some(Either::First(s)) if s.trim().is_empty() => &[],
        Some(Either::First(s)) => std::slice::from_ref(s),
        Some(Either::Second(values)) => values.as_slice(),
    };
    if a.reply_story_id.is_some() {
        ensure!(
            a.big.is_none()
                && if a.remove_reaction == Some(true) {
                    a.reaction.is_none()
                } else {
                    values.len() == 1
                },
            "INVALID_ARGUMENT: use one story reaction or remove_reaction=true without big"
        );
    }
    ensure!(
        if values.is_empty() {
            a.big != Some(true)
        } else {
            a.remove_reaction != Some(true)
        },
        "INVALID_ARGUMENT: conflicting reaction options"
    );
    let mut labels = vec![];
    let mut result = vec![];
    for v in values {
        let label = v.trim();
        ensure!(!label.is_empty(), "INVALID_ARGUMENT: empty reaction");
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
        ensure!(
            labels.len() <= MAX_REACTIONS,
            "INVALID_ARGUMENT: too many reactions"
        );
    }
    Ok((result, labels))
}

async fn send_target(app: &App, account: &Account, args: &Send) -> Result<Target> {
    ensure!(
        args.reply_story_id.is_none() || app.enabled("people"),
        "TOOL_DISABLED: reply_story_id requires people"
    );
    Target::resolve(app, account, &args.chat, optional_id(args.topic_id)?).await
}

async fn react(app: &App, account: &Account, a: &Send) -> Result<Output> {
    let msg_id = optional_id(a.msg_id)?.context("INVALID_ARGUMENT: reaction requires msg_id")?;
    let (reaction, labels) = reactions(a)?;
    let removed = labels.is_empty();
    let big = a.big.unwrap_or_default();
    let target = send_target(app, account, a).await?;
    let p = target.peer;
    let msg = verified(app, account, p, msg_id, target.topic).await?;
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
    a: &Send,
    reply_to: Option<e::InputReplyTo>,
    (message, entities): Body,
    schedule_date: Option<i32>,
    mut media: Vec<e::InputMedia>,
) -> Result<(e::Updates, Vec<i64>)> {
    let peer = p.into();
    let silent = a.silent.unwrap_or_default();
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
                    no_webpage: a.link_preview == Some(false),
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
    reply_to: Option<i32>,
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
    let delivery_state = match scheduled {
        Some(true) => "scheduled",
        Some(false) => "sent",
        None => "unknown",
    };
    let mut data = json!({
        "sent":true, "account":account, "chat_id":target.cid, "topic_id":target.topic,
        "delivery_state":delivery_state,
        "reply_to":reply_to, "message_id":ids[0], "date":date.map(record::iso),
        "scheduled":scheduled, "draft_cleared":false,
    });
    if scheduled == Some(false) {
        add_link(&mut data, target.peer, target.topic, ids[0]);
    } else if scheduled == Some(true) {
        data["scheduled_id"] = json!(ids[0]);
        if ids.len() > 1 {
            data["scheduled_ids"] = json!(ids);
        }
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

pub(crate) async fn send(app: &App, account: &Account, args: &Send) -> Result<Output> {
    let started = Instant::now();
    if args.story_audience.is_some() {
        publish::validate(app, account, args)?;
    }
    let story = stories::validate(&account.label, args)?;
    if args.reaction.is_some() || args.remove_reaction == Some(true) {
        return match story {
            Some(id) => stories::react(app, account, args, id).await,
            None => react(app, account, args).await,
        };
    }
    ensure!(
        args.msg_id.is_none() && args.big != Some(true),
        "INVALID_ARGUMENT: msg_id and big require reactions"
    );
    let clear = args.clear_draft.unwrap_or_default();
    ensure!(
        !clear || app.enabled("draft"),
        "TOOL_DISABLED: clear_draft requires draft"
    );
    let reply = reply_to(args.reply_to, args.quote.as_deref(), args.quote_offset)?;
    let body = format_body(args.text.as_deref(), args.parse_mode);
    let paths = uploads::paths(args)?;
    ensure!(
        !paths.is_empty() || !body.0.is_empty(),
        "INVALID_ARGUMENT: text or file required"
    );
    let when = args.schedule_at.as_deref().map(schedule).transpose()?;
    validate_schedule(when, Utc::now().timestamp())?;
    let mut target = send_target(app, account, args).await?;
    if args.story_audience.is_some() {
        ensure!(
            target.cid == account.user_id,
            "PEER_MISMATCH: expected own account"
        );
        if args.upload_id.is_none() {
            publish::check_slot(app, account).await?;
        }
    }
    let reply = reply_header(app, account, reply, &mut target).await?;
    let (p, chat) = (target.peer, target.cid);
    let action = match paths.len() {
        _ if story.is_some() => "reply_story",
        0 => "send_message",
        1 => "send_file",
        _ => "send_album",
    };
    let (staged, _lease) = if paths.is_empty() {
        (uploads::Staged::default(), None)
    } else {
        if let Some(id) = story
            && args.upload_id.is_none()
        {
            stories::active(app, account, p, id).await?;
        }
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
    if args.story_audience.is_some() {
        let [media] = staged
            .media
            .try_into()
            .map_err(|_| anyhow::anyhow!("UPLOAD_FAILED: expected exactly one story attachment"))?;
        return app
            .audited(publish::publish(app, account, target, args, media, body))
            .await;
    }
    // The story may have expired or been deleted while uploading.
    let reply = match story {
        Some(id) => Some(stories::active(app, account, p, id).await?.into()),
        None => reply,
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
                args.reply_to,
                when,
                receipt,
                staged.videos,
            ))
        })
        .await?;
    if let Some(id) = story {
        data["reply_story_id"] = json!(id);
    }
    if clear {
        let budget = followup_budget(app, started);
        data["draft_cleared"] = json!(clear_after_send(app, account, target, budget).await);
    }
    Ok(Output::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Peer;
    #[test]
    fn quote_units_and_boundaries() {
        assert_eq!(quote_start("🚀abc abc", "abc", None).unwrap(), 2);
        assert_eq!(quote_start("🚀abc abc", "abc", Some(6)).unwrap(), 6);
        for bad in [1, 3, 10] {
            assert!(quote_start("🚀abc abc", "abc", Some(bad)).is_err());
        }
        assert!(reply_to(Some(8), Some("abc"), Some(-1)).is_err());
        assert!(serde_json::from_value::<Send>(json!({"chat":7,"quote_offset":false})).is_err());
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
    fn quoted_reply_preserves_thread_and_rebases_utf16_entities() -> Result<()> {
        let reply = reply_to(Some(30), Some("🚀go"), Some(5))?.unwrap();
        let mut h = header(Some(20), Some(reply.id)).unwrap();
        reply.quote.unwrap().apply(
            &mut h,
            "🚀go 🚀go!",
            &[
                t::MessageEntityBold {
                    offset: 2,
                    length: 10,
                }
                .into(),
                t::MessageEntityCustomEmoji {
                    offset: 5,
                    length: 2,
                    document_id: 7,
                }
                .into(),
                t::MessageEntityItalic {
                    offset: 0,
                    length: 4,
                }
                .into(),
            ],
        )?;
        assert_eq!((h.reply_to_msg_id, h.top_msg_id), (30, Some(20)));
        assert_eq!(h.quote_text.as_deref(), Some("🚀go"));
        assert_eq!(h.quote_offset, Some(5));
        assert_eq!(
            h.quote_entities,
            Some(vec![
                t::MessageEntityBold {
                    offset: 0,
                    length: 4
                }
                .into(),
                t::MessageEntityCustomEmoji {
                    offset: 0,
                    length: 2,
                    document_id: 7
                }
                .into(),
            ])
        );
        Ok(())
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
                Some(5),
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
        assert_eq!(queued["delivery_state"], "scheduled");
        assert_eq!(queued["scheduled_id"], 8);
        assert_eq!(queued["reply_to"], 5);
        assert!(queued["link"].is_null());
        assert_eq!(queued["schedule_at"], record::iso(42));
        assert!(data(Some(true), None)["link"].is_null());
        let unknown = data(None, Some(42));
        assert_eq!(unknown["delivery_state"], "unknown");
        assert!(unknown.get("scheduled_id").is_none());
        assert!(unknown["link"].is_null() && unknown["scheduled"].is_null());
        assert!(unknown["warning"].is_string());
        let immediate = data(Some(false), Some(42));
        assert_eq!(immediate["delivery_state"], "sent");
        assert!(immediate.get("scheduled_id").is_none());
        assert_eq!(immediate["link"], "https://t.me/c/10/8");
        assert_eq!(immediate["scheduled"], false);
        assert!(immediate["schedule_at"].is_null() && immediate["warning"].is_string());
    }

    pub(super) async fn offline() -> Result<(tempfile::TempDir, App, Account)> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [("TELEGRAM_EXPOSED_TOOLS".into(), "send,draft".into())].into(),
            &dir.path().join("offline.env"),
        )?;
        let app = App::start(cfg, true).await?;
        Ok((dir, app, Account::offline("default", 7)))
    }

    #[tokio::test]
    async fn unsynced_draft_list_returns_rows_without_caching_drafts_or_forums() -> Result<()> {
        use grammers_client::tl::{Deserializable, Serializable};

        let (_dir, app, account) = offline().await?;
        let channel = PeerId::channel(42).unwrap();
        let chat = channel.bot_api_dialog_id_unchecked();
        let raw = [
            0u32.to_bytes(),
            0u32.to_bytes(),
            channel.bare_id_unchecked().to_bytes(),
            String::new().to_bytes(),
            e::ChatPhoto::Empty.to_bytes(),
            123i32.to_bytes(),
        ]
        .concat();
        let mut forum = t::Channel::from_bytes(&raw).unwrap();
        forum.megagroup = true;
        forum.forum = true;
        let response: e::Updates = t::Updates {
            chats: vec![forum.into()],
            users: vec![],
            updates: vec![
                t::UpdateDraftMessage {
                    peer: t::PeerChannel {
                        channel_id: channel.bare_id_unchecked(),
                    }
                    .into(),
                    top_msg_id: Some(7),
                    saved_peer_id: None,
                    draft: t::DraftMessage {
                        no_webpage: false,
                        invert_media: false,
                        reply_to: None,
                        message: "private".into(),
                        entities: None,
                        media: None,
                        date: 123,
                        effect: None,
                        suggested_post: None,
                        rich_message: None,
                    }
                    .into(),
                }
                .into(),
            ],
            date: 123,
            seq: 1,
        }
        .into();
        let list = |sync| {
            draft_rows(
                &app,
                &account,
                Some(chat),
                None,
                sync,
                Instant::now(),
                response.clone(),
            )
        };
        let before = app.mirror.lock()?.total_changes();
        let rows = list(false)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["text"], "private");
        assert_eq!(rows[0]["topic_id"], 7);
        assert_eq!(app.mirror.lock()?.total_changes(), before);

        assert_eq!(list(true)?, rows);
        let db = app.mirror.lock()?;
        assert!(crate::sync::known_forum(&db, &account.label, chat)?);
        let text: String = db.query_row(
            "SELECT text FROM drafts WHERE account=? AND chat_id=? AND topic_id=7",
            rusqlite::params![account.label, chat],
            |r| r.get(0),
        )?;
        assert_eq!(text, "private");
        Ok(())
    }

    #[tokio::test]
    async fn draft_topic_needs_forum_evidence_for_this_account() -> Result<()> {
        let (_dir, app, account) = offline().await?;
        let peer = PeerId::channel(10).unwrap();
        let topic = |label: &str, reported, top| -> Result<_> {
            Ok(crate::sync::draft_topic(
                draft_forum(&app, label, peer, reported)?,
                top,
            ))
        };
        assert_eq!(topic(&account.label, None, Some(20))?, None);
        let chat = peer.bot_api_dialog_id_unchecked();
        cache_forums(
            &*app.mirror.lock()?,
            &account.label,
            &HashMap::from([(chat, true)]),
        )?;
        assert_eq!(topic(&account.label, None, None)?, Some(1));
        assert_eq!(topic(&account.label, None, Some(20))?, Some(20));
        assert_eq!(topic(&account.label, Some(false), Some(20))?, None);
        assert_eq!(topic("other", None, Some(20))?, None);
        let db = app.mirror.lock()?;
        cache_drafts(
            &db,
            &account.label,
            &[json!({"chat_id":chat,"text":"saved"})],
            false,
        )?;
        assert_eq!(
            db.query_row("SELECT topic_id FROM drafts", [], |row| row
                .get::<_, i32>(0))?,
            1
        );
        cache_drafts(
            &db,
            &account.label,
            &[json!({"chat_id":chat,"text":null})],
            false,
        )?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM drafts", [], |row| row
                .get::<_, i32>(0))?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn publication_cannot_silently_change_destinations_or_mix_actions() -> Result<()> {
        let (_dir, app, account) = offline().await?;
        let request = json!({"account":"default","chat":"me","file_path":"photo.jpg","story_audience":"contacts"});
        let parsed: Send = serde_json::from_value(request.clone())?;
        publish::validate(&app, &account, &parsed)?;
        for (field, value) in [
            ("account", Value::Null),
            ("chat", json!(7)),
            ("chat", json!("@someuser")),
            ("reply_story_id", json!(6)),
            ("msg_id", json!(6)),
            ("reply_to", json!(6)),
            ("topic_id", json!(7)),
            ("schedule_at", json!("2030-01-01")),
            ("file_path", Value::Null),
            ("file_path", json!("note.ogg")),
            ("file_mode", json!("document")),
            ("file_paths", json!(["a.jpg", "b.jpg"])),
            ("voice_note", json!(true)),
            ("reaction", json!("👍")),
            ("remove_reaction", json!(true)),
            ("clear_draft", json!(true)),
            ("quote", json!("quote")),
            ("silent", json!(true)),
        ] {
            let mut input = request.clone();
            input[field] = value;
            let args = serde_json::from_value(input)?;
            let err = send(&app, &account, &args).await.err().unwrap();
            assert_eq!(
                crate::failure(&err)["error"]["code"],
                "INVALID_ARGUMENT",
                "{field}"
            );
        }
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_profile_str(
            "TELEGRAM_EXPOSED_TOOLS=all\nTELEGRAM_ALLOWED_CHAT_IDS=7",
            &dir.path().join("offline.env"),
        )?;
        let restricted = App::start(cfg, true).await?;
        let err = send(&restricted, &account, &parsed).await.err().unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], "ACCESS_DENIED");
        for client in [&app, &restricted] {
            assert!(!client.config.data_dir.join("audit.jsonl").exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_writes_fail_before_resolving_an_uncached_chat() -> Result<()> {
        let (_dir, app, account) = offline().await?;
        for raw in [
            json!({"chat":8,"text":"x","topic_id":0}),
            json!({"chat":8,"text":"x","reply_to":-1}),
            json!({"chat":8,"text":"x","quote":"q"}),
            json!({"chat":8,"text":"x","reply_to":5,"quote_offset":2}),
            json!({"chat":8,"text":"x","reply_to":5,"quote":""}),
            json!({"chat":8,"text":"x","msg_id":5}),
            json!({"chat":8,"text":"x","big":true}),
            json!({"chat":8,"reaction":"👍","msg_id":0}),
            json!({"chat":8,"remove_reaction":true}),
            json!({"chat":8,"reaction":"👍","msg_id":4,"file_path":"a"}),
            json!({"chat":8,"reaction":"👍","msg_id":4,"clear_draft":true}),
            json!({"chat":8,"voice_note":true,"file_path":"clip.mp4"}),
            json!({"chat":8,"reply_story_id":4,"reaction":"👍"}),
            json!({"account":"default","chat":8,"reply_story_id":0,"remove_reaction":true}),
            json!({"account":"default","chat":8,"reply_story_id":4,"msg_id":4,"reaction":"👍"}),
            json!({"account":"default","chat":8,"reply_story_id":4,"big":true,"reaction":"👍"}),
            json!({"account":"default","chat":8,"reply_story_id":4,"reaction":"👍","text":"x"}),
            json!({"account":"default","chat":8,"reply_story_id":4,"reaction":"👍","file_path":"a.jpg"}),
            json!({"account":"default","chat":8,"reply_story_id":4,"file_mode":"document","file_path":"a.jpg"}),
            json!({"account":"default","chat":8,"reply_story_id":4,"file_paths":["a.jpg","b.jpg"]}),
        ] {
            let args = serde_json::from_value(raw)?;
            let err = send(&app, &account, &args).await.err().unwrap();
            assert_eq!(
                crate::failure(&err)["error"]["code"],
                "INVALID_ARGUMENT",
                "{args:?}"
            );
        }
        for raw in [
            json!({"chat":8,"text":"ignored"}),
            json!({"action":"list","chat":8,"reply_to":4}),
            json!({"action":"clear","chat":8,"parse_mode":"md"}),
            json!({"action":"save","text":"missing chat"}),
            json!({"action":"save","chat":8,"text":""}),
            json!({"action":"save","chat":8,"text":"x","reply_to":0}),
            json!({"action":"clear","chat":8,"topic_id":-1}),
        ] {
            let args = serde_json::from_value(raw)?;
            let err = draft(&app, &account, &args).await.err().unwrap();
            assert_eq!(
                crate::failure(&err)["error"]["code"],
                "INVALID_ARGUMENT",
                "{args:?}"
            );
        }
        assert!(!app.config.data_dir.join("audit.jsonl").exists());
        Ok(())
    }

    #[tokio::test]
    async fn story_replies_and_reactions_require_people_before_upload_or_write() -> Result<()> {
        let (_dir, app, account) = offline().await?;
        for mut raw in [
            json!({"text":"hello"}),
            json!({"file_path":"photo.jpg"}),
            json!({"file_path":"note.ogg","voice_note":true}),
            json!({"file_path":"clip.mp4"}),
            json!({"reaction":"👍"}),
            json!({"remove_reaction":true}),
        ] {
            raw["account"] = json!(account.label);
            raw["chat"] = json!(8);
            raw["reply_story_id"] = json!(27);
            let args = serde_json::from_value(raw)?;
            let err = send(&app, &account, &args).await.err().unwrap();
            assert_eq!(
                crate::failure(&err)["error"]["code"],
                "TOOL_DISABLED",
                "{args:?}"
            );
        }
        assert!(!app.config.data_dir.join("audit.jsonl").exists());
        Ok(())
    }

    #[test]
    fn acknowledged_draft_may_be_missing_or_replaced() {
        let target = Target::offline(PeerId::channel(10).unwrap(), Some(7));
        let check = |rows: &[Value]| draft_verification(rows, "work", target, "hello", Some(42));
        let mut row = json!({"account":"work","chat_id":target.cid,"topic_id":7,"text":"hello","reply_to":42});
        assert_eq!(check(&[]), "missing");
        assert_eq!(check(std::slice::from_ref(&row)), "matched");
        assert_eq!(check(&[row.clone(), row.clone()]), "ambiguous");
        for (field, value) in [
            ("account", json!("other")),
            ("chat_id", json!(10)),
            ("topic_id", json!(8)),
        ] {
            let mut other = row.clone();
            other[field] = value;
            assert_eq!(check(&[other]), "missing");
        }
        row["text"] = json!("edited on phone");
        assert_eq!(check(std::slice::from_ref(&row)), "changed");
        row["text"] = json!("hello");
        row["reply_to"] = json!(43);
        assert_eq!(check(&[row]), "changed");
    }

    #[tokio::test]
    async fn draft_save_and_clear_are_separate_audited_writes() -> Result<()> {
        let (_dir, app, account) = offline().await?;
        let destination = Draft {
            chat: Some(Peer::Name("me".into())),
            ..Default::default()
        };
        for args in [
            Draft {
                action: Some(DraftAction::Save),
                text: Some("<b>private draft</b>".into()),
                parse_mode: Some(Parse::Html),
                ..destination.clone()
            },
            Draft {
                action: Some(DraftAction::Clear),
                ..destination
            },
        ] {
            let err = app
                .audited(draft(&app, &account, &args))
                .await
                .err()
                .unwrap();
            assert_eq!(crate::failure(&err)["error"]["code"], "WRITE_UNCONFIRMED");
        }
        let log = std::fs::read_to_string(app.config.data_dir.join("audit.jsonl"))?;
        assert!(!log.contains("private draft"));
        let rows: Vec<Value> = log
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), 4);
        for (pair, action) in rows.as_chunks::<2>().0.iter().zip(["save", "clear"]) {
            assert_eq!(pair[0]["action"], action);
            assert_eq!(pair[0]["chat_id"], 7);
            assert_eq!(pair[0]["id"], pair[1]["id"]);
            assert_eq!(pair[1]["ok"], false);
        }
        Ok(())
    }

    #[tokio::test]
    async fn offline_dispatch_is_attempted_once_and_never_clears_the_draft() -> Result<()> {
        let (_dir, app, account) = offline().await?;
        let args =
            serde_json::from_value(json!({"chat":7,"text":"private body","clear_draft":true}))?;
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
        let (text, entities) = format_body(Some("🚀<b>go</b>"), Some(Parse::Html));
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
        assert_eq!(
            format_body(Some("<b>go</b>"), None),
            ("<b>go</b>".to_string(), None)
        );
        assert_eq!(
            format_body(Some("**go**"), Some(Parse::Md)),
            format_body(Some("**go**"), Some(Parse::Markdown))
        );
        for v in [0, -1] {
            assert!(optional_id(Some(v)).is_err())
        }
        for v in [json!(true), json!(2147483648u64)] {
            assert!(serde_json::from_value::<Send>(json!({"chat":7,"reply_to":v})).is_err());
        }
    }
    #[test]
    fn reactions_are_distinct_and_exclusive() -> Result<()> {
        let args = serde_json::from_value(
            json!({"chat":7,"reaction":["👍","👍","custom:10","custom: 010"]}),
        )?;
        let (reactions_sent, v) = reactions(&args)?;
        assert_eq!(v, ["👍", "custom:10"]);
        assert_eq!(
            reactions_sent,
            vec![
                e::Reaction::Emoji(t::ReactionEmoji {
                    emoticon: "👍".into()
                }),
                e::Reaction::CustomEmoji(t::ReactionCustomEmoji { document_id: 10 }),
            ]
        );
        for a in [
            json!({"chat":7,"reaction":[]}),
            json!({"chat":7,"reaction":" "}),
            json!({"chat":7,"remove_reaction":true}),
        ] {
            let (items, labels) = reactions(&serde_json::from_value(a)?)?;
            assert!(items.is_empty() && labels.is_empty());
        }
        for a in [
            json!({"chat":7,"reaction":"custom:0"}),
            json!({"chat":7,"reaction":"❤️","text":"hi"}),
            json!({"chat":7,"remove_reaction":true,"big":true}),
            json!({"chat":7,"remove_reaction":true,"reaction":"❤️"}),
            json!({"chat":7,"reaction":[" "]}),
        ] {
            assert!(reactions(&serde_json::from_value(a)?).is_err())
        }
        Ok(())
    }
}
