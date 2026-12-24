// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Multi-threaded concurrency stress tests verifying that concurrent readers never observe torn
//! headers, torn payloads, cross-epoch splices, or backward progress while a writer continuously
//! appends and clears a [`RingBuffer`].

use crate::helpers::read_copied_payload_if_unlocked;
use fuchsia_inspect::Inspector;
use inspect_ringbuffer::{RING_BUFFER_HEADER_SIZE_BYTES, RingBuffer};
use inspect_ringbuffer_reader::RingBufferReader;
use std::borrow::Cow;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(target_os = "fuchsia")]
use crate::helpers::{
    SeqlockFreezePolicy, extract_seqlock_payload, read_frozen_payload_if_unlocked,
};
#[cfg(target_os = "fuchsia")]
use fuchsia_inspect::reader::snapshot::Snapshot;

/// Usable ring buffer payload capacity (bytes) for concurrency stress tests, sized small enough to
/// force frequent wrap-around and multi-record eviction across both 1- and 2-byte varint records.
const STRESS_CAPACITY: usize = 512;

/// Minimum number of records the stress writer always appends before checking stop conditions.
const MIN_STRESS_WRITES: u64 = 500;

/// Upper bound on total writes once every reader has completed at least one concurrent read.
const MAX_STRESS_WRITES: u64 = 10_000;

/// Target number of concurrent reads per reader thread before stopping early (below
/// `MAX_STRESS_WRITES`).
const MIN_CONCURRENT_READS: usize = 20;

/// Logical identity of a deterministic record written during concurrency stress tests.
///
/// Each encoded record stores its `epoch` and `seq` in a 16-byte little-endian prefix followed by
/// a deterministic variable-length byte pattern derived from `(epoch, seq, byte_index)`:
///
/// - `epoch` starts at `0` and increments each time the stress writer calls
///   [`RingBuffer::clear_and_zero`]. Readers assert that every record decoded in a single buffer
///   read shares the same `epoch`, catching any torn read that mixes pre-clear and post-clear data.
/// - `seq` is the 0-based monotonically increasing index of the record within its `epoch`, reset
///   to `0` after each clear. Because the ring buffer evicts strictly in FIFO order, the oldest
///   live record in any non-empty read must satisfy `seq == header.dropped_records()`, and every
///   following record in the read must increment `seq` by `1`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct StressRecord {
    epoch: u64,
    seq: u64,
}

impl StressRecord {
    /// Encodes this record into a deterministic variable-length byte payload so any torn read,
    /// out-of-order frame, or cross-epoch splice fails byte-for-byte verification.
    fn encode(self) -> Vec<u8> {
        // Cycle across 1-byte varint sizes and a 2-byte varint size (> 127 bytes) to exercise both
        // varint widths, single- and multi-record eviction, and circular wrap-around.
        let extra_len = match self.seq % 5 {
            0 => 0,
            1 => 7,
            2 => 31,
            3 => 63,
            _ => 120, // 16 + 120 = 136 bytes -> 2-byte varint
        };
        let mut record = Vec::with_capacity(16 + extra_len);
        record.extend_from_slice(&self.epoch.to_le_bytes());
        record.extend_from_slice(&self.seq.to_le_bytes());
        for index in 0..extra_len {
            // Mix `epoch`, `seq`, and `index` into each trailing byte (multiplying `epoch` by the
            // odd prime 31 so adjacent epochs do not repeat the same pattern at nearby `(seq,
            // index)` pairs), then mask to the low 8 bits (`& 0xFF`). Because every byte depends
            // on epoch, record sequence, and byte position, a torn read, shifted circular-wrap
            // copy, or cross-epoch splice fails byte-for-byte verification rather than matching a
            // uniform fill byte.
            let byte =
                (self.epoch.wrapping_mul(31).wrapping_add(self.seq).wrapping_add(index as u64)
                    & 0xFF) as u8;
            record.push(byte);
        }
        record
    }

    /// Decodes a stress record from `payload`, re-encodes it from its `(epoch, seq)` header, and
    /// asserts byte-for-byte equality to detect torn or corrupted payloads.
    fn decode_and_verify(payload: &[u8]) -> Self {
        assert!(payload.len() >= 16, "stress record too short: len={}", payload.len());
        let record = Self {
            epoch: u64::from_le_bytes(payload[0..8].try_into().unwrap()),
            seq: u64::from_le_bytes(payload[8..16].try_into().unwrap()),
        };
        let expected = record.encode();
        assert_eq!(payload, expected.as_slice(), "torn or corrupted payload for {record:?}");
        record
    }
}

/// High-water mark of writer progress observed by a stress reader (or reached by the writer when
/// it finishes).
///
/// The derived [`Ord`] implementation compares `epoch` first and `next_seq` second, matching
/// chronological write order across [`RingBuffer::clear_and_zero`] boundaries so readers can
/// assert monotonic forward progress with `curr_progress >= prev_progress`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StressProgress {
    /// Epoch of the latest observed records (incremented on each `clear_and_zero()`).
    epoch: u64,
    /// Exclusive upper bound (`last_seq + 1`, equal to `header.dropped_records() + live_records`)
    /// of records written in `epoch`.
    next_seq: u64,
}

/// Validates all ring buffer invariants on a concurrently read `"RB01"` buffer and returns the
/// reader's updated [`StressProgress`].
///
/// # Parameters
///
/// - `bytes`: raw `"RB01"` ring buffer bytes (with the 32-byte `"BLOB"` header already stripped).
/// - `expected_capacity`: expected [`RingBufferHeader::capacity`] in bytes.
/// - `prev_progress`: the [`StressProgress`] returned by this reader's previous non-empty read, or
///   `None` if the reader has not observed a non-empty buffer yet. Used to assert that concurrent
///   reads never move backward across `(epoch, next_seq)`.
///
/// # Invariants checked
///
/// - Header parses cleanly with `capacity == expected_capacity`, every live record decodes cleanly
///   and matches [`StressRecord::encode`], and at most one record allocates [`Cow::Owned`].
/// - If the buffer is empty (just initialized or cleared via `clear_and_zero()`), all header
///   counters/heads and payload bytes are zero.
/// - If non-empty, all live records share a single `epoch`, their sequence numbers are strictly
///   contiguous starting at `header.dropped_records()`, and the resulting [`StressProgress`] is
///   `>= prev_progress`.
///
/// # Returns
///
/// Returns `Some(curr_progress)` for a non-empty buffer, or passes `prev_progress` through
/// unchanged when the buffer is empty.
fn verify_stress_buffer(
    bytes: &[u8],
    expected_capacity: u32,
    prev_progress: Option<StressProgress>,
) -> Option<StressProgress> {
    let reader = RingBufferReader::new(bytes).expect("concurrent read must parse valid header");
    let header = reader.header();
    assert_eq!(header.capacity(), expected_capacity);

    let mut owned_count = 0usize;
    let mut decoded: Vec<StressRecord> = Vec::new();
    for item in &reader {
        let payload = item.expect("concurrent read must decode every live record cleanly");
        if matches!(payload, Cow::Owned(_)) {
            owned_count += 1;
        }
        decoded.push(StressRecord::decode_and_verify(&payload));
    }

    assert!(owned_count <= 1, "expected at most one Cow::Owned wrapped record, got {owned_count}");
    assert_eq!(decoded.len(), header.live_records() as usize);

    if decoded.is_empty() {
        assert_eq!(header.read_head(), 0);
        assert_eq!(header.write_head(), 0);
        assert_eq!(header.dropped_records(), 0);
        assert_eq!(header.write_head_wraparounds(), 0);
        assert!(
            bytes[RING_BUFFER_HEADER_SIZE_BYTES..].iter().all(|&byte| byte == 0),
            "empty buffer after init or clear_and_zero must have all-zero payload bytes"
        );
        return prev_progress;
    }

    let epoch = decoded[0].epoch;
    let expected_first_seq = u64::from(header.dropped_records());
    for (offset, &record) in decoded.iter().enumerate() {
        assert_eq!(
            record.epoch, epoch,
            "observed records from multiple epochs ({epoch} and {}) in one read",
            record.epoch
        );
        assert_eq!(
            record.seq,
            expected_first_seq + (offset as u64),
            "non-contiguous sequence or dropped_records mismatch: header={header:?}, decoded={decoded:?}"
        );
    }

    let curr_progress =
        StressProgress { epoch, next_seq: expected_first_seq + (decoded.len() as u64) };
    if let Some(prev) = prev_progress {
        assert!(
            curr_progress >= prev,
            "reader observed backward progress: prev={prev:?}, curr={curr_progress:?}"
        );
    }
    Some(curr_progress)
}

/// Sets an [`AtomicBool`] flag when dropped so scoped stress threads cannot deadlock if a peer
/// thread panics and unwinds.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Continuously reads via `read_once` until `writer_done` is set, verifying every consistent
/// buffer with [`verify_stress_buffer`] and incrementing `read_count` on each successful read,
/// then performs one settled final read after the writer stops.
///
/// Retries `read_once` if it returns `None` after `writer_done` (for example, when another reader
/// thread briefly holds the blob lock), sets `aborted` if this thread unwinds so the writer exits
/// promptly, and returns the [`StressProgress`] observed in the final settled read.
fn run_stress_reader(
    start_barrier: &Barrier,
    writer_done: &AtomicBool,
    aborted: &AtomicBool,
    read_count: &AtomicUsize,
    mut read_once: impl FnMut() -> Option<Vec<u8>>,
) -> Option<StressProgress> {
    start_barrier.wait();
    let abort_on_unwind = SetOnDrop(aborted);
    let mut progress = None;
    while !writer_done.load(Ordering::Acquire) {
        match read_once() {
            Some(bytes) => {
                progress = verify_stress_buffer(&bytes, STRESS_CAPACITY as u32, progress);
                read_count.fetch_add(1, Ordering::Relaxed);
            }
            None => std::thread::yield_now(),
        }
    }
    let final_bytes = loop {
        if aborted.load(Ordering::Acquire) {
            std::mem::forget(abort_on_unwind);
            return progress;
        }
        if let Some(bytes) = read_once() {
            break bytes;
        }
        std::thread::yield_now();
    };
    let final_progress = verify_stress_buffer(&final_bytes, STRESS_CAPACITY as u32, progress);
    std::mem::forget(abort_on_unwind);
    final_progress
}

/// Appends deterministic [`StressRecord`] payloads until [`MIN_STRESS_WRITES`] is reached, every
/// reader in `reader_counts` has completed at least one concurrent read, and either every reader
/// reaches [`MIN_CONCURRENT_READS`] or [`MAX_STRESS_WRITES`] is reached (or a reader sets
/// `aborted` while unwinding).
///
/// When `clear_every` is `Some(n)`, calls [`RingBuffer::clear_and_zero`], increments `epoch`, and
/// resets `seq` to `0` every `n` records. Signals `writer_done` on exit (including unwind) before
/// returning the final [`StressProgress`] written.
fn run_stress_writer(
    ring: &mut RingBuffer,
    start_barrier: &Barrier,
    writer_done: &AtomicBool,
    aborted: &AtomicBool,
    clear_every: Option<u64>,
    reader_counts: &[&AtomicUsize],
) -> StressProgress {
    start_barrier.wait();
    let _signal_done = SetOnDrop(writer_done);
    let mut total_writes = 0u64;
    let mut epoch = 0u64;
    let mut seq = 0u64;
    while !aborted.load(Ordering::Acquire)
        && (total_writes < MIN_STRESS_WRITES
            || reader_counts.iter().any(|count| count.load(Ordering::Relaxed) == 0)
            || (reader_counts
                .iter()
                .any(|count| count.load(Ordering::Relaxed) < MIN_CONCURRENT_READS)
                && total_writes < MAX_STRESS_WRITES))
    {
        if total_writes >= MIN_STRESS_WRITES
            && reader_counts.iter().any(|count| count.load(Ordering::Relaxed) == 0)
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        if clear_every == Some(seq) {
            ring.clear_and_zero().expect("clear_and_zero during stress test");
            epoch += 1;
            seq = 0;
        }
        let record = StressRecord { epoch, seq }.encode();
        ring.append(&record).expect("append stress record");
        seq += 1;
        total_writes += 1;
        if total_writes.is_multiple_of(16) {
            std::thread::yield_now();
        }
    }
    StressProgress { epoch, next_seq: seq }
}

/// Runs a two-thread stress test pairing [`run_stress_writer`] with one [`run_stress_reader`]
/// thread backed by `make_reader_state` and `read_once`.
///
/// Verifies that the reader's final settled [`StressProgress`] matches the writer's final state,
/// that at least one concurrent read completed while the writer was active, and (when `clear_every`
/// is `None`) that both wrap-around and eviction occurred.
fn run_single_reader_stress_test<S: Sync>(
    clear_every: Option<u64>,
    make_reader_state: impl FnOnce(&Inspector) -> S,
    mut read_once: impl FnMut(&Inspector, &S) -> Option<Vec<u8>> + Send,
) {
    let inspector = Inspector::default();
    let mut ring = RingBuffer::new(inspector.root(), "events", STRESS_CAPACITY).unwrap();
    let reader_state = make_reader_state(&inspector);
    let start_barrier = Barrier::new(2);
    let writer_done = AtomicBool::new(false);
    let aborted = AtomicBool::new(false);
    let concurrent_reads = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        let reader_handle = scope.spawn(|| {
            run_stress_reader(&start_barrier, &writer_done, &aborted, &concurrent_reads, || {
                read_once(&inspector, &reader_state)
            })
        });
        let final_state = run_stress_writer(
            &mut ring,
            &start_barrier,
            &writer_done,
            &aborted,
            clear_every,
            &[&concurrent_reads],
        );
        assert_eq!(reader_handle.join().expect("reader thread panicked"), Some(final_state));
    });

    if clear_every.is_none() {
        assert!(ring.write_head_wraparounds() > 0);
        assert!(ring.dropped_records() > 0);
    }
    assert!(concurrent_reads.load(Ordering::Relaxed) > 0);
}

#[fuchsia::test]
fn concurrent_writer_and_copied_blob_reader() {
    run_single_reader_stress_test(
        None,
        |_| (),
        |inspector, ()| read_copied_payload_if_unlocked(inspector, "events-0"),
    );
}

#[fuchsia::test]
fn concurrent_writer_with_clear_and_zero_and_copied_blob_reader() {
    run_single_reader_stress_test(
        Some(100),
        |_| (),
        |inspector, ()| read_copied_payload_if_unlocked(inspector, "events-0"),
    );
}

#[cfg(target_os = "fuchsia")]
#[fuchsia::test]
fn concurrent_writer_and_frozen_cow_vmo_reader() {
    run_single_reader_stress_test(
        None,
        |_| (),
        |inspector, ()| read_frozen_payload_if_unlocked(inspector, "events-0"),
    );
}

#[cfg(target_os = "fuchsia")]
#[fuchsia::test]
fn concurrent_writer_and_live_seqlock_vmo_reader() {
    run_single_reader_stress_test(
        None,
        |inspector| inspector.duplicate_blob_vmo("events-0").expect("duplicate live blob VMO"),
        |_, live_vmo| {
            extract_seqlock_payload(
                Snapshot::try_from_blob_vmo(live_vmo),
                SeqlockFreezePolicy::PanicOnFreeze,
            )
        },
    );
}

#[cfg(target_os = "fuchsia")]
#[fuchsia::test]
fn concurrent_writer_with_clear_and_zero_and_live_seqlock_vmo_reader() {
    run_single_reader_stress_test(
        Some(100),
        |inspector| inspector.duplicate_blob_vmo("events-0").expect("duplicate live blob VMO"),
        |_, live_vmo| {
            extract_seqlock_payload(
                Snapshot::try_from_blob_vmo(live_vmo),
                SeqlockFreezePolicy::PanicOnFreeze,
            )
        },
    );
}

#[cfg(target_os = "fuchsia")]
#[fuchsia::test]
fn concurrent_writer_with_simultaneous_frozen_seqlock_and_copied_readers() {
    let inspector = Inspector::default();
    let mut ring = RingBuffer::new(inspector.root(), "events", STRESS_CAPACITY).unwrap();
    let live_vmo = inspector.duplicate_blob_vmo("events-0").expect("duplicate live blob VMO");
    let start_barrier = Barrier::new(4);
    let writer_done = AtomicBool::new(false);
    let aborted = AtomicBool::new(false);
    let frozen_reads = AtomicUsize::new(0);
    let seqlock_reads = AtomicUsize::new(0);
    let copied_reads = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        let frozen_handle = scope.spawn(|| {
            run_stress_reader(&start_barrier, &writer_done, &aborted, &frozen_reads, || {
                read_frozen_payload_if_unlocked(&inspector, "events-0")
            })
        });
        let seqlock_handle = scope.spawn(|| {
            run_stress_reader(&start_barrier, &writer_done, &aborted, &seqlock_reads, || {
                extract_seqlock_payload(
                    Snapshot::try_from_blob_vmo(&live_vmo),
                    SeqlockFreezePolicy::RetryOnFreeze,
                )
            })
        });
        let copied_handle = scope.spawn(|| {
            run_stress_reader(&start_barrier, &writer_done, &aborted, &copied_reads, || {
                read_copied_payload_if_unlocked(&inspector, "events-0")
            })
        });

        let final_state = run_stress_writer(
            &mut ring,
            &start_barrier,
            &writer_done,
            &aborted,
            None,
            &[&frozen_reads, &seqlock_reads, &copied_reads],
        );
        assert_eq!(frozen_handle.join().expect("frozen reader panicked"), Some(final_state));
        assert_eq!(seqlock_handle.join().expect("seqlock reader panicked"), Some(final_state));
        assert_eq!(copied_handle.join().expect("copied reader panicked"), Some(final_state));
    });

    assert!(frozen_reads.load(Ordering::Relaxed) > 0);
    assert!(seqlock_reads.load(Ordering::Relaxed) > 0);
    assert!(copied_reads.load(Ordering::Relaxed) > 0);
}
