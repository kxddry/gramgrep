use super::{Value, constructor, e, flag, iso, json, name, optional, signed, t, text};
use std::collections::HashMap;

fn rich(e::TextWithEntities::Entities(value): &e::TextWithEntities) -> String {
    text(&value.text)
}

fn token(option: &[u8]) -> String {
    match std::str::from_utf8(option) {
        Ok(s)
            if !s.is_empty()
                && !s.starts_with("hex:")
                && !s.chars().any(char::is_control)
                && text(s) == s =>
        {
            s.to_owned()
        }
        _ => format!("hex:{}", hex::encode(option)),
    }
}

fn poll(m: &t::MessageMediaPoll) -> Value {
    let e::Poll::Poll(p) = &m.poll;
    let e::PollResults::Results(r) = &m.results;
    let votes: HashMap<_, _> = r
        .results
        .iter()
        .flatten()
        .map(|e::PollAnswerVoters::Voters(v)| (v.option.as_slice(), v))
        .collect();
    let answers: Vec<_> = p
        .answers
        .iter()
        .filter_map(|a| {
            let e::PollAnswer::Answer(a) = a else {
                return None;
            };
            let mut row = json!({"text":rich(&a.text),"option":token(&a.option)});
            if let Some(v) = votes.get(a.option.as_slice()) {
                optional(&mut row, "voters", v.voters);
                if !r.min || v.chosen {
                    row["chosen"] = json!(v.chosen);
                }
                flag(&mut row, "correct", v.correct);
            }
            Some(row)
        })
        .collect();
    let mut row = json!({"type":"poll","question":rich(&p.question),"answers":answers,"closed":p.closed,"quiz":p.quiz});
    flag(&mut row, "multiple_choice", p.multiple_choice);
    optional(&mut row, "total_voters", r.total_voters);
    optional(&mut row, "solution", r.solution.as_deref().map(text));
    row
}

fn todo(m: &t::MessageMediaToDo) -> Value {
    let e::TodoList::List(list) = &m.todo;
    let done: HashMap<_, _> = m
        .completions
        .iter()
        .flatten()
        .map(|e::TodoCompletion::Completion(c)| (c.id, c))
        .collect();
    let items:Vec<_>=list.list.iter().map(|e::TodoItem::Item(task)|{
        let mut row=json!({"id":task.id,"text":rich(&task.title),"completed":done.contains_key(&task.id)});
        if let Some(c)=done.get(&task.id) {
            row["completed_by"]=json!(signed(&c.completed_by));
            row["completed_at"]=json!(iso(c.date));
        }
        row
    }).collect();
    json!({"type":"todo","title":rich(&list.title),"items":items,"others_can_append":list.others_can_append,"others_can_complete":list.others_can_complete})
}

enum DocumentView {
    History { temporary: bool },
    Attachment,
}

fn document_fields(
    row: &mut Value,
    m: &t::MessageMediaDocument,
    doc: &t::Document,
    view: DocumentView,
) {
    use e::DocumentAttribute as A;
    let mut sticker = None;
    let mut animated = false;
    let mut video: Option<&t::DocumentAttributeVideo> = None;
    let mut audio: Option<&t::DocumentAttributeAudio> = None;
    let mut image = None;
    // A round video can carry a separate audio track in either attribute order.
    for attr in &doc.attributes {
        match attr {
            A::Filename(f) => row["filename"] = json!(name(&f.file_name)),
            A::Sticker(s) => sticker = Some(s),
            A::Animated => animated = true,
            A::Video(v) if video.is_none() || v.round_message => video = Some(v),
            A::Audio(a) if audio.is_none() || a.voice => audio = Some(a),
            A::ImageSize(i) => image = Some((i.w, i.h)),
            _ => {}
        }
    }
    let mime = doc
        .mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let kind = if sticker.is_some() {
        "sticker"
    } else if animated {
        "animation"
    } else if m.round || video.is_some_and(|v| v.round_message) {
        "video_note"
    } else if m.video || video.is_some() {
        "video"
    } else if m.voice || audio.is_some_and(|a| a.voice) {
        "voice"
    } else if audio.is_some() {
        "audio"
    } else if mime == "image/gif" {
        "animation"
    } else if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else {
        "document"
    };
    row["type"] = json!(kind);
    if let Some((w, h)) = video.map(|v| (v.w, v.h)).or(image) {
        row["width"] = json!(w);
        row["height"] = json!(h);
    }
    if let Some(v) = video {
        row["duration"] = json!(v.duration);
    } else if let Some(a) = audio {
        row["duration"] = match view {
            DocumentView::History { .. } => json!(a.duration),
            DocumentView::Attachment => json!(f64::from(a.duration)),
        };
    }
    let temporary = match view {
        DocumentView::History { temporary } => {
            row["mime"] = json!(name(&doc.mime_type));
            row["size"] = json!(doc.size);
            optional(row, "emoji", sticker.map(|s| text(&s.alt)));
            temporary
        }
        DocumentView::Attachment => {
            let mime = if mime.is_empty() {
                "application/octet-stream"
            } else {
                &mime
            };
            row["mime_type"] = json!(name(mime));
            optional(row, "ttl_seconds", m.ttl_seconds);
            !row["ttl_period"].is_null()
        }
    };
    if !temporary && m.ttl_seconds.is_none() && doc.id != 0 {
        row["source_id"] = json!(doc.id);
    }
}

pub(crate) fn attachment_fields(row: &mut Value, m: &t::MessageMediaDocument, doc: &t::Document) {
    document_fields(row, m, doc, DocumentView::Attachment);
}

fn document(m: &t::MessageMediaDocument, temporary: bool) -> Value {
    let mut row = json!({"type":"document"});
    optional(&mut row, "ttl_seconds", m.ttl_seconds);
    if let Some(e::Document::Document(doc)) = &m.document {
        document_fields(&mut row, m, doc, DocumentView::History { temporary });
    }
    row
}

fn photo(m: &t::MessageMediaPhoto) -> Value {
    let mut row = json!({"type":"photo","mime":"image/jpeg"});
    optional(&mut row, "ttl_seconds", m.ttl_seconds);
    if let Some(e::Photo::Photo(photo)) = &m.photo {
        let mut bytes = None;
        for variant in &photo.sizes {
            let (w, h, size) = match variant {
                e::PhotoSize::Size(s) => (s.w, s.h, Some(s.size)),
                e::PhotoSize::Progressive(s) => (s.w, s.h, s.sizes.iter().max().copied()),
                e::PhotoSize::PhotoCachedSize(s) => (s.w, s.h, i32::try_from(s.bytes.len()).ok()),
                _ => continue,
            };
            bytes = bytes.max(size);
            if i64::from(w) > row["width"].as_i64().unwrap_or_default() {
                row["width"] = json!(w);
                row["height"] = json!(h);
            }
        }
        optional(&mut row, "size", bytes);
        flag(
            &mut row,
            "has_video",
            photo.video_sizes.as_ref().is_some_and(|s| !s.is_empty()),
        );
    }
    row
}

fn location(geo: &e::GeoPoint) -> Value {
    let mut row = json!({"type":"location"});
    if let e::GeoPoint::Point(p) = geo {
        row["lat"] = json!(p.lat);
        row["long"] = json!(p.long);
    }
    row
}

pub(super) fn info(m: &e::MessageMedia, temporary: bool) -> Value {
    use e::MessageMedia as M;
    let mut row = match m {
        M::Empty => return Value::Null,
        M::Document(x) => document(x, temporary),
        M::Photo(x) => photo(x),
        M::ToDo(x) => todo(x),
        M::Poll(x) => poll(x),
        M::WebPage(x) => {
            let mut row = json!({"type":"webpage"});
            match &x.webpage {
                e::WebPage::Page(p) => {
                    row["url"] = json!(text(&p.url));
                    optional(&mut row, "site_name", p.site_name.as_deref().map(name));
                    optional(&mut row, "title", p.title.as_deref().map(text));
                    optional(&mut row, "description", p.description.as_deref().map(text));
                }
                e::WebPage::Pending(p) => optional(&mut row, "url", p.url.as_deref().map(text)),
                _ => {}
            }
            row
        }
        M::Geo(x) => location(&x.geo),
        M::GeoLive(x) => location(&x.geo),
        M::Venue(x) => {
            let mut row = location(&x.geo);
            row["type"] = json!("venue");
            row["title"] = json!(name(&x.title));
            row["address"] = json!(text(&x.address));
            row
        }
        M::Contact(x) => {
            json!({"type":"contact","phone":name(&x.phone_number),"first_name":name(&x.first_name),"last_name":name(&x.last_name),"user_id":x.user_id})
        }
        M::Dice(x) => json!({"type":"dice","emoji":text(&x.emoticon),"value":x.value}),
        M::Story(x) => json!({"type":"story","story_id":x.id,"peer_id":signed(&x.peer)}),
        _ => json!({"type":"unsupported","raw_class":constructor(m)}),
    };
    row["kind"] = row["type"].clone();
    for (field, key) in [("mime_type", "mime"), ("file_size", "size")] {
        if let Some(value) = row.get(key) {
            row[field] = value.clone();
        }
    }
    row
}
