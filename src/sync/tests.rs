use super::*;
use grammers_client::tl::{Deserializable, Serializable};
use tempfile::{TempDir, tempdir};

pub(super) fn fixture(allow: &str) -> Result<(TempDir, Sink)> {
    let dir = tempdir()?;
    let cfg = Config::from_values(
        [("TELEGRAM_ALLOWED_CHAT_IDS".to_owned(), allow.to_owned())].into(),
        &dir.path().join("test.env"),
    )?;
    let sink = Sink {
        config: Arc::new(cfg),
        label: "a".into(),
        me: 42,
        events: Events::new(),
        mirror: Mirror::open(dir.path())?,
    };
    Ok((dir, sink))
}

fn message(peer: e::Peer, id: i32, text: &str) -> t::Message {
    let mut m = record::tests::fixture(peer, id);
    m.message = text.into();
    m.date = 123;
    m
}

fn incoming(message: t::Message) -> e::Update {
    t::UpdateNewMessage {
        message: message.into(),
        pts: 1,
        pts_count: 1,
    }
    .into()
}

fn edit(message: t::Message) -> e::Update {
    t::UpdateEditMessage {
        message: message.into(),
        pts: 2,
        pts_count: 1,
    }
    .into()
}

fn reaction(peer: e::Peer, top: Option<i32>, count: i32, out: bool) -> e::Update {
    let emoji = e::Reaction::Emoji(t::ReactionEmoji {
        emoticon: "🔥".into(),
    });
    let results = if count == 0 {
        vec![]
    } else {
        vec![
            t::ReactionCount {
                chosen_order: out.then_some(0),
                reaction: emoji,
                count,
            }
            .into(),
        ]
    };
    t::UpdateMessageReactions {
        peer,
        msg_id: 7,
        top_msg_id: top,
        saved_peer_id: None,
        reactions: t::MessageReactions {
            min: false,
            can_see_list: false,
            reactions_as_tags: false,
            results,
            recent_reactions: None,
            top_reactors: None,
        }
        .into(),
    }
    .into()
}

#[test]
fn live_edit_and_reaction_patches_are_distinct() -> Result<()> {
    let (_dir, sink) = fixture("101")?;
    let alice = e::Peer::User(t::PeerUser { user_id: 101 });
    let mut rx = sink.events.subscribe();
    sink.receive(&incoming(message(alice.clone(), 7, "hello")), None)?;
    let first = rx.try_recv()?;
    assert_eq!(first["account"], "a");
    assert_eq!(first["sender_id"], 101);
    assert_eq!(first["addressed"], true);
    let mut edited = message(alice.clone(), 7, "edited");
    edited.edit_date = Some(321);
    sink.receive(&edit(edited), None)?;
    assert_eq!(rx.try_recv()?["kind"], "edit");
    let new = reaction(alice.clone(), None, 3, false);
    sink.receive(&new, None)?;
    sink.receive(&new, None)?;
    assert_eq!(rx.try_recv()?["text"], "[reaction 🔥]");
    assert!(rx.try_recv().is_err());
    sink.receive(&reaction(alice.clone(), None, 4, true), None)?;
    let mine = rx.try_recv()?;
    assert_eq!(mine["out"], true);
    assert_eq!(mine["sender_id"], 42);
    sink.receive(&reaction(alice.clone(), None, 3, false), None)?;
    let removed = rx.try_recv()?;
    assert_eq!(removed["text"], "[reaction removed 🔥]");
    assert_eq!(removed["out"], true);
    let (body, date, items): (String, String, Value) = sink.mirror.lock()?.query_row(
        "SELECT text,edit_date_utc,reactions_json FROM messages WHERE chat_id=101 AND msg_id=7",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(body, "edited");
    assert_eq!(date, record::iso(321));
    assert_eq!(items[0]["count"], 3);
    sink.receive(&reaction(alice, None, 1, false), None)?;
    assert_eq!(rx.try_recv()?["kind"], "reaction");
    assert_eq!(
        sink.mirror
            .lock()?
            .query_row("SELECT count(*) FROM messages", [], |r| r.get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn bus_carries_document_identity_without_file_credentials() -> Result<()> {
    let (_dir, sink) = fixture("")?;
    let mut msg = message(t::PeerUser { user_id: 101 }.into(), 7, "");
    msg.media = Some(
        t::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: false,
            round: false,
            voice: true,
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
            document: Some(
                t::Document {
                    id: 938,
                    access_hash: 456,
                    file_reference: vec![1, 2, 3],
                    date: 123,
                    mime_type: "audio/ogg".into(),
                    size: 100,
                    thumbs: None,
                    video_thumbs: None,
                    dc_id: 1,
                    attributes: vec![],
                }
                .into(),
            ),
        }
        .into(),
    );
    let mut rx = sink.events.subscribe();
    sink.receive(&incoming(msg.clone()), None)?;
    let new = rx.try_recv()?;
    assert_eq!(new["media"], json!({"kind":"voice","source_id":938}));
    msg.edit_hide = true;
    msg.message = "hidden".into();
    sink.receive(&edit(msg.clone()), None)?;
    assert!(rx.try_recv().is_err());
    msg.id = 8;
    msg.ttl_period = Some(10);
    sink.receive(&incoming(msg), None)?;
    let temporary = rx.try_recv()?;
    assert_eq!(temporary["ttl_period"], 10);
    assert!(temporary["media"]["source_id"].is_null());
    Ok(())
}

#[test]
fn general_requires_evidence_and_scoped_events_never_escape() -> Result<()> {
    let (_dir, sink) = fixture("-1000000000888:1")?;
    let cid = channel(888);
    let peer = e::Peer::Channel(t::PeerChannel { channel_id: 888 });
    let mut rx = sink.events.subscribe();
    let msg = message(peer.clone(), 7, "general");
    sink.receive(&incoming(msg.clone()), None)?;
    sink.receive(&reaction(peer.clone(), Some(1), 1, false), None)?;
    assert_eq!(sink.events.last_seq(), 0);
    sink.mirror
        .upsert_chat("a", &json!({"id":cid,"is_forum":true}))?;
    assert!(
        sink.message(
            &json!({"id":101,"is_forum":true}),
            &e::Message::Message(msg.clone())
        )
        .is_none()
    );
    sink.receive(&incoming(msg.clone()), None)?;
    assert_eq!(rx.try_recv()?["topic_id"], 1);
    let mut blocked = msg;
    blocked.id = 8;
    let mut header = t::MessageReplyHeader::from_bytes(&0u32.to_bytes())?;
    header.forum_topic = true;
    header.reply_to_msg_id = Some(2);
    blocked.reply_to = Some(header.into());
    sink.receive(&incoming(blocked), None)?;
    sink.receive(&reaction(peer.clone(), Some(2), 1, false), None)?;
    sink.receive(&reaction(peer, None, 1, false), None)?;
    assert_eq!(rx.try_recv()?["topic_id"], 1);
    let deletion = t::UpdateDeleteChannelMessages {
        channel_id: 888,
        messages: vec![7, 8],
        pts: 1,
        pts_count: 1,
    }
    .into();
    sink.receive(&deletion, None)?;
    let deleted = rx.try_recv()?;
    assert_eq!(deleted["kind"], "delete");
    assert_eq!(deleted["topic_id"], 1);
    assert!(rx.try_recv().is_err());
    assert_eq!(
        sink.mirror
            .lock()?
            .query_row("SELECT count(*) FROM messages WHERE msg_id=8", [], |r| {
                r.get::<_, i64>(0)
            })?,
        0
    );
    Ok(())
}

#[test]
fn private_delete_preserves_other_accounts_channels_and_unknown_peers() -> Result<()> {
    let (_dir, sink) = fixture("101")?;
    for (account, chat) in [("a", 101), ("a", channel(999)), ("b", 101)] {
        sink.mirror
            .upsert_messages(account, &[json!({"chat_id":chat,"id":7,"text":"hello"})])?;
    }
    let mut rx = sink.events.subscribe();
    sink.receive(
        &t::UpdateDeleteMessages {
            messages: vec![7, 8],
            pts: 1,
            pts_count: 1,
        }
        .into(),
        None,
    )?;
    let deleted = rx.try_recv()?;
    assert_eq!(deleted["msg_id"], 7);
    assert_eq!(deleted["chat_id"], 101);
    assert!(rx.try_recv().is_err());
    let db = sink.mirror.lock()?;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM messages WHERE is_deleted=0",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    assert!(db.query_row(
        "SELECT is_deleted FROM messages WHERE account='a' AND chat_id=101",
        [],
        |r| r.get::<_, bool>(0)
    )?);
    Ok(())
}

#[test]
fn topic_totals_are_idempotent_and_invalidated_on_structural_changes() -> Result<()> {
    let (_dir, sink) = fixture("")?;
    let cid = channel(888);
    sink.mirror
        .upsert_chat("a", &json!({"id":cid,"is_forum":true}))?;
    crate::dialogs::topic_snapshot(
        &sink.mirror,
        "a",
        cid,
        &[
            json!({"id":1,"top_message_id":4,"read_inbox_max_id":4,"unread_count":0,"unread_mentions_count":0}),
        ],
        true,
    )?;
    let peer = e::Peer::Channel(t::PeerChannel { channel_id: 888 });
    let mut m = message(peer.clone(), 7, "mention");
    m.mentioned = true;
    let new = incoming(m);
    for _ in 0..2 {
        sink.receive(&new, None)?;
    }
    let totals: (i64, i64) = sink.mirror.lock()?.query_row(
        "SELECT unread_count,unread_mentions_count FROM chats WHERE account='a' AND chat_id=?",
        [cid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(totals, (1, 1));
    let trusted = || {
        sink.mirror.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_state WHERE key=? AND value='1')",
            [sink.topics_key(cid)],
            |r| r.get::<_, bool>(0),
        )
    };
    assert!(trusted()?);
    sink.receive(
        &t::UpdatePinnedForumTopic {
            pinned: true,
            peer,
            topic_id: 1,
        }
        .into(),
        None,
    )?;
    assert!(!trusted()?);
    Ok(())
}
