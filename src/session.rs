//! Native Telegram sessions and the access checks shared by live tools.
use crate::{Account, App, Config, record};
use anyhow::{Context, Result, ensure};
use grammers_client::{
    Client, SenderPool,
    client::ClientConfiguration,
    message::Message,
    peer::{Peer, User},
    sender::{SenderPoolFatHandle, UpdatesConfiguration},
    tl::{enums as e, functions as f},
};
use grammers_session::{
    Session,
    types::{PeerId, PeerInfo, PeerKind, PeerRef},
    updates::UpdatesLike,
};
use regex::Regex;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, Weak},
};
use tokio::sync::mpsc::Receiver;

mod auth;
mod storage;
#[cfg(test)]
mod tests;
use storage::NativeSession;

pub use auth::login;
pub type Updates = grammers_client::client::UpdateStream;

// Client does not expose its session. Keep only weak references so the pool
// remains the owner of the file lock and each account uses its own access hashes.
static SESSIONS: LazyLock<Mutex<HashMap<PathBuf, Weak<NativeSession>>>> =
    LazyLock::new(Default::default);

fn start(
    session: &Arc<NativeSession>,
    api_id: i32,
    auto_cache_peers: bool,
) -> (Client, SenderPoolFatHandle, Receiver<UpdatesLike>) {
    let SenderPool {
        runner,
        handle,
        updates,
    } = SenderPool::new(session.clone(), api_id);
    tokio::spawn(runner.run());
    let client =
        Client::with_configuration(handle.clone(), ClientConfiguration { auto_cache_peers });
    (client, handle, updates)
}

fn check_label(cfg: &Config, label: &str) -> Result<()> {
    ensure!(
        cfg.labels.iter().any(|name| name == label),
        "UNKNOWN_ACCOUNT: use a configured account label"
    );
    Ok(())
}

fn matches_name(expected: &str, primary: Option<&str>, names: &[e::Username]) -> bool {
    let expected = expected.trim().trim_start_matches('@');
    !expected.is_empty()
        && (primary.is_some_and(|s| s.eq_ignore_ascii_case(expected))
            || names.iter().any(|e::Username::Username(name)| {
                name.active && !name.expired && name.username.eq_ignore_ascii_case(expected)
            }))
}

async fn identity(cfg: &Config, label: &str, session: &NativeSession, user: User) -> Result<i64> {
    let e::User::User(me) = &user.raw else {
        anyhow::bail!("AUTH_REQUIRED: unavailable Telegram account");
    };
    ensure!(
        me.is_self && !me.deleted && !me.bot && PeerId::user(me.id).is_some(),
        "IDENTITY_MISMATCH: expected an active Telegram user session"
    );
    if let Some(expected) = cfg.expected_username(label) {
        ensure!(
            matches_name(
                expected,
                me.username.as_deref(),
                me.usernames.as_deref().unwrap_or_default()
            ),
            "IDENTITY_MISMATCH: Telegram username does not match the configured account"
        );
    }
    session.activate(PeerInfo::from(me)).await?;
    Ok(me.id)
}

pub(crate) async fn connect(cfg: &Config, label: &str) -> Result<(Account, Updates, User)> {
    check_label(cfg, label)?;
    let path = cfg.session_path(label);
    let session = NativeSession::open(path.clone(), false).await?;
    ensure!(
        session.has_auth_key()?,
        "AUTH_REQUIRED: missing Telegram authorization key"
    );
    // Under an allowlist, filter raw dialog and username results before
    // caching. The automatic cache would also retain unrelated participants.
    let (client, _, rx) = start(&session, cfg.api_id(label)?, !cfg.restricted());
    ensure!(
        client.is_authorized().await?,
        "AUTH_REQUIRED: Telegram session expired"
    );
    let user = client.get_me().await?;
    let user_id = identity(cfg, label, &session, user.clone()).await?;
    let updates = client
        .stream_updates(rx, UpdatesConfiguration { catch_up: true })
        .await
        .map_err(anyhow::Error::from_boxed)?;
    let mut sessions = SESSIONS
        .lock()
        .map_err(|_| anyhow::anyhow!("SESSION_ERROR: cache unavailable"))?;
    sessions.retain(|_, session| session.strong_count() != 0);
    sessions.insert(path, Arc::downgrade(&session));
    Ok((
        Account {
            label: label.to_owned(),
            client,
            user_id,
        },
        updates,
        user,
    ))
}

const INVALID_CHAT: &str =
    "INVALID_CHAT: expected a signed chat ID, alias, @username, phone, Telegram link or me";
const NOT_FOUND: &str = "CHAT_NOT_FOUND: cannot resolve this peer";
const DENIED: &str = "ACCESS_DENIED: chat outside the configured scope";

#[derive(Debug, PartialEq)]
enum Target<'a> {
    Id(PeerId),
    Username(&'a str),
    Phone(String),
}

fn target<'a>(
    chat: &'a Value,
    user_id: i64,
    alias: impl FnOnce(&str) -> Result<Option<i64>>,
) -> Result<Target<'a>> {
    static USERNAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]{3,31}$").unwrap());
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?i-u:(?:https?://)?(?:www\.)?(?:t\.me|telegram\.me)/",
            r"(?:c/([1-9][0-9]*)|(?:s/)?([a-z][a-z0-9_]{3,31})))",
            r"(?:/[0-9]+)*/?(?:\?\S*)?$",
        ))
        .unwrap()
    });
    let by_id = |id| {
        PeerId::from_bot_api_dialog_id(id)
            .map(Target::Id)
            .context(INVALID_CHAT)
    };
    if let Some(id) = chat.as_i64() {
        return by_id(id);
    }
    let text = chat
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context(INVALID_CHAT)?;
    if text.eq_ignore_ascii_case("me") || text.eq_ignore_ascii_case("self") {
        return by_id(user_id);
    }
    if let Some(phone) = text.strip_prefix('+') {
        let digits: String = phone
            .chars()
            .filter(|c| !matches!(c, ' ' | '-' | '(' | ')'))
            .collect();
        ensure!(
            !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()),
            "{INVALID_CHAT}"
        );
        return Ok(Target::Phone(digits));
    }
    if let Ok(id) = text.parse::<i64>() {
        return by_id(id);
    }
    if let Some(link) = LINK.captures(text) {
        if let Some(channel) = link.get(1) {
            return channel
                .as_str()
                .parse()
                .ok()
                .and_then(PeerId::channel)
                .map(Target::Id)
                .context(INVALID_CHAT);
        }
        return Ok(Target::Username(
            link.get(2).context(INVALID_CHAT)?.as_str(),
        ));
    }
    if !text.starts_with('@')
        && !text.contains('/')
        && let Some(id) = alias(text)?
    {
        return by_id(id);
    }
    let name = text.strip_prefix('@').unwrap_or(text);
    ensure!(USERNAME.is_match(name), "{INVALID_CHAT}");
    Ok(Target::Username(name))
}

fn live_session(app: &App, account: &Account) -> Result<Arc<NativeSession>> {
    SESSIONS
        .lock()
        .map_err(|_| anyhow::anyhow!("SESSION_ERROR: cache unavailable"))?
        .get(&app.config.session_path(&account.label))
        .and_then(Weak::upgrade)
        .context("SESSION_ERROR: account session unavailable")
}

pub(crate) async fn warm(
    app: &App,
    account: &Account,
    chats: &[e::Chat],
    users: &[e::User],
) -> Result<()> {
    let peers = chats
        .iter()
        .map(PeerInfo::from)
        .chain(users.iter().map(PeerInfo::from))
        .filter(|p| {
            p.auth().is_some()
                && p.id()
                    .bot_api_dialog_id()
                    .is_some_and(|id| app.config.visible(id))
        })
        .collect();
    live_session(app, account)?.cache_peers(peers).await?;
    Ok(())
}

async fn numeric(app: &App, account: &Account, id: PeerId) -> Result<PeerRef> {
    let cid = id.bot_api_dialog_id().context(INVALID_CHAT)?;
    ensure!(app.config.visible(cid), "{DENIED}");
    let session = live_session(app, account)?;
    if let Some(peer) = session.peer_ref(id).await? {
        return Ok(peer);
    }
    if id.kind() == PeerKind::Chat || cid == account.user_id {
        return Ok(id.to_ambient_ref());
    }
    // A numeric ID alone lacks the access hash needed by most MTProto calls.
    // Warm the cache from a bounded dialog page before trying ambient authority.
    app.charge(&account.label, "dialogs", None)?;
    let page = account
        .client
        .invoke(&f::messages::GetDialogs {
            exclude_pinned: false,
            folder_id: None,
            offset_date: 0,
            offset_id: 0,
            offset_peer: e::InputPeer::Empty,
            limit: 100,
            hash: 0,
        })
        .await?;
    match page {
        e::messages::Dialogs::Dialogs(d) => warm(app, account, &d.chats, &d.users).await?,
        e::messages::Dialogs::Slice(d) => warm(app, account, &d.chats, &d.users).await?,
        e::messages::Dialogs::NotModified(_) => {}
    }
    if let Some(peer) = session.peer_ref(id).await? {
        return Ok(peer);
    }
    let peer = account.client.resolve_peer(id.to_ambient_ref()).await?;
    let info = PeerInfo::from(&peer);
    ensure!(info.id() == id && info.auth().is_some(), "{NOT_FOUND}");
    session.cache_peer(info).await?;
    session.peer_ref(id).await?.context(NOT_FOUND)
}

/// Resolves only the peer. The caller must authorize the actual topic or
/// require whole-chat access before exposing content or dispatching a write.
pub async fn resolve(app: &App, account: &Account, chat: &Value) -> Result<PeerRef> {
    let target = target(chat, account.user_id, |name| {
        app.mirror.alias(&account.label, name)
    })?;
    let cache_manually = app.config.restricted() || matches!(target, Target::Phone(_));
    if !matches!(target, Target::Id(_)) {
        app.charge(&account.label, "resolve", None)?;
    }
    let peer = match target {
        Target::Id(id) => return numeric(app, account, id).await,
        Target::Username(name) => account
            .client
            .resolve_username(name)
            .await?
            .context(NOT_FOUND)?,
        Target::Phone(phone) => {
            let e::contacts::ResolvedPeer::Peer(found) = account
                .client
                .invoke(&f::contacts::ResolvePhone { phone })
                .await?;
            let id = PeerId::from(&found.peer);
            let user = found
                .users
                .into_iter()
                .find(|u| PeerId::user(u.id()) == Some(id))
                .context(NOT_FOUND)?;
            Peer::User(User::from_raw(&account.client, user))
        }
    };
    ensure!(
        app.config
            .visible(peer.id().bot_api_dialog_id().context(INVALID_CHAT)?),
        "{DENIED}"
    );
    if cache_manually {
        let info = PeerInfo::from(&peer);
        if info.auth().is_some() {
            live_session(app, account)?.cache_peer(info).await?;
        }
    }
    peer.to_ref()
        .await
        .map_err(anyhow::Error::from_boxed)?
        .context(NOT_FOUND)
}

fn verify_target(
    raw: &e::Message,
    cid: i64,
    id: i32,
    requested: Option<i32>,
    forum: bool,
) -> Result<Option<i32>> {
    ensure!(
        record::chat_id(raw) == Some(cid) && raw.id() == id,
        "MESSAGE_NOT_FOUND: cannot verify this message in the requested chat"
    );
    let actual = if forum {
        record::topic_in(raw, true)
    } else {
        record::topic(raw)
    };
    ensure!(
        requested.is_none() || requested == actual,
        "TOPIC_ACCESS_DENIED: message is outside the requested topic"
    );
    Ok(actual)
}

pub async fn verified(
    app: &App,
    account: &Account,
    peer: PeerRef,
    id: i32,
    topic: Option<i32>,
) -> Result<Message> {
    let cid = peer.id.bot_api_dialog_id().context(INVALID_CHAT)?;
    ensure!(
        id > 0 && topic.is_none_or(|t| t > 0),
        "INVALID_ARGUMENT: expected positive message and topic IDs"
    );
    ensure!(app.config.visible(cid), "{DENIED}");
    if topic.is_some() {
        app.config.require(cid, topic)?;
    }
    app.charge(&account.label, "history", Some(cid))?;
    let message = account
        .client
        .get_messages_by_id(peer, &[id])
        .await?
        .pop()
        .flatten()
        .context("MESSAGE_NOT_FOUND: message unavailable")?;
    let forum = match message.peer() {
        Some(Peer::Group(g)) => matches!(&g.raw, e::Chat::Channel(c) if c.forum),
        Some(Peer::Channel(c)) => c.raw.forum,
        _ => false,
    };
    let actual = verify_target(&message.raw, cid, id, topic, forum)?;
    app.config.require(cid, actual)?;
    Ok(message)
}
