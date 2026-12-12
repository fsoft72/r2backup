//! Restore behaviour with real tar and in memory storage.

mod common;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

use common::Env;
use r2backup::manifest::{BackupType, manifest_key};
use r2backup::restore::{run_list_files, run_restore};
use r2backup::storage::Storage;

/// Entry names of a directory.
fn names(dir: &Path) -> BTreeSet<OsString> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect()
}

/// Compares names, types, modes, contents and link targets.
fn assert_same_tree(expected: &Path, actual: &Path) {
    assert_eq!(names(expected), names(actual), "in {}", actual.display());
    for name in names(expected) {
        let (a, b) = (expected.join(&name), actual.join(&name));
        let (ma, mb) = (
            fs::symlink_metadata(&a).unwrap(),
            fs::symlink_metadata(&b).unwrap(),
        );
        assert_eq!(ma.mode(), mb.mode(), "{}", b.display());
        if ma.is_dir() {
            assert_same_tree(&a, &b);
        } else if ma.is_symlink() {
            assert_eq!(fs::read_link(&a).unwrap(), fs::read_link(&b).unwrap());
        } else {
            assert_eq!(
                fs::read(&a).unwrap(),
                fs::read(&b).unwrap(),
                "{}",
                b.display()
            );
        }
    }
}

/// Restores a backup into a fresh directory and returns it.
fn restore(env: &Env, id: &str) -> tempfile::TempDir {
    let target = tempfile::tempdir().unwrap();
    let outcome = run_restore(&env.storage, id, &env.identity, target.path(), false).unwrap();
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    target
}

/// Copies a tree, to remember how it looked.
fn snapshot(from: &Path) -> tempfile::TempDir {
    let copy = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(from.join("."))
        .arg(copy.path())
        .status()
        .unwrap();
    assert!(status.success());
    copy
}

#[test]
fn full_round_trip() {
    let env = Env::new();
    for name in ["a b", "città", "-rf", "x\ny", "dir/deep/file"] {
        env.write(name, name.as_bytes());
    }
    let src = env.src.path();
    symlink("a b", src.join("link")).unwrap();
    fs::hard_link(src.join("città"), src.join("hard")).unwrap();
    fs::set_permissions(src.join("-rf"), fs::Permissions::from_mode(0o600)).unwrap();
    let id = env.backup(false, 1).unwrap().manifest.id;

    let target = restore(&env, &id);
    let restored = env.restored(target.path());
    assert_same_tree(src, &restored);
    let inode = |n: &str| fs::metadata(restored.join(n)).unwrap().ino();
    assert_eq!(inode("città"), inode("hard"));
}

#[test]
fn delta_applies_changes() {
    let env = Env::new();
    env.write("keep", b"same");
    env.write("change", b"before");
    env.write("remove", b"gone soon");
    let full = env.backup(false, 1).unwrap().manifest.id;
    let original = snapshot(env.src.path());

    env.write("change", b"after, longer");
    env.write("added", b"new");
    fs::remove_file(env.src.path().join("remove")).unwrap();
    let delta = env.backup(true, 2).unwrap().manifest.id;

    let target = restore(&env, &delta);
    assert_same_tree(env.src.path(), &env.restored(target.path()));
    let target = restore(&env, &full);
    assert_same_tree(original.path(), &env.restored(target.path()));
}

#[test]
fn empty_delta_restores_full_tree() {
    let env = Env::new();
    env.write("a", b"1");
    env.write("d/b", b"2");
    env.backup(false, 1).unwrap();
    let delta = env.backup(true, 2).unwrap().manifest.id;
    let target = restore(&env, &delta);
    assert_same_tree(env.src.path(), &env.restored(target.path()));
}

#[test]
fn refuses_non_empty_target() {
    let env = Env::new();
    env.write("a", b"1");
    let id = env.backup(false, 1).unwrap().manifest.id;
    let target = tempfile::tempdir().unwrap();
    fs::write(target.path().join("precious"), "data").unwrap();
    assert!(run_restore(&env.storage, &id, &env.identity, target.path(), false).is_err());
    assert_eq!(names(target.path()).len(), 1);
    assert_eq!(
        fs::read_to_string(target.path().join("precious")).unwrap(),
        "data"
    );
}

#[test]
fn wrong_key_writes_nothing() {
    let env = Env::new();
    env.write("a", b"1");
    let id = env.backup(false, 1).unwrap().manifest.id;
    let other = Env::new().identity;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("out");
    let err = run_restore(&env.storage, &id, &other, &target, false).unwrap_err();
    assert!(format!("{err:#}").contains("key"), "{err:#}");
    assert!(!target.exists());
}

#[test]
fn corrupted_or_truncated_archive_fails() {
    for damage in ["corrupt", "truncate"] {
        let env = Env::new();
        env.write("a", &[7; 5000]);
        let manifest = env.backup(false, 1).unwrap().manifest;
        match damage {
            "corrupt" => env.storage.corrupt(&manifest.archive_key),
            _ => env
                .storage
                .truncate(&manifest.archive_key, manifest.encrypted_size as usize / 2),
        }
        let target = tempfile::tempdir().unwrap();
        let err = run_restore(
            &env.storage,
            &manifest.id,
            &env.identity,
            target.path(),
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("incomplete"), "{err:#}");
    }
}

#[test]
fn missing_parent_writes_nothing() {
    let env = Env::new();
    env.write("a", b"1");
    let full = env.backup(false, 1).unwrap().manifest.id;
    let delta = env.backup(true, 2).unwrap().manifest.id;
    env.storage.delete(&manifest_key(&full)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("out");
    assert!(run_restore(&env.storage, &delta, &env.identity, &target, false).is_err());
    assert!(!target.exists());
}

#[test]
fn list_files_shows_names() {
    let env = Env::new();
    env.write("a b", b"1");
    let id = env.backup(false, 1).unwrap().manifest.id;
    let mut out = Vec::new();
    run_list_files(&env.storage, &id, &env.identity, &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("a b"));
}

#[test]
fn state_dir_not_in_archive() {
    let mut env = Env::new();
    env.config.state_dir = env.src.path().join("state");
    env.write("a b", b"1");
    let id = env.backup(false, 1).unwrap().manifest.id;
    let mut out = Vec::new();
    run_list_files(&env.storage, &id, &env.identity, &mut out).unwrap();
    let listing = String::from_utf8(out).unwrap();
    assert!(!listing.contains("state"), "{listing}");
}

/// Renames a directory or file inside the source tree.
fn rename(env: &Env, from: &str, to: &str) {
    fs::rename(env.src.path().join(from), env.src.path().join(to)).unwrap();
}

/// A delta request after renames must give a backup that restores the tree.
fn assert_renames_restore(env: &Env) {
    let report = env.backup(true, 2).unwrap();
    let target = restore(env, &report.manifest.id);
    assert_same_tree(env.src.path(), &env.restored(target.path()));
    assert_eq!(report.manifest.backup_type, BackupType::Full);
    assert!(
        report.warnings[0].contains("renamed"),
        "{:?}",
        report.warnings
    );
    assert_eq!(env.storage.open_uploads(), 0);
    assert_eq!(env.storage.list("").unwrap().len(), 4);
    let next = env.backup(true, 3).unwrap().manifest;
    assert_eq!(next.parent_id, Some(report.manifest.id));
}

#[test]
fn swapped_directories_can_be_restored() {
    let env = Env::new();
    env.write("a/f", b"in a");
    env.write("b/g", b"in b");
    env.backup(false, 1).unwrap();
    rename(&env, "a", "t");
    rename(&env, "b", "a");
    rename(&env, "t", "b");
    assert_renames_restore(&env);
}

#[test]
fn chained_renames_can_be_restored() {
    let env = Env::new();
    env.write("a/b/x", b"x");
    env.write("a/b/c/y", b"y");
    env.write("z/keep", b"k");
    env.backup(false, 1).unwrap();
    rename(&env, "a/b", "z/b2");
    rename(&env, "z/b2/c", "c3");
    assert_renames_restore(&env);
}

#[test]
fn excludes_do_not_reach_elsewhere_in_the_tree() {
    let mut env = Env::new();
    let root = env.src.path().canonicalize().unwrap();
    let relative = root.to_str().unwrap().trim_start_matches('/').to_string();
    env.config.state_dir = env.src.path().join("state");
    env.write(&format!("chroot/{relative}/state/important"), b"1");
    env.write("cache/dropped", b"1");
    env.write(&format!("other/{relative}/cache/kept"), b"1");
    env.write("logs/dropped.log", b"1");
    let excludes = [format!("/{relative}/cache"), "*.log".to_string()];
    let paths = [env.src.path().to_path_buf()];
    let id = env
        .backup_with(false, 1, &paths, &excludes, false)
        .unwrap()
        .manifest
        .id;
    let mut out = Vec::new();
    run_list_files(&env.storage, &id, &env.identity, &mut out).unwrap();
    let listing = String::from_utf8(out).unwrap();
    assert!(listing.contains("/state/important"), "{listing}");
    assert!(listing.contains("/cache/kept"), "{listing}");
    assert!(!listing.contains("dropped"), "{listing}");
}
