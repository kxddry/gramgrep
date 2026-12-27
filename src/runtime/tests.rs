use super::*;
use futures::{future::ready, poll};
use grammers_client::{
    Client, SenderPool,
    sender::{SenderPoolRunner, UpdatesConfiguration},
};
use grammers_session::storages::MemorySession;
use tokio::sync::oneshot;

const LABEL: &str = "default";

impl App {
    pub(crate) fn install_offline(&self, account: Account) {
        let active = Active {
            account,
            stop: self.stop.child_token(),
            runner: JoinSet::new(),
        };
        self.accounts.set(active.account.label.clone(), Ok(active));
    }
}

async fn offline(settings: &str) -> Result<(tempfile::TempDir, App)> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str(
        &format!(
            "TG_MIRROR_SYNC_ENABLED=false\nTELEGRAM_CONNECTION_CHECK_INTERVAL=1\n\
             TELEGRAM_DIRECT_CONNECT_TIMEOUT=1\n{settings}"
        ),
        &dir.path().join("test.env"),
    )?;
    Ok((dir, App::start(cfg, true).await?))
}

// Keep the runner unpolled. Dropping it closes the SDK channels without
// opening a socket. Keeping it alive lets us distinguish cancellation from EOF.
async fn memory() -> Result<(Session, SenderPoolRunner)> {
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
        label: LABEL.into(),
        user_id: 1,
        session: handle.session.clone(),
        client: Client::new(handle),
    };
    let user = User::from_raw(
        &account.client,
        tl::types::UserEmpty {
            id: account.user_id,
        }
        .into(),
    );
    Ok(((account, updates, user, JoinSet::new()), runner))
}

// Model a blocked SDK sender that cannot process a graceful disconnect.
async fn stalled() -> Result<(Session, oneshot::Sender<()>)> {
    let (mut session, runner) = memory().await?;
    let (tx, rx) = oneshot::channel();
    session.3.spawn(async move {
        let _ = rx.await;
        drop(runner);
    });
    Ok((session, tx))
}

fn rpc(error_code: i32, name: &str) -> anyhow::Error {
    InvocationError::Rpc(
        tl::types::RpcError {
            error_code,
            error_message: name.into(),
        }
        .into(),
    )
    .into()
}

#[tokio::test]
async fn revoked_session_cannot_stay_ready_or_disable_its_replacement() -> Result<()> {
    let (_dir, app) = offline("").await?;
    let (session, _runner) = memory().await?;
    let first = session.0.clone();
    let connection = app.connect(LABEL, ready(Ok(session))).await?;
    let worker = app
        .clone()
        .supervise(LABEL.into(), Ok(connection), session::connect);
    tokio::pin!(worker);
    assert!(poll!(&mut worker).is_pending());

    let revoked = rpc(401, "SESSION_REVOKED").context("late RPC");
    app.rpc_error(&first, &revoked);
    assert!(app.account(LABEL).is_err());
    assert_eq!(app.health(false).await.data["accounts"][0]["ready"], false);
    // The SDK updates channel is still open. No listener or retry should remain.
    assert!(poll!(&mut worker).is_ready());
    assert!(!app.stop.is_cancelled());
    let (session, _replacement) = memory().await?;
    let (second, _, _) = app.connect(LABEL, ready(Ok(session))).await?;
    app.rpc_error(&first, &revoked);
    // Resuming an upload can surface a previously observed error to a call
    // that was dispatched against the replacement.
    app.rpc_error(&second, &revoked.context(crate::compose::ObservedUploadRpc));
    assert!(Arc::ptr_eq(&app.account(LABEL)?.session, &second.session));
    Ok(())
}

#[tokio::test]
async fn old_listener_cannot_retire_a_new_connection() -> Result<()> {
    let (_dir, app) = offline("").await?;
    let (session, runner) = memory().await?;
    let first = app.connect(LABEL, ready(Ok(session))).await?;
    let worker = app
        .clone()
        .supervise(LABEL.into(), Ok(first), session::connect);
    tokio::pin!(worker);
    assert!(poll!(&mut worker).is_pending());
    let (session, _replacement) = memory().await?;
    let (second, _, _) = app.connect(LABEL, ready(Ok(session))).await?;
    drop(runner);
    assert!(poll!(&mut worker).is_ready());
    assert!(Arc::ptr_eq(&app.account(LABEL)?.session, &second.session));
    Ok(())
}

#[tokio::test]
async fn closed_stream_clears_readiness_and_retries_without_replaying_calls() -> Result<()> {
    let (_dir, app) = offline("").await?;
    let (session, runner) = memory().await?;
    let connection = app.connect(LABEL, ready(Ok(session))).await?;
    assert!(app.account(LABEL).is_ok());
    drop(runner);
    let worker = app
        .clone()
        .supervise(LABEL.into(), Ok(connection), session::connect);
    tokio::pin!(worker);
    assert!(poll!(&mut worker).is_pending());
    assert!(app.account(LABEL).is_err());
    // The real reconnect path finds no credentials in the isolated directory.
    timeout(DRAIN, worker).await?;
    let before = app.health(false).await;
    assert_eq!(before.data["accounts"][0]["ready"], false);
    assert!(
        before.data["accounts"][0]["error"]
            .as_str()
            .unwrap()
            .contains("AUTH_REQUIRED")
    );
    assert!(app.account(LABEL).is_err());

    let (session, _runner) = memory().await?;
    app.connect(LABEL, ready(Ok(session))).await?;
    assert_eq!(app.health(false).await.data["accounts"][0]["ready"], true);
    app.shutdown().await;
    assert!(app.account(LABEL).is_err());
    Ok(())
}

#[tokio::test]
async fn failed_initial_transport_recovers_and_listens_to_the_replacement() -> Result<()> {
    let (_dir, app) = offline("").await?;
    let first = Account::offline(LABEL, 1);
    let err = first.client.is_authorized().await.unwrap_err();
    assert!(matches!(err, InvocationError::Dropped(_)));
    let initial = app.connect(LABEL, ready(Err(err.into()))).await;
    assert!(app.account(LABEL).is_err());
    let (session, runner) = memory().await?;
    let replacement = Arc::downgrade(&session.0.session);
    let (tx, rx) = oneshot::channel();
    let mut next = Some((session, tx));
    let worker = app
        .clone()
        .supervise(LABEL.into(), initial, async move |_, _| {
            let (session, tx) = next.take().expect("only one retry");
            tx.send(()).unwrap();
            Ok(session)
        });
    tokio::pin!(worker);
    tokio::select! {
        _ = &mut worker => panic!("worker ended before reconnect"),
        result = timeout(DRAIN, rx) => result??,
    }
    app.rpc_error(&first, &rpc(401, "SESSION_REVOKED"));
    assert!(Arc::ptr_eq(
        &app.account(LABEL)?.session,
        &replacement.upgrade().unwrap()
    ));
    assert_eq!(
        app.health(false).await.data["accounts"][0]["error"],
        Value::Null
    );

    drop(runner);
    assert!(poll!(&mut worker).is_pending());
    assert!(app.account(LABEL).is_err());
    assert!(replacement.upgrade().is_none());
    app.stop.cancel();
    assert!(poll!(&mut worker).is_ready());
    Ok(())
}

#[tokio::test]
async fn timeout_releases_the_unpublished_session_and_allows_retry() -> Result<()> {
    let (_dir, app) = offline("TELEGRAM_ALLOWED_CHAT_IDS=@alice").await?;
    let (session, mut blocked) = stalled().await?;
    let pending = Arc::downgrade(&session.0.session);
    // Username resolution waits for the unpolled sender until the real deadline.
    let initial = app.connect(LABEL, ready(Ok(session))).await;
    timeout(DRAIN, blocked.closed()).await?;
    assert!(pending.upgrade().is_none());
    assert!(
        initial
            .as_ref()
            .is_err_and(|e| e.is::<tokio::time::error::Elapsed>())
    );
    assert!(app.account(LABEL).is_err());
    assert_eq!(
        app.health(false).await.data["accounts"][0]["error"],
        "connection timed out"
    );
    let worker = app
        .clone()
        .supervise(LABEL.into(), initial, session::connect);
    tokio::pin!(worker);
    assert!(poll!(&mut worker).is_pending());
    app.stop.cancel();
    assert!(poll!(&mut worker).is_ready());
    Ok(())
}

#[tokio::test]
async fn shutdown_cancels_an_in_flight_reconnect_and_joins_the_worker() -> Result<()> {
    let (_dir, mut app) = offline("").await?;
    let initial = Err(InvocationError::Io(std::io::ErrorKind::ConnectionReset.into()).into());
    let (session, mut blocked) = stalled().await?;
    let pending = Arc::downgrade(&session.0.session);
    let (tx, rx) = oneshot::channel();
    let mut next = Some((session, tx));
    let mut tasks = JoinSet::new();
    tasks.spawn(
        app.clone()
            .supervise(LABEL.into(), initial, async move |_, _| {
                let (session, tx) = next.take().unwrap();
                tx.send(()).unwrap();
                session.0.client.is_authorized().await?;
                Ok(session)
            }),
    );
    app.tasks = Some(Arc::new(Mutex::new(tasks)));
    timeout(DRAIN, rx).await??;
    timeout(DRAIN, app.shutdown()).await?;
    timeout(DRAIN, blocked.closed()).await?;
    assert!(pending.upgrade().is_none());
    assert!(app.account(LABEL).is_err());
    Ok(())
}

#[tokio::test]
async fn shutdown_joins_a_blocked_sender_even_with_a_retained_client() -> Result<()> {
    let (_dir, mut app) = offline("").await?;
    let (session, blocked) = stalled().await?;
    let client = session.0.client.clone();
    let connection = app.connect(LABEL, ready(Ok(session))).await?;
    let mut tasks = JoinSet::new();
    tasks.spawn(
        app.clone()
            .supervise(LABEL.into(), Ok(connection), session::connect),
    );
    app.tasks = Some(Arc::new(Mutex::new(tasks)));
    timeout(DRAIN, app.shutdown()).await?;
    assert!(blocked.is_closed());
    assert!(matches!(
        client.is_authorized().await,
        Err(InvocationError::Dropped(_))
    ));
    assert!(app.account(LABEL).is_err());
    Ok(())
}

#[tokio::test]
async fn wrong_identity_disconnects_the_sender_and_never_retries() -> Result<()> {
    let (_dir, app) = offline("").await?;
    app.mirror.bind(LABEL, 2, None, "Original", false)?;
    let (session, runner) = memory().await?;
    let _retained_client = session.0.client.clone();
    let initial = app.connect(LABEL, ready(Ok(session))).await;
    assert!(
        initial
            .as_ref()
            .is_err_and(|e| e.to_string().contains("IDENTITY_MISMATCH"))
    );
    assert!(app.account(LABEL).is_err());
    // No RPC was queued. The runner must have received quit despite a live client.
    assert!(runner.run().now_or_never().is_some());
    assert!(
        app.supervise(LABEL.into(), initial, session::connect)
            .now_or_never()
            .is_some()
    );
    Ok(())
}

#[test]
fn retry_only_recoverable_failures() {
    assert!(transient(&rpc(500, "INTERNAL")));
    assert!(transient(&rpc(420, "FLOOD_WAIT_3")));
    assert!(transient(&fs::TryLockError::WouldBlock.into()));
    assert!(!transient(
        &fs::TryLockError::Error(std::io::ErrorKind::PermissionDenied.into()).into()
    ));
    assert!(!transient(&rpc(401, "AUTH_KEY_UNREGISTERED")));
    assert!(!transient(&InvocationError::InvalidDc.into()));
    assert!(transient(
        &InvocationError::Session(Box::new(std::io::Error::from(
            std::io::ErrorKind::WouldBlock
        )))
        .into()
    ));
    assert!(!transient(
        &InvocationError::Session(Box::new(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )))
        .into()
    ));
}
