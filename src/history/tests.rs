use super::*;
use crate::{Config, record::tests::fixture};
use grammers_client::{
    Client, SenderPool,
    session::{storages::MemorySession, types::PeerId},
    tl::{Deserializable, Serializable},
};
use std::sync::Arc;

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
    // No runner, network or credentials. All inputs are synthetic TL values.
    let pool = SenderPool::new(Arc::new(MemorySession::default()), 1);
    let account = Account {
        label: "default".into(),
        client: Client::new(pool.handle),
        user_id: 2,
    };
    (root, app, account)
}

#[tokio::test]
async fn restricted_history_keeps_foreign_messages_out_of_records_and_metadata() {
    let (_root, app, account) = offline().await;
    let args = json!({"chat":12});
    let mut r = Reader::new(&app, &account, &args, true);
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
    let mut r = Reader::new(&app, &account, &args, true);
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
    let mut r = Reader::new(&app, &account, &args, true);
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
    let mut r = Reader::new(&app, &account, &args, true);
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
    let mut r = Reader::new(&app, &account, &args, true);
    r.peer = Some(PeerId::user(12).unwrap().to_ambient_ref());
    let mut rows: Vec<_> = (1..=6)
        .map(|id| json!({"id":id,"recent_reactions":[{"peer_id":12,"emoji":"👍"},{"peer_id":55,"emoji":"👍"}]}))
        .collect();
    r.details(&mut rows).await.unwrap();
    assert_eq!(r.meta["stats_capped_at"], 5);
    assert_eq!(rows[0]["recent_reactions"][0]["name"], "reader");
    assert!(rows[0]["recent_reactions"][1].get("name").is_none());
    assert_eq!(rows[4]["stats_error"], "ChannelInvalidError");
    assert!(rows[5].get("stats_error").is_none());
}
