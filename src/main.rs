//! r2backup command line entry point.

use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Context;
use signal_hook::consts::{SIGINT, SIGTERM};

use r2backup::cli::{self, Command, Invocation};
use r2backup::storage::r2::R2Storage;
use r2backup::{Outcome, config, crypto};

/// Exit status when something was done but deserves attention.
const EXIT_WARNINGS: u8 = 1;
/// Exit status when the command failed.
const EXIT_FAILED: u8 = 2;

/// Parses the command line, runs it and maps the result to an exit status.
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let invocation = match cli::parse(&args) {
        Ok(invocation) => invocation,
        Err(e) => {
            eprintln!("r2backup: {e:#}\n{}", cli::USAGE);
            return ExitCode::from(EXIT_FAILED);
        }
    };
    match _run(invocation) {
        Ok(outcome) if outcome.warnings.is_empty() => ExitCode::SUCCESS,
        Ok(outcome) => {
            for warning in outcome.warnings {
                eprintln!("r2backup: warning: {warning}");
            }
            ExitCode::from(EXIT_WARNINGS)
        }
        Err(e) => {
            eprintln!("r2backup: error: {e:#}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}

/// Runs local commands here and the others against R2.
fn _run(invocation: Invocation) -> anyhow::Result<Outcome> {
    let mut out = std::io::stdout().lock();
    match invocation.command {
        Command::Help => write!(out, "{}", cli::USAGE)?,
        Command::Keygen => {
            let (secret, public) = crypto::generate_identity();
            writeln!(out, "# public key: {public}\n{secret}")?;
        }
        command => {
            let config = config::load(&invocation.config)?;
            let storage = R2Storage::new(&config)?;
            let cancel = Arc::new(AtomicBool::new(false));
            // Only a backup has something to clean up; the rest just dies.
            if matches!(command, Command::Backup { .. }) {
                _watch_signals(&cancel)?;
            }
            return r2backup::run(command, &config, &storage, &cancel, &mut out);
        }
    }
    Ok(Outcome::default())
}

/// The first SIGINT or SIGTERM sets the flag, a second one exits at once.
fn _watch_signals(cancel: &Arc<AtomicBool>) -> anyhow::Result<()> {
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(
            signal,
            i32::from(EXIT_FAILED),
            cancel.clone(),
        )
        .context("cannot handle signals")?;
        signal_hook::flag::register(signal, cancel.clone()).context("cannot handle signals")?;
    }
    Ok(())
}
