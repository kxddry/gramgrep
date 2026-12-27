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

// Pass account failures through to the single- or multi-chat dispatcher.
// Both call App::rpc_error before producing an error response.
fn detail_error(err: InvocationError) -> Result<String> {
    match err {
        InvocationError::Rpc(rpc) if !matches!(rpc.code, 401 | 420) => Ok(rpc.name),
        InvocationError::Rpc(_) => Err(err.into()),
        _ => Ok("REQUEST_FAILED".into()),
    }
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
    async fn detail(
        &self,
        section: Include,
        p: PeerRef,
        msg_id: i32,
    ) -> Result<Value, InvocationError> {
        if section == Include::ReadBy {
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

    pub(super) async fn details(&mut self, rows: &mut [Row]) -> Result<()> {
        for row in rows.iter_mut() {
            annotate(&mut row.data, &self.peers);
        }
        if matches!(self.mode, Mode::Scheduled) {
            return Ok(());
        }
        let Some(p) = self.peer else { return Ok(()) };
        for section in [Include::ReadBy, Include::Stats] {
            if !self.args.includes(section) {
                continue;
            }
            let key = section.as_str();
            let eligible = |r: &Row| section != Include::ReadBy || r.data["out"] == true;
            if rows.iter().filter(|r| eligible(r)).count() > DETAILS {
                self.meta[format!("{key}_capped_at")] = json!(DETAILS);
            }
            let error = format!("{key}_error");
            for row in rows.iter_mut().filter(|r| eligible(r)).take(DETAILS) {
                if section == Include::Stats && p.id.kind() != PeerKind::Channel {
                    row.data[&error] = json!("UNSUPPORTED_STATS");
                    continue;
                }
                self.charge("details")?;
                match self.detail(section, p, row.id).await {
                    Ok(value) => row.data[key] = value,
                    Err(err) => {
                        let name = detail_error(err)?;
                        let admin_required = name == "CHAT_ADMIN_REQUIRED";
                        row.data[&error] = Value::String(name);
                        if admin_required {
                            self.meta[&error] = row.data[&error].clone();
                            break;
                        }
                    }
                }
            }
        }
        if self.args.includes(Include::ReadBy) || self.args.includes(Include::Reactions) {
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

    async fn names(&mut self, rows: &mut [Row], p: PeerRef) -> Result<()> {
        let keys = [
            (Include::ReadBy, "read_by", "user_id"),
            (Include::Reactions, "recent_reactions", "peer_id"),
        ];
        let mut names: HashMap<i64, String> = self
            .peers
            .iter()
            .filter(|(id, _)| self.app.config.visible(**id))
            .filter_map(|(&id, card)| Some((id, card["title"].as_str()?.to_owned())))
            .collect();
        let mut missing = HashMap::new();
        for row in rows.iter() {
            for (section, key, field) in keys {
                if !self.args.includes(section) {
                    continue;
                }
                for item in row.data[key].as_array().into_iter().flatten() {
                    if let Some(uid) = item[field].as_i64()
                        && uid > 0
                        && self.app.config.visible(uid)
                        && !names.contains_key(&uid)
                    {
                        missing.insert(uid, row.id);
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
                    Err(err) => {
                        detail_error(err)?;
                    }
                }
            }
        }
        for row in rows {
            for (section, key, field) in keys {
                if !self.args.includes(section) {
                    continue;
                }
                if let Some(entries) = row.data.get_mut(key).and_then(Value::as_array_mut) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_failures_propagate_instead_of_becoming_row_errors() {
        let rpc = |error_code, name: &str| {
            InvocationError::Rpc(
                t::RpcError {
                    error_code,
                    error_message: name.into(),
                }
                .into(),
            )
        };
        for (code, name) in [(401, "SESSION_REVOKED"), (420, "FLOOD_WAIT_14")] {
            let err = detail_error(rpc(code, name)).unwrap_err();
            assert!(matches!(
                err.downcast_ref::<InvocationError>(),
                Some(InvocationError::Rpc(rpc)) if rpc.code == code
            ));
            if code == 420 {
                assert_eq!(crate::failure(&err)["error"]["retry_after_sec"], 14);
            }
        }
        assert_eq!(
            detail_error(rpc(400, "CHAT_ADMIN_REQUIRED")).unwrap(),
            "CHAT_ADMIN_REQUIRED"
        );
    }
}
