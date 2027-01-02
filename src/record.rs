//! Compact records shared by live Telegram reads, updates and the mirror.
use chrono::{DateTime, SecondsFormat};
use grammers_client::{
    message::Message,
    peer::Peer,
    session::types::PeerId,
    tl::{self, enums as e, types as t},
};
use serde_json::{Value, json};

mod entities;
mod media;
pub(crate) use entities::{reaction, reactions};
pub(crate) use media::attachment_fields;

pub(crate) fn iso(seconds: i32) -> String {
    DateTime::from_timestamp(i64::from(seconds), 0)
        .expect("all TL dates fit in chrono")
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn text(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\0'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f'..='\u{9f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).collect()
}

pub fn name(s: &str) -> String {
    text(s)
        .replace(['\r', '\n'], " ")
        .trim()
        .chars()
        .take(200)
        .collect()
}

fn optional(row: &mut Value, key: &str, value: Option<impl Into<Value>>) {
    if let Some(v) = value {
        row[key] = v.into();
    }
}

fn flag(row: &mut Value, key: &str, enabled: bool) {
    if enabled {
        row[key] = Value::Bool(true);
    }
}

pub(crate) fn story_audience(item: &t::StoryItem) -> Option<&'static str> {
    use crate::catalog::StoryAudience;
    match (
        item.public,
        item.contacts,
        item.close_friends,
        item.selected_contacts,
    ) {
        (true, false, false, false) => Some(StoryAudience::Everyone.as_str()),
        (false, true, false, false) => Some(StoryAudience::Contacts.as_str()),
        (false, false, true, false) => Some(StoryAudience::CloseFriends.as_str()),
        (false, false, false, true) => Some("selected_contacts"),
        _ => None,
    }
}

pub(crate) fn signed(peer: &e::Peer) -> i64 {
    PeerId::from(peer.clone()).bot_api_dialog_id_unchecked()
}

pub(crate) fn chat_id(m: &e::Message) -> Option<i64> {
    match m {
        e::Message::Message(m) => Some(signed(&m.peer_id)),
        e::Message::Service(m) => Some(signed(&m.peer_id)),
        e::Message::Empty(_) => None,
    }
}

fn channel_id(id: i64) -> Option<i64> {
    PeerId::channel(id)?.bot_api_dialog_id()
}

pub fn peer(p: &Peer) -> Value {
    let id = p.id().bot_api_dialog_id();
    // Grammers' username() only reads the legacy single-name field.
    let aliases = match p {
        Peer::User(u) => match &u.raw {
            e::User::User(x) => x.usernames.as_deref(),
            _ => None,
        },
        Peer::Channel(c) => c.raw.usernames.as_deref(),
        Peer::Group(g) => match &g.raw {
            e::Chat::Channel(c) => c.usernames.as_deref(),
            _ => None,
        },
        _ => None,
    };
    let username = p
        .username()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            aliases?.iter().find_map(|e::Username::Username(x)| {
                (x.active && !x.expired && !x.username.is_empty()).then_some(x.username.as_str())
            })
        })
        .map(name);
    let mut title = match p {
        Peer::User(u) => name(&u.full_name()),
        _ => name(p.name().unwrap_or_default()),
    };
    if title.is_empty() {
        title = username
            .clone()
            .unwrap_or_else(|| id.unwrap_or_default().to_string());
    }
    let kind = match p {
        Peer::User(u) if u.is_bot() => "bot",
        Peer::User(_) => "user",
        Peer::Group(g) if g.is_megagroup() => "supergroup",
        Peer::Group(_) => "group",
        Peer::Channel(_) => "channel",
        Peer::Community(_) => "community",
    };
    let mut row = json!({
        "id":id, "type":kind, "chat_type":kind, "title":title, "username":username,
        "bot":kind=="bot", "is_bot":kind=="bot", "is_forum":false, "is_monoforum":false,
        "is_saved_messages":matches!(p, Peer::User(u) if u.is_self())
    });
    let channel = match p {
        Peer::Channel(c) => Some(&c.raw),
        Peer::Group(g) => match &g.raw {
            e::Chat::Channel(c) => Some(c),
            e::Chat::Chat(c) => {
                flag(&mut row, "left", c.left);
                flag(&mut row, "deactivated", c.deactivated);
                row["participants_count"] = json!(c.participants_count);
                let migrated = match &c.migrated_to {
                    Some(e::InputChannel::Channel(x)) => channel_id(x.channel_id),
                    Some(e::InputChannel::FromMessage(x)) => channel_id(x.channel_id),
                    _ => None,
                };
                optional(&mut row, "migrated_to", migrated);
                None
            }
            e::Chat::Forbidden(_) | e::Chat::ChannelForbidden(_) => {
                row["left"] = json!(true);
                None
            }
            _ => None,
        },
        _ => None,
    };
    if let Some(c) = channel {
        row["is_forum"] = json!(c.forum);
        row["is_monoforum"] = json!(c.monoforum);
        flag(&mut row, "left", c.left);
        optional(&mut row, "participants_count", c.participants_count);
    }
    row
}

pub(crate) fn reply(m: &e::Message) -> Option<&e::MessageReplyHeader> {
    match m {
        e::Message::Message(m) => m.reply_to.as_ref(),
        e::Message::Service(m) => m.reply_to.as_ref(),
        e::Message::Empty(_) => None,
    }
}

/// A discussion can have a top ID without being a forum. Only a verified
/// forum peer lets us interpret an unmarked message as General.
pub fn topic_in(m: &e::Message, forum: bool) -> Option<i32> {
    if let e::Message::Service(s) = m
        && matches!(s.action, e::MessageAction::TopicCreate(_))
    {
        return Some(s.id);
    }
    if let Some(e::MessageReplyHeader::Header(h)) = reply(m) {
        if h.forum_topic {
            // A cross-chat reply's immediate message ID belongs to another
            // namespace. Only the local top ID can identify this topic.
            if h.reply_to_top_id.is_none()
                && h.reply_to_peer_id
                    .as_ref()
                    .is_some_and(|p| Some(signed(p)) != chat_id(m))
            {
                return None;
            }
            return h.reply_to_top_id.or(h.reply_to_msg_id).filter(|id| *id > 0);
        }
        if forum && h.reply_to_top_id.is_some() {
            return h.reply_to_top_id.filter(|id| *id > 0);
        }
    }
    (forum && !matches!(m, e::Message::Empty(_))).then_some(1)
}

pub fn topic(m: &e::Message) -> Option<i32> {
    topic_in(m, false)
}

// The first word of a boxed TL value identifies its constructor. Keep only
// the name for unsupported media/actions, never the object's private fields.
fn constructor(value: &impl tl::Serializable) -> String {
    let mut id = None;
    value.serialize(&mut |chunk| {
        if id.is_none() {
            id = chunk.try_into().ok().map(u32::from_le_bytes);
        }
    });
    let mut label = tl::name_for_id(id.unwrap_or_default()).to_owned();
    if let Some(first) = label.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    label
}

fn action(action: &e::MessageAction) -> Value {
    use e::MessageAction as A;
    match action {
        A::PhoneCall(x) => {
            json!({"type":"phone_call","duration":x.duration,"video":x.video,"reason":x.reason.as_ref().map(constructor)})
        }
        A::TopicCreate(x) => json!({"type":"topic_create","title":name(&x.title)}),
        A::TopicEdit(x) => {
            let mut row = json!({"type":"topic_edit"});
            optional(&mut row, "title", x.title.as_deref().map(name));
            optional(&mut row, "closed", x.closed);
            optional(&mut row, "hidden", x.hidden);
            row
        }
        A::PinMessage => json!({"type":"pin_message"}),
        _ => {
            let mut row = json!({"type":constructor(action)});
            match action {
                A::SetMessagesTtl(x) => {
                    row["period"] = json!(x.period);
                    optional(&mut row, "auto_setting_from", x.auto_setting_from);
                }
                A::ChatCreate(x) => {
                    row["title"] = json!(name(&x.title));
                    row["users"] = json!(x.users);
                }
                A::ChatEditTitle(x) => row["title"] = json!(name(&x.title)),
                A::ChannelCreate(x) => row["title"] = json!(name(&x.title)),
                A::ChannelMigrateFrom(x) => row["title"] = json!(name(&x.title)),
                A::ChatMigrateTo(x) => row["channel_id"] = json!(x.channel_id),
                A::ChatAddUser(x) => row["users"] = json!(x.users),
                A::ChatDeleteUser(x) => row["user_id"] = json!(x.user_id),
                A::ChatJoinedByLink(x) => row["inviter_id"] = json!(x.inviter_id),
                A::InviteToGroupCall(x) => row["users"] = json!(x.users),
                A::GiftPremium(x) => {
                    row["days"] = json!(x.days);
                    row["amount"] = json!(x.amount);
                    row["currency"] = json!(name(&x.currency));
                }
                _ => {}
            }
            row
        }
    }
}

fn forward(h: &t::MessageFwdHeader) -> Value {
    let mut row = json!({"date":iso(h.date)});
    optional(&mut row, "from_id", h.from_id.as_ref().map(signed));
    optional(&mut row, "from_name", h.from_name.as_deref().map(name));
    optional(&mut row, "channel_post", h.channel_post);
    optional(&mut row, "post_author", h.post_author.as_deref().map(name));
    optional(
        &mut row,
        "saved_from_peer",
        h.saved_from_peer.as_ref().map(signed),
    );
    optional(&mut row, "saved_from_msg_id", h.saved_from_msg_id);
    row
}

fn message_fields(row: &mut Value, m: &t::Message) {
    row["text"] = json!(text(&m.message));
    row["media"] = m
        .media
        .as_ref()
        .map(|media| media::info(media, m.ttl_period.unwrap_or(0) > 0))
        .unwrap_or_default();
    row["views"] = json!(m.views);
    row["forwards"] = json!(m.forwards);
    row["pinned"] = json!(m.pinned);
    if !row["media"].is_null() {
        flag(row, "media_unread", m.media_unread);
    }
    if !m.edit_hide {
        optional(row, "edit_date", m.edit_date.map(iso));
    }
    optional(row, "grouped_id", m.grouped_id);
    optional(row, "sender", m.post_author.as_deref().map(name));
    optional(row, "post_author", m.post_author.as_deref().map(name));
    if let Some(e::MessageReplies::Replies(r)) = &m.replies
        && r.comments
    {
        row["comments_count"] = json!(r.replies);
        optional(row, "discussion_chat_id", r.channel_id.and_then(channel_id));
    }
    if let Some(e::MessageFwdHeader::Header(h)) = &m.fwd_from {
        row["forwarded_from"] = forward(h);
    }
    entities::extract(row, &m.message, m.entities.as_deref().unwrap_or_default());
    if let Some(markup) = &m.reply_markup {
        entities::buttons(row, markup);
    }
}

pub(crate) fn contextual(m: &e::Message, chat: Option<&Value>, self_id: Option<i64>) -> Value {
    let Some(cid) = chat_id(m) else {
        return Value::Null;
    };
    let chat = chat.filter(|c| c["id"] == cid);
    let tid = topic_in(m, chat.is_some_and(|c| c["is_forum"] == true));
    let mut row = json!({
        "id":m.id(),"chat_id":cid,"sender":"","sender_username":null,
        "text":"","reply_to":null,"topic_id":tid,"media":null,"links":[],"custom_emojis":[],
        "views":null,"forwards":null,"reactions":[],"buttons":[]
    });
    let (date, out, from, saved, mentioned, ttl, reaction_data) = match m {
        e::Message::Empty(_) => return Value::Null,
        e::Message::Message(x) => {
            message_fields(&mut row, x);
            flag(&mut row, "from_scheduled", x.from_scheduled);
            (
                x.date,
                x.out,
                &x.from_id,
                &x.saved_peer_id,
                x.mentioned,
                x.ttl_period,
                &x.reactions,
            )
        }
        e::Message::Service(x) => {
            row["action"] = action(&x.action);
            (
                x.date,
                x.out,
                &x.from_id,
                &x.saved_peer_id,
                x.mentioned,
                x.ttl_period,
                &x.reactions,
            )
        }
    };
    let sender = from.as_ref().map(signed).or(match m {
        // A broadcast post without a separate sender is published by the
        // channel. A signature is display text, never an author's user ID.
        e::Message::Message(x) if x.post && matches!(x.peer_id, e::Peer::Channel(_)) => Some(cid),
        e::Message::Service(x) if x.post && matches!(x.peer_id, e::Peer::Channel(_)) => Some(cid),
        _ if cid > 0 && out => self_id,
        _ if cid > 0 => Some(cid),
        _ => None,
    });
    row["sender_id"] = json!(sender);
    row["date"] = json!(iso(date));
    row["date_utc"] = row["date"].clone();
    row["out"] = json!(out);
    flag(&mut row, "mentioned", mentioned);
    optional(&mut row, "ttl_period", ttl);
    optional(&mut row, "saved_peer_id", saved.as_ref().map(signed));
    if let Some(e::MessageReactions::Reactions(r)) = reaction_data {
        reactions(&mut row, r);
    }
    match reply(m) {
        Some(e::MessageReplyHeader::Header(h)) => {
            optional(
                &mut row,
                "reply_to_peer_id",
                h.reply_to_peer_id.as_ref().map(signed),
            );
            if !h.forum_topic || h.reply_to_top_id.is_some() {
                row["reply_to"] = json!(h.reply_to_msg_id);
            }
            optional(&mut row, "reply_quote", h.quote_text.as_deref().map(text));
        }
        Some(e::MessageReplyHeader::MessageReplyStoryHeader(h)) => {
            row["reply_story_id"] = json!(h.story_id);
            row["reply_story_peer_id"] = json!(signed(&h.peer));
        }
        _ => {}
    }
    if let Some(channel) = PeerId::from_bot_api_dialog_id(cid)
        .filter(|id| id.kind() == grammers_client::session::types::PeerKind::Channel)
    {
        let path = chat
            .and_then(|c| c["username"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("c/{}", channel.bare_id_unchecked()));
        let thread = tid
            .filter(|t| *t > 1)
            .map(|t| format!("{t}/"))
            .unwrap_or_default();
        row["link"] = json!(format!("https://t.me/{path}/{thread}{}", m.id()));
    }
    row
}

pub fn raw(m: &e::Message) -> Value {
    contextual(m, None, None)
}

pub fn message(m: &Message) -> Value {
    if matches!(m.raw, e::Message::Empty(_)) {
        return Value::Null;
    }
    let chat = m.peer().map(peer);
    let sender = m.sender().map(peer);
    let mut row = contextual(
        &m.raw,
        chat.as_ref(),
        sender.as_ref().and_then(|s| s["id"].as_i64()),
    );
    if let Some(sender) = sender {
        row["sender"] = sender["title"].clone();
        row["sender_username"] = sender["username"].clone();
    }
    row
}

#[cfg(test)]
pub(crate) mod tests;
