use super::*;
use tl::{Deserializable, Serializable};

// Minimal bare TL message, with both flag words clear. The generated structs
// don't implement Default. This keeps the fixture tied to the wire schema.
pub(crate) fn fixture(peer: e::Peer, id: i32) -> t::Message {
    let bytes = [
        0u32.to_bytes(),
        0u32.to_bytes(),
        id.to_bytes(),
        peer.to_bytes(),
        0i32.to_bytes(),
        String::new().to_bytes(),
    ]
    .concat();
    t::Message::from_bytes(&bytes).unwrap()
}

pub(crate) fn story(id: i32, date: i32, expire: i32) -> t::StoryItem {
    let bytes = [
        0u32.to_bytes(),
        id.to_bytes(),
        date.to_bytes(),
        expire.to_bytes(),
        e::MessageMedia::Empty.to_bytes(),
    ]
    .concat();
    t::StoryItem::from_bytes(&bytes).unwrap()
}

fn message() -> t::Message {
    fixture(t::PeerChannel { channel_id: 81 }.into(), 7)
}
fn rich(s: &str) -> e::TextWithEntities {
    t::TextWithEntities {
        text: s.into(),
        entities: vec![],
    }
    .into()
}

#[test]
fn live_schedule_and_story_evidence_are_distinct() {
    let mut m = message();
    m.from_scheduled = true;
    m.reply_to = Some(
        t::MessageReplyStoryHeader {
            peer: t::PeerUser { user_id: 23 }.into(),
            story_id: 7,
        }
        .into(),
    );
    let row = raw(&m.into());
    assert_eq!(row["from_scheduled"], true);
    assert_eq!(row["reply_story_id"], 7);
    assert_eq!(row["reply_story_peer_id"], 23);
    assert!(row.get("scheduled_id").is_none());
    assert!(row["reply_to"].is_null());
}

#[test]
fn topic_boundaries_and_reply_headers() {
    let mut m = message();
    let mut h = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
    h.reply_to_msg_id = Some(6);
    h.reply_to_top_id = Some(3);
    h.quote_text = Some("Quote".into());
    m.reply_to = Some(h.clone().into());
    let row = raw(&m.clone().into());
    assert_eq!(row["topic_id"], Value::Null);
    assert_eq!(row["reply_to"], 6);
    assert_eq!(row["reply_quote"], "Quote");
    h.forum_topic = true;
    h.reply_to_top_id = None;
    m.reply_to = Some(h.into());
    let row = raw(&m.clone().into());
    assert_eq!(row["topic_id"], 6);
    assert_eq!(row["reply_to"], Value::Null);
    assert_eq!(row["link"], "https://t.me/c/81/6/7");
    m.reply_to = None;
    let m = m.into();
    let chat = json!({"id":-1000000000081_i64,"is_forum":true,"username":"forum"});
    assert_eq!(contextual(&m, Some(&chat), None)["topic_id"], 1);
    assert_eq!(
        contextual(&m, Some(&chat), None)["link"],
        "https://t.me/forum/7"
    );
    assert_eq!(
        contextual(&m, Some(&json!({"id":42,"is_forum":true})), None)["topic_id"],
        Value::Null
    );
}

#[test]
fn utf16_positions_precede_sanitization_and_links_keep_distinct_paths() {
    let mut m = message();
    m.message = "🔗\u{202e} see go example.org".into();
    m.entities = Some(vec![
        t::MessageEntityTextUrl {
            offset: 4,
            length: 3,
            url: "https://Example.org".into(),
        }
        .into(),
        t::MessageEntityPre {
            offset: 8,
            length: 2,
            language: "sh".into(),
        }
        .into(),
        t::MessageEntityUrl {
            offset: 11,
            length: 11,
        }
        .into(),
        t::MessageEntityTextUrl {
            offset: 4,
            length: 3,
            url: "https://example.org/a".into(),
        }
        .into(),
        t::MessageEntityCustomEmoji {
            offset: 0,
            length: 2,
            document_id: 77,
        }
        .into(),
        t::MessageEntityUrl {
            offset: i32::MAX,
            length: 2,
        }
        .into(),
    ]);
    m.replies = Some(
        t::MessageReplies {
            comments: true,
            replies: 22,
            replies_pts: 1,
            recent_repliers: None,
            channel_id: Some(78),
            max_id: None,
            read_max_id: None,
        }
        .into(),
    );
    let row = raw(&m.into());
    assert_eq!(row["text"], "🔗 see go example.org");
    assert_eq!(row["anchors"][0]["text"], "see");
    assert_eq!(
        row["links"],
        json!(["https://Example.org", "https://example.org/a"])
    );
    assert_eq!(
        row["code"],
        json!([{"text":"go","language":"sh","inline":false}])
    );
    assert_eq!(
        row["custom_emojis"][0],
        json!({"document_id":77,"alt":"🔗"})
    );
    assert_eq!(row["comments_count"], 22);
    assert_eq!(row["discussion_chat_id"], -1000000000078_i64);
    for s in ["plan.MD", "чек-лист.md", "10.0.0.1", "127.0.0.1:8080"] {
        let mut row = json!({});
        entities::extract(
            &mut row,
            s,
            &[t::MessageEntityUrl {
                offset: 0,
                length: s.encode_utf16().count() as i32,
            }
            .into()],
        );
        assert_eq!(row["links"], json!([]));
    }
}

#[test]
fn hidden_edits_ttl_and_private_sender() {
    let mut m = fixture(t::PeerUser { user_id: 42 }.into(), 99);
    m.edit_hide = true;
    m.edit_date = Some(30);
    m.media_unread = true;
    m.ttl_period = Some(9);
    let row = raw(&m.clone().into());
    assert!(row.get("media_unread").is_none() && row.get("edit_date").is_none());
    assert_eq!(row["ttl_period"], 9);
    assert_eq!(row["sender_id"], 42);
    m.out = true;
    m.edit_hide = false;
    let row = contextual(&m.into(), None, Some(12));
    assert_eq!(row["sender_id"], 12);
    assert_eq!(row["edit_date"], "1970-01-01T00:00:30Z");
    let action = t::MessageActionSetMessagesTtl {
        period: 0,
        auto_setting_from: None,
    };
    assert_eq!(
        super::action(&action.into()),
        json!({"type":"MessageActionSetMessagesTTL","period":0})
    );
    assert_eq!(
        media::info(&e::MessageMedia::Unsupported, false)["raw_class"],
        "MessageMediaUnsupported"
    );
}

#[test]
fn voice_identity_is_not_available_for_temporary_media() {
    let doc = t::Document {
        id: 55,
        access_hash: 9,
        file_reference: vec![],
        date: 0,
        mime_type: "audio/ogg".into(),
        size: 512,
        thumbs: None,
        video_thumbs: None,
        dc_id: 2,
        attributes: vec![
            t::DocumentAttributeAudio {
                duration: 5,
                voice: true,
                title: None,
                performer: None,
                waveform: None,
            }
            .into(),
        ],
    };
    let mut media = t::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: false,
        document: Some(doc.into()),
        alt_documents: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    };
    let row = media::info(&media.clone().into(), false);
    assert_eq!(row["kind"], "voice");
    assert_eq!(row["source_id"], 55);
    assert_eq!(row["size"], 512);
    assert!(
        media::info(&media.clone().into(), true)
            .get("source_id")
            .is_none()
    );
    media.ttl_seconds = Some(10);
    assert!(media::info(&media.into(), false).get("source_id").is_none());
}

#[test]
fn poll_results_join_on_binary_option() {
    let answer = |s: &str, b: &[u8]| {
        t::PollAnswer {
            text: rich(s),
            option: b.to_vec(),
            media: None,
            added_by: None,
            date: None,
        }
        .into()
    };
    let vote = |b: &[u8], n| {
        t::PollAnswerVoters {
            option: b.to_vec(),
            chosen: n == 1,
            correct: n == 3,
            voters: Some(n),
            recent_voters: None,
        }
        .into()
    };
    let poll = t::Poll {
        id: 1,
        closed: false,
        public_voters: false,
        multiple_choice: false,
        quiz: true,
        open_answers: false,
        revoting_disabled: false,
        shuffle_answers: false,
        hide_results_until_close: false,
        creator: false,
        subscribers_only: false,
        question: rich("Choose"),
        answers: vec![
            answer("A", &[255]),
            answer("B", b"0"),
            answer("C", b"hex:ff"),
        ],
        close_period: None,
        close_date: None,
        countries_iso2: None,
        hash: 0,
    };
    let results = t::PollResults {
        min: false,
        has_unread_votes: false,
        can_view_stats: false,
        results: Some(vec![vote(b"0", 1), vote(&[255], 3)]),
        total_voters: Some(4),
        recent_voters: None,
        solution: None,
        solution_entities: None,
        solution_media: None,
    };
    let m = t::MessageMediaPoll {
        poll: poll.into(),
        results: results.into(),
        attached_media: None,
    };
    let row = media::info(&m.into(), false);
    assert_eq!(
        row["answers"],
        json!([
            {"text":"A","option":"hex:ff","voters":3,"chosen":false,"correct":true},
            {"text":"B","option":"0","voters":1,"chosen":true},
            {"text":"C","option":"hex:6865783a6666"}
        ])
    );
    assert_eq!(row["total_voters"], 4);
}

#[test]
fn todo_completion_mentions_the_correct_item() {
    let list = t::TodoList {
        title: rich("Test\u{202e}"),
        others_can_append: false,
        others_can_complete: true,
        list: vec![
            t::TodoItem {
                id: 4,
                title: rich("one"),
            }
            .into(),
            t::TodoItem {
                id: 9,
                title: rich("two"),
            }
            .into(),
        ],
    };
    let done = t::TodoCompletion {
        id: 9,
        completed_by: t::PeerUser { user_id: 73 }.into(),
        date: 0,
    };
    let m = t::MessageMediaToDo {
        todo: list.into(),
        completions: Some(vec![done.into()]),
    };
    let row = media::info(&m.into(), false);
    assert_eq!(row["title"], "Test");
    assert_eq!(
        row["items"],
        json!([{"id":4,"text":"one","completed":false},
        {"id":9,"text":"two","completed":true,"completed_by":73,"completed_at":"1970-01-01T00:00:00Z"}])
    );
}

#[test]
fn binary_callbacks_and_saved_tags() {
    let mut m = message();
    let button = t::KeyboardInlineButton {
        text: "next".into(),
        style: None,
        r#type: t::InlineButtonTypeCallback {
            requires_password: false,
            data: vec![255],
        }
        .into(),
    };
    m.reply_markup = Some(
        t::ReplyInlineMarkup {
            force_reply: false,
            rows: vec![
                t::KeyboardInlineButtonRow {
                    buttons: vec![button.into()],
                }
                .into(),
            ],
        }
        .into(),
    );
    let reaction: e::Reaction = t::ReactionCustomEmoji { document_id: 666 }.into();
    let recent = t::MessagePeerReaction {
        big: true,
        unread: false,
        my: false,
        peer_id: t::PeerUser { user_id: 5 }.into(),
        date: 0,
        reaction: reaction.clone(),
    };
    m.reactions = Some(
        t::MessageReactions {
            min: false,
            can_see_list: true,
            reactions_as_tags: true,
            results: vec![
                t::ReactionCount {
                    chosen_order: Some(0),
                    count: 2,
                    reaction,
                }
                .into(),
            ],
            recent_reactions: Some(vec![recent.into()]),
            top_reactors: None,
        }
        .into(),
    );
    let row = raw(&m.into());
    assert_eq!(row["keyboard"], "inline");
    assert_eq!(
        row["buttons"],
        json!([[{"text":"next","callback_hex":"ff"}]])
    );
    assert_eq!(row["saved_tags"], json!(["custom:666"]));
    assert_eq!(row["recent_reactions"][0]["peer_id"], 5);
    assert_eq!(
        row["reactions"][0],
        json!({"count":2,"chosen":true,"emoji":"custom:666"})
    );
}

#[test]
fn topic_creation_owns_the_service_message_id() {
    let service = t::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id: 72,
        from_id: None,
        peer_id: t::PeerChannel { channel_id: 81 }.into(),
        saved_peer_id: None,
        reply_to: None,
        date: 123,
        action: t::MessageActionTopicCreate {
            title_missing: false,
            title: "News".into(),
            icon_color: 0,
            icon_emoji_id: None,
        }
        .into(),
        reactions: None,
        ttl_period: None,
    };
    let m = service.into();
    assert_eq!(topic(&m), Some(72));
    assert_eq!(
        raw(&m)["action"],
        json!({"type":"topic_create","title":"News"})
    );
}

#[test]
fn cross_chat_reply_id_cannot_identify_a_local_topic() {
    let mut m = message();
    let mut h = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
    h.forum_topic = true;
    h.reply_to_msg_id = Some(7);
    h.reply_to_peer_id = Some(t::PeerChannel { channel_id: 82 }.into());
    m.reply_to = Some(h.clone().into());
    assert_eq!(topic_in(&m.clone().into(), true), None);
    assert_eq!(topic(&m.clone().into()), None);
    h.reply_to_top_id = Some(9);
    m.reply_to = Some(h.clone().into());
    let row = raw(&m.clone().into());
    assert_eq!(row["topic_id"], 9);
    assert_eq!(row["reply_to"], 7);
    assert_eq!(row["reply_to_peer_id"], -1000000000082_i64);
    h.reply_to_top_id = None;
    h.reply_to_peer_id = Some(m.peer_id.clone());
    m.reply_to = Some(h.into());
    assert_eq!(topic_in(&m.into(), true), Some(7));
}

#[test]
fn broadcast_identity_preserves_signature_and_explicit_author() {
    let mut m = message();
    m.post = true;
    m.post_author = Some("Editor".into());
    let row = raw(&m.clone().into());
    assert_eq!(row["sender_id"], -1000000000081_i64);
    assert_eq!(row["post_author"], "Editor");
    m.from_id = Some(t::PeerUser { user_id: 14 }.into());
    assert_eq!(raw(&m.clone().into())["sender_id"], 14);
    m.post = false;
    m.from_id = None;
    assert_eq!(raw(&m.into())["sender_id"], Value::Null);
}

#[tokio::test]
async fn username_falls_back_to_an_active_collectible_only() {
    let ac = crate::Account::offline("default", 20);
    let bytes = [0u32.to_bytes(), 0u32.to_bytes(), 12i64.to_bytes()].concat();
    let mut u = t::User::from_bytes(&bytes).unwrap();
    u.usernames = Some(
        ["inactive", "expired", "active"]
            .into_iter()
            .map(|s| {
                t::Username {
                    active: s != "inactive",
                    expired: s == "expired",
                    editable: false,
                    deletable: false,
                    username: s.to_string(),
                }
                .into()
            })
            .collect(),
    );
    let user = grammers_client::peer::User::from_raw(&ac.client, u.into());
    let row = peer(&Peer::User(user));
    assert_eq!(row["username"], "active");
    assert_eq!(row["title"], "active");
}
