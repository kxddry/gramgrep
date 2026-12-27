mod cli;

use std::{io, process::ExitCode, time::Duration};

use anyhow::Result;
use clap::Parser;

fn main() -> ExitCode {
    let args = cli::Cli::parse();
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gramforge: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: cli::Cli) -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(format!("warn,gramforge={}", args.log_level))
        .with_ansi(false)
        .init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(args.run());
    // Tokio's blocking stdin reader may still be waiting for a client to close its pipe.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}
