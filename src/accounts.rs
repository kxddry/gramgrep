use super::*;
use uuid::Uuid;

const PAGE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_PAGES: usize = 512;
fn ascending(args: &Value) -> bool {
    !args["around_id"].is_null()
        || args["reverse"].as_bool().unwrap_or(
            (!args["after_id"].is_null() || args["unread_only"] == true)
                && args["before_id"].as_i64().unwrap_or_default() == 0,
        )
}

// Each source must contribute up to a full page of unseen candidates.
// The replay count comes only from the server's scoped continuation.
pub(crate) fn page_size(limit: usize, replayed: usize) -> usize {
    limit + replayed
}

impl App {
    pub(crate) fn positions(
        &self,
        scope: &Value,
        token: Option<&str>,
    ) -> Result<BTreeMap<String, Value>> {
        let Some(token) = token else {
            return Ok(self
                .config
                .labels
                .iter()
                .map(|label| (label.clone(), Value::Null))
                .collect());
        };
        let pages = self.pages.lock().unwrap();
        let page = pages
            .get(token)
            .filter(|p| p.created.elapsed() < PAGE_TTL && &p.scope == scope)
            .context("INVALID_CURSOR: expired or mismatched cursor, start over without cursor")?;
        Ok(page.positions.clone())
    }
    pub(crate) fn save_page(&self, scope: Value, positions: BTreeMap<String, Value>) -> String {
        let mut pages = self.pages.lock().unwrap();
        pages.retain(|_, p| p.created.elapsed() < PAGE_TTL);
        if pages.len() >= MAX_PAGES
            && let Some(key) = pages
                .iter()
                .min_by_key(|(_, p)| p.created)
                .map(|(k, _)| k.clone())
        {
            pages.remove(&key);
        }
        let key = Uuid::new_v4().simple().to_string();
        pages.insert(
            key.clone(),
            Page {
                created: Instant::now(),
                scope,
                positions,
            },
        );
        key
    }
    pub(super) async fn all(&self, tool: &str, args: &Value) -> Result<Output> {
        let (key, default) = match tool {
            "chats" if args["chat"].is_null() => ("chats", 30),
            "search" if args["scope"].as_str().unwrap_or("my_chats") == "my_chats" => {
                ("results", 20)
            }
            "messages"
                if args["kind"].as_str().unwrap_or("normal") == "normal"
                    && [
                        "chats",
                        "after_map",
                        "comments_of",
                        "saved_peer",
                        "saved_tag",
                    ]
                    .iter()
                    .all(|k| args[*k].is_null()) =>
            {
                ("messages", 30)
            }
            "people" if args["action"] == "aliases" => ("aliases", 50),
            "draft" if args["action"].as_str().unwrap_or("list") == "list" => ("drafts", 0),
            _ => bail!("INVALID_ARGUMENT: choose a single account for this operation"),
        };
        let paged = matches!(tool, "chats" | "search");
        ensure!(
            paged || args["cursor"].is_null(),
            "INVALID_CURSOR: this operation does not accept a cursor"
        );
        let mut query = args.clone();
        let token = query.as_object_mut().unwrap().remove("cursor");
        let scope = json!([tool, query]);
        let positions = self.positions(&scope, token.as_ref().and_then(Value::as_str))?;
        let limit = if default == 0 {
            usize::MAX
        } else {
            args["limit"]
                .as_u64()
                .unwrap_or(default)
                .clamp(1, if tool == "search" { 100 } else { 200 }) as usize
        };
        let responses = futures::future::join_all(positions.iter().map(|(label, start)| {
            let mut request = query.clone();
            request["account"] = json!(label);
            if let Some(cursor) = start["cursor"].as_str() {
                request["cursor"] = json!(cursor);
            }
            if tool == "messages" && request["unread_only"] == true {
                request["reverse"] = json!(ascending(args));
            }
            let replayed = start["seen"].as_array().map_or(0, Vec::len);
            async move { self.one(tool, &request, label, replayed).await }
        }))
        .await;
        let mut merged = Merge::default();
        for ((label, start), response) in positions.into_iter().zip(responses) {
            match response {
                Ok(out) => merged.add(key, &label, start, out)?,
                Err(error) => merged.failed(label, start, error),
            }
        }
        let (mut output, next) = merged.finish(key, args, limit)?;
        if paged && !next.is_empty() {
            output.meta["next_cursor"] = json!(self.save_page(scope, next));
        }
        Ok(output)
    }
}

#[derive(Default)]
struct Merge {
    rows: Vec<Value>,
    labels: Vec<String>,
    folders: Vec<Value>,
    unverified: Vec<Value>,
    errors: BTreeMap<String, Value>,
    retries: BTreeMap<String, u64>,
    first_error: Option<anyhow::Error>,
    scanned: u64,
    truncated: bool,
    next: BTreeMap<String, Value>,
    replay: BTreeMap<String, Value>,
}

fn identity(row: &Value) -> Value {
    json!([row["chat_id"], row["id"]])
}

fn order(row: &Value) -> (&str, i64) {
    (
        row["date_utc"]
            .as_str()
            .or_else(|| row["last_msg_at"].as_str())
            .unwrap_or_default(),
        row["last_msg_id"]
            .as_i64()
            .or_else(|| row["id"].as_i64())
            .unwrap_or_default(),
    )
}

impl Merge {
    fn add(&mut self, key: &str, label: &str, start: Value, mut out: Output) -> Result<()> {
        let items = out.data[key]
            .as_array_mut()
            .context("INVALID_RESPONSE: missing account results")?;
        self.scanned += out.meta["scanned"].as_u64().unwrap_or(items.len() as u64);
        self.truncated |= out.meta["truncated"] == true;
        if let Some(cursor) = out.meta["next_cursor"].as_str() {
            self.next.insert(label.to_owned(), json!({"cursor":cursor}));
        }
        if matches!(key, "chats" | "results") {
            // Re-read partially consumed pages by identity. Never cache message bodies
            // or advance past hits that lost the merge to another account.
            if let Some(seen) = start["seen"].as_array() {
                ensure!(
                    seen.iter()
                        .all(|id| items.iter().any(|row| identity(row) == *id)),
                    "INVALID_CURSOR: account page changed, restart without cursor"
                );
                items.retain(|row| !seen.contains(&identity(row)));
            }
            self.replay.insert(label.to_owned(), start);
        }
        for mut row in items.drain(..) {
            row["account"] = json!(label);
            self.rows.push(row);
        }
        if let Some(folders) = out.data["folders"].as_array_mut() {
            for mut folder in folders.drain(..) {
                folder["account"] = json!(label);
                self.folders.push(folder);
            }
        }
        if let Some(unverified) = out.meta["unverified_forums"].as_array() {
            self.unverified.extend(
                unverified
                    .iter()
                    .map(|row| json!({"account":label,"forum":row})),
            );
        }
        self.labels.push(label.to_owned());
        Ok(())
    }

    fn failed(&mut self, label: String, start: Value, error: anyhow::Error) {
        let detail = failure(&error)["error"].take();
        let retry = detail["retry_after_sec"].as_u64();
        if let Some(delay) = retry {
            self.retries.insert(label.clone(), delay);
        }
        if retry.is_some()
            || matches!(
                detail["code"].as_str(),
                Some("ACCOUNT_OFFLINE" | "TIMEOUT" | "DIALOG_STATE_UNAVAILABLE")
            )
            || error.is::<InvocationError>()
        {
            self.next.insert(label.clone(), start);
        }
        self.errors.insert(label, detail);
        if self.first_error.as_ref().is_none_or(detail_is_offline) {
            self.first_error = Some(error);
        }
        self.truncated = true;
    }

    fn finish(
        mut self,
        key: &str,
        args: &Value,
        limit: usize,
    ) -> Result<(Output, BTreeMap<String, Value>)> {
        if self.labels.is_empty() {
            return Err(self
                .first_error
                .context("ACCOUNT_UNAVAILABLE: no accounts configured")?);
        }
        let mut meta = json!({"account":"all","scanned":self.scanned});
        if matches!(key, "messages" | "chats" | "results") {
            let ascending = key == "messages" && ascending(args);
            self.rows.sort_by(|a, b| {
                if ascending {
                    order(a).cmp(&order(b))
                } else {
                    order(b).cmp(&order(a))
                }
            });
            if key == "messages" {
                meta["order"] = json!(if ascending { "asc" } else { "desc" });
            }
        }
        if self.rows.len() > limit {
            self.truncated = true;
            let (selected, overflow) = self.rows.split_at(limit);
            for row in overflow {
                let Some(label) = row["account"].as_str() else {
                    continue;
                };
                if let Some(mut page) = self.replay.remove(label) {
                    let mut seen = page["seen"].as_array().cloned().unwrap_or_default();
                    seen.extend(
                        selected
                            .iter()
                            .filter(|v| v["account"] == label)
                            .map(identity),
                    );
                    page["seen"] = Value::Array(seen);
                    self.next.insert(label.to_owned(), page);
                }
            }
            self.rows.truncate(limit);
        }
        meta["returned"] = json!(self.rows.len());
        meta["truncated"] = json!(self.truncated || !self.next.is_empty());
        if !self.errors.is_empty() {
            meta["account_errors"] = json!(self.errors);
        }
        if !self.retries.is_empty() {
            meta["retry_after_sec"] = json!(self.retries.values().max());
            meta["account_retry_after_sec"] = json!(self.retries);
        }
        if !self.unverified.is_empty() {
            meta["unverified_forums"] = Value::Array(self.unverified);
        }
        let mut data = json!({"accounts":self.labels});
        if key == "results" {
            data["scope"] = json!("my_chats");
        }
        if key == "chats"
            && args["include"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "folders"))
        {
            data["folders"] = Value::Array(self.folders);
        }
        data[key] = Value::Array(self.rows);
        Ok((Output::new(data).with_meta(meta), self.next))
    }
}
fn detail_is_offline(error: &anyhow::Error) -> bool {
    failure(error)["error"]["code"] == "ACCOUNT_OFFLINE"
}

#[cfg(test)]
mod tests {
    #[test]
    fn replay_refills_before_merging_across_accounts() -> Result<()> {
        let mut positions =
            BTreeMap::from([("a".to_owned(), Value::Null), ("b".to_owned(), Value::Null)]);
        let mut received = Vec::new();
        while !positions.is_empty() {
            let mut merged = Merge::default();
            for (label, start) in positions {
                let source: &[i64] = if label == "a" { &[10, 9, 8] } else { &[11, 2] };
                let n =
                    page_size(2, start["seen"].as_array().map_or(0, Vec::len)).min(source.len());
                merged.add("results", &label, start, page("results", &source[..n]))?;
            }
            let (out, next) = merged.finish("results", &json!({}), 2)?;
            received.extend(
                out.data["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row["id"].as_i64().unwrap()),
            );
            assert!(received.len() <= 5);
            positions = next;
        }
        assert_eq!(received, [11, 10, 9, 8, 2]);
        Ok(())
    }
    use super::*;
    fn page(key: &str, ids: &[i64]) -> Output {
        let rows: Vec<_> = ids
            .iter()
            .map(|id| json!({"id":id,"chat_id":101,"date_utc":"2026-01-01T10:00:00Z"}))
            .collect();
        Output::new(json!({(key):rows}))
    }

    #[test]
    fn merged_history_preserves_the_requested_order_before_truncation() -> Result<()> {
        for (args, expected) in [
            (json!({"after_id":10}), json!([11, 12])),
            (json!({"unread_only":true}), json!([11, 12])),
            (json!({"around_id":12}), json!([11, 12])),
            (json!({"after_id":10,"reverse":false}), json!([14, 13])),
            (json!({"before_id":15}), json!([14, 13])),
        ] {
            let mut merged = Merge::default();
            merged.add("messages", "a", Value::Null, page("messages", &[14, 12]))?;
            merged.add("messages", "b", Value::Null, page("messages", &[11, 13]))?;
            let (out, _) = merged.finish("messages", &args, 2)?;
            let ids: Vec<_> = out.data["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].clone())
                .collect();
            assert_eq!(json!(ids), expected);
            assert_eq!(out.meta["truncated"], true);
        }
        Ok(())
    }

    #[test]
    fn replay_does_not_skip_hits_or_advance_an_unread_account() -> Result<()> {
        let mut first = Merge::default();
        first.add("results", "a", Value::Null, page("results", &[9, 6]))?;
        first.add("results", "b", Value::Null, page("results", &[10, 7]))?;
        first.failed(
            "c".into(),
            Value::Null,
            anyhow::anyhow!("ACCOUNT_OFFLINE: disconnected"),
        );
        let (out, mut next) = first.finish("results", &json!({}), 2)?;
        assert_eq!(out.data["results"][0]["id"], 10);
        assert!(next["c"].is_null());
        let mut second = Merge::default();
        second.add(
            "results",
            "a",
            next.remove("a").unwrap(),
            page("results", &[9, 6]),
        )?;
        second.add(
            "results",
            "b",
            next.remove("b").unwrap(),
            page("results", &[10, 7]),
        )?;
        let (out, last) = second.finish("results", &json!({}), 2)?;
        assert_eq!(out.data["results"][0]["id"], 7);
        assert_eq!(out.data["results"][1]["id"], 6);
        assert!(last.is_empty());
        Ok(())
    }

    #[test]
    fn revoked_anchor_invalidates_an_opaque_continuation() {
        let mut merged = Merge::default();
        let result = merged.add(
            "results",
            "a",
            json!({"seen":[[101,9]]}),
            page("results", &[10, 8]),
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .starts_with("INVALID_CURSOR")
        );
    }
}
