//! Per-account ownership. Each successful connection has exactly one listener.
use std::{
    collections::BTreeMap,
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures::{FutureExt, StreamExt, stream};
use grammers_client::{InvocationError, tl};
use serde_json::{Value, json};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::{
    Account, App, Config, audit, events::Events, mirror::Mirror, record, session, speech, sync,
    updates,
};

type Connected = (Account, session::Updates);
const DRAIN: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Pool(Mutex<BTreeMap<String, Result<Account, String>>>);

impl Pool {
    fn offline(&self, label: &str, error: String) {
        self.0.lock().unwrap().insert(label.into(), Err(error));
    }
    fn connected(&self, ac: &Account) {
        self.0
            .lock()
            .unwrap()
            .insert(ac.label.clone(), Ok(ac.clone()));
    }
    pub(super) fn status(&self, labels: &[String]) -> Vec<Value> {
        let pool = self.0.lock().unwrap();
        labels
            .iter()
            .map(|label| {
                let state = pool.get(label);
                json!({
                    "label": label,
                    "ready": state.is_some_and(Result::is_ok),
                    "error": state.and_then(|s|s.as_ref().err())
                })
            })
            .collect()
    }
}

// Authentication and identity failures require operator action. Only a transport
// failure, busy local session or a server-side error can recover unattended.
fn transient(error: &anyhow::Error) -> bool {
    if let Some(err) = error.downcast_ref::<InvocationError>() {
        return match err {
            InvocationError::Rpc(rpc) => rpc.code >= 500 || rpc.code == 420,
            _ => true,
        };
    }
    error.is::<tokio::time::error::Elapsed>()
        || error.is::<std::fs::TryLockError>()
        || error.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        })
}

impl App {
    pub(crate) fn rpc_error(&self, account: &Account, error: &anyhow::Error) {
        self.limits.observe(&account.label, error);
        if !matches!(error.downcast_ref::<InvocationError>(),Some(InvocationError::Rpc(rpc)) if rpc.code==401)
        {
            return;
        }
        let mut pool = self.accounts.0.lock().unwrap();
        // A late error from a previous connection must not retire its replacement.
        if let Some(state @ Ok(_)) = pool.get_mut(&account.label)
            && state
                .as_ref()
                .is_ok_and(|active| Arc::ptr_eq(&active.session, &account.session))
        {
            *state = Err("AUTH_REQUIRED: Telegram authorization expired".into());
            account.client.disconnect();
        }
    }

    pub async fn start(cfg: Config, offline: bool) -> Result<Self> {
        Self::open(cfg, offline, !offline).await
    }

    /// Check real account identities without starting backfill, webhooks or STT.
    pub async fn probe(cfg: Config) -> Result<Self> {
        Self::open(cfg, false, false).await
    }

    async fn open(cfg: Config, offline: bool, workers: bool) -> Result<Self> {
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
        let mirror = Mirror::open(&cfg.data_dir)?;
        let mut app = Self {
            config: Arc::new(cfg),
            accounts: Arc::default(),
            mirror,
            events: Events::new(),
            limits: Arc::default(),
            tasks: None,
            stop: CancellationToken::new(),
            inbox: watch::Sender::new(0).into(),
            pages: Arc::default(),
            video: Arc::default(),
            uploads: Arc::default(),
            dialog_cursors: Arc::default(),
            versions: Arc::default(),
            decoder: Arc::new(tokio::sync::Semaphore::new(1)),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(90))
                .build()?,
        };
        if offline {
            return Ok(app);
        }
        let connections = stream::iter(app.config.labels.iter())
            .map(|label| async { (label.clone(), app.connect(label).await) })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;
        if !workers {
            return Ok(app);
        }
        // Attach event consumers before the first update. Worker clones cannot
        // own their own JoinSet, including when a client drops during startup.
        let mut tasks = JoinSet::new();
        if app.enabled("watch") {
            tasks.spawn(
                app.stop
                    .clone()
                    .run_until_cancelled_owned(crate::watch::dispatch(app.clone()))
                    .map(drop),
            );
        }
        if app.config.get("TG_MIRROR_AUTO_STT").is_some() {
            tasks.spawn(
                app.stop
                    .clone()
                    .run_until_cancelled_owned(speech::worker(app.clone()))
                    .map(drop),
            );
        }
        if app.config.get("TG_UPDATE_CHECK") == Some("daily") {
            tasks.spawn(
                app.stop
                    .clone()
                    .run_until_cancelled_owned(updates::daily(app.clone()))
                    .map(drop),
            );
        }
        for (label, result) in connections {
            tasks.spawn(app.clone().supervise(label, result));
        }
        app.tasks = Some(Arc::new(Mutex::new(tasks)));
        Ok(app)
    }

    async fn connect(&self, label: &str) -> Result<Connected> {
        let deadline =
            Duration::from_secs(self.config.number("TELEGRAM_DIRECT_CONNECT_TIMEOUT", 20) as u64);
        let result = timeout(deadline, async {
            let (ac, updates, user) = session::connect(&self.config, label).await?;
            self.config.resolve_rules(&ac).await?;
            let premium = matches!(&user.raw,tl::enums::User::User(me) if me.premium);
            self.mirror.bind(
                label,
                ac.user_id,
                user.username(),
                &record::name(&user.full_name()),
                premium,
            )?;
            Ok((ac, updates))
        })
        .await
        .context("connection timed out")
        .and_then(|r| r);
        match &result {
            Ok((ac, _)) => self.accounts.connected(ac),
            Err(error) => {
                self.limits.observe(label, error);
                self.accounts.offline(label, error.to_string());
            }
        }
        result
    }

    async fn supervise(self, label: String, mut connection: Result<Connected>) {
        let interval = Duration::from_secs(
            self.config.number("TELEGRAM_CONNECTION_CHECK_INTERVAL", 60) as u64,
        );
        loop {
            match connection {
                Ok((ac, updates)) => {
                    let listener = sync::listen(self.clone(), ac.clone(), updates);
                    tokio::pin!(listener);
                    tokio::select! {
                        _=&mut listener=>{},
                        _=sync::refresh(self.clone(),ac.clone())=>listener.await,
                    }
                    if self.account(&label).is_err() {
                        return;
                    }
                    self.accounts
                        .offline(&label, "Telegram update stream closed".into());
                    ac.client.disconnect();
                }
                Err(ref err) if !transient(err) => return,
                Err(_) => {}
            }
            loop {
                if self
                    .stop
                    .run_until_cancelled(sleep(interval))
                    .await
                    .is_none()
                {
                    return;
                }
                if !self.limits.cooling_down(&label) {
                    break;
                }
            }
            let Some(result) = self.stop.run_until_cancelled(self.connect(&label)).await else {
                return;
            };
            connection = result;
        }
    }

    pub async fn shutdown(&self) {
        self.stop.cancel();
        if let Some(tasks) = &self.tasks {
            let mut tasks = std::mem::take(&mut *tasks.lock().unwrap());
            if timeout(DRAIN, async {
                while let Some(joined) = tasks.join_next().await {
                    if joined.is_err() {
                        tracing::warn!("Background task ended unexpectedly");
                    }
                }
            })
            .await
            .is_err()
            {
                tracing::warn!("Background tasks exceeded the shutdown deadline");
                tasks.shutdown().await;
            }
        }
        for account in std::mem::take(&mut *self.accounts.0.lock().unwrap())
            .into_values()
            .flatten()
        {
            account.client.disconnect();
        }
    }

    pub fn account(&self, label: &str) -> Result<Account> {
        ensure!(
            self.config.labels.iter().any(|s| s == label),
            "UNKNOWN_ACCOUNT: use a label from health"
        );
        self.accounts
            .0
            .lock()
            .unwrap()
            .get(label)
            .and_then(|s| s.as_ref().ok())
            .cloned()
            .with_context(|| {
                format!("ACCOUNT_OFFLINE: {label} is unavailable. Check health or run tdotme auth.")
            })
    }

    pub(crate) fn inbox_updates(&self) -> watch::Receiver<u64> {
        self.inbox.subscribe()
    }
    pub(crate) fn inbox_changed(&self) {
        self.inbox.send_modify(|n| *n = n.wrapping_add(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_client::{Client, SenderPool, sender::UpdatesConfiguration};
    use grammers_session::storages::MemorySession;

    #[tokio::test]
    async fn revoked_session_cannot_stay_ready_or_disable_its_replacement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = App::start(
            Config::from_profile_str("", &dir.path().join("test.env"))?,
            true,
        )
        .await?;
        let first = Account::offline("default", 1);
        app.accounts.connected(&first);
        let revoked = anyhow::Error::new(InvocationError::Rpc(
            tl::types::RpcError {
                error_code: 401,
                error_message: "SESSION_REVOKED".into(),
            }
            .into(),
        ));
        app.rpc_error(&first, &revoked);
        assert!(app.account("default").is_err());
        assert_eq!(app.health(false).await.data["accounts"][0]["ready"], false);
        let second = Account::offline("default", 1);
        app.accounts.connected(&second);
        app.rpc_error(&first, &revoked);
        assert!(app.account("default").is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn closed_stream_clears_readiness_and_retries_without_replaying_calls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = Config::from_profile_str(
            "TG_MIRROR_SYNC_ENABLED=false\nTELEGRAM_CONNECTION_CHECK_INTERVAL=1",
            &dir.path().join("test.env"),
        )?;
        let app = App::start(cfg, true).await?;
        let SenderPool {
            runner,
            handle,
            updates,
        } = SenderPool::new(Arc::new(MemorySession::default()), 1);
        let updates = session::Updates::create(
            handle.thin.clone(),
            handle.session.clone(),
            updates,
            UpdatesConfiguration::default(),
        )
        .await
        .map_err(anyhow::Error::from_boxed)?;
        let account = Account {
            label: "default".into(),
            user_id: 1,
            session: handle.session.clone(),
            client: Client::new(handle),
        };
        app.accounts.connected(&account);
        assert!(app.account("default").is_ok());
        // Closing the actual SDK channel forces Dropped. Reconnection finds no
        // on-disk credentials in this isolated directory and must stop.
        drop(runner);
        timeout(
            Duration::from_secs(4),
            app.clone()
                .supervise("default".into(), Ok((account, updates))),
        )
        .await?;
        let before = app.health(false).await;
        assert_eq!(before.data["accounts"][0]["ready"], false);
        assert!(
            before.data["accounts"][0]["error"]
                .as_str()
                .unwrap()
                .contains("AUTH_REQUIRED")
        );
        assert!(app.account("default").is_err());
        app.accounts.connected(&Account::offline("default", 1));
        assert_eq!(app.health(false).await.data["accounts"][0]["ready"], true);
        app.shutdown().await;
        assert!(app.account("default").is_err());
        Ok(())
    }
}
