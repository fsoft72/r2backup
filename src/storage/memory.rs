//! In memory storage, used by the tests.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::{Mutex, MutexGuard};

use anyhow::bail;
use chrono::{DateTime, Utc};

use super::{ObjectInfo, Storage, Upload};

/// A stored object with the sizes of the parts it was made of.
struct Object {
    data: Vec<u8>,
    parts: Vec<usize>,
    modified: DateTime<Utc>,
}

#[derive(Default)]
struct State {
    objects: BTreeMap<String, Object>,
    open_uploads: usize,
    fail_after: Option<usize>,
    fail_aborts: bool,
}

/// Storage that keeps everything in memory.
#[derive(Default)]
pub struct MemoryStorage {
    state: Mutex<State>,
}

impl MemoryStorage {
    /// Locks the shared state.
    fn _state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("memory storage lock")
    }

    /// Makes every upload fail once it has sent `parts` parts.
    pub fn fail_after_parts(&self, parts: usize) {
        self._state().fail_after = Some(parts);
    }

    /// Makes every abort fail, as R2 does when the bucket has a lock.
    pub fn fail_aborts(&self) {
        self._state().fail_aborts = true;
    }

    /// Sizes of the parts of an object.
    pub fn part_sizes(&self, key: &str) -> Vec<usize> {
        self._state()
            .objects
            .get(key)
            .map(|o| o.parts.clone())
            .unwrap_or_default()
    }

    /// Flips one byte in the middle of an object.
    pub fn corrupt(&self, key: &str) {
        let mut state = self._state();
        let data = &mut state.objects.get_mut(key).expect("object to corrupt").data;
        let middle = data.len() / 2;
        data[middle] ^= 0xff;
    }

    /// Cuts an object to `len` bytes.
    pub fn truncate(&self, key: &str, len: usize) {
        let mut state = self._state();
        let object = state.objects.get_mut(key).expect("object to truncate");
        object.data.truncate(len);
    }

    /// Changes the modification time of an object.
    pub fn set_modified(&self, key: &str, at: DateTime<Utc>) {
        let mut state = self._state();
        state.objects.get_mut(key).expect("object to date").modified = at;
    }

    /// Number of uploads neither completed nor aborted.
    pub fn open_uploads(&self) -> usize {
        self._state().open_uploads
    }

    /// Stores a finished object.
    fn _insert(&self, key: &str, data: Vec<u8>, parts: Vec<usize>) {
        let object = Object {
            data,
            parts,
            modified: Utc::now(),
        };
        self._state().objects.insert(key.to_string(), object);
    }
}

impl Storage for MemoryStorage {
    fn start_upload(&self, key: &str) -> anyhow::Result<Box<dyn Upload + '_>> {
        self._state().open_uploads += 1;
        Ok(Box::new(MemoryUpload {
            storage: self,
            key: key.to_string(),
            data: Vec::new(),
            parts: Vec::new(),
        }))
    }

    fn put(&self, key: &str, data: Vec<u8>) -> anyhow::Result<()> {
        let parts = vec![data.len()];
        self._insert(key, data, parts);
        Ok(())
    }

    fn get(&self, key: &str) -> anyhow::Result<Option<Box<dyn Read + Send>>> {
        let data = self._state().objects.get(key).map(|o| o.data.clone());
        Ok(data.map(|d| Box::new(Cursor::new(d)) as Box<dyn Read + Send>))
    }

    fn list(&self, prefix: &str) -> anyhow::Result<Vec<ObjectInfo>> {
        Ok(self
            ._state()
            .objects
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, object)| ObjectInfo {
                key: key.clone(),
                size: object.data.len() as u64,
                modified: object.modified,
            })
            .collect())
    }

    fn delete(&self, key: &str) -> anyhow::Result<()> {
        self._state().objects.remove(key);
        Ok(())
    }
}

/// Upload into a `MemoryStorage`.
struct MemoryUpload<'a> {
    storage: &'a MemoryStorage,
    key: String,
    data: Vec<u8>,
    parts: Vec<usize>,
}

impl Upload for MemoryUpload<'_> {
    fn write_part(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
        let fail_after = self.storage._state().fail_after;
        if fail_after.is_some_and(|n| self.parts.len() >= n) {
            bail!("simulated upload failure");
        }
        self.parts.push(data.len());
        self.data.extend(data);
        Ok(())
    }

    fn complete(self: Box<Self>) -> anyhow::Result<()> {
        self.storage._insert(&self.key, self.data, self.parts);
        self.storage._state().open_uploads -= 1;
        Ok(())
    }

    fn abort(self: Box<Self>) -> anyhow::Result<()> {
        let mut state = self.storage._state();
        if state.fail_aborts {
            bail!("simulated abort failure");
        }
        state.open_uploads -= 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// Reads an object to a vector.
    fn read(storage: &MemoryStorage, key: &str) -> Option<Vec<u8>> {
        storage.get(key).unwrap().map(|mut r| {
            let mut out = Vec::new();
            r.read_to_end(&mut out).unwrap();
            out
        })
    }

    #[test]
    fn upload_is_invisible_until_complete() {
        let storage = MemoryStorage::default();
        let mut upload = storage.start_upload("k").unwrap();
        upload.write_part(b"ab".to_vec()).unwrap();
        assert_eq!(read(&storage, "k"), None);
        upload.write_part(b"c".to_vec()).unwrap();
        upload.complete().unwrap();
        assert_eq!(read(&storage, "k"), Some(b"abc".to_vec()));
        assert_eq!(storage.part_sizes("k"), vec![2, 1]);

        let mut upload = storage.start_upload("z").unwrap();
        upload.write_part(b"ab".to_vec()).unwrap();
        assert_eq!(storage.open_uploads(), 1);
        upload.abort().unwrap();
        assert_eq!(read(&storage, "z"), None);
        assert_eq!(storage.open_uploads(), 0);
    }

    #[test]
    fn list_filters_by_prefix() {
        let storage = MemoryStorage::default();
        storage.put("web/a", vec![1]).unwrap();
        storage.put("web2/a", vec![1, 2]).unwrap();
        let found = storage.list("web/").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].key.as_str(), found[0].size), ("web/a", 1));
        storage.delete("web/a").unwrap();
        assert!(storage.list("web/").unwrap().is_empty());
    }
}
