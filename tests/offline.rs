use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use gramforge::{App, Config, failure};
use proptest::prelude::*;
use serde_json::{Value, json};

fn profile(dir: &Path, env: &[(&str, &str)]) -> Result<Config> {
    let values = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Config::from_values(values, &dir.join("test.env"))
}

#[tokio::test]
async fn mirror_batch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = App::start(profile(dir.path(), &[])?, true).await?;
    for (account, answer) in [("default", "Keep files"), ("work", "Remove cache")] {
        app.mirror.upsert_chat(
            account,
            &json!({"id":101,"title":"Project","in_dialogs":true}),
        )?;
        app.mirror.upsert_messages(account,&[
            json!({"chat_id":101,"id":42,"text":"Delete folder?","date_utc":"2026-12-27T18:00:00Z"}),
            json!({"chat_id":101,"id":43,"text":answer,"date_utc":"2026-12-27T18:01:00Z"})
        ])?;
    }
    let out=app.call("batch",json!({"steps":[
        {"id":"hit","tool":"sql","args":{"sql":"SELECT chat_id,msg_id FROM messages m JOIN messages_fts f ON m.rowid=f.rowid WHERE messages_fts MATCH ? AND m.account=? AND NOT is_deleted","params":["folder","default"]}},
        {"id":"reply","tool":"sql","args":{"sql":"SELECT text FROM messages WHERE account='default' AND chat_id=? AND msg_id>? ORDER BY msg_id LIMIT 1","params":["$hit.rows[0][0]","$hit.rows[0][1]"]}}
    ]})).await?;
    println!("{}", out.envelope());
    assert_eq!(
        out.data["results"]["reply"]["rows"],
        json!([["Keep files"]])
    );
    assert_eq!(out.meta["steps_completed"], 2);
    assert!(
        app.resource("telegram://schema")
            .await?
            .contains("messages_fts")
    );
    app.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn restricted_discovery_and_dispatch_agree() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = profile(
        dir.path(),
        &[
            ("TELEGRAM_ALLOWED_CHAT_IDS", "-1001234567890:42,123"),
            ("TG_TOOL_PREFIX", "tg_"),
            ("TELEGRAM_EXPOSED_TOOLS", "read-only+draft"),
        ],
    )?;
    assert!(cfg.allows(123, None));
    assert!(cfg.visible(-1001234567890));
    assert!(cfg.allows(-1001234567890, Some(42)));
    assert!(!cfg.allows(-1001234567890, None));
    assert!(!cfg.allows(-1001234567890, Some(1)));
    assert!(!cfg.allows(101, Some(42)));
    let app = App::start(cfg, true).await?;
    let names: Vec<_> = app.tools().into_iter().map(|t| t.name).collect();
    assert!(names.iter().all(|n| n.starts_with("tg_")));
    assert!(!names.iter().any(|n| n == "tg_sql" || n == "tg_send"));
    for uri in ["telegram://inbox", "telegram://schema"] {
        assert!(app.resource(uri).await.is_err());
    }
    for (tool, args) in [
        ("sql", json!({"sql":"SELECT 1"})),
        ("send", json!({"chat":123,"text":"x"})),
        (
            "batch",
            json!({"steps":[{"id":"a","tool":"sql","args":{"sql":"SELECT 1"}}]}),
        ),
        (
            "batch",
            json!({"steps":[{"id":"a","tool":"draft","args":{"action":"clear","chat":123}}]}),
        ),
        (
            "batch",
            json!({"steps":[{"id":"a","tool":"batch","args":{"steps":[]}}]}),
        ),
        (
            "batch",
            json!({"steps":[{"id":"a","tool":"media","args":{"action":"download","chat":123,"msg_id":1}}]}),
        ),
    ] {
        assert!(app.call(tool, args).await.is_err());
    }
    assert!(!app.config.data_dir.join("audit.jsonl").exists());
    Ok(())
}

#[tokio::test]
async fn tool_contracts_are_closed_and_compact() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = App::start(
        profile(dir.path(), &[("TELEGRAM_EXPOSED_TOOLS", "all")])?,
        true,
    )
    .await?;
    let tools = app.tools();
    assert_eq!(tools.len(), 15);
    let bytes = serde_json::to_vec(&tools)?.len();
    println!("full tool catalog {bytes} bytes");
    assert!(bytes <= 18 * 1024, "catalog is {bytes} bytes");
    for tool in tools {
        assert_eq!(tool.input_schema["additionalProperties"], false);
        let err = app
            .call(&tool.name, json!({"unexpected":1}))
            .await
            .err()
            .unwrap();
        assert_eq!(failure(&err)["error"]["code"], "INVALID_ARGUMENT");
    }
    for (name, args) in [
        ("health", json!({"check_updates":"false"})),
        ("send", json!({"chat":"me","silent":1})),
        ("forward", json!({"chat":true,"to_chat":42})),
        ("triage", json!({"action":"other"})),
        ("media", json!({"chat":41,"msg_id":2147483648_i64})),
        ("messages", json!({"include":["unknown"]})),
    ] {
        let error = app.call(name, args).await.err().unwrap();
        assert_eq!(failure(&error)["error"]["code"], "INVALID_ARGUMENT");
    }
    Ok(())
}

#[test]
fn rejects_ambiguous_permissions_and_session_paths() {
    for values in [
        vec![("TELEGRAM_EXPOSED_TOOLS", "read-only+typo")],
        vec![("TELEGRAM_ALLOWED_CHAT_IDS", "123:0")],
        vec![("TELEGRAM_SESSION_NAME", "../secret")],
        vec![
            ("TELEGRAM_SESSION_NAME_WORK", "x"),
            ("TELEGRAM_SESSION_NAME", "X"),
        ],
        vec![
            ("TG_MIRROR_AUTO_STT", "default:*"),
            ("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY", "fake"),
        ],
    ] {
        assert!(profile(Path::new("."), &values).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]
    #[test]
    fn deleted_rows_stay_deleted_after_stale_backfill(ops in prop::collection::vec((1..6i32,any::<bool>()),1..32)){
        let dir=tempfile::tempdir().unwrap();
        let db=gramforge::mirror::Mirror::open(dir.path()).unwrap();
        let cfg=profile(dir.path(),&[]).unwrap();
        let mut state=BTreeMap::new();
        for (id,delete) in ops {
            if delete {
                db.delete("a",101,&[id]).unwrap();
                state.insert(id,true);
            } else {
                db.upsert_messages("a",&[json!({"chat_id":101,"id":id,"text":"needle","date_utc":"2026-01-01T00:00:00Z"})]).unwrap();
                state.entry(id).or_insert(false);
            }
        }
        let expected:Vec<_>=state.into_iter().filter(|(_,dead)|!*dead).map(|(id,_)|json!([id])).collect();
        let out=db.query(&json!({"sql":"SELECT msg_id FROM messages m JOIN messages_fts f ON m.rowid=f.rowid WHERE messages_fts MATCH 'needle' AND NOT is_deleted ORDER BY msg_id"}),&cfg).unwrap();
        prop_assert_eq!(&out.data["rows"],&Value::Array(expected));
    }
}

#[test]
fn speech_credentials_only_travel_over_tls_or_loopback() {
    for url in [
        "https://speech.example/v1",
        "http://127.0.0.1:8080/v1",
        "http://[::1]:8080/v1",
    ] {
        assert!(profile(Path::new("."), &[("TELEGRAM_TRANSCRIBE_OPENAI_URL", url)]).is_ok());
    }
    for url in [
        "http://speech.example",
        "http://localhost.example",
        "https://user:pass@bad.example",
        "https://example.com?token=secret",
    ] {
        assert!(profile(Path::new("."), &[("TELEGRAM_TRANSCRIBE_OPENAI_URL", url)]).is_err());
    }
}
