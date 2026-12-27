use super::*;

fn recent(event: &Value) -> &[Value] {
    event["recent_reactions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn counts(event: &Value) -> BTreeMap<&str, (i64, bool)> {
    event["reactions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some((
                row["emoji"].as_str()?,
                (row["count"].as_i64()?, row["chosen"] == true),
            ))
        })
        .collect()
}

fn changes(current: &Value, old: &Value, me: i64) -> Option<(Option<i64>, bool, bool, String)> {
    let mine = |r: &Value| r["my"] == true || r["peer_id"] == me;
    for (from, to, removed) in [(old, current, false), (current, old, true)] {
        let changed = recent(to).iter().filter(|v| {
            !recent(from)
                .iter()
                .any(|r| r["peer_id"] == v["peer_id"] && r["emoji"] == v["emoji"])
        });
        if let Some(reaction) =
            changed.max_by_key(|r| (old.is_null() || !mine(r), r["date"].as_str()))
        {
            let out = mine(reaction);
            let sender = reaction["peer_id"].as_i64().or(out.then_some(me));
            return Some((
                sender,
                out,
                removed,
                reaction["emoji"].as_str().unwrap_or_default().into(),
            ));
        }
    }
    let before = counts(old);
    let after = counts(current);
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut out = true;
    for &emoji in before
        .keys()
        .chain(after.keys().filter(|k| !before.contains_key(*k)))
    {
        let (n, chosen) = before.get(emoji).copied().unwrap_or_default();
        let (m, now) = after.get(emoji).copied().unwrap_or_default();
        if (n, chosen) == (m, now) {
            continue;
        }
        out &= m - n == i64::from(now) - i64::from(chosen);
        if m > n || (now && !chosen) {
            added.push(emoji)
        } else {
            removed.push(emoji)
        }
    }
    if added.is_empty() && removed.is_empty() {
        return old.is_null().then_some((None, false, true, String::new()));
    }
    let deleted = added.is_empty();
    Some((
        out.then_some(me),
        out,
        deleted,
        if deleted { removed } else { added }.join(" "),
    ))
}

impl Sink {
    pub(super) fn reaction(&self, u: &t::UpdateMessageReactions) -> Result<()> {
        let cid = record::signed(&u.peer);
        if !self.config.visible(cid) || u.msg_id <= 0 {
            return Ok(());
        }
        let saved = self.mirror.update(&self.label, |db, changes| {
            let chat = self.known_chat_on(db, cid)?;
            let saved = db.query_row(
                "SELECT topic_id,is_deleted FROM messages WHERE account=? AND chat_id=? AND msg_id=?",
                params![self.label,cid,u.msg_id],
                |r| Ok((r.get::<_,Option<i32>>(0)?, r.get::<_,bool>(1)?)),
            ).optional()?;
            if saved.is_some_and(|(_, deleted)| deleted) {
                return Ok(None);
            }
            let known = saved.and_then(|(topic, _)| topic);
            // An unverified top_msg_id can identify an ordinary discussion.
            // A cleared topic on a known message can indicate a denied move.
            let topic = (chat["is_forum"] == true)
                .then(|| known.or(u.top_msg_id.filter(|&t| t > 0))).flatten();
            if known.zip(u.top_msg_id).is_some_and(|(a, b)| a != b)
                || (!self.config.allows(cid, None) && saved.is_some() && known.is_none())
                || !self.config.allows(cid, topic)
            {
                return Ok(None);
            }
            let mut event = json!({"kind":"reaction","account":self.label,"chat_id":cid,"msg_id":u.msg_id,
                "chat_type":chat["chat_type"],"chat_title":chat["title"],"chat_username":chat["username"],
                "topic_id":topic,"date_utc":Utc::now().to_rfc3339()});
            let e::MessageReactions::Reactions(raw) = &u.reactions;
            record::reactions(&mut event, raw);
            // A notification alone is neither a message snapshot nor evidence of an edit.
            changes.push(Change::Message(cid, u.msg_id));
            db.execute(
                "UPDATE messages SET reactions_json=?,recent_reactions_json=?,saved_tags_json=?
                 WHERE account=? AND chat_id=? AND msg_id=? AND is_deleted=0",
                params![event["reactions"],event.get("recent_reactions"),event.get("saved_tags"),self.label,cid,u.msg_id],
            )?;
            Ok(Some((chat,event)))
        })?;
        let Some((chat, mut event)) = saved else {
            return Ok(());
        };
        let previous = self
            .events
            .previous_reaction(&self.label, cid, u.msg_id)
            .unwrap_or_default();
        let Some((sender, out, removed, emojis)) = changes(&event, &previous, self.me) else {
            return Ok(());
        };
        let action = if removed {
            "reaction removed"
        } else {
            "reaction"
        };
        event["text"] = json!(format!("[{}]", format!("{action} {emojis}").trim_end()));
        event["out"] = json!(out);
        event["addressed"] = json!(!out && cid > 0);
        event["sender_id"] = json!(sender);
        if sender == Some(cid) {
            event["sender_name"] = chat["title"].clone();
            event["sender_username"] = chat["username"].clone();
            event["sender_bot"] = json!(chat["is_bot"] == true || chat["chat_type"] == "bot");
        }
        self.events.publish(event);
        Ok(())
    }
}
