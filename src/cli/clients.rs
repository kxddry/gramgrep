use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use directories::BaseDirs;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{process::Command, time::timeout};

use super::profile;

const NAME: &str = "tdotme";

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum Mode {
    /// Let the client start tdotme
    Stdio,
    /// Connect through tdotme to the local HTTP server
    Proxy,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(super) enum Client {
    All,
    Codex,
    T3,
    Cursor,
    Vscode,
    Opencode,
    ClaudeDesktop,
    Json,
}

impl Client {
    fn title(self) -> &'static str {
        match self {
            Self::All => "All examples",
            Self::Codex => "Codex • config.toml (or setup --connect codex)",
            Self::T3 => "T3 Code • MCP JSON",
            Self::Cursor => "Cursor • mcp.json",
            Self::Vscode => "VS Code • mcp.json",
            Self::Opencode => "OpenCode • opencode.json",
            Self::ClaudeDesktop => "Claude Desktop • claude_desktop_config.json",
            Self::Json => "Other clients • mcpServers JSON",
        }
    }
}

pub(super) fn list() {
    for &client in Client::value_variants() {
        let name = client.to_possible_value().unwrap();
        println!("  {:<16} {}", name.get_name(), client.title());
    }
}

pub(super) fn parse(text: &str) -> Result<Client> {
    Client::from_str(text, true)
        .map_err(|_| anyhow::anyhow!("unknown client, see 'tdotme setup --list-clients'"))
}

struct Launch {
    command: String,
    args: Vec<String>,
}

fn text(path: &Path) -> Result<String> {
    let path = path.to_str().context("client paths must be UTF-8")?;
    ensure!(
        !path.chars().any(char::is_control),
        "control characters are not valid in client paths"
    );
    Ok(path.into())
}

impl Launch {
    fn new(env_file: &Path, mode: Mode) -> Result<Self> {
        let mut args = match mode {
            Mode::Stdio => vec!["serve".into(), "--transport".into(), "stdio".into()],
            Mode::Proxy => vec!["proxy".into()],
        };
        args.extend(["--env-file".into(), text(env_file)?]);
        Ok(Self {
            command: text(&env::current_exe()?)?,
            args,
        })
    }

    fn snippet(&self, client: Client) -> Result<String> {
        let mut entry = json!({"command": self.command, "args": self.args});
        let config = match client {
            Client::Codex => {
                return Ok(format!(
                    "[mcp_servers.{NAME}]\ncommand = {}\nargs = {}",
                    entry["command"], entry["args"]
                ));
            }
            Client::T3 | Client::Vscode => {
                entry["type"] = json!("stdio");
                let key = if client == Client::T3 {
                    "mcpServers"
                } else {
                    "servers"
                };
                json!({ (key): { (NAME): entry } })
            }
            Client::Opencode => {
                let argv = std::iter::once(&self.command)
                    .chain(&self.args)
                    .collect::<Vec<_>>();
                json!({"mcp": { (NAME): {"type":"local","command":argv,"enabled":true} }})
            }
            Client::Cursor | Client::ClaudeDesktop | Client::Json => {
                json!({"mcpServers":{ (NAME): entry }})
            }
            Client::All => {
                let mut sections = Vec::new();
                for &target in Client::value_variants() {
                    if !matches!(target, Client::All | Client::Json) {
                        sections.push(format!("## {}\n{}", target.title(), self.snippet(target)?));
                    }
                }
                return Ok(sections.join("\n\n"));
            }
        };
        Ok(serde_json::to_string_pretty(&config)?)
    }

    fn matches(&self, entry: &Value) -> bool {
        let transport = &entry["transport"];
        entry["name"] == NAME
            && entry["enabled"] == true
            && transport["type"] == "stdio"
            && transport["command"] == self.command
            && transport["args"] == json!(self.args)
    }
}

pub(super) fn print(file: &Path, client: Client, mode: Mode) -> Result<()> {
    println!("{}", Launch::new(file, mode)?.snippet(client)?);
    Ok(())
}

fn codex_home() -> Result<PathBuf> {
    let path = match env::var_os("CODEX_HOME").filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => BaseDirs::new()
            .context("missing home directory")?
            .home_dir()
            .join(".codex"),
    };
    Ok(std::path::absolute(path)?)
}

// Keep the client's config and diagnostics private. Pass arguments verbatim,
// without a shell or the Telegram variables from the invoking environment.
async fn codex(home: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut cmd = Command::new("codex");
    cmd.env_clear();
    cmd.env("CODEX_HOME", home);
    if let Some(parent) = home.parent() {
        cmd.current_dir(parent);
    }
    for key in [
        "PATH",
        "HOME",
        "USER",
        "XDG_CONFIG_HOME",
        "TMPDIR",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "SYSTEMROOT",
        "TEMP",
        "TMP",
        "PATHEXT",
    ] {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    let output = timeout(
        Duration::from_secs(20),
        cmd.arg("mcp")
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Codex did not respond")?
    .context("could not run Codex, use 'tdotme config --client codex' for manual setup")?;
    ensure!(
        output.status.success(),
        "Codex could not complete the MCP configuration request"
    );
    Ok(output.stdout)
}

async fn inspect(home: &Path) -> Result<Option<Value>> {
    let servers: Vec<Value> = serde_json::from_slice(&codex(home, &["list", "--json"]).await?)
        .context("could not verify the Codex server list")?;
    ensure!(
        servers.iter().all(|server| server["name"].is_string()),
        "unexpected Codex server list"
    );
    if !servers.iter().any(|server| server["name"] == NAME) {
        return Ok(None);
    }
    let entry = serde_json::from_slice(&codex(home, &["get", NAME, "--json"]).await?)
        .context("could not verify the Codex entry")?;
    Ok(Some(entry))
}

fn fingerprint(entry: &Value) -> String {
    hex::encode(Sha256::digest(entry.to_string()))
}

fn owned(file: &Path, entry: &Value, receipt: &str) -> Result<bool> {
    Ok(receipt == fingerprint(entry)
        && (Launch::new(file, Mode::Stdio)?.matches(entry)
            || Launch::new(file, Mode::Proxy)?.matches(entry)))
}

// All profiles targeting this Codex installation share the same server name.
// Serialize the whole inspect/add/verify sequence, including across directories.
fn registration_lock(home: &Path) -> Result<fs::File> {
    profile::private_dir(home)?;
    let lock = profile::lock_file(&home.join(".tdotme-codex.lock"), true)?;
    lock.try_lock()
        .context("another Codex setup is in progress")?;
    Ok(lock)
}

pub(super) async fn change(file: &Path, mode: Option<Mode>) -> Result<()> {
    let dir = file.parent().context("missing profile directory")?;
    // A user can have multiple profiles and multiple CODEX_HOME directories.
    // The same server command in another Codex installation is unmanaged.
    let home = codex_home()?;
    let scope = fingerprint(&json!([text(file)?, text(&home)?]));
    let receipt = dir.join(format!(".tdotme-codex-{scope}.sha256"));
    if mode.is_none() && !receipt.try_exists()? {
        println!("No managed Codex connection.");
        return Ok(());
    }
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "expected a private profile directory"
    );
    let _lock = registration_lock(&home)?;
    ensure!(
        !receipt.is_symlink(),
        "refusing a linked registration record"
    );
    let prior = if receipt.try_exists()? {
        let metadata = receipt.symlink_metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() == 64,
            "invalid Codex registration record"
        );
        let record = fs::read_to_string(&receipt)?;
        ensure!(
            record.len() == 64 && record.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid Codex registration record"
        );
        Some(record)
    } else {
        None
    };

    let current = inspect(&home).await?;
    if let Some(mode) = mode {
        let launch = Launch::new(file, mode)?;
        if let Some(entry) = current {
            ensure!(
                launch.matches(&entry),
                "a different tdotme entry exists in Codex, leaving it untouched"
            );
            println!("tdotme is already configured in Codex.");
            return Ok(());
        }
        ensure!(
            prior.is_none(),
            "a Codex registration record already exists, review it before reconnecting"
        );
        let mut args = vec!["add", NAME, "--", &launch.command];
        args.extend(launch.args.iter().map(String::as_str));
        codex(&home, &args).await?;
        let entry = inspect(&home)
            .await?
            .context("Codex did not report the new entry")?;
        ensure!(
            launch.matches(&entry),
            "Codex reported a different entry, leaving it unmanaged"
        );
        profile::write_new(&receipt, &fingerprint(&entry))?;
        println!("Added tdotme. Reconnect Codex to load its Telegram tools.");
    } else {
        let prior = prior.context("no managed Codex connection")?;
        if let Some(entry) = current {
            ensure!(
                owned(file, &entry, &prior)?,
                "Codex entry changed or belongs to a different profile, leaving it untouched"
            );
            codex(&home, &["remove", NAME]).await?;
            ensure!(
                inspect(&home).await?.is_none(),
                "Codex still reports the tdotme entry"
            );
        }
        fs::remove_file(receipt)?;
        println!("Removed the managed tdotme connection from Codex.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_escape_paths_and_never_copy_secrets() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("profile 'test' & more.env");
        fs::write(&file, "TELEGRAM_MCP_HTTP_TOKEN=hidden-value")?;
        for mode in [Mode::Stdio, Mode::Proxy] {
            let launch = Launch::new(&file, mode)?;
            let config = launch.snippet(Client::All)?;
            assert!(!config.contains("hidden-value"));
            assert!(config.contains("[mcp_servers.tdotme]"));
            let t3: Value = serde_json::from_str(&launch.snippet(Client::T3)?)?;
            let entry = &t3["mcpServers"][NAME];
            assert_eq!(entry["type"], "stdio");
            assert_eq!(entry["args"], json!(launch.args));
            assert_eq!(entry["command"], launch.command);
            assert_eq!(launch.args.last().unwrap(), file.to_str().unwrap());
            assert_eq!(
                launch.args[0],
                if mode == Mode::Proxy {
                    "proxy"
                } else {
                    "serve"
                }
            );
            let open: Value = serde_json::from_str(&launch.snippet(Client::Opencode)?)?;
            assert_eq!(open["mcp"][NAME]["command"][0], launch.command);
        }
        Ok(())
    }

    #[test]
    fn setup_serializes_changes_per_codex_home() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("codex");
        let lock = registration_lock(&home)?;
        assert!(registration_lock(&home).is_err());
        drop(registration_lock(&dir.path().join("other"))?);
        drop(lock);
        drop(registration_lock(&home)?);
        Ok(())
    }

    #[test]
    fn removal_needs_an_unchanged_owned_entry_for_this_profile() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("profile.env");
        let launch = Launch::new(&file, Mode::Proxy)?;
        let mut entry = json!({"name": NAME,"enabled": true,"transport":{
            "type":"stdio","command":launch.command,"args":launch.args,"cwd":null
        }});
        let receipt = fingerprint(&entry);
        assert!(owned(&file, &entry, &receipt)?);
        assert!(!owned(&dir.path().join("other.env"), &entry, &receipt)?);
        entry["transport"]["cwd"] = json!("edited");
        assert!(!owned(&file, &entry, &receipt)?);
        entry["transport"]["command"] = json!("unrelated");
        assert!(!owned(&file, &entry, &fingerprint(&entry))?);
        Ok(())
    }

    #[tokio::test]
    async fn unmanaged_disconnect_does_not_invoke_a_client() -> Result<()> {
        let dir = tempfile::tempdir()?;
        change(&dir.path().join("missing.env"), None).await?;
        assert!(dir.path().read_dir()?.next().is_none());
        Ok(())
    }
}
