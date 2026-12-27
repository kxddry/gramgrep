use super::*;
use std::time::{Duration, Instant};

const MAX_CHATS: usize = 20;
const MAX_PER_CHAT: usize = 30;
const TIME_RESERVE: Duration = Duration::from_secs(2);

fn lookup(map: &Value, account: &str, raw: &str) -> Option<Value> {
    let plain = raw.trim_start_matches('@');
    let at = format!("@{plain}");
    let keys = [raw, plain, &at];
    keys.iter()
        .find_map(|key| map.get(format!("{account}:{key}")))
        .or_else(|| keys.iter().find_map(|key| map.get(*key)))
        .cloned()
}

pub(super) async fn apply_after(reader: &mut Reader<'_>, p: PeerRef, w: &mut Window) -> Result<()> {
    let map = &reader.args["after_map"];
    let account = &reader.account.label;
    let mut bound = lookup(map, account, &cid(p).to_string());
    if bound.is_none() && map.as_object().is_some_and(|m| !m.is_empty()) {
        reader.charge("peer_dialogs")?;
        let peer = reader.account.client.resolve_peer(p).await?;
        ensure!(peer.id() == p.id, "PEER_NOT_FOUND: invalid chat");
        bound = record::peer(&peer)["username"]
            .as_str()
            .and_then(|u| lookup(map, account, u));
        reader.remember(peer);
    }
    if let Some(value) = bound {
        w.after = id(&value, true)?;
        if reader.args["reverse"].is_null() {
            w.ascending = w.after.is_some() && w.before.is_none();
        }
    }
    Ok(())
}

fn target(
    entry: &Value,
    default: &str,
    known: &[String],
    args: &Value,
) -> Result<(Value, String, Value)> {
    let mut account = default.to_owned();
    let mut input = args.clone();
    let mut chat = entry.clone();
    if let Some(obj) = entry.as_object() {
        ensure!(
            obj.keys().all(|k| matches!(
                k.as_str(),
                "chat" | "chat_id" | "id" | "topic_id" | "after_id" | "account"
            )),
            "INVALID_ARGUMENT: invalid chats entry field"
        );
        chat = entry
            .get("chat")
            .or_else(|| entry.get("chat_id"))
            .or_else(|| entry.get("id"))
            .cloned()
            .unwrap_or_default();
        if let Some(label) = obj.get("account") {
            account = label
                .as_str()
                .context("INVALID_ARGUMENT: invalid account")?
                .to_owned();
        }
        for key in ["topic_id", "after_id"] {
            if let Some(v) = obj.get(key) {
                id(v, key == "after_id")?;
                input[key] = v.clone();
            }
        }
    }
    let raw = chat.clone();
    if let Some(s) = chat.as_str() {
        let mut s = s.trim();
        if let Some((prefix, tail)) = s.split_once(':')
            && known.iter().any(|label| label == prefix)
        {
            ensure!(
                entry.get("account").is_none() || account == prefix,
                "INVALID_ARGUMENT: conflicting accounts for chat target"
            );
            account = prefix.to_owned();
            s = tail.trim();
        }
        ensure!(!s.is_empty(), "INVALID_ARGUMENT: empty chat target");
        if input["after_id"].is_null()
            && let Some(n) = lookup(&args["after_map"], &account, s)
        {
            input["after_id"] = n;
        }
        chat = json!(s);
    }
    ensure!(
        chat.is_string() || chat.is_i64(),
        "INVALID_ARGUMENT: each chats entry needs a chat"
    );
    ensure!(
        account != "all",
        "INVALID_ARGUMENT: choose an account for each batch entry"
    );
    input["chat"] = chat;
    input["account"] = json!(account);
    input["limit"] = json!(
        args["limit"]
            .as_u64()
            .unwrap_or(DEFAULT_LIMIT as u64)
            .min(MAX_PER_CHAT as u64)
    );
    Ok((raw, account, input))
}

pub(super) async fn run(app: &App, default: &str, args: &Value) -> Result<Output> {
    let start = Instant::now();
    let budget = Duration::from_secs(app.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64);
    let entries = if let Some(chats) = args["chats"].as_array() {
        chats.clone()
    } else {
        args["after_map"]
            .as_object()
            .context("INVALID_ARGUMENT: invalid after_map")?
            .keys()
            .map(|k| json!(k))
            .collect()
    };
    let mut meta = json!({"account":default});
    let mut truncated = entries.len() > MAX_CHATS;
    if truncated {
        meta["capped_from"] = json!(entries.len());
    }
    let mut chats = Vec::new();
    let mut errors = Vec::new();
    let mut scanned = 0;
    let mut total = 0;
    for (index, entry) in entries.iter().take(MAX_CHATS).enumerate() {
        if !chats.is_empty() && budget.saturating_sub(start.elapsed()) < TIME_RESERVE {
            truncated = true;
            meta["stopped_reason"] = json!("timeout_budget");
            meta["skipped_timeout"] = json!(&entries[index..entries.len().min(MAX_CHATS)]);
            break;
        }
        let (raw, label, mut input) = target(entry, default, &app.config.labels, args)?;
        if args["chats"].is_null() {
            input["after_id"] = args["after_map"][entry.as_str().unwrap()].clone();
        }
        let result = async {
            let ac = app.account(&label)?;
            single(app, &ac, &input)
                .await
                .inspect_err(|e| app.rpc_error(&ac, e))
        }
        .await;
        match result {
            Ok((mut out, title)) => {
                let count = out.meta["returned"].as_u64().unwrap_or_default();
                let mut c = json!({"account":label,"chat_id":out.data["chat_id"],"chat_title":title,"count":count});
                c["messages"] = out.data["messages"].take();
                if !input["topic_id"].is_null() {
                    c["topic_id"] = input["topic_id"].clone();
                }
                for key in [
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
                if !detail["retry_after_sec"].is_null()
                    || matches!(detail["code"].as_str(), Some("RATE_LIMITED" | "FLOOD_WAIT"))
                {
                    truncated = true;
                    meta["skipped_rate_limited"] =
                        json!(&entries[index..entries.len().min(MAX_CHATS)]);
                    meta["retry_after_sec"] = detail["retry_after_sec"].clone();
                    break;
                }
                detail["account"] = json!(label);
                detail["chat"] = raw;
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
    #[test]
    fn scoped_after_and_per_entry_overrides() {
        let args = json!({"after_map":{"work:@alice":10},"topic_id":3,"limit":100});
        let known = vec!["work".into()];
        let (_, label, input) = target(&json!("work:alice"), "default", &known, &args).unwrap();
        assert_eq!(label, "work");
        assert_eq!(input["after_id"], 10);
        assert_eq!(input["topic_id"], 3);
        assert_eq!(input["limit"], MAX_PER_CHAT);
        let entry = json!({"chat":"@alice","account":"work","after_id":20,"topic_id":5});
        let (_, _, input) = target(&entry, "default", &known, &args).unwrap();
        assert_eq!(input["after_id"], 20);
        assert_eq!(input["topic_id"], 5);
        assert!(target(&json!({"chat":1,"topic":2}), "default", &known, &args).is_err());
        assert!(
            target(
                &json!({"chat":"work:alice","account":"personal"}),
                "default",
                &known,
                &args
            )
            .is_err()
        );
        assert_eq!(
            lookup(&json!({"alice":1,"work:@alice":2}), "work", "alice"),
            Some(json!(2))
        );
    }
}
