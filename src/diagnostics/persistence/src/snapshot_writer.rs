// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Writes an Inspect snapshot into the cache directory, entry by entry.

use crate::cache::{
    ACTIVE_FILE_NAME, ACTIVE_TMP_FILE_NAME, METADATA_FILE_NAME, METADATA_TMP_FILE_NAME, Metadata,
};
use anyhow::Error;
use fidl_fuchsia_diagnostics as fdiagnostics;
use flate2::Compression as ZlibLevel;
use flate2::write::ZlibEncoder;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Buffer size used for chunked VMO reads and for batching JSON writes into the zlib encoder.
pub(crate) const SNAPSHOT_SERIALIZE_BUFFER_BYTES: usize = 64 * 1024;

/// The size of a snapshot that has been stored in the cache.
///
/// `SnapshotWriter::finish` returns it once the snapshot and its metadata are stored.
/// `SnapshotCollector::collect_active_snapshot` logs both fields and returns the summary, so
/// that tests can compare it with the files in the cache directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotSummary {
    /// Number of entries in the snapshot's JSON array.
    pub(crate) entry_count: usize,
    /// Size of the compressed snapshot file, in bytes.
    pub(crate) compressed_bytes: u64,
}

/// Writes one snapshot: the JSON entries that Archivist returns, as a single JSON array
/// (`[entry,entry,...]`) compressed with zlib (RFC 1950).
///
/// Entries are copied from their VMOs as bytes, without parsing them, so the writer adds the
/// array syntax around them itself: `create` writes the `[`, `write_json_entry` writes a `,`
/// before every entry but the first, and `finish` writes the `]`.
///
/// The data goes to a temporary file, which `finish` renames over the previous snapshot. A
/// writer that is dropped before `finish` removes the temporary file. Creating, writing,
/// finishing and dropping all block on file I/O: do them on a blocking thread
/// (`fasync::unblock`).
pub(crate) struct SnapshotWriter {
    tmp_path: PathBuf,
    writer: Option<BufWriter<ZlibEncoder<BufWriter<std::fs::File>>>>,
    read_buf: Vec<u8>,
    entry_count: usize,
    committed: bool,
}

impl SnapshotWriter {
    pub(crate) fn create(active_dir: &Path) -> Result<Self, Error> {
        std::fs::create_dir_all(active_dir)?;
        let tmp_path = active_dir.join(ACTIVE_TMP_FILE_NAME);
        let file = std::fs::File::create(&tmp_path)?;
        // flate2's default level (6): keep smaller output to preserve cache headroom while
        // running compression off the executor thread via `fasync::unblock`.
        let encoder = ZlibEncoder::new(BufWriter::new(file), ZlibLevel::default());
        let mut this = Self {
            tmp_path,
            writer: Some(BufWriter::with_capacity(SNAPSHOT_SERIALIZE_BUFFER_BYTES, encoder)),
            read_buf: vec![0u8; SNAPSHOT_SERIALIZE_BUFFER_BYTES],
            entry_count: 0,
            committed: false,
        };
        // The file holds one JSON array of entries. Open it here; `finish` closes it.
        this.writer.as_mut().expect("writer initialized").write_all(b"[")?;
        Ok(this)
    }

    pub(crate) fn write_json_entry(
        &mut self,
        content: fdiagnostics::FormattedContent,
    ) -> Result<(), Error> {
        let buffer = match content {
            fdiagnostics::FormattedContent::Json(buffer) => buffer,
            other => anyhow::bail!("unexpected Inspect FormattedContent variant: {other:?}"),
        };
        if buffer.size == 0 {
            anyhow::bail!("received empty JSON snapshot entry");
        }
        let size = usize::try_from(buffer.size)?;
        let writer = self.writer.as_mut().expect("writer not yet finished");
        if self.entry_count > 0 {
            // Separate this entry from the previous one in the JSON array.
            writer.write_all(b",")?;
        }
        let mut offset: usize = 0;
        while offset < size {
            let to_read = (size - offset).min(self.read_buf.len());
            buffer.vmo.read(&mut self.read_buf[..to_read], offset as u64)?;
            writer.write_all(&self.read_buf[..to_read])?;
            offset += to_read;
        }
        self.entry_count += 1;
        Ok(())
    }

    pub(crate) fn finish(
        mut self,
        active_dir: &Path,
        metadata: &Metadata,
    ) -> Result<SnapshotSummary, Error> {
        let mut writer = self.writer.take().expect("writer not yet finished");
        // Close the JSON array that `create` opened.
        writer.write_all(b"]")?;
        let encoder = writer.into_inner().map_err(|e| e.into_error())?;
        // `finish` writes the end of the stream and the Adler-32 trailer.
        let mut sink = encoder.finish()?;
        sink.flush()?;
        let file = sink.into_inner().map_err(|e| e.into_error())?;
        let compressed_bytes = file.metadata()?.len();
        drop(file);

        std::fs::rename(&self.tmp_path, active_dir.join(ACTIVE_FILE_NAME))?;
        self.committed = true;

        let tmp_meta = active_dir.join(METADATA_TMP_FILE_NAME);
        std::fs::write(&tmp_meta, serde_json::to_vec(metadata)?)
            .and_then(|()| std::fs::rename(&tmp_meta, active_dir.join(METADATA_FILE_NAME)))
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp_meta);
            })?;

        Ok(SnapshotSummary { entry_count: self.entry_count, compressed_bytes })
    }
}

impl Drop for SnapshotWriter {
    fn drop(&mut self) {
        if !self.committed {
            // Close the underlying file handle before removing the temporary file.
            drop(self.writer.take());
            let _ = std::fs::remove_file(&self.tmp_path);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cache::rotate_active_to_previous_boot;
    use crate::provider::tests::{serve_previous_boot_data, supported_options};
    use fidl_fuchsia_diagnostics_persistence as fpersistence;
    use fidl_fuchsia_mem as fmem;
    use flate2::read::ZlibDecoder;
    use fuchsia_async as fasync;
    use std::io::Read;
    use tempfile::TempDir;
    use zx::MonotonicInstant;

    /// Puts `bytes` into a VMO, the form in which Archivist returns a JSON entry.
    pub(crate) fn json_content(bytes: &[u8]) -> fdiagnostics::FormattedContent {
        let size = u64::try_from(bytes.len()).unwrap();
        let vmo = zx::Vmo::create(size).unwrap();
        if !bytes.is_empty() {
            vmo.write(bytes, 0).unwrap();
        }
        fdiagnostics::FormattedContent::Json(fmem::Buffer { vmo, size })
    }

    pub(crate) fn inflate(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        ZlibDecoder::new(bytes).read_to_end(&mut out).expect("valid zlib stream");
        out
    }

    // Follows a snapshot through three modules: written here, rotated by `cache`, served by
    // `provider`.
    #[fasync::run_singlethreaded(test)]
    async fn test_snapshot_is_served_compressed_after_rotation() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let cache_dir = temp_dir.path();
        let active_dir = cache_dir.join("active");
        std::fs::create_dir_all(&active_dir).unwrap();
        let entry = serde_json::json!({"moniker": "core/foo", "payload": {"b": "c"}});
        let meta =
            Metadata { monotonic_timestamp: 1, boot_timestamp: 2, utc_timestamp_ns: Some(3) };
        let mut writer = SnapshotWriter::create(&active_dir).unwrap();
        writer.write_json_entry(json_content(&serde_json::to_vec(&entry).unwrap())).unwrap();
        writer.finish(&active_dir, &meta).unwrap();
        rotate_active_to_previous_boot(cache_dir).unwrap();

        let (proxy, _scope) = serve_previous_boot_data(cache_dir);
        let data = proxy.watch_previous_boot_data(&supported_options()).await.unwrap();

        assert_eq!(data.monotonic_timestamp, Some(MonotonicInstant::from_nanos(1)));
        assert_eq!(data.format, Some(fpersistence::InspectFormat::Json));
        assert_eq!(data.compression, Some(fpersistence::Compression::ZlibRfc1950));
        let file = data.inspect.unwrap().into_proxy();
        let bytes = fuchsia_fs::file::read(&file).await.unwrap();
        assert_eq!(inflate(&bytes), serde_json::to_vec(&[entry]).unwrap());
    }
}
