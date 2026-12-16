// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Parallel background recompression of delivery blob chunks for `DeliveryBlobWriter`.

use anyhow::{Context as _, Error, anyhow};
use delivery_blob::compression::{
    ChunkedArchiveOptions, CompressionAlgorithm, Compressor, RAW_CHUNK_ALIGNMENT,
};
use fuchsia_sync::{Condvar, Mutex};
use futures::channel::oneshot;
use fxfs_trace::{TraceFutureExt, trace_future_args};
use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use zx::Status;

/// Maximum number of background threads spawned for parallel chunk recompression. Capped to bound
/// per-worker compressor memory and avoid spilling onto lower-performance cores on heterogeneous
/// systems.
const MAX_COMPRESSION_WORKERS: usize = 4;

/// How long an idle compression worker thread waits for new work before exiting and releasing its
/// compressor state (`~256 KiB` for LZ4 HC) and stack.
const COMPRESSION_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded number of in-flight chunks per active writer, expressed as a multiple of pool workers,
/// to keep all workers saturated across `BytesReady` RPC boundaries and Fxfs disk flushes while
/// bounding memory usage.
const IN_FLIGHT_CHUNKS_PER_WORKER: usize = 3;

enum CompressedChunk {
    Compressed(Vec<u8>),
    Raw(Vec<u8>),
}

struct CompressJob {
    algorithm: CompressionAlgorithm,
    chunk_index: usize,
    uncompressed: Vec<u8>,
    reply: oneshot::Sender<Result<CompressedChunk, Error>>,
}

struct PoolState {
    queue: VecDeque<CompressJob>,
    active_workers: usize,
    idle_workers: usize,
}

/// Process-wide lazy thread pool for off-executor parallel blob chunk recompression.
struct CompressionPool {
    max_workers: usize,
    state: Mutex<PoolState>,
    cvar: Condvar,
}

static COMPRESSION_POOL: LazyLock<CompressionPool> = LazyLock::new(|| {
    let max_workers =
        (zx::system_get_num_cpus() as usize).saturating_sub(1).clamp(1, MAX_COMPRESSION_WORKERS);
    CompressionPool {
        max_workers,
        state: Mutex::new(PoolState { queue: VecDeque::new(), active_workers: 0, idle_workers: 0 }),
        cvar: Condvar::new(),
    }
});

fn compress_chunk(
    algorithm: CompressionAlgorithm,
    compressor: &mut Compressor,
    uncompressed: Vec<u8>,
    chunk_index: usize,
) -> Result<CompressedChunk, Error> {
    fxfs_trace::duration!("BlobWriter::recompress", "len" => uncompressed.len());
    let mut compressed = Vec::new();
    let written = compressor
        .compress_into(&uncompressed, &mut compressed, chunk_index)
        .context("Failed to compress chunk")?;
    debug_assert_eq!(written, compressed.len());
    if algorithm == CompressionAlgorithm::Lz4 && written >= uncompressed.len() {
        Ok(CompressedChunk::Raw(uncompressed))
    } else {
        Ok(CompressedChunk::Compressed(compressed))
    }
}

impl CompressionPool {
    fn max_in_flight(&self) -> usize {
        self.max_workers * IN_FLIGHT_CHUNKS_PER_WORKER
    }

    fn submit(&'static self, job: CompressJob) {
        enum Action {
            Spawn,
            Notify,
            None,
        }
        let action = {
            let mut state = self.state.lock();
            state.queue.push_back(job);
            if state.queue.len() > state.idle_workers && state.active_workers < self.max_workers {
                state.active_workers += 1;
                Action::Spawn
            } else if state.idle_workers > 0 {
                Action::Notify
            } else {
                Action::None
            }
        };
        match action {
            Action::Spawn => {
                if let Err(error) = std::thread::Builder::new()
                    .name("fxfs-blob-compress".to_string())
                    .spawn(move || self.worker_loop())
                {
                    log::error!(error:?; "Failed to spawn blob compression worker thread");
                    let mut state = self.state.lock();
                    state.active_workers -= 1;
                    if state.active_workers == 0 {
                        let orphaned: Vec<CompressJob> = state.queue.drain(..).collect();
                        drop(state);
                        for job in orphaned {
                            let _ = job.reply.send(Err(anyhow!(
                                "Failed to spawn blob compression worker: {error}"
                            )));
                        }
                    }
                }
            }
            Action::Notify => self.cvar.notify_one(),
            Action::None => {}
        }
    }

    fn worker_loop(&'static self) {
        let mut cached_compressor: Option<(CompressionAlgorithm, Compressor)> = None;
        loop {
            let job = {
                let mut state = self.state.lock();
                let mut deadline = None;
                loop {
                    if let Some(job) = state.queue.pop_front() {
                        break Some(job);
                    }
                    let now = Instant::now();
                    let deadline = *deadline.get_or_insert(now + COMPRESSION_WORKER_IDLE_TIMEOUT);
                    let remaining = deadline.saturating_duration_since(now);
                    if remaining.is_zero() {
                        state.active_workers -= 1;
                        break None;
                    }
                    state.idle_workers += 1;
                    let _ = self.cvar.wait_for(&mut state, remaining);
                    state.idle_workers -= 1;
                }
            };
            let Some(job) = job else {
                return;
            };
            if job.reply.is_canceled() {
                continue;
            }
            let compressor = match &mut cached_compressor {
                Some((algo, comp)) if *algo == job.algorithm => comp,
                slot => {
                    let comp = ChunkedArchiveOptions::V3 { compression_algorithm: job.algorithm }
                        .compressor();
                    &mut slot.insert((job.algorithm, comp)).1
                }
            };
            let result =
                compress_chunk(job.algorithm, compressor, job.uncompressed, job.chunk_index);
            let _ = job.reply.send(result);
        }
    }
}

/// Manages state for re-compressing a blob into a different compressed format in parallel across
/// background compression workers while preserving strict on-disk chunk ordering.
pub struct Recompressor {
    /// Algorithm used to compress chunks.
    compression_algorithm: CompressionAlgorithm,
    /// Buffer holding uncompressed bytes waiting to form a full V3 chunk.
    uncompressed_buffer: Vec<u8>,
    /// Total uncompressed size of the blob.
    pub uncompressed_size: u64,
    /// Index of the next chunk to submit to the compression pool.
    next_chunk_index: usize,
    /// Ordered queue of in-flight compressed chunk results.
    in_flight: VecDeque<oneshot::Receiver<Result<CompressedChunk, Error>>>,
    /// Where each chunk's predecessor ends (before any padding) for the metadata. See
    /// `BlobFormat::ChunkedLz4WithRawChunks`.
    pub compressed_offsets: Vec<u64>,
    /// Current compressed offset on disk (sum of lengths of all compressed chunks and padding).
    compressed_data_size: u64,
}

impl Recompressor {
    pub fn new(
        compression_algorithm: CompressionAlgorithm,
        decompressed_size: usize,
    ) -> Result<Self, Error> {
        let uncompressed_buffer = Vec::with_capacity(ChunkedArchiveOptions::V3_CHUNK_SIZE);
        let num_chunks = decompressed_size.div_ceil(ChunkedArchiveOptions::V3_CHUNK_SIZE);
        let mut compressed_offsets = Vec::new();
        compressed_offsets
            .try_reserve(num_chunks)
            .context("Failed to reserve compressed offsets")?;
        Ok(Self {
            compression_algorithm,
            uncompressed_buffer,
            uncompressed_size: 0,
            next_chunk_index: 0,
            in_flight: VecDeque::with_capacity(COMPRESSION_POOL.max_in_flight()),
            compressed_offsets,
            compressed_data_size: 0,
        })
    }

    fn submit_chunk(&mut self, uncompressed: Vec<u8>) {
        let chunk_index = self.next_chunk_index;
        self.next_chunk_index += 1;
        let (tx, rx) = oneshot::channel();
        COMPRESSION_POOL.submit(CompressJob {
            algorithm: self.compression_algorithm,
            chunk_index,
            uncompressed,
            reply: tx,
        });
        self.in_flight.push_back(rx);
    }

    /// Returns true if there are chunks still pending in the compression pool.
    pub fn has_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    /// Pops the oldest chunk when already complete, or awaits it when `drain_all` is set or the
    /// in-flight window is full, appending it to `write_buffer`. Returns `Ok(true)` if a chunk was
    /// drained, or `Ok(false)` if no further chunk is ready or required to wait on.
    pub async fn drain_next(
        &mut self,
        write_buffer: &mut Vec<u8>,
        drain_all: bool,
    ) -> Result<bool, Error> {
        let Some(front) = self.in_flight.front_mut() else {
            return Ok(false);
        };
        let chunk = match front.try_recv() {
            Ok(Some(res)) => {
                self.in_flight.pop_front();
                res?
            }
            Ok(None) if !drain_all && self.in_flight.len() < COMPRESSION_POOL.max_in_flight() => {
                return Ok(false);
            }
            Ok(None) => {
                let rx = self.in_flight.pop_front().unwrap();
                rx.trace(trace_future_args!("BlobWriter::wait_recompress"))
                    .await
                    .context("Compression worker canceled")??
            }
            Err(oneshot::Canceled) => {
                self.in_flight.pop_front();
                return Err(anyhow!("Compression worker canceled"));
            }
        };
        self.append_compressed_chunk(chunk, write_buffer)?;
        Ok(true)
    }

    /// Appends a single ordered compressed (or raw-fallback) chunk to `write_buffer` and records
    /// its offset in `self.compressed_offsets`.
    fn append_compressed_chunk(
        &mut self,
        chunk: CompressedChunk,
        write_buffer: &mut Vec<u8>,
    ) -> Result<(), Error> {
        self.compressed_offsets.push(self.compressed_data_size);
        match chunk {
            CompressedChunk::Raw(uncompressed) => {
                // Store LZ4 chunks that don't compress raw, which requires alignment.
                let aligned = self
                    .compressed_data_size
                    .checked_next_multiple_of(RAW_CHUNK_ALIGNMENT as u64)
                    .ok_or(Status::OUT_OF_RANGE)?;
                let padding = (aligned - self.compressed_data_size) as usize;
                write_buffer.resize(write_buffer.len() + padding, 0);
                write_buffer.extend_from_slice(&uncompressed);
                self.compressed_data_size = aligned + uncompressed.len() as u64;
            }
            CompressedChunk::Compressed(compressed) => {
                write_buffer.extend_from_slice(&compressed);
                self.compressed_data_size += compressed.len() as u64;
            }
        }
        Ok(())
    }

    /// Buffers decompressed data into V3-sized chunks and submits full chunks for parallel
    /// compression.
    pub fn write(&mut self, mut slice: &[u8]) {
        self.uncompressed_size += slice.len() as u64;
        if !self.uncompressed_buffer.is_empty() {
            let needed = ChunkedArchiveOptions::V3_CHUNK_SIZE - self.uncompressed_buffer.len();
            if slice.len() < needed {
                self.uncompressed_buffer.extend_from_slice(slice);
                return;
            }
            self.uncompressed_buffer.extend_from_slice(&slice[..needed]);
            slice = &slice[needed..];
            let full_chunk = std::mem::replace(
                &mut self.uncompressed_buffer,
                Vec::with_capacity(ChunkedArchiveOptions::V3_CHUNK_SIZE),
            );
            self.submit_chunk(full_chunk);
        }
        while slice.len() >= ChunkedArchiveOptions::V3_CHUNK_SIZE {
            let (chunk_slice, rest) = slice.split_at(ChunkedArchiveOptions::V3_CHUNK_SIZE);
            slice = rest;
            self.submit_chunk(chunk_slice.to_vec());
        }
        if !slice.is_empty() {
            self.uncompressed_buffer.extend_from_slice(slice);
        }
    }

    /// Submits any remaining buffered trailing uncompressed bytes for compression.
    pub fn submit_trailing(&mut self) {
        if !self.uncompressed_buffer.is_empty() {
            let trailing = std::mem::take(&mut self.uncompressed_buffer);
            self.submit_chunk(trailing);
        }
    }
}
