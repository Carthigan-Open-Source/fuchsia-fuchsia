// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Mobile-realistic fragmentation stressor modeled on empirical mobile storage telemetry.
//!
//! Unlike [`crate::aggressive`], which cycles homogeneous short-lived files with uniform
//! `0..128 KiB` appends, this workload reproduces the key properties that induce real-world
//! fragmentation even at low-to-moderate disk utilization:
//!
//! - **Cold immutable anchors (~55% of target used bytes):** Larger files (`128 KiB..16 MiB`,
//!   written in `512 KiB` batches) that are never deleted or truncated once populated, pinning
//!   blocks across the address space and preventing naive free-space coalescence.
//! - **Concentrated hot churn (~3% of mutable files receive ~90% of mutations):**
//!   - *Database-like random overwriters:* medium files receiving repeated `4..16 KiB` random
//!     in-place overwrites (inducing CoW fragmentation) and random reads.
//!   - *Small incremental append/rewrite files:* modeling `data` store stateful configs/logs
//!     that accumulate `4..16 KiB` appends and are read sequentially.
//!   - *Large churn files:* written in `512 KiB..1.75 MiB` chunks and periodically replaced to
//!     exercise large-extent allocation and bucket overflow paths.
//! - **Bimodal power-law write sizes (~72% `<= 16 KiB`, ~9% `>= 252 KiB`):** Matching observed
//!   mobile allocation size histograms.

use crate::gentle::{DirectoryVolumeInfo, VolumeInfoProvider};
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

const BLOCK_SIZE: u64 = 4096;
const FLUSH_BATCH_BYTES: u64 = 512 * 1024;
/// Matches Fxfs `max_extent_size_for_block_size(4096)` (448 blocks = 1.75 MiB).
const MAX_EXTENT_BYTES: u64 = 448 * BLOCK_SIZE;

/// Exceeds Fxfs `DIRENT_CACHE_LIMIT` so directory and node caches are actively evicted.
const DEFAULT_TOTAL_MUTABLE_FILES: usize = 3_000;
const _: () = assert!(DEFAULT_TOTAL_MUTABLE_FILES > crate::DIRENT_CACHE_LIMIT);
/// ~3% of mutable files receive ~90% of mutations (matching empirical Android app churn).
const HOT_FILE_FRACTION_PERCENT: usize = 3;
const MIN_HOT_FILES: usize = 12;
const HOT_MUTATION_PROBABILITY: f64 = 0.90;

/// Default target volume utilization percentage (configurable for 20%, 60%, 85%, etc.).
pub const DEFAULT_TARGET_FILL_PERCENT: u64 = 60;
/// Default share of target used bytes held by cold immutable anchor files.
pub const DEFAULT_COLD_BYTES_PERCENT: u64 = 55;

const MIN_COLD_FILE_BYTES: u64 = 128 * 1024;
const MAX_COLD_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MIN_DB_FILE_BYTES: u64 = 64 * 1024;
const MAX_DB_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SMALL_APPEND_FILE_BYTES: u64 = 256 * 1024;
const MAX_LARGE_CHURN_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_WARM_FILE_BYTES: u64 = 512 * 1024;

const COLD_READ_MAX_BYTES: usize = 256 * 1024;
const SMALL_READ_MAX_BYTES: usize = 128 * 1024;

/// Refresh volume usage every 256 operations in addition to the 10s periodic loop.
const QUERY_USAGE_INTERVAL_MASK: u64 = 0xff;
/// Hysteresis band around `target_fill_percent` to avoid rapid oscillation.
const DRAIN_HYSTERESIS_PERCENT: u64 = 3;

const OP_READ_COLD: usize = 0;
const OP_READ_MUTABLE: usize = 1;
const OP_OVERWRITE_DB: usize = 2;
const OP_APPEND_SMALL: usize = 3;
const OP_WRITE_LARGE: usize = 4;
const OP_WRITE_WARM: usize = 5;
const OP_RECYCLE_FILE: usize = 6;
const OP_POPULATE_COLD: usize = 7;
const NUM_OPS: usize = 8;

/// Configuration for the mobile-realistic stressor mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Target percentage of volume capacity to fill (`1..=98`).
    pub target_fill_percent: u64,
    /// Percentage of target used bytes dedicated to cold immutable anchor files (`0..=90`).
    pub cold_bytes_percent: u64,
    /// Total number of mutable (hot + warm) files to maintain.
    pub mutable_file_count: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            target_fill_percent: DEFAULT_TARGET_FILL_PERCENT,
            cold_bytes_percent: DEFAULT_COLD_BYTES_PERCENT,
            mutable_file_count: DEFAULT_TOTAL_MUTABLE_FILES,
        }
    }
}

#[derive(Debug)]
struct ColdFile {
    path: PathBuf,
    size: u64,
}

#[derive(Debug)]
struct HotFile {
    path: PathBuf,
    target_size: u64,
}

#[derive(Debug)]
struct WarmFile {
    path: PathBuf,
}

#[derive(Debug)]
struct UsageState {
    total_bytes: u64,
    used_bytes: u64,
    draining: bool,
    enospc_hits: u64,
}

/// Mobile-realistic workload stressor reproducing mobile fragmentation patterns.
pub struct Stressor {
    base_dir: PathBuf,
    config: Config,
    volume_info: Box<dyn VolumeInfoProvider>,
    usage: Mutex<UsageState>,
    draining: AtomicBool,
    total_ops: AtomicU64,
    cold_bytes_reserved: AtomicU64,
    cold_bytes_written: AtomicU64,
    target_used_bytes: u64,
    target_cold_bytes: u64,
    cold_counter: AtomicU64,
    cold_files: RwLock<Vec<ColdFile>>,
    hot_db_files: Vec<HotFile>,
    hot_small_files: Vec<HotFile>,
    hot_large_files: Vec<HotFile>,
    warm_files: Vec<WarmFile>,
    op_stats: Mutex<[u64; NUM_OPS]>,
}

impl fmt::Debug for Stressor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let usage = self.usage.lock();
        f.debug_struct("MobileStressor")
            .field("base_dir", &self.base_dir)
            .field("config", &self.config)
            .field("total_bytes", &usage.total_bytes)
            .field("used_bytes", &usage.used_bytes)
            .field("draining", &usage.draining)
            .field("cold_files", &self.cold_files.read().len())
            .field("cold_bytes_written", &self.cold_bytes_written.load(Ordering::Relaxed))
            .finish()
    }
}

fn is_storage_full(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::StorageFull
}

/// Samples a block-aligned write length matching typical mobile allocation histograms:
/// - ~46% `4 KiB` (1 block)
/// - ~17% `8 KiB` (2 blocks)
/// - ~9% `12..16 KiB` (3..4 blocks) -> ~72% `<= 16 KiB`
/// - ~15% `20..124 KiB` (5..31 blocks)
/// - ~4% `128..248 KiB` (32..62 blocks, incl. 128 KiB spike)
/// - ~9% `256 KiB..1.75 MiB` (incl. 512 KiB flush batches and 1.75 MiB max extents)
pub fn sample_mobile_write_len(rng: &mut impl rand::Rng) -> usize {
    let roll: f64 = rng.random_range(0.0..100.0);
    let blocks = if roll < 45.8 {
        1
    } else if roll < 62.9 {
        2
    } else if roll < 67.8 {
        3
    } else if roll < 71.9 {
        4
    } else if roll < 86.8 {
        rng.random_range(5..=31)
    } else if roll < 88.9 {
        32 // 128 KiB spike
    } else if roll < 91.1 {
        rng.random_range(33..=62)
    } else if roll < 94.5 {
        FLUSH_BATCH_BYTES / BLOCK_SIZE
    } else if roll < 97.5 {
        256 // 1 MiB DirectWriter chunk
    } else {
        MAX_EXTENT_BYTES / BLOCK_SIZE
    };
    (blocks * BLOCK_SIZE) as usize
}

/// Samples a small `4..16 KiB` block-aligned write matching SQLite / `data` store updates.
fn sample_small_write_len(rng: &mut impl rand::Rng) -> usize {
    let roll: f64 = rng.random_range(0.0..100.0);
    let blocks = if roll < 64.0 {
        1
    } else if roll < 87.0 {
        2
    } else if roll < 94.0 {
        3
    } else {
        4
    };
    (blocks * BLOCK_SIZE) as usize
}

/// Samples a large chunk (`256 KiB`, `512 KiB`, `1 MiB`, or `1.75 MiB`) for large-churn files.
fn sample_large_write_len(rng: &mut impl rand::Rng) -> usize {
    match rng.random_range(0..10u8) {
        0..=4 => FLUSH_BATCH_BYTES as usize,
        5..=6 => (256 * 1024) as usize,
        7..=8 => (1024 * 1024) as usize,
        _ => MAX_EXTENT_BYTES as usize,
    }
}

/// Samples a cold immutable anchor file size (log-uniform across `128 KiB..max_cold_file`).
fn sample_cold_file_size(rng: &mut impl rand::Rng, max_bytes: u64) -> u64 {
    let upper = max_bytes.max(MIN_COLD_FILE_BYTES);
    let min_log = (MIN_COLD_FILE_BYTES as f64).ln();
    let max_log = (upper as f64).ln();
    let raw = rng.random_range(min_log..=max_log).exp() as u64;
    let aligned = (raw / BLOCK_SIZE).max(1) * BLOCK_SIZE;
    aligned.clamp(MIN_COLD_FILE_BYTES, upper)
}

impl Stressor {
    /// Creates a mobile-realistic stressor operating on `/data`.
    pub fn new(config: Config) -> Arc<Self> {
        let base_dir = PathBuf::from("/data");
        let provider = Box::new(DirectoryVolumeInfo::open(&base_dir));
        Self::with_provider(base_dir, config, provider)
    }

    /// Creates a mobile-realistic stressor operating on `base_dir` with a custom volume provider.
    pub fn with_provider(
        base_dir: PathBuf,
        mut config: Config,
        volume_info: Box<dyn VolumeInfoProvider>,
    ) -> Arc<Self> {
        config.target_fill_percent = config.target_fill_percent.clamp(1, 98);
        config.cold_bytes_percent = config.cold_bytes_percent.clamp(0, 90);
        config.mutable_file_count = config.mutable_file_count.max(MIN_HOT_FILES * 2);

        let (used_bytes, total_bytes) = volume_info.query_usage();
        let target_used_bytes = (total_bytes / 100).saturating_mul(config.target_fill_percent);
        let target_cold_bytes = (target_used_bytes / 100).saturating_mul(config.cold_bytes_percent);

        // Scan any pre-existing cold anchor files so restarts preserve them, and warn if leftover
        // numeric files from Gentle/Aggressive mode are present.
        let mut existing_cold = Vec::new();
        let mut existing_cold_bytes = 0u64;
        let mut next_cold_id = 0u64;
        let mut legacy_file_count = 0usize;
        if let Ok(entries) = std::fs::read_dir(&base_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if let Some(suffix) = name.strip_prefix("cold_")
                        && let Ok(id) = suffix.parse::<u64>()
                    {
                        next_cold_id = next_cold_id.max(id + 1);
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        existing_cold_bytes = existing_cold_bytes.saturating_add(size);
                        existing_cold.push(ColdFile { path, size });
                    } else if name.parse::<u64>().is_ok() {
                        legacy_file_count += 1;
                    }
                }
            }
        }
        if legacy_file_count > 0 {
            log::warn!(
                "Found {legacy_file_count} legacy numeric files in {base_dir:?}; clear /data when \
                 switching from Gentle/Aggressive mode to avoid skewing Mobile fill targets."
            );
        }

        let hot_total = ((config.mutable_file_count * HOT_FILE_FRACTION_PERCENT) / 100)
            .max(MIN_HOT_FILES)
            .min(config.mutable_file_count);
        let warm_total = config.mutable_file_count - hot_total;

        // Split hot files into DB random-overwriters (40%), small-appenders (40%), and
        // large-churn files (20%).
        let db_count = ((hot_total * 2) / 5).max(1);
        let small_count = ((hot_total * 2) / 5).max(1);
        let large_count = hot_total.saturating_sub(db_count + small_count).max(1);

        let max_db = (target_used_bytes / (db_count as u64 * 16).max(1))
            .clamp(MIN_DB_FILE_BYTES, MAX_DB_FILE_BYTES);
        let max_large = (target_used_bytes / (large_count as u64 * 8).max(1))
            .clamp(FLUSH_BATCH_BYTES, MAX_LARGE_CHURN_FILE_BYTES);

        let mut hot_db_files = Vec::with_capacity(db_count);
        for index in 0..db_count {
            let frac = (index as u64 + 1) * max_db / (db_count as u64);
            let target_size = ((frac / BLOCK_SIZE).max(1) * BLOCK_SIZE).max(MIN_DB_FILE_BYTES);
            hot_db_files
                .push(HotFile { path: base_dir.join(format!("hot_db_{index}")), target_size });
        }

        let mut hot_small_files = Vec::with_capacity(small_count);
        for index in 0..small_count {
            hot_small_files.push(HotFile {
                path: base_dir.join(format!("hot_small_{index}")),
                target_size: MAX_SMALL_APPEND_FILE_BYTES,
            });
        }

        let mut hot_large_files = Vec::with_capacity(large_count);
        for index in 0..large_count {
            hot_large_files.push(HotFile {
                path: base_dir.join(format!("hot_large_{index}")),
                target_size: max_large,
            });
        }

        let mut warm_files = Vec::with_capacity(warm_total);
        for index in 0..warm_total {
            warm_files.push(WarmFile { path: base_dir.join(format!("warm_{index}")) });
        }

        log::info!(
            "Mobile stressor initialized on {base_dir:?}: used={used_bytes} / total={total_bytes}, \
             target_used={target_used_bytes} ({}%), target_cold={target_cold_bytes} ({}%), \
             hot_files=({db_count} db, {small_count} small, {large_count} large), \
             warm_files={warm_total}, existing_cold={} ({existing_cold_bytes} bytes)",
            config.target_fill_percent,
            config.cold_bytes_percent,
            existing_cold.len(),
        );

        let draining = used_bytes >= target_used_bytes;
        Arc::new(Self {
            base_dir,
            config,
            volume_info,
            usage: Mutex::new(UsageState { total_bytes, used_bytes, draining, enospc_hits: 0 }),
            draining: AtomicBool::new(draining),
            total_ops: AtomicU64::new(0),
            cold_bytes_reserved: AtomicU64::new(existing_cold_bytes),
            cold_bytes_written: AtomicU64::new(existing_cold_bytes),
            target_used_bytes,
            target_cold_bytes,
            cold_counter: AtomicU64::new(next_cold_id),
            cold_files: RwLock::new(existing_cold),
            hot_db_files,
            hot_small_files,
            hot_large_files,
            warm_files,
            op_stats: Mutex::new([0; NUM_OPS]),
        })
    }

    /// Queries volume usage and updates fill/drain state with a small hysteresis band.
    pub fn refresh_usage(&self) {
        let (used, total) = self.volume_info.query_usage();
        let mut state = self.usage.lock();
        state.used_bytes = used;
        state.total_bytes = total;

        // Scale the hysteresis band to at most half the mutable headroom so `low_water_bytes`
        // stays strictly between `target_cold_bytes` and `target_used_bytes` even when
        // `target_fill_percent` is small or `cold_bytes_percent` is high.
        let mutable_headroom = self.target_used_bytes.saturating_sub(self.target_cold_bytes);
        let max_hysteresis = (total / 100).saturating_mul(DRAIN_HYSTERESIS_PERCENT);
        let hysteresis = max_hysteresis.min(mutable_headroom / 2);
        let low_water_bytes = self.target_used_bytes.saturating_sub(hysteresis);
        if !state.draining && used >= self.target_used_bytes {
            state.draining = true;
            self.draining.store(true, Ordering::Release);
        } else if state.draining && used <= low_water_bytes {
            state.draining = false;
            self.draining.store(false, Ordering::Release);
        }
    }

    fn record_enospc(&self) {
        let mut state = self.usage.lock();
        state.enospc_hits += 1;
        state.draining = true;
        self.draining.store(true, Ordering::Release);
    }

    /// Starts the stressor across `num_threads` worker threads and logs periodic stats.
    pub fn run(self: &Arc<Self>, num_threads: usize) {
        log::info!("Running mobile stressor with {num_threads} threads.");
        for _ in 0..num_threads {
            let this = self.clone();
            std::thread::spawn(move || this.worker());
        }

        loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            self.refresh_usage();
            let (used, total, draining, enospc) = {
                let state = self.usage.lock();
                (state.used_bytes, state.total_bytes, state.draining, state.enospc_hits)
            };
            let cold_bytes = self.cold_bytes_written.load(Ordering::Relaxed);
            let cold_count = self.cold_files.read().len();
            let phase = if draining { "DRAIN" } else { "FILL" };
            log::info!(
                "mobile phase={phase}, used={used} / {total} ({:.1}%), \
                 cold={cold_count} files ({cold_bytes} bytes), enospc={enospc}, counts={:?}",
                (used as f64 / total.max(1) as f64) * 100.0,
                self.op_stats.lock(),
            );
        }
    }

    fn op_weights(&self) -> [f64; NUM_OPS] {
        let draining = self.draining.load(Ordering::Acquire);
        let has_cold = !self.cold_files.read().is_empty();
        let need_cold = !draining
            && self
                .target_cold_bytes
                .saturating_sub(self.cold_bytes_reserved.load(Ordering::Acquire))
                >= MIN_COLD_FILE_BYTES;

        // Interleave cold anchor creation with hot/warm churn during initial fill so cold files
        // pin blocks throughout the address space rather than sitting in one clean block at LBA 0.
        let populate_cold_weight = if need_cold { 8.0 } else { 0.0 };
        let read_cold_weight = if has_cold { 12.0 } else { 0.0 };
        let read_mutable_weight = 30.0;

        // Hot mutations account for ~90% of all non-cold writes; warm files receive ~10%.
        let hot_total = if draining { 18.0 } else { 45.0 };
        let warm_write = hot_total * (1.0 - HOT_MUTATION_PROBABILITY) / HOT_MUTATION_PROBABILITY;
        let recycle_weight = if draining { 40.0 } else { 8.0 };

        [
            read_cold_weight,
            read_mutable_weight,
            hot_total * 0.45, // OP_OVERWRITE_DB
            hot_total * 0.35, // OP_APPEND_SMALL
            hot_total * 0.20, // OP_WRITE_LARGE
            warm_write,       // OP_WRITE_WARM
            recycle_weight,   // OP_RECYCLE_FILE
            populate_cold_weight,
        ]
    }

    /// Executes one operation of the mobile-realistic workload.
    pub fn work_unit(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        if self.total_ops.fetch_add(1, Ordering::Relaxed) & QUERY_USAGE_INTERVAL_MASK == 0 {
            self.refresh_usage();
        }

        let weights = self.op_weights();
        let op = WeightedIndex::new(weights).expect("valid mobile op weights").sample(rng);
        match op {
            OP_READ_COLD => self.do_read_cold(rng, buf),
            OP_READ_MUTABLE => self.do_read_mutable(rng, buf),
            OP_OVERWRITE_DB => self.do_overwrite_db(rng, buf),
            OP_APPEND_SMALL => self.do_append_small(rng, buf),
            OP_WRITE_LARGE => self.do_write_large(rng, buf),
            OP_WRITE_WARM => self.do_write_warm(rng, buf),
            OP_RECYCLE_FILE => self.do_recycle_mutable(rng),
            OP_POPULATE_COLD => self.do_populate_cold(rng, buf),
            _ => unreachable!(),
        }
        self.op_stats.lock()[op] += 1;
    }

    fn reserve_cold_bytes(&self, rng: &mut impl rand::Rng) -> Option<u64> {
        loop {
            let current = self.cold_bytes_reserved.load(Ordering::Acquire);
            let remaining = self.target_cold_bytes.saturating_sub(current);
            if remaining < MIN_COLD_FILE_BYTES {
                return None;
            }
            let max_file = MAX_COLD_FILE_BYTES.min(remaining);
            let target_size = sample_cold_file_size(rng, max_file);
            if self
                .cold_bytes_reserved
                .compare_exchange_weak(
                    current,
                    current + target_size,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return Some(target_size);
            }
        }
    }

    fn do_populate_cold(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        let Some(target_size) = self.reserve_cold_bytes(rng) else {
            return;
        };
        let id = self.cold_counter.fetch_add(1, Ordering::Relaxed);
        let path = self.base_dir.join(format!("cold_{id}"));

        let file = match File::options().create_new(true).read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if is_storage_full(&error) => {
                self.cold_bytes_reserved.fetch_sub(target_size, Ordering::Release);
                self.record_enospc();
                return;
            }
            Err(error) => {
                self.cold_bytes_reserved.fetch_sub(target_size, Ordering::Release);
                log::warn!(error:?; "Failed to create cold file {path:?}");
                return;
            }
        };

        let mut written = 0u64;
        while written < target_size {
            let chunk = (target_size - written).min(FLUSH_BATCH_BYTES) as usize;
            buf.resize(chunk, (id & 0xff) as u8);
            match file.write_at(buf, written) {
                Ok(n) if n > 0 => written += n as u64,
                Ok(_) => break,
                Err(error) if is_storage_full(&error) => {
                    self.record_enospc();
                    break;
                }
                Err(error) => {
                    log::warn!(error:?; "Failed writing cold file {path:?}");
                    break;
                }
            }
        }
        let unwritten = target_size.saturating_sub(written);
        if unwritten > 0 {
            self.cold_bytes_reserved.fetch_sub(unwritten, Ordering::Release);
        }
        if written > 0 {
            self.cold_bytes_written.fetch_add(written, Ordering::Relaxed);
            self.cold_files.write().push(ColdFile { path, size: written });
        } else if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != ErrorKind::NotFound
        {
            log::warn!(error:?; "Failed to remove empty cold file {path:?}");
        }
    }

    fn do_read_cold(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        let choice = {
            let cold = self.cold_files.read();
            cold.choose(rng).map(|f| (f.path.clone(), f.size))
        };
        let Some((path, size)) = choice else {
            return;
        };
        if size == 0 {
            return;
        }
        match File::open(&path) {
            Ok(file) => {
                let read_len = rng.random_range(BLOCK_SIZE as usize..=COLD_READ_MAX_BYTES);
                let read_len = (read_len as u64).min(size) as usize;
                let max_offset = size.saturating_sub(read_len as u64);
                let offset = (rng.random_range(0..=max_offset) / BLOCK_SIZE) * BLOCK_SIZE;
                buf.resize(read_len, 0);
                if let Err(error) = file.read_at(buf, offset) {
                    log::warn!(error:?; "Failed reading cold file {path:?}");
                }
            }
            Err(error) => {
                log::warn!(error:?; "Failed opening cold file {path:?}");
            }
        }
    }

    fn do_read_mutable(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        // Mirror hot-skewed read traffic: read DB, small-append, large-churn, and warm files.
        let Some(path) = (match rng.random_range(0..10u8) {
            0..=3 => self.hot_db_files.choose(rng).map(|f| f.path.as_path()),
            4..=6 => self.hot_small_files.choose(rng).map(|f| f.path.as_path()),
            7 => self.hot_large_files.choose(rng).map(|f| f.path.as_path()),
            _ => self
                .warm_files
                .choose(rng)
                .map(|w| w.path.as_path())
                .or_else(|| self.hot_db_files.first().map(|f| f.path.as_path())),
        }) else {
            return;
        };
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                log::warn!(error:?; "Failed opening mutable file {path:?}");
                return;
            }
        };
        let file_len = match file.metadata() {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                log::warn!(error:?; "Failed to stat mutable file {path:?}");
                return;
            }
        };
        if file_len == 0 {
            return;
        }
        let read_len =
            rng.random_range(BLOCK_SIZE as usize..=SMALL_READ_MAX_BYTES).min(file_len as usize);
        let max_offset = file_len.saturating_sub(read_len as u64);
        let offset = (rng.random_range(0..=max_offset) / BLOCK_SIZE) * BLOCK_SIZE;
        buf.resize(read_len, 0);
        if let Err(error) = file.read_at(buf, offset)
            && error.kind() != ErrorKind::NotFound
        {
            log::warn!(error:?; "Failed reading mutable file {path:?}");
        }
    }

    /// Simulates SQLite / LevelDB random 4..16 KiB in-place CoW overwrites.
    fn do_overwrite_db(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        let Some(entry) = self.hot_db_files.choose(rng) else {
            return;
        };
        let path = &entry.path;
        let file = match File::options().create(true).read(true).write(true).open(path) {
            Ok(f) => f,
            Err(error) if is_storage_full(&error) => {
                self.record_enospc();
                return;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                log::warn!(error:?; "Failed opening DB file {path:?}");
                return;
            }
        };
        let file_len = match file.metadata() {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                log::warn!(error:?; "Failed to stat DB file {path:?}");
                return;
            }
        };
        let (offset, write_len) = if file_len < entry.target_size {
            // Grow DB file initially in realistic chunks before random overwriting.
            let chunk = (entry.target_size - file_len).min(FLUSH_BATCH_BYTES) as usize;
            (file_len, chunk)
        } else {
            // In-place random 4..16 KiB overwrite within existing file bounds.
            let len = sample_small_write_len(rng).min(file_len as usize);
            let max_off = file_len.saturating_sub(len as u64);
            let aligned_off = (rng.random_range(0..=max_off) / BLOCK_SIZE) * BLOCK_SIZE;
            (aligned_off, len)
        };
        buf.resize(write_len, 0x5a);
        if let Err(error) = file.write_at(buf, offset) {
            if is_storage_full(&error) {
                self.record_enospc();
            } else if error.kind() != ErrorKind::NotFound {
                log::warn!(error:?; "Failed writing DB file {path:?}");
            }
            return;
        }
        // Periodically fsync DB transactions like SQLite WAL checkpoints.
        if rng.random_bool(0.15)
            && let Err(error) = file.sync_data()
        {
            if is_storage_full(&error) {
                self.record_enospc();
            } else if error.kind() != ErrorKind::NotFound {
                log::warn!(error:?; "Failed syncing DB file {path:?}");
            }
        }
    }

    /// Appends `write_len` bytes to `path`, resetting to length 0 once it reaches `max_len`.
    fn append_or_reset(
        &self,
        path: &Path,
        max_len: u64,
        write_len: usize,
        fill_byte: u8,
        buf: &mut Vec<u8>,
    ) {
        let file = match File::options().create(true).read(true).write(true).open(path) {
            Ok(f) => f,
            Err(error) if is_storage_full(&error) => {
                self.record_enospc();
                return;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                log::warn!(error:?; "Failed opening mutable file {path:?}");
                return;
            }
        };
        let mut file_len = match file.metadata() {
            Ok(meta) => meta.len(),
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                log::warn!(error:?; "Failed to stat mutable file {path:?}");
                return;
            }
        };
        if file_len >= max_len {
            match file.set_len(0) {
                Ok(()) => file_len = 0,
                Err(error) if is_storage_full(&error) => {
                    self.record_enospc();
                    return;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => return,
                Err(error) => {
                    log::warn!(error:?; "Failed resetting mutable file {path:?}");
                    return;
                }
            }
        }
        buf.resize(write_len, fill_byte);
        if let Err(error) = file.write_at(buf, file_len) {
            if is_storage_full(&error) {
                self.record_enospc();
            } else if error.kind() != ErrorKind::NotFound {
                log::warn!(error:?; "Failed writing mutable file {path:?}");
            }
        }
    }

    /// Simulates `data` store / log files accumulating scattered 4..16 KiB appends.
    fn do_append_small(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        let Some(entry) = self.hot_small_files.choose(rng) else {
            return;
        };
        let write_len = sample_small_write_len(rng);
        self.append_or_reset(&entry.path, entry.target_size, write_len, 0x3c, buf);
    }

    /// Simulates large churn files written in 256 KiB..1.75 MiB batches (exercises large extents
    /// and allocator bucket overflow).
    fn do_write_large(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        let Some(entry) = self.hot_large_files.choose(rng) else {
            return;
        };
        let write_len = sample_large_write_len(rng);
        self.append_or_reset(&entry.path, entry.target_size, write_len, 0xa5, buf);
    }

    /// Simulates low-churn warm files following the bimodal mobile write-size distribution.
    fn do_write_warm(&self, rng: &mut impl rand::Rng, buf: &mut Vec<u8>) {
        let Some(entry) = self.warm_files.choose(rng) else {
            return;
        };
        let write_len = sample_mobile_write_len(rng);
        self.append_or_reset(&entry.path, MAX_WARM_FILE_BYTES, write_len, 0x77, buf);
    }

    /// Truncates or unlinks a mutable file (never cold anchors!) to sustain steady-state fullness.
    fn do_recycle_mutable(&self, rng: &mut impl rand::Rng) {
        let Some(path) = (match rng.random_range(0..10u8) {
            0..=3 => self.hot_large_files.choose(rng).map(|f| f.path.as_path()),
            4..=6 => self.hot_small_files.choose(rng).map(|f| f.path.as_path()),
            _ => self
                .warm_files
                .choose(rng)
                .map(|w| w.path.as_path())
                .or_else(|| self.hot_large_files.first().map(|f| f.path.as_path())),
        }) else {
            return;
        };
        if rng.random_bool(0.5) {
            if let Err(error) = std::fs::remove_file(path)
                && error.kind() != ErrorKind::NotFound
            {
                log::warn!(error:?; "Failed removing mutable file {path:?}");
            }
        } else {
            match File::options().write(true).open(path) {
                Ok(file) => {
                    if let Err(error) = file.set_len(0) {
                        if is_storage_full(&error) {
                            self.record_enospc();
                        } else if error.kind() != ErrorKind::NotFound {
                            log::warn!(error:?; "Failed truncating mutable file {path:?}");
                        }
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    log::warn!(error:?; "Failed opening mutable file {path:?} for recycle");
                }
            }
        }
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
    use rand::SeedableRng as _;
    use rand::rngs::StdRng;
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
    fn mobile_write_distribution_matches_bimodal_profile() {
        let mut rng = StdRng::seed_from_u64(0x1234_5678);
        let samples = 20_000usize;
        let mut le_16k = 0usize;
        let mut eq_4k = 0usize;
        let mut ge_256k = 0usize;
        let mut eq_max_extent = 0usize;

        for _ in 0..samples {
            let len = sample_mobile_write_len(&mut rng) as u64;
            assert_eq!(len % BLOCK_SIZE, 0);
            if len == BLOCK_SIZE {
                eq_4k += 1;
            }
            if len <= 4 * BLOCK_SIZE {
                le_16k += 1;
            }
            if len >= 256 * 1024 {
                ge_256k += 1;
            }
            if len == MAX_EXTENT_BYTES {
                eq_max_extent += 1;
            }
        }

        let pct_4k = (eq_4k as f64) / (samples as f64);
        let pct_le_16k = (le_16k as f64) / (samples as f64);
        let pct_ge_256k = (ge_256k as f64) / (samples as f64);
        assert!((0.43..=0.49).contains(&pct_4k), "4 KiB share={pct_4k:.3}");
        assert!((0.69..=0.75).contains(&pct_le_16k), "<=16 KiB share={pct_le_16k:.3}");
        assert!((0.07..=0.11).contains(&pct_ge_256k), ">=256 KiB share={pct_ge_256k:.3}");
        assert!(eq_max_extent > 0);
    }

    #[fuchsia::test]
    fn cold_anchors_persist_and_hot_files_dominate_writes() {
        let dir = tempdir().unwrap();
        let fake = FakeVolumeInfo::new(0, 64 * 1024 * 1024);
        let config =
            Config { target_fill_percent: 25, cold_bytes_percent: 55, mutable_file_count: 100 };
        let stressor = Stressor::with_provider(
            dir.path().to_path_buf(),
            config,
            Box::new(SharedVolumeInfo(fake.clone())),
        );

        let mut rng = StdRng::seed_from_u64(42);
        let mut buf = Vec::new();
        for _ in 0..400 {
            stressor.work_unit(&mut rng, &mut buf);
        }

        let cold_snapshot: Vec<PathBuf> =
            stressor.cold_files.read().iter().map(|f| f.path.clone()).collect();
        assert!(!cold_snapshot.is_empty(), "cold anchor files should be populated");

        // Force draining phase and ensure recycling never deletes cold anchor files.
        fake.used.store(32 * 1024 * 1024, Ordering::Relaxed);
        stressor.refresh_usage();
        assert!(stressor.draining.load(Ordering::Acquire));

        for _ in 0..200 {
            stressor.work_unit(&mut rng, &mut buf);
        }
        for cold_path in &cold_snapshot {
            assert!(cold_path.exists(), "cold anchor {cold_path:?} must never be deleted");
        }

        let stats = *stressor.op_stats.lock();
        let hot_writes = stats[OP_OVERWRITE_DB] + stats[OP_APPEND_SMALL] + stats[OP_WRITE_LARGE];
        let warm_writes = stats[OP_WRITE_WARM];
        assert!(
            hot_writes > warm_writes * 4,
            "hot writes ({hot_writes}) should strongly dominate warm writes ({warm_writes})"
        );
    }

    #[fuchsia::test]
    fn drain_hysteresis_exits_above_cold_floor() {
        let total = 100 * 1024 * 1024u64;
        for (target_fill_percent, cold_bytes_percent) in [(20, 90), (5, 55), (2, 55)] {
            let dir = tempdir().unwrap();
            let fake = FakeVolumeInfo::new(0, total);
            let config = Config { target_fill_percent, cold_bytes_percent, mutable_file_count: 40 };
            let stressor = Stressor::with_provider(
                dir.path().to_path_buf(),
                config,
                Box::new(SharedVolumeInfo(fake.clone())),
            );

            // Crossing `target_used_bytes` latches `draining`.
            fake.used.store(stressor.target_used_bytes, Ordering::Relaxed);
            stressor.refresh_usage();
            assert!(stressor.draining.load(Ordering::Acquire));

            // Draining down to `target_cold_bytes` (only undeletable cold anchors left) must exit
            // draining rather than remaining wedged.
            fake.used.store(stressor.target_cold_bytes, Ordering::Relaxed);
            stressor.refresh_usage();
            assert!(
                !stressor.draining.load(Ordering::Acquire),
                "draining stayed wedged for fill={target_fill_percent}%, cold={cold_bytes_percent}%"
            );
        }
    }

    #[fuchsia::test]
    fn concurrent_cold_population_respects_budget() {
        let dir = tempdir().unwrap();
        let fake = FakeVolumeInfo::new(0, 20 * 1024 * 1024);
        let config =
            Config { target_fill_percent: 50, cold_bytes_percent: 40, mutable_file_count: 40 };
        let stressor = Stressor::with_provider(
            dir.path().to_path_buf(),
            config,
            Box::new(SharedVolumeInfo(fake)),
        );

        let handles: Vec<_> = (0..8u64)
            .map(|seed| {
                let s = stressor.clone();
                std::thread::spawn(move || {
                    let mut rng = StdRng::seed_from_u64(100 + seed);
                    let mut buf = Vec::new();
                    for _ in 0..32 {
                        s.do_populate_cold(&mut rng, &mut buf);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let written = stressor.cold_bytes_written.load(Ordering::Relaxed);
        let reserved = stressor.cold_bytes_reserved.load(Ordering::Relaxed);
        let target_cold = stressor.target_cold_bytes;
        assert_eq!(written, reserved);
        assert!(
            written <= target_cold,
            "cold bytes ({written}) exceeded target_cold_bytes ({target_cold})"
        );
    }
}
