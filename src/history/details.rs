use super::*;
use grammers_client::InvocationError;
use rusqlite::{OptionalExtension, params};

const DETAILS: usize = 5;

fn graph(g: e::StatsGraph) -> Value {
    match g {
        e::StatsGraph::Graph(g) => {
            let e::DataJson::Json(data) = g.json;
            json!(
                record::text(&data.data)
                    .chars()
                    .take(4000)
                    .collect::<String>()
            )
        }
        e::StatsGraph::Error(err) => json!({"error":record::text(&err.error)}),
        e::StatsGraph::Async(job) => json!({"async_token":job.token}),
    }
}

fn limited(err: &InvocationError) -> bool {
    matches!(err,InvocationError::Rpc(rpc) if rpc.code==420)
}

fn annotate(row: &mut Value, peers: &HashMap<i64, Value>) {
    if let Some(p) = row["sender_id"].as_i64().and_then(|id| peers.get(&id)) {
        row["sender"] = p["title"].clone();
        row["sender_username"] = p["username"].clone();
    }
    if row["forwarded_from"]["from_name"].is_null()
        && let Some(p) = row["forwarded_from"]["from_id"]
            .as_i64()
            .and_then(|id| peers.get(&id))
    {
        row["forwarded_from"]["from_name"] = p["title"].clone();
    }
}

impl Reader<'_> {
    async fn detail(&self, key: &str, p: PeerRef, msg_id: i32) -> Result<Value, InvocationError> {
        if key == "read_by" {
            let readers = self
                .account
                .client
                .invoke(&f::messages::GetMessageReadParticipants {
                    peer: p.into(),
                    msg_id,
                })
                .await?;
            return Ok(Value::Array(
                readers
                    .into_iter()
                    .map(|e::ReadParticipantDate::Date(x)| {
                        json!({
                            "user_id":x.user_id,"date":record::iso(x.date)
                        })
                    })
                    .collect(),
            ));
        }
        let e::stats::MessageStats::Stats(s) = self
            .account
            .client
            .invoke(&f::stats::GetMessageStats {
                dark: false,
                channel: p.into(),
                msg_id,
            })
            .await?;
        Ok(
            json!({"views_graph":graph(s.views_graph),"reactions_by_emotion_graph":graph(s.reactions_by_emotion_graph)}),
        )
    }

    pub(super) async fn details(&mut self, rows: &mut [Value]) -> Result<()> {
        for row in rows.iter_mut() {
            annotate(row, &self.peers);
        }
        if matches!(self.mode, Mode::Scheduled) {
            return Ok(());
        }
        let Some(p) = self.peer else { return Ok(()) };
        for key in ["read_by", "stats"] {
            if !includes(self.args, key) {
                continue;
            }
            let eligible = |r: &Value| key != "read_by" || r["out"] == true;
            if rows.iter().filter(|r| eligible(r)).count() > DETAILS {
                self.meta[format!("{key}_capped_at")] = json!(DETAILS);
            }
            for row in rows.iter_mut().filter(|r| eligible(r)).take(DETAILS) {
                let mid = row["id"].as_i64().unwrap() as i32;
                let error = format!("{key}_error");
                if key == "stats" && p.id.kind() != PeerKind::Channel {
                    row[&error] = json!("UNSUPPORTED_STATS");
                    continue;
                }
                self.charge("details")?;
                match self.detail(key, p, mid).await {
                    Ok(value) => row[key] = value,
                    Err(err) if limited(&err) => return Err(err.into()),
                    Err(err) if err.is("CHAT_ADMIN_REQUIRED") => {
                        row[&error] = json!("CHAT_ADMIN_REQUIRED");
                        self.meta[&error] = row[&error].clone();
                        break;
                    }
                    Err(InvocationError::Rpc(err)) => row[&error] = json!(err.name),
                    Err(_) => row[&error] = json!("REQUEST_FAILED"),
                }
            }
        }
        if includes(self.args, "read_by") || includes(self.args, "reactions") {
            self.names(rows, p).await?;
        }
        Ok(())
    }

    fn cached_names(
        &self,
        missing: &HashMap<i64, i32>,
        names: &mut HashMap<i64, String>,
    ) -> Result<()> {
        let db = self.app.mirror.lock()?;
        let mut stmt=db.prepare("SELECT coalesce(nullif(trim(coalesce(first_name,'') || ' ' || coalesce(last_name,'')),''),username,alias,'') FROM contacts WHERE account=? AND user_id=?")?;
        for &uid in missing.keys() {
            if let Some(name) = stmt
                .query_row(params![self.account.label, uid], |r| r.get::<_, String>(0))
                .optional()?
                && !name.is_empty()
            {
                names.insert(uid, record::name(&name));
            }
        }
        Ok(())
    }

    async fn names(&mut self, rows: &mut [Value], p: PeerRef) -> Result<()> {
        let keys = [("read_by", "user_id"), ("recent_reactions", "peer_id")];
        let mut names: HashMap<i64, String> = self
            .peers
            .iter()
            .filter(|(id, _)| self.app.config.visible(**id))
            .filter_map(|(&id, card)| Some((id, card["title"].as_str()?.to_owned())))
            .collect();
        let mut missing = HashMap::new();
        for row in rows.iter() {
            for (key, field) in keys {
                if key == "recent_reactions" && !includes(self.args, "reactions") {
                    continue;
                }
                for item in row[key].as_array().into_iter().flatten() {
                    if let Some(uid) = item[field].as_i64()
                        && uid > 0
                        && self.app.config.visible(uid)
                        && !names.contains_key(&uid)
                    {
                        missing.insert(uid, row["id"].as_i64().unwrap() as i32);
                    }
                }
            }
        }
        if !missing.is_empty() {
            self.cached_names(&missing, &mut names)?;
            let id: Vec<_> = missing
                .into_iter()
                .filter(|(uid, _)| !names.contains_key(uid))
                .take(PAGE)
                .map(|(user_id, msg_id)| {
                    t::InputUserFromMessage {
                        peer: p.into(),
                        msg_id,
                        user_id,
                    }
                    .into()
                })
                .collect();
            if !id.is_empty() {
                self.charge("details")?;
                match self.account.client.invoke(&f::users::GetUsers { id }).await {
                    Ok(users) => {
                        for user in users {
                            if let e::User::User(u) = &user {
                                let uid = u.id;
                                let peer = Peer::User(User::from_raw(&self.account.client, user));
                                if let Some(title) = record::peer(&peer)["title"].as_str() {
                                    names.insert(uid, title.to_owned());
                                }
                            }
                        }
                    }
                    Err(err) if limited(&err) => return Err(err.into()),
                    Err(_) => {}
                }
            }
        }
        for row in rows {
            for (key, field) in keys {
                if let Some(entries) = row.get_mut(key).and_then(Value::as_array_mut) {
                    for entry in entries {
                        if let Some(name) = entry[field].as_i64().and_then(|uid| names.get(&uid)) {
                            entry["name"] = json!(name);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
