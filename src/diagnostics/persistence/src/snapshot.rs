// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Collects Inspect snapshots and writes them to the cache directory.

use crate::cache::{
    ACTIVE_FILE_NAME, ACTIVE_TMP_FILE_NAME, METADATA_FILE_NAME, METADATA_TMP_FILE_NAME, Metadata,
};
use anyhow::Error;
use diagnostics_reader::InspectArchiveReader;
use flate2::Compression as ZlibLevel;
use flate2::write::ZlibEncoder;
use log::{error, info};
use serde::Serialize;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use zx::{BootInstant, MonotonicInstant};

/// serde_json issues many small writes. Batching them in front of the encoder keeps
/// compression about as fast as compressing a single buffer.
const SNAPSHOT_SERIALIZE_BUFFER_BYTES: usize = 64 * 1024;

fn maybe_get_utc_timestamp_from_clock<R: zx::Timeline, O: zx::Timeline>(
    clock: Option<&zx::Clock<R, O>>,
) -> Option<i64> {
    let clock = clock?;
    clock.read().ok().map(|time| time.into_nanos())
}

fn maybe_get_utc_timestamp() -> Option<i64> {
    let clock = fuchsia_runtime::duplicate_utc_clock_handle(zx::Rights::SAME_RIGHTS).ok();
    maybe_get_utc_timestamp_from_clock(clock.as_ref())
}

/// Reads Inspect snapshots from Archivist and stores them in `<cache_dir>/active`.
///
/// `main` shares one collector, behind a mutex, between the periodic timer and the low-battery
/// and shutdown triggers, so that only one snapshot is taken and written at a time.
pub(crate) struct SnapshotCollector {
    reader: InspectArchiveReader,
    cache_dir: PathBuf,
}

impl SnapshotCollector {
    pub(crate) fn new(reader: InspectArchiveReader, cache_dir: PathBuf) -> Self {
        Self { reader, cache_dir }
    }

    pub(crate) async fn collect_active_snapshot(&mut self) -> Result<(), Error> {
        info!("Collecting active snapshot...");
        let inspect_data = match self.reader.snapshot().await {
            Ok(v) => v,
            Err(e) => {
                error!(e:?; "ArchiveReader snapshot failed");
                return Err(e.into());
            }
        };
        let active_dir = self.cache_dir.join("active");
        std::fs::create_dir_all(&active_dir)?;

        let metadata = Metadata {
            monotonic_timestamp: MonotonicInstant::get().into_nanos(),
            boot_timestamp: BootInstant::get().into_nanos(),
            utc_timestamp_ns: maybe_get_utc_timestamp(),
        };

        write_active_snapshot(&active_dir, &inspect_data, &metadata)
    }
}

/// Writes `inspect_data` (as zlib-compressed JSON) and `metadata` (as JSON) into `active_dir`.
/// Each file is written to a temporary file which is then renamed over the final file; a
/// temporary file is removed if either step fails.
fn write_active_snapshot<T: Serialize>(
    active_dir: &Path,
    inspect_data: &T,
    metadata: &Metadata,
) -> Result<(), Error> {
    let tmp_file = active_dir.join(ACTIVE_TMP_FILE_NAME);
    write_zlib_json(&tmp_file, inspect_data)
        .and_then(|()| {
            std::fs::rename(&tmp_file, active_dir.join(ACTIVE_FILE_NAME)).map_err(Error::from)
        })
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_file);
        })?;

    let tmp_meta = active_dir.join(METADATA_TMP_FILE_NAME);
    std::fs::write(&tmp_meta, serde_json::to_vec(metadata)?)
        .and_then(|()| std::fs::rename(&tmp_meta, active_dir.join(METADATA_FILE_NAME)))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_meta);
        })?;
    Ok(())
}

/// Streams `data` as JSON through a zlib (RFC 1950) encoder into a new file at `path`, without
/// holding the whole serialized snapshot in memory. On error, `path` is removed.
fn write_zlib_json<T: Serialize>(path: &Path, data: &T) -> Result<(), Error> {
    let file = std::fs::File::create(path)?;
    encode_zlib_json(BufWriter::new(file), data).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Serializes `data` as JSON through a zlib (RFC 1950) encoder into `sink`.
fn encode_zlib_json<W: Write, T: Serialize>(sink: W, data: &T) -> Result<(), Error> {
    // flate2's default level (6): compressing once every few minutes makes the CPU cost
    // negligible, so take the smaller output.
    let encoder = ZlibEncoder::new(sink, ZlibLevel::default());
    let mut writer = BufWriter::with_capacity(SNAPSHOT_SERIALIZE_BUFFER_BYTES, encoder);
    serde_json::to_writer(&mut writer, data)?;
    let encoder = writer.into_inner().map_err(|e| e.into_error())?;
    // `finish` writes the end of the stream and the Adler-32 trailer.
    encoder.finish()?.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::rotate_active_to_previous_boot;
    use crate::provider::tests::{serve_previous_boot_data, supported_options};
    use fidl_fuchsia_diagnostics_persistence as fpersistence;
    use flate2::read::ZlibDecoder;
    use fuchsia_async as fasync;
    use std::io::Read;
    use tempfile::TempDir;

    fn inflate(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        ZlibDecoder::new(bytes).read_to_end(&mut out).expect("valid zlib stream");
        out
    }

    #[test]
    fn test_maybe_get_utc_timestamp_when_utc_not_available() {
        // When no clock handle is available, returns None.
        assert_eq!(
            maybe_get_utc_timestamp_from_clock::<zx::MonotonicTimeline, zx::SyntheticTimeline>(
                None
            ),
            None
        );

        // When a clock handle without read rights is provided, read fails and returns None.
        let clock = zx::SyntheticClock::create(zx::ClockOpts::AUTO_START, None)
            .expect("failed to create clock");
        let no_read_clock = clock.duplicate_handle(zx::Rights::NONE).expect("duplicate handle");
        assert_eq!(maybe_get_utc_timestamp_from_clock(Some(&no_read_clock)), None);

        // When a valid readable clock is provided, returns Some timestamp.
        assert!(maybe_get_utc_timestamp_from_clock(Some(&clock)).is_some());
    }

    #[test]
    fn test_write_active_snapshot_round_trips_zlib() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let active_dir = temp_dir.path();
        let inspect_data =
            serde_json::json!([{"moniker": "core/foo", "payload": {"a": [1, 2, 3]}}]);
        let meta = Metadata {
            monotonic_timestamp: 1000,
            boot_timestamp: 2000,
            utc_timestamp_ns: Some(3000),
        };

        write_active_snapshot(active_dir, &inspect_data, &meta).unwrap();

        let bytes = std::fs::read(active_dir.join(ACTIVE_FILE_NAME)).unwrap();
        // RFC 1950 header: CM = 8 (DEFLATE), and CMF/FLG is a multiple of 31.
        assert_eq!(bytes[0] & 0x0f, 8);
        assert_eq!(u16::from_be_bytes([bytes[0], bytes[1]]) % 31, 0);
        assert_eq!(inflate(&bytes), serde_json::to_vec(&inspect_data).unwrap());
        let meta_bytes = std::fs::read(active_dir.join(METADATA_FILE_NAME)).unwrap();
        assert_eq!(serde_json::from_slice::<Metadata>(&meta_bytes).unwrap(), meta);
        assert!(!active_dir.join(ACTIVE_TMP_FILE_NAME).exists());
        assert!(!active_dir.join(METADATA_TMP_FILE_NAME).exists());
    }

    #[test]
    fn test_write_zlib_json_removes_file_on_error() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let path = temp_dir.path().join(ACTIVE_TMP_FILE_NAME);
        // serde_json cannot serialize a map with non-string keys.
        let unserializable = std::collections::BTreeMap::from([((1, 2), 3)]);

        assert!(write_zlib_json(&path, &unserializable).is_err());
        assert!(!path.exists());
    }

    // Follows a snapshot through all three modules: written here, rotated by `cache`, served by
    // `provider`. It lives here because only this module can call the writer.
    #[fasync::run_singlethreaded(test)]
    async fn test_snapshot_is_served_compressed_after_rotation() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let cache_dir = temp_dir.path();
        let active_dir = cache_dir.join("active");
        std::fs::create_dir_all(&active_dir).unwrap();
        let inspect_data = serde_json::json!([{"moniker": "core/foo", "payload": {"b": "c"}}]);
        let meta =
            Metadata { monotonic_timestamp: 1, boot_timestamp: 2, utc_timestamp_ns: Some(3) };
        write_active_snapshot(&active_dir, &inspect_data, &meta).unwrap();
        rotate_active_to_previous_boot(cache_dir).unwrap();

        let (proxy, _scope) = serve_previous_boot_data(cache_dir);
        let data = proxy.watch_previous_boot_data(&supported_options()).await.unwrap();

        assert_eq!(data.monotonic_timestamp, Some(MonotonicInstant::from_nanos(1)));
        assert_eq!(data.format, Some(fpersistence::InspectFormat::Json));
        assert_eq!(data.compression, Some(fpersistence::Compression::ZlibRfc1950));
        let file = data.inspect.unwrap().into_proxy();
        let bytes = fuchsia_fs::file::read(&file).await.unwrap();
        assert_eq!(inflate(&bytes), serde_json::to_vec(&inspect_data).unwrap());
    }
}
