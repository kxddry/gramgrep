use anyhow::Result;
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, ClientConfig},
    transport::async_rw::AsyncRwTransport,
};
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

#[tokio::test]
async fn stdio_from_native_executable() -> Result<()> {
    timeout(Duration::from_secs(20), round_trip()).await?
}

async fn round_trip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("offline.env");
    std::fs::write(
        &profile,
        "TG_TOOL_PREFIX=test_\nTELEGRAM_EXPOSED_TOOLS=all\nTELEGRAM_MCP_HTTP_TOKEN=synthetic-secret\nTG_UPDATE_CHECK=off\n",
    )?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_gramforge"));
    for (name, _) in std::env::vars_os() {
        if ["MCP_", "TG_", "TELEGRAM_"]
            .iter()
            .any(|prefix| name.to_string_lossy().starts_with(prefix))
        {
            command.env_remove(name);
        }
    }
    let mut child = command
        .args(["serve", "--offline", "--transport", "stdio", "--env-file"])
        .arg(&profile)
        .env("TELEGRAM_EXPOSED_TOOLS", "read-only")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let io = AsyncRwTransport::new(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    let client = ClientConfig::default().serve(io).await?;
    let tools = client.list_all_tools().await?;
    assert_eq!(tools.len(), 9);
    assert!(tools.iter().all(|t| t.name.starts_with("test_")));
    let response = client
        .call_tool(CallToolRequestParams::new("test_health"))
        .await?;
    let body = &response.content[0].as_text().unwrap().text;
    assert!(!body.contains("synthetic-secret"));
    let health: Value = serde_json::from_str(body)?;
    assert_eq!(health["data"]["accounts"][0]["ready"], false);
    assert_eq!(health["data"]["updates"]["status"], "disabled");
    let query = json!({"sql":"SELECT ? AS answer","params":[42]});
    let response = client
        .call_tool(
            CallToolRequestParams::new("test_sql")
                .with_arguments(query.as_object().unwrap().clone()),
        )
        .await?;
    let data: Value = serde_json::from_str(&response.content[0].as_text().unwrap().text)?;
    assert_eq!(data["data"]["rows"], json!([[42]]));
    client.cancel().await?;
    assert!(child.wait().await?.success());
    Ok(())
}
