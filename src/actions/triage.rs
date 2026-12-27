use super::*;
use chrono::{DateTime, Utc};
use grammers_client::tl::functions::{account, folders as dialog_folders};
use rusqlite::params;

const MAX_FOLDER_TITLE: usize = 12;
const MAX_TOPIC_TITLE: usize = 128;

fn allowed(action: &str) -> Result<&'static [&'static str]> {
    Ok(match action {
        "mark_read" => &["topic_id", "max_id", "what"],
        "mute" => &["topic_id", "enabled", "until"],
        "unread_mark" | "archive" | "pin_dialog" => &["enabled"],
        "join" | "leave" | "block" | "unblock" | "clear_alias" => &[],
        "create_topic" | "create_folder" => &["title"],
        "rename_topic" => &["topic_id", "title"],
        "close_topic" | "pin_topic" => &["topic_id", "enabled"],
        "folder_add" | "folder_remove" | "delete_folder" => &["folder_id"],
        "rename_folder" => &["folder_id", "title"],
        "set_alias" => &["alias"],
        _ => bail!("INVALID_ARGUMENT: unsupported triage action"),
    })
}

fn title(args: &Value, action: &str) -> Result<String> {
    let title = args["title"].as_str().unwrap_or_default();
    let limit = if action.ends_with("_folder") {
        MAX_FOLDER_TITLE
    } else {
        MAX_TOPIC_TITLE
    };
    ensure!(
        !title.is_empty() && title == record::name(title) && title.chars().count() <= limit,
        "INVALID_ARGUMENT: supply a nonempty title of up to {limit} characters"
    );
    Ok(title.to_owned())
}

fn alias(value: &Value) -> Result<&str> {
    let name = value.as_str().unwrap_or_default();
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

fn change_alias(op: &Mutation<'_>, chat: Target, args: &Value, data: &mut Value) -> Result<()> {
    let mirror = &op.app.mirror;
    let label = &op.account.label;
    if op.action == "set_alias" {
        let name = alias(&args["alias"])?;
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

fn mute_until(enabled: bool, until: &Value) -> Result<i32> {
    if until.is_null() {
        return Ok(if enabled { i32::MAX } else { 0 });
    }
    const INVALID: &str =
        "INVALID_ARGUMENT: mute until requires a future ISO timestamp with timezone through 2038";
    let input = until.as_str().context(INVALID)?;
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
    if op.action == "create_topic" {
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
    let patch = if op.action == "pin_topic" {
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
            closed: (op.action == "close_topic").then_some(enabled),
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
    args: &Value,
    data: &mut Value,
) -> Result<()> {
    let peer = chat.peer.into();
    let patch = match op.action {
        "mute" => {
            let mute = mute_until(enabled, &args["until"])?;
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
        "archive" => {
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
        "pin_dialog" => {
            op.toggle(&rpc::ToggleDialogPin {
                peer: t::InputDialogPeer { peer }.into(),
                pinned: enabled,
            })
            .await?;
            json!({"is_pinned":enabled})
        }
        "unread_mark" => {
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

pub async fn triage(app: &App, account: &Account, args: &Value) -> Result<Output> {
    grant(app, "triage")?;
    let action = action(args)?;
    let keys = allowed(action)?;
    fields(args, keys)?;
    let title = keys
        .contains(&"title")
        .then(|| title(args, action))
        .transpose()?;
    let folder_id = keys
        .contains(&"folder_id")
        .then(|| id(&args["folder_id"]))
        .transpose()?;
    let enabled = args["enabled"].as_bool().unwrap_or(true);
    let tid = optional_id(&args["topic_id"])?;
    let invite = if action == "join" {
        membership::invite(&args["chat"])?
    } else {
        None
    };
    let target = if matches!(action, "rename_folder" | "delete_folder") {
        ensure!(
            args["chat"].is_null(),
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
        Some(Target::resolve(app, account, &args["chat"], tid).await?)
    };
    let cid = target.map(|t| t.cid);
    let op = Mutation {
        app,
        account,
        tool: "triage",
        action,
        cid,
    };
    let mut data = json!({"action":action});
    if let Some(cid) = cid {
        data["chat_id"] = json!(cid);
    }
    if let Some(tid) = tid {
        data["topic_id"] = json!(tid);
    }
    if keys.contains(&"enabled") {
        data["enabled"] = json!(enabled);
    }
    if action == "join" {
        membership::join(&op, target, invite, &mut data).await?;
    } else if action.contains("folder") {
        data["folder_id"] = json!(folders::change(&op, target, folder_id, title).await?);
    } else {
        let chat = target.context("INVALID_ARGUMENT: chat required")?;
        match action {
            "mark_read" => receipts::mark_read(&op, chat, args, &mut data).await?,
            "leave" | "block" | "unblock" => membership::change(&op, chat, &mut data).await?,
            "set_alias" | "clear_alias" => change_alias(&op, chat, args, &mut data)?,
            "create_topic" | "rename_topic" | "pin_topic" | "close_topic" => {
                topic(&op, chat, enabled, title, &mut data).await?
            }
            _ => toggle(&op, chat, enabled, args, &mut data).await?,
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
            assert!(fields(&json!({"topic_id":7}), allowed(action)?).is_err());
        }
        for action in [
            "rename_topic",
            "close_topic",
            "pin_topic",
            "mute",
            "mark_read",
        ] {
            fields(&json!({"topic_id":7}), allowed(action)?)?;
        }
        assert!(fields(&json!({"enabled":false}), allowed("leave")?).is_err());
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
            assert!(alias(&json!(bad)).is_err());
        }
        assert_eq!(alias(&json!("Друзья"))?, "Друзья");
        assert!(
            title(
                &json!({"title":"a".repeat(MAX_FOLDER_TITLE+1)}),
                "create_folder"
            )
            .is_err()
        );
        assert_eq!(mute_until(false, &Value::Null)?, 0);
        assert_eq!(mute_until(true, &Value::Null)?, i32::MAX);
        for bad in [
            "bad",
            "2024-01-01",
            "2100-01-01T12:00Z",
            "2037-01-01T12:00:00",
        ] {
            assert!(mute_until(true, &json!(bad)).is_err());
        }
        let future = Utc::now() + chrono::Duration::days(1);
        assert_eq!(
            mute_until(true, &json!(future.to_rfc3339()))?,
            future.timestamp() as i32
        );
        assert!(mute_until(false, &json!(future.to_rfc3339())).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn confirmed_inbox_changes_notify_subscribers_and_fence_old_snapshots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(Default::default(), &dir.path().join("offline.env"))?;
        let app = App::start(cfg, true).await?;
        let account = Account::offline("default", 7);
        let op = Mutation {
            app: &app,
            account: &account,
            tool: "triage",
            action: "unread_mark",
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
        let dir = tempfile::tempdir()?;
        let cfg = crate::Config::from_values(
            [
                ("TELEGRAM_EXPOSED_TOOLS".into(), "triage,forward".into()),
                ("TELEGRAM_ALLOWED_CHAT_IDS".into(), "7".into()),
            ]
            .into(),
            &dir.path().join("offline.env"),
        )?;
        let app = App::start(cfg, true).await?;
        let account = Account::offline("default", 7);
        assert!(grant(&app, "forward").is_ok());
        assert!(grant(&app, "send").is_err());
        let err = message_action(&app, &account, &json!({"action":"forward"}))
            .await
            .err()
            .unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], "TOOL_DISABLED");
        let err = triage(
            &app,
            &account,
            &json!({"action":"join","chat":"https://t.me/+Private"}),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(crate::failure(&err)["error"]["code"], "CHAT_ACCESS_DENIED");

        let op = Mutation {
            app: &app,
            account: &account,
            tool: "triage",
            action: "set_alias",
            cid: Some(7),
        };
        let chat = Target::offline(PeerId::user(7).unwrap(), None);
        let args = json!({"alias":"Friends"});
        let mut data = json!({});
        let file = app.config.data_dir.join("audit.jsonl");
        fs::create_dir(&file)?;
        assert!(change_alias(&op, chat, &args, &mut data).is_err());
        assert_eq!(app.mirror.alias(&account.label, "Friends")?, None);
        fs::remove_dir(&file)?;
        change_alias(&op, chat, &args, &mut data)?;
        assert_eq!(app.mirror.alias(&account.label, "Friends")?, Some(7));
        let log = fs::read_to_string(&file)?;
        assert!(log.contains("set_alias"));
        assert!(!log.contains("Friends") && !log.contains("Private"));
        Ok(())
    }
}
