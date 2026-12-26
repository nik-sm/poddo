use std::{process::ExitCode, sync::Arc};

use anyhow::Context;
use clap::Parser;
use podly::{
    cli::{Cli, TopCommand, dispatch},
    output::error,
    runner::{OsHostEnv, OsPodman},
    suggest::explain,
};

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        #[cfg(not(target_os = "linux"))]
        Err(_) if std::env::args_os().nth(1).is_some_and(|arg| arg == "worker" || arg == "cluster") => {
            error(
                "workers and cluster commands need Linux. Run them there, for example with ssh HOST podly cluster status",
            );
            return ExitCode::from(2);
        }
        Err(e) => {
            if let Some(message) = explain(&e, std::env::args_os().skip(1)) {
                error(message);
                return ExitCode::from(2);
            }
            e.exit()
        }
    };
    // A pager or head can close the pipe mid-table. Use normal Unix
    // pipeline termination for clients, never for a worker or its host.
    if cli.command.as_ref().is_none_or(TopCommand::only_prints) {
        // SAFETY: single-threaded before dispatch, installing the system default.
        #[allow(unsafe_code)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL)
        };
    }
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
