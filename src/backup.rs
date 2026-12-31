//! Creates a full or differential backup.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, Utc};

use crate::config::Config;
use crate::crypto::{PublicKey, parse_recipients};
use crate::manifest::{self, BackupType, FORMAT_VERSION, ID_TIME_FORMAT, Manifest};
use crate::part_writer::{PartWriter, Uploaded};
use crate::state::{self, FullState};
use crate::storage::Storage;
use crate::tar::{self, CreateSpec, TarProcess, TarStatus};

/// zstd compression level.
const ZSTD_LEVEL: i32 = 3;
/// Bytes moved from tar to the compressor at a time.
const CHUNK_SIZE: usize = 128 * 1024;
/// Chunks read from tar ahead of the compressor.
const CHUNKS_AHEAD: usize = 4;
/// How often the cancel flag is checked while tar is silent.
const CANCEL_POLL: Duration = Duration::from_millis(200);

/// What to back up.
pub struct BackupRequest<'a> {
    pub job: &'a str,
    pub paths: &'a [PathBuf],
    pub excludes: &'a [String],
    /// Back up only what changed since the last full backup.
    pub delta: bool,
    pub verbose: bool,
    /// Start time, which also names the backup.
    pub now: DateTime<Utc>,
    /// Set to stop the backup.
    pub cancel: &'a AtomicBool,
}

/// A finished backup.
#[derive(Debug)]
pub struct BackupReport {
    pub manifest: Manifest,
    pub warnings: Vec<String>,
}

/// Result of streaming the archive to storage.
struct Streamed {
    uploaded: Uploaded,
    uncompressed_size: u64,
    /// Warnings, not empty when some files changed while being read.
    changed: Vec<String>,
}

/// How streaming the archive ended.
enum Outcome {
    Stored(Streamed),
    /// Discarded because tar found a renamed directory.
    Renamed {
        /// Why the upload could not be aborted, if it could not.
        abort_error: Option<anyhow::Error>,
    },
}

/// Streams the requested paths to storage and records the manifest.
pub fn run_backup(
    storage: &dyn Storage,
    config: &Config,
    req: &BackupRequest,
) -> anyhow::Result<BackupReport> {
    if config.recipients.is_empty() {
        bail!("no recipients in the configuration: run keygen and add the public key");
    }
    let recipients = parse_recipients(&config.recipients)?;
    let _lock = state::lock_job(&config.state_dir, req.job)?;
    let tar_version = tar::version()?;
    let paths = tar::relative_paths(req.paths)?;
    let full_paths: Vec<String> = paths.iter().map(|p| _absolute(p)).collect();

    // Decide between delta and full.
    let mut warnings = Vec::new();
    let mut parent = None;
    if req.delta {
        match _find_parent(storage, config, req, &full_paths)? {
            Ok(found) => parent = Some(found),
            Err(reason) => warnings.push(format!("making a full backup: {reason}")),
        }
    }
    // tar works on a private snapshot file, discarded unless this is a full.
    let work = tempfile::tempdir_in(&config.state_dir)
        .with_context(|| format!("cannot write in {}", config.state_dir.display()))?;
    let snapshot = work.path().join("snapshot");
    // The state directory changes while tar runs: never archive it.
    let state_dir = config
        .state_dir
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", config.state_dir.display()))?;
    let skip = _utf8(&state_dir)?;

    let (kind, id, archive_key, streamed) = loop {
        let kind = if parent.is_some() {
            BackupType::Delta
        } else {
            BackupType::Full
        };
        let id = manifest::backup_id(req.job, req.now, kind);
        if manifest::fetch(storage, &id)?.is_some() {
            bail!("backup {id} already exists");
        }
        match &parent {
            Some((_, full_snapshot)) => {
                fs::copy(full_snapshot, &snapshot).context("cannot copy the full snapshot")?;
            }
            // A second attempt must not start from what the first one wrote.
            None if snapshot.exists() => fs::remove_file(&snapshot)?,
            None => {}
        }
        let spec = CreateSpec {
            snapshot: &snapshot,
            paths: &paths,
            excludes: req.excludes,
            skip: Some(&skip),
            verbose: req.verbose,
        };
        let archive_key = manifest::archive_key(&id);
        let streamed = _stream(
            storage,
            config,
            &archive_key,
            &spec,
            &recipients,
            req.cancel,
            parent.is_some(),
        )?;
        match streamed {
            Outcome::Stored(streamed) => break (kind, id, archive_key, streamed),
            // GNU tar cannot always restore renamed directories from a delta.
            Outcome::Renamed { abort_error } => {
                warnings.push("making a full backup: a directory was renamed".to_string());
                // A bucket lock refuses aborts. The incomplete upload is not
                // an object, so it must not prevent the full backup.
                if let Some(e) = abort_error {
                    warnings.push(format!("discarded delta upload not aborted: {e:#}"));
                }
                parent = None;
            }
        }
    };

    let mut recorded = warnings.clone();
    if !streamed.changed.is_empty() {
        // tar messages name files, so only their count goes in the manifest.
        recorded.push(format!(
            "tar reported {} changes while reading",
            streamed.changed.len()
        ));
        warnings.extend(streamed.changed);
    }
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        id: id.clone(),
        job: req.job.to_string(),
        hostname: gethostname::gethostname().to_string_lossy().into_owned(),
        backup_type: kind,
        parent_id: parent.map(|(state, _)| state.id),
        started_at: req.now,
        finished_at: Utc::now(),
        paths: full_paths,
        excludes: req.excludes.to_vec(),
        archive_key,
        encrypted_size: streamed.uploaded.size,
        uncompressed_size: streamed.uncompressed_size,
        sha256: streamed.uploaded.sha256,
        part_size: config.part_size,
        recipients: config.recipients.clone(),
        r2backup_version: env!("CARGO_PKG_VERSION").to_string(),
        tar_version,
        warnings: recorded,
    };
    _put_manifest(storage, &manifest)?;

    if kind == BackupType::Full
        && let Err(e) = _save_state(config, req, &manifest, &snapshot)
    {
        warnings.push(format!(
            "backup stored, but the next delta will not use it: {e:#}"
        ));
    }
    Ok(BackupReport { manifest, warnings })
}

/// Finds the full a delta can build on, or says why there is none.
fn _find_parent(
    storage: &dyn Storage,
    config: &Config,
    req: &BackupRequest,
    paths: &[String],
) -> anyhow::Result<Result<(FullState, PathBuf), String>> {
    let Some((full, snapshot)) = state::load_full(&config.state_dir, req.job)? else {
        return Ok(Err("no previous full backup on this machine".into()));
    };
    if manifest::fetch(storage, &full.id)?.is_none() {
        return Ok(Err(format!(
            "full backup {} is no longer in the bucket",
            full.id
        )));
    }
    let differs = [
        ("paths", _sorted(&full.paths) != _sorted(paths)),
        ("excludes", _sorted(&full.excludes) != _sorted(req.excludes)),
        (
            "recipients",
            _sorted(&full.recipients) != _sorted(&config.recipients),
        ),
    ];
    if let Some((what, _)) = differs.iter().find(|(_, changed)| *changed) {
        return Ok(Err(format!("{what} changed since {}", full.id)));
    }
    Ok(Ok((full, snapshot)))
}

/// Sorted copy, to compare lists regardless of order.
fn _sorted(list: &[String]) -> Vec<String> {
    let mut out = list.to_vec();
    out.sort();
    out
}

/// Turns a path relative to `/` back into an absolute one.
fn _absolute(relative: &str) -> String {
    match relative {
        "." => "/".to_string(),
        other => format!("/{other}"),
    }
}

/// Converts a path to text.
fn _utf8(path: &Path) -> anyhow::Result<String> {
    path.to_str()
        .map(str::to_string)
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

/// Runs tar, compresses, encrypts and uploads; aborts the upload on failure.
///
/// Returns `Outcome::Renamed`, with no object stored, when `reject_renames` is
/// set and tar found a renamed directory.
fn _stream(
    storage: &dyn Storage,
    config: &Config,
    key: &str,
    spec: &CreateSpec,
    recipients: &[PublicKey],
    cancel: &AtomicBool,
    reject_renames: bool,
) -> anyhow::Result<Outcome> {
    let mut tar = TarProcess::create(spec)?;
    let source = tar.stdout().context("tar has no stdout")?;
    let mut writer = PartWriter::new(storage.start_upload(key)?, config.part_size);

    // On an error here `tar` is dropped, which kills it.
    let outcome = _encode(source, &mut writer, recipients, cancel).and_then(|size| {
        let exit = tar.wait()?;
        let changed = _changes(exit.status)?;
        _check(cancel)?;
        Ok((size, changed, exit.renamed))
    });
    match outcome {
        Ok((_, _, true)) if reject_renames => Ok(Outcome::Renamed {
            abort_error: writer.abort().err(),
        }),
        Ok((uncompressed_size, changed, _)) => {
            let (upload, uploaded) = writer.finish()?;
            upload.complete()?;
            Ok(Outcome::Stored(Streamed {
                uploaded,
                uncompressed_size,
                changed,
            }))
        }
        Err(e) => match writer.abort() {
            Ok(()) => Err(e),
            Err(abort) => Err(e.context(format!("upload not aborted: {abort:#}"))),
        },
    }
}

/// Turns the tar status into warnings, or an error when it failed.
fn _changes(status: TarStatus) -> anyhow::Result<Vec<String>> {
    match status {
        TarStatus::Ok => Ok(Vec::new()),
        TarStatus::Warnings(lines) if lines.is_empty() => {
            Ok(vec!["files changed while being read".to_string()])
        }
        TarStatus::Warnings(lines) => Ok(lines),
        TarStatus::Failed(lines) => bail!("tar failed:\n{}", lines.join("\n")),
    }
}

/// Fails when the run was interrupted.
fn _check(cancel: &AtomicBool) -> anyhow::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("interrupted");
    }
    Ok(())
}

/// Copies the source through zstd and age, returning the uncompressed size.
///
/// The source is read on another thread, so that `cancel` is seen even while
/// it produces nothing.
fn _encode(
    mut source: impl Read + Send + 'static,
    sink: &mut dyn Write,
    recipients: &[PublicKey],
    cancel: &AtomicBool,
) -> anyhow::Result<u64> {
    let encryptor =
        age::Encryptor::with_recipients(recipients.iter().map(|r| r as &dyn age::Recipient))
            .map_err(|e| anyhow!("cannot encrypt: {e}"))?;
    let encrypted = encryptor.wrap_output(sink)?;
    let mut compressor = zstd::Encoder::new(encrypted, ZSTD_LEVEL)?;

    let (sender, chunks) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(CHUNKS_AHEAD);
    // Not joined: it ends at end of input, or once the receiver is gone.
    thread::spawn(move || {
        loop {
            let mut buffer = vec![0; CHUNK_SIZE];
            let chunk = source.read(&mut buffer).map(|count| {
                buffer.truncate(count);
                buffer
            });
            let last = chunk.as_ref().map_or(true, Vec::is_empty);
            if sender.send(chunk).is_err() || last {
                break;
            }
        }
    });

    let mut total = 0;
    loop {
        _check(cancel)?;
        let chunk = match chunks.recv_timeout(CANCEL_POLL) {
            Ok(chunk) => chunk.context("cannot read from tar")?,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => bail!("reading from tar stopped"),
        };
        if chunk.is_empty() {
            break;
        }
        compressor.write_all(&chunk)?;
        total += chunk.len() as u64;
    }
    compressor.finish()?.finish()?;
    Ok(total)
}

/// Uploads the manifest, removing the archive if that fails.
fn _put_manifest(storage: &dyn Storage, manifest: &Manifest) -> anyhow::Result<()> {
    let stored = serde_json::to_vec_pretty(manifest)
        .map_err(anyhow::Error::from)
        .and_then(|json| storage.put(&manifest::manifest_key(&manifest.id), json));
    if let Err(e) = stored {
        // Best effort: prune removes archives left without a manifest.
        let _ = storage.delete(&manifest.archive_key);
        return Err(e.context("cannot store the manifest"));
    }
    Ok(())
}

/// Saves the snapshot of a new full backup for the following deltas.
fn _save_state(
    config: &Config,
    req: &BackupRequest,
    manifest: &Manifest,
    snapshot: &Path,
) -> anyhow::Result<()> {
    let full = FullState {
        id: manifest.id.clone(),
        snapshot: format!("{}.{}.snar", req.job, req.now.format(ID_TIME_FORMAT)),
        paths: manifest.paths.clone(),
        excludes: manifest.excludes.clone(),
        recipients: manifest.recipients.clone(),
    };
    state::save_full(&config.state_dir, req.job, &full, snapshot)
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn exit_status_one_always_warns() {
        let notes = _changes(TarStatus::Warnings(Vec::new())).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(_changes(TarStatus::Ok).unwrap().is_empty());
        assert!(_changes(TarStatus::Failed(Vec::new())).is_err());
    }

    #[test]
    fn cancel_while_the_source_is_silent() {
        // A pipe nobody writes to, like tar while it scans a large tree.
        let mut child = Command::new("sleep")
            .arg("20")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let source = child.stdout.take().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let setter = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            setter.store(true, Ordering::Relaxed);
        });
        let recipients = parse_recipients(&[crate::crypto::generate_identity().1]).unwrap();
        let started = Instant::now();
        let result = _encode(source, &mut std::io::sink(), &recipients, &cancel);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(format!("{:#}", result.unwrap_err()).contains("interrupted"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
