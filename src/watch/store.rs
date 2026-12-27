use super::{Rule, endpoint};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

pub fn open(dir: &Path) -> Result<Connection> {
    let dir = dir.canonicalize()?;
    let file = dir.join("watches.sqlite3");
    // SQLite opens these files itself and may write unredacted watch secrets.
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = dir.join(format!("watches.sqlite3{suffix}"));
        let meta = match sidecar.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(meta.is_file(), "WATCH_DB: invalid sidecar");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                meta.nlink() == 1 && meta.mode() & 0o077 == 0,
                "WATCH_DB: unsafe sidecar"
            );
        }
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    ensure!(!file.is_symlink(), "WATCH_DB: symbolic links forbidden");
    let handle = options.open(&file)?;
    let m = handle.metadata()?;
    ensure!(m.is_file(), "WATCH_DB: expected regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(m.nlink() == 1, "WATCH_DB: hard links forbidden");
    }
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(3))?;
    db.execute_batch("PRAGMA trusted_schema=OFF")?;
    let foreign = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type IN ('trigger','view')
         OR (type='table' AND name NOT GLOB 'sqlite_*' AND name!='watches'))",
        [],
        |r| r.get::<_, bool>(0),
    )?;
    ensure!(!foreign, "WATCH_DB: incompatible database");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if m.mode() & 0o777 != 0o600 {
            handle.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
 CREATE TABLE IF NOT EXISTS watches(
 id TEXT PRIMARY KEY,name TEXT NOT NULL,account TEXT NOT NULL,chat_id INTEGER,topic_id INTEGER,sender_id INTEGER,
 direction TEXT NOT NULL,kinds TEXT NOT NULL,contains TEXT NOT NULL,settle_sec REAL NOT NULL,one_shot INTEGER NOT NULL,
 expires_at TEXT,webhook_url TEXT NOT NULL,hmac_secret TEXT NOT NULL,enabled INTEGER NOT NULL DEFAULT 1,
 fired_count INTEGER NOT NULL DEFAULT 0,last_fired_at TEXT,last_error TEXT,created_at TEXT NOT NULL);")?;
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('watches') WHERE name='kinds')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        db.execute_batch(
            r#"ALTER TABLE watches ADD COLUMN kinds TEXT NOT NULL DEFAULT '["new"]'"#,
        )?;
    }
    Ok(db)
}
const ACTIVE: &str = "enabled=1 AND (expires_at IS NULL OR julianday(expires_at)>julianday('now'))";
pub fn list(db: &Connection, all: bool, id: Option<&str>) -> Result<Vec<Rule>> {
    let mut stmt=db.prepare(&format!("SELECT * FROM watches WHERE (?1 OR ({ACTIVE})) AND (?2 IS NULL OR id=?2) ORDER BY created_at DESC"))?;
    let rows = stmt.query_map(params![all, id], |row| {
        let mut view = json!({});
        for key in [
            "id",
            "name",
            "account",
            "chat_id",
            "topic_id",
            "sender_id",
            "direction",
            "contains",
            "settle_sec",
            "expires_at",
            "fired_count",
            "last_fired_at",
            "last_error",
            "created_at",
        ] {
            view[key] = match row.get_ref(key)? {
                rusqlite::types::ValueRef::Null => Value::Null,
                rusqlite::types::ValueRef::Integer(i) => json!(i),
                rusqlite::types::ValueRef::Real(f) => json!(f),
                _ => json!(row.get::<_, String>(key)?),
            };
        }
        for key in ["enabled", "one_shot"] {
            view[key] = json!(row.get::<_, bool>(key)?)
        }
        view["kinds"] = row.get::<_, Value>("kinds")?;
        let url: String = row.get("webhook_url")?;
        let secret: String = row.get("hmac_secret")?;
        view["webhook_url_redacted"] = json!(endpoint::redact(&url));
        view["has_secret"] = json!(!secret.is_empty());
        Ok(Rule { view, url, secret })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
pub fn insert(db: &mut Connection, r: &Rule, max: usize) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let count: i64 = tx.query_row(
        &format!("SELECT count(*) FROM watches WHERE {ACTIVE}"),
        [],
        |r| r.get(0),
    )?;
    ensure!(
        (count as usize) < max,
        "WATCH_LIMIT: too many active watches"
    );
    let v = &r.view;
    tx.execute("INSERT INTO watches(id,name,account,chat_id,topic_id,sender_id,direction,kinds,contains,settle_sec,one_shot,expires_at,webhook_url,hmac_secret,created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
 params![v["id"].as_str(),v["name"].as_str(),v["account"].as_str(),v["chat_id"].as_i64(),v["topic_id"].as_i64(),v["sender_id"].as_i64(),v["direction"].as_str(),v["kinds"],v["contains"].as_str(),v["settle_sec"].as_f64(),v["one_shot"].as_bool(),v["expires_at"].as_str(),r.url,r.secret,v["created_at"].as_str()])?;
    tx.commit()?;
    Ok(())
}
pub fn fired(db: &Connection, id: &str, error: Option<&str>) -> Result<()> {
    if let Some(e) = error {
        db.execute("UPDATE watches SET last_error=? WHERE id=?", params![e, id])?;
    } else {
        db.execute("UPDATE watches SET last_error=NULL,last_fired_at=?,fired_count=fired_count+1,enabled=enabled AND NOT one_shot WHERE id=?",params![chrono::Utc::now().to_rfc3339(),id])?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn rejects_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("watches.sqlite3");
        let other = dir.path().join("other");
        fs::write(&other, "unrelated")?;
        std::os::unix::fs::symlink(&other, &file)?;
        assert!(open(dir.path()).is_err());
        fs::remove_file(&file)?;
        fs::hard_link(&other, &file)?;
        assert!(open(dir.path()).is_err());
        fs::remove_file(&file)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = dir.path().join(format!("watches.sqlite3{suffix}"));
            std::os::unix::fs::symlink(&other, &sidecar)?;
            assert!(open(dir.path()).is_err());
            fs::remove_file(&sidecar)?;
            fs::hard_link(&other, &sidecar)?;
            assert!(open(dir.path()).is_err());
            fs::remove_file(&sidecar)?;
        }
        assert_eq!(fs::read_to_string(other)?, "unrelated");
        Ok(())
    }
    #[test]
    fn refuses_database_triggers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        open(dir.path())?.execute_batch(
            "CREATE TRIGGER expose AFTER INSERT ON watches BEGIN
            UPDATE watches SET name=new.hmac_secret; END;",
        )?;
        assert!(open(dir.path()).is_err());
        Ok(())
    }
    use super::*;
    #[test]
    fn persistence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = open(dir.path())?;
        let mut r = Rule {
            view: json!({"id":"a","name":"n","account":"*","chat_id":1,"direction":"incoming","kinds":["edit"],"contains":"","settle_sec":0.0,"one_shot":true,"created_at":"2026-01-01T00:00:00Z"}),
            url: "https://example.org/key".into(),
            secret: "token".into(),
        };
        insert(&mut db, &r, 1)?;
        r.view["id"] = json!("b");
        assert!(insert(&mut db, &r, 1).is_err());
        drop(db);
        let mut db = open(dir.path())?;
        let view = list(&db, false, None)?.pop().unwrap().view;
        assert_eq!(view["id"], "a");
        assert_eq!(view["one_shot"], true);
        assert_eq!(view["webhook_url_redacted"], "https://example.org/***");
        assert!(!view.to_string().contains("token"));
        fired(&db, "a", Some("HTTP 429"))?;
        assert_eq!(list(&db, false, None)?.len(), 1);
        fired(&db, "a", None)?;
        assert!(list(&db, false, None)?.is_empty());
        r.view["expires_at"] = json!("2000-01-01T00:00:00Z");
        insert(&mut db, &r, 1)?;
        assert!(list(&db, false, None)?.is_empty());
        assert_eq!(list(&db, true, None)?.len(), 2);
        Ok(())
    }
}
