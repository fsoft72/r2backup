//! r2backup: encrypted tar backups streamed to Cloudflare R2.

use std::io::Write;
use std::sync::atomic::AtomicBool;

use anyhow::bail;

use crate::cli::Command;
use crate::config::Config;
use crate::storage::Storage;

pub mod backup;
pub mod cli;
pub mod config;
pub mod crypto;
pub mod manifest;
pub mod part_writer;
pub mod restore;
pub mod state;
pub mod storage;
pub mod tar;

/// Runs a command that needs the bucket, writing its output to `out`.
pub fn run(
    command: Command,
    config: &Config,
    storage: &dyn Storage,
    cancel: &AtomicBool,
    out: &mut dyn Write,
) -> anyhow::Result<Outcome> {
    let mut outcome = Outcome::default();
    match command {
        Command::Backup {
            job,
            paths,
            excludes,
            delta,
            verbose,
        } => {
            let request = backup::BackupRequest {
                job: &job,
                paths: &paths,
                excludes: &excludes,
                delta,
                verbose,
                now: chrono::Utc::now(),
                cancel,
            };
            let report = backup::run_backup(storage, config, &request)?;
            if verbose {
                let size = report.manifest.encrypted_size;
                writeln!(out, "stored {} ({size} bytes)", report.manifest.id)?;
            }
            outcome.warnings = report.warnings;
        }
        Command::List { job, json } => {
            let (manifests, unreadable) = list::load_manifests(storage, job.as_deref())?;
            if json {
                writeln!(out, "{}", serde_json::to_string_pretty(&manifests)?)?;
            } else {
                write!(out, "{}", list::format_table(&manifests))?;
            }
            outcome.warnings = unreadable;
        }
        Command::ListFiles { id, identity } => {
            let identity = crypto::load_identity(&identity)?;
            outcome = restore::run_list_files(storage, &id, &identity, out)?;
        }
        Command::Restore {
            id,
            identity,
            target,
            verbose,
        } => {
            let identity = crypto::load_identity(&identity)?;
            outcome = restore::run_restore(storage, &id, &identity, &target, verbose)?;
        }
        Command::Prune {
            job,
            keep_full,
            dry_run,
        } => {
            let now = chrono::Utc::now();
            let keys = prune::run_prune(storage, config, &job, keep_full, dry_run, now)?;
            if dry_run {
                for key in keys {
                    writeln!(out, "would delete {key}")?;
                }
            }
        }
        Command::Keygen | Command::Help => bail!("this command does not use the bucket"),
    }
    Ok(outcome)
}

/// What a command reports besides succeeding.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Non fatal problems; they make the exit status 1.
    pub warnings: Vec<String>,
}
pub mod list;
pub mod prune;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::storage::MemoryStorage;

    /// Runs a command on an empty bucket, returning the outcome and the output.
    fn run_on_empty(command: Command) -> (Outcome, String) {
        let state = tempfile::tempdir().unwrap();
        let config = Config {
            endpoint: String::new(),
            bucket: String::new(),
            recipients: vec![crypto::generate_identity().1],
            state_dir: state.path().to_path_buf(),
            part_size: 1024,
            access_key_id: String::new(),
            secret_access_key: String::new(),
        };
        let mut out = Vec::new();
        let storage = MemoryStorage::default();
        let outcome = run(
            command,
            &config,
            &storage,
            &AtomicBool::new(false),
            &mut out,
        )
        .unwrap();
        (outcome, String::from_utf8(out).unwrap())
    }

    #[test]
    fn list_json_of_empty_bucket() {
        let (outcome, out) = run_on_empty(Command::List {
            job: None,
            json: true,
        });
        assert!(outcome.warnings.is_empty());
        assert_eq!(out.trim(), "[]");
    }

    #[test]
    fn backup_fallback_is_a_warning_and_quiet() {
        let source = tempfile::tempdir().unwrap();
        let (outcome, out) = run_on_empty(Command::Backup {
            job: "web".into(),
            paths: vec![PathBuf::from(source.path())],
            excludes: vec![],
            delta: true,
            verbose: false,
        });
        assert_eq!(outcome.warnings.len(), 1);
        assert_eq!(out, "");
    }
}
