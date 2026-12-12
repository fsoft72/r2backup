//! Object storage interface.

use std::io::Read;

use chrono::{DateTime, Utc};

pub mod memory;
pub mod r2;

pub use memory::MemoryStorage;

/// One stored object.
#[derive(Debug, Clone)]
pub struct ObjectInfo {
    /// Object key.
    pub key: String,
    /// Size in bytes.
    pub size: u64,
    /// Last modification time.
    pub modified: DateTime<Utc>,
}

/// The bucket operations needed by r2backup.
pub trait Storage {
    /// Starts a multipart upload; the object appears only on completion.
    fn start_upload(&self, key: &str) -> anyhow::Result<Box<dyn Upload + '_>>;
    /// Writes a small object in one request.
    fn put(&self, key: &str, data: Vec<u8>) -> anyhow::Result<()>;
    /// Streams an object, `None` when the key does not exist.
    fn get(&self, key: &str) -> anyhow::Result<Option<Box<dyn Read + Send>>>;
    /// Lists all objects whose key starts with `prefix`.
    fn list(&self, prefix: &str) -> anyhow::Result<Vec<ObjectInfo>>;
    /// Removes an object.
    fn delete(&self, key: &str) -> anyhow::Result<()>;
}

/// A multipart upload in progress.
pub trait Upload {
    /// Sends the next part. All parts but the last have the same size.
    fn write_part(&mut self, data: Vec<u8>) -> anyhow::Result<()>;
    /// Assembles the object.
    fn complete(self: Box<Self>) -> anyhow::Result<()>;
    /// Discards the parts sent so far.
    fn abort(self: Box<Self>) -> anyhow::Result<()>;
}
