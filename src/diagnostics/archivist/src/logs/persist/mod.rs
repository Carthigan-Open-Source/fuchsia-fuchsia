// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Optional background persistence of Archivist logs to rotating files in `/logs`.
//!
//! # Lifecycle
//!
//! [`launch_persist`] opens and probes `/logs` asynchronously so Archivist bootstrap startup never
//! blocks on `#core` or cache storage. If the optional `log-storage` directory capability is not
//! routed, persistence exits immediately without subscribing to the log ring buffer or allocating
//! a write buffer.
//!
//! # File Layout and Rotation
//!
//! Files use AOSP `logcatd`-style names (`logcat` for the active file, `logcat.001` through
//! `logcat.256` from newest to oldest) and rotate on newline boundaries once the active file
//! reaches 1 MiB. Any pre-existing `logcat` from a prior boot is rotated before appending new
//! logs.
//!
//! Because `/logs` is backed by a dedicated cache component (on Fxfs), `cache_manager` can wipe
//! all files via `DeleteAllStorageContents` while Archivist holds an open handle. Before each
//! flush, the writer checks `link_count == 0` so an unlinked active inode is released and
//! recreated promptly, and rotation re-scans the directory before renaming rotated files.
//!
//! Ownership, permissions, and SELinux labels expected by Android consumers are supplied by the
//! consumer's read-only mount options (e.g. `uid=`, `gid=`, `fmode=`, `dmode=`, `context=`) rather
//! than written here, keeping Archivist free of Android-specific attributes.
//!
//! # Output Line Format
//!
//! Persisted records match AOSP `logcatd` (`system/logging/logcat/logcatd.rc`:
//! `logcatd -b all -v threadtime -v usec -v printable -v uid -D`):
//!
//! ```text
//! --------- beginning of system
//! MM-DD HH:MM:SS.uuuuuu   UID   PID   TID P TAG     : message
//! --------- beginning of main
//! MM-DD HH:MM:SS.uuuuuu  1000  1234  5678 I ActivityManager: Start proc ...
//! --------- switch to system
//! ```
//!
//! - **Timestamps** are formatted in local time (`MM-DD HH:MM:SS.uuuuuu`, microsecond precision):
//!   raw Android log datagrams wrapped inside Fuchsia FXT records (`Header::is_android_raw()`) by
//!   Starnix use the client-supplied `CLOCK_REALTIME` `(sec, nsec)` stored in the datagram, and
//!   native Fuchsia logs map `zx::BootInstant` to UTC using the current UTC clock transformation
//!   (falling back to `backstop + boot_time` before Timekeeper starts the UTC clock), sampled
//!   lazily per batch. The local UTC offset (including DST) is observed via the optional, weakly
//!   routed `fuchsia.time.TimezoneOffsetWatcher` protocol. When the protocol is routed, draining
//!   the log cursor is deferred briefly (up to 30 seconds) so early-boot logs in the ring buffer
//!   are formatted with the local offset; if unrouted (`PEER_CLOSED`) or if the initial wait times
//!   out, timestamps fall back to UTC and update live whenever an offset is subsequently reported.
//! - **UID / PID / TID** are right-aligned to a minimum width of 5 characters (`%5d %5d %5d`).
//!   UIDs are always numeric (matching `liblog/logprint.cpp` when `getpwuid` is unavailable or
//!   longer than 5 characters); Fuchsia logs use UID `0`.
//! - **Priority** is a single character (`V`/`D`/`I`/`W`/`E`/`F`/`S`, or `?` for unknown Android
//!   priorities).
//! - **Tag** is left-aligned to a minimum width of 8 bytes (`%-8s`), followed by `: `. Fuchsia
//!   logs include the component moniker leaf if not already in the record's tags, join multiple
//!   tags with `,` (no spaces), and replace `:` with `_`.
//! - **Message** splits on `\n` (repeating the full prefix on every line) and applies AOSP
//!   `convertPrintable` escaping (`\t`, printable ASCII, and valid UTF-8 pass through verbatim;
//!   `\` and C escapes `\a`/`\b`/`\n`/`\v`/`\f`/`\r` are backslash-escaped; remaining control
//!   bytes and invalid UTF-8 bytes are formatted as `\xHH`). Fuchsia records prepend `[file:line]`
//!   when present and append `key=value` fields plus `[dropped=N]` / `[rolled=N]`; raw Android
//!   records append `[rolled=N]` when ring-buffer eviction occurred.
//! - **Dividers (`-D`)** emit `--------- beginning of <buf>` the first time a buffer ID appears
//!   and `--------- switch to <buf>` when transitioning between buffers. Fuchsia component logs
//!   use `system`, Zircon `debuglog` (`./klog`) uses `kernel`, and Android records use their
//!   `log_id_t`.
//!
//! Raw Android datagrams wrapped in Fuchsia FXT records (`Header::is_android_raw()`) are decoded
//! directly on a zero-allocation fast path without constructing `Data<Logs>`. Standard Fuchsia FXT
//! records go through `Data<Logs>`.

mod format;
mod timezone;
mod writer;

use self::format::{
    DividerTracker, current_utc_offset_nanos, format_android_raw_into, format_log_into,
};
use self::timezone::{TimezoneWatcher, connect_timezone_watcher};
use self::writer::{DiskLogWriter, open_log_directory};
use crate::logs::repository::LogsRepository;
use crate::logs::shared_buffer::FilterCursor;
use diagnostics_data::{Data, Logs};
use fidl_fuchsia_diagnostics::StreamMode;
use fidl_fuchsia_time as ftime;
use fuchsia_async::Timer;
use fuchsia_inspect::{BoolProperty, Node, Property, UintProperty};
use futures::future::{Fuse, FusedFuture};
use futures::{FutureExt, select_biased};
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

const LOG_STORAGE_PATH: &str = "/logs";

/// Flush formatted logs once this many bytes accumulate in memory.
const BATCH_BUFFER_SIZE: usize = 64 * 1024;
/// Rotate the active file once it reaches 1 MiB.
const MAX_FILE_SIZE_BYTES: usize = 1024 * 1024;
/// Maximum number of archived generations (`logcat.001` .. `logcat.256`).
const MAX_ROTATED_FILES: usize = 256;
/// Maximum time a non-empty partial batch waits before flushing.
const IDLE_FLUSH_DURATION: Duration = Duration::from_secs(5);
/// Maximum time to defer draining early-boot logs while waiting for the first
/// `fuchsia.time.TimezoneOffsetWatcher` response.
const INITIAL_TZ_WAIT_DURATION: Duration = Duration::from_secs(30);
/// Backoff before reconnecting after a previously working `TimezoneOffsetWatcher` disconnects.
const TZ_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

/// Inspect state published under Archivist's `log_persistence` node.
///
/// Held by [`crate::archivist::Archivist`] for its lifetime on system Archivist instances so
/// Inspect continues to report `enabled: false` even when `log-storage` is unrouted and
/// [`launch_persist`] exits early.
#[derive(Debug)]
pub struct PersistInspect {
    _node: Node,
    enabled: BoolProperty,
    persisted_file_count: UintProperty,
}

impl PersistInspect {
    pub fn new(node: Node) -> Self {
        let enabled = node.create_bool("enabled", false);
        let persisted_file_count = node.create_uint("persisted_file_count", 0);
        Self { _node: node, enabled, persisted_file_count }
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        self.enabled.set(enabled);
    }

    pub(super) fn set_file_count(&self, count: usize) {
        self.persisted_file_count.set(count as u64);
    }
}

struct PersistConfig<G, C> {
    batch_size: usize,
    idle_flush: Duration,
    initial_tz_wait: Duration,
    tz_reconnect_backoff: Duration,
    get_utc_offset: G,
    connect_tz_watcher: C,
}

/// Drains immediately ready records from `cursor` into `buf` until one of:
/// - `buf.len() >= batch_size` (returns `true` so the caller flushes immediately),
/// - `buf` transitioned from empty to non-empty before `cursor` returned `Pending` (returns `true`
///   so the caller arms the idle-flush timer without busy-waking on subsequent items), or
/// - `cursor` ended (returns `false`).
async fn poll_and_format_log(
    cursor: &mut Pin<&mut FilterCursor>,
    buf: &mut Vec<u8>,
    batch_size: usize,
    dividers: &mut DividerTracker,
    get_utc_offset: &impl Fn() -> i64,
    tz_offset_secs: i64,
) -> bool {
    let was_empty = buf.is_empty();
    poll_fn(|cx| {
        let mut utc_offset = None;
        loop {
            if buf.len() >= batch_size {
                return Poll::Ready(true);
            }
            match cursor.as_mut().poll_next(cx) {
                Poll::Ready(Some(message)) => {
                    if let Ok((_, header, data)) = message.parse()
                        && header.is_android_raw()
                    {
                        format_android_raw_into(
                            buf,
                            header,
                            data,
                            message.dropped,
                            tz_offset_secs,
                            dividers,
                        );
                        continue;
                    }
                    if let Ok(log) = Data::<Logs>::try_from(message) {
                        let offset = *utc_offset.get_or_insert_with(get_utc_offset);
                        format_log_into(buf, &log, offset, tz_offset_secs, dividers);
                    }
                }
                Poll::Ready(None) => return Poll::Ready(false),
                Poll::Pending => {
                    if was_empty && !buf.is_empty() {
                        return Poll::Ready(true);
                    }
                    return Poll::Pending;
                }
            }
        }
    })
    .await
}

/// Runs the batching and idle-flush loop until `cursor` terminates, then flushes any remaining
/// buffered bytes and closes the active file.
async fn run_persist_loop<G, C>(
    writer: &mut DiskLogWriter,
    cursor: FilterCursor,
    stop: Pin<&mut impl FusedFuture<Output = ()>>,
    config: PersistConfig<G, C>,
) where
    G: Fn() -> i64,
    C: FnMut() -> Option<ftime::TimezoneOffsetWatcherProxy>,
{
    if writer.is_stopped() {
        writer.set_disabled();
        return;
    }

    let PersistConfig {
        batch_size,
        idle_flush,
        initial_tz_wait,
        tz_reconnect_backoff,
        get_utc_offset,
        connect_tz_watcher,
    } = config;
    let mut tz_watcher = TimezoneWatcher::new(connect_tz_watcher, tz_reconnect_backoff);
    tz_watcher.wait_for_initial(initial_tz_wait, stop).await;

    let mut buffer = Vec::with_capacity(batch_size);
    let mut dividers = DividerTracker::default();
    let mut log_cursor = pin!(cursor);
    let mut flush_timer = pin!(Fuse::terminated());

    loop {
        let tz_offset_secs = tz_watcher.offset_secs();
        select_biased! {
            _ = tz_watcher.wait_for_update().fuse() => {}
            has_more = poll_and_format_log(
                &mut log_cursor,
                &mut buffer,
                batch_size,
                &mut dividers,
                &get_utc_offset,
                tz_offset_secs,
            ).fuse() => {
                if !has_more {
                    break;
                }
                if buffer.len() >= batch_size {
                    writer.process_batch(&mut buffer).await;
                    if writer.is_stopped() {
                        break;
                    }
                    flush_timer.set(Fuse::terminated());
                } else if flush_timer.is_terminated() && !buffer.is_empty() {
                    flush_timer.set(Timer::new(idle_flush).fuse());
                }
            }
            _ = flush_timer => {
                if !buffer.is_empty() {
                    writer.process_batch(&mut buffer).await;
                    if writer.is_stopped() {
                        break;
                    }
                }
                flush_timer.set(Fuse::terminated());
            }
        }
    }

    if writer.is_stopped() {
        writer.set_disabled();
    } else if !buffer.is_empty() {
        writer.process_batch(&mut buffer).await;
        if writer.is_stopped() {
            writer.set_disabled();
        }
    }
    writer.close().await;
}

/// Launches background persistence of Archivist logs to rotating files in the optional `/logs`
/// directory capability (`log-storage`).
///
/// The directory is opened and probed asynchronously so Archivist's early bootstrap startup is not
/// blocked waiting for `#core` or cache storage. When the optional capability is not routed, this
/// returns immediately without allocating a log cursor or write buffer. `stop` cancels the
/// directory probe or initial timezone wait when Archivist shuts down so shutdown is never
/// delayed.
pub async fn launch_persist(
    logs_repo: Arc<LogsRepository>,
    inspect: Arc<PersistInspect>,
    stop: impl Future<Output = ()>,
) {
    let mut stop = pin!(stop.fuse());
    let mut open_fut = pin!(open_log_directory(LOG_STORAGE_PATH).fuse());
    let (log_dir, initial_entries) = select_biased! {
        _ = stop => return,
        opened = open_fut => match opened {
            Some(dir_and_entries) => dir_and_entries,
            None => return,
        },
    };

    let mut writer = DiskLogWriter::from_directory(
        log_dir,
        &initial_entries,
        MAX_FILE_SIZE_BYTES,
        MAX_ROTATED_FILES,
        inspect,
    )
    .await;
    if writer.is_stopped() {
        writer.set_disabled();
        return;
    }
    let cursor = logs_repo.logs_cursor_raw(StreamMode::SnapshotThenSubscribe, Vec::new());
    run_persist_loop(
        &mut writer,
        cursor,
        stop.as_mut(),
        PersistConfig {
            batch_size: BATCH_BUFFER_SIZE,
            idle_flush: IDLE_FLUSH_DURATION,
            initial_tz_wait: INITIAL_TZ_WAIT_DURATION,
            tz_reconnect_backoff: TZ_RECONNECT_BACKOFF,
            get_utc_offset: current_utc_offset_nanos,
            connect_tz_watcher: connect_timezone_watcher,
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::format::{LOG_ID_MAIN, NANOS_PER_SECOND, SAMPLE_EPOCH_SEC, TestAndroidRecord};
    use super::timezone::{next_watch_responder, send_offset_secs};
    use super::writer::open_test_writer;
    use super::*;
    use crate::identity::ComponentIdentity;
    use crate::logs::stats::LogStreamStats;
    use crate::logs::stored_message::StoredMessage;
    use crate::logs::testing::make_message;
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::{create_proxy, create_proxy_and_stream};
    use fidl_fuchsia_io as fio;
    use fuchsia_async::{Scope, Task};
    use fuchsia_inspect::Inspector;
    use futures::StreamExt;
    use futures::channel::{mpsc, oneshot};
    use moniker::ExtendedMoniker;
    use std::fs::read_to_string;
    use std::future::pending;
    use std::path::Path;
    use zx::BootInstant;

    async fn wait_for_file_contains(path: &Path, needle: &str) {
        for _ in 0..500 {
            if read_to_string(path).is_ok_and(|s| s.contains(needle)) {
                return;
            }
            Timer::new(Duration::from_millis(10)).await;
        }
        let display = path.display();
        let contents = read_to_string(path);
        panic!("timed out waiting for {needle:?} in {display}: {contents:?}");
    }

    #[fuchsia::test]
    async fn test_persist_inspect_disabled_by_default() {
        let inspector = Inspector::default();
        let _inspect =
            Arc::new(PersistInspect::new(inspector.root().create_child("log_persistence")));
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: false,
                persisted_file_count: 0u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_batch_and_android_raw() {
        let repo = LogsRepository::for_test(Scope::new());
        let identity = Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        ));
        let container = repo.get_log_container(Arc::clone(&identity));
        let stats = Arc::new(LogStreamStats::new(&Node::default(), &identity));

        container.ingest_message(make_message(
            "hello",
            Some("svc"),
            BootInstant::from_nanos(1_000_000),
        ));
        let (_, raw_bytes) = TestAndroidRecord {
            boot_ts_nanos: 2_000_000_000,
            lid: LOG_ID_MAIN,
            uid: 1000,
            pid: 200,
            tid: 300,
            sec: SAMPLE_EPOCH_SEC,
            nsec: 123_456_000,
            priority: 4,
            text: b"AndroidTag\0raw msg\0",
        }
        .build();
        container.ingest_message(StoredMessage::new(raw_bytes.into(), &stats).unwrap());
        container.ingest_message(make_message(
            "back",
            Some("svc"),
            BootInstant::from_nanos(3_000_000_000),
        ));

        let (temp_dir, mut writer, inspector) = open_test_writer(1024, 2).await;
        let cursor = repo.logs_cursor_raw(StreamMode::Snapshot, Vec::new());
        let mut never_stop = pin!(pending::<()>().fuse());
        // Small batch size forces mid-stream batch flushes while preserving divider tracking.
        run_persist_loop(
            &mut writer,
            cursor,
            never_stop.as_mut(),
            PersistConfig {
                batch_size: 16,
                idle_flush: Duration::from_secs(60),
                initial_tz_wait: Duration::ZERO,
                tz_reconnect_backoff: Duration::from_secs(1),
                get_utc_offset: || 0,
                connect_tz_watcher: || None,
            },
        )
        .await;

        assert_eq!(
            read_to_string(temp_dir.path().join("logcat")).unwrap(),
            "--------- beginning of system\n\
             01-01 00:00:00.001000     0     1     2 D app,svc : hello\n\
             --------- beginning of main\n\
             09-24 04:34:52.123456  1000   200   300 I AndroidTag: raw msg\n\
             --------- switch to system\n\
             01-01 00:00:03.000000     0     1     2 D app,svc : back\n"
        );
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 1u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_idle_flush_and_termination() {
        let repo = LogsRepository::for_test(Scope::new());
        let container = repo.get_log_container(Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        )));
        let (temp_dir, mut writer, _inspector) = open_test_writer(1024, 2).await;
        let logcat_path = temp_dir.path().join("logcat");
        let cursor = repo.logs_cursor_raw(StreamMode::SnapshotThenSubscribe, Vec::new());

        let task = Task::spawn(async move {
            let mut never_stop = pin!(pending::<()>().fuse());
            run_persist_loop(
                &mut writer,
                cursor,
                never_stop.as_mut(),
                PersistConfig {
                    batch_size: BATCH_BUFFER_SIZE,
                    idle_flush: Duration::from_millis(20),
                    initial_tz_wait: Duration::ZERO,
                    tz_reconnect_backoff: Duration::from_secs(1),
                    get_utc_offset: || 0,
                    connect_tz_watcher: || None,
                },
            )
            .await;
        });

        // A single short line stays well under `BATCH_BUFFER_SIZE`, so it only lands on disk via
        // the idle-flush timer while the subscription is still open.
        container.ingest_message(make_message("idle", Some("t"), BootInstant::from_nanos(0)));
        wait_for_file_contains(&logcat_path, "D app,t   : idle\n").await;

        // A second line written right before shutdown is flushed on EOF without a repeat divider.
        container.ingest_message(make_message("final", Some("t"), BootInstant::from_nanos(0)));
        repo.stop_accepting_new_log_sinks();
        repo.wait_for_termination().await;
        task.await;

        assert_eq!(
            read_to_string(&logcat_path).unwrap(),
            "--------- beginning of system\n\
             01-01 00:00:00.000000     0     1     2 D app,t   : idle\n\
             01-01 00:00:00.000000     0     1     2 D app,t   : final\n"
        );
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_timezone_initial_and_live_update() {
        let repo = LogsRepository::for_test(Scope::new());
        let container = repo.get_log_container(Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        )));
        let (temp_dir, mut writer, _inspector) = open_test_writer(1024, 2).await;
        let logcat_path = temp_dir.path().join("logcat");
        let (proxy, mut stream) = create_proxy_and_stream::<ftime::TimezoneOffsetWatcherMarker>();
        let mut initial_proxy = Some(proxy);
        let sample_utc_nanos = i64::from(SAMPLE_EPOCH_SEC) * NANOS_PER_SECOND;

        // Early-boot log buffered before the timezone offset is reported.
        container.ingest_message(make_message("early", Some("t"), BootInstant::from_nanos(0)));
        let cursor = repo.logs_cursor_raw(StreamMode::SnapshotThenSubscribe, Vec::new());

        let task = Task::spawn(async move {
            let mut never_stop = pin!(pending::<()>().fuse());
            run_persist_loop(
                &mut writer,
                cursor,
                never_stop.as_mut(),
                PersistConfig {
                    batch_size: 16,
                    idle_flush: Duration::from_secs(60),
                    initial_tz_wait: Duration::from_secs(60),
                    tz_reconnect_backoff: Duration::from_secs(1),
                    get_utc_offset: move || sample_utc_nanos,
                    connect_tz_watcher: move || initial_proxy.take(),
                },
            )
            .await;
        });

        // Draining is deferred until the initial WatchOffset responds.
        let initial_responder = next_watch_responder(&mut stream).await;
        assert!(!logcat_path.exists());

        // -8h shifts 2026-09-24 04:34:52Z to 09-23 20:34:52.
        send_offset_secs(initial_responder, -8 * 3600);
        let dst_responder = next_watch_responder(&mut stream).await;
        wait_for_file_contains(&logcat_path, "09-23 20:34:52.000000").await;

        // Live DST update to -7h applies before the next log is formatted (re-arming proves
        // the client already recorded the new offset).
        send_offset_secs(dst_responder, -7 * 3600);
        let _next_responder = next_watch_responder(&mut stream).await;
        container.ingest_message(make_message("dst", Some("t"), BootInstant::from_nanos(0)));

        repo.stop_accepting_new_log_sinks();
        repo.wait_for_termination().await;
        task.await;

        assert_eq!(
            read_to_string(&logcat_path).unwrap(),
            "--------- beginning of system\n\
             09-23 20:34:52.000000     0     1     2 D app,t   : early\n\
             09-23 21:34:52.000000     0     1     2 D app,t   : dst\n"
        );
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_timezone_unrouted_falls_back_immediately() {
        let repo = LogsRepository::for_test(Scope::new());
        let container = repo.get_log_container(Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        )));
        let (temp_dir, mut writer, _inspector) = open_test_writer(1024, 2).await;
        let (proxy, server_end) = create_proxy::<ftime::TimezoneOffsetWatcherMarker>();
        drop(server_end);
        let mut initial_proxy = Some(proxy);
        let mut connect_count = 0usize;
        let sample_utc_nanos = i64::from(SAMPLE_EPOCH_SEC) * NANOS_PER_SECOND;

        container.ingest_message(make_message("utc", Some("t"), BootInstant::from_nanos(0)));
        let cursor = repo.logs_cursor_raw(StreamMode::Snapshot, Vec::new());

        let mut never_stop = pin!(pending::<()>().fuse());
        run_persist_loop(
            &mut writer,
            cursor,
            never_stop.as_mut(),
            PersistConfig {
                batch_size: 16,
                idle_flush: Duration::from_secs(60),
                initial_tz_wait: Duration::from_secs(300),
                tz_reconnect_backoff: Duration::from_millis(1),
                get_utc_offset: move || sample_utc_nanos,
                connect_tz_watcher: || {
                    connect_count += 1;
                    initial_proxy.take()
                },
            },
        )
        .await;

        assert_eq!(connect_count, 1);
        assert_eq!(
            read_to_string(temp_dir.path().join("logcat")).unwrap(),
            "--------- beginning of system\n\
             09-24 04:34:52.000000     0     1     2 D app,t   : utc\n"
        );
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_timezone_timeout_then_late_update() {
        let repo = LogsRepository::for_test(Scope::new());
        let container = repo.get_log_container(Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        )));
        let (temp_dir, mut writer, _inspector) = open_test_writer(1024, 2).await;
        let logcat_path = temp_dir.path().join("logcat");
        let (proxy, mut stream) = create_proxy_and_stream::<ftime::TimezoneOffsetWatcherMarker>();
        let mut initial_proxy = Some(proxy);
        let sample_utc_nanos = i64::from(SAMPLE_EPOCH_SEC) * NANOS_PER_SECOND;

        container.ingest_message(make_message("before", Some("t"), BootInstant::from_nanos(0)));
        let cursor = repo.logs_cursor_raw(StreamMode::SnapshotThenSubscribe, Vec::new());

        let task = Task::spawn(async move {
            let mut never_stop = pin!(pending::<()>().fuse());
            run_persist_loop(
                &mut writer,
                cursor,
                never_stop.as_mut(),
                PersistConfig {
                    batch_size: 16,
                    idle_flush: Duration::from_secs(60),
                    initial_tz_wait: Duration::from_millis(20),
                    tz_reconnect_backoff: Duration::from_secs(1),
                    get_utc_offset: move || sample_utc_nanos,
                    connect_tz_watcher: move || initial_proxy.take(),
                },
            )
            .await;
        });

        // Hold the initial request open until the timeout lets the first log flush in UTC.
        let initial_responder = next_watch_responder(&mut stream).await;
        wait_for_file_contains(&logcat_path, "09-24 04:34:52.000000").await;

        // Answering the still-in-flight initial WatchOffset updates subsequent logs to +05:30.
        send_offset_secs(initial_responder, 5 * 3600 + 1800);
        let _next_responder = next_watch_responder(&mut stream).await;
        container.ingest_message(make_message("after", Some("t"), BootInstant::from_nanos(0)));

        repo.stop_accepting_new_log_sinks();
        repo.wait_for_termination().await;
        task.await;

        assert_eq!(
            read_to_string(&logcat_path).unwrap(),
            "--------- beginning of system\n\
             09-24 04:34:52.000000     0     1     2 D app,t   : before\n\
             09-24 10:04:52.000000     0     1     2 D app,t   : after\n"
        );
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_timezone_reconnects_after_drop() {
        let repo = LogsRepository::for_test(Scope::new());
        let container = repo.get_log_container(Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        )));
        let (temp_dir, mut writer, _inspector) = open_test_writer(1024, 2).await;
        let logcat_path = temp_dir.path().join("logcat");
        let (tx, mut rx) = mpsc::unbounded();
        let sample_utc_nanos = i64::from(SAMPLE_EPOCH_SEC) * NANOS_PER_SECOND;

        let cursor = repo.logs_cursor_raw(StreamMode::SnapshotThenSubscribe, Vec::new());
        let task = Task::spawn(async move {
            let mut never_stop = pin!(pending::<()>().fuse());
            run_persist_loop(
                &mut writer,
                cursor,
                never_stop.as_mut(),
                PersistConfig {
                    batch_size: 16,
                    idle_flush: Duration::from_secs(60),
                    initial_tz_wait: Duration::from_secs(60),
                    tz_reconnect_backoff: Duration::from_millis(10),
                    get_utc_offset: move || sample_utc_nanos,
                    connect_tz_watcher: move || {
                        let (proxy, stream) =
                            create_proxy_and_stream::<ftime::TimezoneOffsetWatcherMarker>();
                        let _ = tx.unbounded_send(stream);
                        Some(proxy)
                    },
                },
            )
            .await;
        });

        let mut stream1 = rx.next().await.unwrap();
        let initial_responder = next_watch_responder(&mut stream1).await;
        send_offset_secs(initial_responder, -8 * 3600);
        let second_responder = next_watch_responder(&mut stream1).await;
        container.ingest_message(make_message("first", Some("t"), BootInstant::from_nanos(0)));
        wait_for_file_contains(&logcat_path, "09-23 20:34:52.000000").await;

        // Dropping a previously working watcher triggers reconnection and applies the new offset.
        drop(second_responder);
        drop(stream1);
        let mut stream2 = rx.next().await.unwrap();
        let reconnect_responder = next_watch_responder(&mut stream2).await;
        send_offset_secs(reconnect_responder, 9 * 3600);
        let _next_responder = next_watch_responder(&mut stream2).await;
        container.ingest_message(make_message("second", Some("t"), BootInstant::from_nanos(0)));

        repo.stop_accepting_new_log_sinks();
        repo.wait_for_termination().await;
        task.await;

        assert_eq!(
            read_to_string(&logcat_path).unwrap(),
            "--------- beginning of system\n\
             09-23 20:34:52.000000     0     1     2 D app,t   : first\n\
             09-24 13:34:52.000000     0     1     2 D app,t   : second\n"
        );
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_exits_on_peer_closed_log_dir() {
        let repo = LogsRepository::for_test(Scope::new());
        let container = repo.get_log_container(Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        )));
        let (dir_proxy, dir_server) = create_proxy::<fio::DirectoryMarker>();
        drop(dir_server);
        let inspector = Inspector::default();
        let inspect =
            Arc::new(PersistInspect::new(inspector.root().create_child("log_persistence")));
        let mut writer = DiskLogWriter::from_directory(dir_proxy, &[], 1024, 2, inspect).await;
        assert!(writer.is_stopped());

        container.ingest_message(make_message("boom", Some("t"), BootInstant::from_nanos(0)));
        let cursor = repo.logs_cursor_raw(StreamMode::SnapshotThenSubscribe, Vec::new());

        // Even with an open subscription cursor and long timezone wait, a peer-closed `log_dir`
        // must cause `run_persist_loop` to exit immediately and clear `enabled` in Inspect.
        let mut never_stop = pin!(pending::<()>().fuse());
        run_persist_loop(
            &mut writer,
            cursor,
            never_stop.as_mut(),
            PersistConfig {
                batch_size: 16,
                idle_flush: Duration::from_secs(60),
                initial_tz_wait: Duration::from_secs(300),
                tz_reconnect_backoff: Duration::from_secs(1),
                get_utc_offset: || 0,
                connect_tz_watcher: || {
                    panic!("should not connect TimezoneOffsetWatcher when writer is stopped")
                },
            },
        )
        .await;
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: false,
                persisted_file_count: 0u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_run_persist_loop_stop_cancels_initial_tz_wait_and_flushes() {
        let repo = LogsRepository::for_test(Scope::new());
        let container = repo.get_log_container(Arc::new(ComponentIdentity::new(
            ExtendedMoniker::parse_str("./core/app").unwrap(),
            "fuchsia-pkg://core-app",
        )));
        let (temp_dir, mut writer, _inspector) = open_test_writer(1024, 2).await;
        let logcat_path = temp_dir.path().join("logcat");
        let (proxy, mut stream) = create_proxy_and_stream::<ftime::TimezoneOffsetWatcherMarker>();
        let mut initial_proxy = Some(proxy);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let sample_utc_nanos = i64::from(SAMPLE_EPOCH_SEC) * NANOS_PER_SECOND;

        container.ingest_message(make_message("shutdown", Some("t"), BootInstant::from_nanos(0)));
        let cursor = repo.logs_cursor_raw(StreamMode::SnapshotThenSubscribe, Vec::new());

        let task = Task::spawn(async move {
            let mut stop = pin!(
                async move {
                    let _ = stop_rx.await;
                }
                .fuse()
            );
            run_persist_loop(
                &mut writer,
                cursor,
                stop.as_mut(),
                PersistConfig {
                    batch_size: 16,
                    idle_flush: Duration::from_secs(60),
                    initial_tz_wait: Duration::from_secs(300),
                    tz_reconnect_backoff: Duration::from_secs(1),
                    get_utc_offset: move || sample_utc_nanos,
                    connect_tz_watcher: move || initial_proxy.take(),
                },
            )
            .await;
        });

        // Hold the initial WatchOffset open; signaling stop + repo termination must cancel the
        // 300s wait immediately and flush buffered early-boot logs in UTC.
        let _pending_responder = next_watch_responder(&mut stream).await;
        assert!(!logcat_path.exists());

        repo.stop_accepting_new_log_sinks();
        let _ = stop_tx.send(());
        repo.wait_for_termination().await;
        task.await;

        assert_eq!(
            read_to_string(&logcat_path).unwrap(),
            "--------- beginning of system\n\
             09-24 04:34:52.000000     0     1     2 D app,t   : shutdown\n"
        );
    }
}
