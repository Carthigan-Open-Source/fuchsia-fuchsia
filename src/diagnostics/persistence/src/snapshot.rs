// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Collects Inspect snapshots and writes them to the cache directory.

use crate::cache::Metadata;
use crate::snapshot_writer::{SnapshotSummary, SnapshotWriter};
use anyhow::{Context, Error};
use fidl_fuchsia_diagnostics as fdiagnostics;
use fuchsia_async as fasync;
use log::info;
use std::path::{Path, PathBuf};
use zx::{BootInstant, MonotonicDuration, MonotonicInstant};

/// Delay before retrying a snapshot stream that returned zero Inspect entries.
const EMPTY_SNAPSHOT_RETRY_DELAY: MonotonicDuration = MonotonicDuration::from_millis(300);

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
    accessor: fdiagnostics::ArchiveAccessorProxy,
    cache_dir: PathBuf,
}

impl SnapshotCollector {
    pub(crate) fn new(accessor: fdiagnostics::ArchiveAccessorProxy, cache_dir: PathBuf) -> Self {
        Self { accessor, cache_dir }
    }

    fn open_snapshot_iterator(&self) -> Result<fdiagnostics::BatchIteratorProxy, Error> {
        let (iterator, server_end) =
            fidl::endpoints::create_proxy::<fdiagnostics::BatchIteratorMarker>();
        let params = fdiagnostics::StreamParameters {
            stream_mode: Some(fdiagnostics::StreamMode::Snapshot),
            data_type: Some(fdiagnostics::DataType::Inspect),
            format: Some(fdiagnostics::Format::Json),
            client_selector_configuration: Some(
                fdiagnostics::ClientSelectorConfiguration::SelectAll(true),
            ),
            ..Default::default()
        };
        self.accessor
            .stream_diagnostics(&params, server_end)
            .context("ArchiveAccessor::StreamDiagnostics failed")?;
        Ok(iterator)
    }

    /// Takes one snapshot and stores it in place of the previous one. An empty answer from
    /// Archivist is retried after `EMPTY_SNAPSHOT_RETRY_DELAY`, until entries arrive.
    pub(crate) async fn collect_active_snapshot(&mut self) -> Result<SnapshotSummary, Error> {
        info!("Collecting active snapshot...");
        let start = MonotonicInstant::get();
        let active_dir = self.cache_dir.join("active");

        let summary = loop {
            let iterator = self.open_snapshot_iterator()?;
            match stream_snapshot_to_cache(&iterator, &active_dir).await? {
                Some(summary) => break summary,
                None => {
                    drop(iterator);
                    fasync::Timer::new(fasync::MonotonicInstant::after(EMPTY_SNAPSHOT_RETRY_DELAY))
                        .await;
                }
            }
        };

        let elapsed_ms = (MonotonicInstant::get() - start).into_millis();
        info!(
            entry_count = summary.entry_count,
            compressed_bytes = summary.compressed_bytes,
            elapsed_ms;
            "Collected active snapshot"
        );
        Ok(summary)
    }
}

/// Copies one snapshot from `iterator` into `active_dir`, without decoding the JSON.
///
/// Returns:
/// - `Ok(Some(summary))` if `iterator` delivered at least one entry. The snapshot and its
///   metadata are stored in `active_dir`, in place of the previous ones.
/// - `Ok(None)` if `iterator` ended without delivering an entry. Nothing was written, not
///   even a temporary file, and the previous snapshot is still in place.
/// - `Err(_)` if reading from `iterator` or writing failed. Temporary files are removed.
async fn stream_snapshot_to_cache(
    iterator: &fdiagnostics::BatchIteratorProxy,
    active_dir: &Path,
) -> Result<Option<SnapshotSummary>, Error> {
    let mut writer: Option<SnapshotWriter> = None;
    loop {
        let batch = match iterator.get_next().await {
            Ok(Ok(batch)) => batch,
            Ok(Err(e)) => {
                abort_writer(writer).await;
                anyhow::bail!("BatchIterator::GetNext returned error: {e:?}");
            }
            Err(e) => {
                abort_writer(writer).await;
                return Err(Error::from(e).context("BatchIterator::GetNext FIDL call failed"));
            }
        };
        if batch.is_empty() {
            break;
        }
        let active_dir_for_batch = active_dir.to_path_buf();
        writer = Some(
            fasync::unblock(move || {
                let mut writer = get_existing_writer_or_create_new(writer, &active_dir_for_batch)?;
                for content in batch {
                    writer.write_json_entry(content)?;
                }
                Ok::<_, Error>(writer)
            })
            .await?,
        );
    }

    let Some(writer) = writer else {
        return Ok(None);
    };

    let metadata = Metadata {
        monotonic_timestamp: MonotonicInstant::get().into_nanos(),
        boot_timestamp: BootInstant::get().into_nanos(),
        utc_timestamp_ns: maybe_get_utc_timestamp(),
    };
    let active_dir = active_dir.to_path_buf();
    let summary = fasync::unblock(move || writer.finish(&active_dir, &metadata)).await?;
    Ok(Some(summary))
}

/// Returns `writer` if an earlier batch has created it. Otherwise creates one, and with it the
/// temporary snapshot file in `active_dir`.
fn get_existing_writer_or_create_new(
    writer: Option<SnapshotWriter>,
    active_dir: &Path,
) -> Result<SnapshotWriter, Error> {
    match writer {
        Some(writer) => Ok(writer),
        None => SnapshotWriter::create(active_dir),
    }
}

async fn abort_writer(writer: Option<SnapshotWriter>) {
    if let Some(writer) = writer {
        fasync::unblock(move || drop(writer)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{
        ACTIVE_FILE_NAME, ACTIVE_TMP_FILE_NAME, METADATA_FILE_NAME, METADATA_TMP_FILE_NAME,
    };
    use crate::snapshot_writer::SNAPSHOT_SERIALIZE_BUFFER_BYTES;
    use crate::snapshot_writer::tests::{inflate, json_content};
    use fidl_fuchsia_mem as fmem;
    use futures::{StreamExt, TryStreamExt};
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Poll;
    use std::time::Duration;
    use tempfile::TempDir;

    type MockAttempt = Vec<Result<Vec<fdiagnostics::FormattedContent>, fdiagnostics::ReaderError>>;

    fn spawn_mock_accessor(
        attempts: Vec<MockAttempt>,
        attempt_count: Arc<AtomicUsize>,
    ) -> (fdiagnostics::ArchiveAccessorProxy, fasync::Task<()>) {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fdiagnostics::ArchiveAccessorMarker>();
        let mut attempts = VecDeque::from(attempts);
        let task = fasync::Task::local(async move {
            while let Some(request) = stream.try_next().await.expect("accessor request") {
                match request {
                    fdiagnostics::ArchiveAccessorRequest::StreamDiagnostics {
                        stream_parameters,
                        result_stream,
                        control_handle: _,
                    } => {
                        assert_eq!(
                            stream_parameters.stream_mode,
                            Some(fdiagnostics::StreamMode::Snapshot)
                        );
                        assert_eq!(
                            stream_parameters.data_type,
                            Some(fdiagnostics::DataType::Inspect)
                        );
                        assert_eq!(stream_parameters.format, Some(fdiagnostics::Format::Json));
                        assert_eq!(
                            stream_parameters.client_selector_configuration,
                            Some(fdiagnostics::ClientSelectorConfiguration::SelectAll(true))
                        );
                        attempt_count.fetch_add(1, Ordering::SeqCst);
                        let batches = attempts.pop_front().expect("unexpected extra attempt");
                        let mut iter_stream = result_stream.into_stream();
                        for batch in batches {
                            let Some(Ok(fdiagnostics::BatchIteratorRequest::GetNext { responder })) =
                                iter_stream.next().await
                            else {
                                break;
                            };
                            let _ = responder.send(batch);
                        }
                    }
                    other => panic!("unexpected ArchiveAccessor request: {other:?}"),
                }
            }
        });
        (proxy, task)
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

    #[fasync::run_singlethreaded(test)]
    async fn test_collect_active_snapshot_streams_multi_batch_and_large_entry() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let active_dir = temp_dir.path().join("active");

        // Use a non-repeating pattern so forgetting to advance the VMO read offset fails.
        let large_fill: String = (0..(SNAPSHOT_SERIALIZE_BUFFER_BYTES + 123))
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let entry1 = format!(r#"{{"moniker":"core/large","payload":"{large_fill}"}}"#);
        assert!(entry1.len() > SNAPSHOT_SERIALIZE_BUFFER_BYTES);

        let exact_prefix = r#"{"moniker":"core/exact","payload":""#;
        let exact_suffix = r#""}"#;
        let exact_fill: String =
            (0..(SNAPSHOT_SERIALIZE_BUFFER_BYTES - exact_prefix.len() - exact_suffix.len()))
                .map(|i| char::from(b'A' + (i % 26) as u8))
                .collect();
        let entry2 = format!("{exact_prefix}{exact_fill}{exact_suffix}");
        assert_eq!(entry2.len(), SNAPSHOT_SERIALIZE_BUFFER_BYTES);

        let entry3 = r#"{"moniker":"core/small","payload":{"a":[1,2,3]}}"#;

        let attempts = Arc::new(AtomicUsize::new(0));
        let (proxy, server_task) = spawn_mock_accessor(
            vec![vec![
                Ok(vec![json_content(entry1.as_bytes()), json_content(entry2.as_bytes())]),
                Ok(vec![json_content(entry3.as_bytes())]),
                Ok(vec![]),
            ]],
            Arc::clone(&attempts),
        );
        let mut collector = SnapshotCollector::new(proxy, temp_dir.path().to_path_buf());
        let summary = collector.collect_active_snapshot().await.unwrap();

        let bytes = std::fs::read(active_dir.join(ACTIVE_FILE_NAME)).unwrap();
        assert_eq!(
            summary,
            SnapshotSummary { entry_count: 3, compressed_bytes: bytes.len() as u64 }
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        // RFC 1950 header: CM = 8 (DEFLATE), and CMF/FLG is a multiple of 31.
        assert_eq!(bytes[0] & 0x0f, 8);
        assert_eq!(u16::from_be_bytes([bytes[0], bytes[1]]) % 31, 0);
        let expected = format!("[{entry1},{entry2},{entry3}]");
        let inflated = inflate(&bytes);
        assert_eq!(inflated, expected.as_bytes());
        let parsed: serde_json::Value = serde_json::from_slice(&inflated).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 3);

        let meta_bytes = std::fs::read(active_dir.join(METADATA_FILE_NAME)).unwrap();
        let _: Metadata = serde_json::from_slice(&meta_bytes).unwrap();
        assert!(!active_dir.join(ACTIVE_TMP_FILE_NAME).exists());
        assert!(!active_dir.join(METADATA_TMP_FILE_NAME).exists());

        drop(collector);
        server_task.await;
    }

    #[test]
    fn test_collect_active_snapshot_retries_after_empty_stream() {
        let mut executor = fasync::TestExecutor::new_with_fake_time();
        let start = executor.now();

        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let entry = br#"{"moniker":"core/after-retry","payload":null}"#;
        let attempts = Arc::new(AtomicUsize::new(0));
        let (proxy, mut server_task) = spawn_mock_accessor(
            vec![vec![Ok(vec![])], vec![Ok(vec![json_content(entry)]), Ok(vec![])]],
            Arc::clone(&attempts),
        );
        let mut collector = SnapshotCollector::new(proxy, temp_dir.path().to_path_buf());

        let summary = {
            let mut fut = std::pin::pin!(collector.collect_active_snapshot());
            assert!(executor.run_until_stalled(&mut fut).is_pending());
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert!(!temp_dir.path().join("active").join(ACTIVE_TMP_FILE_NAME).exists());

            executor.set_fake_time(
                start + (EMPTY_SNAPSHOT_RETRY_DELAY - MonotonicDuration::from_millis(1)),
            );
            assert!(!executor.wake_expired_timers());
            assert!(executor.run_until_stalled(&mut fut).is_pending());
            assert_eq!(attempts.load(Ordering::SeqCst), 1);

            executor.set_fake_time(start + EMPTY_SNAPSHOT_RETRY_DELAY);
            assert!(executor.wake_expired_timers());
            // The write runs on a blocking thread, which fake time does not drive.
            loop {
                if let Poll::Ready(res) = executor.run_until_stalled(&mut fut) {
                    break res.expect("second attempt should succeed");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let bytes = std::fs::read(temp_dir.path().join("active").join(ACTIVE_FILE_NAME)).unwrap();
        assert_eq!(
            summary,
            SnapshotSummary { entry_count: 1, compressed_bytes: bytes.len() as u64 }
        );
        assert_eq!(
            inflate(&bytes),
            format!("[{}]", std::str::from_utf8(entry).unwrap()).into_bytes()
        );

        drop(collector);
        assert!(executor.run_until_stalled(&mut server_task).is_ready());
    }

    #[fasync::run_singlethreaded(test)]
    async fn test_collect_active_snapshot_cleans_tmp_and_preserves_prior_on_error() {
        let _ = std::fs::create_dir_all("/cache");
        let valid = br#"{"moniker":"core/ok","payload":{}}"#;
        let cases: [(&str, MockAttempt); 5] = [
            (
                "non_json",
                vec![Ok(vec![
                    json_content(valid),
                    fdiagnostics::FormattedContent::Cbor(zx::Vmo::create(4).unwrap()),
                ])],
            ),
            ("zero_size", vec![Ok(vec![json_content(valid), json_content(b"")])]),
            (
                "oversized_u64_max",
                vec![Ok(vec![
                    json_content(valid),
                    fdiagnostics::FormattedContent::Json(fmem::Buffer {
                        vmo: zx::Vmo::create(0).unwrap(),
                        size: u64::MAX,
                    }),
                ])],
            ),
            (
                "get_next_reader_error",
                vec![Ok(vec![json_content(valid)]), Err(fdiagnostics::ReaderError::Io)],
            ),
            ("get_next_peer_closed", vec![Ok(vec![json_content(valid)])]),
        ];

        for (label, attempt) in cases {
            let temp_dir = TempDir::new_in("/cache").unwrap();
            let active_dir = temp_dir.path().join("active");
            std::fs::create_dir_all(&active_dir).unwrap();
            std::fs::write(active_dir.join(ACTIVE_FILE_NAME), b"prior-active").unwrap();
            std::fs::write(active_dir.join(METADATA_FILE_NAME), b"prior-meta").unwrap();

            let attempts = Arc::new(AtomicUsize::new(0));
            let (proxy, server_task) = spawn_mock_accessor(vec![attempt], Arc::clone(&attempts));
            let mut collector = SnapshotCollector::new(proxy, temp_dir.path().to_path_buf());

            assert!(
                collector.collect_active_snapshot().await.is_err(),
                "case {label} should return error"
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "case {label} should not retry");
            assert_eq!(
                std::fs::read(active_dir.join(ACTIVE_FILE_NAME)).unwrap(),
                b"prior-active",
                "case {label} corrupted prior active snapshot"
            );
            assert_eq!(
                std::fs::read(active_dir.join(METADATA_FILE_NAME)).unwrap(),
                b"prior-meta",
                "case {label} corrupted prior metadata"
            );
            assert!(!active_dir.join(ACTIVE_TMP_FILE_NAME).exists(), "case {label} left tmp file");
            assert!(
                !active_dir.join(METADATA_TMP_FILE_NAME).exists(),
                "case {label} left tmp metadata"
            );
            assert_eq!(
                std::fs::read_dir(&active_dir).unwrap().count(),
                2,
                "case {label} left unexpected files"
            );

            drop(collector);
            server_task.await;
        }
    }
}
