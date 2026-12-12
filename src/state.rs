//! Per job lock and the state of the last full backup.

use std::fs::{self, DirBuilder, File};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

/// What was saved after the last successful full backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FullState {
    /// Backup id of the full.
    pub id: String,
    /// File name of its tar snapshot, inside the state directory.
    pub snapshot: String,
    pub paths: Vec<String>,
    pub excludes: Vec<String>,
    pub recipients: Vec<String>,
}

/// Exclusive lock of a job, released on drop or when the process dies.
#[derive(Debug)]
pub struct JobLock {
    _file: File,
}

impl Drop for JobLock {
    /// Unlocks explicitly: closing alone waits for every copy of the descriptor.
    fn drop(&mut self) {
        // Closing the file releases the lock anyway, only later.
        let _ = FileExt::unlock(&self._file);
    }
}

/// Creates the state directory, private to the owner.
fn _create_dir(state_dir: &Path) -> anyhow::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)
        .with_context(|| format!("cannot create {}", state_dir.display()))
}

/// Locks a job, failing at once if another run holds it.
pub fn lock_job(state_dir: &Path, job: &str) -> anyhow::Result<JobLock> {
    _create_dir(state_dir)?;
    let path = state_dir.join(format!("{job}.lock"));
    let file = File::create(&path).with_context(|| format!("cannot open {}", path.display()))?;
    if file.try_lock_exclusive().is_err() {
        bail!("job {job} is already running (lock {})", path.display());
    }
    Ok(JobLock { _file: file })
}

/// Path of the JSON file describing the last full backup of a job.
fn _json_path(state_dir: &Path, job: &str) -> PathBuf {
    state_dir.join(format!("{job}.full.json"))
}

/// Loads the last full state and the path of its snapshot.
pub fn load_full(state_dir: &Path, job: &str) -> anyhow::Result<Option<(FullState, PathBuf)>> {
    let path = _json_path(state_dir, job);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let state: FullState = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid state file {}", path.display()))?;
    let snapshot = state_dir.join(&state.snapshot);
    Ok(snapshot.is_file().then_some((state, snapshot)))
}

/// Records a new full backup; renaming the JSON file is the commit point.
pub fn save_full(
    state_dir: &Path,
    job: &str,
    state: &FullState,
    snapshot_tmp: &Path,
) -> anyhow::Result<()> {
    let previous = load_full(state_dir, job).unwrap_or_default();
    let snapshot = state_dir.join(&state.snapshot);
    fs::rename(snapshot_tmp, &snapshot)
        .with_context(|| format!("cannot save {}", snapshot.display()))?;

    let mut tmp = tempfile::NamedTempFile::new_in(state_dir)?;
    tmp.write_all(&serde_json::to_vec_pretty(state)?)?;
    tmp.as_file().sync_all()?;
    let path = _json_path(state_dir, job);
    tmp.persist(&path)
        .with_context(|| format!("cannot save {}", path.display()))?;

    if let Some((_, old)) = previous
        && old != snapshot
    {
        // A leftover snapshot only wastes some space.
        let _ = fs::remove_file(old);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// State of a full backup with the given id and snapshot name.
    fn sample(id: &str, snapshot: &str) -> FullState {
        FullState {
            id: id.into(),
            snapshot: snapshot.into(),
            paths: vec!["/etc".into()],
            excludes: vec!["*.log".into()],
            recipients: vec!["age1x".into()],
        }
    }

    #[test]
    fn second_lock_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let first = lock_job(&state, "web").unwrap();
        let err = lock_job(&state, "web").unwrap_err();
        assert!(format!("{err:#}").contains("already running"));
        let _other = lock_job(&state, "db").unwrap();
        drop(first);
        assert!(lock_job(&state, "web").is_ok());
        let mode = fs::metadata(&state).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn drop_releases_even_if_the_descriptor_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let first = lock_job(dir.path(), "web").unwrap();
        // A child being spawned holds a copy of the descriptor for a moment.
        let _copy = first._file.try_clone().unwrap();
        drop(first);
        assert!(lock_job(dir.path(), "web").is_ok());
    }

    #[test]
    fn save_then_load() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_full(dir.path(), "web").unwrap().is_none());
        for (id, name) in [("web/1-full", "web.1.snar"), ("web/2-full", "web.2.snar")] {
            let tmp = dir.path().join("tmp");
            fs::write(&tmp, id).unwrap();
            save_full(dir.path(), "web", &sample(id, name), &tmp).unwrap();
            let (state, snapshot) = load_full(dir.path(), "web").unwrap().unwrap();
            assert_eq!(state, sample(id, name));
            assert_eq!(fs::read_to_string(snapshot).unwrap(), id);
        }
        assert!(!dir.path().join("web.1.snar").exists());
    }

    #[test]
    fn missing_snapshot_means_no_state() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("tmp");
        fs::write(&tmp, "x").unwrap();
        save_full(dir.path(), "web", &sample("a", "web.1.snar"), &tmp).unwrap();
        fs::remove_file(dir.path().join("web.1.snar")).unwrap();
        assert!(load_full(dir.path(), "web").unwrap().is_none());
    }
}
