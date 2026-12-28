use std::{fs, path::Path, process::Command};

use anyhow::Result;

fn setup(profile: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tdotme"));
    command
        .env_clear()
        .env("PATH", profile.parent().unwrap())
        .arg("--env-file")
        .arg(profile)
        .arg("setup");
    command
}

#[test]
fn local_install_is_an_explicit_standalone_action() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("config/.env");
    for args in [
        &["--languages", "ru,en"][..],
        &["--local-model"],
        &["--local-model", "parakeet_v3", "--phone"],
        &["--local-model", "parakeet_v3", "--account", "work"],
        &["--local-model", "parakeet_v3", "--mode", "proxy"],
        &["--local-model", "parakeet_v3", "--list-clients"],
        &["--local-model", "parakeet_v3", "--client", "t3"],
        &["--local-model", "parakeet_v3", "--connect", "codex"],
        &["--local-model", "parakeet_v3", "--disconnect", "codex"],
    ] {
        let output = setup(&profile).args(args).output()?;
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    let clients = setup(&profile).arg("--list-clients").output()?;
    assert!(clients.status.success());
    assert!(String::from_utf8(clients.stdout)?.contains("codex"));
    let setup = setup(&profile).output()?;
    assert!(!setup.status.success());
    assert!(String::from_utf8(setup.stderr)?.contains("private terminal"));
    assert!(dir.path().read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn client_instructions_remain_noninteractive_for_an_existing_session() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("config.env");
    let original = "TELEGRAM_API_ID=123\nTELEGRAM_MCP_HTTP_TOKEN=synthetic-secret\n";
    fs::write(&profile, original)?;
    let sessions = dir.path().join("data/sessions");
    fs::create_dir_all(&sessions)?;
    let session = sessions.join("default.session");
    fs::write(&session, "synthetic-session")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&session, fs::Permissions::from_mode(0o600))?;
    }
    // Simulate the session being held by a server. Doctor must leave it alone.
    let lock = fs::File::options().read(true).write(true).open(session)?;
    lock.try_lock()?;
    for (mode, first_arg) in [("stdio", "serve"), ("proxy", "proxy")] {
        let output = setup(&profile)
            .args(["--client", "t3", "--mode", mode])
            .output()?;
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(!stdout.contains("synthetic-") && !stderr.contains("synthetic-"));
        let config: serde_json::Value = serde_json::from_str(&stdout)?;
        assert_eq!(config["mcpServers"]["tdotme"]["args"][0], first_arg);
        assert_eq!(fs::read_to_string(&profile)?, original);
    }
    Ok(())
}

#[test]
fn rejects_unknown_or_incompatible_models_before_installation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("config/.env");
    for (model, languages) in [
        ("../parakeet_v3", "auto"),
        ("parakeet_v3\nTELEGRAM_EXPOSED_TOOLS=all", "en"),
        ("parakeet_unified_en", "ru,en"),
        ("parakeet_v3", ""),
        ("parakeet_v3", "ru,ru"),
        ("parakeet_v3", "ru\nTG_MIRROR_AUTO_STT=default:123"),
    ] {
        let output = setup(&profile)
            .args(["--local-model", model, "--languages", languages])
            .output()?;
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr)?;
        assert!(
            !error.contains("ffmpeg") && !error.contains("terminal"),
            "{error}"
        );
    }
    assert!(dir.path().read_dir()?.next().is_none());
    Ok(())
}

#[test]
fn unavailable_local_speech_never_commits_or_opens_a_session() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("test.env");
    let original = "# legacy external background recognition\n\
        TELEGRAM_TRANSCRIBE_OPENAI_API_KEY=synthetic-secret\n\
        TELEGRAM_MCP_HTTP_TOKEN=synthetic-token\n\
        TG_MIRROR_AUTO_STT=default:42\n\
        TELEGRAM_ALLOWED_CHAT_IDS=42\n";
    for existing in [false, true] {
        if existing {
            fs::write(&profile, original)?;
        }
        let output = setup(&profile)
            .env("TELEGRAM_TRANSCRIBE_PROVIDER", "invalid-override")
            .env("TG_DATA_DIR", "ignored")
            .args(["--local-model", "parakeet_v3", "--languages", "ru,en"])
            .output()?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr)?;
        if cfg!(feature = "local-asr") {
            assert!(error.contains("ffmpeg"), "{error}");
        } else {
            assert!(error.contains("LOCAL_ASR_UNAVAILABLE"), "{error}");
        }
        assert!(!error.contains("synthetic-") && !error.contains("terminal"));
        assert_eq!(dir.path().read_dir()?.count(), usize::from(existing));
        if existing {
            assert_eq!(fs::read_to_string(&profile)?, original);
        }
    }
    Ok(())
}

#[test]
fn invalid_profile_does_not_disclose_a_secret() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let profile = dir.path().join("test.env");
    let original = "TELEGRAM_TRANSCRIBE_OPENAI_API_KEY=\"synthetic-secret";
    fs::write(&profile, original)?;
    let output = setup(&profile)
        .args(["--local-model", "parakeet_v3"])
        .output()?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8(output.stderr)?.contains("synthetic-secret"));
    assert_eq!(fs::read_to_string(profile)?, original);
    Ok(())
}

#[cfg(unix)]
#[test]
fn installation_rejects_linked_profiles_before_invoking_the_installer() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let real = dir.path().join("real.env");
    fs::write(&real, "TG_DATA_DIR=./protected")?;
    let link = dir.path().join("link.env");
    symlink(&real, &link)?;
    let parent = dir.path().join("alias");
    symlink(dir.path(), &parent)?;
    for file in [link, parent.join("real.env")] {
        let output = setup(&file)
            .args(["--local-model", "parakeet_v3"])
            .output()?;
        assert!(!output.status.success());
        assert!(!String::from_utf8(output.stderr)?.contains("ffmpeg"));
    }
    assert_eq!(fs::read_to_string(real)?, "TG_DATA_DIR=./protected");
    assert!(!dir.path().join("protected").exists());
    Ok(())
}
