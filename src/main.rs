use std::{process::ExitCode, sync::Arc};

use anyhow::Context;
use clap::Parser;
use poddo::{
    cli::{Cli, dispatch},
    output::error,
    runner::{OsHostEnv, OsPodman},
};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = std::env::current_dir()
        .context("cannot determine working directory")
        .and_then(|cwd| dispatch(cli, Arc::new(OsPodman), &OsHostEnv, &cwd));
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code & 0xff).unwrap_or(1)),
        Err(e) => {
            error(format_args!("{e:#}"));
            ExitCode::from(1)
        }
    }
}
