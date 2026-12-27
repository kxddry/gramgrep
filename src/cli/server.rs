use std::{
    fs::{File, TryLockError},
    io,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tdotme::{App, Config, transport};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::{Serve, Transport, profile};

const CHECK_INTERVAL: Duration = Duration::from_millis(200);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

// The HTTP server holds 'running' for its whole lifetime. The CLI holds 'request'
// during a stop. Process exit releases either lock, even after a crash. Neither
// side reads instructions or PIDs from disk, and stdio never participates.
struct Control {
    running: File,
    request: File,
}

fn acquire(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

impl Control {
    fn open(dir: &Path, create: bool) -> io::Result<Self> {
        if !dir.symlink_metadata()?.is_dir() {
            return Err(io::Error::other("expected a real data directory"));
        }
        let open = |name| profile::lock_file(&dir.join(name), create);
        Ok(Self {
            running: open(".tdotme-http.lock")?,
            request: open(".tdotme-stop.lock")?,
        })
    }

    fn register(dir: &Path) -> Result<Self> {
        profile::private_dir(dir)?;
        let control = Self::open(dir, true)?;
        ensure!(
            acquire(&control.running)?,
            "an HTTP server is already using this data directory"
        );
        ensure!(!control.requested()?, "HTTP shutdown is in progress");
        Ok(control)
    }

    fn requested(&self) -> io::Result<bool> {
        if !acquire(&self.request)? {
            return Ok(true);
        }
        self.request.unlock()?;
        Ok(false)
    }

    async fn wait(&self) -> io::Result<()> {
        loop {
            sleep(CHECK_INTERVAL).await;
            if self.requested()? {
                return Ok(());
            }
        }
    }

    async fn request_stop(&self) -> io::Result<bool> {
        while !acquire(&self.request)? {
            sleep(CHECK_INTERVAL).await;
        }
        if acquire(&self.running)? {
            return Ok(false);
        }
        while !acquire(&self.running)? {
            sleep(CHECK_INTERVAL).await;
        }
        Ok(true)
    }
}

pub(super) async fn stop(dir: &Path) -> Result<()> {
    let stopped = match Control::open(dir, false) {
        Ok(control) => timeout(STOP_TIMEOUT, control.request_stop())
            .await
            .context("timed out waiting for HTTP shutdown")??,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if stopped {
        println!("HTTP server stopped.");
    } else {
        println!("No tdotme HTTP server is running for this data directory.");
    }
    Ok(())
}

async fn shutdown_signal(control: Option<&Control>) -> io::Result<()> {
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        signal(SignalKind::terminate())?.recv().await;
        Ok(())
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending();
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        result = terminate => result,
        result = async {
            match control {
                Some(control) => control.wait().await,
                None => std::future::pending().await,
            }
        } => result,
    }
}

pub(super) async fn serve(cfg: Config, args: Serve) -> Result<()> {
    let (kind, host, port) = args.endpoint(&cfg)?;
    let (name, control) = match kind {
        Transport::Http => ("http", Some(Control::register(&cfg.data_dir)?)),
        Transport::Stdio => ("stdio", None),
    };
    let shutdown = shutdown_signal(control.as_ref());
    tokio::pin!(shutdown);
    let app = tokio::select! {
        result = App::start(cfg, args.offline) => result?,
        signal = &mut shutdown => return signal.map_err(Into::into),
    };
    let token = CancellationToken::new();
    let service = transport::serve(app.clone(), name, &host, port, token.clone());
    tokio::pin!(service);
    let result = tokio::select! {
        result = &mut service => result,
        signal = shutdown => {
            token.cancel();
            let result = timeout(DRAIN_TIMEOUT, service).await.context("MCP shutdown timed out");
            signal.map_err(anyhow::Error::from).and(result).flatten()
        }
    };
    app.shutdown().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[cfg(unix)]
    async fn stop_rejects_a_link_to_another_data_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        let control = Control::register(&real)?;
        std::os::unix::fs::symlink(&real, &link)?;
        assert!(timeout(Duration::from_secs(1), stop(&link)).await?.is_err());
        assert!(!control.requested()?);
        Ok(())
    }

    #[tokio::test]
    async fn stop_only_targets_the_registered_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        stop(other.path()).await?;
        assert!(other.path().read_dir()?.next().is_none());
        let control = Control::register(dir.path())?;
        assert!(Control::register(dir.path()).is_err());
        assert!(!control.requested()?);

        let client = Control::open(dir.path(), false)?;
        let (stopped, shutdown) = timeout(Duration::from_secs(4), async {
            tokio::join!(client.request_stop(), async move {
                let result = control.wait().await;
                drop(control);
                result
            })
        })
        .await?;
        shutdown?;
        assert!(stopped?);
        drop(client);

        assert!(!Control::open(dir.path(), false)?.request_stop().await?);
        let fresh = Control::register(dir.path())?;
        assert!(!fresh.requested()?);
        Ok(())
    }
}
