use std::{
    fs::{File, TryLockError},
    io,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::json;
use tdotme::{App, Config};

use super::Serve;

#[derive(Serialize)]
struct Check {
    name: String,
    status: &'static str,
    summary: String,
}

impl Check {
    fn new(name: &str, result: Result<&str>) -> Self {
        let (status, summary) = match result {
            Ok(detail) => ("ok", detail.to_owned()),
            Err(err) => ("fail", err.to_string()),
        };
        Self {
            name: name.into(),
            status,
            summary,
        }
    }
}

fn session(cfg: &Config, label: &str) -> Result<&'static str> {
    cfg.api_id(label)?;
    let path = cfg.session_path(label);
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("missing session, run 'tdotme auth --account {label}'"))?;
    ensure!(
        meta.is_file() && meta.len() > 0,
        "expected a nonempty regular session file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.nlink() == 1 && meta.mode() & 0o077 == 0,
            "use a private session file with mode 0600"
        );
    }
    let file = File::open(path)?;
    match file.try_lock_shared() {
        Err(TryLockError::WouldBlock) => return Ok("session in use, contents not checked"),
        Err(TryLockError::Error(err)) => return Err(err.into()),
        Ok(()) => (),
    }
    tdotme::session::validate_file(&file)?;
    Ok("session key present")
}

fn database(file: &Path, table: &str) -> Result<&'static str> {
    let meta = match file.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok("not created yet"),
        result => result?,
    };
    ensure!(meta.is_file(), "expected a regular database");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(meta.nlink() == 1, "refusing a hard-linked database");
    }
    // macOS resolves /var through /private/var. Normalize the parent only,
    // retaining SQLite's no-follow check on the database itself.
    let file = file
        .parent()
        .context("missing database folder")?
        .canonicalize()?
        .join(file.file_name().context("missing database name")?);
    // Read the schema without opening the stores, which would run migrations.
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    if table == "messages" {
        tdotme::mirror::identity(&db)?;
    } else {
        // The watch store accepts only its own table. Check the columns
        // needed before the optional 'kinds' migration, without reading rows.
        db.prepare(
            "SELECT id, name, account, chat_id, topic_id, sender_id, direction, contains,
            settle_sec, one_shot, expires_at, webhook_url, hmac_secret, enabled, fired_count,
            last_fired_at, last_error, created_at FROM watches LIMIT 0",
        )
        .context("unrecognized watch schema")?;
    }
    let valid: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)
         AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE ?1='watches' AND type='table'
             AND name NOT GLOB 'sqlite_*' AND name<>?1)",
            [table],
            |row| row.get(0),
        )
        .context("could not read SQLite schema")?;
    ensure!(valid, "unexpected database schema");
    Ok("schema recognized")
}

fn local(cfg: &Config) -> Vec<Check> {
    let mut checks = vec![Check::new(
        "config",
        Serve::default().endpoint(cfg).map(|_| "valid"),
    )];
    if cfg.speech_provider() == "local" {
        #[cfg(feature = "local-asr")]
        let result = tdotme::models::verify(cfg);
        #[cfg(not(feature = "local-asr"))]
        let result = Err(anyhow::anyhow!(tdotme::LOCAL_ASR_UNAVAILABLE));
        checks.push(Check::new("local speech", result));
    }
    for label in &cfg.labels {
        checks.push(Check::new(label, session(cfg, label)));
    }
    for (file, table) in [
        ("mirror.sqlite3", "messages"),
        ("watches.sqlite3", "watches"),
    ] {
        checks.push(Check::new(file, database(&cfg.data_dir.join(file), table)));
    }
    checks
}

pub(super) fn check_profile(cfg: &Config) -> Result<()> {
    for check in local(cfg) {
        ensure!(check.status == "ok", "{}: {}", check.name, check.summary);
    }
    Ok(())
}

async fn live(cfg: Config) -> Result<&'static str> {
    let app = App::probe(cfg)
        .await
        .context("could not start tdotme for the live check")?;
    let result = app.call("health", json!({})).await;
    app.shutdown().await;
    let health = result.context("health check failed")?;
    let accounts = health.data["accounts"]
        .as_array()
        .context("missing account health")?;
    ensure!(
        !accounts.is_empty() && accounts.iter().all(|account| account["ready"] == true),
        "one or more accounts unavailable, stop other sessions and check 'tdotme auth'"
    );
    Ok("all accounts connected")
}

pub(super) async fn run(env: Option<&Path>, offline: bool, as_json: bool) -> Result<()> {
    let checks = match Config::load(env) {
        Err(err) => vec![Check::new("config", Err(err))],
        Ok(cfg) => {
            let mut checks = local(&cfg);
            if !offline && checks.iter().all(|check| check.status == "ok") {
                checks.push(Check::new("telegram", live(cfg).await));
            }
            checks
        }
    };
    let ok = checks.iter().all(|check| check.status == "ok");
    if as_json {
        println!("{}", json!({"ok":ok, "offline":offline, "checks":checks}));
    } else {
        for check in checks {
            println!("{:4}  {:18}  {}", check.status, check.name, check.summary);
        }
    }
    ensure!(ok, "one or more checks failed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_native_keys_without_reporting_secret_material() -> Result<()> {
        use grammers_session::types::{PeerAuth, PeerId, PeerInfo};
        let dir = tempfile::tempdir()?;
        let cfg = Config::from_values(
            [("TELEGRAM_API_ID".into(), "42".into())].into(),
            &dir.path().join("test.env"),
        )?;
        let file = cfg.session_path("default");
        super::super::profile::write_new(&file, r#"{"home_dc": "secret-value"}"#)?;
        assert!(
            !session(&cfg, "default")
                .unwrap_err()
                .to_string()
                .contains("secret-value")
        );
        let mut data = grammers_session::SessionData::default();
        let serialize = |data: &grammers_session::SessionData| {
            serde_json::to_vec(&json!({
                "home_dc":data.home_dc, "dc_options":data.dc_options,
                "peer_infos":data.peer_infos, "updates_state":data.updates_state,
            }))
        };
        std::fs::write(&file, serialize(&data)?)?;
        assert!(session(&cfg, "default").is_err());
        data.dc_options.get_mut(&data.home_dc).unwrap().auth_key = Some([0; 256]);
        std::fs::write(&file, serialize(&data)?)?;
        assert!(session(&cfg, "default").is_err());
        data.peer_infos.insert(
            PeerId::user(42).unwrap(),
            PeerInfo::User {
                id: 42,
                auth: Some(PeerAuth::from_hash(111)),
                bot: Some(false),
                is_self: Some(true),
            },
        );
        std::fs::write(&file, serialize(&data)?)?;
        session(&cfg, "default")?;
        Ok(())
    }

    #[test]
    fn sqlite_identity_is_checked_without_migrating() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("mirror.sqlite3");
        database(&file, "messages")?;
        assert!(!file.exists());
        Connection::open(&file)?.execute_batch("CREATE TABLE messages (id INTEGER);")?;
        let original = std::fs::read(&file)?;
        assert!(database(&file, "messages").is_err());
        assert!(database(&file, "watches").is_err());
        assert_eq!(original, std::fs::read(&file)?);
        Connection::open(&file)?
            .execute_batch("DROP TABLE messages; CREATE TABLE watches (id TEXT);")?;
        assert!(database(&file, "watches").is_err());
        std::fs::write(&file, "not a database")?;
        assert!(database(&file, "messages").is_err());
        let fresh = tempfile::tempdir()?;
        drop(tdotme::mirror::Mirror::open(fresh.path())?);
        database(&fresh.path().join("mirror.sqlite3"), "messages")?;
        Ok(())
    }
}
