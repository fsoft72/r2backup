//! Restores a backup, or lists the files inside one.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use std::process::ChildStdin;
use std::thread;

use anyhow::{Context, anyhow, bail};
use sha2::{Digest, Sha256};

use crate::Outcome;
use crate::crypto::SecretKey;
use crate::manifest::{self, BackupType, Manifest};
use crate::part_writer::hex;
use crate::storage::Storage;
use crate::tar::{TarProcess, TarStatus};

/// Bytes moved from the decompressor to tar at a time.
const CHUNK_SIZE: usize = 128 * 1024;

/// Reader that checksums everything going through it.
struct HashingReader {
    inner: Box<dyn Read + Send>,
    hasher: Sha256,
}

impl Read for HashingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        Ok(count)
    }
}

/// Loads the manifest of a backup that must exist.
fn _manifest(storage: &dyn Storage, id: &str) -> anyhow::Result<Manifest> {
    manifest::fetch(storage, id)?.with_context(|| format!("no backup {id} in the bucket"))
}

/// Checks that the archive exists and that the key can open it.
fn _preflight(
    storage: &dyn Storage,
    manifest: &Manifest,
    identity: &SecretKey,
) -> anyhow::Result<()> {
    if !manifest
        .recipients
        .contains(&identity.to_public().to_string())
    {
        bail!("this key cannot decrypt {}", manifest.id);
    }
    let found = storage.list(&manifest.archive_key)?;
    if !found.iter().any(|o| o.key == manifest.archive_key) {
        bail!("the archive of {} is missing", manifest.id);
    }
    Ok(())
}

/// Fails unless the target is missing or an empty directory.
fn _check_target(target: &Path) -> anyhow::Result<()> {
    if !target.exists() {
        return Ok(());
    }
    let mut entries =
        fs::read_dir(target).with_context(|| format!("cannot use {}", target.display()))?;
    if entries.next().is_some() {
        bail!(
            "{} is not empty: restoring deletes files, use an empty directory",
            target.display()
        );
    }
    Ok(())
}

/// Restores a full, or a full followed by a delta, into an empty directory.
pub fn run_restore(
    storage: &dyn Storage,
    id: &str,
    identity: &SecretKey,
    target: &Path,
    verbose: bool,
) -> anyhow::Result<Outcome> {
    // Everything is checked before the first byte is written.
    let wanted = _manifest(storage, id)?;
    let mut chain = Vec::new();
    if wanted.backup_type == BackupType::Delta {
        let parent = wanted
            .parent_id
            .as_deref()
            .with_context(|| format!("delta {id} has no parent"))?;
        chain.push(_manifest(storage, parent)?);
    }
    chain.push(wanted);
    for manifest in &chain {
        _preflight(storage, manifest, identity)?;
    }
    _check_target(target)?;
    fs::create_dir_all(target).with_context(|| format!("cannot create {}", target.display()))?;

    let mut outcome = Outcome::default();
    for manifest in &chain {
        let warnings =
            _extract(storage, manifest, identity, target, verbose).with_context(|| {
                format!(
                    "restore of {} failed, {} is incomplete",
                    manifest.id,
                    target.display()
                )
            })?;
        outcome.warnings.extend(warnings);
    }
    Ok(outcome)
}

/// Extracts one archive and verifies its checksum.
fn _extract(
    storage: &dyn Storage,
    manifest: &Manifest,
    identity: &SecretKey,
    target: &Path,
    verbose: bool,
) -> anyhow::Result<Vec<String>> {
    let mut tar = TarProcess::extract(target, verbose)?;
    let stdin = tar.stdin().context("tar has no stdin")?;
    _feed(_open(storage, manifest)?, manifest, identity, stdin)?;
    _finish(tar)
}

/// Opens the archive of a manifest.
fn _open(storage: &dyn Storage, manifest: &Manifest) -> anyhow::Result<Box<dyn Read + Send>> {
    storage
        .get(&manifest.archive_key)?
        .with_context(|| format!("the archive of {} is missing", manifest.id))
}

/// Downloads, verifies, decrypts and decompresses an archive into tar.
fn _feed(
    archive: Box<dyn Read + Send>,
    manifest: &Manifest,
    identity: &SecretKey,
    stdin: ChildStdin,
) -> anyhow::Result<()> {
    let mut hashing = HashingReader {
        inner: archive,
        hasher: Sha256::new(),
    };
    let decrypted = age::Decryptor::new(&mut hashing)
        .and_then(|d| d.decrypt(std::iter::once(identity as &dyn age::Identity)))
        .map_err(|e| anyhow!("cannot decrypt: {e}"))?;
    let mut plain = zstd::Decoder::new(decrypted)?;

    let mut stdin = Some(stdin);
    let mut buffer = vec![0; CHUNK_SIZE];
    loop {
        let count = plain.read(&mut buffer).context("damaged archive")?;
        if count == 0 {
            break;
        }
        // tar may stop before the end padding: keep reading to verify it all.
        if let Some(pipe) = stdin.as_mut()
            && let Err(e) = pipe.write_all(&buffer[..count])
        {
            if e.kind() != ErrorKind::BrokenPipe {
                return Err(e).context("cannot write to tar");
            }
            stdin = None;
        }
    }
    drop(plain);
    io::copy(&mut hashing, &mut io::sink()).context("cannot read the archive")?;
    if hex(&hashing.hasher.finalize()) != manifest.sha256 {
        bail!("checksum of {} does not match its manifest", manifest.id);
    }
    Ok(())
}

/// Waits for tar and turns its status into warnings or an error.
fn _finish(tar: TarProcess) -> anyhow::Result<Vec<String>> {
    match tar.wait()?.status {
        TarStatus::Ok => Ok(Vec::new()),
        TarStatus::Warnings(lines) => Ok(lines),
        TarStatus::Failed(lines) => bail!("tar failed:\n{}", lines.join("\n")),
    }
}

/// Writes the names of the files of one archive to `out`.
pub fn run_list_files(
    storage: &dyn Storage,
    id: &str,
    identity: &SecretKey,
    out: &mut dyn Write,
) -> anyhow::Result<Outcome> {
    let manifest = _manifest(storage, id)?;
    _preflight(storage, &manifest, identity)?;
    let archive = _open(storage, &manifest)?;
    let mut tar = TarProcess::list()?;
    let stdin = tar.stdin().context("tar has no stdin")?;
    let mut stdout = tar.stdout().context("tar has no stdout")?;

    // Feed and read at the same time, or both pipes would fill up.
    thread::scope(|scope| {
        let feeder = scope.spawn(|| _feed(archive, &manifest, identity, stdin));
        let copied = io::copy(&mut stdout, out);
        drop(stdout);
        feeder
            .join()
            .map_err(|_| anyhow!("reading the archive failed"))??;
        copied.context("cannot write the listing")?;
        anyhow::Ok(())
    })?;
    Ok(Outcome {
        warnings: _finish(tar)?,
    })
}
