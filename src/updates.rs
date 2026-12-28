//! Release lookup is opt-in. Only an explicit local CLI invocation can install.
use crate::App;
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Response};
use semver::Version;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::RwLock,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub const CHANGELOG: &str = include_str!("../CHANGELOG.md");
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const RELEASES: &str = "https://api.github.com/repos/kxddry/tdotme/releases?per_page=100";
const METADATA_LIMIT: usize = 16 << 20;
const BINARY_LIMIT: usize = 128 << 20;
const LOCAL_ASR: bool = cfg!(feature = "local-asr");
// install.sh uses the suffix to keep the selected build on a reinstall.
const RECEIPT_SUFFIX: &str = if LOCAL_ASR { "  local-asr" } else { "" };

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
        .filter_map(|r| Version::parse(r.tag_name.strip_prefix("tdotme-v")?).ok())
        .filter(|v| v.pre.is_empty() && v.build.is_empty())
        .max()
}

async fn metadata(mut response: Response) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= METADATA_LIMIT - body.len(),
            "release metadata too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn check(client: &Client) -> Result<Option<Version>> {
    let response = client
        .get(RELEASES)
        .header("User-Agent", concat!("tdotme/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?;
    Ok(newest(serde_json::from_slice(&metadata(response).await?)?))
}

#[derive(Default)]
pub(crate) struct Versions {
    cache: RwLock<Option<(Instant, Value)>>,
    refresh: Mutex<()>,
}
impl Versions {
    pub async fn status(&self, app: &App, refresh: bool) -> Value {
        let mode = app.config.get("TG_UPDATE_CHECK").unwrap_or("manual");
        let mut result = json!({"current":CURRENT,"mode":mode,"status":"unchecked"});
        if mode == "off" {
            result["status"] = json!("disabled");
            return result;
        }
        // Only callers requesting a refresh wait for GitHub. Normal health
        // reads always use the most recent snapshot, even during a refresh.
        let _refresh = if refresh {
            Some(self.refresh.lock().await)
        } else {
            None
        };
        if let Some((expiry, last)) = &*self.cache.read().unwrap()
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
            *self.cache.write().unwrap() =
                Some((Instant::now() + Duration::from_secs(ttl), result.clone()));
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
    ensure!(
        !cfg!(feature = "tinyasr"),
        "update TinyASR builds from source with --features tinyasr"
    );
    let platform = match OS {
        "macos" => "apple-darwin",
        "linux" if cfg!(target_env = "gnu") => "unknown-linux-gnu",
        "windows" if LOCAL_ASR => {
            anyhow::bail!("update Windows local ASR builds from source with --features local-asr")
        }
        "windows" if ARCH == "x86_64" => "pc-windows-msvc",
        _ => anyhow::bail!("no native release for this target"),
    };
    ensure!(
        matches!(ARCH, "aarch64" | "x86_64"),
        "unsupported architecture"
    );
    let name = if LOCAL_ASR { "tdotme-local" } else { "tdotme" };
    Ok(format!("{name}-{ARCH}-{platform}{EXE_SUFFIX}"))
}

fn checksum<'a>(manifest: &'a str, asset: &str) -> Result<&'a str> {
    let mut matches = manifest.lines().filter_map(|line| {
        let (hash, name) = line.split_once("  ")?;
        (name == asset).then_some(hash)
    });
    let hash = matches.next().context("missing checksum")?;
    ensure!(
        matches.next().is_none()
            && hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "invalid or duplicate checksum"
    );
    Ok(hash)
}

// A raw release can update itself without an installer. If the installer
// owns this executable, keep its uninstall receipt in sync with the upgrade.
fn installation_receipt(exe: &Path) -> Result<Option<PathBuf>> {
    let installed = format!("tdotme{}", std::env::consts::EXE_SUFFIX);
    if exe.file_name().and_then(|s| s.to_str()) != Some(&installed) {
        return Ok(None);
    }
    let receipt = exe.with_file_name(".tdotme.sha256");
    let info = match receipt.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure!(
        info.is_file()
            && info.len() == 64 + RECEIPT_SUFFIX.len() as u64
            && exe.symlink_metadata()?.is_file(),
        "invalid tdotme installation or receipt"
    );
    let mut digest = Sha256::new();
    io::copy(&mut fs::File::open(exe)?, &mut digest)?;
    ensure!(
        fs::read_to_string(&receipt)?
            == format!("{}{RECEIPT_SUFFIX}", hex::encode(digest.finalize())),
        "tdotme binary differs from its installation receipt, leaving it untouched"
    );
    Ok(Some(receipt))
}

pub async fn cli(apply: bool, changelog: bool) -> Result<()> {
    if changelog {
        print!("{CHANGELOG}");
        return Ok(());
    }
    let asset = apply.then(artifact).transpose()?;
    let client = Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(120))
        .build()?;
    let Some(latest) = check(&client).await? else {
        println!("No published tdotme releases.");
        return Ok(());
    };
    println!("tdotme {CURRENT}, latest {latest}");
    let Some(asset) = asset else {
        return Ok(());
    };
    if latest <= Version::parse(CURRENT)? {
        return Ok(());
    }
    let base = format!(
        "{}/releases/download/tdotme-v{latest}",
        env!("CARGO_PKG_REPOSITORY")
    );
    let manifest = client
        .get(format!("{base}/SHA256SUMS"))
        .send()
        .await?
        .error_for_status()?;
    let manifest = metadata(manifest).await?;
    let hash = checksum(std::str::from_utf8(&manifest)?, &asset)?;
    let mut download = client
        .get(format!("{base}/{asset}"))
        .send()
        .await?
        .error_for_status()?;
    let mut file = tempfile::NamedTempFile::new()?;
    let mut digest = Sha256::new();
    let mut total = 0usize;
    while let Some(bytes) = download.chunk().await? {
        ensure!(
            bytes.len() <= BINARY_LIMIT - total,
            "unexpected release size"
        );
        total += bytes.len();
        digest.update(&bytes);
        file.write_all(&bytes)?;
    }
    ensure!(
        total > 0 && hex::encode(digest.finalize()) == hash,
        "checksum mismatch"
    );
    file.as_file().sync_all()?;
    let verified = file.into_temp_path();
    let receipt = installation_receipt(&std::env::current_exe()?)?;
    let staged = if let Some(path) = receipt {
        let mut tmp = tempfile::NamedTempFile::new_in(
            path.parent().context("missing installation directory")?,
        )?;
        write!(tmp, "{hash}{RECEIPT_SUFFIX}")?;
        tmp.as_file().sync_all()?;
        Some((tmp, path))
    } else {
        None
    };
    self_replace::self_replace(&verified)?;
    if let Some((tmp, path)) = staged {
        tmp.persist(path)
            .context("installed the new binary but could not save its receipt")?;
    }
    println!("Installed tdotme {latest}. Restart running servers to use it.");
    Ok(())
}

#[test]
fn updater_preserves_the_compiled_speech_features() -> Result<()> {
    use std::env::consts::ARCH;
    if cfg!(feature = "tinyasr") || cfg!(all(windows, feature = "local-asr")) {
        assert!(artifact().is_err());
    } else if cfg!(windows) && ARCH == "x86_64" {
        assert_eq!(artifact()?, "tdotme-x86_64-pc-windows-msvc.exe");
    } else if matches!(ARCH, "aarch64" | "x86_64")
        && cfg!(any(
            target_os = "macos",
            all(target_os = "linux", target_env = "gnu")
        ))
    {
        let prefix = if cfg!(feature = "local-asr") {
            "tdotme-local"
        } else {
            "tdotme"
        };
        assert!(artifact()?.starts_with(&format!("{prefix}-{ARCH}-")));
    }
    Ok(())
}

#[test]
fn installer_receipt_is_optional_and_bound_to_the_binary() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let exe = dir
        .path()
        .join(format!("tdotme{}", std::env::consts::EXE_SUFFIX));
    let receipt = dir.path().join(".tdotme.sha256");
    fs::write(&exe, "original")?;
    assert_eq!(installation_receipt(&exe)?, None);
    let hash = hex::encode(Sha256::digest("original"));
    let other = if LOCAL_ASR { "" } else { "  local-asr" };
    fs::write(&receipt, format!("{hash}{other}"))?;
    assert!(installation_receipt(&exe).is_err());
    fs::write(&receipt, format!("{hash}{RECEIPT_SUFFIX}"))?;
    assert_eq!(installation_receipt(&exe)?.as_ref(), Some(&receipt));
    fs::write(&exe, "replaced")?;
    assert!(installation_receipt(&exe).is_err());
    assert_eq!(installation_receipt(&dir.path().join("tdotme-raw"))?, None);
    Ok(())
}

#[test]
fn release_checksums_must_be_unique_and_match_the_exact_filename() -> Result<()> {
    let hash = "5a".repeat(32);
    let asset = "tdotme-test";
    let valid = format!("{hash}  {asset}\n");
    let other = format!("{hash}  {asset}.exe\n");
    assert_eq!(checksum(&format!("{other}{valid}"), asset)?, hash);
    for bad in [
        other,
        valid.repeat(2),
        format!("bad  {asset}\n"),
        format!("{}  {asset}\n", "z".repeat(64)),
    ] {
        assert!(checksum(&bad, asset).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn health_reads_a_snapshot_while_refresh_is_pending() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = crate::Config::from_values(Default::default(), &dir.path().join("test.env"))?;
    let app = App::start(cfg, true).await?;
    let versions = &app.versions;
    let _refresh = versions.refresh.lock().await;
    *versions.cache.write().unwrap() = Some((Instant::now(), json!({"status":"current"})));
    let snapshot =
        tokio::time::timeout(Duration::from_secs(1), versions.status(&app, false)).await?;
    assert_eq!(snapshot["status"], "current");
    Ok(())
}

#[test]
fn ignores_unrelated_and_pre_release_tags() {
    let releases = [
        "v99.1.0",
        "tdotme-v5.0.0-rc.1",
        "tdotme-v2.0.1",
        "tdotme-v1.9.0",
    ]
    .map(|s| Release {
        tag_name: s.into(),
        prerelease: false,
        draft: false,
    });
    assert_eq!(newest(releases.into()), Some(Version::new(2, 0, 1)));
}
