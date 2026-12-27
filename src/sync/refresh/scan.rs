use super::*;

struct Scan {
    watched: HashSet<i64>,
    filters: Option<dialogs::Filters>,
    seen: HashSet<i64>,
    targets: Vec<Target>,
    coverage: HashMap<i64, history::Coverage>,
}

impl Pass<'_> {
    async fn filters(&self) -> Result<dialogs::Filters> {
        // One folder list plus the three notification defaults.
        for _ in 0..4 {
            self.app.charge(&self.account.label, "sync_dialogs", None)?;
        }
        let result = timeout(
            RPC_TIMEOUT,
            dialogs::Filters::new(
                self.app,
                self.account,
                &json!({"include":["folders"]}),
                true,
            ),
        )
        .await?;
        if let Err(error) = &result {
            self.app.limits.observe(&self.account.label, error);
        }
        result
    }

    pub(super) async fn scan(&self) -> Result<(Vec<Target>, HashMap<i64, history::Coverage>)> {
        let app = self.app.clone();
        let watched = self
            .store(move |sink| crate::watch::watched(&app, &sink.label))
            .await
            .unwrap_or_default();
        let filters = self.filters().await.ok();
        let mut scan = Scan {
            watched,
            filters,
            seen: HashSet::new(),
            targets: Vec::new(),
            coverage: HashMap::new(),
        };
        if let Some(filters) = &scan.filters {
            let folders = filters.folders.clone();
            self.store(move |sink| sink.folders(&folders)).await?;
        }
        let mut complete = true;
        for folder in [0, 1] {
            match self.list(folder, &mut scan).await {
                Ok(done) => complete &= done,
                Err(_) => {
                    tracing::warn!("Dialog list refresh incomplete");
                    complete = false;
                }
            }
        }
        if complete && !self.app.config.restricted() {
            let ids = scan.seen;
            self.store(move |sink| {
                sink.mirror.lock()?.execute(
                    "UPDATE chats SET in_dialogs=0 WHERE account=? AND in_dialogs=1
                    AND chat_id NOT IN (SELECT value FROM json_each(?))",
                    params![sink.label, json!(ids)],
                )?;
                Ok(())
            })
            .await?;
        }
        Ok((scan.targets, scan.coverage))
    }

    async fn list(&self, folder: i32, scan: &mut Scan) -> Result<bool> {
        let mut left = self
            .app
            .config
            .number("TG_MIRROR_DIALOG_LIMIT", 1000)
            .clamp(1, 1000);
        let mut offset = (0, 0, e::InputPeer::Empty);
        let mut exclude_pinned = false;
        let mut valid = true;
        let mut scanned = 0;
        let mut total = None;
        while left > 0 {
            let started = Started::now();
            let result = self
                .rpc(
                    "sync_dialogs",
                    rpc::GetDialogs {
                        exclude_pinned,
                        folder_id: Some(folder),
                        offset_date: offset.0,
                        offset_id: offset.1,
                        offset_peer: offset.2.clone(),
                        limit: PAGE.min(left as i32),
                        hash: 0,
                    },
                )
                .await?;
            let (dialogs, messages, chats, users, done) = match result {
                e::messages::Dialogs::Dialogs(d) => (d.dialogs, d.messages, d.chats, d.users, true),
                e::messages::Dialogs::Slice(d) => {
                    // The initial count includes pins. Later pages exclude them.
                    let expected = *total.get_or_insert(d.count as usize);
                    (d.dialogs, d.messages, d.chats, d.users, scanned >= expected)
                }
                e::messages::Dialogs::NotModified(_) => return Ok(false),
            };
            if dialogs.is_empty() {
                return Ok(done && valid);
            }
            crate::session::warm(self.app, self.account, &chats, &users).await?;
            let entities = dialogs::entities(self.account, chats, users);
            let mut previews = Vec::new();
            let mut cards = Vec::new();
            let mut next = None;
            let mut pinned = false;
            let within_limit = dialogs.len() <= left;
            for dialog in dialogs.into_iter().take(left) {
                left -= 1;
                scanned += 1;
                if matches!(dialog, e::Dialog::Community(_)) {
                    valid = false;
                }
                let e::Dialog::Dialog(d) = dialog else {
                    continue;
                };
                let id = record::signed(&d.peer);
                let Some((peer, base)) = entities.get(&id) else {
                    valid = false;
                    continue;
                };
                let raw = messages
                    .iter()
                    .find(|m| m.id() == d.top_message && record::chat_id(m) == Some(id));
                if !d.pinned {
                    next = raw
                        .and_then(date)
                        .map(|time| (time, d.top_message, (*peer).into()));
                } else {
                    pinned = true;
                }
                if !self.app.config.visible(id) {
                    continue;
                }
                if !scan.seen.insert(id) {
                    valid = false;
                    continue;
                }
                let mut chat = base.clone();
                let member = chat["left"] != true
                    && chat["deactivated"] != true
                    && chat["migrated_to"].is_null();
                chat["in_dialogs"] = json!(member);
                if !member {
                    cards.push(chat);
                    continue;
                }
                let whole = self.app.config.allows(id, None);
                let priority = if id == self.account.user_id {
                    Priority::Saved
                } else if scan.watched.contains(&id) {
                    Priority::Watched
                } else if d.pinned {
                    Priority::Pinned
                } else if chat["is_forum"] == true {
                    Priority::Forum
                } else {
                    Priority::Ordinary
                };
                if whole {
                    if let Some(filters) = &scan.filters {
                        filters.apply(&mut chat, &d);
                        chat["folder_ids"] = Value::Array(
                            filters
                                .folders
                                .iter()
                                .filter(|f| dialogs::folder_matches(f, &chat))
                                .map(|f| f["id"].clone())
                                .collect(),
                        );
                    } else {
                        chat["is_muted"] = json!(mute_until(&d.notify_settings));
                        chat["unread_count"] = json!(d.unread_count);
                        chat["unread_mark"] = json!(d.unread_mark);
                        chat["unread_mentions_count"] = json!(d.unread_mentions_count);
                    }
                    chat["read_inbox_max_id"] = json!(d.read_inbox_max_id);
                    chat["read_outbox_max_id"] = json!(d.read_outbox_max_id);
                    chat["unread_reactions_count"] = json!(d.unread_reactions_count);
                    if chat["is_forum"] == true {
                        chat["raw_dialog_unread_count"] = json!(d.unread_count);
                    }
                    chat["last_msg_id"] = json!(d.top_message);
                }
                chat["is_pinned"] = json!(d.pinned);
                chat["is_archived"] = json!(folder == 1);
                if let Some(row) = raw.and_then(|m| self.sink.message(&chat, m)) {
                    chat["last_msg_id"] = row["id"].clone();
                    chat["last_msg_at"] = row["date_utc"].clone();
                    chat["last_msg_out"] = row["out"].clone();
                    if (folder == 0 || priority != Priority::Ordinary)
                        && raw
                            .and_then(date)
                            .is_some_and(|d| i64::from(d) >= self.cutoff)
                    {
                        previews.push(row);
                    }
                }
                cards.push(chat.clone());
                scan.targets.push(Target {
                    cid: id,
                    peer: *peer,
                    chat,
                    top: d.top_message,
                    priority,
                });
            }
            let coverage = self
                .store(move |sink| {
                    // Read the previous watermark before the preview can invalidate
                    // coverage. Limit the lookup to the peers on this page.
                    let coverage = sink.coverage(&cards)?;
                    for card in &cards {
                        sink.mirror.upsert_chat(&sink.label, card)?;
                    }
                    sink.mirror
                        .upsert_snapshot(&sink.label, &previews, started)?;
                    sink.update_coverage(&cards)?;
                    Ok(coverage)
                })
                .await?;
            scan.coverage.extend(coverage);
            if done || total == Some(scanned) {
                return Ok(valid && within_limit);
            }
            if let Some(cursor) = next.filter(|cursor| *cursor != offset) {
                offset = cursor;
            } else if exclude_pinned || !pinned {
                return Ok(false);
            }
            exclude_pinned = true;
        }
        Ok(false)
    }
}

impl Sink {
    fn folders(&self, folders: &[Value]) -> Result<()> {
        if self.config.restricted() {
            return Ok(());
        }
        let mut db = self.mirror.lock()?;
        let tx = db.transaction()?;
        tx.execute("DELETE FROM folders WHERE account=?", [&self.label])?;
        for f in folders {
            let id = f["id"].as_i64().context("missing folder id")?;
            mirror::upsert(
                &tx,
                "folders",
                &[
                    ("account", self.label.clone().into()),
                    ("folder_id", id.into()),
                ],
                &json!({"title":record::name(f["title"].as_str().unwrap_or_default()),"is_chatlist":f["is_chatlist"]==true,"filter":f}),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn update_coverage(&self, cards: &[Value]) -> Result<()> {
        let mut db = self.mirror.lock()?;
        let tx = db.transaction()?;
        for card in cards {
            let id = card["id"].as_i64().context("missing chat id")?;
            tx.execute(
                "UPDATE chats SET history_complete=0 WHERE account=? AND chat_id=?
                AND (NOT ? OR coalesce(last_msg_id,0)>coalesce(backfill_msg_id,0))",
                params![self.label, id, self.config.allows(id, None)],
            )?;
            if id > 0 && card["in_dialogs"] == true {
                mirror::upsert(
                    &tx,
                    "contacts",
                    &[
                        ("account", self.label.clone().into()),
                        ("user_id", id.into()),
                    ],
                    &json!({"first_name":card["title"],"username":card["username"],"is_bot":card["is_bot"],"last_interaction_at":card["last_msg_at"]}),
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}
