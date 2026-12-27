use super::{Value, constructor, e, flag, iso, json, name, signed, t, text};
use std::collections::HashSet;
use url::{Host, Url};

#[derive(Default)]
struct Links {
    keys: HashSet<String>,
    urls: Vec<String>,
}

impl Links {
    fn add(&mut self, input: &str, auto: bool) {
        let cleaned = text(input);
        let s = cleaned.trim();
        if s.is_empty() {
            return;
        }
        let bare = !s.contains("://");
        let url = if bare {
            Url::parse(&format!("https://{s}"))
        } else {
            Url::parse(s)
        };
        let key = match url {
            Ok(u) if matches!(u.scheme(), "http" | "https") => {
                if auto
                    && bare
                    && (matches!(u.host(), Some(Host::Ipv4(_) | Host::Ipv6(_)))
                        || (!s.contains('/')
                            && u.host_str().is_some_and(|host| host.ends_with(".md"))))
                {
                    return;
                }
                u[url::Position::BeforeUsername..].to_string()
            }
            _ => s.to_owned(),
        };
        if self.keys.insert(key) {
            self.urls.push(s.to_owned());
        }
    }
}

pub(super) fn extract(row: &mut Value, original: &str, entities: &[e::MessageEntity]) {
    use e::MessageEntity as E;
    // Offsets refer to the unmodified UTF-16 text, even when controls are removed.
    let utf16: Vec<_> = original.encode_utf16().collect();
    let part = |offset: i32, length: i32| -> String {
        let start = offset as usize;
        let end = offset.saturating_add(length) as usize;
        utf16
            .get(start..end)
            .and_then(|s| String::from_utf16(s).ok())
            .map(|s| text(&s))
            .unwrap_or_default()
    };
    let mut links = Links::default();
    let mut code = vec![];
    let mut anchors = vec![];
    let mut emojis = vec![];
    for ent in entities {
        match ent {
            E::TextUrl(v) => {
                links.add(&v.url, false);
                anchors.push(json!({"text":part(v.offset,v.length),"url":text(&v.url)}));
            }
            E::Url(v) => links.add(&part(v.offset, v.length), true),
            E::Code(v) => {
                code.push(json!({"text":part(v.offset,v.length),"language":"","inline":true}))
            }
            E::Pre(v) => code.push(
                json!({"text":part(v.offset,v.length),"language":name(&v.language),"inline":false}),
            ),
            E::CustomEmoji(v) => {
                emojis.push(json!({"document_id":v.document_id,"alt":part(v.offset,v.length)}))
            }
            _ => {}
        }
    }
    if let Some(preview) = row["media"]["url"].as_str() {
        links.add(preview, false);
    }
    row["links"] = json!(links.urls);
    row["custom_emojis"] = Value::Array(emojis);
    if !code.is_empty() {
        row["code"] = Value::Array(code);
    }
    if !anchors.is_empty() {
        row["anchors"] = Value::Array(anchors);
    }
}

pub(crate) fn reaction(r: &e::Reaction) -> String {
    match r {
        e::Reaction::Emoji(x) => text(&x.emoticon),
        e::Reaction::CustomEmoji(x) => format!("custom:{}", x.document_id),
        e::Reaction::Paid => "paid".into(),
        e::Reaction::Empty => "unknown".into(),
    }
}

pub(crate) fn reactions(row: &mut Value, r: &t::MessageReactions) {
    let counts: Vec<_> = r
        .results
        .iter()
        .map(|e::ReactionCount::Count(item)| {
            let mut entry = json!({"emoji":reaction(&item.reaction),"count":item.count});
            flag(&mut entry, "chosen", item.chosen_order.is_some());
            entry
        })
        .collect();
    if r.reactions_as_tags {
        row["saved_tags"] = Value::Array(counts.iter().map(|c| c["emoji"].clone()).collect());
    }
    row["reactions"] = Value::Array(counts);
    let recent:Vec<_>=r.recent_reactions.iter().flatten().map(|e::MessagePeerReaction::Reaction(v)|{
        let mut entry=json!({"peer_id":signed(&v.peer_id),"emoji":reaction(&v.reaction),"date":iso(v.date)});
        flag(&mut entry,"my",v.my);
        flag(&mut entry,"big",v.big);
        flag(&mut entry,"unread",v.unread);
        entry
    }).collect();
    if !recent.is_empty() {
        row["recent_reactions"] = Value::Array(recent);
    }
}

fn inline(e::KeyboardInlineButton::Button(b): &e::KeyboardInlineButton) -> Value {
    use e::InlineButtonType as B;
    let mut entry = json!({"text":name(&b.text)});
    match &b.r#type {
        B::Url(x) => entry["url"] = json!(text(&x.url)),
        B::UrlAuth(x) => entry["url"] = json!(text(&x.url)),
        B::WebView(x) => entry["url"] = json!(text(&x.url)),
        B::Callback(x) => match std::str::from_utf8(&x.data) {
            Ok(s) => entry["callback_data"] = json!(s),
            Err(_) => entry["callback_hex"] = json!(hex::encode(&x.data)),
        },
        _ => {}
    }
    entry
}

fn reply(e::KeyboardButton::Button(b): &e::KeyboardButton) -> Value {
    let label = constructor(&b.r#type);
    let mut entry = json!({"text":name(&b.text),"type":label.trim_start_matches("ButtonType")});
    if let e::ButtonType::SimpleWebView(x) = &b.r#type {
        entry["url"] = json!(text(&x.url));
    }
    entry
}

pub(super) fn buttons(row: &mut Value, markup: &e::ReplyMarkup) {
    let (kind, buttons): (&str, Vec<Value>) = match markup {
        e::ReplyMarkup::ReplyInlineMarkup(x) => (
            "inline",
            x.rows
                .iter()
                .map(|e::KeyboardInlineButtonRow::Row(r)| {
                    Value::Array(r.buttons.iter().map(inline).collect())
                })
                .collect(),
        ),
        e::ReplyMarkup::ReplyKeyboardMarkup(x) => (
            "reply",
            x.rows
                .iter()
                .map(|e::KeyboardButtonRow::Row(r)| {
                    Value::Array(r.buttons.iter().map(reply).collect())
                })
                .collect(),
        ),
        _ => return,
    };
    row["keyboard"] = json!(kind);
    row["buttons"] = Value::Array(buttons);
}
