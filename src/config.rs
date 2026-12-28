use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use grammers_client::session::types::PeerId;

use crate::catalog::{READ, WRITE};

type Env = BTreeMap<String, String>;

#[derive(Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub default_account: String,
    pub labels: Vec<String>,
    pub prefix: String,
    pub tools: BTreeSet<String>,
    pub allow_download: bool,
    pub allow_upload: bool,
    values: Env,
    allowed: BTreeSet<(i64, Option<i32>)>,
    usernames: Vec<(String, Option<i32>)>,
    resolved: tokio::sync::OnceCell<BTreeSet<(i64, Option<i32>)>>,
}

fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn account_key(key: &str, label: &str) -> String {
    if label == "default" {
        key.into()
    } else {
        format!("{key}_{}", label.to_ascii_uppercase())
    }
}

fn boolean(value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "1" | "yes" | "true" => Ok(true),
        "off" | "0" | "no" | "false" => Ok(false),
        _ => bail!("expected a boolean"),
    }
}

fn chat_id(value: &str) -> Result<i64> {
    let id = value.parse::<i64>().context("invalid Telegram chat ID")?;
    ensure!(
        id.to_string() == value && PeerId::from_bot_api_dialog_id(id).is_some(),
        "expected a signed Telegram dialog ID"
    );
    Ok(id)
}

fn topic_id(value: &str) -> Result<i32> {
    let id = value.parse::<i32>().context("invalid Telegram topic ID")?;
    ensure!(
        id > 0 && id.to_string() == value,
        "expected a positive Telegram topic ID"
    );
    Ok(id)
}

impl Config {
    pub const DEFAULT_TOOLS: &'static str = "read-only+draft";

    pub fn default_path() -> Result<PathBuf> {
        Ok(directories::BaseDirs::new()
            .context("home directory unavailable, pass --env-file PATH")?
            .home_dir()
            .join(".config/tdotme/.env"))
    }

    pub fn load(path: Option<&Path>) -> Result<Self> {
        let explicit = path
            .map(Path::to_owned)
            .or_else(|| std::env::var_os("TG_ENV_FILE").map(PathBuf::from));
        let path = match &explicit {
            Some(file) => file.clone(),
            None => Self::default_path()?,
        };
        let mut env = if explicit.is_some() || path.try_exists()? {
            Self::read_file(&path)?
        } else {
            Env::new()
        };
        for (key, value) in std::env::vars_os() {
            let Ok(key) = key.into_string() else { continue };
            if key.starts_with("TG_") || key.starts_with("TELEGRAM_") || key.starts_with("MCP_") {
                env.insert(
                    key,
                    value
                        .into_string()
                        .ok()
                        .context("invalid UTF-8 in configuration")?,
                );
            }
        }
        Self::from_values(env, &path)
    }

    // Login and proxy must use the selected profile as a single trust boundary.
    pub fn profile(file: &Path) -> Result<Self> {
        Self::from_values(Self::read_file(file)?, file)
    }

    pub fn from_profile_str(contents: &str, file: &Path) -> Result<Self> {
        Self::from_values(Self::parse(contents)?, file)
    }

    fn read_file(file: &Path) -> Result<Env> {
        let contents =
            std::fs::read_to_string(file).with_context(|| format!("opening {}", file.display()))?;
        Self::parse(&contents)
    }

    fn parse(contents: &str) -> Result<Env> {
        // A proxy endpoint and its token must come from the same profile.
        // Never expand ambient variables or include secret values in parse errors.
        let pairs = mise_dotenv::parse(contents, false, [])
            .map_err(|_| anyhow::anyhow!("invalid environment file"))?;
        Ok(pairs.into_iter().collect())
    }

    pub fn from_values(mut values: Env, file: &Path) -> Result<Self> {
        values.retain(|_, v| !v.trim().is_empty());
        let base = std::path::absolute(file)?
            .parent()
            .context("missing profile directory")?
            .to_owned();
        values.insert(
            "TG_ENV_FILE".into(),
            std::path::absolute(file)?.to_string_lossy().into_owned(),
        );
        let data_dir = base.join(values.get("TG_DATA_DIR").map_or("data", String::as_str));
        if let Some(raw) = values.get_mut("TG_AUDIT_LOG_PATH") {
            *raw = base.join(&*raw).to_string_lossy().into_owned();
        }
        let prefix = values.get("TG_TOOL_PREFIX").cloned().unwrap_or_default();
        ensure!(
            prefix.is_empty() || (prefix.len() <= 32 && valid_name(&prefix)),
            "invalid TG_TOOL_PREFIX"
        );
        let mut labels = Vec::new();
        for key in values.keys() {
            if let Some(suffix) = key.strip_prefix("TELEGRAM_SESSION_NAME_") {
                ensure!(
                    suffix != "DEFAULT" && suffix == suffix.to_ascii_uppercase(),
                    "use uppercase account suffixes and TELEGRAM_SESSION_NAME for the default account"
                );
                labels.push(suffix.to_ascii_lowercase());
            }
        }
        if labels.is_empty() || values.contains_key("TELEGRAM_SESSION_NAME") {
            labels.push("default".into());
        }
        labels.sort();
        let default_account = values
            .get("TG_DEFAULT_ACCOUNT")
            .map(|v| v.to_ascii_lowercase())
            .unwrap_or_else(|| {
                ["personal", "default"]
                    .into_iter()
                    .find(|&name| labels.iter().any(|label| label == name))
                    .unwrap_or(&labels[0])
                    .to_owned()
            });
        ensure!(
            labels.contains(&default_account),
            "unknown TG_DEFAULT_ACCOUNT"
        );
        let mut names = BTreeSet::new();
        for label in &labels {
            let name = values
                .get(&account_key("TELEGRAM_SESSION_NAME", label))
                .unwrap_or(label);
            ensure!(
                label != "all" && valid_name(label) && valid_name(name),
                "invalid account or session name"
            );
            ensure!(
                names.insert(name.to_ascii_lowercase()),
                "duplicate session path"
            );
        }
        for &key in &[
            "TG_MIRROR_SYNC_ENABLED",
            "TELEGRAM_INCLUDE_TRANSCRIPTS",
            "TELEGRAM_TRANSCRIBE_ON_READ",
            "TG_WEBHOOK_ALLOW_HTTP_LOOPBACK",
        ] {
            if let Some(raw) = values.get(key) {
                boolean(raw).context(format!("invalid {key}"))?;
            }
        }
        for &(key, min, max) in &[
            ("TG_SQL_MAX_BYTES", 1024, 16 << 20),
            ("TG_SQL_MAX_ROWS", 1, 100_000),
            ("TG_SQL_STEP_LIMIT", 1000, 100_000_000),
            ("TG_MIRROR_RETENTION_DAYS", 1, 36500),
            ("TG_MIRROR_REFRESH_SEC", 1, 86400),
            ("TG_MIRROR_DIALOG_LIMIT", 1, 1000),
            ("TG_MIRROR_BOOT_CHATS", 0, 1000),
            ("TG_MIRROR_BOOT_MSGS", 0, 1000),
            ("TELEGRAM_TOOL_TIMEOUT_SECONDS", 1, 3600),
            ("TELEGRAM_DIRECT_CONNECT_TIMEOUT", 1, 300),
            ("TELEGRAM_CONNECTION_CHECK_INTERVAL", 1, 86400),
            ("TG_WEBHOOK_TIMEOUT_SEC", 1, 300),
            ("TG_WEBHOOK_MAX_WATCHES", 1, 10000),
            ("MCP_PORT", 1, 65535),
        ] {
            if let Some(raw) = values.get(key) {
                ensure!(
                    raw.parse::<usize>().is_ok_and(|n| (min..=max).contains(&n)),
                    "invalid {key}, expected {min}..={max}"
                );
            }
        }
        let mut tools = BTreeSet::from(["health".to_owned()]);
        let spec = values
            .get("TELEGRAM_EXPOSED_TOOLS")
            .map_or(Self::DEFAULT_TOOLS, String::as_str)
            .trim();
        let mut allow_download = false;
        let mut allow_upload = false;
        for token in spec.split([',', '+']).map(str::trim) {
            match token {
                "all" => {
                    tools.extend(READ.iter().chain(WRITE).map(|name| name.to_string()));
                    allow_download = true;
                    allow_upload = true;
                }
                "read-only" => tools.extend(READ.iter().map(|name| name.to_string())),
                name if READ.contains(&name) || WRITE.contains(&name) => {
                    allow_download |= name == "media";
                    allow_upload |= name == "send";
                    tools.insert(name.into());
                }
                _ => bail!("unknown TELEGRAM_EXPOSED_TOOLS entry"),
            }
        }
        let mut allowed = BTreeSet::new();
        let mut usernames = Vec::new();
        if let Some(raw) = values.get("TELEGRAM_ALLOWED_CHAT_IDS") {
            tools.remove("sql");
            for rule in raw.split(',').map(str::trim) {
                let (peer, topic) = if let Some((peer, t)) = rule.split_once(':') {
                    (peer, Some(topic_id(t)?))
                } else {
                    (rule, None)
                };
                if let Some(name) = peer.strip_prefix('@') {
                    ensure!(valid_name(name), "invalid username in allowlist");
                    usernames.push((name.to_owned(), topic));
                } else {
                    allowed.insert((chat_id(peer)?, topic));
                }
            }
        }
        let cfg = Self {
            data_dir,
            default_account,
            labels,
            prefix,
            tools,
            values,
            allow_download,
            allow_upload,
            allowed,
            usernames,
            resolved: Default::default(),
        };
        ensure!(
            matches!(
                cfg.get("TG_UPDATE_CHECK"),
                None | Some("off" | "manual" | "daily")
            ),
            "invalid TG_UPDATE_CHECK"
        );
        ensure!(
            matches!(
                cfg.get("TELEGRAM_TRANSCRIBE_PRIORITY"),
                None | Some("telegram" | "external")
            ),
            "invalid TELEGRAM_TRANSCRIBE_PRIORITY"
        );
        match cfg.speech_provider() {
            // Setup must be able to replace a model from a different build.
            // Validate runtime availability when opening the server.
            "local" => ensure!(
                cfg.get("TELEGRAM_TRANSCRIBE_LOCAL_MODEL").is_some(),
                "select a local speech model with 'tdotme setup'"
            ),
            "external" => ensure!(
                cfg.get("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY").is_some(),
                "external speech requires a provider key"
            ),
            "off" => {}
            _ => bail!("invalid TELEGRAM_TRANSCRIBE_PROVIDER"),
        }
        if let Some(raw) = cfg.get("TELEGRAM_TRANSCRIBE_OPENAI_URL") {
            let url = url::Url::parse(raw).context("invalid speech provider URL")?;
            let local = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.to_canonical().is_loopback(),
                Some(url::Host::Domain("localhost")) => true,
                _ => false,
            };
            ensure!(
                (url.scheme() == "https" || (local && url.scheme() == "http"))
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "use an HTTPS speech endpoint or a local HTTP server without embedded credentials or query parameters"
            );
        }
        if let Some(rules) = cfg.get("TG_MIRROR_AUTO_STT") {
            let provider = cfg.get("TG_MIRROR_AUTO_STT_PROVIDER").unwrap_or("external");
            ensure!(
                cfg.tools.contains("media") && cfg.flag("TG_MIRROR_SYNC_ENABLED", true),
                "automatic transcription requires media and sync"
            );
            ensure!(
                provider == "telegram"
                    || (matches!(provider, "local" | "external")
                        && provider == cfg.speech_provider()),
                "select the same local or external provider for media and background speech, or use telegram for background speech"
            );
            for rule in rules.split(',').map(str::trim) {
                let mut fields = rule.split(':');
                let account = fields.next().unwrap_or_default();
                let chat = fields.next().unwrap_or_default();
                let topic = fields.next();
                ensure!(
                    cfg.labels.iter().any(|a| a == account) && fields.next().is_none(),
                    "invalid automatic transcription selector"
                );
                if chat == "*" {
                    ensure!(
                        provider == "telegram" && topic.is_none(),
                        "wildcard recognition requires Telegram Premium"
                    );
                } else {
                    chat_id(chat)?;
                    topic.map(topic_id).transpose()?;
                }
            }
        }
        Ok(cfg)
    }

    // Profiles predating the provider switch opted into uploads via the key.
    // An explicit choice always wins, even with an inherited environment key.
    pub fn speech_provider(&self) -> &str {
        self.get("TELEGRAM_TRANSCRIBE_PROVIDER").unwrap_or_else(|| {
            if self.get("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY").is_some() {
                "external"
            } else {
                "off"
            }
        })
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .map(|s| s.trim())
            .filter(|v| !v.is_empty())
    }
    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.get(key)
            .and_then(|v| boolean(v).ok())
            .unwrap_or(default)
    }
    pub fn number(&self, key: &str, default: usize) -> usize {
        self.get(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }
    pub fn session_path(&self, label: &str) -> PathBuf {
        let name = self
            .get(&account_key("TELEGRAM_SESSION_NAME", label))
            .unwrap_or(label);
        self.data_dir
            .join("sessions")
            .join(format!("{name}.session"))
    }
    pub fn api_id(&self, label: &str) -> Result<i32> {
        self.get(&account_key("TELEGRAM_API_ID", label))
            .or_else(|| self.get("TELEGRAM_API_ID"))
            .and_then(|v| v.parse().ok())
            .filter(|n| *n > 0)
            .context("missing or invalid TELEGRAM_API_ID")
    }
    pub fn api_hash(&self, label: &str) -> Result<&str> {
        self.get(&account_key("TELEGRAM_API_HASH", label))
            .or_else(|| self.get("TELEGRAM_API_HASH"))
            .context("missing TELEGRAM_API_HASH")
    }
    pub fn expected_username(&self, label: &str) -> Option<&str> {
        self.get(&account_key("TELEGRAM_EXPECTED_USERNAME", label))
            .map(|v| v.trim_start_matches('@'))
    }
    pub fn restricted(&self) -> bool {
        !self.allowed.is_empty() || !self.usernames.is_empty()
    }
    pub fn allows(&self, id: i64, topic: Option<i32>) -> bool {
        !self.restricted()
            || self
                .rules()
                .any(|rules| rules.contains(&(id, None)) || rules.contains(&(id, topic)))
    }
    fn rules(&self) -> impl Iterator<Item = &BTreeSet<(i64, Option<i32>)>> {
        std::iter::once(&self.allowed).chain(self.resolved.get())
    }
    pub fn visible(&self, id: i64) -> bool {
        !self.restricted()
            || self.rules().any(|rules| {
                rules
                    .range((id, None)..=(id, Some(i32::MAX)))
                    .next()
                    .is_some()
            })
    }
    pub fn require(&self, id: i64, topic: Option<i32>) -> Result<()> {
        ensure!(
            self.allows(id, topic),
            "ACCESS_DENIED: chat or topic outside the configured scope"
        );
        Ok(())
    }
    pub(crate) async fn resolve_rules(&self, account: &crate::Account) -> Result<()> {
        self.resolved
            .get_or_try_init(|| async {
                let mut allowed = BTreeSet::new();
                for (name, topic) in &self.usernames {
                    let peer = account
                        .client
                        .resolve_username(name)
                        .await?
                        .context("allowlisted Telegram username not found")?;
                    allowed.insert((
                        peer.id().bot_api_dialog_id().context("invalid peer")?,
                        *topic,
                    ));
                }
                Ok::<_, anyhow::Error>(allowed)
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn profile(contents: &str) -> Result<Config> {
        Config::from_profile_str(contents, Path::new("test.env"))
    }

    #[test]
    fn profile_never_expands_ambient_variables() -> Result<()> {
        let cfg = profile("TELEGRAM_MCP_HTTP_TOKEN=literal$HOME\nTG_DATA_DIR=\"${HOME}/data\"")?;
        assert_eq!(cfg.get("TELEGRAM_MCP_HTTP_TOKEN"), Some("literal$HOME"));
        assert_eq!(cfg.get("TG_DATA_DIR"), Some("${HOME}/data"));
        assert!(profile("MCP_PORT=$PORT").is_err());
        assert!(
            !profile("TELEGRAM_MCP_HTTP_TOKEN=\"never-print")
                .err()
                .unwrap()
                .to_string()
                .contains("never-print")
        );
        Ok(())
    }

    #[test]
    fn account_selection_is_stable_across_added_labels() -> Result<()> {
        let first = "TELEGRAM_SESSION_NAME=mine\nTELEGRAM_SESSION_NAME_ACME=work";
        assert_eq!(profile(first)?.default_account, "default");
        let personal = format!("{first}\nTELEGRAM_SESSION_NAME_PERSONAL=personal");
        assert_eq!(profile(&personal)?.default_account, "personal");
        assert_eq!(
            profile(&format!("{personal}\nTG_DEFAULT_ACCOUNT=acme"))?.default_account,
            "acme"
        );
        for key in [
            "TELEGRAM_SESSION_NAME_Work",
            "TELEGRAM_SESSION_NAME_DEFAULT",
            "TELEGRAM_SESSION_NAME_ALL",
        ] {
            assert!(profile(&format!("{key}=test")).is_err());
        }
        Ok(())
    }

    #[test]
    fn consent_requires_an_unambiguous_peer_id() {
        for value in ["+123", "0123", "123:+1", "123:01", "-0", "123:0"] {
            assert!(profile(&format!("TELEGRAM_ALLOWED_CHAT_IDS={value}")).is_err());
            assert!(
                profile(&format!(
                    "TG_MIRROR_AUTO_STT_PROVIDER=telegram\nTG_MIRROR_AUTO_STT=default:{value}"
                ))
                .is_err()
            );
        }
    }
}
