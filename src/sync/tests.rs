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

fn draft(channel_id: i64, top: Option<i32>, text: Option<&str>) -> e::Update {
    let draft = match text {
        Some(text) => t::DraftMessage {
            no_webpage: false,
            invert_media: false,
            reply_to: crate::compose::header(top, None).map(Into::into),
            message: text.into(),
            entities: None,
            media: None,
            date: 123,
            effect: None,
            suggested_post: None,
            rich_message: None,
        }
        .into(),
        None => t::DraftMessageEmpty { date: None }.into(),
    };
    t::UpdateDraftMessage {
        peer: t::PeerChannel { channel_id }.into(),
        top_msg_id: top,
        saved_peer_id: None,
        draft,
    }
    .into()
}

fn drafts(sink: &Sink) -> Result<Value> {
    Ok(sink.mirror.lock()?.query_row(
        "SELECT json_group_array(json_array(account,chat_id,topic_id,text,reply_to_id)
            ORDER BY account,chat_id,topic_id) FROM drafts",
        [],
        |r| r.get(0),
    )?)
}

#[test]
fn live_general_draft_replaces_and_clears_both_keys_only_in_scope() -> Result<()> {
    let cid = channel(888);
    let (_dir, sink) = fixture(&format!("{cid}:1"))?;
    sink.mirror
        .upsert_chat("a", &json!({"id":cid,"is_forum":true}))?;
    sink.mirror.lock()?.execute(
        "INSERT INTO drafts(account,chat_id,topic_id,text) VALUES
            ('a',?1,0,'legacy'),('a',?1,5,'neighbor'),('a',101,0,'other chat'),('b',?1,1,'other account')",
        [cid],
    )?;
    for top in [None, Some(1)] {
        sink.receive(&draft(888, top, Some("general")), None)?;
        for invalid in [0, -1, 5] {
            sink.receive(&draft(888, Some(invalid), Some("invalid")), None)?;
            sink.receive(&draft(888, Some(invalid), None), None)?;
        }
        let mut saved = draft(888, top, None);
        if let e::Update::DraftMessage(d) = &mut saved {
            d.saved_peer_id = Some(t::PeerUser { user_id: 7 }.into());
        }
        sink.receive(&saved, None)?;
        assert_eq!(
            drafts(&sink)?,
            json!([
                ["a", cid, 1, "general", null],
                ["a", cid, 5, "neighbor", null],
                ["a", 101, 0, "other chat", null],
                ["b", cid, 1, "other account", null]
            ])
        );
        sink.mirror.lock()?.execute(
            "INSERT INTO drafts(account,chat_id,topic_id,text) VALUES('a',?,0,'legacy')",
            [cid],
        )?;
        sink.receive(&draft(888, top, None), None)?;
        assert_eq!(
            drafts(&sink)?,
            json!([
                ["a", cid, 5, "neighbor", null],
                ["a", 101, 0, "other chat", null],
                ["b", cid, 1, "other account", null]
            ])
        );
    }
    Ok(())
}

#[test]
fn live_draft_needs_matching_forum_evidence_before_a_topic_grant_applies() -> Result<()> {
    let cid = channel(888);
    let (_dir, sink) = fixture(&format!("{cid}:5"))?;
    let peer = PeerId::channel(888).unwrap().to_ambient_ref();
    let peers = |id, forum| PeerMap::from([(cid, (peer, json!({"id":id,"is_forum":forum})))]);
    let update = draft(888, Some(5), Some("thread"));
    sink.mirror
        .upsert_chat("b", &json!({"id":cid,"is_forum":true}))?;
    sink.receive(&update, None)?;
    sink.receive(&update, Some(&peers(channel(889), true)))?;
    sink.receive(&update, Some(&peers(cid, false)))?;
    assert_eq!(drafts(&sink)?, json!([]));
    sink.receive(&update, Some(&peers(cid, true)))?;
    assert_eq!(drafts(&sink)?, json!([["a", cid, 5, "thread", null]]));
    sink.receive(&draft(888, Some(5), None), None)?;
    // A current non-forum entity supersedes cached forum status.
    sink.receive(&update, Some(&peers(cid, false)))?;
    sink.receive(&update, None)?;
    assert_eq!(drafts(&sink)?, json!([]));
    Ok(())
}

#[test]
fn unverified_draft_threads_are_unscoped_for_whole_chat_access() -> Result<()> {
    let cid = channel(888);
    let (_dir, sink) = fixture("")?;
    sink.receive(&draft(888, Some(5), Some("unknown")), None)?;
    assert_eq!(drafts(&sink)?, json!([["a", cid, 0, "unknown", 5]]));
    sink.mirror
        .upsert_chat("a", &json!({"id":cid,"is_forum":false}))?;
    sink.receive(&draft(888, Some(1), Some("ordinary")), None)?;
    assert_eq!(drafts(&sink)?, json!([["a", cid, 0, "ordinary", null]]));
    Ok(())
}

#[tokio::test]
async fn draft_refresh_uses_response_entities_and_respects_live_clears() -> Result<()> {
    let cid = channel(888);
    let (_dir, sink) = fixture(&format!("{cid}:1,{}:1,{}:1", channel(889), channel(890)))?;
    let account = Account::offline("a", 42);
    let channel_entity = |id: i64, forum| {
        let raw = [
            0u32.to_bytes(),
            0u32.to_bytes(),
            id.to_bytes(),
            String::new().to_bytes(),
            e::ChatPhoto::Empty.to_bytes(),
            123i32.to_bytes(),
        ]
        .concat();
        let mut c = t::Channel::from_bytes(&raw).unwrap();
        c.megagroup = true;
        c.forum = forum;
        e::Chat::Channel(c)
    };
    let response: e::Updates = t::Updates {
        chats: vec![channel_entity(888, true), channel_entity(889, false)],
        users: vec![],
        updates: vec![
            draft(888, None, Some("general")),
            draft(888, Some(2), Some("denied")),
            draft(889, Some(1), Some("ordinary")),
            draft(890, Some(1), Some("unknown")),
        ],
        date: 123,
        seq: 1,
    }
    .into();
    let started = std::time::Instant::now();
    sink.mirror
        .upsert_chat("a", &json!({"id":cid,"is_forum":false,"in_dialogs":true}))?;
    sink.draft_snapshot(&account, started, response.clone())?;
    assert_eq!(drafts(&sink)?, json!([]));

    sink.draft_snapshot(&account, std::time::Instant::now(), response.clone())?;
    assert_eq!(drafts(&sink)?, json!([["a", cid, 1, "general", null]]));
    let started = std::time::Instant::now();
    sink.receive(&draft(888, None, None), None)?;
    sink.draft_snapshot(&account, started, response)?;
    assert_eq!(drafts(&sink)?, json!([]));

    // Both old mirror keys can predate the first full forum entity.
    let (_dir, fresh) = fixture(&format!("{cid}:1"))?;
    fresh.mirror.lock()?.execute(
        "INSERT INTO drafts(account,chat_id,topic_id,text) VALUES ('a',?1,0,'legacy'),('a',?1,1,'general')",
        [cid],
    )?;
    let clear = t::UpdatesCombined {
        chats: vec![channel_entity(888, true)],
        users: vec![],
        updates: vec![draft(888, None, None)],
        date: 123,
        seq_start: 1,
        seq: 1,
    };
    fresh.draft_snapshot(&account, std::time::Instant::now(), clear.into())?;
    assert_eq!(drafts(&fresh)?, json!([]));
    Ok(())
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
fn live_events_distinguish_service_notifications_from_messages() -> Result<()> {
    let (_dir, sink) = fixture("")?;
    let mut rx = sink.events.subscribe();
    let peer = e::Peer::User(t::PeerUser { user_id: 101 });
    sink.receive(&incoming(message(peer.clone(), 7, "hello")), None)?;
    assert_eq!(rx.try_recv()?["service"], false);
    let pin = t::MessageService {
        id: 8,
        peer_id: peer,
        action: e::MessageAction::PinMessage,
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        from_id: None,
        saved_peer_id: None,
        reply_to: None,
        date: 124,
        reactions: None,
        ttl_period: None,
    };
    sink.receive(
        &t::UpdateNewMessage {
            message: pin.into(),
            pts: 2,
            pts_count: 1,
        }
        .into(),
        None,
    )?;
    let event = rx.try_recv()?;
    assert_eq!(event["kind"], "new");
    assert_eq!(event["service"], true);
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
    sink.mirror.save_topics(
        "a",
        cid,
        &[
            json!({"id":1,"top_message_id":4,"read_inbox_max_id":4,"unread_count":0,"unread_mentions_count":0}),
        ],
        true,
        std::time::Instant::now(),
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

#[test]
fn topic_move_revokes_reaction_and_delete_context() -> Result<()> {
    let (_dir, sink) = fixture("-1000000000888:5")?;
    let cid = channel(888);
    let peer = e::Peer::Channel(t::PeerChannel { channel_id: 888 });
    let mut msg = message(peer.clone(), 7, "topic five");
    let mut header = t::MessageReplyHeader::from_bytes(&0u32.to_bytes())?;
    header.forum_topic = true;
    header.reply_to_top_id = Some(5);
    header.reply_to_msg_id = Some(6);
    msg.reply_to = Some(header.clone().into());
    sink.receive(&incoming(msg.clone()), None)?;
    sink.receive(&reaction(peer.clone(), Some(5), 1, false), None)?;
    assert_eq!(sink.events.last_seq(), 0);
    sink.mirror
        .upsert_chat("a", &json!({"id":cid,"is_forum":true}))?;
    let mut rx = sink.events.subscribe();
    sink.receive(&incoming(msg.clone()), None)?;
    assert_eq!(rx.try_recv()?["reply_to_id"], 6);
    let started = std::time::Instant::now();
    header.reply_to_top_id = Some(8);
    msg.reply_to = Some(header.into());
    sink.receive(&edit(msg), None)?;
    sink.mirror
        .upsert_snapshot("a", &[json!({"chat_id":cid,"id":7,"topic_id":5})], started)?;
    for topic in [None, Some(5), Some(8)] {
        sink.receive(&reaction(peer.clone(), topic, 2, false), None)?;
    }
    sink.receive(
        &t::UpdateDeleteChannelMessages {
            channel_id: 888,
            messages: vec![7],
            pts: 3,
            pts_count: 1,
        }
        .into(),
        None,
    )?;
    assert!(rx.try_recv().is_err());
    let topic: Option<i32> =
        sink.mirror
            .lock()?
            .query_row("SELECT topic_id FROM messages WHERE msg_id=7", [], |r| {
                r.get(0)
            })?;
    assert_eq!(topic, None);
    Ok(())
}

#[test]
fn unscoped_delete_before_history_only_fences_the_ordinary_namespace() -> Result<()> {
    let (_dir, sink) = fixture("")?;
    let started = std::time::Instant::now();
    sink.receive(
        &t::UpdateDeleteMessages {
            messages: vec![7],
            pts: 1,
            pts_count: 1,
        }
        .into(),
        None,
    )?;
    sink.mirror.upsert_snapshot(
        "a",
        &[
            json!({"chat_id":101,"id":7,"text":"deleted"}),
            json!({"chat_id":channel(888),"id":7,"text":"channel"}),
            json!({"chat_id":101,"id":8,"text":"neighbor"}),
        ],
        started,
    )?;
    sink.mirror.upsert_snapshot(
        "b",
        &[json!({"chat_id":101,"id":7,"text":"other"})],
        started,
    )?;
    let (n, deleted): (i64, i64) = sink.mirror.lock()?.query_row(
        "SELECT count(*),sum(text='deleted') FROM messages",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((n, deleted), (3, 0));
    Ok(())
}

#[test]
fn stale_history_cannot_undo_reactions_or_publish_a_deleted_message() -> Result<()> {
    let (_dir, sink) = fixture("")?;
    let peer = e::Peer::User(t::PeerUser { user_id: 101 });
    let new = incoming(message(peer.clone(), 7, "original"));
    sink.receive(&new, None)?;
    let started = std::time::Instant::now();
    sink.receive(&reaction(peer.clone(), None, 3, false), None)?;
    sink.mirror.upsert_snapshot(
        "a",
        &[json!({"chat_id":101,"id":7,"reactions":[]})],
        started,
    )?;
    let count: i32 = sink.mirror.lock()?.query_row(
        "SELECT json_extract(reactions_json,'$[0].count') FROM messages",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(count, 3);
    sink.receive(
        &t::UpdateDeleteMessages {
            messages: vec![7],
            pts: 2,
            pts_count: 1,
        }
        .into(),
        None,
    )?;
    let mut rx = sink.events.subscribe();
    sink.receive(&new, None)?;
    sink.receive(&edit(message(peer, 7, "stale edit")), None)?;
    assert!(rx.try_recv().is_err());
    assert_eq!(
        sink.mirror
            .lock()?
            .query_row("SELECT text FROM messages", [], |r| r.get::<_, String>(0))?,
        "original"
    );
    Ok(())
}

#[tokio::test]
async fn listener_checkpoints_only_after_the_entire_batch_commits() -> Result<()> {
    use grammers_client::{
        SenderPool,
        sender::{UpdatesConfiguration, UpdatesReceiver},
    };
    use grammers_session::{storages::MemorySession, updates::UpdatesLike};

    for fail_second in [true, false] {
        let dir = tempdir()?;
        let cfg = Config::from_values(Default::default(), &dir.path().join("test.env"))?;
        let app = App::start(cfg, true).await?;
        if fail_second {
            app.mirror.lock()?.execute_batch(
                "CREATE TRIGGER reject_second BEFORE INSERT ON messages WHEN new.msg_id=8
                 BEGIN SELECT raise(ABORT,'rollback'); END;",
            )?;
        }
        let account = Account::offline("a", 42);
        // Keep the entire test offline. Neither pool has a running sender.
        let pool = SenderPool::new(Arc::new(MemorySession::default()), 1);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let updates = UpdatesReceiver::create(
            pool.handle.thin.clone(),
            account.session.clone(),
            rx,
            UpdatesConfiguration { catch_up: false },
        )
        .await
        .map_err(anyhow::Error::from_boxed)?;
        let peer = e::Peer::User(t::PeerUser { user_id: 101 });
        let first = incoming(message(peer.clone(), 7, "first"));
        let second = t::UpdateNewMessage {
            message: message(peer, 8, "second").into(),
            pts: 2,
            pts_count: 1,
        }
        .into();
        tx.send(UpdatesLike::Updates(
            t::Updates {
                updates: vec![first, second],
                users: vec![],
                chats: vec![],
                date: 123,
                seq: 1,
            }
            .into(),
        ))
        .await
        .unwrap();
        let mut events = app.events.subscribe();
        let listener = tokio::spawn(listen(app.clone(), account.clone(), updates));
        tokio::time::timeout(Duration::from_secs(3), async {
            events.recv().await.unwrap();
            if !fail_second {
                // Even a stop requested while the batch is in progress must
                // finish committing it before the checkpoint.
                app.stop.cancel();
            }
            listener.await.unwrap();
        })
        .await?;
        let state = account
            .session
            .updates_state()
            .await
            .map_err(anyhow::Error::from_boxed)?;
        assert_eq!(state.pts, if fail_second { 0 } else { 2 });
        assert_eq!(app.events.last_seq(), if fail_second { 1 } else { 2 });
    }
    Ok(())
}

#[test]
fn private_delete_also_resolves_a_transcript_written_before_ingestion() -> Result<()> {
    let (_dir, sink) = fixture("")?;
    let text = json!({"text":"orphan"});
    for chat in [101, channel(888)] {
        sink.mirror.save_transcript("a", chat, 7, 33, &text)?;
    }
    sink.receive(
        &t::UpdateDeleteMessages {
            messages: vec![7],
            pts: 1,
            pts_count: 1,
        }
        .into(),
        None,
    )?;
    assert!(sink.mirror.transcript("a", 101, 7, 33)?.is_none());
    assert!(sink.mirror.save_transcript("a", 101, 7, 33, &text).is_err());
    assert!(sink.mirror.transcript("a", channel(888), 7, 33)?.is_some());
    Ok(())
}
