//! Single-account message history. Every mode passes through the same
//! peer/topic checks before enrichment, mirror ingestion or disclosure.
use crate::{Account, App, Output, record, session};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use grammers_client::{
    peer::{Peer, User},
    session::types::{PeerKind, PeerRef},
    tl::{enums as e, functions as f, types as t},
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

mod batch;
mod details;
mod pages;
#[cfg(test)]
mod tests;

const MAX_LIMIT: usize = 200;
const DEFAULT_LIMIT: usize = 30;
const MAX_CONTEXT: usize = 50;
const PAGE: usize = 100;
const MAX_SPECIAL_PAGES: usize = 5;

fn cid(p: PeerRef) -> i64 {
    p.id.bot_api_dialog_id_unchecked()
}

fn sent_at(m: &e::Message) -> Option<i32> {
    match m {
        e::Message::Message(x) => Some(x.date),
        e::Message::Service(x) => Some(x.date),
        e::Message::Empty(_) => None,
    }
}

fn id(v: &Value, allow_zero: bool) -> Result<Option<i32>> {
    if v.is_null() {
        return Ok(None);
    }
    let i = v
        .as_i64()
        .and_then(|n| i32::try_from(n).ok())
        .filter(|n| *n > 0 || (allow_zero && *n == 0))
        .context("INVALID_ARGUMENT: invalid Telegram message or topic ID")?;
    Ok(Some(i))
}

pub(crate) fn date(v: &Value, end: bool) -> Result<Option<i32>> {
    let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let dt = if let Ok(day) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        day.and_time(if end {
            chrono::NaiveTime::from_hms_opt(23, 59, 59).unwrap()
        } else {
            chrono::NaiveTime::MIN
        })
        .and_utc()
    } else if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        dt.to_utc()
    } else {
        s.parse::<NaiveDateTime>()
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f"))
            .context("INVALID_DATE: expected YYYY-MM-DD or ISO-8601")?
            .and_utc()
    };
    let seconds = dt.timestamp() + i64::from(!end && dt.timestamp_subsec_nanos() != 0);
    Ok(Some(
        seconds
            .try_into()
            .context("INVALID_DATE: outside Telegram date range")?,
    ))
}

fn includes(args: &Value, key: &str) -> bool {
    args["include"]
        .as_array()
        .is_some_and(|v| v.iter().any(|x| x == key))
}

fn tag(v: &str) -> Result<e::Reaction> {
    let value = v.trim();
    ensure!(
        !value.is_empty(),
        "INVALID_ARGUMENT: provide a single saved reaction tag"
    );
    if let Some(raw) = value.strip_prefix("custom:") {
        let document_id = raw
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|v| *v > 0)
            .context("INVALID_ARGUMENT: expected custom:<positive_document_id>")?;
        Ok(t::ReactionCustomEmoji { document_id }.into())
    } else {
        Ok(t::ReactionEmoji {
            emoticon: value.to_owned(),
        }
        .into())
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Window {
    before: Option<i32>,
    after: Option<i32>,
    from: Option<i32>,
    to: Option<i32>,
    topic: Option<i32>,
    ascending: bool,
    limit: usize,
}

impl Window {
    fn parse(a: &Value) -> Result<Self> {
        let before = id(&a["before_id"], true)?.filter(|x| *x != 0);
        let after = id(&a["after_id"], true)?;
        let from = date(&a["from_date"], false)?;
        let to = date(&a["to_date"], true)?;
        ensure!(
            from.zip(to).is_none_or(|(l, r)| l <= r),
            "INVALID_DATE: from_date must precede to_date"
        );
        Ok(Self {
            before,
            after,
            from,
            to,
            topic: id(&a["topic_id"], false)?,
            ascending: a["reverse"]
                .as_bool()
                .unwrap_or(after.is_some() && before.is_none()),
            limit: a["limit"]
                .as_i64()
                .unwrap_or(DEFAULT_LIMIT as i64)
                .clamp(1, MAX_LIMIT as i64) as usize,
        })
    }

    fn accepts(&self, mid: i32, date: i32) -> bool {
        mid > self.after.unwrap_or_default()
            && self.before.is_none_or(|n| mid < n)
            && self.from.is_none_or(|t| date >= t)
            && self.to.is_none_or(|t| date <= t)
    }
}

#[derive(Default)]
enum Mode {
    #[default]
    Ordinary,
    Scheduled,
    Calls,
    Comments(i32),
    Saved {
        source: Option<PeerRef>,
        tag: Option<e::Reaction>,
    },
}

impl Mode {
    fn special(&self) -> bool {
        matches!(self, Self::Calls | Self::Comments(_) | Self::Saved { .. })
    }
}

fn validate(a: &Value, batch: bool) -> Result<()> {
    let calls = a["kind"] == "calls";
    let comments = id(&a["comments_of"], false)?.is_some();
    let saved = !a["saved_peer"].is_null() || !a["saved_tag"].is_null();
    if let Some(v) = a["saved_tag"].as_str() {
        tag(v)?;
    }
    ensure!(
        (batch && a["chat"].is_null()) || (!batch && (!a["chat"].is_null() || calls)),
        "INVALID_ARGUMENT: provide one chat or chats/after_map, calls may omit chat"
    );
    if calls || comments || saved {
        ensure!(
            !batch
                && a["account"] != "all"
                && a["topic_id"].is_null()
                && a["ids"].is_null()
                && a["around_id"].is_null()
                && a["unread_only"] != true
                && a["reverse"] != true
                && a["query"].as_str().is_none_or(str::is_empty)
                && a["from_user"].is_null()
                && !(comments && saved)
                && (!(comments || saved) || a["kind"].as_str().unwrap_or("normal") == "normal")
                && !(calls && a["include"].as_array().is_some_and(|v| !v.is_empty())),
            "INVALID_ARGUMENT: special histories take one mode and account, ID or date bounds and limit. Calls do not support include"
        );
    }
    ensure!(
        a["ids"].is_null() || a["around_id"].is_null(),
        "INVALID_ARGUMENT: choose ids or around_id"
    );
    ensure!(
        a["unread_only"] != true
            || (a["ids"].is_null() && a["around_id"].is_null() && a["kind"] != "scheduled"),
        "INVALID_ARGUMENT: unread_only requires a history scan of delivered messages"
    );
    ensure!(
        a["kind"] != "scheduled" || !(includes(a, "read_by") || includes(a, "stats")),
        "INVALID_ARGUMENT: read_by and stats require delivered messages"
    );
    Ok(())
}

pub async fn run(app: &App, account: &Account, args: &Value) -> Result<Output> {
    validate(args, false)?;
    Ok(single(app, account, args).await?.0)
}

pub(crate) async fn multi(app: &App, label: &str, args: &Value) -> Result<Output> {
    validate(args, true)?;
    ensure!(
        label != "all" && args["account"] != "all",
        "INVALID_ARGUMENT: choose an account for each batch entry"
    );
    batch::run(app, label, args).await
}

struct Reader<'a> {
    started: Instant,
    app: &'a App,
    account: &'a Account,
    args: &'a Value,
    peer: Option<PeerRef>,
    from: Option<PeerRef>,
    mode: Mode,
    peers: HashMap<i64, Value>,
    data: Value,
    meta: Value,
    scanned: usize,
    truncated: bool,
}

impl<'a> Reader<'a> {
    fn new(app: &'a App, account: &'a Account, args: &'a Value) -> Self {
        Self {
            started: Instant::now(),
            app,
            account,
            args,
            peer: None,
            from: None,
            mode: Mode::Ordinary,
            peers: HashMap::new(),
            data: json!({}),
            meta: json!({}),
            scanned: 0,
            truncated: false,
        }
    }

    fn charge(&self, category: &str) -> Result<()> {
        self.app
            .charge(&self.account.label, category, self.peer.map(cid))
    }

    fn remember(&mut self, p: Peer) {
        if let Some(id) = p.id().bot_api_dialog_id() {
            let mut card = record::peer(&p);
            card["is_saved_messages"] = json!(id == self.account.user_id);
            self.peers.insert(id, card);
        }
    }

    async fn entities(&mut self, chats: Vec<e::Chat>, users: Vec<e::User>) -> Result<()> {
        session::warm(self.app, self.account, &chats, &users).await?;
        for chat in chats {
            self.remember(Peer::from_raw(&self.account.client, chat));
        }
        for user in users {
            if matches!(user, e::User::User(_)) {
                self.remember(Peer::User(User::from_raw(&self.account.client, user)));
            }
        }
        Ok(())
    }

    async fn discussion(&mut self, channel: PeerRef, post: i32) -> Result<()> {
        ensure!(
            channel.id.kind() == PeerKind::Channel,
            "INVALID_ARGUMENT: comments_of needs a broadcast channel"
        );
        self.charge("history")?;
        let e::messages::DiscussionMessage::Message(res) = self
            .account
            .client
            .invoke(&f::messages::GetDiscussionMessage {
                peer: channel.into(),
                msg_id: post,
            })
            .await?;
        let source = cid(channel);
        let broadcast = res.chats.iter().any(|c| {
            matches!(c, e::Chat::Channel(c) if c.broadcast && Some(c.id) == channel.id.bare_id())
        });
        ensure!(
            broadcast,
            "NO_DISCUSSION: broadcast channel missing from discussion"
        );
        let original = res
            .messages
            .iter()
            .any(|m| m.id() == post && record::chat_id(m) == Some(source));
        for m in res.messages.iter().rev() {
            let e::Message::Message(root) = m else {
                continue;
            };
            let group = record::signed(&root.peer_id);
            if group == source || root.id <= 0 || !discussion_source(root, source, post, original) {
                continue;
            }
            let Some(chat) = res.chats.iter().find(|c| {
                matches!(c, e::Chat::Channel(c) if c.megagroup && !c.broadcast && cid(PeerRef::from(c)) == group)
            }) else {continue};
            self.app.config.require(group, None)?;
            let peer = Peer::from_raw(&self.account.client, chat.clone())
                .to_ref()
                .await
                .map_err(anyhow::Error::from_boxed)?
                .context("NO_DISCUSSION: missing discussion group access hash")?;
            self.peer = Some(peer);
            self.mode = Mode::Comments(m.id());
            self.data = json!({"channel_id":source,"comments_of":post,"thread_id":m.id()});
            self.entities(res.chats, res.users).await?;
            return Ok(());
        }
        bail!("NO_DISCUSSION: no linked discussion thread was returned")
    }

    async fn prepare(&mut self, window: &mut Window) -> Result<()> {
        let a = self.args;
        if !a["chat"].is_null() {
            let p = session::resolve(self.app, self.account, &a["chat"]).await?;
            self.peer = Some(p);
            if window.topic.is_some()
                || !a["comments_of"].is_null()
                || a["kind"] == "calls"
                || !a["saved_peer"].is_null()
                || !a["saved_tag"].is_null()
            {
                self.app.config.require(cid(p), window.topic)?;
            }
        }
        if !a["from_user"].is_null() && a["from_user"].as_str().is_none_or(|s| !s.trim().is_empty())
        {
            self.from = Some(session::resolve(self.app, self.account, &a["from_user"]).await?);
        }
        if a["kind"] == "calls" {
            self.mode = Mode::Calls;
        } else if let Some(post) = id(&a["comments_of"], false)? {
            self.discussion(
                self.peer.context("INVALID_ARGUMENT: channel required")?,
                post,
            )
            .await?;
        } else if !a["saved_peer"].is_null() || !a["saved_tag"].is_null() {
            ensure!(
                self.peer.map(cid) == Some(self.account.user_id),
                "INVALID_ARGUMENT: saved_peer and saved_tag require Saved Messages (chat='me')"
            );
            let source = if a["saved_peer"].is_null() {
                None
            } else {
                let p = session::resolve(self.app, self.account, &a["saved_peer"]).await?;
                self.app.config.require(cid(p), None)?;
                self.data["saved_peer_id"] = json!(cid(p));
                Some(p)
            };
            self.mode = Mode::Saved {
                source,
                tag: a["saved_tag"].as_str().map(tag).transpose()?,
            };
        } else if a["kind"] == "scheduled" {
            self.mode = Mode::Scheduled;
        }
        if self.mode.special() {
            window.ascending = false;
        }
        self.data["chat_id"] = json!(self.peer.map(cid));
        Ok(())
    }

    fn serialize(&self, m: &e::Message, w: Window) -> Option<Value> {
        let actual = record::chat_id(m)?;
        if self.peer.is_some_and(|p| cid(p) != actual)
            || (self.peer.is_none() && !matches!(self.mode, Mode::Calls))
        {
            return None;
        }
        let date = sent_at(m)?;
        let chat = self.peers.get(&actual);
        let topic = record::topic_in(m, chat.is_some_and(|p| p["is_forum"] == true));
        if !w.accepts(m.id(), date)
            || w.topic.is_some_and(|t| Some(t) != topic)
            || !self.app.config.allows(actual, topic)
        {
            return None;
        }
        match self.mode {
            Mode::Calls
                if !self.app.config.allows(actual, None)
                    || !matches!(m,e::Message::Service(s) if matches!(s.action,e::MessageAction::PhoneCall(_))) =>
            {
                return None;
            }
            Mode::Comments(root) if m.id() == root || !in_discussion(m, root, actual) => {
                return None;
            }
            _ => {}
        }
        let row = record::contextual(m, chat, Some(self.account.user_id));
        if self.from.is_some_and(|p| row["sender_id"] != cid(p)) {
            return None;
        }
        if let Mode::Saved { source, tag } = &self.mode {
            if let Some(source) = source {
                let origin = row["saved_peer_id"]
                    .as_i64()
                    .or_else(|| row["forwarded_from"]["saved_from_peer"].as_i64());
                if origin != Some(cid(*source))
                    && !(origin.is_none()
                        && cid(*source) == actual
                        && row["forwarded_from"].is_null())
                {
                    return None;
                }
            }
            if let Some(tag) = tag
                && let Some(tags) = row["saved_tags"].as_array()
                && !tags.contains(&Value::String(record::reaction(tag)))
            {
                return None;
            }
        }
        // By-ID and scheduled RPCs have no query or media filters.
        if (matches!(self.mode, Mode::Scheduled)
            || !self.args["ids"].is_null()
            || !self.args["around_id"].is_null())
            && self.args["query"].as_str().is_some_and(|q| {
                !row["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&q.to_lowercase())
            })
        {
            return None;
        }
        if !self.args["ids"].is_null()
            || !self.args["around_id"].is_null()
            || self.args["kind"] == "pinned"
        {
            let matches = match self.args["kind"].as_str() {
                Some("pinned") => row["pinned"] == true,
                Some("photos") => row["media"]["type"] == "photo",
                Some("files") => row["media"]["type"] == "document",
                Some("voice") => {
                    matches!(row["media"]["type"].as_str(), Some("voice" | "video_note"))
                }
                Some("links") => row["links"].as_array().is_some_and(|v| !v.is_empty()),
                _ => true,
            };
            if !matches {
                return None;
            }
        }
        Some(row)
    }

    async fn finish(mut self, mut rows: Vec<Value>) -> Result<(Output, Value)> {
        let title = self
            .peer
            .and_then(|p| self.peers.get(&cid(p)))
            .map(|p| p["title"].clone())
            .unwrap_or_default();
        self.details(&mut rows).await?;
        if !matches!(self.mode, Mode::Scheduled) {
            if self.args["sync_to_db"] != false {
                let mut ids: HashSet<_> =
                    rows.iter().filter_map(|m| m["chat_id"].as_i64()).collect();
                if !matches!(self.mode, Mode::Calls)
                    && let Some(p) = self.peer
                {
                    ids.insert(cid(p));
                }
                for id in ids {
                    if let Some(chat) = self.peers.get(&id) {
                        self.app.mirror.upsert_chat(&self.account.label, chat)?;
                    }
                }
                if !rows.is_empty() {
                    self.app
                        .mirror
                        .upsert_snapshot(&self.account.label, &rows, self.started)?;
                }
            }
            if self.app.config.flag("TELEGRAM_INCLUDE_TRANSCRIPTS", true)
                && !matches!(self.mode, Mode::Calls)
            {
                for row in &mut rows {
                    if !row["media"].is_null() {
                        crate::speech::enrich(self.app, self.account, row, self.args).await;
                    }
                }
            }
        }
        for row in &mut rows {
            project(row, self.args);
        }
        self.meta["returned"] = json!(rows.len());
        // Account-wide call pages and topic filtering may have examined
        // private messages. Batch summaries consume this scoped count too.
        self.meta["scanned"] = json!(if self.app.config.restricted() {
            rows.len()
        } else {
            self.scanned
        });
        self.meta["truncated"] = json!(self.truncated);
        self.data["messages"] = Value::Array(rows);
        Ok((Output::new(self.data).with_meta(self.meta), title))
    }
}

fn discussion_source(m: &t::Message, channel: i64, post: i32, original: bool) -> bool {
    let Some(e::MessageFwdHeader::Header(h)) = &m.fwd_from else {
        return original;
    };
    if let Some(peer) = &h.saved_from_peer {
        return record::signed(peer) == channel && h.saved_from_msg_id == Some(post);
    }
    h.from_id.as_ref().map(record::signed) == Some(channel) && h.channel_post == Some(post)
}

fn in_discussion(m: &e::Message, root: i32, chat: i64) -> bool {
    let Some(e::MessageReplyHeader::Header(h)) = record::reply(m) else {
        return false;
    };
    if let Some(top) = h.reply_to_top_id {
        return top == root;
    }
    h.reply_to_msg_id == Some(root)
        && h.reply_to_peer_id
            .as_ref()
            .is_none_or(|peer| record::signed(peer) == chat)
}

fn project(row: &mut Value, args: &Value) {
    if let Some(obj) = row.as_object_mut() {
        if !includes(args, "reactions") {
            obj.remove("reactions");
            obj.remove("recent_reactions");
        }
        if !includes(args, "buttons") {
            obj.remove("buttons");
            obj.remove("keyboard");
        }
    }
}

async fn single(app: &App, account: &Account, args: &Value) -> Result<(Output, Value)> {
    let mut window = Window::parse(args)?;
    let mut reader = Reader::new(app, account, args);
    reader.prepare(&mut window).await?;
    if let Some(p) = reader.peer
        && !args["after_map"].is_null()
        && window.after.is_none()
    {
        batch::apply_after(&mut reader, p, &mut window).await?;
    }
    let rows = if let Some(ids) = args["ids"].as_array() {
        reader.ids(ids, window).await?
    } else if let Some(center) = id(&args["around_id"], false)? {
        reader.meta["order"] = json!("asc");
        reader.context(center, window).await?
    } else {
        reader.history(window).await?
    };
    reader.finish(rows).await
}
