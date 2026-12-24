// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Rotating disk writer for persisted `logcat` / `logcat.NNN` files.

use super::PersistInspect;
use fidl::endpoints::{Proxy, create_proxy};
use fidl_fuchsia_io as fio;
use fuchsia_fs::directory::{DirEntry, DirentKind, open_in_namespace, readdir};
use fuchsia_fs::file::write as write_file;
use futures::StreamExt;
use log::{info, warn};
use std::sync::Arc;
use thiserror::Error;

const ACTIVE_LOG_NAME: &str = "logcat";
const ROTATED_LOG_PREFIX: &str = "logcat.";

/// Failure modes when opening or creating the active `logcat` file.
#[derive(Debug, Error)]
enum OpenActiveFileError {
    #[error("Failed to open logcat file in log_dir: {0:?}")]
    Open(fidl::Error),
    #[error("Failed waiting for OnRepresentation on logcat file: {0:?}")]
    Representation(fidl::Error),
    #[error("Unexpected event on logcat file: {0:?}")]
    UnexpectedEvent(Option<Box<fio::FileEvent>>),
}

/// Currently open active `logcat` handle bundled with its tracked byte length so closing or
/// reopening always updates handle and size atomically.
struct ActiveFile {
    proxy: fio::FileProxy,
    size: usize,
}

impl ActiveFile {
    /// Returns `true` if the open file has been unlinked from its directory (e.g. by a cache
    /// clear). Errors conservatively return `false` so transient failures do not churn handles.
    async fn is_unlinked(&self) -> bool {
        matches!(
            self.proxy.get_attributes(fio::NodeAttributesQuery::LINK_COUNT).await,
            Ok(Ok((_, immutable))) if immutable.link_count == Some(0)
        )
    }
}

/// Opens or creates `ACTIVE_LOG_NAME` in append mode and returns the file proxy together with its
/// current byte size from `OnRepresentation` (so reopening an existing `logcat` after an error
/// preserves accurate rotation accounting).
async fn open_active_file(
    log_dir: &fio::DirectoryProxy,
) -> Result<ActiveFile, OpenActiveFileError> {
    let (proxy, server_end) = create_proxy::<fio::FileMarker>();
    let flags = fio::Flags::PROTOCOL_FILE
        | fio::Flags::FLAG_MAYBE_CREATE
        | fio::Flags::FILE_APPEND
        | fio::Flags::FLAG_SEND_REPRESENTATION
        | fio::PERM_READABLE
        | fio::PERM_WRITABLE;
    let options = fio::Options {
        attributes: Some(fio::NodeAttributesQuery::CONTENT_SIZE),
        ..Default::default()
    };
    log_dir
        .open(ACTIVE_LOG_NAME, flags, &options, server_end.into_channel())
        .map_err(OpenActiveFileError::Open)?;
    match proxy.take_event_stream().next().await {
        Some(Ok(fio::FileEvent::OnRepresentation {
            payload: fio::Representation::File(fio::FileInfo { attributes, .. }),
        })) => {
            let size = attributes
                .and_then(|attrs| attrs.immutable_attributes.content_size)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            Ok(ActiveFile { proxy, size })
        }
        Some(Err(err)) => Err(OpenActiveFileError::Representation(err)),
        None => Err(OpenActiveFileError::UnexpectedEvent(None)),
        Some(Ok(other)) => Err(OpenActiveFileError::UnexpectedEvent(Some(Box::new(other)))),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct LogDirSummary {
    has_active: bool,
    max_rotated: usize,
    file_count: usize,
}

/// Summarizes persisted log files (`logcat` and `logcat.NNN`) in `entries`, ignoring unrelated
/// entries and non-file directory entries.
fn summarize_entries(entries: &[DirEntry]) -> LogDirSummary {
    let mut summary = LogDirSummary::default();
    for entry in entries {
        if entry.kind != DirentKind::File {
            continue;
        }
        if entry.name == ACTIVE_LOG_NAME {
            summary.has_active = true;
            summary.file_count += 1;
        } else if let Some(num_str) = entry.name.strip_prefix(ROTATED_LOG_PREFIX)
            && let Ok(idx) = num_str.parse::<usize>()
        {
            summary.max_rotated = summary.max_rotated.max(idx);
            summary.file_count += 1;
        }
    }
    summary
}

async fn scan_log_dir(
    log_dir: &fio::DirectoryProxy,
) -> Result<LogDirSummary, fuchsia_fs::directory::EnumerateError> {
    readdir(log_dir).await.map(|entries| summarize_entries(&entries))
}

/// Opens `path` read-write and verifies it is reachable with an initial `readdir`.
///
/// Opening a weakly routed optional directory succeeds optimistically on the client side, so
/// `readdir` both confirms the capability is backed and returns the initial file list for startup
/// rotation.
pub(super) async fn open_log_directory(path: &str) -> Option<(fio::DirectoryProxy, Vec<DirEntry>)> {
    let dir = match open_in_namespace(path, fio::PERM_READABLE | fio::PERM_WRITABLE) {
        Ok(dir) => dir,
        Err(err) => {
            info!(path, err:?; "Log storage directory not in namespace; persistence disabled");
            return None;
        }
    };
    match readdir(&dir).await {
        Ok(entries) => Some((dir, entries)),
        Err(err) => {
            info!(path, err:?; "Log storage directory unavailable; persistence disabled");
            None
        }
    }
}

/// Chooses the byte prefix of `bytes` to write before rotating when `needed` bytes remain until
/// `max_file_size` (`bytes.len() >= needed` and `!bytes.is_empty()`).
///
/// Cuts cleanly on a line boundary matching AOSP `logcat.cpp`:
/// 1. If a line already ends right at `needed`, split at `needed`.
/// 2. Otherwise include the remainder of the line spanning `needed` (first `\n` at/after `needed`).
/// 3. If no newline follows `needed`, fall back to the last `\n` before `needed`.
/// 4. If `bytes` contains no newline at all, take the entire slice to guarantee forward progress.
fn split_at_newline_boundary(bytes: &[u8], needed: usize) -> usize {
    if needed > 0 && bytes[needed - 1] == b'\n' {
        return needed;
    }
    bytes[needed..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|pos| needed + pos + 1)
        .or_else(|| bytes[..needed].iter().rposition(|&b| b == b'\n').map(|pos| pos + 1))
        .unwrap_or(bytes.len())
}

/// Appends formatted log bytes to `logcat` via async FIDL `File.Write` and rotates archived files
/// (`logcat.001` .. `logcat.<max_files>`).
pub(super) struct DiskLogWriter {
    log_dir: fio::DirectoryProxy,
    active_file: Option<ActiveFile>,
    max_file_size: usize,
    max_files: usize,
    /// Tracks whether the most recent open, write, or rotation failed, so persistent errors (such
    /// as `NO_SPACE`) emit a single warning on the healthy-to-failing transition rather than
    /// feeding Archivist's own ring buffer in an endless 5-second warning loop.
    write_failed: bool,
    inspect: Arc<PersistInspect>,
    known_file_count: usize,
    has_active_on_disk: bool,
}

impl DiskLogWriter {
    pub(super) async fn from_directory(
        log_dir: fio::DirectoryProxy,
        initial_entries: &[DirEntry],
        max_file_size: usize,
        max_files: usize,
        inspect: Arc<PersistInspect>,
    ) -> Self {
        info!("Log storage directory available; starting persistent log writes");
        inspect.set_enabled(true);
        let summary = summarize_entries(initial_entries);
        inspect.set_file_count(summary.file_count);
        let mut writer = Self {
            log_dir,
            active_file: None,
            max_file_size,
            max_files,
            write_failed: false,
            inspect,
            known_file_count: summary.file_count,
            has_active_on_disk: summary.has_active,
        };
        if summary.has_active && writer.rotate_with_max(summary.max_rotated).await {
            writer.refresh_inspect_from_dir().await;
        }
        writer
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.log_dir.is_closed()
    }

    pub(super) fn set_disabled(&self) {
        self.inspect.set_enabled(false);
    }

    async fn refresh_inspect_from_dir(&mut self) {
        if let Ok(summary) = scan_log_dir(&self.log_dir).await {
            self.known_file_count = summary.file_count;
            self.has_active_on_disk = summary.has_active;
            self.inspect.set_file_count(summary.file_count);
        }
    }

    fn warn_once(&mut self, msg: std::fmt::Arguments<'_>) {
        if !self.write_failed {
            warn!("{msg}");
            self.write_failed = true;
        }
    }

    fn rotated_file_name(index: usize) -> String {
        format!("{ROTATED_LOG_PREFIX}{index:03}")
    }

    async fn ensure_active_file(&mut self) -> Option<&mut ActiveFile> {
        if self.active_file.is_none() {
            match open_active_file(&self.log_dir).await {
                Ok(active) => {
                    self.active_file = Some(active);
                    if !self.has_active_on_disk {
                        self.has_active_on_disk = true;
                        self.known_file_count = self.known_file_count.saturating_add(1);
                        self.inspect.set_file_count(self.known_file_count);
                    }
                }
                Err(err) => {
                    self.warn_once(format_args!("{err}"));
                    return None;
                }
            }
        }
        self.active_file.as_mut()
    }

    /// Closes the active file, re-scans the directory, and rotates `logcat` into `logcat.001`.
    /// Returns `true` if `logcat` was rotated (or already absent, e.g. after a cache clear) and
    /// `false` if rotation failed so callers can stop retrying within the same batch.
    async fn rotate(&mut self) -> bool {
        self.close().await;

        // Re-scan before rotating so external cache clears (`DeleteAllStorageContents`) avoid
        // issuing failing renames across removed files.
        let summary = match scan_log_dir(&self.log_dir).await {
            Ok(summary) => summary,
            Err(err) => {
                self.warn_once(format_args!(
                    "Failed to scan log directory during rotation: {err:?}"
                ));
                return false;
            }
        };
        if !summary.has_active {
            self.known_file_count = summary.file_count;
            self.has_active_on_disk = false;
            self.inspect.set_file_count(summary.file_count);
            return true;
        }
        if !self.rotate_with_max(summary.max_rotated).await {
            return false;
        }
        self.refresh_inspect_from_dir().await;
        true
    }

    fn check_rotation_result(
        &mut self,
        op: &str,
        res: Result<Result<(), i32>, fidl::Error>,
    ) -> bool {
        match res {
            Ok(Ok(())) => true,
            Ok(Err(status)) if zx::Status::err_from_raw(status) == zx::Status::NOT_FOUND => true,
            Ok(Err(status)) => {
                let status = zx::Status::err_from_raw(status);
                self.warn_once(format_args!("Failed to {op}: {status}"));
                false
            }
            Err(err) => {
                self.warn_once(format_args!("Failed to {op}: {err:?}"));
                false
            }
        }
    }

    /// Shifts existing `logcat.NNN` files up by one generation (evicting `logcat.<max_files>`)
    /// and renames `logcat` to `logcat.001`, fetching the directory token once per rotation.
    async fn rotate_with_max(&mut self, max_existing: usize) -> bool {
        if self.max_files == 0 {
            let res = self.log_dir.unlink(ACTIVE_LOG_NAME, &fio::UnlinkOptions::default()).await;
            return self.check_rotation_result("unlink active logcat file", res);
        }

        let rotated = max_existing.min(self.max_files);
        if rotated >= self.max_files {
            let oldest = Self::rotated_file_name(self.max_files);
            let res = self.log_dir.unlink(&oldest, &fio::UnlinkOptions::default()).await;
            if !self.check_rotation_result("evict oldest rotated logcat file", res) {
                return false;
            }
        }

        let token = match self.log_dir.get_token().await {
            Ok(Ok(token)) => token,
            Ok(Err(status)) => {
                let status = zx::Status::err_from_raw(status);
                self.warn_once(format_args!(
                    "Failed to get log directory token for rotation: {status}"
                ));
                return false;
            }
            Err(err) => {
                self.warn_once(format_args!(
                    "Failed to get log directory token for rotation: {err:?}"
                ));
                return false;
            }
        };

        let top = rotated.min(self.max_files - 1);
        for i in (1..=top).rev() {
            let dup = match token.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                Ok(dup) => dup,
                Err(status) => {
                    self.warn_once(format_args!(
                        "Failed to duplicate log directory token: {status}"
                    ));
                    return false;
                }
            };
            let src = Self::rotated_file_name(i);
            let dst = Self::rotated_file_name(i + 1);
            let res = self.log_dir.rename(&src, dup, &dst).await;
            if !self.check_rotation_result("shift rotated logcat file", res) {
                return false;
            }
        }

        let res = self.log_dir.rename(ACTIVE_LOG_NAME, token, &Self::rotated_file_name(1)).await;
        self.check_rotation_result("rotate active logcat file", res)
    }

    pub(super) async fn close(&mut self) {
        if let Some(active) = self.active_file.take() {
            let _ = active.proxy.close().await;
        }
    }

    async fn write_bytes(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let max_file_size = self.max_file_size;
            let Some(active) = self.ensure_active_file().await else {
                break;
            };
            if active.size >= max_file_size {
                if !self.rotate().await {
                    break;
                }
                continue;
            }
            let take = if active.size.saturating_add(bytes.len()) < max_file_size {
                bytes.len()
            } else {
                let needed = max_file_size.saturating_sub(active.size);
                split_at_newline_boundary(bytes, needed)
            };
            if let Err(err) = write_file(&active.proxy, &bytes[..take]).await {
                self.warn_once(format_args!("Failed to append log batch to logcat file: {err:?}"));
                self.close().await;
                break;
            }
            active.size = active.size.saturating_add(take);
            let should_rotate = active.size >= max_file_size;
            bytes = &bytes[take..];

            if should_rotate && !self.rotate().await {
                break;
            }
            self.write_failed = false;
        }
    }

    /// Flushes `buffer` to disk and clears it while retaining its heap capacity for reuse.
    pub(super) async fn process_batch(&mut self, buffer: &mut Vec<u8>) {
        if let Some(active) = &self.active_file
            && active.is_unlinked().await
        {
            info!("Active logcat file was unlinked; releasing handle and reopening");
            self.close().await;
            self.refresh_inspect_from_dir().await;
        }
        self.write_bytes(buffer).await;
        buffer.clear();
    }
}

#[cfg(test)]
pub(super) async fn open_test_writer(
    max_file_size: usize,
    max_files: usize,
) -> (tempfile::TempDir, DiskLogWriter, fuchsia_inspect::Inspector) {
    let temp_dir = tempfile::tempdir().unwrap();
    let inspector = fuchsia_inspect::Inspector::default();
    let inspect = Arc::new(PersistInspect::new(inspector.root().create_child("log_persistence")));
    let (dir_proxy, entries) = open_log_directory(temp_dir.path().to_str().unwrap()).await.unwrap();
    let writer =
        DiskLogWriter::from_directory(dir_proxy, &entries, max_file_size, max_files, inspect).await;
    (temp_dir, writer, inspector)
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_assertions::assert_data_tree;
    use fuchsia_inspect::Inspector;
    use std::fs::{
        create_dir, read_dir, read_to_string, remove_dir_all, remove_file, write as fs_write,
    };
    use tempfile::tempdir;

    #[fuchsia::test]
    fn test_summarize_entries() {
        let file = |name: &str| DirEntry { name: name.to_string(), kind: DirentKind::File };
        let dir = |name: &str| DirEntry { name: name.to_string(), kind: DirentKind::Directory };
        assert_eq!(summarize_entries(&[]), LogDirSummary::default());
        assert_eq!(
            summarize_entries(&[
                file("unrelated"),
                file("logcat."),
                file("logcat.bak"),
                file("logcat.002"),
                file("logcat.010"),
                file("logcat"),
                dir("logcat.099"),
            ]),
            LogDirSummary { has_active: true, max_rotated: 10, file_count: 3 }
        );
        assert_eq!(
            summarize_entries(&[file("logcat.003")]),
            LogDirSummary { has_active: false, max_rotated: 3, file_count: 1 }
        );
    }

    #[fuchsia::test]
    fn test_split_at_newline_boundary() {
        // Line ends right at `needed`: split cleanly without dragging in the next line.
        assert_eq!(split_at_newline_boundary(b"123456789\nnext\n", 10), 10);
        // Line crosses `needed`: advance to include the terminating newline.
        assert_eq!(split_at_newline_boundary(b"1234567890ab\nnext\n", 10), 13);
        // No newline at/after `needed`: fall back to the last newline before `needed`.
        assert_eq!(split_at_newline_boundary(b"12345\n67890no_nl", 10), 6);
        // No newline anywhere: consume the whole slice to guarantee progress.
        assert_eq!(split_at_newline_boundary(b"0123456789abcdef", 10), 16);
        // `needed == 0` splits after the first line.
        assert_eq!(split_at_newline_boundary(b"abc\ndef\n", 0), 4);
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_append_and_rotate() {
        let (temp_dir, mut writer, inspector) = open_test_writer(20, 2).await;
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 0u64,
            }
        });

        let mut buf = b"line1\n".to_vec();
        writer.process_batch(&mut buf).await;
        assert!(buf.is_empty());

        let logcat_path = temp_dir.path().join("logcat");
        assert_eq!(read_to_string(&logcat_path).unwrap(), "line1\n");
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 1u64,
            }
        });

        // Appending past `max_file_size` (20 bytes) rotates `logcat` -> `logcat.001` at `\n`.
        buf.extend_from_slice(b"line2_long_enough\nline3\n");
        writer.process_batch(&mut buf).await;
        assert_eq!(
            read_to_string(temp_dir.path().join("logcat.001")).unwrap(),
            "line1\nline2_long_enough\n"
        );
        assert_eq!(read_to_string(&logcat_path).unwrap(), "line3\n");
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 2u64,
            }
        });

        // Reaching `max_file_size` exactly on a newline rotates before writing the next line.
        buf.extend_from_slice(b"0123456789abc\nafter\n");
        writer.process_batch(&mut buf).await;
        assert_eq!(
            read_to_string(temp_dir.path().join("logcat.001")).unwrap(),
            "line3\n0123456789abc\n"
        );
        assert_eq!(read_to_string(&logcat_path).unwrap(), "after\n");
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 3u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_evicts_beyond_max_files() {
        let (temp_dir, mut writer, inspector) = open_test_writer(8, 2).await;
        let mut buf = b"1111111\n2222222\n3333333\n444\n".to_vec();
        writer.process_batch(&mut buf).await;

        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "444\n");
        assert_eq!(read_to_string(temp_dir.path().join("logcat.001")).unwrap(), "3333333\n");
        assert_eq!(read_to_string(temp_dir.path().join("logcat.002")).unwrap(), "2222222\n");
        assert!(!temp_dir.path().join("logcat.003").exists());
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 3u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_rotates_existing_on_startup_and_clamps() {
        let temp_dir = tempdir().unwrap();
        fs_write(temp_dir.path().join("logcat"), "prev_active\n").unwrap();
        fs_write(temp_dir.path().join("logcat.001"), "prev_1\n").unwrap();
        fs_write(temp_dir.path().join("logcat.002"), "prev_2\n").unwrap();
        fs_write(temp_dir.path().join("logcat.009"), "stale\n").unwrap();

        let inspector = Inspector::default();
        let inspect =
            Arc::new(PersistInspect::new(inspector.root().create_child("log_persistence")));
        let (dir_proxy, entries) =
            open_log_directory(temp_dir.path().to_str().unwrap()).await.unwrap();
        let _writer = DiskLogWriter::from_directory(dir_proxy, &entries, 64, 2, inspect).await;

        assert!(!temp_dir.path().join("logcat").exists());
        assert_eq!(read_to_string(temp_dir.path().join("logcat.001")).unwrap(), "prev_active\n");
        assert_eq!(read_to_string(temp_dir.path().join("logcat.002")).unwrap(), "prev_1\n");
        // `logcat.001`, `logcat.002`, plus untouched `logcat.009`.
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 3u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_zero_max_files_unlinks_active() {
        let (temp_dir, mut writer, inspector) = open_test_writer(8, 0).await;
        let mut buf = b"1111111\n222\n".to_vec();
        writer.process_batch(&mut buf).await;

        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "222\n");
        assert!(!temp_dir.path().join("logcat.001").exists());
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 1u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_rotation_failure_stops_batch() {
        let (temp_dir, mut writer, _inspector) = open_test_writer(8, 1).await;
        // A non-empty `logcat.001` directory causes renaming `logcat` -> `logcat.001` to fail.
        let blocker = temp_dir.path().join("logcat.001");
        create_dir(&blocker).unwrap();
        fs_write(blocker.join("keep"), "x").unwrap();

        let mut buf = b"1111111\n2222222\n3333333\n".to_vec();
        writer.process_batch(&mut buf).await;
        assert!(writer.write_failed);
        // Stopped after the first failed rotation rather than thrashing across remaining lines.
        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "1111111\n");

        // Reopening an already-full `logcat` rotates before appending rather than growing it.
        buf.extend_from_slice(b"blocked\n");
        writer.process_batch(&mut buf).await;
        assert!(writer.write_failed);
        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "1111111\n");

        // Once the blocker is cleared, the next batch rotates the full `logcat` before appending
        // and clears `write_failed`.
        remove_dir_all(&blocker).unwrap();
        buf.extend_from_slice(b"333\n");
        writer.process_batch(&mut buf).await;
        assert!(!writer.write_failed);
        assert_eq!(read_to_string(temp_dir.path().join("logcat.001")).unwrap(), "1111111\n");
        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "333\n");
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_shift_failure_preserves_rotated_file() {
        let (temp_dir, mut writer, _inspector) = open_test_writer(8, 3).await;
        let mut buf = b"1111111\n".to_vec();
        writer.process_batch(&mut buf).await;
        assert_eq!(read_to_string(temp_dir.path().join("logcat.001")).unwrap(), "1111111\n");

        // Block shifting `logcat.001` -> `logcat.002` with a non-empty directory (`summarize_entries`
        // ignores directories, so `rotate_with_max` attempts `rename("logcat.001", "logcat.002")`).
        let blocker = temp_dir.path().join("logcat.002");
        create_dir(&blocker).unwrap();
        fs_write(blocker.join("keep"), "x").unwrap();

        buf.extend_from_slice(b"2222222\n");
        writer.process_batch(&mut buf).await;
        assert!(writer.write_failed);
        // Must abort before overwriting `logcat.001` with the active `logcat`.
        assert_eq!(read_to_string(temp_dir.path().join("logcat.001")).unwrap(), "1111111\n");
        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "2222222\n");
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_reopen_preserves_content_size() {
        let (temp_dir, mut writer, _inspector) = open_test_writer(20, 2).await;
        let mut buf = b"0123456789a\n".to_vec(); // 12 bytes
        writer.process_batch(&mut buf).await;

        // Simulate closing after a transient error while `logcat` remains on disk with 12 bytes.
        writer.close().await;

        // Appending 10 more bytes (12 + 10 >= 20) must use `CONTENT_SIZE` from `OnRepresentation`
        // and rotate after the spanning line rather than undercounting the active file size.
        buf.extend_from_slice(b"bcdefghij\nnext\n");
        writer.process_batch(&mut buf).await;
        assert_eq!(
            read_to_string(temp_dir.path().join("logcat.001")).unwrap(),
            "0123456789a\nbcdefghij\n"
        );
        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "next\n");
    }

    #[fuchsia::test]
    async fn test_disk_log_writer_recovers_after_cache_clear() {
        let (temp_dir, mut writer, inspector) = open_test_writer(10, 4).await;
        let mut buf = b"first_line_\nsecond_line\nthird\n".to_vec();
        writer.process_batch(&mut buf).await;
        assert!(temp_dir.path().join("logcat.002").exists());
        assert!(temp_dir.path().join("logcat").exists());
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 3u64,
            }
        });

        // Simulate `cache_manager` clearing all contents inside the `/cache` root.
        for entry in read_dir(temp_dir.path()).unwrap() {
            remove_file(entry.unwrap().path()).unwrap();
        }

        // Next batch detects the unlinked active file, releases it, and recreates `logcat`.
        buf.extend_from_slice(b"fresh\n");
        writer.process_batch(&mut buf).await;
        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "fresh\n");
        assert!(!temp_dir.path().join("logcat.001").exists());
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 1u64,
            }
        });

        // Subsequent rotation starts cleanly at `logcat.001`.
        buf.extend_from_slice(b"overflow_line\nnext\n");
        writer.process_batch(&mut buf).await;
        assert_eq!(
            read_to_string(temp_dir.path().join("logcat.001")).unwrap(),
            "fresh\noverflow_line\n"
        );
        assert_eq!(read_to_string(temp_dir.path().join("logcat")).unwrap(), "next\n");
        assert!(!temp_dir.path().join("logcat.002").exists());

        // Removing everything externally before `rotate` is a safe no-op.
        for entry in read_dir(temp_dir.path()).unwrap() {
            remove_file(entry.unwrap().path()).unwrap();
        }
        assert!(writer.rotate().await);
        assert!(!temp_dir.path().join("logcat.001").exists());
        assert_data_tree!(inspector, root: {
            log_persistence: {
                enabled: true,
                persisted_file_count: 0u64,
            }
        });
    }

    #[fuchsia::test]
    async fn test_open_log_directory_missing_returns_none() {
        assert!(open_log_directory("/nonexistent-log-storage").await.is_none());
    }
}
