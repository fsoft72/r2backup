//! Creates a full or differential backup.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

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
    /// tar messages, when some files changed while being read.
    changed: Vec<String>,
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
    let kind = if parent.is_some() {
        BackupType::Delta
    } else {
        BackupType::Full
    };
    let id = manifest::backup_id(req.job, req.now, kind);
    if manifest::fetch(storage, &id)?.is_some() {
        bail!("backup {id} already exists");
    }

    // tar works on a private snapshot file, discarded unless this is a full.
    let work = tempfile::tempdir_in(&config.state_dir)
        .with_context(|| format!("cannot write in {}", config.state_dir.display()))?;
    let snapshot = work.path().join("snapshot");
    if let Some((_, full_snapshot)) = &parent {
        fs::copy(full_snapshot, &snapshot).context("cannot copy the full snapshot")?;
    }

    // The state directory changes while tar runs: never archive it.
    let mut excludes = req.excludes.to_vec();
    excludes.push(_utf8(&config.state_dir.canonicalize()?)?);
    let spec = CreateSpec {
        snapshot: &snapshot,
        paths: &paths,
        excludes: &excludes,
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
    )?;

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
fn _stream(
    storage: &dyn Storage,
    config: &Config,
    key: &str,
    spec: &CreateSpec,
    recipients: &[PublicKey],
    cancel: &AtomicBool,
) -> anyhow::Result<Streamed> {
    let mut tar = TarProcess::create(spec)?;
    let mut source = tar.stdout().context("tar has no stdout")?;
    let mut writer = PartWriter::new(storage.start_upload(key)?, config.part_size);

    let outcome = _encode(&mut source, &mut writer, recipients, cancel).and_then(|size| {
        drop(source);
        match tar.wait()? {
            TarStatus::Ok => Ok((size, Vec::new())),
            TarStatus::Warnings(lines) => Ok((size, _messages(lines))),
            TarStatus::Failed(lines) => {
                bail!("tar failed:\n{}", _messages(lines).join("\n"))
            }
        }
    });
    let checked = outcome.and_then(|done| {
        _check(cancel)?;
        Ok(done)
    });
    match checked {
        Ok((uncompressed_size, changed)) => {
            let (upload, uploaded) = writer.finish()?;
            upload.complete()?;
            Ok(Streamed {
                uploaded,
                uncompressed_size,
                changed,
            })
        }
        Err(e) => match writer.abort() {
            Ok(()) => Err(e),
            Err(abort) => Err(e.context(format!("upload not aborted: {abort:#}"))),
        },
    }
}

/// Keeps the lines written by tar itself, dropping verbose file names.
fn _messages(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .filter(|l| l.starts_with("tar:"))
        .collect()
}

/// Fails when the run was interrupted.
fn _check(cancel: &AtomicBool) -> anyhow::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("interrupted");
    }
    Ok(())
}

/// Copies the source through zstd and age, returning the uncompressed size.
fn _encode(
    source: &mut dyn Read,
    sink: &mut dyn Write,
    recipients: &[PublicKey],
    cancel: &AtomicBool,
) -> anyhow::Result<u64> {
    let encryptor =
        age::Encryptor::with_recipients(recipients.iter().map(|r| r as &dyn age::Recipient))
            .map_err(|e| anyhow!("cannot encrypt: {e}"))?;
    let encrypted = encryptor.wrap_output(sink)?;
    let mut compressor = zstd::Encoder::new(encrypted, ZSTD_LEVEL)?;
    let mut buffer = vec![0; CHUNK_SIZE];
    let mut total = 0;
    loop {
        _check(cancel)?;
        let count = source.read(&mut buffer).context("cannot read from tar")?;
        if count == 0 {
            break;
        }
        compressor.write_all(&buffer[..count])?;
        total += count as u64;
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
