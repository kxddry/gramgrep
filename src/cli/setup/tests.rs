use std::fs;

use super::*;
use crate::cli::{Cli, Command};
use clap::Parser;

struct Answers<'a> {
    replies: &'a [&'a str],
    key: Option<&'a str>,
}

impl Questions for Answers<'_> {
    fn ask(&mut self, text: &str) -> Result<String> {
        assert!(!text.contains("synthetic-secret"));
        let Some((reply, rest)) = self.replies.split_first() else {
            panic!("unexpected question: {text}");
        };
        self.replies = rest;
        Ok((*reply).into())
    }

    fn secret(&mut self, text: &str) -> Result<String> {
        assert!(text.contains("hidden") && !text.contains("synthetic-secret"));
        Ok(self
            .key
            .take()
            .expect("unexpected credential prompt")
            .into())
    }
}

async fn wizard(file: &Path, replies: &[&str], key: Option<&str>) -> Result<Config> {
    let Some(Command::Setup(args)) = Cli::try_parse_from(["tdotme", "setup"])?.command else {
        unreachable!()
    };
    let mut q = Answers { replies, key };
    setup(file, args, true, &mut q).await?;
    assert!(q.replies.is_empty() && q.key.is_none());
    Config::profile(file)
}

const LEGACY: &str = "# preserved\n\
    TELEGRAM_TRANSCRIBE_OPENAI_API_KEY=synthetic-secret\n\
    TELEGRAM_TRANSCRIBE_ON_READ=true\n\
    TG_MIRROR_AUTO_STT=default:41\n\
    export TG_MIRROR_AUTO_STT = 'default:42'\n\
    TELEGRAM_ALLOWED_CHAT_IDS=42\n\
    TELEGRAM_EXPOSED_TOOLS=read-only";

#[tokio::test]
async fn setup_recovers_a_profile_from_a_different_build() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    fs::write(
        &file,
        "TELEGRAM_TRANSCRIBE_PROVIDER=local\nTELEGRAM_TRANSCRIBE_LOCAL_MODEL=tinyasr\nTELEGRAM_TRANSCRIBE_LANGUAGES=ru,en\n",
    )?;
    let cfg = Config::profile(&file)?;
    if !cfg!(feature = "tinyasr") {
        assert!(tdotme::App::start(cfg.clone(), true).await.is_err());
    }
    #[cfg(feature = "local-asr")]
    {
        let mut edit = Edit::open(&file)?;
        voice::local(&mut edit, &cfg, "parakeet_v3", None)?;
        assert_eq!(
            edit.config()?.get("TELEGRAM_TRANSCRIBE_LOCAL_MODEL"),
            Some("parakeet_v3")
        );
    }
    let cfg = wizard(&file, &["n", "", "", "y", "off", ""], None).await?;
    assert_eq!(cfg.speech_provider(), "off");
    Ok(())
}

#[tokio::test]
async fn deferred_login_can_configure_premium_and_keep_the_profile() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config/.env");
    let cfg = wizard(&file, &["n", "", "", "y", "telegram", "", ""], None).await?;
    assert_eq!(cfg.speech_provider(), "off");
    assert!(cfg.flag("TELEGRAM_TRANSCRIBE_ON_READ", false));
    assert!(cfg.get("TG_MIRROR_AUTO_STT").is_none());
    assert!(cfg.api_id("default").is_err());
    assert!(!cfg.data_dir.exists());
    let initial = fs::read(&file)?;
    wizard(&file, &["n", "", "", "", ""], None).await?;
    assert_eq!(fs::read(&file)?, initial);
    Ok(())
}

#[cfg(feature = "local-asr")]
#[tokio::test]
async fn local_choice_requires_explicit_install_and_fresh_background_consent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    fs::write(&file, LEGACY)?;
    wizard(
        &file,
        &["n", "", "", "y", "local", "ru,en", "parakeet_v3", "", ""],
        None,
    )
    .await?;
    assert_eq!(fs::read_to_string(&file)?, LEGACY);
    let mut edit = Edit::open(&file)?;
    let mut q = Answers {
        replies: &["y", "local", "ru,en", "parakeet_v3", "yes", ""],
        key: None,
    };
    assert!(voice::configure(&mut edit, &mut q)?);
    let cfg = edit.config()?;
    assert_eq!(cfg.speech_provider(), "local");
    assert_eq!(cfg.get("TELEGRAM_TRANSCRIBE_LANGUAGES"), Some("ru,en"));
    assert_eq!(
        cfg.get("TELEGRAM_TRANSCRIBE_LOCAL_MODEL"),
        Some("parakeet_v3")
    );
    assert!(!cfg.flag("TELEGRAM_TRANSCRIBE_ON_READ", false));
    assert!(cfg.get("TG_MIRROR_AUTO_STT").is_none());
    assert!(cfg.restricted() && !cfg.allow_download && !cfg.tools.contains("draft"));
    assert_eq!(fs::read_to_string(&file)?, LEGACY);
    Ok(())
}

#[tokio::test]
async fn off_removes_shadowed_rules_but_keeps_unrelated_records() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    let extra = "NOTE=\"line one\nTG_MIRROR_AUTO_STT=literal\nline three\"\n";
    fs::write(&file, format!("{extra}{LEGACY}"))?;
    let cfg = wizard(&file, &["n", "", "", "y", "off", ""], None).await?;
    assert_eq!(cfg.speech_provider(), "off");
    assert!(!cfg.flag("TELEGRAM_TRANSCRIBE_ON_READ", false));
    assert!(cfg.get("TG_MIRROR_AUTO_STT").is_none());
    let saved = fs::read_to_string(&file)?;
    assert!(saved.starts_with(&format!("{extra}# preserved\n")));
    assert!(!saved.contains("default:"));
    assert_eq!(cfg.get("TELEGRAM_ALLOWED_CHAT_IDS"), Some("42"));
    Ok(())
}

#[tokio::test]
async fn new_endpoint_requires_a_new_hidden_key_and_drops_upload_rules() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    fs::write(&file, LEGACY)?;
    let answers = [
        "n",
        "",
        "",
        "y",
        "external",
        "https://example.org/v1",
        "",
        "",
        "",
    ];
    for bad in ["", "synthetic-secret", "a\nTELEGRAM_EXPOSED_TOOLS=all"] {
        assert!(wizard(&file, &answers, Some(bad)).await.is_err());
        assert_eq!(fs::read_to_string(&file)?, LEGACY);
    }
    let new_key = "#literal$HOME";
    let cfg = wizard(&file, &answers, Some(new_key)).await?;
    assert_eq!(cfg.speech_provider(), "external");
    assert_eq!(cfg.get("TELEGRAM_TRANSCRIBE_OPENAI_API_KEY"), Some(new_key));
    assert_eq!(
        cfg.get("TELEGRAM_TRANSCRIBE_OPENAI_URL"),
        Some("https://example.org/v1")
    );
    assert!(cfg.get("TG_MIRROR_AUTO_STT").is_none());
    assert!(!fs::read_to_string(&file)?.contains("synthetic-secret"));
    Ok(())
}

#[tokio::test]
async fn background_needs_an_exact_selector_and_stops_with_sync() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    for bad in ["default:*", "missing:42", "default:042", "default:42:0"] {
        let replies = ["n", "", "", "y", "telegram", "y", bad, ""];
        assert!(wizard(&file, &replies, None).await.is_err());
        assert!(!file.exists());
    }
    let replies = ["n", "", "", "y", "telegram", "y", "default:42:1", ""];
    let cfg = wizard(&file, &replies, None).await?;
    assert_eq!(cfg.get("TG_MIRROR_AUTO_STT_PROVIDER"), Some("telegram"));
    assert_eq!(cfg.get("TG_MIRROR_AUTO_STT"), Some("default:42:1"));
    let cfg = wizard(&file, &["n", "", "y", "n", "", ""], None).await?;
    assert!(!cfg.flag(SYNC, true));
    assert!(cfg.get("TG_MIRROR_AUTO_STT").is_none());
    Ok(())
}

#[tokio::test]
async fn voice_never_expands_a_restricted_tool_set() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    let replies = [
        "n",
        "y",
        "search,messages",
        "42:1",
        "y",
        "n",
        "y",
        "external",
        "",
        "",
        "",
    ];
    let cfg = wizard(&file, &replies, Some("synthetic-secret")).await?;
    assert!(cfg.allows(42, Some(1)) && !cfg.allows(42, None));
    assert!(!cfg.tools.contains("media") && !cfg.tools.contains("send"));
    assert!(!cfg.flag(SYNC, true));
    assert_eq!(cfg.speech_provider(), "external");
    assert!(!cfg.flag("TELEGRAM_TRANSCRIBE_ON_READ", false));
    assert!(cfg.get("TG_MIRROR_AUTO_STT").is_none());
    Ok(())
}

#[cfg(feature = "local-asr")]
#[test]
fn local_background_only_uses_newly_entered_selectors() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    fs::write(&file, LEGACY)?;
    let mut edit = Edit::open(&file)?;
    let mut q = Answers {
        replies: &["y", "local", "en", "", "y", "y", "default:42:7"],
        key: None,
    };
    assert!(voice::configure(&mut edit, &mut q)?);
    let cfg = edit.config()?;
    assert_eq!(
        cfg.get("TELEGRAM_TRANSCRIBE_LOCAL_MODEL"),
        Some("parakeet_unified_en")
    );
    assert_eq!(cfg.get("TG_MIRROR_AUTO_STT_PROVIDER"), Some("local"));
    assert_eq!(cfg.get("TG_MIRROR_AUTO_STT"), Some("default:42:7"));
    voice::local(&mut edit, &cfg, "parakeet_v3", None)?;
    let cfg = edit.config()?;
    assert_eq!(cfg.get("TG_MIRROR_AUTO_STT"), Some("default:42:7"));
    assert_eq!(cfg.get("TELEGRAM_TRANSCRIBE_LANGUAGES"), Some("en"));
    Ok(())
}

#[tokio::test]
async fn proxy_selection_keeps_the_same_token_on_repeat() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.env");
    fs::write(&file, "TELEGRAM_EXPOSED_TOOLS=search,messages")?;
    let cfg = wizard(&file, &["n", "", "", "", "y", "y", "t3"], None).await?;
    assert_eq!(cfg.get("MCP_TRANSPORT"), Some("http"));
    let token = cfg.get(TOKEN).unwrap();
    assert_eq!(token.len(), 64);
    let cfg = wizard(&file, &["n", "", "", "", "y", "", "t3"], None).await?;
    assert_eq!(cfg.get(TOKEN), Some(token));
    assert!(!cfg.tools.contains("media"));
    assert!(!cfg.data_dir.exists());
    Ok(())
}
