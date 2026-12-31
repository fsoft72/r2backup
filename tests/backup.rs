//! Backup behaviour with real tar and in memory storage.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

use common::Env;
use r2backup::manifest::{BackupType, archive_key, manifest_key};
use r2backup::part_writer::hex;
use r2backup::storage::Storage;
use sha2::{Digest, Sha256};

/// Bytes that zstd cannot shrink, to force several parts.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[test]
fn full_writes_archive_and_manifest() {
    let env = Env::new();
    env.write("secret-name.txt", &noise(8000));
    let manifest = env.backup(false, 1).unwrap().manifest;
    assert_eq!(manifest.backup_type, BackupType::Full);
    assert_eq!(manifest.archive_key, archive_key(&manifest.id));
    let archive = env.object(&manifest.archive_key);
    assert_eq!(manifest.encrypted_size, archive.len() as u64);
    assert_eq!(manifest.sha256, hex(&Sha256::digest(&archive)));
    let sizes = env.storage.part_sizes(&manifest.archive_key);
    assert!(sizes.len() > 1);
    assert!(sizes[..sizes.len() - 1].iter().all(|&s| s == 1024));
    let full = env.src.path().canonicalize().unwrap();
    assert_eq!(manifest.paths, vec![full.to_str().unwrap().to_string()]);
    let json = String::from_utf8(env.object(&manifest_key(&manifest.id))).unwrap();
    assert!(!json.contains("secret-name.txt"), "{json}");
}

#[test]
fn delta_points_to_full() {
    let env = Env::new();
    env.write("a", b"1");
    let full = env.backup(false, 1).unwrap().manifest;
    env.write("a", b"22");
    let first = env.backup(true, 2).unwrap();
    assert!(first.warnings.is_empty(), "{:?}", first.warnings);
    assert_eq!(first.manifest.backup_type, BackupType::Delta);
    assert_eq!(first.manifest.parent_id.as_deref(), Some(full.id.as_str()));
    let second = env.backup(true, 3).unwrap().manifest;
    assert_eq!(second.parent_id.as_deref(), Some(full.id.as_str()));
}

#[test]
fn delta_without_full_becomes_full() {
    let env = Env::new();
    env.write("a", b"1");
    let report = env.backup(true, 1).unwrap();
    assert_eq!(report.manifest.backup_type, BackupType::Full);
    assert_eq!(report.warnings.len(), 1);
    assert!(report.warnings[0].contains("no previous full"));
}

#[test]
fn changed_recipients_or_paths_force_full() {
    let mut env = Env::new();
    env.write("a/x", b"1");
    env.write("b/y", b"1");
    env.backup(false, 1).unwrap();

    env.config
        .recipients
        .push(r2backup::crypto::generate_identity().1);
    let report = env.backup(true, 2).unwrap();
    assert_eq!(report.manifest.backup_type, BackupType::Full);
    assert!(report.warnings[0].contains("recipients"));

    let paths = [env.src.path().join("a")];
    let report = env.backup_with(true, 3, &paths, &[], false).unwrap();
    assert_eq!(report.manifest.backup_type, BackupType::Full);
    assert!(report.warnings[0].contains("paths"));

    let excludes = ["*.log".to_string()];
    let report = env.backup_with(true, 4, &paths, &excludes, false).unwrap();
    assert_eq!(report.manifest.backup_type, BackupType::Full);
    assert!(report.warnings[0].contains("excludes"));
}

#[test]
fn deleted_full_manifest_forces_full() {
    let env = Env::new();
    env.write("a", b"1");
    let full = env.backup(false, 1).unwrap().manifest;
    env.storage.delete(&manifest_key(&full.id)).unwrap();
    let report = env.backup(true, 2).unwrap();
    assert_eq!(report.manifest.backup_type, BackupType::Full);
    assert!(report.warnings[0].contains("no longer in the bucket"));
}

#[test]
fn unreadable_file_leaves_nothing() {
    let env = Env::new();
    env.write("locked", b"1");
    let path = env.src.path().join("locked");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&path).is_ok() {
        return; // running as root
    }
    let err = env.backup(false, 1).unwrap_err();
    assert!(format!("{err:#}").contains("locked"), "{err:#}");
    assert!(env.storage.list("").unwrap().is_empty());
    assert_eq!(env.storage.open_uploads(), 0);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let report = env.backup(true, 2).unwrap();
    assert_eq!(report.manifest.backup_type, BackupType::Full);
}

#[test]
fn upload_failure_keeps_previous_state() {
    let env = Env::new();
    env.write("a", b"1");
    let full = env.backup(false, 1).unwrap().manifest;
    for parts in [0, 1] {
        env.write("big", &noise(5000));
        env.storage.fail_after_parts(parts);
        assert!(env.backup(false, 2).is_err());
        assert_eq!(env.storage.open_uploads(), 0);
    }
    env.storage.fail_after_parts(usize::MAX);
    let delta = env.backup(true, 3).unwrap().manifest;
    assert_eq!(delta.parent_id, Some(full.id));
}

#[test]
fn small_upload_failure_is_aborted() {
    let env = Env::new();
    env.storage.fail_after_parts(0);
    assert!(env.backup(false, 1).is_err());
    assert_eq!(env.storage.open_uploads(), 0);
    assert!(env.storage.list("").unwrap().is_empty());
}

#[test]
fn cancel_aborts() {
    let env = Env::new();
    env.write("a", b"1");
    let paths = [env.src.path().to_path_buf()];
    assert!(env.backup_with(false, 1, &paths, &[], true).is_err());
    assert!(env.storage.list("").unwrap().is_empty());
    assert_eq!(env.storage.open_uploads(), 0);
}

/// A bucket lock makes R2 refuse to abort an upload.
#[test]
fn renamed_directory_forces_full_when_abort_is_refused() {
    let env = Env::new();
    env.write("old/file", b"1");
    env.backup(false, 1).unwrap();
    fs::rename(env.src.path().join("old"), env.src.path().join("new")).unwrap();
    env.storage.fail_aborts();

    let report = env.backup(true, 2).unwrap();
    assert_eq!(report.manifest.backup_type, BackupType::Full);
    assert_eq!(report.manifest.parent_id, None);
    let warnings = report.warnings.join("\n");
    assert!(warnings.contains("directory was renamed"), "{warnings}");
    assert!(warnings.contains("simulated abort failure"), "{warnings}");
    // Only the two fulls are stored: nothing of the discarded delta.
    let stored = env.storage.list("").unwrap();
    assert_eq!(stored.len(), 4);
    assert!(stored.iter().all(|o| !o.key.contains("-delta")));

    // The new full is the base of the next delta.
    env.write("new/file", b"22");
    let next = env.backup(true, 3).unwrap().manifest;
    assert_eq!(next.backup_type, BackupType::Delta);
    assert_eq!(next.parent_id, Some(report.manifest.id));
}

#[test]
fn same_id_is_refused() {
    let env = Env::new();
    env.write("a", b"1");
    let first = env.backup(false, 1).unwrap().manifest;
    let before = env.object(&first.archive_key);
    assert!(env.backup(false, 1).is_err());
    assert_eq!(env.object(&first.archive_key), before);
}

#[test]
fn state_dir_inside_source_is_skipped() {
    let mut env = Env::new();
    env.write("a", &noise(100));
    let outside = env.backup(false, 1).unwrap().manifest;
    env.config.state_dir = env.src.path().join("state");
    env.write("state/filler", &noise(50_000));
    let inside = env.backup(false, 2).unwrap();
    assert!(inside.warnings.is_empty(), "{:?}", inside.warnings);
    let difference = inside
        .manifest
        .uncompressed_size
        .abs_diff(outside.uncompressed_size);
    assert!(difference <= 10240, "{difference}");
}
