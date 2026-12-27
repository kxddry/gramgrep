use super::*;
use crate::catalog::Peer as Chat;
use grammers_client::peer::Peer;

pub(super) fn invite(chat: Option<&Chat>) -> Result<Option<&str>> {
    const INVALID: &str = "INVALID_ARGUMENT: invalid Telegram invite link";
    let Some(Chat::Name(name)) = chat else {
        return Ok(None);
    };
    // Keep the hash byte-exact. URL normalization could change a path or
    // decode an otherwise invalid token before a membership change.
    let raw = name.trim();
    let link = raw.split('#').next().unwrap_or_default();
    let (address, query) = link.split_once('?').unwrap_or((link, ""));
    let hash = if address.eq_ignore_ascii_case("tg://join") {
        let mut hashes = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .filter(|(k, _)| k.eq_ignore_ascii_case("invite"))
            .map(|(_, v)| v);
        let hash = hashes.next().context(INVALID)?;
        ensure!(hashes.next().is_none(), "{INVALID}");
        hash
    } else {
        let web = match address.split_once("://") {
            Some((scheme, rest))
                if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
            {
                rest
            }
            _ => address,
        };
        let Some((host, path)) = web.split_once('/') else {
            return Ok(None);
        };
        let host = host.to_ascii_lowercase();
        if !matches!(
            host.strip_prefix("www.").unwrap_or(&host),
            "t.me" | "telegram.me" | "telegram.dog"
        ) {
            return Ok(None);
        }
        let path = path.strip_suffix('/').unwrap_or(path);
        let hash = if let Some(hash) = path.strip_prefix('+') {
            hash
        } else {
            let (kind, hash) = path.split_once('/').unwrap_or((path, ""));
            ensure!(!kind.eq_ignore_ascii_case("addlist"), "{INVALID}");
            if !kind.eq_ignore_ascii_case("joinchat") {
                return Ok(None);
            }
            hash
        };
        ensure!(!raw.contains('\n'), "{INVALID}");
        hash
    };
    ensure!(
        !hash.is_empty()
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
    let response = op
        .account
        .client
        .invoke(&rpc::CheckChatInvite {
            hash: hash.to_owned(),
        })
        .await;
    invite_chat(op, response)
}

fn invite_chat(
    op: &Mutation<'_>,
    response: Result<e::ChatInvite, InvocationError>,
) -> Option<e::Chat> {
    match response {
        Ok(e::ChatInvite::Already(v)) => Some(v.chat),
        Ok(_) => None,
        Err(error) => {
            // The join already succeeded. Only the follow-up lookup failed.
            op.app.rpc_error(op.account, &error.into());
            None
        }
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
    if op.operation != Operation::Triage(TriageAction::Leave) {
        ensure!(
            peer.id.kind() == PeerKind::User
                && chat.cid != op.account.user_id
                && peer.id.bare_id().is_some(),
            "INVALID_ARGUMENT: choose a user or bot other than the current account"
        );
        let blocked = op.operation == Operation::Triage(TriageAction::Block);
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

    #[tokio::test]
    async fn optional_invite_lookup_still_enforces_account_flood_wait() -> Result<()> {
        let (_dir, app, account) = offline("").await?;
        let op = Mutation {
            app: &app,
            account: &account,
            operation: Operation::Triage(TriageAction::Join),
            cid: None,
        };
        let wait = InvocationError::Rpc(
            t::RpcError {
                error_code: 420,
                error_message: "FLOOD_WAIT_42".into(),
            }
            .into(),
        );
        assert!(invite_chat(&op, Err(wait)).is_none());
        let err = app.charge(&account.label, "write", None).unwrap_err();
        assert_eq!(crate::failure(&err)["error"]["code"], "FLOOD_WAIT");
        app.charge("another", "write", None)?;
        Ok(())
    }

    #[test]
    fn invite_links_have_one_exact_hash_and_errors_are_redacted() -> Result<()> {
        for url in [
            "https://t.me/+Private_1-2?single=1",
            "t.me/joinchat/Private_1-2/",
            "tg://join?invite=Private_1-2",
            "https://telegram.me/+Private_1-2",
            "HTTP://WWW.Telegram.DOG/JoinChat/Private_1-2/#anchor",
            "TG://JOIN?other=1&Invite=Private_1-2#anchor",
        ] {
            assert_eq!(invite(Some(&Chat::Name(url.into())))?, Some("Private_1-2"));
        }
        for bad in [
            "https://t.me/+",
            "t.me/+Private/other",
            "t.me/addlist/Private",
            "tg://join?invite=Private&invite=second",
            "tg://join",
            "t.me/joinchat/",
            "https://t.me/+Private%20",
            "https://t.me/joinchat/Private/../other",
            "tg://join?invite=Private&Invite=second",
            "tg://join?invite=Private%2d",
        ] {
            assert!(
                !invite(Some(&Chat::Name(bad.into())))
                    .unwrap_err()
                    .to_string()
                    .contains("Private")
            );
        }
        assert!(invite(Some(&Chat::Name("t.me/channel".into())))?.is_none());
        assert!(invite(Some(&Chat::Id(7)))?.is_none());
        assert!(invite(None)?.is_none());
        Ok(())
    }
}
