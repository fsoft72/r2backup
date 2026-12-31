//! Cloudflare R2 through its S3 compatible API.

use std::io::{self, Read};
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use chrono::DateTime;
use tokio::runtime::Runtime;
use tokio::task::JoinSet;

use super::{ObjectInfo, Storage, Upload};
use crate::config::Config;

/// Parts sent at the same time.
pub const PARALLEL_UPLOADS: usize = 4;
/// Attempts for every request, retries included.
pub const MAX_ATTEMPTS: u32 = 5;
/// Threads that move data while the caller compresses.
const WORKER_THREADS: usize = 2;

/// Storage on an R2 bucket.
pub struct R2Storage {
    runtime: Arc<Runtime>,
    client: Client,
    bucket: String,
}

/// Describes a failed request with its operation and key.
fn _error<E: std::error::Error>(operation: &str, key: &str, error: E) -> anyhow::Error {
    anyhow!(
        "R2 {operation} of {key:?} failed: {}",
        DisplayErrorContext(error)
    )
}

impl R2Storage {
    /// Builds a client from the configuration.
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        if config.access_key_id.is_empty() || config.secret_access_key.is_empty() {
            bail!(
                "no R2 credentials: set them in the config or in R2_ACCESS_KEY_ID / R2_SECRET_ACCESS_KEY"
            );
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(WORKER_THREADS)
            .enable_all()
            .build()
            .context("cannot start the network runtime")?;
        let credentials = Credentials::new(
            &config.access_key_id,
            &config.secret_access_key,
            None,
            None,
            "r2backup",
        );
        let settings = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .endpoint_url(&config.endpoint)
            .region(Region::new("auto"))
            .force_path_style(true)
            .credentials_provider(credentials)
            // Only send checksums where S3 requires them, R2 does not support all.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .retry_config(RetryConfig::standard().with_max_attempts(MAX_ATTEMPTS))
            .build();
        Ok(Self {
            runtime: Arc::new(runtime),
            client: Client::from_conf(settings),
            bucket: config.bucket.clone(),
        })
    }
}

impl Storage for R2Storage {
    fn start_upload(&self, key: &str) -> anyhow::Result<Box<dyn Upload + '_>> {
        let request = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key);
        let response = self
            .runtime
            .block_on(request.send())
            .map_err(|e| _error("upload start", key, e))?;
        let upload_id = response
            .upload_id()
            .context("R2 returned no upload id")?
            .to_string();
        Ok(Box::new(R2Upload {
            storage: self,
            key: key.to_string(),
            upload_id,
            tasks: JoinSet::new(),
            parts: Vec::new(),
            next_part: 1,
            finished: false,
        }))
    }

    fn put(&self, key: &str, data: Vec<u8>) -> anyhow::Result<()> {
        let request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(ByteStream::from(data));
        self.runtime
            .block_on(request.send())
            .map_err(|e| _error("write", key, e))?;
        Ok(())
    }

    fn get(&self, key: &str) -> anyhow::Result<Option<Box<dyn Read + Send>>> {
        let request = self.client.get_object().bucket(&self.bucket).key(key);
        match self.runtime.block_on(request.send()) {
            Ok(response) => Ok(Some(Box::new(ObjectReader {
                runtime: self.runtime.clone(),
                body: response.body,
                chunk: Default::default(),
            }))),
            Err(e) if e.as_service_error().is_some_and(|s| s.is_no_such_key()) => Ok(None),
            Err(e) => Err(_error("read", key, e)),
        }
    }

    fn list(&self, prefix: &str) -> anyhow::Result<Vec<ObjectInfo>> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .into_paginator()
            .send();
        let mut found = Vec::new();
        while let Some(page) = self.runtime.block_on(pages.next()) {
            let page = page.map_err(|e| _error("list", prefix, e))?;
            for object in page.contents() {
                let key = object.key().context("R2 listed an object without key")?;
                let modified = object
                    .last_modified()
                    .and_then(|t| DateTime::from_timestamp(t.secs(), 0))
                    .with_context(|| format!("R2 gave no date for {key:?}"))?;
                found.push(ObjectInfo {
                    key: key.to_string(),
                    size: object.size().unwrap_or_default().max(0) as u64,
                    modified,
                });
            }
        }
        Ok(found)
    }

    fn delete(&self, key: &str) -> anyhow::Result<()> {
        let request = self.client.delete_object().bucket(&self.bucket).key(key);
        self.runtime
            .block_on(request.send())
            .map_err(|e| _error("delete", key, e))?;
        Ok(())
    }
}

/// A multipart upload with a few parts in flight.
struct R2Upload<'a> {
    storage: &'a R2Storage,
    key: String,
    upload_id: String,
    tasks: JoinSet<anyhow::Result<CompletedPart>>,
    parts: Vec<CompletedPart>,
    next_part: i32,
    finished: bool,
}

impl R2Upload<'_> {
    /// Waits for one part in flight.
    fn _join_one(&mut self) -> anyhow::Result<()> {
        if let Some(result) = self.storage.runtime.block_on(self.tasks.join_next()) {
            self.parts.push(result.context("upload task stopped")??);
        }
        Ok(())
    }

    /// Cancels the parts in flight and discards the upload on R2.
    ///
    /// Tried only once: a refused abort is not repeated on drop.
    fn _abort(&mut self) -> anyhow::Result<()> {
        self.finished = true;
        self.storage.runtime.block_on(self.tasks.shutdown());
        let request = self
            .storage
            .client
            .abort_multipart_upload()
            .bucket(&self.storage.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id);
        self.storage
            .runtime
            .block_on(request.send())
            .map_err(|e| _error("upload abort", &self.key, e))?;
        Ok(())
    }
}

impl Upload for R2Upload<'_> {
    /// Sends a part in the background, waiting while too many are in flight.
    fn write_part(&mut self, data: Vec<u8>) -> anyhow::Result<()> {
        while self.tasks.len() >= PARALLEL_UPLOADS {
            self._join_one()?;
        }
        let number = self.next_part;
        self.next_part += 1;
        let key = self.key.clone();
        let request = self
            .storage
            .client
            .upload_part()
            .bucket(&self.storage.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id)
            .part_number(number)
            .body(ByteStream::from(data));
        self.tasks.spawn_on(
            async move {
                let response = request
                    .send()
                    .await
                    .map_err(|e| _error(&format!("part {number} upload"), &key, e))?;
                Ok(CompletedPart::builder()
                    .part_number(number)
                    .set_e_tag(response.e_tag().map(str::to_string))
                    .build())
            },
            self.storage.runtime.handle(),
        );
        Ok(())
    }

    fn complete(mut self: Box<Self>) -> anyhow::Result<()> {
        while !self.tasks.is_empty() {
            self._join_one()?;
        }
        let mut parts = std::mem::take(&mut self.parts);
        parts.sort_by_key(|p| p.part_number());
        let request = self
            .storage
            .client
            .complete_multipart_upload()
            .bucket(&self.storage.bucket)
            .key(&self.key)
            .upload_id(&self.upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(parts))
                    .build(),
            );
        self.storage
            .runtime
            .block_on(request.send())
            .map_err(|e| _error("upload completion", &self.key, e))?;
        self.finished = true;
        Ok(())
    }

    fn abort(mut self: Box<Self>) -> anyhow::Result<()> {
        self._abort()
    }
}

impl Drop for R2Upload<'_> {
    /// Aborts an upload that was neither completed nor aborted.
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Err(e) = self._abort() {
            eprintln!("warning: {e:#}; R2 removes incomplete uploads after some days");
        }
    }
}

/// Streams the body of an object as a blocking reader.
struct ObjectReader {
    runtime: Arc<Runtime>,
    body: ByteStream,
    chunk: bytes::Bytes,
}

impl Read for ObjectReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.runtime.block_on(self.body.try_next()) {
                Ok(Some(chunk)) => self.chunk = chunk,
                Ok(None) => return Ok(0),
                Err(e) => return Err(io::Error::other(DisplayErrorContext(e).to_string())),
            }
        }
        let count = buffer.len().min(self.chunk.len());
        buffer[..count].copy_from_slice(&self.chunk.split_to(count));
        Ok(count)
    }
}
