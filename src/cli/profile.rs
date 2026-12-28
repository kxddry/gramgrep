use std::{
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use tdotme::{Config, session, transport};
use tempfile::NamedTempFile;

use super::{
    Login, Setup, TOKEN,
    clients::{self, Client, Mode},
    doctor,
};

pub(super) fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir)?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "expected a real directory at {}",
        dir.display()
    );
    Ok(())
}

pub(super) fn lock_file(file: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    if file.is_symlink() {
        return Err(io::Error::other("refusing a linked lock file"));
    }
    let file = options.open(file)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("expected a regular lock file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other("refusing a shared lock file"));
        }
    }
    Ok(file)
}

fn current(file: &Path) -> Result<Option<String>> {
    match file.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "expected a regular profile at {}",
                file.display()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(meta.nlink() == 1, "refusing a hard-linked profile");
            }
            Ok(Some(fs::read_to_string(file)?))
        }
    }
}

fn template() -> String {
    let token = hex::encode(rand::random::<[u8; 32]>());
    format!(
        "# tdotme • keep this file private. Get API credentials at https://my.telegram.org/apps
# Run tdotme auth to enter them securely, or fill in the following keys.
# TELEGRAM_API_ID=
# TELEGRAM_API_HASH=
# TELEGRAM_EXPECTED_USERNAME=
# TELEGRAM_ALLOWED_CHAT_IDS=
# Set read-only to disable saving and clearing Telegram drafts.
TELEGRAM_EXPOSED_TOOLS={}
TG_DATA_DIR=./data

# For shared access use tdotme serve --transport http and tdotme proxy.
MCP_HOST={}
MCP_PORT={}
{TOKEN}={token}
",
        Config::DEFAULT_TOOLS,
        super::HOST,
        super::PORT
    )
}

fn stage(file: &Path, content: &str) -> Result<NamedTempFile> {
    let dir = file.parent().context("missing profile directory")?;
    private_dir(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

fn publish(file: &Path, before: Option<&str>, tmp: NamedTempFile) -> Result<()> {
    if before.is_some() {
        ensure!(
            current(file)?.as_deref() == before,
            "profile changed during sign-in, leaving it untouched"
        );
        tmp.persist(file).context("could not save the profile")?;
    } else {
        tmp.persist_noclobber(file)
            .context("could not create the profile without overwriting existing files")?;
    }
    Ok(())
}

pub(super) fn write_new(file: &Path, content: &str) -> Result<()> {
    publish(file, None, stage(file, content)?)
}

pub(super) fn init(file: &Path) -> Result<()> {
    ensure!(
        current(file)?.is_none(),
        "profile already exists, use 'tdotme auth' to sign in"
    );
    write_new(file, &template())?;
    println!(
        "Created {}. Run 'tdotme auth' with this profile to sign in.",
        file.display()
    );
    Ok(())
}

fn append(content: &mut String, key: &str, value: &str) {
    if !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&format!("{key}={value}\n"));
}

fn add_account(content: &mut String, cfg: &Config, label: &str) -> Result<()> {
    if cfg.labels.iter().any(|name| name == label) {
        return Ok(());
    }
    // A profile with no explicit session keys implicitly has a default session.
    // Adding the first named account must not make an existing session disappear.
    let implicit = cfg.default_account == "default" && cfg.get("TELEGRAM_SESSION_NAME").is_none();
    let keep_default = !implicit
        || cfg.session_path("default").try_exists()?
        || cfg.get("TG_DEFAULT_ACCOUNT").is_some();
    if implicit && keep_default {
        append(content, "TELEGRAM_SESSION_NAME", "default");
    }
    if cfg.get("TG_DEFAULT_ACCOUNT").is_none() && keep_default {
        append(content, "TG_DEFAULT_ACCOUNT", &cfg.default_account);
    }
    let key = if label == "default" {
        "TELEGRAM_SESSION_NAME".to_owned()
    } else {
        format!("TELEGRAM_SESSION_NAME_{}", label.to_ascii_uppercase())
    };
    append(content, &key, label);
    Ok(())
}

fn prompt(text: &str) -> Result<String> {
    eprint!("{text}");
    io::stderr().flush()?;
    let mut line = String::new();
    ensure!(io::stdin().read_line(&mut line)? > 0, "input closed");
    Ok(line.trim().to_owned())
}

fn credentials(content: &mut String, cfg: &Config, label: &str) -> Result<()> {
    let id_key = format!("TELEGRAM_API_ID_{}", label.to_ascii_uppercase());
    if cfg.api_id(label).is_err() || cfg.api_hash(label).is_err() {
        eprintln!(
            "Create an application at https://my.telegram.org/apps and enter its credentials."
        );
    }
    if cfg.api_id(label).is_err() {
        let id = prompt("API ID: ")?;
        ensure!(
            id.parse::<i32>().is_ok_and(|id| id > 0),
            "expected a positive API ID"
        );
        // An invalid per-account override shadows the shared API ID.
        let key = if label != "default" && cfg.get(&id_key).is_some() {
            &id_key
        } else {
            "TELEGRAM_API_ID"
        };
        append(content, key, &id);
    }
    if cfg.api_hash(label).is_err() {
        let hash = rpassword::prompt_password("API hash (hidden): ")?;
        ensure!(
            hash.len() == 32 && hash.bytes().all(|c| c.is_ascii_hexdigit()),
            "expected a 32-digit hexadecimal API hash"
        );
        append(content, "TELEGRAM_API_HASH", &hash);
    }
    Ok(())
}

fn interactive() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

pub(super) async fn auth(file: &Path, login: Login) -> Result<()> {
    ensure!(
        interactive(),
        "run 'tdotme auth' in a private terminal to sign in"
    );
    private_dir(file.parent().context("missing profile directory")?)?;
    let before = current(file)?;
    let mut contents = before.clone().unwrap_or_else(template);
    let cfg = Config::from_profile_str(&contents, file)?;
    let label = login.account.as_deref().unwrap_or(&cfg.default_account);
    eprintln!("Signing in to '{label}' using {}.", file.display());
    add_account(&mut contents, &cfg, label)?;
    credentials(&mut contents, &cfg, label)?;
    // Keep newly entered credentials in memory until login completes. Ctrl+C
    // during a QR or password prompt must not leave a partial profile on disk.
    let candidate = Config::from_profile_str(&contents, file)?;
    ensure!(
        candidate.labels.iter().any(|s| s == label),
        "account missing from the new profile"
    );
    let phone = if login.phone {
        let number = rpassword::prompt_password("Phone with country code (hidden): ")?;
        ensure!(
            !number.trim().is_empty(),
            "enter a phone number including the country code"
        );
        Some(number)
    } else {
        eprintln!("Keep the sign-in QR code private.");
        None
    };
    session::login(&candidate, label, phone.as_deref()).await?;
    if before.as_deref() != Some(contents.as_str()) {
        publish(file, before.as_deref(), stage(file, &contents)?)?;
    }
    eprintln!("Signed in to '{label}'.");
    Ok(())
}

// The proxy's token and target must come from the same trusted file. Client
// process variables must not redirect a bearer token to a different port.
pub(super) fn proxy_config(file: &Path) -> Result<Config> {
    let cfg = Config::profile(file)?;
    transport::validate_http_token(&cfg)?;
    ensure!(
        cfg.get("MCP_HOST")
            .is_none_or(|host| matches!(host, "127.0.0.1" | "::1" | "[::1]")
                || host.eq_ignore_ascii_case("localhost")),
        "proxy requires a loopback MCP_HOST"
    );
    Ok(cfg)
}

pub(super) async fn setup(file: &Path, args: Setup) -> Result<()> {
    if args.list_clients {
        clients::list();
        return Ok(());
    }
    if args.disconnect.is_some() {
        return clients::change(file, None).await;
    }
    let existing = current(file)?.is_some();
    let sign_in = if existing {
        let cfg = Config::profile(file)?;
        let label = args
            .login
            .account
            .as_deref()
            .unwrap_or(&cfg.default_account);
        !cfg.labels.iter().any(|s| s == label) || !cfg.session_path(label).try_exists()?
    } else {
        true
    };
    if sign_in {
        if args.connect.is_some() && !interactive() {
            bail!("sign in with 'tdotme setup' before connecting a client");
        }
        auth(file, args.login).await?;
    }
    let cfg = Config::profile(file)?;
    doctor::check_profile(&cfg)?;
    if !cfg.restricted() {
        eprintln!(
            "The client can read all cloud chats. Limit access with TELEGRAM_ALLOWED_CHAT_IDS."
        );
    }
    if cfg.tools.contains("draft") {
        eprintln!("The client can save, replace and clear Telegram drafts.");
    }
    match args.mode {
        Mode::Proxy => {
            proxy_config(file)?;
            eprintln!(
                "Start 'tdotme serve --transport http' with this profile before connecting clients."
            );
        }
        Mode::Stdio => eprintln!("Use one stdio client at a time for this profile."),
    }
    if args.connect.is_some() {
        return clients::change(file, Some(args.mode)).await;
    }
    let client = match args.client {
        Some(client) => client,
        None if interactive() => {
            clients::list();
            let reply = prompt("Client [all]: ")?;
            if reply.is_empty() {
                Client::All
            } else {
                let selected = clients::parse(&reply)?;
                if selected == Client::Codex {
                    let reply = prompt("Register tdotme in your Codex configuration now? [y/N] ")?;
                    if matches!(reply.to_ascii_lowercase().as_str(), "y" | "yes") {
                        return clients::change(file, Some(args.mode)).await;
                    }
                }
                selected
            }
        }
        None => Client::All,
    };
    clients::print(file, client, args.mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_is_private_offline_and_never_overwrites() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("profile/.env");
        init(&file)?;
        let initial = current(&file)?;
        assert!(init(&file).is_err());
        assert_eq!(current(&file)?, initial);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
            assert_eq!(file.parent().unwrap().metadata()?.mode() & 0o777, 0o700);
        }
        let cfg = proxy_config(&file)?;
        assert_eq!(cfg.get(TOKEN).unwrap().len(), 64);
        assert_eq!(cfg.get("TELEGRAM_EXPOSED_TOOLS"), Some("read-only+draft"));
        assert!(cfg.tools.contains("draft"));
        assert!(!cfg.tools.contains("send"));
        assert!(!cfg.data_dir.exists());
        Ok(())
    }

    #[test]
    fn sign_in_preserves_intervening_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("profile.env");
        let tmp = stage(&file, "candidate")?;
        fs::write(&file, "changed")?;
        assert!(publish(&file, None, tmp).is_err());
        assert!(publish(&file, Some("original"), stage(&file, "candidate")?).is_err());
        assert_eq!(fs::read_to_string(file)?, "changed");
        Ok(())
    }

    #[test]
    fn new_label_reuses_credentials_and_preserves_existing_default() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("profile.env");
        let mut contents = String::from(
            "# existing\nTELEGRAM_API_ID=123\nTELEGRAM_API_HASH=test\nTELEGRAM_SESSION_NAME_WORK=custom",
        );
        fs::write(&file, &contents)?;
        let cfg = Config::profile(&file)?;
        add_account(&mut contents, &cfg, "family")?;
        assert!(contents.starts_with("# existing\n"));
        assert!(contents.contains("TELEGRAM_SESSION_NAME_FAMILY=family\n"));
        fs::write(&file, contents)?;
        let amended = Config::profile(&file)?;
        assert_eq!(amended.default_account, "work");
        assert_eq!(cfg.session_path("work"), amended.session_path("work"));
        assert_eq!(amended.api_id("family")?, 123);
        assert_eq!(amended.api_hash("family")?, "test");
        Ok(())
    }

    #[test]
    fn proxy_needs_a_trusted_loopback_profile() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("profile.env");
        for bad in [
            "",
            "MCP_HOST=127.0.0.1",
            "MCP_HOST=10.0.0.1\nTELEGRAM_MCP_HTTP_TOKEN=test",
            "MCP_PORT=65536\nTELEGRAM_MCP_HTTP_TOKEN=test",
            "TELEGRAM_MCP_HTTP_TOKEN=bad,token",
        ] {
            fs::write(&file, bad)?;
            assert!(proxy_config(&file).is_err());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_profiles_and_control_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("profile.env");
        let target = dir.path().join("other");
        fs::write(&target, "preserve")?;
        std::os::unix::fs::symlink(&target, &file)?;
        assert!(init(&file).is_err());
        assert!(lock_file(&file, true).is_err());
        assert_eq!(fs::read_to_string(target)?, "preserve");
        Ok(())
    }
}
