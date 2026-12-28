#[cfg(test)]
mod tests;
mod voice;

use std::path::Path;

use anyhow::{Result, bail, ensure};
use tdotme::Config;

use super::{
    Serve, Setup, TOKEN,
    clients::{self, Client, Mode},
    doctor,
    profile::{self, Edit},
};

const SYNC: &str = "TG_MIRROR_SYNC_ENABLED";

trait Questions {
    fn ask(&mut self, text: &str) -> Result<String>;
    fn secret(&mut self, text: &str) -> Result<String>;

    fn confirm(&mut self, text: &str, default: bool) -> Result<bool> {
        let options = if default { "Y/n" } else { "y/N" };
        loop {
            match self
                .ask(&format!("{text} ({options}) "))?
                .to_ascii_lowercase()
                .as_str()
            {
                "" => return Ok(default),
                "yes" | "y" => return Ok(true),
                "no" | "n" => return Ok(false),
                _ => eprintln!("Please answer yes or no."),
            }
        }
    }

    fn configure(&mut self, group: &str, default: bool) -> Result<bool> {
        self.confirm(
            &format!("Would you like to configure {group} now?"),
            default,
        )
    }
}

struct Terminal;

impl Questions for Terminal {
    fn ask(&mut self, text: &str) -> Result<String> {
        profile::prompt(text)
    }

    fn secret(&mut self, text: &str) -> Result<String> {
        Ok(rpassword::prompt_password(text)?)
    }
}

fn permissions(cfg: &Config) {
    if !cfg.restricted() {
        eprintln!(
            "The client can read all cloud chats. Limit access with TELEGRAM_ALLOWED_CHAT_IDS."
        );
    }
    if cfg.tools.contains("draft") {
        eprintln!("The client can save, replace and clear Telegram drafts.");
    }
}

fn access(edit: &mut Edit<'_>, q: &mut impl Questions) -> Result<()> {
    if !q.configure("chat access and tools", false)? {
        return Ok(());
    }
    let cfg = edit.config()?;
    let tools = cfg
        .get("TELEGRAM_EXPOSED_TOOLS")
        .unwrap_or(Config::DEFAULT_TOOLS);
    eprintln!(
        "Current tools: {tools}. Both read-only presets include media inspection. Adding draft allows changing cloud drafts."
    );
    let selection = q.ask("Tools (search,messages / read-only / read-only+draft) [keep]: ")?;
    if !selection.is_empty() && selection != tools {
        ensure!(
            matches!(
                selection.as_str(),
                "search,messages" | "read-only" | "read-only+draft"
            ),
            "expected search,messages, read-only or read-only+draft"
        );
        if selection == "search,messages" {
            voice::disable_background(edit)?;
        }
        edit.set("TELEGRAM_EXPOSED_TOOLS", &selection)?;
    }
    eprintln!("A chat list applies to every account and disables SQL.");
    let chats = q.ask("Allowed chat IDs or chat:topic pairs, comma-separated [keep]: ")?;
    if !chats.is_empty()
        && cfg.get("TELEGRAM_ALLOWED_CHAT_IDS") != Some(&chats)
        && (!cfg.restricted() || q.confirm("Replace your current chat list?", false)?)
    {
        // A new allowlist could activate previously out-of-scope selectors.
        if cfg.restricted() {
            voice::disable_background(edit)?;
        }
        edit.set("TELEGRAM_ALLOWED_CHAT_IDS", &chats)?;
    }
    edit.config()?;
    Ok(())
}

fn sync(edit: &mut Edit<'_>, q: &mut impl Questions) -> Result<()> {
    if !q.configure("message synchronization", false)? {
        return Ok(());
    }
    let cfg = edit.config()?;
    eprintln!(
        "Periodic sync refreshes and prunes local history. Live updates and reads can still save messages."
    );
    let current = cfg.flag(SYNC, true);
    let enabled = q.confirm("Enable periodic sync?", current)?;
    if enabled != current {
        if !enabled {
            voice::disable_background(edit)?;
        }
        edit.set(SYNC, if enabled { "true" } else { "false" })?;
    }
    if enabled {
        let days = cfg.number("TG_MIRROR_RETENTION_DAYS", 90);
        let reply = q.ask(&format!("Days of history to keep [{days}]: "))?;
        if !reply.is_empty() {
            edit.set("TG_MIRROR_RETENTION_DAYS", &reply)?;
        }
    }
    edit.config()?;
    Ok(())
}

fn client(
    edit: &mut Edit<'_>,
    q: &mut impl Questions,
    mode: Option<Mode>,
    signed_in: bool,
) -> Result<Option<(Client, Mode)>> {
    if !q.configure("an MCP client and transport", signed_in)? {
        return Ok(None);
    }
    let cfg = edit.config()?;
    let mode = if let Some(mode) = mode {
        mode
    } else {
        let shared = cfg
            .get("MCP_TRANSPORT")
            .is_some_and(|s| s.eq_ignore_ascii_case("http"));
        let proxy = q.confirm(
            "Use a shared loopback HTTP server instead of one stdio client?",
            shared,
        )?;
        if proxy != shared {
            edit.set("MCP_TRANSPORT", if proxy { "http" } else { "stdio" })?;
        }
        if proxy { Mode::Proxy } else { Mode::Stdio }
    };
    if mode == Mode::Proxy {
        if cfg.get(TOKEN).is_none() {
            edit.set(TOKEN, &hex::encode(rand::random::<[u8; 32]>()))?;
        }
        profile::validate_proxy(&edit.config()?)?;
    }
    clients::list();
    let reply = q.ask("Client [all]: ")?;
    let client = if reply.is_empty() {
        Client::All
    } else {
        clients::parse(&reply)?
    };
    Ok(Some((client, mode)))
}

async fn save(edit: Edit<'_>, install: bool) -> Result<Config> {
    let candidate = edit.config()?;
    Serve::default().endpoint(&candidate)?;
    if install {
        #[cfg(not(feature = "local-asr"))]
        bail!(tdotme::LOCAL_ASR_UNAVAILABLE);
        #[cfg(feature = "local-asr")]
        tdotme::models::install(&candidate).await?;
    }
    edit.save()?;
    Ok(candidate)
}

pub(super) async fn run(file: &Path, args: Setup) -> Result<()> {
    setup(file, args, profile::interactive(), &mut Terminal).await
}

async fn setup(file: &Path, args: Setup, interactive: bool, q: &mut impl Questions) -> Result<()> {
    if args.list_clients {
        clients::list();
        return Ok(());
    }
    if args.disconnect.is_some() {
        return clients::change(file, None).await;
    }

    let mut edit = Edit::open(file)?;
    let cfg = edit.config()?;
    #[cfg(not(feature = "local-asr"))]
    if args.local_model.is_some() {
        bail!(tdotme::LOCAL_ASR_UNAVAILABLE);
    }
    #[cfg(feature = "local-asr")]
    if let Some(id) = args.local_model {
        voice::local(&mut edit, &cfg, &id, args.languages.as_deref())?;
        save(edit, true).await?;
        eprintln!("Local model '{id}' is ready for {}.", file.display());
        if !cfg.tools.contains("media") {
            eprintln!("The media tool is disabled. Your tool permissions are unchanged.");
        }
        return Ok(());
    }

    let wizard = interactive && args.client.is_none() && args.connect.is_none();
    let label = args
        .login
        .account
        .as_deref()
        .unwrap_or(&cfg.default_account);
    let mut signed_in = edit.exists()
        && cfg.labels.iter().any(|s| s == label)
        && cfg.session_path(label).try_exists()?;
    if !signed_in && (!wizard || q.configure("Telegram sign-in", true)?) {
        if args.connect.is_some() && !interactive {
            bail!("sign in with 'tdotme setup' before connecting a client");
        }
        let mut login = args.login;
        if wizard && !login.phone {
            login.phone = q.confirm("Sign in by phone instead of scanning a QR code?", false)?;
        }
        profile::auth(file, login).await?;
        edit = Edit::open(file)?;
        signed_in = true;
    }

    let (cfg, selected, mode) = if wizard {
        access(&mut edit, q)?;
        sync(&mut edit, q)?;
        let install = voice::configure(&mut edit, q)?;
        let client = client(&mut edit, q, args.mode, signed_in)?;
        let cfg = save(edit, install).await?;
        eprintln!(
            "Profile: {}. Restart the server to apply changes.",
            file.display()
        );
        permissions(&cfg);
        if !signed_in {
            eprintln!("Run 'tdotme auth' with this profile before starting the server.");
        }
        let Some((selected, mode)) = client else {
            return Ok(());
        };
        (cfg, selected, mode)
    } else {
        (
            edit.config()?,
            args.client.unwrap_or(Client::All),
            args.mode.unwrap_or(Mode::Stdio),
        )
    };
    if signed_in {
        doctor::check_profile(&cfg)?;
    }
    if !wizard {
        permissions(&cfg);
    }
    match mode {
        Mode::Proxy => {
            profile::validate_proxy(&cfg)?;
            eprintln!(
                "Start 'tdotme serve --transport http' with this profile before connecting clients."
            );
        }
        Mode::Stdio => eprintln!("Use one stdio client at a time for this profile."),
    }
    if args.connect.is_some()
        || (wizard
            && signed_in
            && selected == Client::Codex
            && q.confirm("Register tdotme in your Codex configuration now?", false)?)
    {
        return clients::change(file, Some(mode)).await;
    }
    clients::print(file, selected, mode)
}
