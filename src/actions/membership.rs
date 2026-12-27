use super::*;
use grammers_client::peer::Peer;
use regex::Regex;
use std::sync::LazyLock;

pub(super) fn invite(chat: &Value) -> Result<Option<&str>> {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)^(?:(?:https?://)?(?:www\.)?(?:t\.me|telegram\.(?:me|dog))/(?:\+|(?:joinchat|addlist)(?:/|$|[?#]))|tg://join(?:[?#]|$))"
    ).unwrap()
    });
    static WEB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)^(?:https?://)?(?:www\.)?(?:t\.me|telegram\.(?:me|dog))/(?:\+|joinchat/)([a-zA-Z0-9_-]+)/?(?:[?#].*)?$"
    ).unwrap()
    });
    const INVALID: &str = "INVALID_ARGUMENT: invalid Telegram invite link";
    let raw = chat.as_str().unwrap_or_default().trim();
    if !PREFIX.is_match(raw) {
        return Ok(None);
    }
    if let Some(web) = WEB.captures(raw) {
        let hash = web.get(1).context(INVALID)?.as_str();
        ensure!(hash.is_ascii(), "{INVALID}");
        return Ok(Some(hash));
    }
    let (scheme, query) = raw.split_once('?').context(INVALID)?;
    ensure!(scheme.eq_ignore_ascii_case("tg://join"), "{INVALID}");
    let query = query.split('#').next().unwrap_or_default();
    let mut hashes = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(k, _)| k.eq_ignore_ascii_case("invite"))
        .map(|(_, v)| v);
    let hash = hashes.next().context(INVALID)?;
    ensure!(
        hashes.next().is_none()
            && !hash.is_empty()
            && hash
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "{INVALID}"
    );
    Ok(Some(hash))
}

fn joined_peer(response: e::Updates, expected: Option<PeerId>) -> Option<e::Chat> {
    let chats = match response {
        e::Updates::Updates(u) => u.chats,
        e::Updates::Combined(u) => u.chats,
        _ => return None,
    };
    let mut eligible = chats.into_iter().filter(|chat| {
        let id = match chat {
            e::Chat::Channel(c) if !c.min && !c.left => PeerId::channel(c.id),
            e::Chat::Chat(c) if !c.left && !c.deactivated && c.migrated_to.is_none() => {
                PeerId::chat(c.id)
            }
            _ => None,
        };
        id.is_some() && (expected.is_none() || expected == id)
    });
    let candidate = eligible.next()?;
    // An invite does not specify a known peer. Resolve ambiguous updates by
    // checking the same invite instead of attributing membership to a bystander.
    eligible.next().is_none().then_some(candidate)
}

async fn check_invite(op: &Mutation<'_>, hash: &str) -> Option<e::Chat> {
    op.app.charge(&op.account.label, "dialogs", None).ok()?;
    match op
        .account
        .client
        .invoke(&rpc::CheckChatInvite {
            hash: hash.to_owned(),
        })
        .await
        .ok()?
    {
        e::ChatInvite::Already(v) => Some(v.chat),
        _ => None,
    }
}

pub(super) async fn join(
    op: &Mutation<'_>,
    target: Option<Target>,
    invite: Option<&str>,
    data: &mut Value,
) -> Result<()> {
    let client = &op.account.client;
    let mut peer = None;
    let result = if let Some(hash) = invite {
        ensure!(
            !op.app.config.restricted(),
            "CHAT_ACCESS_DENIED: invite links require unrestricted access"
        );
        op.apply(&rpc::ImportChatInvite {
            hash: hash.to_owned(),
        })
        .await
    } else {
        let chat = target.context("INVALID_ARGUMENT: join requires a chat")?;
        ensure!(
            chat.peer.id.kind() == PeerKind::Channel,
            "INVALID_ARGUMENT: join requires a channel, supergroup or invite link"
        );
        op.app
            .charge(&op.account.label, "dialogs", Some(chat.cid))?;
        let info = client.resolve_peer(chat.peer).await?;
        ensure!(
            info.id() == chat.peer.id && !matches!(info, Peer::Community(_)),
            "PEER_MISMATCH: unexpected join target"
        );
        peer = Some(info);
        op.apply(&channels::JoinChannel {
            channel: chat.peer.into(),
        })
        .await
    };
    let mut joined = true;
    let mut chat = match result {
        Ok(e::messages::ChatInviteJoinResult::Ok(r)) => {
            joined_peer(r.updates, target.map(|p| p.peer.id))
        }
        Ok(e::messages::ChatInviteJoinResult::WebView(_)) => {
            bail!("UNSUPPORTED_JOIN: Telegram requires interactive approval")
        }
        Err(err)
            if err
                .downcast_ref::<InvocationError>()
                .is_some_and(|e| e.is("INVITE_REQUEST_SENT")) =>
        {
            data["pending_approval"] = json!(true);
            joined = false;
            None
        }
        Err(err)
            if err
                .downcast_ref::<InvocationError>()
                .is_some_and(|e| e.is("USER_ALREADY_PARTICIPANT")) =>
        {
            data["already_member"] = json!(true);
            None
        }
        Err(err) => return Err(err),
    };
    if joined
        && chat.is_none()
        && let Some(hash) = invite
    {
        chat = check_invite(op, hash).await;
    }
    if let Some(raw) = chat {
        cache(session::warm(op.app, op.account, std::slice::from_ref(&raw), &[]).await);
        peer = Some(Peer::from_raw(client, raw));
    }
    data["joined"] = json!(joined);
    if let Some(peer) = peer {
        let mut row = record::peer(&peer);
        data["chat_id"] = row["id"].clone();
        for key in ["chat_type", "title", "username"] {
            if !row[key].is_null() {
                data[key] = row[key].clone();
            }
        }
        if joined {
            // joinChannel may return no chat, leaving the pre-join peer above.
            row["left"] = json!(false);
            row["in_dialogs"] = json!(true);
            if let Some(cid) = row["id"].as_i64() {
                op.cache_chat(cid, &row);
            }
        }
    }
    Ok(())
}

pub(super) async fn change(op: &Mutation<'_>, chat: Target, data: &mut Value) -> Result<()> {
    let peer = chat.peer;
    if op.action != "leave" {
        ensure!(
            peer.id.kind() == PeerKind::User
                && chat.cid != op.account.user_id
                && peer.id.bare_id().is_some(),
            "INVALID_ARGUMENT: choose a user or bot other than the current account"
        );
        let blocked = op.action == "block";
        if blocked {
            op.toggle(&grammers_client::tl::functions::contacts::Block {
                id: peer.into(),
                my_stories_from: false,
            })
            .await?;
        } else {
            op.toggle(&grammers_client::tl::functions::contacts::Unblock {
                id: peer.into(),
                my_stories_from: false,
            })
            .await?;
        }
        data["blocked"] = json!(blocked);
        return Ok(());
    }
    match peer.id.kind() {
        PeerKind::Channel => {
            op.apply(&channels::LeaveChannel {
                channel: peer.into(),
            })
            .await?;
        }
        PeerKind::Chat => {
            op.app
                .charge(&op.account.label, "dialogs", Some(chat.cid))?;
            let group = op.account.client.resolve_peer(peer).await?;
            ensure!(
                group.id() == peer.id
                    && matches!(&group, Peer::Group(g)
                if matches!(&g.raw,e::Chat::Chat(c) if !c.deactivated && c.migrated_to.is_none())),
                "INVALID_ARGUMENT: cannot leave a deactivated or migrated group"
            );
            op.apply(&rpc::DeleteChatUser {
                chat_id: peer.into(),
                user_id: e::InputUser::UserSelf,
                revoke_history: false,
            })
            .await?;
        }
        PeerKind::User => bail!("INVALID_ARGUMENT: leave applies to groups and channels"),
    }
    op.patch_chat(
        json!({"in_dialogs":false,"is_archived":false,"is_pinned":false,"unread_mark":false}),
    );
    data["left"] = json!(true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_links_have_one_exact_hash_and_errors_are_redacted() -> Result<()> {
        for url in [
            "https://t.me/+Private_1-2?single=1",
            "t.me/joinchat/Private_1-2/",
            "tg://join?invite=Private_1-2",
            "https://telegram.me/+Private_1-2",
        ] {
            assert_eq!(invite(&json!(url))?, Some("Private_1-2"));
        }
        for bad in [
            "https://t.me/+",
            "t.me/+Private/other",
            "t.me/addlist/Private",
            "tg://join?invite=Private&invite=second",
            "tg://join",
            "t.me/joinchat/",
        ] {
            assert!(
                !invite(&json!(bad))
                    .unwrap_err()
                    .to_string()
                    .contains("Private")
            );
        }
        assert!(invite(&json!("t.me/channel"))?.is_none());
        Ok(())
    }
}
