//! Round trip against a real bucket, only when a test config is provided.

use std::io::Read;

use r2backup::config;
use r2backup::storage::Storage;
use r2backup::storage::r2::R2Storage;

/// Part size of the test upload: the smallest R2 accepts.
const PART: usize = 5 * 1024 * 1024;

/// Reads an object, `None` when missing.
fn read(storage: &R2Storage, key: &str) -> Option<Vec<u8>> {
    storage.get(key).unwrap().map(|mut reader| {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        out
    })
}

#[test]
fn real_bucket_round_trip() {
    let Some(path) = std::env::var_os("R2BACKUP_TEST_CONFIG") else {
        eprintln!("skipped: set R2BACKUP_TEST_CONFIG to test against a bucket");
        return;
    };
    let config = config::load(path.as_ref()).unwrap();
    let storage = R2Storage::new(&config).unwrap();
    let prefix = format!("r2backup-test/{}/", chrono::Utc::now().timestamp_millis());
    let key = format!("{prefix}object");
    let data: Vec<u8> = (0..2 * PART + 1).map(|i| (i % 251) as u8).collect();

    let mut upload = storage.start_upload(&key).unwrap();
    for part in data.chunks(PART) {
        upload.write_part(part.to_vec()).unwrap();
    }
    upload.complete().unwrap();
    let listed = storage.list(&prefix).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].size, data.len() as u64);
    assert_eq!(read(&storage, &key).unwrap(), data);

    let aborted = format!("{prefix}aborted");
    let mut upload = storage.start_upload(&aborted).unwrap();
    upload.write_part(vec![1; PART]).unwrap();
    upload.abort().unwrap();
    assert_eq!(read(&storage, &aborted), None);

    let small = format!("{prefix}small");
    storage.put(&small, b"abc".to_vec()).unwrap();
    assert_eq!(read(&storage, &small).unwrap(), b"abc");

    for key in [&key, &small] {
        storage.delete(key).unwrap();
    }
    assert!(storage.list(&prefix).unwrap().is_empty());
    assert_eq!(read(&storage, &key), None);
}
