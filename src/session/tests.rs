use super::*;
use grammers_client::tl::types as t;
use grammers_session::types::{ChannelKind, PeerAuth, UpdateState};
use serde_json::json;
use std::fs;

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
    assert!(replacement.activate(owner(2)).await.is_err());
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
    let account = Account {
        label: "default".into(),
        user_id: 7,
        // The sender runner is never started. Any unexpected RPC fails.
        client: Client::new(SenderPool::new(session.clone(), 1).handle),
    };
    SESSIONS
        .lock()
        .unwrap()
        .insert(path.clone(), Arc::downgrade(&session));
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
    let peer = resolve(&app, &account, &json!("team")).await?;
    assert_eq!(peer.auth.hash(), 77);
    assert_eq!(peer, resolve(&app, &account, &json!("t.me/c/42/12")).await?);
    assert!(
        resolve(&app, &account, &json!("t.me/c/43/12"))
            .await
            .is_err()
    );
    let err = verified(&app, &account, peer, 42, Some(13))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().starts_with("ACCESS_DENIED:"));
    SESSIONS.lock().unwrap().remove(&path);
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

#[cfg(unix)]
#[tokio::test]
async fn save_does_not_replace_a_changed_destination() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("sessions/test.session");
    let session = prepare(path.clone()).await?;
    session.activate(owner(7)).await?;
    fs::rename(&path, path.with_extension("old"))?;
    fs::write(&path, b"unrelated file")?;
    assert!(session.cache_peer(PeerInfo::Chat { id: 17 }).await.is_err());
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
    for chat in [
        json!(-1000000000321_i64),
        json!("-1000000000321"),
        json!("https://t.me/c/321/42/7?single"),
    ] {
        assert_eq!(target(&chat, 9, alias)?, channel);
    }
    assert_eq!(
        target(&json!(" me "), 9, alias)?,
        Target::Id(PeerId::user(9).unwrap())
    );
    assert_eq!(
        target(&json!("alias"), 9, alias)?,
        Target::Id(PeerId::chat(6).unwrap())
    );
    for name in ["@alias", "telegram.me/alias", "t.me/s/alias/33"] {
        assert_eq!(target(&json!(name), 9, alias)?, Target::Username("alias"));
    }
    assert_eq!(
        target(&json!("+1 (555) 1212"), 9, alias)?,
        Target::Phone("15551212".into())
    );
    for bad in [
        json!(false),
        json!(0),
        json!(-1000000000000_i64),
        json!(i64::MAX),
        json!(null),
        json!("http://t.me.evil/alias"),
        json!("t.me/c/321/foo"),
        json!("t.me/+invite"),
        json!("+phone"),
    ] {
        assert!(target(&bad, 9, alias).is_err());
    }
    Ok(())
}

#[test]
fn qr_waits_for_login_token_update() {
    let short =
        |update| UpdatesLike::Updates(e::Updates::UpdateShort(t::UpdateShort { update, date: 42 }));
    assert!(auth::accepted(&short(e::Update::LoginToken)));
    assert!(!auth::accepted(&UpdatesLike::ConnectionClosed));
    assert!(!auth::accepted(&UpdatesLike::Updates(e::Updates::TooLong)));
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
