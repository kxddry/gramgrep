//! Release lookup is opt-in. Only an explicit local CLI invocation can install.
use crate::App;
use anyhow::{Context, Result, ensure};
use reqwest::Client;
use semver::Version;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub const CHANGELOG: &str = include_str!("../CHANGELOG.md");
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const RELEASES: &str = "https://api.github.com/repos/kxddry/tg-mcp/releases?per_page=100";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    prerelease: bool,
    draft: bool,
}

fn newest(releases: Vec<Release>) -> Option<Version> {
    releases
        .into_iter()
        .filter(|r| !r.prerelease && !r.draft)
        .filter_map(|r| Version::parse(r.tag_name.strip_prefix("gramforge-v")?).ok())
        .filter(|v| v.pre.is_empty() && v.build.is_empty())
        .max()
}

async fn check(client: &Client) -> Result<Option<Version>> {
    let response = client
        .get(RELEASES)
        .header(
            "User-Agent",
            concat!("Gramforge/", env!("CARGO_PKG_VERSION")),
        )
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?;
    Ok(newest(response.json().await?))
}

#[derive(Default)]
pub(crate) struct Versions(Mutex<Option<(Instant, Value)>>);
impl Versions {
    pub async fn status(&self, app: &App, refresh: bool) -> Value {
        let mode = app.config.get("TG_UPDATE_CHECK").unwrap_or("manual");
        let mut result = json!({"current":CURRENT,"mode":mode,"status":"unchecked"});
        if mode == "off" {
            result["status"] = json!("disabled");
            return result;
        }
        let mut cached = self.0.lock().await;
        if let Some((expiry, last)) = &*cached
            && (!refresh || *expiry > Instant::now())
        {
            return last.clone();
        }
        if refresh {
            let version = check(&app.http).await;
            let ttl = if version.is_ok() { 3600 } else { 300 };
            result["checked_at"] = json!(chrono::Utc::now());
            result["status"] = match version {
                Ok(Some(v)) => {
                    result["latest"] = json!(v.to_string());
                    if v > Version::parse(CURRENT).unwrap() {
                        json!("available")
                    } else {
                        json!("current")
                    }
                }
                Ok(None) => json!("no_release"),
                Err(_) => json!("unavailable"),
            };
            *cached = Some((Instant::now() + Duration::from_secs(ttl), result.clone()));
        }
        result
    }
}

pub(crate) async fn daily(app: App) {
    loop {
        app.versions.status(&app, true).await;
        tokio::time::sleep(Duration::from_hours(24)).await;
    }
}

fn artifact() -> Result<String> {
    use std::env::consts::{ARCH, EXE_SUFFIX, OS};
    let platform = match OS {
        "macos" => "apple-darwin",
        "linux" if cfg!(target_env = "gnu") => "unknown-linux-gnu",
        "windows" if ARCH == "x86_64" => "pc-windows-msvc",
        _ => anyhow::bail!("no native release for this target"),
    };
    ensure!(
        matches!(ARCH, "aarch64" | "x86_64"),
        "unsupported architecture"
    );
    Ok(format!("gramforge-{ARCH}-{platform}{EXE_SUFFIX}"))
}

pub async fn cli(apply: bool, changelog: bool) -> Result<()> {
    if changelog {
        print!("{CHANGELOG}");
        return Ok(());
    }
    let client = Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(120))
        .build()?;
    let Some(latest) = check(&client).await? else {
        println!("No published Gramforge releases.");
        return Ok(());
    };
    println!("Gramforge {CURRENT}, latest {latest}");
    if !apply || latest <= Version::parse(CURRENT)? {
        return Ok(());
    }
    let asset = artifact()?;
    let base = format!("https://github.com/kxddry/tg-mcp/releases/download/gramforge-v{latest}");
    let manifest = client
        .get(format!("{base}/SHA256SUMS"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let hash = manifest
        .lines()
        .find_map(|line| {
            let (hash, name) = line.split_once("  ")?;
            (name == asset).then_some(hash)
        })
        .context("missing checksum")?;
    let mut download = client
        .get(format!("{base}/{asset}"))
        .send()
        .await?
        .error_for_status()?;
    let mut file = tempfile::NamedTempFile::new()?;
    let mut digest = Sha256::new();
    let mut total = 0usize;
    while let Some(bytes) = download.chunk().await? {
        total += bytes.len();
        ensure!(total <= 128 << 20, "unexpected release size");
        digest.update(&bytes);
        file.write_all(&bytes)?;
    }
    ensure!(
        total > 0 && hex::encode(digest.finalize()) == hash,
        "checksum mismatch"
    );
    file.as_file().sync_all()?;
    let verified = file.into_temp_path();
    self_replace::self_replace(&verified)?;
    println!("Installed Gramforge {latest}. Restart running servers to use it.");
    Ok(())
}

#[test]
fn ignores_unrelated_and_pre_release_tags() {
    let releases = [
        "v99.1.0",
        "gramforge-v5.0.0-rc.1",
        "gramforge-v2.0.1",
        "gramforge-v1.9.0",
    ]
    .map(|s| Release {
        tag_name: s.into(),
        prerelease: false,
        draft: false,
    });
    assert_eq!(newest(releases.into()), Some(Version::new(2, 0, 1)));
}
