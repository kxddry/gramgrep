mod clients;
mod doctor;
mod profile;
mod server;
mod setup;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use tdotme::{Config, transport, updates};

use clients::{Client, Mode};

const HOST: &str = "127.0.0.1";
const PORT: u16 = 8765;
const TOKEN: &str = "TELEGRAM_MCP_HTTP_TOKEN";

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Start with 'tdotme setup' in a private terminal. With no command, run 'serve'.\n\nExamples:\n  tdotme auth --account work\n  tdotme config --client t3\n  tdotme serve --transport http\n  tdotme config --client codex --mode proxy"
)]
pub struct Cli {
    /// Profile to use instead of ~/.config/tdotme/.env
    #[arg(
        long,
        global = true,
        env = "TG_ENV_FILE",
        hide_env_values = true,
        value_name = "PATH"
    )]
    env_file: Option<PathBuf>,

    /// Diagnostic verbosity on stderr
    #[arg(long, global = true, default_value = "warn", value_parser = ["error", "warn", "info", "debug", "trace"])]
    pub log_level: String,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Configure sign-in, access, sync, voice transcription and an MCP client
    Setup(Setup),
    /// Create a private profile without contacting Telegram
    Init,
    /// Sign in by QR code or phone, optionally adding another account
    Auth(Login),
    /// Print client configuration without printing credentials
    Config {
        #[arg(long, value_enum, default_value = "all")]
        client: Client,
        /// Run a dedicated server, or use proxy for one shared HTTP server
        #[arg(long, value_enum, default_value = "stdio")]
        mode: Mode,
    },
    /// Check local storage, account settings and live connectivity
    Doctor {
        /// Check files without opening Telegram sessions or migrating databases
        #[arg(long)]
        offline: bool,
        /// Emit a machine-readable report
        #[arg(long)]
        json: bool,
    },
    /// Start the MCP server (stdio by default)
    Serve(Serve),
    /// Bridge stdio to the authenticated loopback HTTP server in the profile
    Proxy,
    /// Ask the standalone HTTP server for this data directory to shut down
    Stop,
    /// Check for a newer stable release
    Update {
        /// Install the available upgrade
        #[arg(long, conflicts_with = "changelog")]
        apply: bool,
        /// Print release notes included in this binary, offline
        #[arg(long)]
        changelog: bool,
    },
}

#[derive(Args)]
struct Setup {
    #[command(flatten)]
    login: Login,
    #[cfg_attr(not(feature = "local-asr"), arg(hide = true))]
    /// Install and verify a local speech model without signing in (requires ffmpeg)
    #[arg(long, group = "action", value_name = "ID", conflicts_with_all = ["account", "phone", "mode"])]
    local_model: Option<String>,
    #[cfg_attr(not(feature = "local-asr"), arg(hide = true))]
    /// Expected speech languages, e.g. ru,en or auto (default: keep the profile or auto)
    #[arg(long, requires = "local_model", value_name = "CODES")]
    languages: Option<String>,
    /// Print instructions for one client
    #[arg(long, value_enum, group = "action")]
    client: Option<Client>,
    /// Show supported clients and registration options
    #[arg(long, group = "action")]
    list_clients: bool,
    /// Register tdotme with the named client
    #[arg(long, group = "action", value_name = "CLIENT", value_parser = ["codex"])]
    connect: Option<String>,
    /// Remove an unchanged entry previously registered by tdotme
    #[arg(long, group = "action", value_name = "CLIENT", value_parser = ["codex", "all"])]
    disconnect: Option<String>,
    /// Use proxy when several clients share a single HTTP server (default stdio)
    #[arg(long, value_enum)]
    mode: Option<Mode>,
}

#[derive(Args)]
struct Login {
    /// Account label (defaults to the profile's default account)
    #[arg(long, value_parser = account)]
    account: Option<String>,
    /// Prompt privately for a phone number instead of displaying a QR code
    #[arg(long)]
    phone: bool,
}

fn account(value: &str) -> Result<String, String> {
    if (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        && !value.eq_ignore_ascii_case("all")
    {
        Ok(value.to_ascii_lowercase())
    } else {
        Err(
            "use 1–64 letters, digits, hyphens or underscores, excluding the reserved name 'all'"
                .into(),
        )
    }
}

#[derive(Default, Args)]
struct Serve {
    /// Serve local data without connecting to Telegram
    #[arg(long)]
    offline: bool,
    /// Override MCP_TRANSPORT (default stdio)
    #[arg(long, value_enum)]
    transport: Option<Transport>,
    /// HTTP bind address (default 127.0.0.1)
    #[arg(long)]
    host: Option<String>,
    /// HTTP bind port (default 8765)
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    port: Option<u16>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

impl Serve {
    fn endpoint(&self, cfg: &Config) -> Result<(Transport, String, u16)> {
        let kind = match self.transport {
            Some(kind) => kind,
            None => Transport::from_str(cfg.get("MCP_TRANSPORT").unwrap_or("stdio"), true)
                .map_err(|_| anyhow::anyhow!("MCP_TRANSPORT must be stdio or http"))?,
        };
        let host = self
            .host
            .as_deref()
            .or_else(|| cfg.get("MCP_HOST"))
            .unwrap_or(HOST);
        let port = self
            .port
            .unwrap_or(cfg.number("MCP_PORT", PORT.into()) as u16);
        if kind == Transport::Http {
            transport::validate_http_token(cfg)?;
            ensure!(!host.is_empty(), "expected a nonempty bind address");
        }
        // Tokio's (host, port) resolver accepts a bare IPv6 address, while
        // the HTTP proxy also accepts the URL spelling with brackets.
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .filter(|s| s.parse::<std::net::Ipv6Addr>().is_ok())
            .unwrap_or(host);
        Ok((kind, host.into(), port))
    }
}

impl Cli {
    pub async fn run(self) -> Result<()> {
        let env = self.env_file.as_deref();
        match self
            .command
            .unwrap_or_else(|| Command::Serve(Serve::default()))
        {
            Command::Update { apply, changelog } => updates::cli(apply, changelog).await,
            Command::Doctor { offline, json } => doctor::run(env, offline, json).await,
            Command::Serve(args) => server::serve(Config::load(env)?, args).await,
            Command::Stop => server::stop(&Config::load(env)?.data_dir).await,
            Command::Init => profile::init(&profile_path(env)?),
            Command::Auth(login) => profile::auth(&profile_path(env)?, login).await,
            Command::Setup(args) => setup::run(&profile_path(env)?, args).await,
            Command::Config { client, mode } => clients::print(&profile_path(env)?, client, mode),
            Command::Proxy => {
                let cfg = profile::proxy_config(&profile_path(env)?)?;
                transport::proxy(&cfg, "").await
            }
        }
    }
}

fn profile_path(env: Option<&Path>) -> Result<PathBuf> {
    let file = match env {
        Some(file) => file.to_owned(),
        None => Config::default_path()?,
    };
    std::path::absolute(file).context("cannot resolve the profile path")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_contract() {
        Cli::command().debug_assert();
        for args in [
            vec!["tdotme", "setup", "--list-clients"],
            vec!["tdotme", "setup", "--connect", "codex", "--mode", "proxy"],
            vec!["tdotme", "setup", "--disconnect", "codex"],
            vec!["tdotme", "config", "--client", "t3", "--mode", "proxy"],
            vec!["tdotme", "auth", "--account", "work", "--phone"],
            vec!["tdotme", "doctor", "--offline", "--json"],
            vec!["tdotme", "update", "--changelog"],
        ] {
            Cli::try_parse_from(args).unwrap();
        }
        for args in [
            vec!["tdotme", "update", "--apply", "--changelog"],
            vec![
                "tdotme",
                "setup",
                "--connect",
                "codex",
                "--disconnect",
                "all",
            ],
            vec!["tdotme", "setup", "--list-clients", "--connect", "codex"],
            vec!["tdotme", "serve", "--transport", "sse"],
            vec!["tdotme", "serve", "--port", "0"],
            vec!["tdotme", "serve", "--port", "65536"],
            vec!["tdotme", "stop", "--pid", "1"],
            vec!["tdotme", "proxy", "--url", "http://example.org"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn profile_option_is_global() {
        for args in [
            ["tdotme", "--env-file", "test.env", "init"],
            ["tdotme", "init", "--env-file", "test.env"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(cli.env_file.as_deref(), Some(Path::new("test.env")));
        }
    }

    #[test]
    fn validates_account_before_path_resolution() {
        for invalid in [
            "",
            "ALL",
            "a\nb",
            "../s",
            "/tmp/file",
            "file.2",
            "id=4",
            &"a".repeat(65),
        ] {
            assert!(Cli::try_parse_from(["tdotme", "auth", "--account", invalid]).is_err());
        }
        assert_eq!(account("Work_2").unwrap(), "work_2");
        assert_eq!(account("Work-2").unwrap(), "work-2");
    }

    #[test]
    fn http_checks_the_bearer_and_accepts_bracketed_ipv6() -> Result<()> {
        let file = std::path::absolute("test.env")?;
        let config = |secret: &str| {
            Config::from_values(
                [
                    ("MCP_TRANSPORT".into(), "http".into()),
                    ("MCP_HOST".into(), "[::1]".into()),
                    (TOKEN.into(), secret.into()),
                ]
                .into(),
                &file,
            )
        };
        assert!(Serve::default().endpoint(&config("bad,token")?).is_err());
        let (_, host, _) = Serve::default().endpoint(&config("synthetic-secret")?)?;
        assert_eq!(host, "::1");
        Ok(())
    }

    #[test]
    fn transport_defaults_and_cli_precedence() -> Result<()> {
        let file = std::path::absolute("test.env")?;
        let defaults = Config::from_values(Default::default(), &file)?;
        let (kind, host, port) = Serve::default().endpoint(&defaults)?;
        assert!(kind == Transport::Stdio);
        assert_eq!(host, HOST);
        assert_eq!(port, PORT);
        let args = Cli::try_parse_from([
            "tdotme",
            "serve",
            "--transport",
            "http",
            "--host",
            "::1",
            "--port",
            "9090",
            "--offline",
        ])?;
        let Some(Command::Serve(serve)) = args.command else {
            panic!()
        };
        assert!(serve.offline);
        assert!(serve.endpoint(&defaults).is_err());
        let cfg = Config::from_values(
            [
                ("MCP_TRANSPORT".into(), "stdio".into()),
                ("MCP_PORT".into(), "8000".into()),
                (TOKEN.into(), "test".into()),
            ]
            .into(),
            &file,
        )?;
        let (kind, host, port) = serve.endpoint(&cfg)?;
        assert!(kind == Transport::Http);
        assert_eq!(host, "::1");
        assert_eq!(port, 9090);
        Ok(())
    }
}
