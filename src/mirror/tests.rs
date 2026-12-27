use super::*;
use crate::catalog::{Either, Sql};
use std::time::Duration;

fn setup() -> Result<(tempfile::TempDir, Mirror)> {
    let dir = tempfile::Builder::new().prefix("Иван #1 100%").tempdir()?;
    let db = Mirror::open(dir.path())?;
    db.upsert_chat(
        "a",
        &json!({"id":9,"title":"Chat","in_dialogs":true,"unread_count":2,"is_forum":true}),
    )?;
    db.upsert_messages("a",&[json!({"id":1,"chat_id":9,"text":"Привет budget","sender":"Иван","date_utc":"2000-01-02T03:04:05Z","links":["link"],"media":{"kind":"voice","source_id":33,"filename":"radio.mp3"},"reactions":["👍"]})])?;
    Ok((dir, db))
}

fn query(sql: &str) -> Sql {
    Sql {
        sql: sql.into(),
        ..Default::default()
    }
}

fn read(db: &Mirror, args: &Sql, rows: usize, bytes: usize) -> Result<Output> {
    let deadline = Instant::now() + Duration::from_secs(55);
    db.read_until(args, rows, bytes, 500_000, deadline)
}

fn rows(db: &Mirror, sql: &str) -> Result<Value> {
    Ok(read(db, &query(sql), 200, 65536)?.data["rows"].take())
}

#[test]
fn guarded_fts_and_bindings() -> Result<()> {
    let (_dir, db) = setup()?;
    let args = Sql {
        params: Some(Either::First(vec![json!("привет")])),
        ..query(
            "-- hello;\n SELECT snippet(messages_fts,0,'[',']','...',8),bm25(messages_fts) FROM messages_fts WHERE messages_fts MATCH ? ORDER BY rank; /* ok */",
        )
    };
    let out = read(&db, &args, 10, 1024)?;
    assert_eq!(out.data["rows"][0][0], "[Привет] budget");
    for term in ["radio", "👍", "link", "sender_name:иван"] {
        assert_eq!(
            rows(
                &db,
                &format!("SELECT count(*) FROM messages_fts WHERE messages_fts MATCH '{term}'")
            )?,
            json!([[1]]),
            "{term}"
        );
    }
    assert_eq!(
        rows(
            &db,
            "SELECT j.value FROM messages m,json_each(m.links_json) j"
        )?,
        json!([["link"]])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT name FROM pragma_table_xinfo('messages') WHERE name='media_json'"
        )?,
        json!([["media_json"]])
    );
    let args = Sql {
        params: Some(Either::Second([("test".into(), json!("hi"))].into())),
        ..query("SELECT :test,';''x',X'DEADBEEF'")
    };
    let out = read(&db, &args, 1, 1024)?;
    assert_eq!(out.data["rows"], json!([["hi", ";'x", "3q2+7w=="]]));
    assert_eq!(out.meta["truncated"], false);
    Ok(())
}
#[test]
fn unauthorized_and_expensive_queries() -> Result<()> {
    let (_dir, db) = setup()?;
    for q in [
        "",
        ";",
        "-- comment",
        "/*x*/",
        "SELECT 1; --\nSELECT 2",
        "SELECT 1;;",
        "SELECT 1;/*c*/DELETE FROM chats",
        "PRAGMA data_version",
        "ATTACH ':memory:' AS evil",
        "WITH t AS (SELECT 1) DELETE FROM messages",
        "WITH x AS (SELECT 1) UPDATE chats SET title='x'",
        "SELECT * FROM pragma_database_list",
        "SELECT * FROM pragma_compile_options",
        "SELECT * FROM pragma_data_version",
        "SELECT load_extension('dummy')",
        "SELECT RandomBlob(2)",
        "SELECT zeroblob(2)",
        "SELECT 'x' LIKE printf('%600s','a')",
        "WITH RECURSIVE s(x) AS (SELECT 'a' UNION ALL SELECT x||x FROM s) SELECT max(length(x)) FROM s",
    ] {
        assert!(rows(&db, q).is_err(), "{q}");
    }
    let err = rows(
        &db,
        "WITH RECURSIVE t(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM t) SELECT sum(x) FROM t",
    )
    .unwrap_err();
    assert!(err.to_string().contains("SQL_STEP_LIMIT"), "{err}");
    assert_eq!(rows(&db, "SELECT title FROM chats")?, json!([["Chat"]]));
    let out = read(&db, &query("SELECT 1 UNION ALL SELECT 2"), 1, 1024)?;
    assert_eq!(out.meta["truncated"], true);
    let out = read(
        &db,
        &query("SELECT 'я' UNION ALL SELECT printf('%900s','b')"),
        10,
        900,
    )?;
    assert_eq!(out.meta["truncated"], true);
    assert_eq!(out.data["rows"], json!([["я"]]));
    Ok(())
}
#[test]
fn scope_sparse_coverage_and_retention() -> Result<()> {
    let (dir, db) = setup()?;
    db.upsert_messages("b", &[json!({"id":1,"chat_id":9,"text":"other"})])?;
    db.upsert_messages("a", &[json!({"id":1,"chat_id":9,"text":"updated"})])?;
    assert_eq!(
        rows(
            &db,
            "SELECT topic_id,filename FROM messages WHERE account='a'"
        )?,
        json!([[1, "radio.mp3"]])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'budget'"
        )?,
        json!([[0]])
    );
    assert_eq!(db.inbox()?["count"], 0);
    db.lock()?.execute(
        "INSERT INTO sync_state VALUES('topics:a:9','1',datetime('now'))",
        [],
    )?;
    assert_eq!(db.inbox()?["count"], 1);
    db.lock()?
        .execute("UPDATE chats SET history_complete=1 WHERE account='a'", [])?;
    drop(db);
    let db = Mirror::open(dir.path())?;
    assert_eq!(
        rows(
            &db,
            "SELECT synced_messages_count,history_complete FROM chats WHERE account='a'"
        )?,
        json!([[1, 1]])
    );
    db.prune("a", 1)?;
    assert_eq!(
        rows(
            &db,
            "SELECT synced_messages_count,history_complete FROM chats WHERE account='a'"
        )?,
        json!([[0, 0]])
    );
    assert_eq!(rows(&db, "SELECT text FROM messages")?, json!([["other"]]));
    db.delete("b", 9, &[1])?;
    db.upsert_messages(
        "b",
        &[json!({"id":1,"chat_id":9,"text":"late","is_deleted":false})],
    )?;
    assert_eq!(rows(&db, "SELECT is_deleted FROM messages")?, json!([[1]]));
    Ok(())
}
#[test]
fn alias_and_recording_identity() -> Result<()> {
    let (_dir, db) = setup()?;
    db.set_alias("a", 9, Some("Кот"))?;
    db.set_alias("b", 4, Some("кот"))?;
    assert!(db.set_alias("a", 4, Some("КОТ")).is_err());
    assert_eq!(db.alias("a", "кот")?, Some(9));
    db.set_alias("a", 9, None)?;
    assert_eq!(db.alias("a", "кот")?, None);
    let native = json!({"text":"native","origin":"telegram"});
    db.save_transcript("a", 9, 1, 33, &native)?;
    db.save_transcript(
        "a",
        9,
        1,
        33,
        &json!({"text":"provider","segments":[{"text":"part"}]}),
    )?;
    db.save_transcript("a", 9, 1, 33, &native)?;
    assert!(
        db.save_transcript("a", 9, 1, 33, &json!({"text":" "}))
            .is_err()
    );
    let hit = db.transcript("a", 9, 1, 33)?.unwrap();
    assert_eq!(hit["telegram_text"], "native");
    assert_eq!(hit["segments"][0]["text"], "part");
    assert!(db.transcript("a", 9, 1, 34)?.is_none());
    assert_eq!(
        rows(
            &db,
            "SELECT text FROM transcripts_fts WHERE transcripts_fts MATCH 'provider'"
        )?,
        json!([["provider"]])
    );
    db.upsert_messages("a", &[json!({"id":1,"chat_id":9,"media":{"source_id":34}})])?;
    assert!(db.save_transcript("a", 9, 1, 33, &native).is_err());
    assert_eq!(
        rows(
            &db,
            "SELECT text FROM transcripts_fts WHERE transcripts_fts MATCH 'provider'"
        )?,
        json!([])
    );
    db.save_transcript("a", 9, 1, 34, &json!({"text":"new"}))?;
    assert!(db.transcript("a", 9, 1, 34)?.unwrap()["telegram_text"].is_null());
    Ok(())
}
#[test]
fn foreign_store_refused_before_migration() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = Connection::open(dir.path().join("mirror.sqlite3"))?;
    db.execute("CREATE TABLE watches(secret TEXT)", [])?;
    assert!(Mirror::open(dir.path()).is_err());
    assert!(db.prepare("SELECT * FROM chats").is_err());
    Ok(())
}
#[test]
fn live_edit_beats_history_in_flight() -> Result<()> {
    let (_dir, db) = setup()?;
    let start = Instant::now();
    let edit = json!({"id":1,"chat_id":9,"text":"edited","date_utc":"2020-01-01T00:00:00Z","media":{"kind":"poll","question":"Завтра?"},"reply_quote":"deadline"});
    db.live_edit("a", 9, 1, Some(&edit))?;
    db.upsert_snapshot(
        "a",
        &[
            json!({"id":1,"chat_id":9,"text":"older"}),
            json!({"id":1,"chat_id":8,"text":"other"}),
        ],
        start,
    )?;
    assert_eq!(
        rows(&db, "SELECT text FROM messages ORDER BY chat_id")?,
        json!([["other"], ["edited"]])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'poll_json:завтра AND deadline'"
        )?,
        json!([["edited"]])
    );
    db.upsert_snapshot("a",&[json!({"id":1,"chat_id":9,"text":"later","date_utc":"2020-01-01T00:00:00Z","media":null})],Instant::now())?;
    assert_eq!(
        rows(
            &db,
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'завтра OR deadline'"
        )?,
        json!([])
    );
    db.lock()?.execute(
        "INSERT INTO messages_fts(messages_fts,rank) VALUES('integrity-check',1)",
        [],
    )?;
    Ok(())
}

#[test]
fn configured_policy_disables_sql_before_prepare() -> Result<()> {
    let (dir, db) = setup()?;
    for rule in ["9", "9:1", "@example"] {
        let cfg = Config::from_values(
            [("TELEGRAM_ALLOWED_CHAT_IDS".into(), rule.into())].into(),
            &dir.path().join(".env"),
        )?;
        for sql in ["SELECT 1", "SELECT 1; SELECT 2"] {
            let err = db.query(&query(sql), &cfg).err().unwrap();
            assert!(
                err.to_string()
                    .starts_with("SQL_DISABLED_WITH_CHAT_ALLOWLIST"),
                "{err}"
            );
        }
    }
    let cfg = Config::from_values(
        [("TG_SQL_MAX_ROWS".into(), "1".into())].into(),
        &dir.path().join(".env"),
    )?;
    let args = Sql {
        max_rows: Some(100),
        ..query("SELECT 1 UNION ALL SELECT 2")
    };
    let out = db.query(&args, &cfg)?;
    assert_eq!(out.data["rows"], json!([[1]]));
    assert_eq!(out.meta["truncated"], true);
    Ok(())
}

#[test]
fn concurrent_batches_are_atomic() -> Result<()> {
    let (_dir, db) = setup()?;
    let writers = (0..4)
        .map(|id| {
            let db = db.clone();
            std::thread::spawn(move || {
                let batch = (0..10)
                    .map(|i| json!({"chat_id":9,"id":2+10*id+i,"text":"concurrent"}))
                    .collect::<Vec<_>>();
                db.upsert_messages("a", &batch)
            })
        })
        .collect::<Vec<_>>();
    for writer in writers {
        writer.join().unwrap()?;
    }
    assert!(
        db.upsert_messages(
            "a",
            &[
                json!({"chat_id":9,"id":100,"text":"rolledback"}),
                json!({"chat_id":9})
            ]
        )
        .is_err()
    );
    assert_eq!(
        rows(&db, "SELECT synced_messages_count FROM chats")?,
        json!([[41]])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'concurrent'"
        )?,
        json!([[40]])
    );
    assert_eq!(
        rows(&db, "SELECT count(*) FROM messages WHERE msg_id=100")?,
        json!([[0]])
    );
    Ok(())
}

#[test]
fn removal_rejects_late_transcription_and_story_keys_are_separate() -> Result<()> {
    let (_dir, db) = setup()?;
    let v = json!({"text":"first"});
    db.save_transcript("a", 9, 1, 33, &v)?;
    db.save_transcript("a", 9, -1, 33, &v)?;
    db.upsert_messages("a", &[json!({"id":1,"chat_id":9,"media":null})])?;
    assert!(db.save_transcript("a", 9, 1, 33, &v).is_err());
    assert!(db.transcript("a", 9, 1, 33)?.is_none());
    assert!(db.transcript("a", 9, -1, 33)?.is_some());
    db.lock()?.execute(
        "INSERT INTO transcripts_fts(transcripts_fts,rank) VALUES('integrity-check',1)",
        [],
    )?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn paths_are_private_and_not_links() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, symlink};
    let (dir, db) = setup()?;
    for suffix in ["", "-wal", "-shm"] {
        let file = dir.path().join(format!("mirror.sqlite3{suffix}"));
        assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
    }
    let other = tempfile::tempdir()?;
    let file = other.path().join("mirror.sqlite3");
    symlink(&db.file, &file)?;
    assert!(Mirror::open(other.path()).is_err());
    fs::remove_file(&file)?;
    fs::hard_link(&db.file, &file)?;
    assert!(Mirror::open(other.path()).is_err());
    Ok(())
}

#[test]
fn out_of_scope_edit_invalidates_pending_work() -> Result<()> {
    let (_dir, db) = setup()?;
    let start = Instant::now();
    db.live_edit("a", 9, 1, None)?;
    db.upsert_snapshot(
        "a",
        &[json!({"id":1,"chat_id":9,"media":{"source_id":33}})],
        start,
    )?;
    assert!(
        db.save_transcript("a", 9, 1, 33, &json!({"text":"late"}))
            .is_err()
    );
    Ok(())
}

#[test]
fn rejects_unmarked_database_and_repairs_native_indexes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let foreign = Connection::open(dir.path().join("mirror.sqlite3"))?;
    foreign.execute_batch(
        "CREATE TABLE chats(account TEXT, chat_id INTEGER); INSERT INTO chats VALUES ('a',9);",
    )?;
    assert!(Mirror::open(dir.path()).is_err());
    assert_eq!(
        foreign.query_row("SELECT chat_id FROM chats", [], |row| row.get::<_, i64>(0))?,
        9
    );
    let (own, db) = setup()?;
    db.lock()?.execute_batch("DROP TABLE messages_fts")?;
    drop(db);
    let db = Mirror::open(own.path())?;
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'budget'"
        )?,
        json!([[1]])
    );
    Ok(())
}

#[test]
fn label_cannot_rebind_an_existing_history() -> Result<()> {
    let (_dir, db) = setup()?;
    db.bind("a", 10, Some("user"), "User", false)?;
    db.bind("a", 10, None, "New name", true)?;
    assert!(db.bind("a", 11, Some("other"), "Other", false).is_err());
    assert_eq!(
        rows(&db, "SELECT user_id,name,is_premium FROM accounts")?,
        json!([[10, "New name", 1]])
    );
    Ok(())
}

#[test]
fn edit_timestamps_tombstones_and_rollback_protect_both_indexes() -> Result<()> {
    let (dir, db) = setup()?;
    let mut row = json!({"chat_id":9, "id":1, "date_utc":"2020-01-01T00:00:00Z",
        "edit_date":"2020-01-02T00:00:00Z", "text":"latest", "media":{"kind":"voice","source_id":34}});
    db.live_edit("a", 9, 1, Some(&row))?;
    let scope = TranscriptScope {
        topic_id: Some(1),
        incoming_only: true,
    };
    db.save_auto_transcript("a", 9, 1, 34, scope, &json!({"text":"recording"}))?;
    row["text"] = json!("obsolete");
    row["media"] = Value::Null;
    row["edit_date"] = json!("2020-01-01T01:00:00+00:00");
    db.live_edit("a", 9, 1, Some(&row))?;
    row.as_object_mut().unwrap().remove("edit_date");
    db.upsert_snapshot("a", std::slice::from_ref(&row), Instant::now())?;
    assert_eq!(
        rows(
            &db,
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'latest'"
        )?,
        json!([["latest"]])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT text FROM transcripts_fts WHERE transcripts_fts MATCH 'recording'"
        )?,
        json!([["recording"]])
    );

    let start = Instant::now();
    db.lock()?.execute_batch("CREATE TRIGGER reject_edit AFTER UPDATE ON messages BEGIN SELECT raise(ABORT,'rollback'); END;")?;
    row["edit_date"] = json!("2020-01-03T00:00:00Z");
    assert!(db.live_edit("a", 9, 1, Some(&row)).is_err());
    assert!(db.transcript("a", 9, 1, 34)?.is_some());
    db.lock()?.execute_batch("DROP TRIGGER reject_edit")?;
    row["text"] = json!("fresh");
    db.upsert_snapshot("a", std::slice::from_ref(&row), start)?;
    assert_eq!(rows(&db, "SELECT text FROM messages")?, json!([["fresh"]]));
    assert!(db.transcript("a", 9, 1, 34)?.is_none());
    db.delete("a", 9, &[1])?;
    drop(db);
    let db = Mirror::open(dir.path())?;
    db.upsert_messages("a", &[json!({"chat_id":9,"id":1,"text":"resurrected"})])?;
    db.live_edit(
        "a",
        9,
        1,
        Some(&json!({"chat_id":9,"id":1,"text":"resurrected"})),
    )?;
    assert_eq!(
        rows(&db, "SELECT text,is_deleted FROM messages")?,
        json!([["fresh", 1]])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'resurrected'"
        )?,
        json!([[0]])
    );
    Ok(())
}

#[test]
fn automatic_recognition_requires_the_current_eligible_message() -> Result<()> {
    let (_dir, db) = setup()?;
    let save = |id, source, topic_id, incoming_only| {
        let scope = TranscriptScope {
            topic_id,
            incoming_only,
        };
        db.save_auto_transcript("a", 9, id, source, scope, &json!({"text":"speech"}))
    };
    assert!(save(2, 33, Some(1), true).is_err());
    assert!(save(1, 34, Some(1), true).is_err());
    assert!(save(1, 33, None, true).is_err());
    save(1, 33, Some(1), true)?;
    db.upsert_messages("a", &[json!({"chat_id":9,"id":1,"out":true,"topic_id":3})])?;
    assert!(save(1, 33, Some(1), false).is_err());
    assert!(save(1, 33, Some(3), true).is_err());
    save(1, 33, Some(3), false)?;
    for media in [
        json!({"kind":"audio","source_id":33}),
        json!({"kind":"voice","source_id":33,"ttl_seconds":1}),
    ] {
        db.upsert_messages("a", &[json!({"chat_id":9,"id":1,"media":media})])?;
        assert!(save(1, 33, Some(3), false).is_err());
    }
    db.upsert_messages(
        "a",
        &[json!({"chat_id":9,"id":1,"media":{"kind":"video_note","source_id":34},"out":false})],
    )?;
    save(1, 34, Some(3), true)?;
    db.delete("a", 9, &[1])?;
    assert!(save(1, 34, Some(3), false).is_err());
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM transcripts_fts WHERE transcripts_fts MATCH 'speech'"
        )?,
        json!([[0]])
    );
    Ok(())
}

#[test]
fn trigger_drift_rebuilds_once_and_reopen_keeps_valid_fts() -> Result<()> {
    let (dir, db) = setup()?;
    db.lock()?.execute_batch(
        "DROP TRIGGER messages_au;
        CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN SELECT 1; END;
        UPDATE messages SET text='reindex';",
    )?;
    drop(db);
    let db = Mirror::open(dir.path())?;
    assert_eq!(
        rows(
            &db,
            "SELECT text FROM messages_fts WHERE messages_fts MATCH 'reindex'"
        )?,
        json!([["reindex"]])
    );
    let version = |db: &Mirror| -> Result<i64> {
        Ok(db
            .lock()?
            .pragma_query_value(None, "schema_version", |r| r.get(0))?)
    };
    let schema = version(&db)?;
    drop(db);
    let db = Mirror::open(dir.path())?;
    assert_eq!(version(&db)?, schema);
    Ok(())
}

#[test]
fn oversized_cells_and_expired_queries_release_the_read_transaction() -> Result<()> {
    let (_dir, db) = setup()?;
    let out = read(
        &db,
        &query("SELECT 1 UNION ALL SELECT CAST(printf('%200000s','v') AS BLOB)"),
        2,
        1024,
    )?;
    assert_eq!(out.data["rows"], json!([[1]]));
    assert_eq!(out.meta["truncated"], true);
    let args =
        query("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n) SELECT sum(i) FROM n");
    let err = db
        .read_until(&args, 1, 1024, 500000, Instant::now())
        .err()
        .unwrap();
    assert!(err.to_string().starts_with("TIMEOUT"), "{err}");
    db.upsert_messages("a", &[json!({"id":1,"chat_id":9,"text":"updated"})])?;
    assert_eq!(
        db.lock()?
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r
                .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn wrapped_change_log_rejects_the_entire_snapshot() -> Result<()> {
    let (_dir, db) = setup()?;
    let started = Instant::now();
    db.set_pinned(
        "a",
        9,
        &(1..=RECENT_EDITS as i32 + 1).collect::<Vec<_>>(),
        true,
    )?;
    let err = db
        .upsert_snapshot("a", &[json!({"chat_id":9,"id":2})], started)
        .unwrap_err();
    assert!(err.to_string().starts_with("STALE_SNAPSHOT"));
    assert_eq!(
        rows(&db, "SELECT msg_id,is_pinned FROM messages")?,
        json!([[1, 1]])
    );
    Ok(())
}

#[test]
fn retained_counters_match_raw_rows_across_mixed_writes() -> Result<()> {
    let (_dir, db) = setup()?;
    // Exercise repeated IDs in one transaction, sparse patches, changed dates,
    // deletions of unseen IDs, and independent accounts sharing a chat.
    for step in 1..=36 {
        let label = if step % 3 == 0 { "b" } else { "a" };
        let id = (step % 7) + 1;
        match step % 6 {
            0 => db.prune(label, 1)?,
            1 => db.delete(label, 9, &[id])?,
            2 => db.upsert_messages(label, &[json!({"id":id,"chat_id":9,"text":"sparse"})])?,
            3 => db.upsert_messages(label, &[json!({"id":id,"chat_id":9,"date_utc":null})])?,
            _ => db.upsert_messages(
                label,
                &[
                    json!({"id":id,"chat_id":9,"date_utc":"2000-01-01T00:00:00Z"}),
                    json!({"id":id,"chat_id":9,"date_utc":"2099-01-01T00:00:00Z"}),
                    json!({"id":id+1,"chat_id":9,"date_utc":"2001-01-01T00:00:00Z"}),
                ],
            )?,
        }
        let mismatches: i64 = db.lock()?.query_row(
            "SELECT count(*) FROM chats c WHERE
            (c.synced_messages_count,c.oldest_synced_msg_id,c.oldest_synced_date_utc) IS NOT
            (SELECT count(*),min(msg_id),min(nullif(date_utc,'')) FROM messages
             WHERE account=c.account AND chat_id=c.chat_id AND is_deleted=0)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(mismatches, 0, "step {step}");
    }
    db.lock()?.execute(
        "INSERT INTO messages_fts(messages_fts,rank) VALUES('integrity-check',1)",
        [],
    )?;
    Ok(())
}

#[test]
fn retention_only_touches_the_connected_owner() -> Result<()> {
    let (_dir, db) = setup()?;
    for label in ["a", "b"] {
        db.upsert_chat(label, &json!({"id":9,"title":"Chat"}))?;
        db.upsert_messages(label,&[json!({"chat_id":9,"id":2,"date_utc":"2000-01-02T03:04:05Z","media":{"kind":"voice","source_id":33}})])?;
        db.save_transcript(label, 9, 2, 33, &json!({"text":"test"}))?;
    }
    db.prune("a", 1)?;
    for table in ["messages", "transcripts"] {
        assert_eq!(
            rows(&db, &format!("SELECT account,msg_id FROM {table}"))?,
            json!([["b", 2]])
        );
    }
    Ok(())
}
