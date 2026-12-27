#![forbid(unsafe_code)]
#![recursion_limit = "512"]

mod accounts;
mod actions;
mod audit;
mod batch;
mod catalog;
mod compose;
mod config;
mod decoder;
mod dialogs;
pub mod events;
mod history;
mod media;
pub mod mirror;
mod preview;
mod rate;
mod record;
mod runtime;
pub mod session;
mod speech;
mod sync;
mod transfer;
pub mod transport;
pub mod updates;
mod watch;

use anyhow::{Context, Result, bail, ensure};
pub use config::Config;
use grammers_client::{Client, InvocationError};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, task::JoinSet};

#[derive(Clone)]
pub struct Account {
    pub label: String,
    pub client: Client,
    pub user_id: i64,
    pub(crate) session: Arc<grammers_session::storages::ErasedSession>,
}

#[cfg(test)]
impl Account {
    fn offline(label: &str, user_id: i64) -> Self {
        // Drop the pool runner so tests cannot initiate network requests.
        let pool = grammers_client::SenderPool::new(
            Arc::new(grammers_session::storages::MemorySession::default()),
            1,
        );
        Self {
            label: label.to_owned(),
            user_id,
            session: pool.handle.session.clone(),
            client: Client::new(pool.handle),
        }
    }
}
pub struct Output {
    pub data: Value,
    pub meta: Value,
    pub images: Vec<Vec<u8>>,
}

impl Output {
    pub fn new(data: Value) -> Self {
        Self {
            data,
            meta: json!({}),
            images: Vec::new(),
        }
    }
    pub fn with_meta(mut self, meta: Value) -> Self {
        self.meta = meta;
        self
    }
    pub fn envelope(&self) -> Value {
        json!({"ok":true,"data":self.data,"meta":self.meta})
    }
}

pub fn failure(err: &anyhow::Error) -> Value {
    let msg = err.to_string();
    let (code, message) = msg
        .split_once(':')
        .filter(|(k, _)| {
            !k.is_empty()
                && k.bytes()
                    .all(|c| c == b'_' || c.is_ascii_uppercase() || c.is_ascii_digit())
        })
        .unwrap_or(("REQUEST_FAILED", &msg));
    let mut detail = json!({"code":code,"message":message.trim()});
    if let Some(InvocationError::Rpc(rpc)) = err.downcast_ref::<InvocationError>() {
        detail = json!({"code":rpc.name,"message":format!("Telegram RPC {}",rpc.code)});
        if rpc.code == 420 {
            detail["retry_after_sec"] = json!(rpc.value);
        }
    } else if let Some(wait) = err.downcast_ref::<rate::Limited>() {
        detail["retry_after_sec"] = json!(wait.seconds);
    }
    if let Some(extra) = err.downcast_ref::<actions::Detail>() {
        detail["detail"] = extra.0.clone();
    }
    json!({"ok":false,"error":detail,"meta":{}})
}

#[derive(Clone)]
pub struct App {
    pub config: Arc<Config>,
    pub mirror: mirror::Mirror,
    pub events: events::Events,
    accounts: Arc<runtime::Pool>,
    pub http: reqwest::Client,
    pub decoder: Arc<Semaphore>,
    video: Arc<media::VideoCache>,
    uploads: Arc<compose::Uploads>,
    dialog_cursors: Arc<dialogs::Cursors>,
    pub(crate) stop: tokio_util::sync::CancellationToken,
    inbox: Arc<tokio::sync::watch::Sender<u64>>,
    limits: Arc<rate::Limits>,
    tasks: Option<Arc<Mutex<JoinSet<()>>>>,
    versions: Arc<updates::Versions>,
    pages: Arc<Mutex<BTreeMap<String, Page>>>,
}

struct Page {
    created: Instant,
    scope: Value,
    positions: BTreeMap<String, Value>,
}

impl App {
    pub fn enabled(&self, name: &str) -> bool {
        self.config.tools.contains(name)
    }

    pub fn charge(&self, label: &str, category: &str, peer: Option<i64>) -> Result<()> {
        self.limits.charge(label, category, peer)
    }

    async fn health(&self, check: bool) -> Output {
        let cfg = &self.config;
        let accounts = self.accounts.status(&cfg.labels);
        let connected = accounts.iter().any(|a| a["ready"] == true);
        Output::new(json!({
            "name":"tdotme","version":env!("CARGO_PKG_VERSION"),"accounts":accounts,
            "default_account":cfg.default_account,"tools":cfg.tools,"prefix":cfg.prefix,
            "restricted":cfg.restricted(),"allow_download":cfg.allow_download,"allow_upload":cfg.allow_upload,
            "boot_id":self.events.boot_id(),"last_seq":self.events.last_seq(),
            "syncer":{"auto_stt":speech::health(&self.events)},
            "video_cache":self.video.stats(),
            "rate_limits":self.limits.snapshot(),"updates":self.versions.status(self,check).await,
            "sync_enabled":cfg.flag("TG_MIRROR_SYNC_ENABLED",true) && connected,
            "retention_days":cfg.number("TG_MIRROR_RETENTION_DAYS",90)
        }))
    }

    pub async fn resource(&self, uri: &str) -> Result<String> {
        let value = match uri {
            "telegram://health" => self.health(false).await.data,
            "telegram://changelog" => return Ok(updates::CHANGELOG.to_owned()),
            "telegram://schema" if self.enabled("sql") => self.mirror.schema()?,
            "telegram://inbox" if self.enabled("sql") => self.mirror.inbox()?,
            _ => bail!("RESOURCE_NOT_FOUND: unavailable resource"),
        };
        Ok(value.to_string())
    }

    pub async fn call(&self, tool: &str, args: Value) -> Result<Output> {
        ensure!(self.enabled(tool), "TOOL_DISABLED: tool is not exposed");
        catalog::validate(tool, &args)?;
        let timer = Instant::now();
        let seconds = self.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64;
        // Batch steps re-enter this boundary. Box the dispatcher before
        // wrapping it so the largest handler doesn't grow every stack frame.
        let request = Box::pin(self.dispatch(tool, args));
        let mut result =
            audit::with_deadline(Duration::from_secs(seconds), self.audited(request)).await?;
        result.meta["elapsed_ms"] = json!(timer.elapsed().as_millis());
        Ok(result)
    }

    async fn dispatch(&self, tool: &str, args: Value) -> Result<Output> {
        match tool {
            "health" => Ok(self.health(args["check_updates"] == true).await),
            "sql" => {
                let db = self.mirror.clone();
                let cfg = self.config.clone();
                tokio::task::spawn_blocking(move || db.query(&args, &cfg)).await?
            }
            "batch" => batch::run(self, &args).await,
            "wait" => events::wait(self, &args).await,
            "watch" => watch::run(self, &args).await,
            _ => {
                let label = args["account"]
                    .as_str()
                    .unwrap_or(&self.config.default_account);
                let request = async {
                    if tool == "messages"
                        && (!args["chats"].is_null() || !args["after_map"].is_null())
                    {
                        ensure!(
                            label != "all",
                            "INVALID_ARGUMENT: choose an account for each chat in a multi-chat read"
                        );
                        return history::multi(self, label, &args).await;
                    }
                    if label == "all" {
                        self.all(tool, &args).await
                    } else {
                        self.one(tool, &args, label, 0).await
                    }
                };
                if tool == "messages" {
                    speech::read_scope(request).await
                } else {
                    request.await
                }
            }
        }
    }

    async fn one(&self, tool: &str, args: &Value, label: &str, replayed: usize) -> Result<Output> {
        if tool == "people" && args["action"] == "aliases" {
            ensure!(
                self.config.labels.iter().any(|l| l == label),
                "UNKNOWN_ACCOUNT: use a label from health"
            );
            let mut result = dialogs::aliases(self, label, args)?;
            result.meta["account"] = json!(label);
            return Ok(result);
        }
        let account = self.account(label)?;
        let ac = &account;
        let category = match tool {
            "chats" if args["chat"].is_null() => Some("dialogs"),
            "people" => Some("default"),
            "media" => Some("media"),
            "search"
                if matches!(
                    args["scope"].as_str(),
                    Some("public_posts" | "public_chats")
                ) =>
            {
                Some("public_search")
            }
            "search" => Some("search"),
            _ => None,
        };
        if let Some(category) = category {
            self.charge(label, category, args["chat"].as_i64())?;
        }
        let result = match tool {
            "chats" => dialogs::chats(self, ac, args, replayed).await,
            "people" => dialogs::people(self, ac, args).await,
            "search" => dialogs::search(self, ac, args, replayed).await,
            "messages" => history::run(self, ac, args).await,
            "media" => media::run(self, ac, args).await,
            "draft" => compose::draft(self, ac, args).await,
            "send" => compose::send(self, ac, args).await,
            "forward" => actions::forward(self, ac, args).await,
            "message_action" => actions::message_action(self, ac, args).await,
            "triage" => actions::triage(self, ac, args).await,
            _ => bail!("TOOL_DISABLED: unknown tool"),
        };
        if let Err(e) = &result {
            self.rpc_error(ac, e);
        }
        let mut output = result?;
        output.meta["account"] = json!(label);
        Ok(output)
    }
}
