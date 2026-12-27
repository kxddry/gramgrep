use super::*;
use crate::{Config, record::tests::fixture};
use grammers_client::{
    session::types::PeerId,
    tl::{Deserializable, Serializable},
};

#[test]
fn bounds_and_ascending_defaults() {
    let a = json!({"after_id":10,"from_date":"2026-03-08","to_date":"2026-03-08"});
    let w = Window::parse(&a).unwrap();
    let start = w.from.unwrap();
    let end = w.to.unwrap();
    assert_eq!(end - start, 86_399);
    assert!(w.ascending && w.accepts(11, start) && w.accepts(11, end));
    assert!(!w.accepts(10, start) && !w.accepts(11, end + 1));
    assert_eq!(
        date(&json!("2026-03-08T03:00:00+03:00"), false).unwrap(),
        Some(start)
    );
    assert!(
        !Window::parse(&json!({"after_id":10,"before_id":15}))
            .unwrap()
            .ascending
    );
    assert!(
        !Window::parse(&json!({"after_id":10,"reverse":false}))
            .unwrap()
            .ascending
    );
    assert!(Window::parse(&json!({"from_date":"2026-02-31"})).is_err());
    assert!(Window::parse(&json!({"topic_id":0})).is_err());
}

#[test]
fn incompatible_special_modes_fail_before_access() {
    assert!(validate(&json!({"kind":"calls"}), false).is_ok());
    assert!(
        validate(
            &json!({"kind":"calls","chat":12,"include":["read_by"]}),
            false
        )
        .is_err()
    );
    assert!(validate(&json!({"chat":"me","comments_of":1,"saved_peer":12}), false).is_err());
    assert!(validate(&json!({"chat":"me","saved_tag":"custom:0"}), false).is_err());
    assert!(matches!(
        tag("custom:73").unwrap(),
        e::Reaction::CustomEmoji(t::ReactionCustomEmoji { document_id: 73 })
    ));
    assert!(
        validate(
            &json!({"chat":"me","saved_tag":"custom:72","saved_peer":12}),
            false
        )
        .is_ok()
    );
}

async fn offline() -> (tempfile::TempDir, App, Account) {
    let root = tempfile::tempdir().unwrap();
    let cfg = Config::from_values(
        [(
            "TELEGRAM_ALLOWED_CHAT_IDS".into(),
            "12,-1000000000081:7".into(),
        )]
        .into(),
        &root.path().join("test.env"),
    )
    .unwrap();
    let app = App::start(cfg, true).await.unwrap();
    let account = Account::offline("default", 2);
    (root, app, account)
}

#[tokio::test]
async fn restricted_history_keeps_foreign_messages_out_of_records_and_metadata() {
    let (_root, app, account) = offline().await;
    let args = json!({"chat":12});
    let mut r = Reader::new(&app, &account, &args);
    r.peer = Some(PeerId::user(12).unwrap().to_ambient_ref());
    let window = Window::parse(&args).unwrap();
    let foreign = fixture(t::PeerUser { user_id: 14 }.into(), 42);
    assert!(r.serialize(&foreign.into(), window).is_none());
    let msg = fixture(t::PeerUser { user_id: 12 }.into(), 41);
    let row = r.serialize(&msg.into(), window).unwrap();
    r.scanned = 700;
    r.continuation(std::slice::from_ref(&row), true, false, 33);
    let (out, _) = r.finish(vec![row]).await.unwrap();
    assert_eq!(out.meta["scanned"], 1);
    assert_eq!(out.meta["truncated"], false);
    assert!(out.meta.get("next_before_id").is_none());
    assert!(out.data["messages"][0].get("buttons").is_none());
    let db = app.mirror.lock().unwrap();
    let saved = db
        .query_row("SELECT chat_id,msg_id FROM messages", [], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i32>(1)?))
        })
        .unwrap();
    assert_eq!(saved, (12, 41));
}

#[tokio::test]
async fn scoped_calls_do_not_reveal_scan_boundaries() {
    let (_root, app, account) = offline().await;
    let args = json!({"kind":"calls"});
    let mut r = Reader::new(&app, &account, &args);
    r.mode = Mode::Calls;
    r.scanned = 500;
    r.continuation(&[], true, false, 78);
    assert!(!r.truncated && r.meta.get("next_before_id").is_none());
    r.continuation(&[json!({"id":91})], true, true, 78);
    assert!(r.truncated);
    assert_eq!(r.meta["next_before_id"], 91);
    let ordinary = fixture(t::PeerUser { user_id: 12 }.into(), 90);
    assert!(r.serialize(&ordinary.into(), Window::default()).is_none());
}

#[tokio::test]
async fn topic_scoped_scheduled_messages_are_filtered_and_never_indexed() {
    let (_root, app, account) = offline().await;
    let args = json!({"chat":-1000000000081_i64,"topic_id":7,"kind":"scheduled"});
    let mut r = Reader::new(&app, &account, &args);
    r.peer = Some(PeerId::channel(81).unwrap().to_ambient_ref());
    r.mode = Mode::Scheduled;
    let mut msg = fixture(t::PeerChannel { channel_id: 81 }.into(), 11);
    let mut h = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
    h.forum_topic = true;
    h.reply_to_msg_id = Some(8);
    msg.reply_to = Some(h.clone().into());
    let w = Window::parse(&args).unwrap();
    assert!(r.serialize(&msg.clone().into(), w).is_none());
    h.reply_to_msg_id = Some(7);
    msg.reply_to = Some(h.into());
    let row = r.serialize(&msg.into(), w).unwrap();
    let (out, _) = r.finish(vec![row]).await.unwrap();
    assert_eq!(out.data["messages"][0]["topic_id"], 7);
    assert_eq!(
        app.mirror
            .lock()
            .unwrap()
            .query_row("SELECT count(*) FROM messages", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn late_history_cannot_overwrite_a_live_edit() {
    let (_root, app, account) = offline().await;
    let args = json!({"chat":12});
    let mut r = Reader::new(&app, &account, &args);
    r.peer = Some(PeerId::user(12).unwrap().to_ambient_ref());
    let msg = fixture(t::PeerUser { user_id: 12 }.into(), 41);
    let row = r.serialize(&msg.into(), Window::default()).unwrap();
    let mut edit = row.clone();
    edit["text"] = json!("edited");
    app.mirror
        .live_edit(&account.label, 12, 41, Some(&edit))
        .unwrap();
    r.finish(vec![row]).await.unwrap();
    let db = app.mirror.lock().unwrap();
    assert_eq!(
        db.query_row("SELECT text FROM messages", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "edited"
    );
}

#[tokio::test]
async fn cached_reader_names_and_bounded_detail_requests() {
    let (_root, app, account) = offline().await;
    app.mirror
        .set_alias(&account.label, 12, Some("reader"))
        .unwrap();
    app.mirror
        .set_alias(&account.label, 55, Some("private"))
        .unwrap();
    let args = json!({"chat":12,"include":["reactions","stats"]});
    let mut r = Reader::new(&app, &account, &args);
    r.peer = Some(PeerId::user(12).unwrap().to_ambient_ref());
    let mut rows: Vec<_> = (1..=6)
        .map(|id| json!({"id":id,"recent_reactions":[{"peer_id":12,"emoji":"👍"},{"peer_id":55,"emoji":"👍"}]}))
        .collect();
    r.details(&mut rows).await.unwrap();
    assert_eq!(r.meta["stats_capped_at"], 5);
    assert_eq!(rows[0]["recent_reactions"][0]["name"], "reader");
    assert!(rows[0]["recent_reactions"][1].get("name").is_none());
    assert_eq!(rows[4]["stats_error"], "UNSUPPORTED_STATS");
    assert!(rows[5].get("stats_error").is_none());
}

#[tokio::test]
async fn local_filters_reject_foreign_unpinned_and_nonmatching_id_results() {
    let (_root, app, account) = offline().await;
    let args = json!({"chat":12,"kind":"pinned","ids":[91],"query":"hello"});
    let mut r = Reader::new(&app, &account, &args);
    r.peer = Some(PeerId::user(12).unwrap().to_ambient_ref());
    let mut m = fixture(t::PeerUser { user_id: 12 }.into(), 91);
    m.message = "HeLLo".into();
    let w = Window::parse(&args).unwrap();
    assert!(r.serialize(&m.clone().into(), w).is_none());
    m.pinned = true;
    assert_eq!(r.serialize(&m.clone().into(), w).unwrap()["pinned"], true);
    m.message = "different".into();
    assert!(r.serialize(&m.clone().into(), w).is_none());
    m.message = "hello".into();
    m.peer_id = t::PeerUser { user_id: 15 }.into();
    assert!(r.serialize(&m.into(), w).is_none());
}

#[tokio::test]
async fn scheduled_context_uses_only_the_matching_scheduled_peer() {
    let (_root, app, account) = offline().await;
    let args = json!({"chat":12,"kind":"scheduled","around_id":91,"limit":1});
    let mut r = Reader::new(&app, &account, &args);
    r.peer = Some(PeerId::user(12).unwrap().to_ambient_ref());
    r.mode = Mode::Scheduled;
    let messages: Vec<_> = [
        (12, 95),
        (12, 90),
        (12, 93),
        (14, 91),
        (12, 91),
        (12, 87),
        (14, 92),
    ]
    .into_iter()
    .map(|(user_id, id)| fixture(t::PeerUser { user_id }.into(), id).into())
    .collect();
    let w = Window::parse(&args).unwrap();
    let rows = r.scheduled_context(91, w, &messages).unwrap();
    assert_eq!(
        rows.iter()
            .map(|v| v["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [90, 91, 93]
    );
    assert!(r.scheduled_context(92, w, &messages).is_err());
    for key in ["stats", "read_by"] {
        assert!(
            validate(
                &json!({"chat":12,"kind":"scheduled","include":[key]}),
                false
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn saved_source_needs_a_matching_origin_and_known_tags_must_agree() {
    let (_root, app, mut account) = offline().await;
    account.user_id = 12;
    let args = json!({"chat":"me", "saved_peer":14,"saved_tag":"custom:666"});
    let mut r = Reader::new(&app, &account, &args);
    r.peer = Some(PeerId::user(12).unwrap().to_ambient_ref());
    r.mode = Mode::Saved {
        source: Some(PeerId::user(14).unwrap().to_ambient_ref()),
        tag: Some(tag("custom:666").unwrap()),
    };
    let mut m = fixture(t::PeerUser { user_id: 12 }.into(), 8);
    assert!(r.serialize(&m.clone().into(), Window::default()).is_none());
    m.saved_peer_id = Some(t::PeerUser { user_id: 15 }.into());
    assert!(r.serialize(&m.clone().into(), Window::default()).is_none());
    m.saved_peer_id = Some(t::PeerUser { user_id: 14 }.into());
    let reactions = |id| {
        t::MessageReactions {
            min: false,
            can_see_list: false,
            reactions_as_tags: true,
            top_reactors: None,
            recent_reactions: None,
            results: vec![
                t::ReactionCount {
                    chosen_order: Some(0),
                    count: 1,
                    reaction: t::ReactionCustomEmoji { document_id: id }.into(),
                }
                .into(),
            ],
        }
        .into()
    };
    m.reactions = Some(reactions(888));
    assert!(r.serialize(&m.clone().into(), Window::default()).is_none());
    m.reactions = Some(reactions(666));
    assert_eq!(
        r.serialize(&m.into(), Window::default()).unwrap()["saved_peer_id"],
        14
    );
}

#[test]
fn post_and_comment_ids_are_scoped_to_their_own_peers() {
    let mut m = fixture(t::PeerChannel { channel_id: 81 }.into(), 123);
    let mut fwd = t::MessageFwdHeader::from_bytes(&0i64.to_bytes()).unwrap();
    fwd.from_id = Some(t::PeerChannel { channel_id: 82 }.into());
    fwd.channel_post = Some(8);
    m.fwd_from = Some(fwd.into());
    assert!(discussion_source(&m, -1000000000082, 8, false));
    assert!(!discussion_source(&m, -1000000000082, 9, true));
    assert!(!discussion_source(&m, -1000000000083, 8, true));
    let mut h = t::MessageReplyHeader::from_bytes(&0u32.to_bytes()).unwrap();
    h.reply_to_msg_id = Some(77);
    h.reply_to_peer_id = Some(t::PeerChannel { channel_id: 82 }.into());
    m.reply_to = Some(h.clone().into());
    assert!(!in_discussion(&m.clone().into(), 77, -1000000000081));
    h.reply_to_top_id = Some(22);
    m.reply_to = Some(h.into());
    assert!(in_discussion(&m.clone().into(), 22, -1000000000081));
    assert!(!in_discussion(&m.into(), 77, -1000000000081));
}

#[tokio::test]
async fn batch_resolves_accounts_per_target_even_with_an_offline_default() {
    let (_root, app, _) = offline().await;
    let args = json!({"chats":[12,{"account":"missing","chat":12}]});
    let out = app.call("messages", args).await.unwrap();
    assert_eq!(out.data["errors"][0]["code"], "ACCOUNT_OFFLINE");
    assert_eq!(out.data["errors"][1]["code"], "UNKNOWN_ACCOUNT");
    assert_eq!(out.data["errors"][1]["account"], "missing");
    assert!(multi(&app, "all", &json!({"chats":[12]})).await.is_err());
    assert!(
        multi(&app, "default", &json!({"chat":12,"chats":[12]}))
            .await
            .is_err()
    );
}
