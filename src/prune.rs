//! Removes old backups.

use std::collections::HashSet;

use anyhow::bail;
use chrono::{DateTime, Duration, Utc};

use crate::config::Config;
use crate::list::load_manifests;
use crate::manifest::{BackupType, Manifest, archive_key, manifest_key};
use crate::state;
use crate::storage::{ObjectInfo, Storage};

/// Age after which an archive without a manifest is removed.
pub const ORPHAN_AGE_DAYS: i64 = 7;

/// Returns the keys to delete, in the order in which they must be deleted.
pub fn plan_prune(
    manifests: &[Manifest],
    objects: &[ObjectInfo],
    keep_full: usize,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut fulls: Vec<&Manifest> = manifests
        .iter()
        .filter(|m| m.backup_type == BackupType::Full)
        .collect();
    fulls.sort_by_key(|m| m.started_at);
    let removed = fulls.len().saturating_sub(keep_full);

    // Deltas go first and manifests before archives, so that an interrupted
    // prune never leaves a listed backup that cannot be restored.
    let mut keys = Vec::new();
    for full in &fulls[..removed] {
        let deltas = manifests
            .iter()
            .filter(|m| m.parent_id.as_deref() == Some(full.id.as_str()));
        for backup in deltas.chain([*full]) {
            keys.push(manifest_key(&backup.id));
            keys.push(archive_key(&backup.id));
        }
    }

    let present: HashSet<&str> = objects.iter().map(|o| o.key.as_str()).collect();
    let limit = now - Duration::days(ORPHAN_AGE_DAYS);
    for object in objects {
        let Some(id) = object.key.strip_suffix("/archive.tar.zst.age") else {
            continue;
        };
        if !present.contains(manifest_key(id).as_str()) && object.modified < limit {
            keys.push(object.key.clone());
        }
    }
    keys
}

/// Prunes one job, keeping the newest `keep_full` full backups.
pub fn run_prune(
    storage: &dyn Storage,
    config: &Config,
    job: &str,
    keep_full: usize,
    dry_run: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<String>> {
    if keep_full == 0 {
        bail!("at least one full backup must be kept");
    }
    let _lock = state::lock_job(&config.state_dir, job)?;
    let (manifests, unreadable) = load_manifests(storage, Some(job))?;
    if !unreadable.is_empty() {
        bail!(
            "nothing deleted, unreadable manifests:\n{}",
            unreadable.join("\n")
        );
    }
    let objects = storage.list(&format!("{job}/"))?;
    let keys = plan_prune(&manifests, &objects, keep_full, now);
    if !dry_run {
        for key in &keys {
            storage.delete(key)?;
        }
    }
    Ok(keys)
}
