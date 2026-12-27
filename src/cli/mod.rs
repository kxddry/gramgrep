mod clients;
mod doctor;
mod profile;
mod server;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use gramforge::{Config, transport, updates};

use clients::{Client, Mode};

const HOST: &str = "127.0.0.1";
const PORT: u16 = 8765;
const TOKEN: &str = "TELEGRAM_MCP_HTTP_TOKEN";

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Start with 'gramforge setup' in a private terminal. With no command, run 'serve'.\n\nExamples:\n  gramforge auth --account work\n  gramforge config --client t3\n  gramforge serve --transport http\n  gramforge config --client codex --mode proxy"
)]
pub struct Cli {
    /// Profile to use instead of ~/.config/gramforge/.env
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
    /// Sign in, check local files and connect an MCP client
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
    /// Print instructions for one client
    #[arg(long, value_enum, group = "action")]
    client: Option<Client>,
    /// Show supported clients and registration options
    #[arg(long, group = "action")]
    list_clients: bool,
    /// Register Gramforge with the named client
    #[arg(long, group = "action", value_name = "CLIENT", value_parser = ["codex"])]
    connect: Option<String>,
    /// Remove an unchanged entry previously registered by Gramforge
    #[arg(long, group = "action", value_name = "CLIENT", value_parser = ["codex", "all"])]
    disconnect: Option<String>,
    /// Use proxy when several clients share a single HTTP server
    #[arg(long, value_enum, default_value = "stdio")]
    mode: Mode,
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
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && !value.eq_ignore_ascii_case("all")
    {
        Ok(value.to_ascii_lowercase())
    } else {
        Err("use 1–64 letters, digits or underscores, excluding the reserved name 'all'".into())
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
        ensure!(
            kind != Transport::Http || cfg.get(TOKEN).is_some(),
            "HTTP requires {TOKEN} in the profile"
        );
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
            Command::Setup(args) => profile::setup(&profile_path(env)?, args).await,
            Command::Config { client, mode } => clients::print(&profile_path(env)?, client, mode),
            Command::Proxy => {
                let cfg = profile::proxy_config(&profile_path(env)?)?;
                transport::proxy(&cfg, "").await
            }
        }
    }
}

fn profile_path(env: Option<&Path>) -> Result<PathBuf> {
    let file = env.map(Path::to_owned).unwrap_or_else(Config::default_path);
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
            vec!["gramforge", "setup", "--list-clients"],
            vec![
                "gramforge",
                "setup",
                "--connect",
                "codex",
                "--mode",
                "proxy",
            ],
            vec!["gramforge", "setup", "--disconnect", "codex"],
            vec!["gramforge", "config", "--client", "t3", "--mode", "proxy"],
            vec!["gramforge", "auth", "--account", "work", "--phone"],
            vec!["gramforge", "doctor", "--offline", "--json"],
            vec!["gramforge", "update", "--changelog"],
        ] {
            Cli::try_parse_from(args).unwrap();
        }
        for args in [
            vec!["gramforge", "update", "--apply", "--changelog"],
            vec![
                "gramforge",
                "setup",
                "--connect",
                "codex",
                "--disconnect",
                "all",
            ],
            vec!["gramforge", "setup", "--list-clients", "--connect", "codex"],
            vec!["gramforge", "serve", "--transport", "sse"],
            vec!["gramforge", "serve", "--port", "0"],
            vec!["gramforge", "serve", "--port", "65536"],
            vec!["gramforge", "stop", "--pid", "1"],
            vec!["gramforge", "proxy", "--url", "http://example.org"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn profile_option_is_global() {
        for args in [
            ["gramforge", "--env-file", "test.env", "init"],
            ["gramforge", "init", "--env-file", "test.env"],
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
            assert!(Cli::try_parse_from(["gramforge", "auth", "--account", invalid]).is_err());
        }
        assert_eq!(account("Work_2").unwrap(), "work_2");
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
            "gramforge",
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
