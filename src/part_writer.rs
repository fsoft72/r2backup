//! Cuts a byte stream into upload parts of equal size.

use std::io::{self, Write};

use anyhow::bail;
use sha2::{Digest, Sha256};

use crate::storage::Upload;

/// Largest number of parts of one multipart upload.
pub const MAX_PARTS: usize = 10_000;

/// Writer that buffers one part at a time and sends it to the upload.
pub struct PartWriter<'a> {
    upload: Box<dyn Upload + 'a>,
    buffer: Vec<u8>,
    part_size: usize,
    parts: usize,
    size: u64,
    hasher: Sha256,
}

/// Size and checksum of what was sent.
#[derive(Debug)]
pub struct Uploaded {
    pub size: u64,
    pub sha256: String,
}

/// Lowercase hexadecimal form of a checksum.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl<'a> PartWriter<'a> {
    /// Wraps a new upload; every part but the last has `part_size` bytes.
    pub fn new(upload: Box<dyn Upload + 'a>, part_size: u64) -> Self {
        Self {
            upload,
            buffer: Vec::new(),
            part_size: part_size as usize,
            parts: 0,
            size: 0,
            hasher: Sha256::new(),
        }
    }

    /// Sends the last part and returns the upload, still to be completed.
    pub fn finish(mut self) -> anyhow::Result<(Box<dyn Upload + 'a>, Uploaded)> {
        if !self.buffer.is_empty()
            && let Err(e) = self._send()
        {
            return Err(match self.upload.abort() {
                Ok(()) => e,
                Err(abort) => e.context(format!("upload not aborted: {abort:#}")),
            });
        }
        let uploaded = Uploaded {
            size: self.size,
            sha256: hex(&self.hasher.finalize()),
        };
        Ok((self.upload, uploaded))
    }

    /// Discards the upload.
    pub fn abort(self) -> anyhow::Result<()> {
        self.upload.abort()
    }

    /// Sends the buffer as the next part.
    fn _send(&mut self) -> anyhow::Result<()> {
        if self.parts >= MAX_PARTS {
            bail!("backup needs more than {MAX_PARTS} parts: increase part_size_mib");
        }
        let part = std::mem::take(&mut self.buffer);
        self.hasher.update(&part);
        self.size += part.len() as u64;
        self.parts += 1;
        self.upload.write_part(part)
    }
}

impl Write for PartWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let taken = data.len().min(self.part_size - self.buffer.len());
        // Reserve a whole part at once, so the buffer never grows past it.
        if self.buffer.capacity() == 0 {
            self.buffer.reserve_exact(self.part_size);
        }
        self.buffer.extend_from_slice(&data[..taken]);
        if self.buffer.len() == self.part_size {
            self._send()
                .map_err(|e| io::Error::other(format!("{e:#}")))?;
        }
        Ok(taken)
    }

    /// Parts have a fixed size, so nothing is sent before `finish`.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{MemoryStorage, Storage};
    use sha2::{Digest, Sha256};
    use std::io::Write;

    #[test]
    fn splits_in_equal_parts() {
        let storage = MemoryStorage::default();
        let mut writer = PartWriter::new(storage.start_upload("k").unwrap(), 10);
        let input: Vec<u8> = (0..25).collect();
        for chunk in input.chunks(7) {
            writer.write_all(chunk).unwrap();
            writer.flush().unwrap();
        }
        let (upload, done) = writer.finish().unwrap();
        upload.complete().unwrap();
        assert_eq!(storage.part_sizes("k"), vec![10, 10, 5]);
        assert_eq!(done.size, 25);
        assert_eq!(done.sha256, hex(&Sha256::digest(&input)));
        assert_eq!(hex(&[0, 15, 255]), "000fff");
    }

    #[test]
    fn exact_multiple_has_no_empty_part() {
        let storage = MemoryStorage::default();
        let mut writer = PartWriter::new(storage.start_upload("k").unwrap(), 10);
        writer.write_all(&[1; 20]).unwrap();
        let (upload, _) = writer.finish().unwrap();
        upload.complete().unwrap();
        assert_eq!(storage.part_sizes("k"), vec![10, 10]);
    }

    #[test]
    fn fails_beyond_max_parts() {
        let storage = MemoryStorage::default();
        let mut writer = PartWriter::new(storage.start_upload("k").unwrap(), 1);
        let result = writer
            .write_all(&vec![0; MAX_PARTS + 1])
            .map_err(anyhow::Error::from)
            .and_then(|_| writer.finish().map(|_| ()));
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("part_size_mib"), "{err:#}");
    }

    #[test]
    fn failing_last_part_aborts_the_upload() {
        let storage = MemoryStorage::default();
        storage.fail_after_parts(0);
        let mut writer = PartWriter::new(storage.start_upload("k").unwrap(), 10);
        writer.write_all(&[1; 5]).unwrap();
        assert!(writer.finish().is_err());
        assert_eq!(storage.open_uploads(), 0);
    }

    #[test]
    fn abort_discards_the_upload() {
        let storage = MemoryStorage::default();
        let mut writer = PartWriter::new(storage.start_upload("k").unwrap(), 10);
        writer.write_all(&[1; 15]).unwrap();
        writer.abort().unwrap();
        assert_eq!(storage.open_uploads(), 0);
        assert!(storage.list("").unwrap().is_empty());
    }
}
