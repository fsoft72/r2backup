//! Backup manifest, ids and object keys.

use std::io::Read;

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::storage::Storage;

/// Version of the manifest format written by this program.
pub const FORMAT_VERSION: u32 = 1;
/// Timestamp layout used in backup ids.
pub const ID_TIME_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// Kind of backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupType {
    /// Everything.
    Full,
    /// Changes since the last full backup.
    Delta,
}

impl BackupType {
    /// Lowercase name used in ids and listings.
    pub fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Delta => "delta",
        }
    }
}

/// Metadata stored next to every archive. It holds no file names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    pub id: String,
    pub job: String,
    pub hostname: String,
    #[serde(rename = "type")]
    pub backup_type: BackupType,
    pub parent_id: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub paths: Vec<String>,
    pub excludes: Vec<String>,
    pub archive_key: String,
    pub encrypted_size: u64,
    pub uncompressed_size: u64,
    pub sha256: String,
    pub part_size: u64,
    pub recipients: Vec<String>,
    pub r2backup_version: String,
    pub tar_version: String,
    pub warnings: Vec<String>,
}

/// Builds the id of a backup, for example `web/20261212T020000Z-full`.
pub fn backup_id(job: &str, at: DateTime<Utc>, kind: BackupType) -> String {
    format!("{job}/{}-{}", at.format(ID_TIME_FORMAT), kind.name())
}

/// Object key of the archive of a backup.
pub fn archive_key(id: &str) -> String {
    format!("{id}/archive.tar.zst.age")
}

/// Object key of the manifest of a backup.
pub fn manifest_key(id: &str) -> String {
    format!("{id}/manifest.json")
}

/// Loads the manifest of a backup, `None` when it does not exist.
pub fn fetch(storage: &dyn Storage, id: &str) -> anyhow::Result<Option<Manifest>> {
    let Some(mut reader) = storage.get(&manifest_key(id))? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read manifest of {id}"))?;
    let manifest: Manifest =
        serde_json::from_slice(&bytes).with_context(|| format!("invalid manifest of {id}"))?;
    if manifest.format_version > FORMAT_VERSION {
        bail!("manifest of {id} was written by a newer r2backup");
    }
    // Prune and restore act on these fields: they must match where it was found.
    if manifest.id != id || manifest.archive_key != archive_key(id) {
        bail!("manifest of {id} describes another backup");
    }
    Ok(Some(manifest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{MemoryStorage, Storage};
    use chrono::TimeZone;

    /// A manifest with fixed values.
    fn sample() -> Manifest {
        let at = Utc.with_ymd_and_hms(2026, 12, 12, 2, 0, 0).unwrap();
        Manifest {
            format_version: FORMAT_VERSION,
            id: backup_id("web", at, BackupType::Delta),
            job: "web".into(),
            hostname: "h".into(),
            backup_type: BackupType::Delta,
            parent_id: Some("web/x-full".into()),
            started_at: at,
            finished_at: at,
            paths: vec!["/etc".into()],
            excludes: vec![],
            archive_key: archive_key(&backup_id("web", at, BackupType::Delta)),
            encrypted_size: 1,
            uncompressed_size: 2,
            sha256: "00".into(),
            part_size: 3,
            recipients: vec!["age1x".into()],
            r2backup_version: "0.1.0".into(),
            tar_version: "tar".into(),
            warnings: vec![],
        }
    }

    #[test]
    fn id_and_keys() {
        let at = Utc.with_ymd_and_hms(2026, 12, 12, 2, 0, 0).unwrap();
        let id = backup_id("web", at, BackupType::Full);
        assert_eq!(id, "web/20261212T020000Z-full");
        assert_eq!(archive_key(&id), format!("{id}/archive.tar.zst.age"));
        assert_eq!(manifest_key(&id), format!("{id}/manifest.json"));
    }

    #[test]
    fn manifest_json_round_trip() {
        let json = serde_json::to_string(&sample()).unwrap();
        assert!(json.contains("\"type\":\"delta\""), "{json}");
        assert_eq!(serde_json::from_str::<Manifest>(&json).unwrap(), sample());
    }

    #[test]
    fn fetch_rejects_a_manifest_pointing_elsewhere() {
        let storage = MemoryStorage::default();
        for change in [
            |m: &mut Manifest| m.id = "web/other-full".into(),
            |m: &mut Manifest| m.archive_key = "db/other/archive".into(),
        ] {
            let mut manifest = sample();
            let id = manifest.id.clone();
            change(&mut manifest);
            storage
                .put(&manifest_key(&id), serde_json::to_vec(&manifest).unwrap())
                .unwrap();
            assert!(fetch(&storage, &id).is_err());
        }
    }

    #[test]
    fn fetch_reads_and_checks_version() {
        let storage = MemoryStorage::default();
        assert!(fetch(&storage, "web/none").unwrap().is_none());
        let mut manifest = sample();
        let key = manifest_key(&manifest.id);
        storage
            .put(&key, serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        assert_eq!(fetch(&storage, &manifest.id).unwrap().unwrap(), manifest);
        manifest.format_version = FORMAT_VERSION + 1;
        storage
            .put(&key, serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        assert!(fetch(&storage, &manifest.id).is_err());
    }
}
