// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::stress::MemoryPressureStats;
use anyhow::Context as _;
use argh::FromArgs;
use fidl_fuchsia_io as fio;
use fuchsia_trace as trace;
use fuchsiaperf::{Direction, FuchsiaPerfBenchmarkResult, Unit};
use rand::{RngExt as _, SeedableRng as _};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub const KB: u64 = 1024;
pub const MB: u64 = 1024 * KB;
pub const PAGE_SIZE: u64 = 4096;

pub const BURST_IO_PREALLOC_SIZE: u64 = 55 * MB;

pub const NS_PER_MS: f64 = 1_000_000.0;

pub const RANDOM_IO_WRITE_PATTERN: u8 = 0xBB;
pub const BURST_IO_WRITE_PATTERN: u8 = 0xCC;

const PREFILL_CHUNK_BYTES: usize = MB as usize;
const PREFILL_DEFAULT_SEED: u64 = 0x9E37_79B9_7F4A_7C15;
const PREFILL_SEED_MIX: u64 = 0xA5A5_5A5A_5A5A_5A5A;
// Pause briefly after unlinking the temporary prefill name so Fxfs's async
// zero-children teardown drops the pager-backed VMO before reopen.
const POST_PREFILL_EVICTION_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug, Default, PartialEq, Eq)]
struct LiveWindow {
    read_bytes: u64,
    write_bytes: u64,
    max_op_ns: u64,
    max_fsync_ns: u64,
}

impl LiveWindow {
    fn is_empty(&self) -> bool {
        self.read_bytes == 0
            && self.write_bytes == 0
            && self.max_op_ns == 0
            && self.max_fsync_ns == 0
    }
}

#[derive(Default, Debug)]
struct LiveCounters {
    read_bytes: AtomicU64,
    write_bytes: AtomicU64,
    max_op_ns: AtomicU64,
    max_fsync_ns: AtomicU64,
}

impl LiveCounters {
    fn take_window(&self) -> LiveWindow {
        LiveWindow {
            read_bytes: self.read_bytes.swap(0, Ordering::Relaxed),
            write_bytes: self.write_bytes.swap(0, Ordering::Relaxed),
            max_op_ns: self.max_op_ns.swap(0, Ordering::Relaxed),
            max_fsync_ns: self.max_fsync_ns.swap(0, Ordering::Relaxed),
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct Metrics {
    pub read_ops: u64,
    pub write_ops: u64,
    pub fsync_ops: u64,
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub max_read_latency_ns: u64,
    pub max_write_latency_ns: u64,
    pub max_fsync_latency_ns: u64,
    pub total_write_latency_ns: u64,
    pub total_read_latency_ns: u64,
    pub total_fsync_latency_ns: u64,
    pub op_latencies_ns: Vec<u64>,
    pub fsync_latencies_ns: Vec<u64>,
    live: Option<Arc<LiveCounters>>,
}

impl Metrics {
    fn with_live(live: Option<Arc<LiveCounters>>) -> Self {
        Self { live, ..Default::default() }
    }

    pub fn record_read(&mut self, bytes_read: u64, elapsed_ns: u64) {
        self.read_ops += 1;
        self.read_bytes += bytes_read;
        self.max_read_latency_ns = std::cmp::max(self.max_read_latency_ns, elapsed_ns);
        self.total_read_latency_ns += elapsed_ns;
        self.op_latencies_ns.push(elapsed_ns);
        if let Some(live) = &self.live {
            live.read_bytes.fetch_add(bytes_read, Ordering::Relaxed);
            live.max_op_ns.fetch_max(elapsed_ns, Ordering::Relaxed);
        }
    }

    pub fn record_write(&mut self, bytes_written: u64, elapsed_ns: u64) {
        self.write_ops += 1;
        self.write_bytes += bytes_written;
        self.max_write_latency_ns = std::cmp::max(self.max_write_latency_ns, elapsed_ns);
        self.total_write_latency_ns += elapsed_ns;
        self.op_latencies_ns.push(elapsed_ns);
        if let Some(live) = &self.live {
            live.write_bytes.fetch_add(bytes_written, Ordering::Relaxed);
            live.max_op_ns.fetch_max(elapsed_ns, Ordering::Relaxed);
        }
    }

    pub fn record_fsync(&mut self, elapsed_ns: u64) {
        self.fsync_ops += 1;
        self.max_fsync_latency_ns = std::cmp::max(self.max_fsync_latency_ns, elapsed_ns);
        self.total_fsync_latency_ns += elapsed_ns;
        self.fsync_latencies_ns.push(elapsed_ns);
        if let Some(live) = &self.live {
            live.max_fsync_ns.fetch_max(elapsed_ns, Ordering::Relaxed);
        }
    }

    pub fn merge(&mut self, other: &Metrics) {
        self.read_ops += other.read_ops;
        self.write_ops += other.write_ops;
        self.fsync_ops += other.fsync_ops;
        self.read_bytes += other.read_bytes;
        self.write_bytes += other.write_bytes;
        self.max_read_latency_ns =
            std::cmp::max(self.max_read_latency_ns, other.max_read_latency_ns);
        self.max_write_latency_ns =
            std::cmp::max(self.max_write_latency_ns, other.max_write_latency_ns);
        self.max_fsync_latency_ns =
            std::cmp::max(self.max_fsync_latency_ns, other.max_fsync_latency_ns);
        self.total_write_latency_ns += other.total_write_latency_ns;
        self.total_read_latency_ns += other.total_read_latency_ns;
        self.total_fsync_latency_ns += other.total_fsync_latency_ns;
        self.op_latencies_ns.extend_from_slice(&other.op_latencies_ns);
        self.fsync_latencies_ns.extend_from_slice(&other.fsync_latencies_ns);
    }
}

struct Timer {
    start: zx::MonotonicInstant,
}

impl Timer {
    fn start() -> Self {
        Self { start: zx::MonotonicInstant::get() }
    }

    fn elapsed_ns(&self) -> u64 {
        (zx::MonotonicInstant::get() - self.start).into_nanos() as u64
    }
}

fn do_fsync(file_proxy: &fio::FileSynchronousProxy, metrics: &mut Metrics) -> anyhow::Result<()> {
    let timer = Timer::start();
    trace::duration!("benchmark", "fsync");
    let deadline = zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(30));
    file_proxy.sync(deadline).context("FIDL error on fsync")?.map_err(|status| {
        anyhow::anyhow!("fsync status: {:?}", zx::Status::err_from_raw(status))
    })?;
    metrics.record_fsync(timer.elapsed_ns());
    Ok(())
}

struct RateLimiter {
    start_run: Instant,
    rate_mibs: u64,
}

impl RateLimiter {
    fn new(rate_mibs: u64) -> Self {
        Self { start_run: Instant::now(), rate_mibs }
    }

    fn sleep_if_needed(&mut self, total_bytes_processed: u64) {
        if self.rate_mibs > 0 {
            let target_duration = Duration::from_secs_f64(
                total_bytes_processed as f64 / (self.rate_mibs * 1024 * 1024) as f64,
            );
            let elapsed = self.start_run.elapsed();
            if elapsed < target_duration {
                thread::sleep(target_duration - elapsed);
            } else if elapsed > target_duration + Duration::from_millis(50) {
                self.start_run = Instant::now() - target_duration;
            }
        }
    }
}

fn shuffle_u64(slice: &mut [u64], rng: &mut rand::rngs::StdRng) {
    for i in (1..slice.len()).rev() {
        let j = rng.random_range(0..=i);
        slice.swap(i, j);
    }
}

/// Visits disjoint `stride_bytes` chunks in shuffled order before reshuffling
/// so random reads do not reuse pages brought in by filesystem read-ahead.
struct DisjointChunkOffsets {
    stride_bytes: u64,
    pages_per_chunk: u64,
    chunks: Vec<u64>,
    cursor: usize,
}

impl DisjointChunkOffsets {
    fn new(
        file_size_bytes: u64,
        op_size_bytes: u64,
        stride_bytes: u64,
        rng: &mut rand::rngs::StdRng,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            stride_bytes >= op_size_bytes,
            "unique_stride_bytes ({}) < op_size_bytes ({})",
            stride_bytes,
            op_size_bytes
        );
        let num_chunks = file_size_bytes / stride_bytes;
        anyhow::ensure!(
            num_chunks > 0,
            "file_size_bytes ({}) < unique_stride_bytes ({})",
            file_size_bytes,
            stride_bytes
        );
        let mut chunks: Vec<u64> = (0..num_chunks).collect();
        shuffle_u64(&mut chunks, rng);
        let pages_per_chunk = (stride_bytes - op_size_bytes) / PAGE_SIZE + 1;
        Ok(Self { stride_bytes, pages_per_chunk, chunks, cursor: 0 })
    }

    fn next_offset(&mut self, rng: &mut rand::rngs::StdRng) -> u64 {
        if self.cursor == self.chunks.len() {
            shuffle_u64(&mut self.chunks, rng);
            self.cursor = 0;
        }
        let chunk = self.chunks[self.cursor];
        self.cursor += 1;
        let page_in_chunk =
            if self.pages_per_chunk <= 1 { 0 } else { rng.random_range(0..self.pages_per_chunk) };
        chunk * self.stride_bytes + page_in_chunk * PAGE_SIZE
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_random(
    vmo: zx::Vmo,
    file_proxy: &fio::FileSynchronousProxy,
    op_size_bytes: usize,
    file_size_bytes: u64,
    read_percentage: u32,
    fsync_every_n_ops: u64,
    rate_mibs: u64,
    seed: u64,
    unique_stride_bytes: u64,
    stop_signal: Arc<AtomicBool>,
    metrics: &mut Metrics,
) -> anyhow::Result<()> {
    let mut rng = if seed == 0 {
        rand::rngs::StdRng::from_rng(&mut rand::rng())
    } else {
        rand::rngs::StdRng::seed_from_u64(seed)
    };
    let mut chunk_offsets = if unique_stride_bytes > 0 {
        Some(DisjointChunkOffsets::new(
            file_size_bytes,
            op_size_bytes as u64,
            unique_stride_bytes,
            &mut rng,
        )?)
    } else {
        None
    };
    let mut op_count = 0;
    let mut rate_limiter = RateLimiter::new(rate_mibs);
    let mut total_bytes_processed = 0u64;
    let mut io_buffer = vec![0u8; op_size_bytes];

    while !stop_signal.load(Ordering::Relaxed) {
        let mut offset = if let Some(chunks) = chunk_offsets.as_mut() {
            chunks.next_offset(&mut rng)
        } else {
            let range = file_size_bytes.saturating_sub(op_size_bytes as u64);
            let max_page_index = range / PAGE_SIZE;
            if max_page_index == 0 { 0 } else { rng.random_range(0..=max_page_index) * PAGE_SIZE }
        };
        let is_read = rng.random_range(0..100) < read_percentage;
        let buf_slice = &mut io_buffer[..op_size_bytes];

        if offset + op_size_bytes as u64 > file_size_bytes {
            offset = 0;
        }

        let timer = Timer::start();
        if is_read {
            trace::duration!(
                "benchmark",
                "vmo_read",
                "bytes" => op_size_bytes as u64,
                "offset" => offset
            );
            vmo.read(buf_slice, offset).context("VMO read failed")?;
            metrics.record_read(op_size_bytes as u64, timer.elapsed_ns());
        } else {
            buf_slice.fill(RANDOM_IO_WRITE_PATTERN);
            trace::duration!(
                "benchmark",
                "vmo_write",
                "bytes" => op_size_bytes as u64,
                "offset" => offset
            );
            vmo.write(buf_slice, offset).context("VMO write failed")?;
            metrics.record_write(op_size_bytes as u64, timer.elapsed_ns());
        }

        let is_fsync = !is_read && fsync_every_n_ops > 0 && op_count % fsync_every_n_ops == 0;
        if is_fsync {
            do_fsync(file_proxy, metrics)?;
        }

        if !is_read {
            op_count += 1;
        }

        total_bytes_processed += op_size_bytes as u64;
        rate_limiter.sleep_if_needed(total_bytes_processed);
    }

    if fsync_every_n_ops > 0 {
        do_fsync(file_proxy, metrics)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn run_sequential(
    zx_vmo: zx::Vmo,
    file_proxy: &fio::FileSynchronousProxy,
    op_size_bytes: usize,
    file_size_bytes: u64,
    rate_mibs: u64,
    fsync_every_n_ops: u64,
    read: bool,
    stop_signal: Arc<AtomicBool>,
    metrics: &mut Metrics,
) -> anyhow::Result<()> {
    let mut io_buffer = vec![0u8; op_size_bytes];
    if !read {
        io_buffer.fill(0x99);
    }

    let mut offset = 0;
    let mut op_count = 0;
    let mut rate_limiter = RateLimiter::new(rate_mibs);
    let mut total_bytes_processed = 0u64;

    while !stop_signal.load(Ordering::Relaxed) {
        if offset + op_size_bytes as u64 > file_size_bytes {
            if !read && fsync_every_n_ops == 0 {
                do_fsync(file_proxy, metrics)?;
            }
            offset = 0;
        }

        let timer = Timer::start();
        if read {
            trace::duration!(
                "benchmark",
                "vmo_read",
                "bytes" => op_size_bytes as u64,
                "offset" => offset
            );
            zx_vmo.read(&mut io_buffer, offset).context("Sequential VMO read failed")?;
            metrics.record_read(op_size_bytes as u64, timer.elapsed_ns());
        } else {
            trace::duration!(
                "benchmark",
                "vmo_write",
                "bytes" => op_size_bytes as u64,
                "offset" => offset
            );
            zx_vmo.write(&io_buffer, offset).context("Sequential VMO write failed")?;
            metrics.record_write(op_size_bytes as u64, timer.elapsed_ns());
        }

        let is_fsync = !read && fsync_every_n_ops > 0 && op_count % fsync_every_n_ops == 0;
        if is_fsync {
            do_fsync(file_proxy, metrics)?;
        }

        if !read {
            op_count += 1;
        }

        offset += op_size_bytes as u64;
        total_bytes_processed += op_size_bytes as u64;
        rate_limiter.sleep_if_needed(total_bytes_processed);
    }

    if !read {
        do_fsync(file_proxy, metrics)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn run_burst(
    vmo: zx::Vmo,
    file_proxy: &fio::FileSynchronousProxy,
    op_size_bytes: usize,
    burst_ops_count: usize,
    sleep_between_bursts_ms: u64,
    periodic_fsync_ms: u64,
    read: bool,
    rate_mibs: u64,
    stop_signal: Arc<AtomicBool>,
    metrics: &mut Metrics,
) -> anyhow::Result<()> {
    let mut io_buffer = vec![0u8; op_size_bytes];
    let buf_slice = &mut io_buffer[..op_size_bytes];
    if !read {
        buf_slice.fill(BURST_IO_WRITE_PATTERN);
    }
    let mut offset = 0;
    let mut last_fsync = Instant::now();
    let mut rate_limiter = RateLimiter::new(rate_mibs);
    let mut total_bytes_processed = 0u64;

    while !stop_signal.load(Ordering::Relaxed) {
        for _ in 0..burst_ops_count {
            if offset + op_size_bytes as u64 > BURST_IO_PREALLOC_SIZE {
                offset = 0;
            }
            let timer = Timer::start();
            if read {
                trace::duration!(
                    "benchmark",
                    "vmo_read",
                    "bytes" => op_size_bytes as u64,
                    "offset" => offset
                );
                vmo.read(buf_slice, offset).context("VMO burst read failed")?;
                metrics.record_read(op_size_bytes as u64, timer.elapsed_ns());
            } else {
                trace::duration!(
                    "benchmark",
                    "vmo_write",
                    "bytes" => op_size_bytes as u64,
                    "offset" => offset
                );
                vmo.write(buf_slice, offset).context("VMO burst write failed")?;
                metrics.record_write(op_size_bytes as u64, timer.elapsed_ns());
            }
            offset += op_size_bytes as u64;
            total_bytes_processed += op_size_bytes as u64;
        }

        if !read {
            let is_fsync = periodic_fsync_ms > 0
                && last_fsync.elapsed().as_millis() >= periodic_fsync_ms as u128;
            if is_fsync {
                do_fsync(file_proxy, metrics)?;
                last_fsync = Instant::now();
            }
        }

        rate_limiter.sleep_if_needed(total_bytes_processed);
        thread::sleep(Duration::from_millis(sleep_between_bursts_ms));
    }

    if !read {
        do_fsync(file_proxy, metrics)?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn run_transfer(
    source_vmo: zx::Vmo,
    dest_vmo: zx::Vmo,
    dest_proxy: &fio::FileSynchronousProxy,
    op_size_bytes: usize,
    file_size_bytes: u64,
    xor_transform: bool,
    rate_mibs: u64,
    fsync_every_n_ops: u64,
    stop_signal: Arc<AtomicBool>,
    metrics: &mut Metrics,
) -> anyhow::Result<()> {
    let mut op_count = 0;
    let mut rate_limiter = RateLimiter::new(rate_mibs);
    let mut total_bytes_processed = 0u64;
    let mut io_buffer = vec![0u8; op_size_bytes];

    while !stop_signal.load(Ordering::Relaxed) {
        let offset = (op_count as u64 * op_size_bytes as u64) % file_size_bytes;

        let read_timer = Timer::start();
        source_vmo.read(&mut io_buffer, offset).context("Failed to read from source VMO")?;
        metrics.record_read(op_size_bytes as u64, read_timer.elapsed_ns());

        if xor_transform {
            for b in &mut io_buffer {
                *b ^= 0x55;
            }
        }

        let write_timer = Timer::start();
        dest_vmo.write(&io_buffer, offset).context("Failed to write to dest VMO")?;
        metrics.record_write(op_size_bytes as u64, write_timer.elapsed_ns());

        op_count += 1;
        total_bytes_processed += op_size_bytes as u64;
        rate_limiter.sleep_if_needed(total_bytes_processed);

        if fsync_every_n_ops > 0 && op_count % fsync_every_n_ops == 0 {
            do_fsync(dest_proxy, metrics)?;
        }
    }

    if fsync_every_n_ops > 0 {
        do_fsync(dest_proxy, metrics)?;
    }

    Ok(())
}

#[derive(FromArgs, Debug, Clone)]
#[argh(subcommand, name = "random")]
/// Run a random write/read workload.
pub struct RandomArgs {
    /// block size in bytes (default: 4096)
    #[argh(option, default = "4096")]
    pub op_size_bytes: u64,

    /// total backing file size in bytes (default: 67108864)
    #[argh(option, default = "67108864")]
    pub file_size_bytes: u64,

    /// percentage of read operations (0 to 100)
    #[argh(option, default = "50")]
    pub read_percentage: u32,

    /// trigger fsync every N operations (default: 0)
    #[argh(option, default = "0")]
    pub fsync_every_n_ops: u64,

    /// rate limit operations in MiB/s (default: 0)
    #[argh(option, default = "0")]
    pub rate_mibs: u64,

    /// RNG seed for reproducibility (default: 0)
    #[argh(option, default = "0")]
    pub seed: u64,

    /// prefill with non-zero bytes and evict from page cache before timing
    #[argh(switch)]
    pub prefill: bool,

    /// shuffle disjoint chunks of this size in bytes to avoid read-ahead reuse (default: 0)
    #[argh(option, default = "0")]
    pub unique_stride_bytes: u64,
}

#[derive(FromArgs, Debug, Clone)]
#[argh(subcommand, name = "sequential")]
/// Run a sequential write workload.
pub struct SequentialArgs {
    /// block size in bytes (default: 131072)
    #[argh(option, default = "131072")]
    pub op_size_bytes: u64,

    /// total backing file size in bytes (default: 1073741824)
    #[argh(option, default = "1073741824")]
    pub file_size_bytes: u64,

    /// perform sequential read instead of write
    #[argh(switch)]
    pub read: bool,

    /// trigger fsync every N operations (default: 0)
    #[argh(option, default = "0")]
    pub fsync_every_n_ops: u64,

    /// rate limit operations in MiB/s (default: 0)
    #[argh(option, default = "0")]
    pub rate_mibs: u64,
}

#[derive(FromArgs, Debug, Clone)]
#[argh(subcommand, name = "burst")]
/// Run a burst workload.
pub struct BurstArgs {
    /// block size in bytes (default: 4096)
    #[argh(option, default = "4096")]
    pub op_size_bytes: u64,

    /// number of operations in a single burst (default: 1000)
    #[argh(option, default = "1000")]
    pub burst_ops_count: u64,

    /// sleep duration between bursts in ms (default: 100)
    #[argh(option, default = "100")]
    pub sleep_between_bursts_ms: u64,

    /// periodic fsync interval in ms (default: 1000)
    #[argh(option, default = "1000")]
    pub periodic_fsync_ms: u64,

    /// perform burst read instead of write
    #[argh(switch)]
    pub read: bool,

    /// rate limit operations in MiB/s (default: 0)
    #[argh(option, default = "0")]
    pub rate_mibs: u64,
}

#[derive(FromArgs, Debug, Clone)]
#[argh(subcommand, name = "transfer")]
/// Run a dual-file transfer (copy or compress).
pub struct TransferArgs {
    /// block size in bytes (default: 131072)
    #[argh(option, default = "131072")]
    pub op_size_bytes: u64,

    /// total backing file size in bytes (default: 67108864)
    #[argh(option, default = "67108864")]
    pub file_size_bytes: u64,

    /// perform CPU XOR transformation on data before writing
    #[argh(switch)]
    pub xor_transform: bool,

    /// trigger fsync every N operations (default: 0)
    #[argh(option, default = "0")]
    pub fsync_every_n_ops: u64,

    /// rate limit operations in MiB/s (default: 0)
    #[argh(option, default = "0")]
    pub rate_mibs: u64,
}

#[derive(FromArgs, Debug, Clone)]
#[argh(subcommand)]
pub enum WorkloadSubcommand {
    Random(RandomArgs),
    Sequential(SequentialArgs),
    Burst(BurstArgs),
    Transfer(TransferArgs),
}

impl WorkloadSubcommand {
    pub fn name(&self) -> &'static str {
        match self {
            WorkloadSubcommand::Random(_) => "random",
            WorkloadSubcommand::Sequential(_) => "sequential",
            WorkloadSubcommand::Burst(_) => "burst",
            WorkloadSubcommand::Transfer(_) => "transfer",
        }
    }
}

/// A workload paired with an explicit persona label for metrics and time-series output.
#[derive(Debug, Clone)]
pub struct WorkloadSpec {
    pub persona: &'static str,
    pub subcommand: WorkloadSubcommand,
}

impl WorkloadSpec {
    pub fn new(persona: &'static str, subcommand: WorkloadSubcommand) -> Self {
        Self { persona, subcommand }
    }
}

impl From<WorkloadSubcommand> for WorkloadSpec {
    fn from(subcommand: WorkloadSubcommand) -> Self {
        let persona = match &subcommand {
            WorkloadSubcommand::Random(args) => {
                if args.rate_mibs == 0 {
                    "AppLaunch"
                } else {
                    "Database"
                }
            }
            WorkloadSubcommand::Sequential(args) => {
                if args.fsync_every_n_ops > 0 {
                    "Media"
                } else {
                    "Download"
                }
            }
            WorkloadSubcommand::Transfer(args) => {
                if args.xor_transform {
                    "Compress"
                } else {
                    "Copy"
                }
            }
            WorkloadSubcommand::Burst(_) => "Media",
        };
        Self { persona, subcommand }
    }
}

pub fn get_effective_op_size(op_size_bytes: u64) -> u64 {
    if op_size_bytes == 0 { PAGE_SIZE } else { op_size_bytes }
}

fn backing_vmo_from_file(
    file: &std::fs::File,
    read_only: bool,
) -> anyhow::Result<(fio::FileSynchronousProxy, zx::Vmo)> {
    let zx_channel = fdio::clone_channel(file).context("Failed to clone fdio channel")?;
    let file_proxy = fio::FileSynchronousProxy::new(zx_channel);
    let vmo_flags = if read_only {
        fio::VmoFlags::READ | fio::VmoFlags::SHARED_BUFFER
    } else {
        fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::SHARED_BUFFER
    };
    let deadline = zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(30));
    let vmo_handle = file_proxy
        .get_backing_memory(vmo_flags, deadline)
        .context("Failed to get backing memory via FIDL")?
        .map_err(|status| {
            anyhow::anyhow!("get_backing_memory status: {:?}", zx::Status::err_from_raw(status))
        })?;
    Ok((file_proxy, zx::Vmo::from(vmo_handle)))
}

fn prefill_tmp_path(file_path: &Path) -> PathBuf {
    let mut tmp = file_path.as_os_str().to_os_string();
    tmp.push(".prefill_tmp");
    PathBuf::from(tmp)
}

fn write_prefill_pattern(
    writer: &mut impl std::io::Write,
    size_bytes: u64,
    seed: u64,
) -> anyhow::Result<()> {
    // Non-zero, offset-stamped pages prevent sparse or zero-page elision so
    // subsequent cold reads must fault actual extents from storage.
    let mut buf = vec![0u8; PREFILL_CHUNK_BYTES];
    let mixed = seed ^ PREFILL_SEED_MIX;
    let mut state = if seed == 0 || mixed == 0 { PREFILL_DEFAULT_SEED } else { mixed };
    for word in buf.chunks_exact_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        word.copy_from_slice(&state.to_le_bytes());
    }

    let mut written: u64 = 0;
    while written < size_bytes {
        let to_write = std::cmp::min(PREFILL_CHUNK_BYTES as u64, size_bytes - written) as usize;
        let slice = &mut buf[..to_write];
        for (idx, page) in slice.chunks_mut(PAGE_SIZE as usize).enumerate() {
            if page.len() >= 8 {
                let page_off = written + (idx as u64) * PAGE_SIZE;
                page[..8].copy_from_slice(&page_off.to_le_bytes());
            }
        }
        writer.write_all(slice).context("Prefill write_all failed")?;
        written += to_write as u64;
    }
    writer.flush().context("Prefill flush failed")?;
    Ok(())
}

pub fn prefill_file(file_path: &Path, size_bytes: u64, seed: u64) -> anyhow::Result<()> {
    let tmp_path = prefill_tmp_path(file_path);
    let _tmp_guard = FileCleanupGuard { paths: vec![tmp_path.to_string_lossy().into_owned()] };
    let _ = std::fs::remove_file(&tmp_path);
    let _ = std::fs::remove_file(file_path);

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .with_context(|| format!("Failed to create prefill file {}", tmp_path.display()))?;

    write_prefill_pattern(&mut file, size_bytes, seed)?;
    file.sync_all().context("Prefill sync_all failed")?;
    drop(file);

    // Hard-linking inserts the target dirent without populating Fxfs's dirent
    // cache; unlinking the temporary name drops the last strong reference to the
    // cached node so reopening faults pages from storage.
    std::fs::hard_link(&tmp_path, file_path).with_context(|| {
        format!("Failed to hard-link {} -> {}", tmp_path.display(), file_path.display())
    })?;
    std::fs::remove_file(&tmp_path)
        .with_context(|| format!("Failed to remove {}", tmp_path.display()))?;
    thread::sleep(POST_PREFILL_EVICTION_DELAY);
    Ok(())
}

pub fn open_existing_backing_vmo(
    file_path: &Path,
    read_only: bool,
) -> anyhow::Result<(fio::FileSynchronousProxy, zx::Vmo)> {
    let file = if read_only {
        OpenOptions::new().read(true).open(file_path)
    } else {
        OpenOptions::new().read(true).write(true).open(file_path)
    }
    .with_context(|| format!("Failed to open backing file {}", file_path.display()))?;
    backing_vmo_from_file(&file, read_only)
}

pub fn setup_backing_vmo(
    file_path: &Path,
    size_bytes: u64,
) -> anyhow::Result<(fio::FileSynchronousProxy, zx::Vmo)> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(file_path)
        .context("Failed to open or create target file under /data")?;
    if size_bytes > 0 {
        file.set_len(size_bytes).context("Failed to set file size limit")?;
    }
    backing_vmo_from_file(&file, false)
}

pub struct StopSignalGuard(pub Arc<AtomicBool>);
impl Drop for StopSignalGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub struct FileCleanupGuard {
    pub paths: Vec<String>,
}
impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn percentile_sorted(sorted: &[u64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * pct).round() as usize;
    sorted[std::cmp::min(idx, sorted.len() - 1)] as f64
}

fn format_persona_summary(
    run_name: &str,
    persona: &str,
    throughput_bps: f64,
    p50_op_ns: f64,
    p95_op_ns: f64,
    p99_op_ns: f64,
    max_write_ns: Option<u64>,
    fsync_percentiles_ns: Option<(f64, f64, f64)>,
) -> String {
    let mut line = format!(
        "{}/{}: throughput={:.2} MiB/s p50_op={:.3} ms p95_op={:.3} ms p99_op={:.3} ms",
        run_name,
        persona,
        throughput_bps / MB as f64,
        p50_op_ns / NS_PER_MS,
        p95_op_ns / NS_PER_MS,
        p99_op_ns / NS_PER_MS,
    );
    if let Some(max_write) = max_write_ns {
        line.push_str(&format!(" max_write={:.3} ms", max_write as f64 / NS_PER_MS));
    }
    if let Some((p50_fsync, p95_fsync, p99_fsync)) = fsync_percentiles_ns {
        line.push_str(&format!(
            " p50_fsync={:.3} ms p95_fsync={:.3} ms p99_fsync={:.3} ms",
            p50_fsync / NS_PER_MS,
            p95_fsync / NS_PER_MS,
            p99_fsync / NS_PER_MS,
        ));
    }
    line
}

fn summarize_run(
    run_name: &str,
    persona_map: &std::collections::BTreeMap<&'static str, Metrics>,
    elapsed_secs: f64,
    max_mem_level: fidl_fuchsia_memorypressure::Level,
) -> (Vec<FuchsiaPerfBenchmarkResult>, Vec<String>) {
    let mut total_bytes = 0;
    let mut perf_results = Vec::new();
    let mut summary_lines = Vec::new();
    // Scoped to fsync_*/sync_* runs to keep Track 1-3 expected CI metric names unchanged.
    let emit_p50 = run_name.starts_with("fsync_") || run_name.starts_with("sync_");

    for (persona, m) in persona_map {
        total_bytes += m.write_bytes + m.read_bytes;
        let mut sorted_ops = m.op_latencies_ns.clone();
        sorted_ops.sort_unstable();
        let p50_op = percentile_sorted(&sorted_ops, 0.50);
        let p95_op = percentile_sorted(&sorted_ops, 0.95);
        let p99_op = percentile_sorted(&sorted_ops, 0.99);
        let throughput = if elapsed_secs > 0.0 {
            (m.write_bytes + m.read_bytes) as f64 / elapsed_secs
        } else {
            0.0
        };

        if emit_p50 {
            perf_results.push(FuchsiaPerfBenchmarkResult {
                label: format!("{}/{}/p50_op_latency", run_name, persona),
                test_suite: "fuchsia.io_stress".to_string(),
                unit: Unit::Nanoseconds,
                direction: Direction::SmallerBetter,
                values: vec![p50_op],
            });
        }
        perf_results.push(FuchsiaPerfBenchmarkResult {
            label: format!("{}/{}/p95_op_latency", run_name, persona),
            test_suite: "fuchsia.io_stress".to_string(),
            unit: Unit::Nanoseconds,
            direction: Direction::SmallerBetter,
            values: vec![p95_op],
        });
        perf_results.push(FuchsiaPerfBenchmarkResult {
            label: format!("{}/{}/p99_op_latency", run_name, persona),
            test_suite: "fuchsia.io_stress".to_string(),
            unit: Unit::Nanoseconds,
            direction: Direction::SmallerBetter,
            values: vec![p99_op],
        });
        perf_results.push(FuchsiaPerfBenchmarkResult {
            label: format!("{}/{}/throughput", run_name, persona),
            test_suite: "fuchsia.io_stress".to_string(),
            unit: Unit::BytesPerSecond,
            direction: Direction::BiggerBetter,
            values: vec![throughput],
        });
        // Scoped to streaming_* runs to keep Track 1-3 expected CI metric names unchanged.
        if run_name.starts_with("streaming_") && m.write_ops > 0 {
            perf_results.push(FuchsiaPerfBenchmarkResult {
                label: format!("{}/{}/max_write_latency", run_name, persona),
                test_suite: "fuchsia.io_stress".to_string(),
                unit: Unit::Nanoseconds,
                direction: Direction::SmallerBetter,
                values: vec![m.max_write_latency_ns as f64],
            });
        }
        let fsync_percentiles = if m.fsync_ops > 0 {
            let mut sorted_fsync = m.fsync_latencies_ns.clone();
            sorted_fsync.sort_unstable();
            let p50_fsync = percentile_sorted(&sorted_fsync, 0.50);
            let p95_fsync = percentile_sorted(&sorted_fsync, 0.95);
            let p99_fsync = percentile_sorted(&sorted_fsync, 0.99);
            if emit_p50 {
                perf_results.push(FuchsiaPerfBenchmarkResult {
                    label: format!("{}/{}/p50_fsync_latency", run_name, persona),
                    test_suite: "fuchsia.io_stress".to_string(),
                    unit: Unit::Nanoseconds,
                    direction: Direction::SmallerBetter,
                    values: vec![p50_fsync],
                });
            }
            perf_results.push(FuchsiaPerfBenchmarkResult {
                label: format!("{}/{}/p95_fsync_latency", run_name, persona),
                test_suite: "fuchsia.io_stress".to_string(),
                unit: Unit::Nanoseconds,
                direction: Direction::SmallerBetter,
                values: vec![p95_fsync],
            });
            perf_results.push(FuchsiaPerfBenchmarkResult {
                label: format!("{}/{}/p99_fsync_latency", run_name, persona),
                test_suite: "fuchsia.io_stress".to_string(),
                unit: Unit::Nanoseconds,
                direction: Direction::SmallerBetter,
                values: vec![p99_fsync],
            });
            Some((p50_fsync, p95_fsync, p99_fsync))
        } else {
            None
        };
        summary_lines.push(format_persona_summary(
            run_name,
            persona,
            throughput,
            p50_op,
            p95_op,
            p99_op,
            (m.write_ops > 0).then_some(m.max_write_latency_ns),
            fsync_percentiles,
        ));
    }

    let total_throughput_bps =
        if elapsed_secs > 0.0 { total_bytes as f64 / elapsed_secs } else { 0.0 };
    let mem_score = match max_mem_level {
        fidl_fuchsia_memorypressure::Level::Normal => 0.0,
        fidl_fuchsia_memorypressure::Level::Warning => 1.0,
        fidl_fuchsia_memorypressure::Level::Critical => 2.0,
    };

    perf_results.push(FuchsiaPerfBenchmarkResult {
        label: format!("{}/total_throughput", run_name),
        test_suite: "fuchsia.io_stress".to_string(),
        unit: Unit::BytesPerSecond,
        direction: Direction::BiggerBetter,
        values: vec![total_throughput_bps],
    });
    perf_results.push(FuchsiaPerfBenchmarkResult {
        label: format!("{}/max_memory_pressure_score", run_name),
        test_suite: "fuchsia.io_stress".to_string(),
        unit: Unit::Count,
        direction: Direction::SmallerBetter,
        values: vec![mem_score],
    });

    perf_results.sort_by(|a, b| a.label.cmp(&b.label));
    (perf_results, summary_lines)
}

pub const TIMESERIES_HEADER: &str =
    "run,t_ms,worker,write_mibs,read_mibs,max_op_ms,max_fsync_ms,mem_pressure";

const TIMESERIES_INTERVAL: Duration = Duration::from_millis(100);

pub fn compute_streaming_file_size(physmem_bytes: u64, free_bytes: u64) -> u64 {
    let target = physmem_bytes.saturating_mul(2);
    let max_safe = (free_bytes / 2) & !(PAGE_SIZE - 1);
    std::cmp::min(target, max_safe)
}

pub fn query_data_free_bytes() -> anyhow::Result<u64> {
    let dir = std::fs::File::open("/data").context("Failed to open /data")?;
    let channel = fdio::clone_channel(&dir).context("Failed to clone /data channel")?;
    let proxy = fio::DirectorySynchronousProxy::new(channel);
    let deadline = zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5));
    let (status, info) =
        proxy.query_filesystem(deadline).context("Failed to query /data filesystem")?;
    zx::Status::ok(status).context("query_filesystem returned error")?;
    let info = info.ok_or_else(|| anyhow::anyhow!("query_filesystem returned no info"))?;
    Ok(info.total_bytes.saturating_sub(info.used_bytes))
}

fn write_timeseries_sample(
    writer: &mut impl std::io::Write,
    run_label: &str,
    start_time: Instant,
    prev: Instant,
    now: Instant,
    live_workers: &[(String, Arc<LiveCounters>)],
    mem_level: crate::stress::MemoryLevel,
    skip_empty: bool,
) -> std::io::Result<()> {
    let dt = now.duration_since(prev).as_secs_f64();
    let t_ms = now.duration_since(start_time).as_millis() as u64;
    let mut wrote_any = false;
    for (name, counters) in live_workers {
        let window = counters.take_window();
        if skip_empty && window.is_empty() {
            continue;
        }
        let row = format_timeseries_row(run_label, t_ms, name, dt, &window, mem_level);
        writeln!(writer, "{}", row)?;
        wrote_any = true;
    }
    if wrote_any {
        writer.flush()?;
    }
    Ok(())
}

fn format_timeseries_row(
    run_name: &str,
    t_ms: u64,
    worker: &str,
    elapsed_secs: f64,
    window: &LiveWindow,
    mem_level: crate::stress::MemoryLevel,
) -> String {
    let write_mibs = if elapsed_secs > 0.0 {
        window.write_bytes as f64 / (MB as f64 * elapsed_secs)
    } else {
        0.0
    };
    let read_mibs = if elapsed_secs > 0.0 {
        window.read_bytes as f64 / (MB as f64 * elapsed_secs)
    } else {
        0.0
    };
    format!(
        "{},{},{},{:.2},{:.2},{:.3},{:.3},{:?}",
        run_name,
        t_ms,
        worker,
        write_mibs,
        read_mibs,
        window.max_op_ns as f64 / NS_PER_MS,
        window.max_fsync_ns as f64 / NS_PER_MS,
        mem_level
    )
}

fn open_timeseries_csv(path: &Path) -> anyhow::Result<std::fs::File> {
    let needs_header = std::fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open timeseries CSV at {}", path.display()))?;
    if needs_header {
        writeln!(file, "{}", TIMESERIES_HEADER)?;
    }
    Ok(file)
}

pub async fn run_workloads(
    run_name: &str,
    workloads: Vec<WorkloadSpec>,
    duration_secs: u64,
    mem_stats: Arc<MemoryPressureStats>,
    timeseries_csv: Option<&Path>,
) -> anyhow::Result<Vec<FuchsiaPerfBenchmarkResult>> {
    let stop_signal = Arc::new(AtomicBool::new(false));
    let _stop_guard = StopSignalGuard(stop_signal.clone());
    let mut created_file_paths = Vec::new();
    let mut csv_file = timeseries_csv.map(open_timeseries_csv).transpose()?;
    let collect_ts = csv_file.is_some();

    let mut planned = Vec::with_capacity(workloads.len());
    let mut persona_counters = std::collections::HashMap::new();
    for WorkloadSpec { persona, subcommand } in workloads {
        let entry = persona_counters.entry(persona).or_insert(0);
        *entry += 1;
        let display_name = format!("{}_{}", persona, entry);
        match &subcommand {
            WorkloadSubcommand::Transfer(_) => {
                created_file_paths.push(format!("/data/stress_target_{}_src", display_name));
                created_file_paths.push(format!("/data/stress_target_{}_dest", display_name));
            }
            WorkloadSubcommand::Random(_)
            | WorkloadSubcommand::Sequential(_)
            | WorkloadSubcommand::Burst(_) => {
                created_file_paths.push(format!("/data/stress_target_{}", display_name));
            }
        }
        planned.push((persona, display_name, subcommand));
    }

    let _file_guard = FileCleanupGuard { paths: created_file_paths };

    // Prefill cold-read files before starting the workload timer so setup time
    // does not consume the timed run or skew concurrent workers.
    for (_, display_name, subcommand) in &planned {
        if let WorkloadSubcommand::Random(args) = subcommand
            && args.prefill
        {
            let file_path = PathBuf::from(format!("/data/stress_target_{}", display_name));
            let size_bytes = args.file_size_bytes;
            let seed = args.seed;
            log::info!("Prefilling {} ({} MiB)...", file_path.display(), size_bytes / MB);
            fuchsia_async::unblock(move || prefill_file(&file_path, size_bytes, seed)).await?;
        }
    }

    let _timer_task = if duration_secs > 0 {
        let stop_signal_clone = stop_signal.clone();
        Some(fuchsia_async::Task::spawn(async move {
            fuchsia_async::Timer::new(Duration::from_secs(duration_secs)).await;
            log::info!("Configured global duration reached, signalling stop to all threads.");
            stop_signal_clone.store(true, Ordering::Relaxed);
        }))
    } else {
        None
    };

    let mut thread_handles = Vec::new();
    let mut live_workers: Vec<(String, Arc<LiveCounters>)> = Vec::new();

    for (persona, display_name, sub_clone) in planned {
        let stop_signal = stop_signal.clone();
        let live = if collect_ts {
            let counters = Arc::new(LiveCounters::default());
            live_workers.push((display_name.clone(), counters.clone()));
            Some(counters)
        } else {
            None
        };

        let handle = match &sub_clone {
            WorkloadSubcommand::Transfer(args) => {
                let src_path_str = format!("/data/stress_target_{}_src", display_name);
                let dest_path_str = format!("/data/stress_target_{}_dest", display_name);

                let args_clone = args.clone();
                thread::Builder::new()
                    .name(display_name.clone())
                    .spawn(move || -> anyhow::Result<Metrics> {
                        let mut metrics = Metrics::with_live(live);
                        let op_size = get_effective_op_size(args_clone.op_size_bytes);
                        let (_src_proxy, src_vmo) = setup_backing_vmo(
                            Path::new(&src_path_str),
                            args_clone.file_size_bytes,
                        )?;
                        let (dest_proxy, dest_vmo) = setup_backing_vmo(
                            Path::new(&dest_path_str),
                            args_clone.file_size_bytes,
                        )?;

                        run_transfer(
                            src_vmo,
                            dest_vmo,
                            &dest_proxy,
                            op_size as usize,
                            args_clone.file_size_bytes,
                            args_clone.xor_transform,
                            args_clone.rate_mibs,
                            args_clone.fsync_every_n_ops,
                            stop_signal,
                            &mut metrics,
                        )?;
                        Ok(metrics)
                    })
                    .context("Failed to spawn thread")?
            }
            WorkloadSubcommand::Random(args) => {
                let file_path_str = format!("/data/stress_target_{}", display_name);

                let args_clone = args.clone();
                thread::Builder::new()
                    .name(display_name.clone())
                    .spawn(move || -> anyhow::Result<Metrics> {
                        let mut metrics = Metrics::with_live(live);
                        let file_path = Path::new(&file_path_str);
                        let op_size = get_effective_op_size(args_clone.op_size_bytes);
                        let (file_proxy, zx_vmo) = if args_clone.prefill {
                            open_existing_backing_vmo(file_path, args_clone.read_percentage == 100)?
                        } else {
                            setup_backing_vmo(file_path, args_clone.file_size_bytes)?
                        };
                        run_random(
                            zx_vmo,
                            &file_proxy,
                            op_size as usize,
                            args_clone.file_size_bytes,
                            args_clone.read_percentage,
                            args_clone.fsync_every_n_ops,
                            args_clone.rate_mibs,
                            args_clone.seed,
                            args_clone.unique_stride_bytes,
                            stop_signal,
                            &mut metrics,
                        )?;
                        Ok(metrics)
                    })
                    .context("Failed to spawn thread")?
            }
            WorkloadSubcommand::Sequential(args) => {
                let file_path_str = format!("/data/stress_target_{}", display_name);

                let args_clone = args.clone();
                thread::Builder::new()
                    .name(display_name.clone())
                    .spawn(move || -> anyhow::Result<Metrics> {
                        let mut metrics = Metrics::with_live(live);
                        let file_path = Path::new(&file_path_str);
                        let op_size = get_effective_op_size(args_clone.op_size_bytes);
                        let (file_proxy, zx_vmo) =
                            setup_backing_vmo(file_path, args_clone.file_size_bytes)?;
                        run_sequential(
                            zx_vmo,
                            &file_proxy,
                            op_size as usize,
                            args_clone.file_size_bytes,
                            args_clone.rate_mibs,
                            args_clone.fsync_every_n_ops,
                            args_clone.read,
                            stop_signal,
                            &mut metrics,
                        )?;
                        Ok(metrics)
                    })
                    .context("Failed to spawn thread")?
            }
            WorkloadSubcommand::Burst(args) => {
                let file_path_str = format!("/data/stress_target_{}", display_name);

                let args_clone = args.clone();
                thread::Builder::new()
                    .name(display_name.clone())
                    .spawn(move || -> anyhow::Result<Metrics> {
                        let mut metrics = Metrics::with_live(live);
                        let file_path = Path::new(&file_path_str);
                        let op_size = get_effective_op_size(args_clone.op_size_bytes);
                        let (file_proxy, zx_vmo) =
                            setup_backing_vmo(file_path, BURST_IO_PREALLOC_SIZE)?;
                        run_burst(
                            zx_vmo,
                            &file_proxy,
                            op_size as usize,
                            args_clone.burst_ops_count as usize,
                            args_clone.sleep_between_bursts_ms,
                            args_clone.periodic_fsync_ms,
                            args_clone.read,
                            args_clone.rate_mibs,
                            stop_signal,
                            &mut metrics,
                        )?;
                        Ok(metrics)
                    })
                    .context("Failed to spawn thread")?
            }
        };

        thread_handles.push((persona, handle));
    }

    let start_time = Instant::now();
    let (ts_stop_tx, ts_thread) = if let Some(csv_file) = csv_file.take() {
        let mut csv_writer = BufWriter::new(csv_file);
        let (tx, rx) = mpsc::channel::<()>();
        let mem_stats_clone = mem_stats.clone();
        let run_label = run_name.to_string();
        let handle = thread::Builder::new()
            .name("timeseries_sampler".to_string())
            .spawn(move || {
                let mut prev = start_time;
                loop {
                    match rx.recv_timeout(TIMESERIES_INTERVAL) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let now = Instant::now();
                            if let Err(e) = write_timeseries_sample(
                                &mut csv_writer,
                                &run_label,
                                start_time,
                                prev,
                                now,
                                &live_workers,
                                mem_stats_clone.current_level(),
                                false,
                            ) {
                                log::warn!("Failed writing timeseries sample: {:?}", e);
                                return;
                            }
                            prev = now;
                        }
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                            let now = Instant::now();
                            if let Err(e) = write_timeseries_sample(
                                &mut csv_writer,
                                &run_label,
                                start_time,
                                prev,
                                now,
                                &live_workers,
                                mem_stats_clone.current_level(),
                                true,
                            ) {
                                log::warn!("Failed writing final timeseries sample: {:?}", e);
                            }
                            return;
                        }
                    }
                }
            })
            .context("Failed to spawn timeseries sampler thread")?;
        (Some(tx), Some(handle))
    } else {
        (None, None)
    };

    let mut results: Vec<(&'static str, Metrics)> = Vec::new();
    let mut first_error = None;

    for (persona, handle) in thread_handles {
        let join_result = fuchsia_async::unblock(move || handle.join()).await;
        match join_result {
            Ok(Ok(metrics)) => results.push((persona, metrics)),
            Ok(Err(e)) => {
                stop_signal.store(true, Ordering::Relaxed);
                if first_error.is_none() {
                    first_error = Some(e.context(format!("Workload '{}' returned error", persona)));
                }
            }
            Err(_) => {
                stop_signal.store(true, Ordering::Relaxed);
                if first_error.is_none() {
                    first_error = Some(anyhow::anyhow!("Workload '{}' panicked", persona));
                }
            }
        }
    }
    if let Some(tx) = ts_stop_tx {
        let _ = tx.send(());
    }
    if let Some(handle) = ts_thread {
        let _ = fuchsia_async::unblock(move || handle.join()).await;
    }
    if let Some(err) = first_error {
        return Err(err);
    }

    let elapsed_secs = start_time.elapsed().as_secs_f64();

    let mut persona_map: std::collections::BTreeMap<&'static str, Metrics> =
        std::collections::BTreeMap::new();
    for (persona, m) in results {
        let entry = persona_map.entry(persona).or_default();
        entry.merge(&m);
    }

    let (perf_results, summary_lines) =
        summarize_run(run_name, &persona_map, elapsed_secs, mem_stats.max_level());
    for line in summary_lines {
        println!("{}", line);
    }

    Ok(perf_results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stress::MemoryLevel;

    #[test]
    fn test_compute_streaming_file_size() {
        const GIB: u64 = 1024 * MB;
        // Normal large device: 2x RAM when disk has ample room.
        assert_eq!(compute_streaming_file_size(12 * GIB, 100 * GIB), 24 * GIB);
        // Disk-constrained device: clamped to half of free space, page-aligned.
        assert_eq!(compute_streaming_file_size(12 * GIB, 10 * GIB + 123), 5 * GIB);
        // Tiny disk: still returns half of free space.
        assert_eq!(compute_streaming_file_size(4 * GIB, 32 * MB), 16 * MB);
        // Zero free space.
        assert_eq!(compute_streaming_file_size(4 * GIB, 0), 0);
    }

    #[test]
    fn test_live_counters_and_csv_formatting() {
        let live = Arc::new(LiveCounters::default());
        let mut metrics = Metrics::with_live(Some(live.clone()));
        metrics.record_write(4 * MB, 2_500_000);
        metrics.record_write(4 * MB, 12_000_000);
        metrics.record_read(2 * MB, 500_000);
        metrics.record_fsync(8_000_000);

        let window = live.take_window();
        assert_eq!(
            window,
            LiveWindow {
                read_bytes: 2 * MB,
                write_bytes: 8 * MB,
                max_op_ns: 12_000_000,
                max_fsync_ns: 8_000_000,
            }
        );
        // Second drain resets counters to zero.
        assert_eq!(live.take_window(), LiveWindow::default());

        let row = format_timeseries_row(
            "streaming_max",
            1000,
            "Download_1",
            1.0,
            &window,
            MemoryLevel::Normal,
        );
        assert_eq!(row, "streaming_max,1000,Download_1,8.00,2.00,12.000,8.000,Normal");

        let row_100ms = format_timeseries_row(
            "streaming_max",
            100,
            "Download_1",
            0.1,
            &window,
            MemoryLevel::Normal,
        );
        assert_eq!(row_100ms, "streaming_max,100,Download_1,80.00,20.00,12.000,8.000,Normal");
    }

    #[test]
    fn test_write_timeseries_sample_skip_empty() {
        let active = Arc::new(LiveCounters::default());
        let idle = Arc::new(LiveCounters::default());
        let mut metrics = Metrics::with_live(Some(active.clone()));
        metrics.record_fsync(15_000_000);

        let workers = vec![("Download_1".to_string(), active), ("Database_1".to_string(), idle)];
        let start = Instant::now();
        let now = start + Duration::from_millis(500);
        let mut out = Vec::new();
        write_timeseries_sample(
            &mut out,
            "streaming_max",
            start,
            start,
            now,
            &workers,
            MemoryLevel::Warning,
            true,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "streaming_max,500,Download_1,0.00,0.00,0.000,15.000,Warning\n"
        );

        // Second drain with skip_empty emits nothing.
        let mut out2 = Vec::new();
        write_timeseries_sample(
            &mut out2,
            "streaming_max",
            start,
            now,
            now + Duration::from_millis(100),
            &workers,
            MemoryLevel::Warning,
            true,
        )
        .unwrap();
        assert!(out2.is_empty());
    }

    #[test]
    fn test_disjoint_chunk_offsets_cover_all_chunks_without_overlap() {
        const FILE_SIZE: u64 = 16 * 131_072;
        const STRIDE: u64 = 131_072;
        const OP_SIZE: u64 = PAGE_SIZE;
        let mut rng = rand::rngs::StdRng::seed_from_u64(3);
        let mut selector = DisjointChunkOffsets::new(FILE_SIZE, OP_SIZE, STRIDE, &mut rng).unwrap();

        let mut seen_chunks = std::collections::HashSet::new();
        for _ in 0..16 {
            let offset = selector.next_offset(&mut rng);
            assert_eq!(offset % PAGE_SIZE, 0);
            assert!(offset + OP_SIZE <= FILE_SIZE);
            assert!(seen_chunks.insert(offset / STRIDE), "duplicate chunk in first pass");
        }
        assert_eq!(seen_chunks.len(), 16);

        // Second pass reshuffles and again visits every chunk once.
        let mut second_pass = std::collections::HashSet::new();
        for _ in 0..16 {
            let offset = selector.next_offset(&mut rng);
            assert!(second_pass.insert(offset / STRIDE), "duplicate chunk in second pass");
        }
        assert_eq!(second_pass.len(), 16);

        // Invalid dimensions are rejected.
        assert!(DisjointChunkOffsets::new(FILE_SIZE, 8192, 4096, &mut rng).is_err());
        assert!(DisjointChunkOffsets::new(65_536, 4096, 131_072, &mut rng).is_err());
    }

    #[test]
    fn test_summarize_run_emits_p50_for_sync_runs_and_preserves_ci_tracks() {
        let mut reader = Metrics::default();
        for ns in [100_000, 200_000, 500_000, 900_000, 1_500_000] {
            reader.record_read(PAGE_SIZE, ns);
        }
        let mut writer = Metrics::default();
        for ns in [50_000, 60_000, 70_000, 80_000, 90_000] {
            writer.record_write(PAGE_SIZE, ns);
        }
        for ns in [400_000, 600_000, 800_000, 1_000_000, 2_000_000] {
            writer.record_fsync(ns);
        }

        let mut persona_map = std::collections::BTreeMap::new();
        persona_map.insert("ColdReader", reader);
        persona_map.insert("SyncWriter", writer);

        let (perf, lines) = summarize_run("sync_cold_read", &persona_map, 1.0, MemoryLevel::Normal);
        let labels: std::collections::HashMap<&str, f64> =
            perf.iter().map(|r| (r.label.as_str(), r.values[0])).collect();
        assert_eq!(labels.get("sync_cold_read/ColdReader/p50_op_latency"), Some(&500_000.0));
        assert_eq!(labels.get("sync_cold_read/ColdReader/p95_op_latency"), Some(&1_500_000.0));
        assert_eq!(labels.get("sync_cold_read/ColdReader/p99_op_latency"), Some(&1_500_000.0));
        assert!(labels.contains_key("sync_cold_read/ColdReader/throughput"));
        assert!(!labels.contains_key("sync_cold_read/ColdReader/p50_fsync_latency"));
        assert_eq!(labels.get("sync_cold_read/SyncWriter/p50_fsync_latency"), Some(&800_000.0));
        assert_eq!(labels.get("sync_cold_read/SyncWriter/p95_fsync_latency"), Some(&2_000_000.0));
        assert_eq!(labels.get("sync_cold_read/SyncWriter/p99_fsync_latency"), Some(&2_000_000.0));

        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("sync_cold_read/ColdReader:"));
        assert!(lines[0].contains("p50_op=0.500 ms"));
        assert!(!lines[0].contains("p50_fsync="));
        assert!(lines[1].contains("sync_cold_read/SyncWriter:"));
        assert!(lines[1].contains("p50_fsync=0.800 ms"));
        assert!(lines[1].contains("p95_fsync=2.000 ms"));
        assert!(lines[1].contains("p99_fsync=2.000 ms"));

        // fsync_* runs also emit p50 op and fsync metrics.
        let (fsync_perf, _) = summarize_run("fsync_burst", &persona_map, 1.0, MemoryLevel::Normal);
        assert!(fsync_perf.iter().any(|r| r.label == "fsync_burst/ColdReader/p50_op_latency"));
        assert!(fsync_perf.iter().any(|r| r.label == "fsync_burst/SyncWriter/p50_fsync_latency"));

        // Track 1-3 and streaming runs must not emit p50 metrics so CI expectations stay unchanged.
        let (ci_perf, _) = summarize_run("fairness_light", &persona_map, 1.0, MemoryLevel::Normal);
        assert!(!ci_perf.iter().any(|r| r.label.contains("p50_")));
        let (stream_perf, _) =
            summarize_run("streaming_paced", &persona_map, 1.0, MemoryLevel::Normal);
        assert!(!stream_perf.iter().any(|r| r.label.contains("p50_")));
        assert!(
            stream_perf.iter().any(|r| r.label == "streaming_paced/SyncWriter/max_write_latency")
        );
    }

    #[test]
    fn test_prefill_pattern_and_tmp_path() {
        let size = 4 * PAGE_SIZE;
        let mut data = Vec::new();
        write_prefill_pattern(&mut data, size, 3).unwrap();
        assert_eq!(data.len(), size as usize);
        for page_idx in 0..4u64 {
            let start = (page_idx * PAGE_SIZE) as usize;
            let page = &data[start..start + PAGE_SIZE as usize];
            assert_eq!(&page[..8], &(page_idx * PAGE_SIZE).to_le_bytes());
            assert!(page[8..].iter().any(|&b| b != 0), "page body should be non-zero");
        }

        // Seed colliding with PREFILL_SEED_MIX must still produce non-zero data.
        let mut mixed_zero = Vec::new();
        write_prefill_pattern(&mut mixed_zero, PAGE_SIZE, PREFILL_SEED_MIX).unwrap();
        assert!(mixed_zero[8..].iter().any(|&b| b != 0));

        assert_eq!(
            prefill_tmp_path(Path::new("/data/stress_target_ColdReader_1")),
            PathBuf::from("/data/stress_target_ColdReader_1.prefill_tmp")
        );
        assert_eq!(
            prefill_tmp_path(Path::new("/data/file.with.dots")),
            PathBuf::from("/data/file.with.dots.prefill_tmp")
        );
    }
}
