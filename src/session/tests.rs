use super::*;

#[test]
fn story_ids_are_local_to_the_verified_owner() {
    let peer = PeerId::user(5).unwrap().to_ambient_ref();
    let owner = |user_id| grammers_client::tl::types::PeerUser { user_id }.into();
    assert!(verify_story_owner(peer, &owner(5)).is_ok());
    assert!(verify_story_owner(peer, &owner(6)).is_err());
}
use grammers_client::tl::types as t;
use grammers_session::{
    Session,
    types::{ChannelKind, PeerAuth, UpdateState},
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

#[test]
fn sender_does_not_replay_ambiguous_writes_or_hide_flood_wait() {
    use grammers_client::{InvocationError, sender::RetryContext};
    use std::{io, num::NonZeroU32, time::Duration};

    let params = connection_params();
    for error in [
        InvocationError::Io(io::ErrorKind::ConnectionReset.into()),
        InvocationError::Rpc(
            t::RpcError {
                error_code: 420,
                error_message: "FLOOD_WAIT_2".into(),
            }
            .into(),
        ),
    ] {
        let context = RetryContext {
            fail_count: NonZeroU32::MIN,
            slept_so_far: Duration::ZERO,
            error,
        };
        assert!(params.retry_policy.should_retry(&context).is_break());
    }
}

fn owner(id: i64) -> PeerInfo {
    PeerInfo::User {
        id,
        auth: Some(PeerAuth::from_hash(111)),
        bot: Some(false),
        is_self: Some(true),
    }
}

async fn prepare(path: PathBuf) -> Result<Arc<NativeSession>> {
    let session = NativeSession::open(path, true).await?;
    let mut dc = session.dc_option(4)?.unwrap();
    dc.auth_key = Some([42; 256]);
    session.set_dc_option(&dc).await?;
    session.set_home_dc_id(dc.id).await?;
    Ok(session)
}

#[tokio::test]
async fn stopping_a_pending_connection_releases_the_lock() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    let mut tasks = JoinSet::new();
    // The sender creates connections on demand. No request is submitted.
    let (client, handle, mut rx) = start(&session, 1, false, &mut tasks);
    // Keep requests open so normal shutdown on the last sender can't mask
    // a detached runner that survives cancellation.
    let thin = handle.thin;
    drop(handle.session);
    drop(session);
    drop(client);
    drop(tasks);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await?
            .is_none()
    );
    drop(thin);
    NativeSession::open(path, false).await?;
    Ok(())
}

#[tokio::test]
async fn roundtrip_persists_dc_peers_and_positions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    assert!(!path.exists());
    session.activate(owner(7)).await?;
    assert!(NativeSession::open(path.clone(), false).await.is_err());
    let channel = PeerInfo::Channel {
        id: 21,
        auth: Some(PeerAuth::from_hash(-123)),
        kind: Some(ChannelKind::Megagroup),
    };
    session
        .cache_peers(vec![channel.clone(), PeerInfo::Chat { id: 15 }])
        .await?;
    session
        .cache_peer(PeerInfo::Channel {
            id: 21,
            auth: None,
            kind: None,
        })
        .await?;
    session
        .set_update_state(UpdateState::Primary {
            pts: 34,
            date: 33,
            seq: 4,
        })
        .await?;
    session
        .set_update_state(UpdateState::Channel { id: 21, pts: 12 })
        .await?;
    assert!(NativeSession::open(path.clone(), false).await.is_err());
    drop(session);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(path.parent().unwrap().metadata()?.mode() & 0o777, 0o700);
    }
    let restored = NativeSession::open(path.clone(), false).await?;
    assert_eq!(restored.home_dc_id()?, 4);
    assert_eq!(restored.dc_option(4)?.unwrap().auth_key, Some([42; 256]));
    assert_eq!(restored.peer(PeerId::self_user()).await?, Some(owner(7)));
    assert_eq!(restored.peer(channel.id()).await?, Some(channel));
    assert!(
        restored
            .peer_ref(PeerId::chat(15).unwrap())
            .await?
            .is_some()
    );
    let state = restored.updates_state().await?;
    assert_eq!(state.pts, 34);
    assert_eq!((state.channels[0].id, state.channels[0].pts), (21, 12));
    assert!(restored.activate(owner(8)).await.is_err());
    assert_eq!(fs::read_dir(path.parent().unwrap())?.count(), 1);
    Ok(())
}

#[tokio::test]
async fn checkpoint_replaces_an_open_snapshot_and_locks_the_new_file() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    let previous = fs::File::open(&path)?;
    session
        .set_update_state(UpdateState::Primary {
            pts: 7,
            date: 33,
            seq: 4,
        })
        .await?;

    let current = fs::File::open(&path)?;
    assert!(matches!(
        current.try_lock_shared(),
        Err(fs::TryLockError::WouldBlock)
    ));
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        assert_eq!(
            current.metadata()?.file_attributes() & FILE_ATTRIBUTE_TEMPORARY,
            0
        );
    }
    drop(session);
    let before: Value = serde_json::from_reader(previous)?;
    let after: Value = serde_json::from_reader(current)?;
    assert_eq!(before["updates_state"]["pts"], 0);
    assert_eq!(after["updates_state"]["pts"], 7);
    Ok(())
}

#[tokio::test]
async fn failed_login_and_invalid_input_preserve_session_file() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions/test.session");
    assert!(NativeSession::open(path.clone(), false).await.is_err());
    assert!(!path.exists());
    let session = prepare(path.clone()).await?;
    session.activate(owner(1)).await?;
    drop(session);
    let before = fs::read(&path)?;
    let existing = NativeSession::open(path.clone(), true).await?;
    let replacement = existing.fresh().await?;
    assert!(replacement.peer(PeerId::self_user()).await?.is_none());
    let mut dc = replacement.dc_option(replacement.home_dc_id()?)?.unwrap();
    dc.auth_key = Some([16; 256]);
    replacement.set_dc_option(&dc).await?;
    // Grammers may cache the new user before we can verify its identity.
    replacement.cache_peer(owner(2)).await?;
    let err = replacement.activate(owner(2)).await.unwrap_err();
    assert!(err.to_string().starts_with("IDENTITY_MISMATCH:"));
    drop(replacement);
    drop(existing);
    assert_eq!(fs::read(&path)?, before);
    let mut invalid: Value = serde_json::from_slice(&before)?;
    invalid["peer_infos"]["1"]["User"]["id"] = json!(0);
    fs::write(&path, serde_json::to_vec(&invalid)?)?;
    assert!(NativeSession::open(path.clone(), true).await.is_err());
    fs::write(&path, b"SQLite format 3\0secret")?;
    let err = NativeSession::open(path.clone(), true).await.err().unwrap();
    assert!(!format!("{err:#}").contains("secret"));
    assert_eq!(fs::read(&path)?, b"SQLite format 3\0secret");
    Ok(())
}

#[tokio::test]
async fn relogin_keeps_only_the_owner_binding_until_new_credentials_are_verified() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions/test.session");
    let old = prepare(path.clone()).await?;
    old.activate(owner(7)).await?;
    old.cache_peer(PeerInfo::Chat { id: 21 }).await?;
    old.set_update_state(UpdateState::All(grammers_session::types::UpdatesState {
        pts: 7,
        qts: 42,
        ..Default::default()
    }))
    .await?;
    drop(old);

    let new = NativeSession::open(path.clone(), true)
        .await?
        .fresh()
        .await?;
    assert!(!new.has_auth_key()?);
    assert_eq!(new.updates_state().await?.qts, 0);
    assert!(new.peer(PeerId::chat(21).unwrap()).await?.is_none());
    assert!(NativeSession::open(path.clone(), true).await.is_err());
    let mut dc = new.dc_option(new.home_dc_id()?)?.unwrap();
    dc.auth_key = Some([16; 256]);
    new.set_dc_option(&dc).await?;
    new.activate(owner(7)).await?;
    drop(new);
    let saved = NativeSession::open(path, false).await?;
    assert_eq!(saved.dc_option(dc.id)?.unwrap().auth_key, dc.auth_key);
    assert!(saved.dc_option(4)?.unwrap().auth_key.is_none());
    assert_eq!(saved.peer(PeerId::self_user()).await?, Some(owner(7)));
    assert!(saved.peer(PeerId::chat(21).unwrap()).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn doctor_and_loader_reject_unbound_and_out_of_range_sessions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    drop(session);
    validate_file(&fs::File::open(&path)?)?;
    let valid: Value = serde_json::from_slice(&fs::read(&path)?)?;
    let mut no_key = valid.clone();
    no_key["dc_options"]["4"]["auth_key"] = Value::Null;
    fs::write(&path, serde_json::to_vec(&no_key)?)?;
    assert!(validate_file(&fs::File::open(&path)?).is_err());
    let mut invalid_state = valid.clone();
    invalid_state["updates_state"]["channels"] = json!([{"id":i64::MAX,"pts":12}]);
    let mut secondary_only = valid.clone();
    secondary_only["updates_state"]["pts"] = json!(0);
    secondary_only["updates_state"]["qts"] = json!(42);
    let mut invalid = vec![invalid_state, secondary_only];
    for peers in [
        json!({}),
        json!({"7":owner(7),"8":owner(8)}),
        json!({"7":owner(7),"-1":{"Chat":{"id":i64::MIN}}}),
        json!({"7":owner(7),"-1000000000001":{"Channel":{"id":i64::MAX,"auth":null,"kind":null}}}),
    ] {
        let mut data = valid.clone();
        data["peer_infos"] = peers;
        invalid.push(data);
    }
    for data in invalid {
        fs::write(&path, serde_json::to_vec(&data)?)?;
        assert!(validate_file(&fs::File::open(&path)?).is_err());
        assert!(NativeSession::open(path.clone(), false).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn simultaneous_first_logins_cannot_replace_the_winner() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions/test.session");
    let first = prepare(path.clone()).await?;
    let second = prepare(path.clone()).await?;
    first.activate(owner(7)).await?;
    assert!(second.activate(owner(8)).await.is_err());
    drop(second);
    assert!(NativeSession::open(path.clone(), false).await.is_err());
    drop(first);
    let saved = NativeSession::open(path, false).await?;
    assert_eq!(saved.peer(PeerId::self_user()).await?, Some(owner(7)));
    Ok(())
}

#[tokio::test]
async fn erased_cache_is_immediate_in_memory_and_checkpointed_as_a_batch() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    session
        .set_update_state(UpdateState::Primary {
            pts: 7,
            date: 33,
            seq: 4,
        })
        .await?;
    let before = fs::metadata(&path)?.len();
    let erased = SenderPool::new(session.clone(), 1).handle.session;
    let chat = PeerInfo::Chat { id: 21 };
    erased
        .cache_peers(vec![
            chat.clone(),
            owner(8),
            PeerInfo::User {
                id: 7,
                auth: None,
                bot: None,
                is_self: Some(false),
            },
        ])
        .await
        .map_err(anyhow::Error::from_boxed)?;
    assert_eq!(session.peer(chat.id()).await?, Some(chat.clone()));
    assert_eq!(session.peer(PeerId::self_user()).await?, Some(owner(7)));
    assert_eq!(fs::metadata(&path)?.len(), before);
    session
        .set_update_state(UpdateState::Secondary { qts: 42 })
        .await?;
    assert!(fs::metadata(&path)?.len() > before);
    drop(erased);
    drop(session);
    let saved = NativeSession::open(path, false).await?;
    assert_eq!(saved.peer(PeerId::self_user()).await?, Some(owner(7)));
    assert_eq!(saved.peer(chat.id()).await?, Some(chat));
    assert_eq!(saved.updates_state().await?.qts, 42);
    Ok(())
}

#[tokio::test]
async fn dialog_warming_filters_by_scope_and_preserves_updates() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let cfg = Config::from_values(
        [(
            "TELEGRAM_ALLOWED_CHAT_IDS".into(),
            "-1000000000042:12".into(),
        )]
        .into(),
        &tmp.path().join("synthetic.env"),
    )?;
    let path = cfg.session_path("default");
    let app = App::start(cfg, true).await?;
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    session
        .set_update_state(UpdateState::Channel { id: 42, pts: 11 })
        .await?;
    let handle = SenderPool::new(session.clone(), 1).handle;
    let account = Account {
        label: "default".into(),
        user_id: 7,
        // The sender runner is never started. Any unexpected RPC fails.
        session: handle.session.clone(),
        client: Client::new(handle),
    };
    let channel = |id| {
        e::Chat::ChannelForbidden(t::ChannelForbidden {
            broadcast: false,
            megagroup: true,
            monoforum: false,
            id,
            access_hash: 77,
            title: String::new(),
            until_date: None,
        })
    };
    warm(&app, &account, &[channel(42), channel(43)], &[]).await?;
    app.mirror
        .set_alias("default", -1000000000042, Some("team"))?;
    let peer = resolve(&app, &account, &Peer::Name("team".into())).await?;
    assert_eq!(peer.auth.hash(), 77);
    for chat in [Peer::Id(-1000000000042), Peer::Name("t.me/c/42/12".into())] {
        assert_eq!(peer, resolve(&app, &account, &chat).await?);
    }
    for chat in [Peer::Id(-1000000000043), Peer::Name("t.me/c/43/12".into())] {
        let err = resolve(&app, &account, &chat).await.unwrap_err();
        assert!(err.to_string().starts_with("ACCESS_DENIED:"));
    }
    let err = verified(&app, &account, peer, 42, Some(13))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().starts_with("ACCESS_DENIED:"));
    drop(account);
    drop(session);
    let saved = NativeSession::open(path, false).await?;
    assert_eq!(saved.peer_ref(peer.id).await?, Some(peer));
    assert!(saved.peer(PeerId::channel(43).unwrap()).await?.is_none());
    assert_eq!(saved.updates_state().await?.channels[0].pts, 11);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_public_and_linked_session_files() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = tempfile::tempdir()?;
    let cfg = Config::from_values(Default::default(), &root.path().join("test.env"))?;
    symlink(root.path(), &cfg.data_dir)?;
    assert!(check_label(&cfg, "default").is_err());
    let path = root.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    drop(session);
    let link = path.with_extension("other");
    symlink(&path, &link)?;
    assert!(NativeSession::open(link.clone(), true).await.is_err());
    fs::remove_file(&link)?;
    fs::hard_link(&path, &link)?;
    assert!(NativeSession::open(path.clone(), true).await.is_err());
    fs::remove_file(&link)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    assert!(NativeSession::open(path, true).await.is_err());
    Ok(())
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn save_does_not_replace_a_changed_destination() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    fs::rename(&path, path.with_extension("old"))?;
    fs::write(&path, b"unrelated file")?;
    session.cache_peer(PeerInfo::Chat { id: 17 }).await?;
    assert!(
        session
            .set_update_state(UpdateState::Secondary { qts: 1 })
            .await
            .is_err()
    );
    drop(session);
    assert_eq!(fs::read(path)?, b"unrelated file");
    Ok(())
}

#[test]
fn identity_accepts_only_active_names() {
    let name = |active, expired| {
        e::Username::Username(t::Username {
            editable: false,
            deletable: false,
            active,
            expired,
            username: "Second".into(),
        })
    };
    assert!(matches_name("@PRIMARY", Some("primary"), &[]));
    assert!(matches_name("second", None, &[name(true, false)]));
    assert!(!matches_name(
        "second",
        Some("primary"),
        &[name(false, false)]
    ));
    assert!(!matches_name("second", None, &[name(true, true)]));
    assert!(!matches_name("second", Some("second"), &[name(true, true)]));
    assert!(!matches_name("", None, &[]));
}

#[tokio::test]
async fn identity_mismatch_never_publishes_new_credentials() -> Result<()> {
    use grammers_client::tl::{Deserializable, Serializable};
    let tmp = tempfile::tempdir()?;
    let cfg = Config::from_values(
        [("TELEGRAM_EXPECTED_USERNAME".into(), "@Allowed".into())].into(),
        &tmp.path().join("test.env"),
    )?;
    let path = cfg.session_path("default");
    let session = prepare(path.clone()).await?;
    let client = Client::new(SenderPool::new(session.clone(), 1).handle);
    let user = |name: &str| {
        // TL User flags for self, access_hash and username.
        let flags: u32 = (1 << 10) | 1 | (1 << 3);
        let raw = [
            flags.to_bytes(),
            0u32.to_bytes(),
            7i64.to_bytes(),
            111i64.to_bytes(),
            name.to_owned().to_bytes(),
        ]
        .concat();
        User::from_raw(&client, t::User::from_bytes(&raw).unwrap().into())
    };
    let err = identity(&cfg, "default", &session, user("private"))
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("IDENTITY_MISMATCH:"));
    assert!(!err.to_string().contains("private"));
    assert!(!path.exists());
    assert_eq!(
        identity(&cfg, "default", &session, user("allowed")).await?,
        7
    );
    assert!(path.exists());
    Ok(())
}

#[test]
fn parses_exact_peer_targets_and_alias_precedence() -> Result<()> {
    let channel = Target::Id(PeerId::channel(321).unwrap());
    let alias = |s: &str| Ok((s == "alias").then_some(-6));
    let name = |s: &str| Peer::Name(s.into());
    for chat in [
        Peer::Id(-1000000000321),
        name("-1000000000321"),
        name("https://t.me/c/321/42/7?single"),
        name("HTTP://WWW.TELEGRAM.ME/C/321/"),
    ] {
        assert_eq!(target(&chat, 9, alias)?, channel);
    }
    assert_eq!(
        target(&name(" me "), 9, alias)?,
        Target::Id(PeerId::user(9).unwrap())
    );
    assert_eq!(
        target(&name("alias"), 9, alias)?,
        Target::Id(PeerId::chat(6).unwrap())
    );
    for text in [
        "@alias",
        "telegram.me/alias",
        "t.me/s/alias/33",
        "www.t.me/S/alias/?q=https://t.me/other",
    ] {
        assert_eq!(target(&name(text), 9, alias)?, Target::Username("alias"));
    }
    assert_eq!(
        target(&name("+1 (555) 1212"), 9, alias)?,
        Target::Phone("15551212".into())
    );
    for invalid in [json!(false), json!(null), json!(1.5), json!({"id": 9})] {
        assert!(serde_json::from_value::<Peer>(invalid).is_err());
    }
    for bad in [
        Peer::Id(0),
        Peer::Id(-1000000000000),
        Peer::Id(i64::MAX),
        Peer::Id(i64::MIN),
        name("http://t.me.evil/alias"),
        name("t.me/c/321/foo"),
        name("t.me/c/9223372036854775807/1"),
        name("t.me/c/1002147483648/1"),
        name("t.me/+invite"),
        name("+phone"),
    ] {
        assert!(target(&bad, 9, alias).is_err());
    }
    Ok(())
}

#[test]
fn malformed_links_cannot_change_peers_or_fall_back_to_aliases() {
    for text in [
        "https://t.me@other/alias",
        "https://other@t.me/alias",
        "https://t.me:443/alias",
        "ftp://t.me/alias",
        "t.me/a%6Cias",
        "t.me/alice/../bobbie",
        "t.me/s//alice",
        "t.me/c/+321",
        "t.me/c/0321",
        "t.me/c/321//",
        "t.me/c/321?bad query",
        "t.me/alice/42#anchor",
        "t.me/alice/٤٢",
        "t.me/алиса",
        "t.me/1234",
        "t.me/abc",
    ] {
        let err = target(&Peer::Name(text.into()), 9, |_| {
            panic!("unexpected alias lookup")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), INVALID_CHAT, "{text}");
    }
}

#[test]
fn qr_waits_for_login_token_update() {
    let short =
        |update| UpdatesLike::Updates(e::Updates::UpdateShort(t::UpdateShort { update, date: 42 }));
    assert!(auth::accepted(&short(e::Update::LoginToken)));
    assert!(auth::accepted(&UpdatesLike::Updates(
        t::UpdatesCombined {
            updates: vec![e::Update::Config, e::Update::LoginToken],
            users: vec![],
            chats: vec![],
            date: 42,
            seq_start: 1,
            seq: 2,
        }
        .into()
    )));
    assert!(!auth::accepted(&UpdatesLike::ConnectionClosed));
    assert!(!auth::accepted(&UpdatesLike::Updates(e::Updates::TooLong)));
}

#[test]
fn topic_requires_local_reply_or_explicit_top() -> Result<()> {
    use grammers_client::tl::{Deserializable, Serializable};
    let cid = -1000000000007;
    let mut msg = record::tests::fixture(t::PeerChannel { channel_id: 7 }.into(), 41);
    let mut header = t::MessageReplyHeader::from_bytes(&0u32.to_bytes())?;
    header.reply_to_msg_id = Some(3);
    header.reply_to_top_id = Some(9);
    msg.reply_to = Some(header.clone().into());
    assert!(verify_target(&msg.clone().into(), cid, 41, Some(9), false).is_err());
    header.forum_topic = true;
    header.reply_to_peer_id = Some(t::PeerChannel { channel_id: 8 }.into());
    msg.reply_to = Some(header.clone().into());
    assert_eq!(
        verify_target(&msg.clone().into(), cid, 41, Some(9), true)?,
        Some(9)
    );
    header.reply_to_top_id = None;
    msg.reply_to = Some(header.clone().into());
    assert!(verify_target(&msg.clone().into(), cid, 41, Some(3), true).is_err());
    header.reply_to_peer_id = None;
    msg.reply_to = Some(header.into());
    assert_eq!(verify_target(&msg.into(), cid, 41, Some(3), true)?, Some(3));
    Ok(())
}

#[test]
fn message_scope_rejects_empty_cross_chat_and_cross_topic() -> Result<()> {
    let cid = -1000000000007;
    let peer = e::Peer::Channel(t::PeerChannel { channel_id: 7 });
    let empty = e::Message::Empty(t::MessageEmpty {
        id: 41,
        peer_id: Some(peer.clone()),
    });
    assert!(verify_target(&empty, cid, 41, None, true).is_err());
    let service = |action| {
        e::Message::Service(t::MessageService {
            id: 41,
            peer_id: peer.clone(),
            action,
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
            date: 42,
            reactions: None,
            ttl_period: None,
        })
    };
    let normal = service(e::MessageAction::PinMessage);
    assert!(verify_target(&normal, cid, 40, None, true).is_err());
    assert!(verify_target(&normal, cid - 1, 41, None, true).is_err());
    assert!(verify_target(&normal, cid, 41, Some(1), false).is_err());
    assert_eq!(verify_target(&normal, cid, 41, Some(1), true)?, Some(1));
    let topic = service(e::MessageAction::TopicCreate(t::MessageActionTopicCreate {
        title_missing: false,
        title: "Test".into(),
        icon_color: 0,
        icon_emoji_id: None,
    }));
    assert_eq!(verify_target(&topic, cid, 41, None, true)?, Some(41));
    assert!(verify_target(&topic, cid, 41, Some(1), true).is_err());
    Ok(())
}
