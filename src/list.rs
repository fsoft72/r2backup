//! Lists the backups found in the bucket.

use crate::manifest::{self, Manifest};
use crate::storage::Storage;

/// Loads all manifests, of one job or of all, sorted by job and date.
///
/// The second value describes the manifests that could not be read.
pub fn load_manifests(
    storage: &dyn Storage,
    job: Option<&str>,
) -> anyhow::Result<(Vec<Manifest>, Vec<String>)> {
    let prefix = job.map(|j| format!("{j}/")).unwrap_or_default();
    let (mut manifests, mut unreadable) = (Vec::new(), Vec::new());
    for object in storage.list(&prefix)? {
        let Some(id) = object.key.strip_suffix("/manifest.json") else {
            continue;
        };
        match manifest::fetch(storage, id) {
            Ok(Some(manifest)) => manifests.push(manifest),
            // Deleted between the listing and the download.
            Ok(None) => {}
            Err(e) => unreadable.push(format!("{id}: {e:#}")),
        }
    }
    manifests.sort_by(|a, b| (&a.job, a.started_at).cmp(&(&b.job, b.started_at)));
    Ok((manifests, unreadable))
}

/// Human readable size with binary units.
fn _size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Formats the manifests as an aligned table with a header line.
pub fn format_table(manifests: &[Manifest]) -> String {
    let header = ["ID", "TYPE", "DATE (UTC)", "SIZE", "HOST", "PARENT"].map(String::from);
    let mut rows = vec![header];
    rows.extend(manifests.iter().map(|m| {
        [
            m.id.clone(),
            m.backup_type.name().to_string(),
            m.started_at.format("%Y-%m-%d %H:%M:%S").to_string(),
            _size(m.encrypted_size),
            m.hostname.clone(),
            m.parent_id.clone().unwrap_or_else(|| "-".into()),
        ]
    }));
    let widths: Vec<usize> = (0..6)
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}
