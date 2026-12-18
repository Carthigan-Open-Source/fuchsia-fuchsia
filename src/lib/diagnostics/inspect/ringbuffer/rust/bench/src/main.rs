// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Microbenchmarks for `inspect_ringbuffer`.
//!
//! TODO(https://fxbug.dev/598231354): Add benchmarks for `RingBuffer::append` (including eviction
//! and wrap-around paths) and `RingBufferReader::iter` (contiguous, wrapped, and mixed record
//! sizes) once those implementations land.

#![forbid(unsafe_code)]

use fuchsia_criterion::FuchsiaCriterion;
use fuchsia_criterion::criterion::{self, Criterion};
use inspect_ringbuffer::__bench::{CircularSlice, decode_varint, encode_varint};
use inspect_ringbuffer::MAX_RECORD_SIZE;
use std::hint::black_box;
use std::mem;
use std::time::Duration;

/// Number of varint operations executed per Criterion iteration so single-call latency (~1-3 ns)
/// is not dominated by timer and harness overhead.
const BATCH_SIZE: usize = 1024;

/// Circular buffer size used for the mixed-width decode benchmark (comfortably holds all
/// `BATCH_SIZE` encoded values without overwriting while wrapping across the end boundary).
const MIXED_BUFFER_CAPACITY: usize = 2048;

/// Small fixed buffer size used for single-width wrapped decode benchmarks.
const WRAPPED_BUFFER_CAPACITY: usize = 16;

/// Builds a deterministic batch of `BATCH_SIZE` record lengths biased toward small records
/// (~75% 1-byte, ~20% 2-byte, ~4% 3-byte, ~1% 4-byte) to exercise branch prediction across widths.
///
/// Uses a seeded xorshift32 PRNG rather than a random crate so inputs stay identical across runs
/// without extra dependencies. Each LEB128 byte carries 7 payload bits (1 bit is reserved for the
/// continuation flag), so canonical widths break at powers of `2^7` (`128`, `16_384`, `2_097_152`,
/// and `MAX_RECORD_SIZE + 1 = 2^28`). Minor modulo bias and correlation from reusing `state` for
/// both bucket selection and value picking are acceptable here because we only need varied,
/// repeatable values within each width bucket.
fn make_mixed_values() -> Vec<u32> {
    let max_record_size = MAX_RECORD_SIZE as u32;
    // Arbitrary non-zero seed; xorshift32 stays stuck at 0 if seeded with 0.
    let mut state: u32 = 0x1234_5678;
    let mut values = Vec::with_capacity(BATCH_SIZE);
    for _ in 0..BATCH_SIZE {
        // Advance with Marsaglia's standard (13, 17, 5) xorshift32 step.
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;

        // Split 0..100 into cumulative buckets (75% / 20% / 4% / 1%) and map `state` into the
        // corresponding inclusive canonical LEB128 value range.
        let bucket = state % 100;
        let value = if bucket < 75 {
            // 1-byte varint: 0..=127 (low 7 bits, 0..=2^7 - 1).
            state & 0x7F
        } else if bucket < 95 {
            // 2-byte varint: 128..=16_383 (2^7..=2^14 - 1).
            128 + (state % (16_384 - 128))
        } else if bucket < 99 {
            // 3-byte varint: 16_384..=2_097_151 (2^14..=2^21 - 1).
            16_384 + (state % (2_097_152 - 16_384))
        } else {
            // 4-byte varint: 2_097_152..=MAX_RECORD_SIZE (2^21..=2^28 - 1); `+ 1` includes the
            // upper bound.
            2_097_152 + (state % (max_record_size - 2_097_152 + 1))
        };
        values.push(value);
    }
    values
}

fn bench_encode_batch(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    name: &str,
    inputs: Vec<u32>,
) {
    let _ = group.bench_function(name, move |b| {
        b.iter(|| {
            let mut checksum = 0usize;
            for &value in black_box(inputs.as_slice()) {
                let (encoded, length) = encode_varint(value).expect("within MAX_RECORD_SIZE");
                // Fold all 4 bytes so LTO cannot dead-store-eliminate `encoded[1..]` on multi-byte
                // encodings.
                checksum = checksum
                    .wrapping_add(length)
                    .wrapping_add(u32::from_le_bytes(encoded) as usize);
            }
            black_box(checksum)
        });
    });
}

fn bench_decode_batch(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    name: &str,
    buffer: Vec<u8>,
    entries: Vec<(u32, u32)>,
) {
    let _ = group.bench_function(name, move |b| {
        let slice = CircularSlice::new(&buffer).expect("non-empty buffer");
        b.iter(|| {
            let mut checksum = 0u32;
            for &(offset, max_bytes) in black_box(entries.as_slice()) {
                let (value, length) =
                    decode_varint(slice, offset, max_bytes).expect("valid varint");
                checksum = checksum.wrapping_add(value).wrapping_add(length);
            }
            black_box(checksum)
        });
    });
}

fn bench_varint_encode(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    let max_record_size = MAX_RECORD_SIZE as u32;
    bench_encode_batch(group, "Varint/Encode/1Byte", vec![42; BATCH_SIZE]);
    bench_encode_batch(group, "Varint/Encode/2Byte", vec![300; BATCH_SIZE]);
    bench_encode_batch(group, "Varint/Encode/3Byte", vec![16_384; BATCH_SIZE]);
    bench_encode_batch(group, "Varint/Encode/4Byte", vec![max_record_size; BATCH_SIZE]);
    bench_encode_batch(group, "Varint/Encode/Mixed", make_mixed_values());
}

fn bench_varint_decode(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    let max_record_size = MAX_RECORD_SIZE as u32;

    // Contiguous decoding: pack `BATCH_SIZE` encoded values sequentially inside one buffer.
    for (label, value, expected_length) in [
        ("Varint/Decode/Contiguous/1Byte", 42u32, 1usize),
        ("Varint/Decode/Contiguous/2Byte", 300, 2),
        ("Varint/Decode/Contiguous/3Byte", 16_384, 3),
        ("Varint/Decode/Contiguous/4Byte", max_record_size, 4),
    ] {
        let (encoded, length) = encode_varint(value).expect("within MAX_RECORD_SIZE");
        assert_eq!(length, expected_length);
        let mut buffer = Vec::with_capacity(BATCH_SIZE * length);
        let mut entries = Vec::with_capacity(BATCH_SIZE);
        for index in 0..BATCH_SIZE {
            let offset = (index * length) as u32;
            buffer.extend_from_slice(&encoded[..length]);
            entries.push((offset, length as u32));
        }
        bench_decode_batch(group, label, buffer, entries);
    }

    // Wrapped decoding: place each multi-byte varint straddling the end of a circular buffer so
    // every decode call exercises wrap-around handling.
    for (label, value, start_from_end) in [
        ("Varint/Decode/Wrapped/2Byte", 300u32, 1usize),
        ("Varint/Decode/Wrapped/3Byte", 16_384, 2),
        ("Varint/Decode/Wrapped/4Byte", max_record_size, 2),
    ] {
        let (encoded, length) = encode_varint(value).expect("within MAX_RECORD_SIZE");
        let start = WRAPPED_BUFFER_CAPACITY - start_from_end;
        let mut buffer = vec![0xAAu8; WRAPPED_BUFFER_CAPACITY];
        for (i, &byte) in encoded[..length].iter().enumerate() {
            buffer[(start + i) % WRAPPED_BUFFER_CAPACITY] = byte;
        }
        let entries = vec![(start as u32, length as u32); BATCH_SIZE];
        bench_decode_batch(group, label, buffer, entries);
    }

    // Mixed-width decoding across a circular buffer starting near the end so the stream wraps.
    let mixed_values = make_mixed_values();
    let mut mixed_buffer = vec![0u8; MIXED_BUFFER_CAPACITY];
    let mut mixed_entries = Vec::with_capacity(BATCH_SIZE);
    let mut cursor = MIXED_BUFFER_CAPACITY - 2;
    let mut total_written = 0usize;
    for value in mixed_values {
        let (encoded, length) = encode_varint(value).expect("within MAX_RECORD_SIZE");
        mixed_entries.push((cursor as u32, length as u32));
        for &byte in &encoded[..length] {
            mixed_buffer[cursor] = byte;
            cursor = (cursor + 1) % MIXED_BUFFER_CAPACITY;
        }
        total_written += length;
    }
    assert!(total_written <= MIXED_BUFFER_CAPACITY, "mixed stream overflowed benchmark buffer");
    bench_decode_batch(group, "Varint/Decode/Mixed", mixed_buffer, mixed_entries);
}

fn main() {
    let mut c = FuchsiaCriterion::default();
    let internal_c: &mut Criterion = &mut c;
    *internal_c = mem::take(internal_c)
        .warm_up_time(Duration::from_millis(10))
        .measurement_time(Duration::from_millis(100))
        // Reduce sample size from Criterion's default of 100 so suggested warm-up and measurement
        // times are respected on infra bots.
        .sample_size(20);

    let mut group = c.benchmark_group("fuchsia.rust_inspect.ringbuffer_benchmarks");
    bench_varint_encode(&mut group);
    bench_varint_decode(&mut group);
    group.finish();
}
