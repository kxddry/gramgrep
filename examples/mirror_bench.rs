//! Warm MCP round trips against a synthetic mirror. See benchmarks/README.md.
use std::{env, fs, path::Path, process::Stdio, time::Instant};

use anyhow::{Context, Result, ensure};
use rmcp::{
    Peer, RoleClient, ServiceExt,
    model::{CallToolRequestParams, ClientConfig},
    transport::async_rw::AsyncRwTransport,
};
use serde_json::{Value, json};
use tdotme::mirror::Mirror;
use tokio::process::Command;

const CHATS: i64 = 100;
const FIRST_CHAT: i64 = -1_000_000_000_001;
const PER_CHAT: i64 = 1_000;
const MATCH_EVERY: i64 = 100;
const LIMIT: usize = 20;
const WARMUP: usize = 25;
const SAMPLES: usize = 501;

fn seed(dir: &Path) -> Result<()> {
    let mirror = Mirror::open(dir)?;
    for chat in 0..CHATS {
        let rows = (1..=PER_CHAT)
            .map(|n| {
                let id = chat * PER_CHAT + n;
                let topic = if id % MATCH_EVERY == 0 {
                    "rollout"
                } else {
                    "review"
                };
                let text = format!(
                    "Ticket {id} is ready for {topic}. Please check the staging build \
                     and attach the test results before the team meeting on Friday."
                );
                json!({
                    "chat_id": FIRST_CHAT - chat, "id": id,
                    "sender_name": format!("Engineer {}", id % 17),
                    "text": text
                })
            })
            .collect::<Vec<_>>();
        mirror.upsert_messages("default", &rows)?;
    }
    Ok(())
}

async fn measure(client: &Peer<RoleClient>, columns: &str) -> Result<()> {
    let sql = format!(
        "SELECT {columns} FROM messages m JOIN messages_fts f ON m.rowid=f.rowid
         WHERE messages_fts MATCH ? AND account=? AND NOT is_deleted
         ORDER BY msg_id DESC LIMIT ?"
    );
    let args = json!({"sql":sql, "params":["rollout","default",LIMIT]});
    let request =
        CallToolRequestParams::new("sql").with_arguments(args.as_object().unwrap().clone());
    let mut times = Vec::with_capacity(SAMPLES);
    let mut sizes = Vec::with_capacity(SAMPLES);
    for i in 0..WARMUP + SAMPLES {
        let call = request.clone();
        let start = Instant::now();
        let reply = client.call_tool(call).await?;
        let elapsed = start.elapsed();

        let text = &reply.content[0]
            .as_text()
            .context("expected SQL text")?
            .text;
        let body: Value = serde_json::from_str(text)?;
        ensure!(
            body["ok"] == true && body["meta"]["truncated"] == false,
            "{text}"
        );
        let rows = body["data"]["rows"].as_array().context("missing rows")?;
        ensure!(rows.len() == LIMIT);
        for (index, row) in rows.iter().enumerate() {
            let id = CHATS * PER_CHAT - index as i64 * MATCH_EVERY;
            let chat = FIRST_CHAT - (id - 1) / PER_CHAT;
            ensure!(row[0] == chat && row[1] == id, "unexpected hit {row}");
        }
        if i >= WARMUP {
            times.push(elapsed);
            sizes.push(text.len());
        }
    }
    times.sort_unstable();
    sizes.sort_unstable();
    println!(
        "{columns}: n={SAMPLES}, median {:?}, p95 {:?}, median {} bytes",
        times[SAMPLES / 2],
        times[(95 * SAMPLES).div_ceil(100) - 1],
        sizes[SAMPLES / 2]
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let server = env::args_os().nth(1).context("pass the path to tdotme")?;
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("offline.env");
    fs::write(&profile, "TG_DATA_DIR=data\nTG_UPDATE_CHECK=off\n")?;
    seed(&dir.path().join("data"))?;
    let mut child = Command::new(fs::canonicalize(server)?)
        .args(["serve", "--offline", "--transport", "stdio", "--env-file"])
        .arg(profile)
        .env_clear()
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let io = AsyncRwTransport::new(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    let client = ClientConfig::default().serve(io).await?;
    measure(&client, "chat_id, msg_id, m.sender_name, m.text").await?;
    measure(&client, "chat_id, msg_id").await?;
    client.cancel().await?;
    ensure!(child.wait().await?.success(), "server exited with an error");
    Ok(())
}
