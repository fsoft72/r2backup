//! r2backup: encrypted tar backups streamed to Cloudflare R2.

pub mod backup;
pub mod cli;
pub mod config;
pub mod crypto;
pub mod manifest;
pub mod part_writer;
pub mod restore;
pub mod state;
pub mod storage;
pub mod tar;

/// What a command reports besides succeeding.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Non fatal problems; they make the exit status 1.
    pub warnings: Vec<String>,
}
pub mod list;
pub mod prune;
