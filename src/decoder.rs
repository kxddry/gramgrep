//! Shared process boundary for untrusted media. Do not pass server credentials.
use anyhow::{Context, Result};
use std::{env, process::Stdio};
use tokio::process::Command;

pub(crate) fn command(program: &str) -> Result<Command> {
    let exe = format!("{program}{}", env::consts::EXE_SUFFIX);
    let paths = env::var_os("PATH").context("FFMPEG_UNAVAILABLE: missing PATH")?;
    let executable = env::split_paths(&paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&exe))
        .find(|p| p.is_file())
        .context("FFMPEG_UNAVAILABLE: install ffmpeg and ffprobe")?;
    let mut command = Command::new(executable);
    command
        .kill_on_drop(true)
        .env_clear()
        .env("LC_ALL", "C")
        .env("OMP_NUM_THREADS", "1")
        .env("OPENBLAS_NUM_THREADS", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    #[cfg(windows)]
    for key in ["SystemRoot", "SystemDrive"] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    Ok(command)
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn child_receives_only_decoder_settings() -> Result<()> {
    let output = command("env")?.output().await?;
    assert!(output.status.success());
    let keys = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(|line| line.split('=').next().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        keys,
        ["LC_ALL", "OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS"].into()
    );
    Ok(())
}
