//! Native Telegram sessions and the access checks shared by live tools.
use crate::{Account, App, Config, catalog::Peer, record};
use anyhow::{Context, Result, ensure};
use grammers_client::{
    Client, SenderPool,
    client::ClientConfiguration,
    message::Message,
    peer::{Peer as TelegramPeer, User},
    sender::{ConnectionParams, NoRetries, SenderPoolFatHandle, UpdatesConfiguration},
    tl::{enums as e, functions as f},
};
use grammers_session::{
    types::{PeerId, PeerInfo, PeerKind, PeerRef},
    updates::UpdatesLike,
};
use std::sync::Arc;
use tokio::{sync::mpsc::Receiver, task::JoinSet};

mod auth;
mod storage;
#[cfg(test)]
mod tests;
use storage::NativeSession;

pub use auth::login;
pub use storage::validate_file;
pub type Updates = grammers_client::sender::UpdatesReceiver;

fn connection_params() -> ConnectionParams {
    // The pool cannot distinguish reads from writes. AutoSleep can replay an
    // ambiguous write after an I/O error. New calls still reconnect on demand.
    ConnectionParams {
        retry_policy: Box::new(NoRetries),
        ..Default::default()
    }
}

fn start(
    session: &Arc<NativeSession>,
    api_id: i32,
    auto_cache_peers: bool,
    tasks: &mut JoinSet<()>,
) -> (Client, SenderPoolFatHandle, Receiver<UpdatesLike>) {
    let SenderPool {
        runner,
        handle,
        updates,
    } = SenderPool::with_configuration(session.clone(), api_id, connection_params());
    tasks.spawn(runner.run());
    let client =
        Client::with_configuration(handle.clone(), ClientConfiguration { auto_cache_peers });
    (client, handle, updates)
}

fn check_label(cfg: &Config, label: &str) -> Result<()> {
    ensure!(
        cfg.labels.iter().any(|name| name == label),
        "UNKNOWN_ACCOUNT: use a configured account label"
    );
    // Login also runs outside App::start, before the mirror checks this root.
    ensure!(
        !cfg.data_dir.is_symlink(),
        "SESSION_INVALID: data directory must not be a symlink"
    );
    Ok(())
}

fn matches_name(expected: &str, primary: Option<&str>, names: &[e::Username]) -> bool {
    let expected = expected.trim().trim_start_matches('@');
    if expected.is_empty() {
        return false;
    }
    if let Some(e::Username::Username(name)) = names
        .iter()
        .find(|e::Username::Username(name)| name.username.eq_ignore_ascii_case(expected))
    {
        return name.active && !name.expired;
    }
    primary.is_some_and(|s| s.eq_ignore_ascii_case(expected))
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

pub(crate) async fn connect(
    cfg: &Config,
    label: &str,
) -> Result<(Account, Updates, User, JoinSet<()>)> {
    check_label(cfg, label)?;
    let session = NativeSession::open(cfg.session_path(label), false).await?;
    ensure!(
        session.has_auth_key()?,
        "AUTH_REQUIRED: missing Telegram authorization key"
    );
    // Abort the runner on cancellation (including the connection deadline).
    // It may still be connecting and holding the session file lock.
    let mut tasks = JoinSet::new();
    // Under an allowlist, filter raw dialog and username results before
    // caching. The automatic cache would also retain unrelated participants.
    let (client, handle, rx) = start(&session, cfg.api_id(label)?, !cfg.restricted(), &mut tasks);
    ensure!(
        client.is_authorized().await?,
        "AUTH_REQUIRED: Telegram session expired"
    );
    let user = client.get_me().await?;
    let user_id = identity(cfg, label, &session, user.clone()).await?;
    // Keep batches intact so the mirror can commit all their messages before
    // checkpointing the corresponding Telegram update position.
    let updates = Updates::create(
        handle.thin.clone(),
        handle.session.clone(),
        rx,
        UpdatesConfiguration { catch_up: true },
    )
    .await
    .map_err(anyhow::Error::from_boxed)?;
    // The runtime owns the runner until it retires this specific account.
    Ok((
        Account {
            label: label.to_owned(),
            client,
            user_id,
            session: handle.session,
        },
        updates,
        user,
        tasks,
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

// grammers 0.12's PeerId::channel eagerly evaluates the signed ID even
// for out-of-range values. A link or session file can contain any i64.
fn channel_id(bare: i64) -> Option<PeerId> {
    const CHANNEL_BASE: i64 = -1_000_000_000_000;
    if bare <= 0 {
        return None;
    }
    PeerId::from_bot_api_dialog_id(CHANNEL_BASE.checked_sub(bare)?)
}

fn username(name: &str) -> Result<Target<'_>> {
    const USERNAME_LENGTH: std::ops::RangeInclusive<usize> = 4..=32;
    let mut bytes = name.bytes();
    ensure!(
        USERNAME_LENGTH.contains(&name.len())
            && bytes.next().is_some_and(|c| c.is_ascii_alphabetic())
            && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        "{INVALID_CHAT}"
    );
    Ok(Target::Username(name))
}

fn link_target(text: &str) -> Result<Target<'_>> {
    // Keep path components literal. URL normalization could turn a malformed
    // link such as t.me/alice/../jane into a different, valid target.
    let (link, query) = text.split_once('?').unwrap_or((text, ""));
    ensure!(!query.contains(char::is_whitespace), "{INVALID_CHAT}");
    let link = match link.split_once("://") {
        Some((scheme, rest)) => {
            ensure!(
                scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"),
                "{INVALID_CHAT}"
            );
            rest
        }
        None => link,
    };
    let (host, path) = link.split_once('/').context(INVALID_CHAT)?;
    ensure!(
        ["t.me", "telegram.me", "www.t.me", "www.telegram.me"]
            .iter()
            .any(|expected| host.eq_ignore_ascii_case(expected)),
        "{INVALID_CHAT}"
    );
    let mut parts = path.strip_suffix('/').unwrap_or(path).split('/');
    let first = parts.next().context(INVALID_CHAT)?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let peer = if first.eq_ignore_ascii_case("c") {
        let bare = parts.next().context(INVALID_CHAT)?;
        ensure!(digits(bare) && !bare.starts_with('0'), "{INVALID_CHAT}");
        let id = bare
            .parse()
            .ok()
            .and_then(channel_id)
            .context(INVALID_CHAT)?;
        Target::Id(id)
    } else if first.eq_ignore_ascii_case("s") {
        username(parts.next().context(INVALID_CHAT)?)?
    } else {
        username(first)?
    };
    ensure!(parts.all(digits), "{INVALID_CHAT}");
    Ok(peer)
}

fn target<'a>(
    chat: &'a Peer,
    user_id: i64,
    alias: impl FnOnce(&str) -> Result<Option<i64>>,
) -> Result<Target<'a>> {
    let by_id = |id| {
        PeerId::from_bot_api_dialog_id(id)
            .map(Target::Id)
            .context(INVALID_CHAT)
    };
    let text = match chat {
        Peer::Id(id) => return by_id(*id),
        Peer::Name(text) => text.trim(),
    };
    ensure!(!text.is_empty(), "{INVALID_CHAT}");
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
    if text.contains('/') {
        return link_target(text);
    }
    if !text.starts_with('@')
        && let Some(id) = alias(text)?
    {
        return by_id(id);
    }
    username(text.strip_prefix('@').unwrap_or(text))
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
                && storage::peer_id(p)
                    .and_then(PeerId::bot_api_dialog_id)
                    .is_some_and(|id| app.config.visible(id))
        })
        .collect();
    account
        .session
        .cache_peers(peers)
        .await
        .map_err(anyhow::Error::from_boxed)
}

async fn numeric(app: &App, account: &Account, id: PeerId) -> Result<PeerRef> {
    let cid = id.bot_api_dialog_id().context(INVALID_CHAT)?;
    ensure!(app.config.visible(cid), "{DENIED}");
    let session = &account.session;
    if let Some(peer) = session
        .peer_ref(id)
        .await
        .map_err(anyhow::Error::from_boxed)?
    {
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
    if let Some(peer) = session
        .peer_ref(id)
        .await
        .map_err(anyhow::Error::from_boxed)?
    {
        return Ok(peer);
    }
    let peer = account.client.resolve_peer(id.to_ambient_ref()).await?;
    let info = PeerInfo::from(&peer);
    ensure!(storage::peer_id(&info) == Some(id), "{NOT_FOUND}");
    let auth = info.auth().context(NOT_FOUND)?;
    session
        .cache_peer(info)
        .await
        .map_err(anyhow::Error::from_boxed)?;
    Ok(PeerRef { id, auth })
}

pub(crate) async fn active_stories(account: &Account, peer: PeerRef) -> Result<Vec<e::StoryItem>> {
    let e::stories::PeerStories::Stories(page) = account
        .client
        .invoke(&f::stories::GetPeerStories { peer: peer.into() })
        .await?;
    let e::PeerStories::Stories(stories) = page.stories;
    verify_story_owner(peer, &stories.peer)?;
    Ok(stories.stories)
}

fn verify_story_owner(peer: PeerRef, owner: &e::Peer) -> Result<()> {
    ensure!(
        PeerId::from(owner) == peer.id,
        "PEER_MISMATCH: unexpected story owner"
    );
    Ok(())
}

/// Resolves only the peer. The caller must authorize the actual topic or
/// require whole-chat access before exposing content or dispatching a write.
pub(crate) async fn resolve(app: &App, account: &Account, chat: &Peer) -> Result<PeerRef> {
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
            let e::Peer::User(peer) = found.peer else {
                anyhow::bail!("{NOT_FOUND}");
            };
            let id = PeerId::user(peer.user_id).context(NOT_FOUND)?;
            let user = found
                .users
                .into_iter()
                .find(|u| matches!(u, e::User::User(user) if !user.deleted && PeerId::user(user.id) == Some(id)))
                .context(NOT_FOUND)?;
            TelegramPeer::User(User::from_raw(&account.client, user))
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
            account
                .session
                .cache_peer(info)
                .await
                .map_err(anyhow::Error::from_boxed)?;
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
        Some(TelegramPeer::Group(g)) => matches!(&g.raw, e::Chat::Channel(c) if c.forum),
        Some(TelegramPeer::Channel(c)) => c.raw.forum,
        _ => false,
    };
    let actual = verify_target(&message.raw, cid, id, topic, forum)?;
    app.config.require(cid, actual)?;
    Ok(message)
}
