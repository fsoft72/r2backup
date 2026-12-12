//! Listing and pruning on synthetic backups.

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::Env;
use r2backup::list::{format_table, load_manifests};
use r2backup::manifest::{
    BackupType, FORMAT_VERSION, Manifest, archive_key, backup_id, manifest_key,
};
use r2backup::prune::run_prune;
use r2backup::storage::Storage;

/// Date in December 2026.
fn day(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, 2, 0, 0).unwrap()
}

/// Stores the manifest and a small archive of a backup, returning its id.
fn add(env: &Env, job: &str, when: u32, parent: Option<&str>) -> String {
    let kind = match parent {
        Some(_) => BackupType::Delta,
        None => BackupType::Full,
    };
    let id = backup_id(job, day(when), kind);
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        id: id.clone(),
        job: job.into(),
        hostname: "host1".into(),
        backup_type: kind,
        parent_id: parent.map(String::from),
        started_at: day(when),
        finished_at: day(when),
        paths: vec![],
        excludes: vec![],
        archive_key: archive_key(&id),
        encrypted_size: 3 * 1024 * 1024,
        uncompressed_size: 0,
        sha256: String::new(),
        part_size: 1,
        recipients: vec![],
        r2backup_version: String::new(),
        tar_version: String::new(),
        warnings: vec![],
    };
    env.storage.put(&archive_key(&id), vec![1]).unwrap();
    env.storage
        .put(&manifest_key(&id), serde_json::to_vec(&manifest).unwrap())
        .unwrap();
    id
}

/// All keys of the bucket.
fn keys(env: &Env) -> Vec<String> {
    let objects = env.storage.list("").unwrap();
    objects.into_iter().map(|o| o.key).collect()
}

/// Prunes job `web` at the given day.
fn prune(env: &Env, keep: usize, dry_run: bool, now: u32) -> anyhow::Result<Vec<String>> {
    run_prune(&env.storage, &env.config, "web", keep, dry_run, day(now))
}

#[test]
fn keeps_newest_fulls_and_their_deltas() {
    let env = Env::new();
    let f1 = add(&env, "web", 1, None);
    let d1 = add(&env, "web", 2, Some(&f1));
    let f2 = add(&env, "web", 3, None);
    add(&env, "web", 4, Some(&f2));
    add(&env, "web", 5, None);
    let removed = prune(&env, 2, false, 6).unwrap();
    assert_eq!(
        removed,
        vec![
            manifest_key(&d1),
            archive_key(&d1),
            manifest_key(&f1),
            archive_key(&f1),
        ]
    );
    assert_eq!(keys(&env).len(), 6);
}

#[test]
fn nothing_to_remove() {
    let env = Env::new();
    add(&env, "web", 1, None);
    assert!(prune(&env, 2, false, 6).unwrap().is_empty());
    assert_eq!(keys(&env).len(), 2);
}

#[test]
fn orphan_archive_age() {
    let env = Env::new();
    for (key, age) in [("web/old-full", 8), ("web/new-full", 1)] {
        env.storage.put(&archive_key(key), vec![1]).unwrap();
        env.storage
            .set_modified(&archive_key(key), day(20) - Duration::days(age));
    }
    let removed = prune(&env, 1, false, 20).unwrap();
    assert_eq!(removed, vec![archive_key("web/old-full")]);
    assert_eq!(keys(&env), vec![archive_key("web/new-full")]);
}

#[test]
fn dry_run_deletes_nothing() {
    let env = Env::new();
    add(&env, "web", 1, None);
    add(&env, "web", 2, None);
    let before = keys(&env);
    assert_eq!(prune(&env, 1, true, 6).unwrap().len(), 2);
    assert_eq!(keys(&env), before);
}

#[test]
fn job_prefix_is_exact() {
    let env = Env::new();
    add(&env, "web2", 1, None);
    add(&env, "web2", 2, None);
    assert!(prune(&env, 1, false, 30).unwrap().is_empty());
    assert_eq!(keys(&env).len(), 4);
    assert_eq!(
        load_manifests(&env.storage, Some("web")).unwrap().0.len(),
        0
    );
    assert_eq!(load_manifests(&env.storage, None).unwrap().0.len(), 2);
}

#[test]
fn bad_manifest() {
    let env = Env::new();
    add(&env, "web", 1, None);
    let good = add(&env, "web", 2, None);
    env.storage
        .put("web/broken-full/manifest.json", b"{".to_vec())
        .unwrap();
    let (manifests, unreadable) = load_manifests(&env.storage, None).unwrap();
    assert_eq!(manifests.len(), 2);
    assert_eq!(manifests[1].id, good);
    assert_eq!(unreadable.len(), 1);
    assert!(unreadable[0].contains("web/broken-full"));
    let before = keys(&env);
    assert!(prune(&env, 1, false, 30).is_err());
    assert_eq!(keys(&env), before);
}

#[test]
fn table_shows_the_columns() {
    let env = Env::new();
    let full = add(&env, "web", 1, None);
    add(&env, "web", 2, Some(&full));
    let table = format_table(&load_manifests(&env.storage, None).unwrap().0);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), 3);
    for head in ["ID", "TYPE", "DATE (UTC)", "SIZE", "HOST", "PARENT"] {
        assert!(lines[0].contains(head), "{table}");
    }
    for cell in [
        "delta",
        "2026-12-02 02:00:00",
        "3.0 MiB",
        "host1",
        full.as_str(),
    ] {
        assert!(lines[2].contains(cell), "{table}");
    }
}
