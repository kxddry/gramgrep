use super::*;
use uuid::Uuid;

const PAGE_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_PAGES: usize = 512;

impl App {
    fn positions(&self, scope: &Value, token: Option<&str>) -> Result<BTreeMap<String, Value>> {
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
    fn save_page(&self, scope: Value, positions: BTreeMap<String, Value>) -> String {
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
                if args["chats"].is_null()
                    && args["kind"].as_str().unwrap_or("normal") == "normal" =>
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
        let limit = args["limit"].as_u64().unwrap_or(default).clamp(1, 1000) as usize;
        let mut next = BTreeMap::new();
        let mut rows = Vec::new();
        let mut errors = json!({});
        let mut successful = Vec::new();
        let mut truncated = false;
        let mut remaining = positions.len();
        for (label, cursor) in positions {
            let mut request = query.clone();
            request["account"] = json!(label);
            if paged {
                // Divide the budget before fetching to avoid discarding ranked hits on resume.
                if rows.len() >= limit {
                    next.insert(label, cursor);
                    continue;
                }
                request["limit"] = json!((limit - rows.len()).div_ceil(remaining));
                if !cursor.is_null() {
                    request["cursor"] = cursor.clone();
                }
            }
            remaining -= 1;
            match self.one(tool, &request, &label).await {
                Ok(mut out) => {
                    if let Some(items) = out.data[key].as_array_mut() {
                        for mut row in items.drain(..) {
                            row["account"] = json!(label);
                            rows.push(row);
                        }
                    }
                    truncated |= out.meta["truncated"] == true;
                    if paged && let Some(c) = out.meta["next_cursor"].as_str() {
                        next.insert(label.clone(), json!(c));
                    }
                    successful.push(label);
                }
                Err(err) => {
                    errors[&label] = failure(&err)["error"].take();
                    if paged {
                        next.insert(label, cursor);
                    }
                    truncated = true;
                }
            }
        }
        ensure!(
            !successful.is_empty(),
            "ACCOUNT_UNAVAILABLE: no account completed this request, check health and account-specific calls"
        );
        if tool == "messages" {
            rows.sort_by(|a, b| b["date_utc"].as_str().cmp(&a["date_utc"].as_str()));
            if args["reverse"] == true {
                rows.reverse();
            }
            truncated |= rows.len() > limit;
            rows.truncate(limit);
        }
        let mut meta =
            json!({"account":"all","returned":rows.len(),"truncated":truncated||!next.is_empty()});
        if !next.is_empty() {
            meta["next_cursor"] = json!(self.save_page(scope, next));
        }
        if errors != json!({}) {
            meta["account_errors"] = errors;
        }
        Ok(Output::new(json!({(key):rows,"accounts":successful})).with_meta(meta))
    }
}
