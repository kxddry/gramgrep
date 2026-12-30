use super::*;
use crate::catalog::{ChatTarget, Either};
use grammers_client::InvocationError;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const MAX_CHATS: usize = 20;
pub(super) const MAX_PER_CHAT: usize = 30;
const TIME_RESERVE: Duration = Duration::from_secs(2);

fn lookup(map: &BTreeMap<String, i32>, account: &str, raw: &str, id: &str) -> Option<i32> {
    let plain = raw.trim_start_matches('@');
    let at = format!("@{plain}");
    // Compare both forms before accepting a plain offset. For example,
    // work:101 takes precedence over team when the alias resolves to 101.
    let keys = [raw, plain, &at, id];
    keys.iter()
        .find_map(|key| map.get(&format!("{account}:{key}")))
        .or_else(|| keys.iter().find_map(|key| map.get(*key)))
        .copied()
}

pub(super) async fn apply_after(
    reader: &mut Reader<'_>,
    p: PeerRef,
    chat: &PeerArg,
    w: &mut Window,
    map: &BTreeMap<String, i32>,
) -> Result<()> {
    let account = &reader.account.label;
    let id = cid(p).to_string();
    let raw = match chat {
        PeerArg::Name(name) => name,
        PeerArg::Id(_) => &id,
    };
    let mut bound = lookup(map, account, raw, &id);
    if bound.is_none() && !map.is_empty() {
        reader.charge("peer_dialogs")?;
        let peer = reader.account.client.resolve_peer(p).await?;
        ensure!(peer.id() == p.id, "PEER_NOT_FOUND: invalid chat");
        reader.remember(peer);
        bound = reader.peers.get(&cid(p)).and_then(|card| {
            card["username"]
                .as_str()
                .and_then(|u| lookup(map, account, u, &id))
        });
    }
    if let Some(after) = bound {
        w.after = Some(after);
        w.ascending = reader.args.ascending(w.after);
        w.check_ids()?;
    }
    Ok(())
}

struct Target<'a> {
    raw: &'a PeerArg,
    account: &'a str,
    chat: PeerArg,
    window: Window,
}

fn target<'a>(
    entry: &'a Either<PeerArg, ChatTarget>,
    default: &'a str,
    known: &[String],
    args: &Messages,
    mut window: Window,
) -> Result<Target<'a>> {
    let (raw, label) = match entry {
        Either::First(chat) => (chat, None),
        Either::Second(t) => {
            window.topic = t.topic_id.unwrap_or(window.topic);
            window.after = t.after_id.unwrap_or(window.after);
            (&t.chat, t.account.as_deref())
        }
    };
    let mut account = label.unwrap_or(default);
    let chat = if let PeerArg::Name(key) = raw {
        let mut s = key.trim();
        if let Some((prefix, tail)) = s.split_once(':')
            && known.iter().any(|label| label == prefix)
        {
            ensure!(
                label.is_none() || account == prefix,
                "INVALID_ARGUMENT: conflicting accounts for chat target"
            );
            account = prefix;
            s = tail.trim();
        }
        ensure!(!s.is_empty(), "INVALID_ARGUMENT: empty chat target");
        if let Some(map) = &args.after_map
            && args.chats.is_none()
        {
            // In map-only mode each key is its own target, even when both
            // plain and account-qualified forms name the same chat.
            window.after = map.get(key).copied();
        }
        PeerArg::Name(s.to_owned())
    } else {
        raw.clone()
    };
    ensure!(
        account != "all",
        "INVALID_ARGUMENT: choose an account for each batch entry"
    );
    window.check_ids()?;
    window.ascending = args.ascending(window.after);
    window.limit = window.limit.min(MAX_PER_CHAT);
    Ok(Target {
        raw,
        account,
        chat,
        window,
    })
}

pub(super) async fn run(app: &App, default: &str, args: &Messages) -> Result<Output> {
    let start = Instant::now();
    let budget = Duration::from_secs(app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64);
    let window = Window::new(args)?;
    let from_map;
    let (entries, size) = if let Some(chats) = &args.chats {
        (&chats[..chats.len().min(MAX_CHATS)], chats.len())
    } else {
        let map = args
            .after_map
            .as_ref()
            .context("INVALID_ARGUMENT: invalid after_map")?;
        from_map = map
            .keys()
            .take(MAX_CHATS)
            .map(|k| Either::First(PeerArg::Name(k.clone())))
            .collect::<Vec<_>>();
        (from_map.as_slice(), map.len())
    };
    let mut meta = json!({"account":default});
    let mut truncated = size > MAX_CHATS;
    if truncated {
        meta["capped_from"] = json!(size);
    }
    let mut chats = Vec::new();
    let mut errors = Vec::new();
    let mut scanned = 0;
    let mut total = 0;
    for (index, entry) in entries.iter().enumerate() {
        if !chats.is_empty() && budget.saturating_sub(start.elapsed()) < TIME_RESERVE {
            truncated = true;
            meta["stopped_reason"] = json!("timeout_budget");
            meta["skipped_timeout"] = json!(&entries[index..]);
            break;
        }
        let target = target(entry, default, &app.config.labels, args, window)?;
        let label = target.account;
        let result = async {
            let ac = app.account(label)?;
            single(
                app,
                &ac,
                args,
                Some(&target.chat),
                target.window,
                &mut Offset::default(),
            )
            .await
            .inspect_err(|e| app.rpc_error(&ac, e))
        }
        .await;
        match result {
            Ok((mut out, title)) => {
                let count = out.meta["returned"].as_u64().unwrap_or_default();
                let mut c = json!({"account":label,"chat_id":out.data["chat_id"],"chat_title":title,"count":count});
                c["messages"] = out.data["messages"].take();
                if let Some(topic) = target.window.topic {
                    c["topic_id"] = json!(topic);
                }
                for key in [
                    "next_after_id",
                    "next_before_id",
                    "read_inbox_max_id",
                    "unread_mark",
                    "unread_state_unavailable",
                    "unread_mark_fallback",
                ] {
                    if !out.meta[key].is_null() {
                        c[key] = out.meta[key].clone();
                    }
                }
                if out.meta["truncated"] == true {
                    c["truncated"] = json!(true);
                    truncated = true;
                }
                chats.push(c);
                total += count;
                scanned += out.meta["scanned"].as_u64().unwrap_or_default();
            }
            Err(err) => {
                let mut detail = crate::failure(&err)["error"].take();
                if err.is::<crate::rate::Limited>()
                    || matches!(err.downcast_ref::<InvocationError>(), Some(InvocationError::Rpc(rpc)) if rpc.code == 420)
                {
                    truncated = true;
                    meta["skipped_rate_limited"] = json!(&entries[index..]);
                    meta["retry_after_sec"] = detail["retry_after_sec"].clone();
                    break;
                }
                detail["account"] = json!(label);
                detail["chat"] = json!(target.raw);
                if let Some(topic) = target.window.topic {
                    detail["topic_id"] = json!(topic);
                }
                errors.push(detail);
            }
        }
    }
    meta["chats_returned"] = json!(chats.len());
    meta["scanned"] = json!(scanned);
    meta["returned"] = json!(total);
    meta["truncated"] = json!(truncated);
    Ok(Output::new(json!({"chats":chats,"errors":errors})).with_meta(meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(args: &Messages, index: usize) -> Result<Target<'_>> {
        target(
            &args.chats.as_ref().unwrap()[index],
            "default",
            &["work".into()],
            args,
            Window::new(args)?,
        )
    }

    #[test]
    fn scoped_after_and_per_entry_overrides() -> Result<()> {
        let args = serde_json::from_value(json!({
            "chats":[
                "work:alice",
                {"chat":"@alice","account":"work","after_id":20,"topic_id":5},
                {"chat":"work:alice","account":"personal"},
                "@alice"
            ],
            "after_map":{"alice":1,"work:@alice":10},"topic_id":3,"limit":100
        }))?;
        let first = entry(&args, 0)?;
        assert_eq!(first.account, "work");
        assert_eq!(first.chat, PeerArg::Name("alice".into()));
        let map = args.after_map.as_ref().unwrap();
        assert_eq!(lookup(map, first.account, "alice", "12"), Some(10));
        assert_eq!(first.window.topic, Some(3));
        assert_eq!(first.window.limit, MAX_PER_CHAT);
        let second = entry(&args, 1)?;
        assert_eq!(second.window.after, Some(20));
        assert_eq!(second.window.topic, Some(5));
        assert!(entry(&args, 2).is_err());
        let last = entry(&args, 3)?;
        assert_eq!(last.account, "default");
        assert_eq!(lookup(map, last.account, "@alice", "12"), Some(1));
        assert_eq!(last.window.topic, Some(3));
        assert!(
            serde_json::from_value::<Messages>(json!({"chats":[{"chat":1,"topic":2}]})).is_err()
        );
        Ok(())
    }

    #[test]
    fn null_overrides_clear_inherited_bounds_without_affecting_siblings() -> Result<()> {
        let args = serde_json::from_value(json!({
            "chats":[
                {"chat_id":12, "after_id":null, "topic_id":null},
                {"id":13},
                {"chat":"alice","after_id":null},
                {"chat":14,"after_id":0}
            ],
            "after_map":{"alice":8}, "after_id":9, "topic_id":7
        }))?;
        let first = entry(&args, 0)?;
        assert_eq!(first.chat, PeerArg::Id(12));
        assert_eq!(first.window.after, None);
        assert_eq!(first.window.topic, None);
        assert!(!first.window.ascending);
        let second = entry(&args, 1)?;
        assert_eq!(second.chat, PeerArg::Id(13));
        assert_eq!(second.window.after, Some(9));
        assert_eq!(second.window.topic, Some(7));
        assert!(second.window.ascending);
        assert_eq!(entry(&args, 2)?.window.after, None);
        let last = entry(&args, 3)?;
        assert_eq!(last.window.after, Some(0));
        assert!(last.window.ascending);
        Ok(())
    }

    #[test]
    fn each_map_only_key_uses_its_own_offset() -> Result<()> {
        let args: Messages = serde_json::from_value(json!({
            "after_map":{"alice":8, "work:alice":19},
            "after_id":5, "before_id":25
        }))?;
        for (key, after) in [("alice", 8), ("work:alice", 19)] {
            let raw = Either::First(PeerArg::Name(key.into()));
            let t = target(&raw, "work", &["work".into()], &args, Window::new(&args)?)?;
            assert_eq!(t.account, "work");
            assert_eq!(t.chat, PeerArg::Name("alice".into()));
            assert_eq!(t.window.after, Some(after));
            assert!(!t.window.ascending);
        }
        Ok(())
    }

    #[test]
    fn invalid_targets_are_rejected_before_chat_access() -> Result<()> {
        for target in [
            json!({"chat":"work:   "}),
            json!({"chat":1,"account":"all"}),
            json!({"chat":1,"topic_id":0}),
            json!({"chat":1,"after_id":-1}),
        ] {
            let args = serde_json::from_value(json!({"chats":[target]}))?;
            assert!(entry(&args, 0).is_err());
        }
        Ok(())
    }
}
