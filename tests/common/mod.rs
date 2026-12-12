//! Shared test environment: real GNU tar, in memory storage.

#![allow(dead_code)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use chrono::{DateTime, TimeZone, Utc};
use r2backup::backup::{BackupReport, BackupRequest, run_backup};
use r2backup::config::Config;
use r2backup::crypto::{SecretKey, generate_identity};
use r2backup::storage::{MemoryStorage, Storage};
use tempfile::TempDir;

/// A source tree, a state directory, a key pair and an empty bucket.
pub struct Env {
    pub src: TempDir,
    pub state: TempDir,
    pub storage: MemoryStorage,
    pub config: Config,
    pub identity: SecretKey,
}

/// Fixed test date at the given hour.
pub fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 12, hour, 0, 0).unwrap()
}

impl Env {
    /// Creates an empty environment.
    pub fn new() -> Self {
        let src = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let (secret, public) = generate_identity();
        let config = Config {
            endpoint: "http://unused".into(),
            bucket: "test".into(),
            recipients: vec![public],
            state_dir: state.path().to_path_buf(),
            part_size: 1024,
            access_key_id: String::new(),
            secret_access_key: String::new(),
        };
        Self {
            src,
            state,
            storage: MemoryStorage::default(),
            config,
            identity: secret.parse().unwrap(),
        }
    }

    /// Writes a file below the source tree.
    pub fn write(&self, relative: &str, content: &[u8]) {
        let path = self.src.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Runs a backup of job `web` with the given paths and excludes.
    pub fn backup_with(
        &self,
        delta: bool,
        hour: u32,
        paths: &[PathBuf],
        excludes: &[String],
        cancel: bool,
    ) -> anyhow::Result<BackupReport> {
        let cancel = AtomicBool::new(cancel);
        let request = BackupRequest {
            job: "web",
            paths,
            excludes,
            delta,
            verbose: false,
            now: at(hour),
            cancel: &cancel,
        };
        run_backup(&self.storage, &self.config, &request)
    }

    /// Runs a backup of the whole source tree.
    pub fn backup(&self, delta: bool, hour: u32) -> anyhow::Result<BackupReport> {
        self.backup_with(delta, hour, &[self.src.path().to_path_buf()], &[], false)
    }

    /// Bytes of a stored object.
    pub fn object(&self, key: &str) -> Vec<u8> {
        let mut out = Vec::new();
        self.storage
            .get(key)
            .unwrap()
            .unwrap_or_else(|| panic!("missing object {key}"))
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    /// Path where the source tree ends up below a restore target.
    pub fn restored(&self, target: &Path) -> PathBuf {
        let full = self.src.path().canonicalize().unwrap();
        target.join(full.strip_prefix("/").unwrap())
    }
}
