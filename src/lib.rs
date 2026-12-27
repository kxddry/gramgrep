#![forbid(unsafe_code)]
#![recursion_limit = "512"]

mod accounts;
mod actions;
mod audit;
mod batch;
mod catalog;
mod compose;
mod config;
mod dialogs;
pub mod events;
mod history;
mod media;
pub mod mirror;
mod preview;
mod rate;
mod record;
pub mod session;
mod speech;
mod sync;
mod transfer;
pub mod transport;
pub mod updates;
mod watch;

use anyhow::{Context, Result, bail, ensure};
pub use config::Config;
use futures::{StreamExt, future::BoxFuture, stream};
use grammers_client::{Client, InvocationError};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, task::JoinSet, time::timeout};

#[derive(Clone)]
pub struct Account {
    pub label: String,
    pub client: Client,
    pub user_id: i64,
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
    pub accounts: Arc<BTreeMap<String, Account>>,
    pub http: reqwest::Client,
    pub decoder: Arc<Semaphore>,
    errors: Arc<BTreeMap<String, String>>,
    limits: Arc<rate::Limits>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    versions: Arc<updates::Versions>,
    pages: Arc<Mutex<BTreeMap<String, Page>>>,
}

struct Page {
    created: Instant,
    scope: Value,
    positions: BTreeMap<String, Value>,
}

impl App {
    pub async fn start(mut cfg: Config, offline: bool) -> Result<Self> {
        let mut dir = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.recursive(true).create(&cfg.data_dir)?;
        ensure!(
            !cfg.data_dir.is_symlink(),
            "data directory must not be a symlink"
        );
        if cfg.get("TG_AUDIT_LOG_PATH").is_some() {
            audit::open(&cfg)?;
        }
        let mirror = mirror::Mirror::open(&cfg.data_dir)?;
        let mut accounts = BTreeMap::new();
        let mut errors = BTreeMap::new();
        let mut streams = Vec::new();
        if !offline {
            let deadline =
                Duration::from_secs(cfg.number("TELEGRAM_DIRECT_CONNECT_TIMEOUT", 20) as u64);
            let connections = stream::iter(cfg.labels.iter())
                .map(|label| async {
                    let result = timeout(deadline, session::connect(&cfg, label))
                        .await
                        .context("connection timed out")
                        .and_then(|result| result);
                    (label.clone(), result)
                })
                .buffer_unordered(4)
                .collect::<Vec<_>>()
                .await;
            for (label, result) in connections {
                match result {
                    Ok((account, updates, user)) => {
                        let premium = matches!(&user.raw,grammers_client::tl::enums::User::User(me) if me.premium);
                        mirror.bind(
                            &label,
                            account.user_id,
                            user.username(),
                            &record::name(&user.full_name()),
                            premium,
                        )?;
                        streams.push((account.clone(), updates));
                        accounts.insert(label, account);
                    }
                    Err(e) => {
                        errors.insert(label, e.to_string());
                    }
                }
            }
            if let Some(account) = accounts.values().next() {
                timeout(deadline, cfg.resolve_rules(account))
                    .await
                    .context("allowlist resolution timed out")??;
            }
        }
        let app = Self {
            config: Arc::new(cfg),
            accounts: Arc::new(accounts),
            errors: Arc::new(errors),
            mirror,
            events: events::Events::new(),
            limits: Arc::default(),
            tasks: Arc::default(),
            pages: Arc::default(),
            versions: Arc::default(),
            decoder: Arc::new(Semaphore::new(1)),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(90))
                .build()?,
        };
        if !offline {
            let mut tasks = app.tasks.lock().unwrap();
            if app.enabled("watch") {
                tasks.spawn(watch::dispatch(app.clone()));
            }
            if app.config.get("TG_MIRROR_AUTO_STT").is_some() {
                tasks.spawn(speech::worker(app.clone()));
            }
            if app.config.get("TG_UPDATE_CHECK") == Some("daily") {
                tasks.spawn(updates::daily(app.clone()));
            }
            for (account, updates) in streams {
                tasks.spawn(sync::listen(app.clone(), account, updates));
            }
            if app.config.flag("TG_MIRROR_SYNC_ENABLED", true) && !app.accounts.is_empty() {
                tasks.spawn(sync::refresh(app.clone()));
            }
        }
        Ok(app)
    }

    pub async fn shutdown(&self) {
        let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        tasks.shutdown().await;
    }

    pub fn account(&self, label: &str) -> Result<&Account> {
        self.accounts.get(label).with_context(|| {
            if self.config.labels.iter().any(|s| s == label) {
                format!(
                    "ACCOUNT_OFFLINE: {label} is unavailable. Check health or run gramforge auth."
                )
            } else {
                "UNKNOWN_ACCOUNT: use a label from health".to_string()
            }
        })
    }

    pub fn enabled(&self, name: &str) -> bool {
        self.config.tools.contains(name)
    }

    pub fn charge(&self, label: &str, category: &str, peer: Option<i64>) -> Result<()> {
        self.limits.charge(label, category, peer)
    }

    async fn health(&self, check: bool) -> Output {
        let cfg = &self.config;
        let accounts:Vec<_>=cfg.labels.iter().map(|label|json!({
            "label":label,"ready":self.accounts.contains_key(label),"error":self.errors.get(label)
        })).collect();
        Output::new(json!({
            "name":"gramforge","version":env!("CARGO_PKG_VERSION"),"accounts":accounts,
            "default_account":cfg.default_account,"tools":cfg.tools,"prefix":cfg.prefix,
            "restricted":cfg.restricted(),"allow_download":cfg.allow_download,"allow_upload":cfg.allow_upload,
            "boot_id":self.events.boot_id(),"last_seq":self.events.last_seq(),
            "syncer":{"auto_stt":speech::health()},
            "video_cache":media::video_cache(),
            "rate_limits":self.limits.snapshot(),"updates":self.versions.status(self,check).await,
            "sync_enabled":cfg.flag("TG_MIRROR_SYNC_ENABLED",true) && !self.accounts.is_empty(),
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

    pub fn call<'a>(&'a self, tool: &'a str, args: Value) -> BoxFuture<'a, Result<Output>> {
        Box::pin(async move {
            ensure!(self.enabled(tool), "TOOL_DISABLED: tool is not exposed");
            catalog::validate(tool, &args)?;
            let timer = Instant::now();
            let seconds = self.config.number("TELEGRAM_TOOL_TIMEOUT_SECONDS", 55) as u64;
            let delivery = matches!(tool, "forward" | "send")
                || (tool == "message_action" && args["action"] == "forward");
            let mut result = timeout(
                Duration::from_secs(seconds),
                self.audited(self.dispatch(tool, args)),
            )
            .await
            .with_context(|| {
                if delivery {
                    "SEND_UNCONFIRMED: delivery timed out, check Telegram before retrying"
                } else if catalog::WRITE.contains(&tool) {
                    "TIMEOUT: operation may have completed, inspect current state before retrying"
                } else {
                    "TIMEOUT: request deadline exceeded"
                }
            })??;
            result.meta["elapsed_ms"] = json!(timer.elapsed().as_millis());
            Ok(result)
        })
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
                if label == "all" {
                    return self.all(tool, &args).await;
                }
                self.one(tool, &args, label).await
            }
        }
    }

    async fn one(&self, tool: &str, args: &Value, label: &str) -> Result<Output> {
        let ac = self.account(label)?;
        let category = match tool {
            "chats" | "people" => Some("dialogs"),
            "messages" => Some("history"),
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
            "chats" => dialogs::chats(self, ac, args).await,
            "people" => dialogs::people(self, ac, args).await,
            "search" => dialogs::search(self, ac, args).await,
            "messages" => speech::read_scope(history::run(self, ac, args)).await,
            "media" => media::run(self, ac, args).await,
            "draft" => compose::draft(self, ac, args).await,
            "send" => compose::send(self, ac, args).await,
            "forward" => actions::forward(self, ac, args).await,
            "message_action" => actions::message_action(self, ac, args).await,
            "triage" => actions::triage(self, ac, args).await,
            _ => bail!("TOOL_DISABLED: unknown tool"),
        };
        if let Err(e) = &result {
            self.limits.observe(label, e);
        }
        let mut output = result?;
        output.meta["account"] = json!(label);
        Ok(output)
    }
}
