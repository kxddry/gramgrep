//! Per-account ownership. Each successful connection has exactly one listener.
use std::{
    collections::BTreeMap,
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures::{FutureExt, StreamExt, stream};
use grammers_client::{InvocationError, peer::User, tl};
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

type Session = (Account, session::Updates, User, JoinSet<()>);
type Connected = (Account, session::Updates, CancellationToken);
const DRAIN: Duration = Duration::from_secs(5);

struct Active {
    account: Account,
    stop: CancellationToken,
    runner: JoinSet<()>,
}

impl Drop for Active {
    fn drop(&mut self) {
        // The SDK handles disconnect asynchronously. Dropping the JoinSet
        // also aborts a sender blocked on a connection or holding a file lock.
        self.stop.cancel();
        self.account.client.disconnect();
    }
}

#[derive(Default)]
pub(super) struct Pool(Mutex<BTreeMap<String, Result<Active, String>>>);

impl Pool {
    fn set(&self, label: String, state: Result<Active, String>) {
        // Release the pool lock before dropping the previous sender.
        let _previous = self.0.lock().unwrap().insert(label, state);
    }

    // Both an RPC and the listener can finish after a replacement was installed.
    fn retire(&self, account: &Account, reason: &str) -> Option<Active> {
        let mut pool = self.0.lock().unwrap();
        let state = pool.get_mut(&account.label)?;
        let current = state.as_ref().ok()?;
        if !Arc::ptr_eq(&current.account.session, &account.session) {
            return None;
        }
        std::mem::replace(state, Err(reason.into())).ok()
    }

    pub(crate) fn rpc_error(
        &self,
        limits: &crate::rate::Limits,
        account: &Account,
        error: &anyhow::Error,
    ) {
        limits.observe(&account.label, error);
        if let Some(InvocationError::Rpc(rpc)) = error.downcast_ref::<InvocationError>()
            && rpc.code == 401
        {
            self.retire(account, "AUTH_REQUIRED: Telegram authorization expired");
        }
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
pub(crate) fn transient(error: &anyhow::Error) -> bool {
    fn busy(error: &std::io::Error) -> bool {
        matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )
    }

    if let Some(err) = error.downcast_ref::<InvocationError>() {
        return match err {
            InvocationError::Rpc(rpc) => rpc.code >= 500 || rpc.code == 420,
            InvocationError::Io(_)
            | InvocationError::Dropped(_)
            | InvocationError::Transport(_)
            | InvocationError::Deserialize(_) => true,
            InvocationError::Session(err) => err.downcast_ref().is_some_and(busy),
            InvocationError::InvalidDc | InvocationError::Authentication(_) => false,
        };
    }
    error.is::<tokio::time::error::Elapsed>()
        || matches!(
            error.downcast_ref::<fs::TryLockError>(),
            Some(fs::TryLockError::WouldBlock)
        )
        || error.downcast_ref().is_some_and(busy)
}

impl App {
    pub(crate) fn rpc_error(&self, account: &Account, error: &anyhow::Error) {
        if !error.is::<crate::compose::ObservedUploadRpc>() {
            self.accounts.rpc_error(&self.limits, account, error);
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
        if cfg.speech_provider() == "local" {
            #[cfg(not(feature = "local-asr"))]
            anyhow::bail!(crate::LOCAL_ASR_UNAVAILABLE);
            #[cfg(feature = "local-asr")]
            crate::models::selected(&cfg)?;
        }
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
            #[cfg(test)]
            history_page: None,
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
            .map(|label| async {
                let result = app
                    .connect(label, session::connect(&app.config, label))
                    .await;
                (label.clone(), result)
            })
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
            tasks.spawn(app.clone().supervise(label, result, session::connect));
        }
        app.tasks = Some(Arc::new(Mutex::new(tasks)));
        Ok(app)
    }

    async fn connect(
        &self,
        label: &str,
        session: impl Future<Output = Result<Session>>,
    ) -> Result<Connected> {
        let deadline =
            Duration::from_secs(self.config.number("TELEGRAM_DIRECT_CONNECT_TIMEOUT", 20) as u64);
        let result = timeout(deadline, async {
            let (account, updates, user, runner) = session.await?;
            let active = Active {
                account,
                stop: self.stop.child_token(),
                runner,
            };
            self.config.resolve_rules(&active.account).await?;
            let premium = matches!(&user.raw, tl::enums::User::User(me) if me.premium);
            self.mirror.bind(
                label,
                active.account.user_id,
                user.username(),
                &record::name(&user.full_name()),
                premium,
            )?;
            Ok((active, updates))
        })
        .await
        .context("connection timed out")
        .and_then(|r| r);
        match result {
            Ok((active, updates)) => {
                let connected = (active.account.clone(), updates, active.stop.clone());
                self.accounts.set(label.into(), Ok(active));
                Ok(connected)
            }
            Err(error) => {
                self.limits.observe(label, &error);
                self.accounts.set(label.into(), Err(error.to_string()));
                Err(error)
            }
        }
    }

    async fn supervise(
        self,
        label: String,
        mut connection: Result<Connected>,
        mut reconnect: impl AsyncFnMut(&Config, &str) -> Result<Session>,
    ) {
        let interval = Duration::from_secs(
            self.config.number("TELEGRAM_CONNECTION_CHECK_INTERVAL", 60) as u64,
        );
        loop {
            match connection {
                Ok((ac, updates, stop)) => {
                    let worker = Self {
                        stop,
                        ..self.clone()
                    };
                    let listener = sync::listen(worker.clone(), ac.clone(), updates);
                    tokio::pin!(listener);
                    tokio::select! {
                        biased;
                        _ = &mut listener => {},
                        _ = sync::refresh(worker, ac.clone()) => listener.await,
                    }
                    let Some(mut active) =
                        self.accounts.retire(&ac, "Telegram update stream closed")
                    else {
                        return;
                    };
                    active.runner.shutdown().await;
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
            let attempt = self.connect(&label, reconnect(&self.config, &label));
            let Some(result) = self.stop.run_until_cancelled(attempt).await else {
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
        let accounts = std::mem::take(&mut *self.accounts.0.lock().unwrap());
        for mut active in accounts.into_values().flatten() {
            active.runner.shutdown().await;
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
            .map(|active| active.account.clone())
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
mod tests;
