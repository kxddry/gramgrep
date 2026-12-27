use super::*;
use TriageAction::*;
use chrono::{DateTime, Utc};
use grammers_client::tl::functions::{account, folders as dialog_folders};
use rusqlite::params;

const MAX_FOLDER_TITLE: usize = 12;
const MAX_TOPIC_TITLE: usize = 128;

fn validate_fields(args: &Triage) -> Result<()> {
    check_fields!(args, Triage {
        chat, account;
        topic_id => MarkRead | Mute | RenameTopic | CloseTopic | PinTopic,
        max_id => MarkRead,
        what => MarkRead,
        enabled => Mute | UnreadMark | Archive | PinDialog | CloseTopic | PinTopic,
        until => Mute,
        title => CreateTopic | CreateFolder | RenameTopic | RenameFolder,
        folder_id => FolderAdd | FolderRemove | DeleteFolder | RenameFolder,
        alias => SetAlias,
    });
    Ok(())
}

fn title(value: Option<&str>, limit: usize) -> Result<String> {
    let title = value.unwrap_or_default();
    ensure!(
        !title.is_empty() && title == record::name(title) && title.chars().count() <= limit,
        "INVALID_ARGUMENT: supply a nonempty title of up to {limit} characters"
    );
    Ok(title.to_owned())
}

fn alias(value: Option<&str>) -> Result<&str> {
    let name = value.unwrap_or_default();
    ensure!(
        !name.is_empty()
            && record::name(name) == name
            && !name
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}'))
            && !matches!(name.to_ascii_lowercase().as_str(), "self" | "me")
            && !name.starts_with(['@', '+'])
            && !name.contains('/')
            && !name.trim_start_matches('-').chars().all(char::is_numeric),
        "INVALID_ARGUMENT: use a plain alias distinct from chat IDs and links"
    );
    Ok(name)
}

fn change_alias(op: &Mutation<'_>, chat: Target, args: &Triage, data: &mut Value) -> Result<()> {
    let mirror = &op.app.mirror;
    let label = &op.account.label;
    if args.action == SetAlias {
        let name = alias(args.alias.as_deref())?;
        op.begin()?;
        mirror.set_alias(label, chat.cid, Some(name))?;
        data["alias"] = json!(name);
    } else {
        op.begin()?;
        let changed = mirror.lock()?.execute(
            "UPDATE contacts SET alias=NULL,updated_at=? WHERE account=? AND user_id=? AND alias IS NOT NULL",
            params![Utc::now().to_rfc3339(),label,chat.cid],
        )?;
        data["cleared"] = json!(changed != 0);
    }
    Ok(())
}

fn mute_until(enabled: bool, until: Option<&str>) -> Result<i32> {
    let Some(input) = until else {
        return Ok(if enabled { i32::MAX } else { 0 });
    };
    const INVALID: &str =
        "INVALID_ARGUMENT: mute until requires a future ISO timestamp with timezone through 2038";
    let dt = DateTime::parse_from_rfc3339(input)
        .or_else(|_| DateTime::parse_from_str(input, "%Y-%m-%dT%H:%M%#z"))
        .ok()
        .context(INVALID)?;
    ensure!(
        enabled && dt.timestamp() > Utc::now().timestamp(),
        "{INVALID}"
    );
    i32::try_from(dt.timestamp()).context(INVALID)
}

fn patch_topic(op: &Mutation<'_>, chat: Target, patch: Value) -> Result<()> {
    let label = &op.account.label;
    op.app.mirror.update(label, |db, changes| {
        changes.push(Change::Chat(chat.cid));
        let key = format!("topics:{label}:{}", chat.cid);
        if let Some(tid) = chat.topic {
            let exists = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM topics WHERE account=? AND chat_id=? AND topic_id=?)",
                params![label, chat.cid, tid],
                |row| row.get::<_, bool>(0),
            )?;
            if exists {
                return crate::mirror::upsert(
                    db,
                    "topics",
                    &[
                        ("account", label.clone().into()),
                        ("chat_id", chat.cid.into()),
                        ("topic_id", tid.into()),
                    ],
                    &patch,
                );
            }
        }
        db.execute("DELETE FROM sync_state WHERE key=?", [key])?;
        Ok(())
    })
}

fn created_topic(
    response: &e::Updates,
    peer: PeerId,
    request: &rpc::CreateForumTopic,
) -> Result<i32> {
    const UNKNOWN: &str = "WRITE_UNCONFIRMED: check the new topic ID in the forum before retrying";
    let mut ids = updates(response).iter().filter_map(|update| match update {
        e::Update::MessageId(m) if m.random_id == request.random_id => Some(m.id),
        _ => None,
    });
    if let Some(id) = ids.next() {
        ensure!(id > 1 && ids.next().is_none(), "{UNKNOWN}");
        return Ok(id);
    }
    // A concurrent topic with the same title can be present in the update
    // batch. Only use the service fallback for an outgoing, unmapped create.
    let mut matched = None;
    for update in updates(response) {
        let service = match update {
            e::Update::NewChannelMessage(m) => &m.message,
            e::Update::NewMessage(m) => &m.message,
            _ => continue,
        };
        if let e::Message::Service(s) = service
            && s.out
            && PeerId::from(&s.peer_id) == peer
            && let e::MessageAction::TopicCreate(c) = &s.action
            && c.title == request.title
            && s.id > 1
            && !updates(response)
                .iter()
                .any(|u| matches!(u,e::Update::MessageId(m) if m.id == s.id))
        {
            ensure!(matched.is_none(), "{UNKNOWN}");
            matched = Some(s.id);
        }
    }
    matched.context(UNKNOWN)
}

async fn topic(
    op: &Mutation<'_>,
    chat: Target,
    enabled: bool,
    title: Option<String>,
    data: &mut Value,
) -> Result<()> {
    let peer = chat.peer.into();
    if op.operation == Operation::Triage(CreateTopic) {
        op.app
            .charge(&op.account.label, "dialogs", Some(chat.cid))?;
        let info = op.account.client.resolve_peer(chat.peer).await?;
        ensure!(
            info.id() == chat.peer.id && record::peer(&info)["is_forum"] == true,
            "INVALID_ARGUMENT: a forum is required"
        );
        let request = rpc::CreateForumTopic {
            peer,
            title: title.context("INVALID_ARGUMENT: missing topic title")?,
            title_missing: false,
            icon_color: None,
            icon_emoji_id: None,
            random_id: rand::random(),
            send_as: None,
        };
        let response = op.apply(&request).await?;
        op.inbox_change(patch_topic(op, chat, Value::Null));
        data["topic_id"] = json!(created_topic(&response, chat.peer.id, &request)?);
        return Ok(());
    }
    let topic_id = chat.topic.context("INVALID_ARGUMENT: topic_id required")?;
    let patch = if op.operation == Operation::Triage(PinTopic) {
        op.apply(&rpc::UpdatePinnedForumTopic {
            peer,
            topic_id,
            pinned: enabled,
        })
        .await?;
        json!({"is_pinned":enabled})
    } else {
        let patch = if let Some(name) = &title {
            json!({"title":name})
        } else {
            json!({"is_closed":enabled})
        };
        op.apply(&rpc::EditForumTopic {
            peer,
            topic_id,
            title,
            closed: (op.operation == Operation::Triage(CloseTopic)).then_some(enabled),
            hidden: None,
            icon_emoji_id: None,
        })
        .await?;
        patch
    };
    op.inbox_change(patch_topic(op, chat, patch));
    Ok(())
}

async fn toggle(
    op: &Mutation<'_>,
    chat: Target,
    enabled: bool,
    args: &Triage,
    data: &mut Value,
) -> Result<()> {
    let peer = chat.peer.into();
    let patch = match args.action {
        Mute => {
            let mute = mute_until(enabled, args.until.as_deref())?;
            let peer = match chat.topic {
                Some(top_msg_id) => t::InputNotifyForumTopic { peer, top_msg_id }.into(),
                None => t::InputNotifyPeer { peer }.into(),
            };
            let settings = t::InputPeerNotifySettings {
                mute_until: Some(mute),
                show_previews: None,
                silent: None,
                sound: None,
                stories_muted: None,
                stories_hide_sender: None,
                stories_sound: None,
            }
            .into();
            op.toggle(&account::UpdateNotifySettings { peer, settings })
                .await?;
            data["until"] = json!(enabled.then(|| record::iso(mute)));
            json!({"is_muted":enabled})
        }
        Archive => {
            let folder_peers = vec![
                t::InputFolderPeer {
                    peer,
                    folder_id: i32::from(enabled),
                }
                .into(),
            ];
            op.apply(&dialog_folders::EditPeerFolders { folder_peers })
                .await?;
            json!({"is_archived":enabled})
        }
        PinDialog => {
            op.toggle(&rpc::ToggleDialogPin {
                peer: t::InputDialogPeer { peer }.into(),
                pinned: enabled,
            })
            .await?;
            json!({"is_pinned":enabled})
        }
        UnreadMark => {
            op.toggle(&rpc::MarkDialogUnread {
                peer: t::InputDialogPeer { peer }.into(),
                parent_peer: None,
                unread: enabled,
            })
            .await?;
            json!({"unread_mark":enabled})
        }
        _ => bail!("INVALID_ARGUMENT: unsupported dialog toggle"),
    };
    if chat.topic.is_some() {
        op.inbox_change(patch_topic(op, chat, patch));
    } else {
        op.patch_chat(patch);
    }
    Ok(())
}

pub(crate) async fn triage(app: &App, account: &Account, args: &Triage) -> Result<Output> {
    let action = args.action;
    let operation = Operation::Triage(action);
    grant(app, operation.tool())?;
    validate_fields(args)?;
    let title = match action {
        CreateFolder | RenameFolder => Some(title(args.title.as_deref(), MAX_FOLDER_TITLE)?),
        CreateTopic | RenameTopic => Some(title(args.title.as_deref(), MAX_TOPIC_TITLE)?),
        _ => None,
    };
    let folder_id = optional_id(args.folder_id)?;
    if matches!(
        action,
        FolderAdd | FolderRemove | DeleteFolder | RenameFolder
    ) {
        ensure!(folder_id.is_some(), "{INVALID_ID}");
    }
    let enabled = args.enabled.unwrap_or(true);
    let tid = optional_id(args.topic_id)?;
    let invite = if action == Join {
        membership::invite(args.chat.as_ref())?
    } else {
        None
    };
    let target = if matches!(action, RenameFolder | DeleteFolder) {
        ensure!(
            args.chat.is_none(),
            "INVALID_ARGUMENT: use folder_id without chat"
        );
        None
    } else if invite.is_some() {
        ensure!(
            !app.config.restricted(),
            "CHAT_ACCESS_DENIED: invite links require unrestricted access"
        );
        None
    } else {
        let chat = args
            .chat
            .as_ref()
            .context("INVALID_ARGUMENT: chat required")?;
        Some(Target::resolve(app, account, chat, tid).await?)
    };
    let cid = target.map(|t| t.cid);
    let op = Mutation {
        app,
        account,
        operation,
        cid,
    };
    let mut data = json!({"action":action});
    if let Some(cid) = cid {
        data["chat_id"] = json!(cid);
    }
    if let Some(tid) = tid {
        data["topic_id"] = json!(tid);
    }
    if matches!(
        action,
        Mute | Archive | PinDialog | UnreadMark | PinTopic | CloseTopic
    ) {
        data["enabled"] = json!(enabled);
    }
    let chat = || target.context("INVALID_ARGUMENT: chat required");
    match action {
        Join => membership::join(&op, target, invite, &mut data).await?,
        CreateFolder | RenameFolder | DeleteFolder | FolderAdd | FolderRemove => {
            data["folder_id"] = json!(folders::change(&op, target, folder_id, title).await?);
        }
        MarkRead => receipts::mark_read(&op, chat()?, args, &mut data).await?,
        Leave | Block | Unblock => membership::change(&op, chat()?, &mut data).await?,
        SetAlias | ClearAlias => change_alias(&op, chat()?, args, &mut data)?,
        CreateTopic | RenameTopic | PinTopic | CloseTopic => {
            topic(&op, chat()?, enabled, title, &mut data).await?
        }
        Mute | Archive | PinDialog | UnreadMark => {
            toggle(&op, chat()?, enabled, args, &mut data).await?
        }
    }
    Ok(Output::new(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn topic_creation_cannot_borrow_another_request_or_incoming_event() {
        let peer = PeerId::channel(10).unwrap();
        let request = rpc::CreateForumTopic {
            peer: peer.to_ambient_ref().into(),
            title: "News".into(),
            title_missing: false,
            icon_color: None,
            icon_emoji_id: None,
            random_id: 27,
            send_as: None,
        };
        let event = |out| {
            let message = t::MessageService {
                id: 8,
                out,
                peer_id: peer.into(),
                from_id: None,
                date: 1,
                mentioned: false,
                media_unread: false,
                reactions_are_possible: false,
                silent: false,
                post: false,
                legacy: false,
                saved_peer_id: None,
                reply_to: None,
                reactions: None,
                ttl_period: None,
                action: t::MessageActionTopicCreate {
                    title_missing: false,
                    title: "News".into(),
                    icon_color: 1,
                    icon_emoji_id: None,
                }
                .into(),
            }
            .into();
            t::UpdateNewChannelMessage {
                message,
                pts: 1,
                pts_count: 1,
            }
            .into()
        };
        let mapped = |random_id, id| t::UpdateMessageId { random_id, id }.into();
        let result = |updates| {
            created_topic(
                &t::Updates {
                    updates,
                    users: vec![],
                    chats: vec![],
                    date: 1,
                    seq: 1,
                }
                .into(),
                peer,
                &request,
            )
        };
        assert!(result(vec![event(false)]).is_err());
        assert!(result(vec![event(true), mapped(99, 8)]).is_err());
        assert!(result(vec![mapped(27, 1)]).is_err());
        assert_eq!(result(vec![event(true)]).unwrap(), 8);
        assert_eq!(result(vec![event(false), mapped(27, 9)]).unwrap(), 9);
    }

    #[test]
    fn only_topic_actions_accept_topic_scope() -> Result<()> {
        for action in [
            "leave",
            "join",
            "block",
            "archive",
            "pin_dialog",
            "unread_mark",
            "create_topic",
            "folder_add",
            "set_alias",
        ] {
            let args = serde_json::from_value(json!({"action":action,"topic_id":7}))?;
            assert!(validate_fields(&args).is_err());
        }
        for action in [
            "rename_topic",
            "close_topic",
            "pin_topic",
            "mute",
            "mark_read",
        ] {
            let args = serde_json::from_value(json!({"action":action,"topic_id":7}))?;
            validate_fields(&args)?;
        }
        for bad in [
            json!({"action":"leave","enabled":false}),
            json!({"action":"mute","what":[]}),
            json!({"action":"block","alias":""}),
            json!({"action":"clear_alias","alias":"Friends"}),
            json!({"action":"mark_read","until":""}),
            json!({"action":"rename_topic","folder_id":2}),
            json!({"action":"delete_folder","title":"Friends"}),
            json!({"action":"pin_topic","max_id":0}),
        ] {
            assert!(validate_fields(&serde_json::from_value(bad)?).is_err());
        }
        validate_fields(&serde_json::from_value(json!({
            "action":"leave","enabled":null,"topic_id":null
        }))?)?;
        Ok(())
    }

    #[test]
    fn validate_alias_names_titles_and_mute_range() -> Result<()> {
        for bad in [
            "",
            "ME",
            "self",
            "@hello",
            "+100",
            "-12",
            "https://t.me/hey",
            "a\nb",
            " bad",
        ] {
            assert!(alias(Some(bad)).is_err());
        }
        assert_eq!(alias(Some("Друзья"))?, "Друзья");
        assert!(title(Some(&"a".repeat(MAX_FOLDER_TITLE + 1)), MAX_FOLDER_TITLE).is_err());
        assert_eq!(mute_until(false, None)?, 0);
        assert_eq!(mute_until(true, None)?, i32::MAX);
        for bad in [
            "bad",
            "2024-01-01",
            "2100-01-01T12:00Z",
            "2037-01-01T12:00:00",
        ] {
            assert!(mute_until(true, Some(bad)).is_err());
        }
        let future = Utc::now() + chrono::Duration::days(1);
        assert_eq!(
            mute_until(true, Some(&future.to_rfc3339()))?,
            future.timestamp() as i32
        );
        assert!(mute_until(false, Some(&future.to_rfc3339())).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn folder_edits_require_the_correct_scope_before_any_rpc() -> Result<()> {
        let (_dir, app, account) = offline("TELEGRAM_EXPOSED_TOOLS=triage").await?;
        for bad in [
            json!({"action":"create_folder","title":"Team"}),
            json!({"action":"create_folder","chat":7,"title":"a".repeat(MAX_FOLDER_TITLE+1)}),
            json!({"action":"folder_add","chat":7}),
            json!({"action":"folder_remove","folder_id":2}),
            json!({"action":"folder_remove","chat":7,"folder_id":-2}),
            json!({"action":"rename_folder","folder_id":2,"title":"Team","chat":7}),
            json!({"action":"rename_folder","folder_id":2}),
            json!({"action":"delete_folder","folder_id":2,"chat":7}),
            json!({"action":"delete_folder","folder_id":0}),
        ] {
            let args = serde_json::from_value(bad)?;
            let err = triage(&app, &account, &args).await.err().unwrap();
            assert_eq!(crate::failure(&err)["error"]["code"], "INVALID_ARGUMENT");
        }
        assert_eq!(app.limits.snapshot(), json!({}));
        assert!(!app.config.data_dir.join("audit.jsonl").exists());
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_inbox_changes_notify_subscribers_and_fence_old_snapshots() -> Result<()> {
        let (_dir, app, account) = offline("").await?;
        let op = Mutation {
            app: &app,
            account: &account,
            operation: Operation::Triage(UnreadMark),
            cid: Some(7),
        };
        let mut inbox = app.inbox_updates();
        let started = std::time::Instant::now();
        op.patch_chat(json!({"unread_mark":true,"in_dialogs":true}));
        assert!(inbox.has_changed()?);
        inbox.borrow_and_update();
        app.mirror.snapshot(&account.label, started, |_, changed| {
            assert!(changed.contains(&Change::Chat(7)));
            Ok(())
        })?;
        op.inbox_change(Err(anyhow::anyhow!("MIRROR_ERROR: offline")));
        assert!(!inbox.has_changed()?);
        Ok(())
    }

    #[tokio::test]
    async fn audit_precedes_local_changes_and_grants_are_independent() -> Result<()> {
        let (_dir, app, account) =
            offline("TELEGRAM_EXPOSED_TOOLS=triage,forward\nTELEGRAM_ALLOWED_CHAT_IDS=7").await?;
        assert!(grant(&app, "forward").is_ok());
        assert!(grant(&app, "send").is_err());
        let err = message_action(
            &app,
            &account,
            &serde_json::from_value(json!({"action":"forward","chat":7}))?,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], "TOOL_DISABLED");
        let err = triage(
            &app,
            &account,
            &serde_json::from_value(json!({"action":"join","chat":"https://t.me/+Private"}))?,
        )
        .await
        .err()
        .unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], "CHAT_ACCESS_DENIED");

        let args =
            serde_json::from_value(json!({"action":"set_alias","chat":7,"alias":"Friends"}))?;
        let file = app.config.data_dir.join("audit.jsonl");
        fs::create_dir(&file)?;
        assert!(triage(&app, &account, &args).await.is_err());
        assert_eq!(app.mirror.alias(&account.label, "Friends")?, None);
        fs::remove_dir(&file)?;
        let out = app.audited(triage(&app, &account, &args)).await?;
        assert_eq!(
            out.data,
            json!({"action":"set_alias","chat_id":7,"alias":"Friends"})
        );
        assert_eq!(app.mirror.alias(&account.label, "Friends")?, Some(7));
        let clear = serde_json::from_value(json!({"action":"clear_alias","chat":"me"}))?;
        let out = app.audited(triage(&app, &account, &clear)).await?;
        assert_eq!(
            out.data,
            json!({"action":"clear_alias","chat_id":7,"cleared":true})
        );
        assert_eq!(app.mirror.alias(&account.label, "Friends")?, None);
        let log = fs::read_to_string(&file)?;
        assert!(log.contains("set_alias") && log.contains("clear_alias"));
        assert!(!log.contains("Friends") && !log.contains("Private"));
        Ok(())
    }
}
