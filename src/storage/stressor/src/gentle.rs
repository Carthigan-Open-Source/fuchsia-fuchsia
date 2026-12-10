// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Default stressor variant that exercises open, close, create, unlink, sparse read/write,
//! partial/aligned truncate, and sync operations while cycling volume usage between 80% and 100%
//! (`ENOSPC`) so average disk utilization stays near 90%.
//!
//! `StorageFull` (`ENOSPC`) is tolerated only on potentially space-allocating operations
//! (`CREATE_FILE`, `WRITE`, `set_len(new_len > 0)`, and `sync_all` when concurrent workers may
//! have dirtied pages); all other errors panic immediately, including any failure on
//! `DELETE_FILE`, `READ`, or `set_len(0)` at `ENOSPC`.

use fidl_fuchsia_io as fio;
use fuchsia_sync::{Mutex, RwLock};
use rand::RngExt as _;
use rand::distr::Distribution as _;
use rand::distr::weighted::WeightedIndex;
use rand::seq::IndexedRandom as _;
use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const OPEN_FILE: usize = 0;
const CLOSE_FILE: usize = 1;
const CREATE_FILE: usize = 2;
const DELETE_FILE: usize = 3;
const READ: usize = 4;
const WRITE: usize = 5;
const TRUNCATE: usize = 6;
const NUM_OPS: usize = 7;

/// Exceeds Fxfs `DIRENT_CACHE_LIMIT` so directory and node caches are actively evicted.
const DEFAULT_TARGET_FILES: usize = 3_000;
const _: () = assert!(DEFAULT_TARGET_FILES > crate::DIRENT_CACHE_LIMIT);
const MIN_TARGET_FILES: u64 = 16;
const MIN_AVG_BYTES_PER_FILE: u64 = 64 * 1024;
const MIN_MAX_FILE_BYTES: u64 = 100_000;
const TARGET_OPEN_FILES: f64 = 32.0;

/// Oscillating linearly between 80% and 100% (`ENOSPC`) yields a 90% average fill while
/// guaranteeing every cycle exercises `ENOSPC` and subsequent space reclamation.
const LOW_WATER_PERCENT: u64 = 80;

/// Number of `StorageFull` hits to observe at the top of each fill phase before draining so
/// concurrent `CREATE_FILE` and `WRITE` `ENOSPC` rollback paths are exercised every cycle.
const ENOSPC_BURST_TARGET: u64 = 16;

/// Refresh volume usage from the filesystem every 256 worker operations (in addition to the 10s
/// status loop) so phase transitions track actual block and metadata usage closely.
const QUERY_USAGE_INTERVAL_MASK: u64 = 0xff;

const MAX_IO_BYTES: usize = 1024 * 1024;
const MIN_MEAN_WRITE_BYTES: u64 = 10_000;
const MAX_MEAN_WRITE_BYTES: u64 = 256 * 1024;
const FALLBACK_VOLUME_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TRACKED_VOLUME_BYTES: u64 = 16 << 40;
const PAGE_SIZE: u64 = 4096;

/// Queries `(used_bytes, total_bytes)` for the target filesystem volume.
pub trait VolumeInfoProvider: Send + Sync {
    fn query_usage(&self) -> (u64, u64);
}

pub(crate) struct DirectoryVolumeInfo {
    dir: fio::DirectorySynchronousProxy,
}

impl DirectoryVolumeInfo {
    pub(crate) fn open(base_dir: &Path) -> Self {
        let file = File::open(base_dir)
            .unwrap_or_else(|e| panic!("Failed to open stressor directory {base_dir:?}: {e:?}"));
        let channel = fdio::transfer_fd(file)
            .unwrap_or_else(|e| panic!("Failed to transfer directory fd for {base_dir:?}: {e:?}"));
        let dir = fio::DirectorySynchronousProxy::new(zx::Channel::from(channel));
        Self { dir }
    }
}

impl VolumeInfoProvider for DirectoryVolumeInfo {
    fn query_usage(&self) -> (u64, u64) {
        let (status, info) = self
            .dir
            .query_filesystem(zx::MonotonicInstant::INFINITE)
            .expect("query_filesystem FIDL call failed");
        assert_eq!(status, 0, "query_filesystem returned non-OK status: {status}");
        let info = info.expect("query_filesystem returned empty FilesystemInfo");
        let total = if info.total_bytes == 0 || info.total_bytes > MAX_TRACKED_VOLUME_BYTES {
            FALLBACK_VOLUME_BYTES
        } else {
            info.total_bytes
        };
        (info.used_bytes, total)
    }
}

#[derive(Debug, Eq, PartialEq)]
struct FileState {
    path: PathBuf,
}

#[derive(Debug)]
struct UsageState {
    total_bytes: u64,
    used_bytes: u64,
    filling: bool,
    cycle_enospc_hits: u64,
    total_enospc_hits: u64,
}

impl UsageState {
    fn low_water_bytes(&self) -> u64 {
        (self.total_bytes / 100).saturating_mul(LOW_WATER_PERCENT)
    }
}

/// Stressor that exercises all basic file operations while cycling volume usage between 80% and
/// 100% (`ENOSPC`) for an average fill of ~90%.
pub struct Stressor {
    base_dir: PathBuf,
    volume_info: Box<dyn VolumeInfoProvider>,
    usage: Mutex<UsageState>,

    /// Lock-free mirror of `usage.lock().filling` for hot-path operation weighting.
    filling: AtomicBool,
    total_ops: AtomicU64,
    target_files: usize,
    max_file_bytes: u64,
    mean_write_bytes: f64,
    name_counter: AtomicU64,
    all_files: RwLock<Vec<Arc<FileState>>>,
    open_files: RwLock<Vec<Arc<File>>>,
    op_stats: Mutex<[u64; NUM_OPS]>,
}

impl fmt::Debug for Stressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let usage = self.usage.lock();
        f.debug_struct("Stressor")
            .field("base_dir", &self.base_dir)
            .field("total_bytes", &usage.total_bytes)
            .field("used_bytes", &usage.used_bytes)
            .field("filling", &usage.filling)
            .field("target_files", &self.target_files)
            .field("max_file_bytes", &self.max_file_bytes)
            .finish()
    }
}

fn is_storage_full(err: &std::io::Error) -> bool {
    err.kind() == ErrorKind::StorageFull
}

impl Stressor {
    /// Creates a `Stressor` operating on `/data`.
    pub fn new() -> Arc<Self> {
        let base_dir = PathBuf::from("/data");
        let provider = Box::new(DirectoryVolumeInfo::open(&base_dir));
        Self::with_provider(base_dir, provider)
    }

    /// Creates a `Stressor` operating on `base_dir` using `volume_info` to track space usage.
    pub fn with_provider(base_dir: PathBuf, volume_info: Box<dyn VolumeInfoProvider>) -> Arc<Self> {
        let mut files = Vec::new();
        let mut max_counter = None;
        for entry in std::fs::read_dir(&base_dir)
            .unwrap_or_else(|e| panic!("Failed to read directory {base_dir:?}: {e:?}"))
        {
            let entry = entry.expect("Failed to read directory entry");
            let path = entry.path();

            // Only manage numeric stressor filenames so `/data/config.json` is never modified.
            if let Some(counter) =
                path.file_name().and_then(|name| name.to_str()).and_then(|s| s.parse::<u64>().ok())
            {
                max_counter = Some(max_counter.map_or(counter, |prev: u64| prev.max(counter)));
                files.push(Arc::new(FileState { path }));
            }
        }

        let (used_bytes, total_bytes) = volume_info.query_usage();
        let target_files = (total_bytes / MIN_AVG_BYTES_PER_FILE)
            .clamp(MIN_TARGET_FILES, DEFAULT_TARGET_FILES as u64)
            as usize;
        let max_file_bytes = ((total_bytes / target_files as u64) * 2).max(MIN_MAX_FILE_BYTES);
        let mean_write_bytes =
            (max_file_bytes / 32).clamp(MIN_MEAN_WRITE_BYTES, MAX_MEAN_WRITE_BYTES) as f64;
        let next_counter = max_counter.map_or(0, |c| c + 1);

        log::info!(
            "Gentle stressor initialized on {:?}: used={} / total={} bytes, existing_files={}, \
             target_files={}, max_file_bytes={}",
            base_dir,
            used_bytes,
            total_bytes,
            files.len(),
            target_files,
            max_file_bytes,
        );

        Arc::new(Self {
            base_dir,
            volume_info,
            usage: Mutex::new(UsageState {
                total_bytes,
                used_bytes,
                filling: true,
                cycle_enospc_hits: 0,
                total_enospc_hits: 0,
            }),
            filling: AtomicBool::new(true),
            total_ops: AtomicU64::new(0),
            target_files,
            max_file_bytes,
            mean_write_bytes,
            name_counter: AtomicU64::new(next_counter),
            all_files: RwLock::new(files),
            open_files: RwLock::new(Vec::new()),
            op_stats: Mutex::new([0; NUM_OPS]),
        })
    }

    /// Queries current volume usage and updates the fill/drain hysteresis state.
    pub fn refresh_usage(&self) {
        let mut state = self.usage.lock();
        let (used, total) = self.volume_info.query_usage();
        state.used_bytes = used;
        state.total_bytes = total;

        if !state.filling && used <= state.low_water_bytes() {
            state.cycle_enospc_hits = 0;
            state.filling = true;
            self.filling.store(true, Ordering::Release);
            log::info!(
                "Volume drained to {} / {} bytes ({:.1}%); resuming fill toward ENOSPC.",
                used,
                total,
                (used as f64 / total as f64) * 100.0,
            );
        }
    }

    fn record_enospc(&self) {
        let mut state = self.usage.lock();
        state.total_enospc_hits += 1;
        if !state.filling {
            return;
        }
        state.cycle_enospc_hits += 1;
        if state.cycle_enospc_hits >= ENOSPC_BURST_TARGET {
            let hits = state.cycle_enospc_hits;
            state.filling = false;
            self.filling.store(false, Ordering::Release);
            let (used, total) = self.volume_info.query_usage();
            state.used_bytes = used;
            state.total_bytes = total;
            log::info!(
                "Hit ENOSPC ({} times this cycle) at {} / {} bytes ({:.1}%); draining to 80%.",
                hits,
                used,
                total,
                (used as f64 / total as f64) * 100.0,
            );
        }
    }

    fn handle_truncate_result(
        &self,
        new_len: u64,
        res: std::io::Result<()>,
    ) -> std::io::Result<bool> {
        match res {
            Ok(()) => Ok(true),

            // Only `set_len(0)` is guaranteed non-allocating under concurrent workers sharing
            // `Arc<File>` handles: any `new_len > 0` can become an extension if another worker
            // concurrently shrunk the file, or trigger tail-page CoW if unaligned.
            Err(e) if new_len > 0 && is_storage_full(&e) => {
                self.record_enospc();
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn handle_sync_result(&self, res: std::io::Result<()>) -> std::io::Result<()> {
        match res {
            Ok(()) => Ok(()),

            // Concurrent workers sharing `Arc<File>` can dirty pages between `set_len` and
            // `sync_all`, so flushing dirty pages may legitimately hit `StorageFull`.
            Err(e) if is_storage_full(&e) => {
                self.record_enospc();
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Weights used to decide which operation to probabilistically favour.
    fn weights(&self) -> [f64; NUM_OPS] {
        let all_file_count = self.all_files.read().len() as f64;
        let open_file_count = self.open_files.read().len() as f64;
        let filling = self.filling.load(Ordering::Acquire);
        let target_files = self.target_files as f64;
        let if_open = |weight| if open_file_count > 0.0 { weight } else { 0.0 };

        let open_weight = if all_file_count > 0.0 {
            10.0 * TARGET_OPEN_FILES / (open_file_count + 1.0)
        } else {
            0.0
        };
        let close_weight = 10.0 * open_file_count / TARGET_OPEN_FILES;
        let (create_weight, delete_weight, write_weight, truncate_weight) = if filling {
            (
                5.0 * target_files / (all_file_count + 1.0),
                5.0 * all_file_count / target_files,
                if_open(1000.0),
                if_open(20.0),
            )
        } else {
            (
                2.0 * target_files / (all_file_count + 1.0),
                15.0 * all_file_count / target_files,
                if_open(50.0),
                if_open(300.0),
            )
        };

        [
            open_weight,
            close_weight,
            create_weight,
            delete_weight,
            if_open(1000.0),
            write_weight,
            truncate_weight,
        ]
    }

    /// Starts the stressor. Loops forever.
    pub fn run(self: &Arc<Self>, num_threads: usize) {
        log::info!(
            "Running gentle stressor with {} threads, found {} files, counter: {}",
            num_threads,
            self.all_files.read().len(),
            self.name_counter.load(Ordering::Relaxed),
        );
        for _ in 0..num_threads {
            let this = self.clone();
            std::thread::spawn(move || this.worker());
        }

        loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            self.refresh_usage();
            let (used, total, filling, total_enospc_hits) = {
                let state = self.usage.lock();
                (state.used_bytes, state.total_bytes, state.filling, state.total_enospc_hits)
            };
            let phase = if filling { "FILL" } else { "DRAIN" };
            log::info!(
                "phase={}, used={} / {} ({:.1}%), files={} (open={}), enospc={}, counts={:?}",
                phase,
                used,
                total,
                (used as f64 / total.max(1) as f64) * 100.0,
                self.all_files.read().len(),
                self.open_files.read().len(),
                total_enospc_hits,
                self.op_stats.lock(),
            );
        }
    }

    /// Executes one random stressor operation.
    pub fn work_unit(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        if self.total_ops.fetch_add(1, Ordering::Relaxed) & QUERY_USAGE_INTERVAL_MASK == 0 {
            self.refresh_usage();
        }

        let weights = self.weights();
        let op = WeightedIndex::new(weights).unwrap().sample(rng);
        match op {
            OPEN_FILE => {
                let Some(file) = self.all_files.read().choose(rng).cloned() else {
                    return;
                };
                match File::options().read(true).write(true).open(&file.path) {
                    Ok(opened) => self.open_files.write().push(Arc::new(opened)),
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => panic!("open file {:?} failed with error {e:?}", file.path),
                }
            }
            CLOSE_FILE => {
                let _closed = {
                    let mut open_files = self.open_files.write();
                    let num = open_files.len();
                    if num == 0 {
                        return;
                    }
                    open_files.remove(rng.random_range(0..num))
                };
            }
            CREATE_FILE => {
                let id = self.name_counter.fetch_add(1, Ordering::Relaxed);
                let path = self.base_dir.join(id.to_string());
                match File::options().create_new(true).read(true).write(true).open(&path) {
                    Ok(file) => {
                        let file_state = Arc::new(FileState { path });
                        self.all_files.write().push(file_state);
                        self.open_files.write().push(Arc::new(file));
                    }
                    Err(e) if is_storage_full(&e) => self.record_enospc(),
                    Err(e) => panic!("Failed to create file {path:?}: {e:?}"),
                }
            }
            DELETE_FILE => {
                let file = {
                    let mut all_files = self.all_files.write();
                    if all_files.is_empty() {
                        return;
                    }
                    let num = all_files.len();
                    all_files.remove(rng.random_range(0..num))
                };
                std::fs::remove_file(&file.path)
                    .unwrap_or_else(|e| panic!("Failed to remove {:?}: {e:?}", file.path));
            }
            READ => {
                let Some(file) = self.open_files.read().choose(rng).cloned() else {
                    return;
                };
                let read_offset = rng.random_range(0..self.max_file_bytes);
                let u: f64 = rng.random_range(f64::EPSILON..=1.0);
                let read_len = ((-u.ln() * self.mean_write_bytes) as usize).clamp(1, MAX_IO_BYTES);
                buf.resize(read_len, 1);
                file.read_at(buf, read_offset)
                    .unwrap_or_else(|e| panic!("read_at offset {read_offset} failed: {e:?}"));
            }
            WRITE => {
                let Some(file) = self.open_files.read().choose(rng).cloned() else {
                    return;
                };
                let u: f64 = rng.random_range(f64::EPSILON..=1.0);
                let write_len = ((-u.ln() * self.mean_write_bytes) as usize).clamp(1, MAX_IO_BYTES);
                let max_offset = if self.filling.load(Ordering::Acquire) {
                    self.max_file_bytes
                } else {
                    (self.max_file_bytes / 4).max(1)
                };
                let write_offset = rng.random_range(0..max_offset);
                buf.resize(write_len, 1);
                match file.write_at(buf, write_offset) {
                    Ok(_) => {}
                    Err(e) if is_storage_full(&e) => self.record_enospc(),
                    Err(e) => {
                        panic!("write_at offset {write_offset} len {write_len} failed: {e:?}")
                    }
                }
            }
            TRUNCATE => {
                let Some(file) = self.open_files.read().choose(rng).cloned() else {
                    return;
                };
                let old_len = file.metadata().expect("fstat failed").len();
                let filling = self.filling.load(Ordering::Acquire);
                let drain_cap = self.max_file_bytes / 4;
                let new_len = if !filling && rng.random_bool(0.5) {
                    let aligned = rng.random_range(0..=drain_cap) & !(PAGE_SIZE - 1);
                    aligned.min(old_len & !(PAGE_SIZE - 1))
                } else {
                    let cap = if filling { self.max_file_bytes } else { drain_cap };
                    rng.random_range(0..=cap)
                };

                let succeeded = self
                    .handle_truncate_result(new_len, file.set_len(new_len))
                    .unwrap_or_else(|e| panic!("set_len({new_len}) failed: {e:?}"));
                if succeeded && !filling && new_len <= old_len && rng.random_range(0..8u8) == 0 {
                    self.handle_sync_result(file.sync_all())
                        .unwrap_or_else(|e| panic!("sync_all failed: {e:?}"));
                }
            }
            _ => unreachable!(),
        }
        self.op_stats.lock()[op] += 1;
    }

    fn worker(&self) {
        let mut rng = rand::rng();
        let mut buf = Vec::new();
        loop {
            self.work_unit(&mut rng, &mut buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    struct FakeVolumeInfo {
        used: AtomicU64,
        total: u64,
    }

    impl FakeVolumeInfo {
        fn new(used: u64, total: u64) -> Arc<Self> {
            Arc::new(Self { used: AtomicU64::new(used), total })
        }
    }

    struct SharedVolumeInfo(Arc<FakeVolumeInfo>);

    impl VolumeInfoProvider for SharedVolumeInfo {
        fn query_usage(&self) -> (u64, u64) {
            (self.0.used.load(Ordering::Relaxed), self.0.total)
        }
    }

    #[fuchsia::test]
    fn skips_non_numeric_files_like_config_json_on_startup() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), b"\"Gentle\"").unwrap();
        std::fs::write(dir.path().join("41"), b"existing").unwrap();

        let fake = FakeVolumeInfo::new(0, 64 * 1024 * 1024);
        let stressor =
            Stressor::with_provider(dir.path().to_path_buf(), Box::new(SharedVolumeInfo(fake)));

        assert_eq!(stressor.all_files.read().len(), 1);
        assert_eq!(stressor.name_counter.load(Ordering::Relaxed), 42);
        assert_eq!(std::fs::read(dir.path().join("config.json")).unwrap(), b"\"Gentle\"");
    }

    #[fuchsia::test]
    fn cycles_between_enospc_and_80_percent_low_water() {
        let dir = tempdir().unwrap();
        let total = 100 * 1024 * 1024;
        let fake = FakeVolumeInfo::new(99 * 1024 * 1024, total);
        let stressor = Stressor::with_provider(
            dir.path().to_path_buf(),
            Box::new(SharedVolumeInfo(fake.clone())),
        );

        assert!(stressor.filling.load(Ordering::Acquire));

        // Burst of `StorageFull` hits at full capacity transitions from FILL to DRAIN.
        fake.used.store(total, Ordering::Relaxed);
        for _ in 0..(ENOSPC_BURST_TARGET - 1) {
            stressor.record_enospc();
            assert!(stressor.filling.load(Ordering::Acquire));
        }
        stressor.record_enospc();
        assert!(!stressor.filling.load(Ordering::Acquire));
        assert_eq!(stressor.usage.lock().total_enospc_hits, ENOSPC_BURST_TARGET);

        // Above 80% (e.g. 85%), stressor stays in DRAIN mode.
        fake.used.store(85 * 1024 * 1024, Ordering::Relaxed);
        stressor.refresh_usage();
        assert!(!stressor.filling.load(Ordering::Acquire));

        // Reaching 80% flips stressor back to FILL mode, keeping average usage around 90%.
        fake.used.store(80 * 1024 * 1024, Ordering::Relaxed);
        stressor.refresh_usage();
        assert!(stressor.filling.load(Ordering::Acquire));
        assert_eq!(stressor.usage.lock().cycle_enospc_hits, 0);
    }

    #[fuchsia::test]
    fn truncate_and_sync_storage_full_error_discrimination() {
        let dir = tempdir().unwrap();
        let fake = FakeVolumeInfo::new(0, 64 * 1024 * 1024);
        let stressor =
            Stressor::with_provider(dir.path().to_path_buf(), Box::new(SharedVolumeInfo(fake)));

        assert!(stressor.handle_truncate_result(0, Ok(())).unwrap());
        assert!(
            !stressor
                .handle_truncate_result(4096, Err(std::io::Error::from(ErrorKind::StorageFull)))
                .unwrap()
        );
        stressor.handle_sync_result(Err(std::io::Error::from(ErrorKind::StorageFull))).unwrap();
        assert_eq!(stressor.usage.lock().total_enospc_hits, 2);

        // `set_len(0)` must reject `StorageFull`, and non-`StorageFull` errors always propagate.
        assert!(
            stressor
                .handle_truncate_result(0, Err(std::io::Error::from(ErrorKind::StorageFull)))
                .is_err()
        );
        assert!(
            stressor
                .handle_truncate_result(4096, Err(std::io::Error::from(ErrorKind::Other)))
                .is_err()
        );
        assert!(stressor.handle_sync_result(Err(std::io::Error::from(ErrorKind::Other))).is_err());
    }

    #[fuchsia::test]
    fn concurrent_workers_exercise_file_operations_without_errors() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), b"\"Gentle\"").unwrap();

        let fake = FakeVolumeInfo::new(4 * 1024 * 1024, 16 * 1024 * 1024);
        let stressor = Stressor::with_provider(
            dir.path().to_path_buf(),
            Box::new(SharedVolumeInfo(fake.clone())),
        );

        std::thread::scope(|scope| {
            for _ in 0..4 {
                let s = stressor.clone();
                let f = fake.clone();
                scope.spawn(move || {
                    let mut rng = rand::rng();
                    let mut buf = Vec::new();
                    for step in 0..250 {
                        if step == 125 {
                            for _ in 0..ENOSPC_BURST_TARGET {
                                s.record_enospc();
                            }
                            f.used.store(15 * 1024 * 1024, Ordering::Relaxed);
                        }
                        s.work_unit(&mut rng, &mut buf);
                    }
                });
            }
        });

        let total_ops: u64 = stressor.op_stats.lock().iter().sum();
        assert!(total_ops > 0);
        assert_eq!(std::fs::read(dir.path().join("config.json")).unwrap(), b"\"Gentle\"");
    }

    #[test]
    fn directory_volume_info_queries_real_filesystem_without_async_executor() {
        let dir = tempdir().unwrap();
        let provider = DirectoryVolumeInfo::open(dir.path());
        let (used, total) = provider.query_usage();
        assert!(total > 0);
        assert!(used <= total);
    }
}
