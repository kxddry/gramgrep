use std::{
    cell::RefCell,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use crate::{App, Config};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

tokio::task_local! {
    static DISPATCHES: RefCell<Vec<Value>>;
}

fn destination(cfg: &Config) -> Result<PathBuf> {
    let Some(custom) = cfg.get("TG_AUDIT_LOG_PATH") else {
        return Ok(cfg.data_dir.join("audit.jsonl"));
    };
    let path = Path::new(custom);
    let parent = path
        .parent()
        .context("missing audit directory")?
        .canonicalize()
        .context("AUDIT_FAILED: invalid directory")?;
    let name = path.file_name().context("missing audit filename")?;
    let resolved = parent.join(name);
    let state = cfg.data_dir.canonicalize()?;
    let profile = Path::new(cfg.get("TG_ENV_FILE").context("missing profile")?);
    let profile = if profile.try_exists()? {
        profile.canonicalize()?
    } else {
        profile
            .parent()
            .context("missing profile directory")?
            .canonicalize()?
            .join(profile.file_name().context("missing profile filename")?)
    };
    let filename = name.to_string_lossy().to_ascii_lowercase();
    ensure!(
        !resolved
            .to_string_lossy()
            .eq_ignore_ascii_case(&profile.to_string_lossy())
            && !parent.starts_with(state.join("sessions"))
            && !(parent == state
                && (filename.starts_with("mirror.sqlite3")
                    || filename.starts_with("watches.sqlite3")
                    || filename.starts_with(".gramforge"))),
        "AUDIT_FAILED: path overlaps application state"
    );
    Ok(resolved)
}

pub(crate) fn open(cfg: &Config) -> Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
        );
    }
    let path = destination(cfg)?;
    ensure!(!path.is_symlink(), "AUDIT_FAILED: invalid destination");
    let file = options
        .open(path)
        .context("AUDIT_FAILED: cannot open audit log")?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "AUDIT_FAILED: expected a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o077 == 0 && meta.nlink() == 1,
            "AUDIT_FAILED: unsafe audit log permissions"
        );
    }
    Ok(file)
}

fn append(cfg: &Config, event: &mut Value, ok: Option<bool>) -> Result<()> {
    event["at"] = json!(chrono::Utc::now());
    event["ok"] = json!(ok);
    let mut bytes = serde_json::to_vec(event)?;
    bytes.push(b'\n');
    let mut file = open(cfg)?;
    file.write_all(&bytes)
        .context("AUDIT_FAILED: cannot record operation")?;
    file.sync_data()
        .context("AUDIT_FAILED: cannot persist operation")
}

impl App {
    pub fn audit(&self, tool: &str, account: &str, chat_id: i64, action: &str) -> Result<()> {
        let mut event = json!({"id":Uuid::new_v4(),"tool":tool,"account":account,"chat_id":chat_id,"action":action});
        let webhook = tool == "watch" && !matches!(action, "create" | "delete");
        let outcome = webhook
            .then(|| action.ends_with("_ok"))
            .filter(|_| action.ends_with("_ok") || action.ends_with("_failed"));
        append(&self.config, &mut event, outcome)?;
        if !webhook {
            let _ = DISPATCHES.try_with(|list| list.borrow_mut().push(event));
        }
        Ok(())
    }

    /// The initial durable row survives cancellation. A second row describes the
    /// local result. A failed call does not prove that Telegram rolled it back.
    pub(crate) async fn audited<T>(&self, call: impl Future<Output = Result<T>>) -> Result<T> {
        DISPATCHES
            .scope(RefCell::default(), async {
                let result = call.await;
                for mut event in DISPATCHES.with(RefCell::take) {
                    if let Err(e) = append(&self.config, &mut event, Some(result.is_ok())) {
                        tracing::error!(error=%e,"Failed to append audit outcome");
                    }
                }
                result
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs};
    #[tokio::test]
    async fn dispatch_and_outcome_are_correlated_and_fail_closed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("test.env");
        let cfg = Config::from_values(
            BTreeMap::from([("TG_AUDIT_LOG_PATH".to_owned(), "actions.log".to_owned())]),
            &file,
        )?;
        let app = App::start(cfg, true).await?;
        app.audited(async { app.audit("triage", "work", 123, "mark_read") })
            .await?;
        let log = dir.path().join("actions.log");
        let records: Vec<Value> = fs::read_to_string(&log)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(records.len(), 2);
        assert!(records[0]["ok"].is_null());
        assert_eq!(records[1]["ok"], true);
        assert_eq!(records[0]["id"], records[1]["id"]);
        fs::remove_file(&log)?;
        fs::create_dir(&log)?;
        let mut dispatched = false;
        let result = app
            .audited(async {
                app.audit("send", "work", 123, "send_message")?;
                dispatched = true;
                Ok(())
            })
            .await;
        assert!(result.is_err() && !dispatched);
        Ok(())
    }
    #[tokio::test]
    async fn audit_cannot_alias_private_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("test.env");
        for name in [
            "test.env",
            "data/mirror.sqlite3",
            "data/watches.sqlite3-wal",
            "missing/log",
        ] {
            let cfg = Config::from_values(
                BTreeMap::from([("TG_AUDIT_LOG_PATH".into(), name.into())]),
                &file,
            )?;
            assert!(App::start(cfg, true).await.is_err());
        }
        Ok(())
    }
}
