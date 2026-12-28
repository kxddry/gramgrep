use anyhow::{Context, Result};
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use tdotme::{App, Config, failure};

fn examples(document: &str) -> Result<Vec<CallToolRequestParams>> {
    document
        .split("```json")
        .skip(1)
        .map(|block| {
            let (params, _) = block.split_once("```").context("unclosed JSON example")?;
            serde_json::from_str(params).context("invalid tools/call parameters")
        })
        .collect()
}

#[tokio::test]
async fn readme_calls_reach_the_offline_account() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str("TG_UPDATE_CHECK=off", &dir.path().join("test.env"))?;
    let app = App::start(cfg, true).await?;
    let calls = examples(include_str!("../README.md"))?;
    assert!(!calls.is_empty());
    for call in calls {
        let args = Value::Object(call.arguments.context("missing arguments")?);
        let err = app
            .call(&call.name, args)
            .await
            .err()
            .context("expected a live read")?;
        assert_eq!(
            failure(&err)["error"]["code"],
            "ACCOUNT_OFFLINE",
            "{}: {err}",
            call.name
        );
    }
    app.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn agent_recipe_finds_the_reply_without_a_keyword_match() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str(
        "TG_UPDATE_CHECK=off\nTELEGRAM_SESSION_NAME=mine\nTELEGRAM_SESSION_NAME_WORK=work",
        &dir.path().join("test.env"),
    )?;
    let app = App::start(cfg, true).await?;
    let answer = "Keep them. They should show up in All Files.";
    for (account, chat, reply) in [
        ("default", 101, answer),
        ("default", 102, "Different chat"),
        ("work", 101, "Different account"),
    ] {
        app.mirror.upsert_messages(
            account,
            &[
                json!({"chat_id":chat,"id":43,"text":"Unrelated message"}),
                json!({"chat_id":chat,"id":44,"reply_to":42,"text":reply}),
                json!({"chat_id":chat,"id":45,"reply_to":42,"text":"Deleted reply"}),
            ],
        )?;
        app.mirror.delete(account, chat, &[45])?;
    }
    app.mirror.upsert_messages(
        "default",
        &[json!({"chat_id":101,"id":42,"text":"If I delete a folder, do the files go too?"})],
    )?;
    let calls = examples(include_str!("../docs/agents.md"))?;
    let [call] = calls.as_slice() else {
        anyhow::bail!("expected one batch recipe")
    };
    let args = Value::Object(call.arguments.clone().context("missing arguments")?);
    let result = app.call(&call.name, args).await?;
    assert_eq!(result.data["errors"], json!([]));
    assert_eq!(
        result.data["results"]["hits"]["rows"],
        json!([["default", 101, 42]])
    );
    assert_eq!(
        result.data["results"]["replies"][0]["rows"],
        json!([[44, 42, answer]])
    );
    app.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn spec_queries_filter_deleted_messages_and_keep_accounts_separate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = Config::from_profile_str(
        "TG_UPDATE_CHECK=off\nTELEGRAM_SESSION_NAME=mine\nTELEGRAM_SESSION_NAME_WORK=work",
        &dir.path().join("test.env"),
    )?;
    let app = App::start(cfg, true).await?;
    app.mirror.set_alias("work", 101, Some("Team"))?;
    for (label, text) in [("default", "My folder"), ("work", "Project files")] {
        app.mirror.upsert_messages(label, &[
            json!({"chat_id":101,"id":42,"text":text,"date_utc":"2026-01-01T00:00:00Z"}),
            json!({"chat_id":101,"id":43,"text":"Old folder","date_utc":"2026-01-02T00:00:00Z"}),
        ])?;
        app.mirror.delete(label, 101, &[43])?;
    }

    let mut results = Vec::new();
    for call in examples(include_str!("../SPEC.md"))? {
        let args = Value::Object(call.arguments.context("missing arguments")?);
        results.push(app.call(&call.name, args).await?.data);
    }
    let [search, batch] = results.as_slice() else {
        anyhow::bail!("expected a search and a batch result")
    };
    assert_eq!(search["rows"], json!([["default", 101, 42, "My folder"]]));
    assert_eq!(batch["errors"], json!([]));
    assert_eq!(
        batch["results"]["peers"]["aliases"],
        json!([{"account":"work","user_id":101,"alias":"Team"}])
    );
    assert_eq!(
        batch["results"]["recent"][0]["rows"],
        json!([[42, "Project files"]])
    );
    app.shutdown().await;
    Ok(())
}
