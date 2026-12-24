// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! End-to-end integration tests between [`RingBuffer`] and [`RingBufferReader`] through
//! `fuchsia_inspect`.

use crate::helpers::read_property_bytes;
use assert_matches::assert_matches;
use fuchsia_inspect::Inspector;
use inspect_ringbuffer::{RING_BUFFER_HEADER_SIZE_BYTES, RingBuffer};
use inspect_ringbuffer_reader::RingBufferReader;
use rand::{Rng as _, SeedableRng as _};
use rand_xorshift::XorShiftRng;
use std::borrow::Cow;
use std::collections::VecDeque;

#[fuchsia::test]
async fn round_trip_empty_buffer_via_inspector_read() {
    let inspector = Inspector::default();
    let ring = RingBuffer::new(inspector.root(), "events", 64).unwrap();

    let bytes = read_property_bytes(&inspector, &[], "events").await;
    let reader = RingBufferReader::new(&bytes).unwrap();
    assert_eq!(reader.header(), ring.header());
    assert_eq!(reader.used_bytes(), 0);
    assert_eq!(reader.iter().next(), None);
}

#[fuchsia::test]
async fn round_trip_contiguous_records_borrow_without_allocating() {
    let inspector = Inspector::default();
    let mut ring = RingBuffer::new(inspector.root(), "events", 256).unwrap();
    let large_record = vec![0x7Eu8; 130]; // 2-byte varint length prefix
    ring.append(b"").unwrap();
    ring.append(b"alpha").unwrap();
    ring.append(&large_record).unwrap();
    ring.append(b"omega").unwrap();

    let bytes = read_property_bytes(&inspector, &[], "events").await;
    let reader = RingBufferReader::new(&bytes).unwrap();
    assert_eq!(reader.header(), ring.header());

    let mut records = reader.iter();
    assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b""))));
    assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"alpha"))));
    let third = records.next().unwrap().unwrap();
    assert_matches!(third, Cow::Borrowed(_));
    assert_eq!(&*third, large_record.as_slice());
    assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"omega"))));
    assert_eq!(records.next(), None);
}

#[fuchsia::test]
async fn round_trip_wrapped_and_evicted_records_yield_single_owned() {
    let inspector = Inspector::default();
    let mut ring = RingBuffer::new(inspector.root(), "events", 24).unwrap();
    ring.append(b"0123456789").unwrap(); // 11 bytes -> 0..11
    ring.append(b"abcdefghij").unwrap(); // 11 bytes -> 11..22
    // 10 bytes framed: evicts first record, writes varint at 22, payload at 23..24 + 0..8 (wraps).
    ring.append(b"WRAPPED!!").unwrap();

    assert_eq!(ring.live_records(), 2);
    assert_eq!(ring.dropped_records(), 1);
    assert_eq!(ring.write_head_wraparounds(), 1);

    let bytes = read_property_bytes(&inspector, &[], "events").await;
    let reader = RingBufferReader::new(&bytes).unwrap();
    assert_eq!(reader.header(), ring.header());

    let mut records = reader.iter();
    assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b"abcdefghij"))));
    let wrapped = records.next().unwrap().unwrap();
    assert_matches!(wrapped, Cow::Owned(_));
    assert_eq!(&*wrapped, b"WRAPPED!!");
    assert_eq!(records.next(), None);
}

#[fuchsia::test]
async fn round_trip_zero_length_records_fill_and_evict() {
    let inspector = Inspector::default();
    let mut ring = RingBuffer::new(inspector.root(), "events", 4).unwrap();
    for _ in 0..6 {
        ring.append(b"").unwrap();
    }

    let bytes = read_property_bytes(&inspector, &[], "events").await;
    let reader = RingBufferReader::new(&bytes).unwrap();
    assert_eq!(reader.header().live_records(), 4);
    assert_eq!(reader.header().dropped_records(), 2);
    assert_eq!(reader.used_bytes(), 4);

    let mut records = reader.iter();
    for _ in 0..4 {
        assert_matches!(records.next(), Some(Ok(Cow::Borrowed(b""))));
    }
    assert_eq!(records.next(), None);
}

#[fuchsia::test]
async fn round_trip_clear_and_zero_then_reuse_via_inspector_read() {
    let inspector = Inspector::default();
    let mut ring = RingBuffer::new(inspector.root(), "events", 16).unwrap();
    ring.append(b"secret-1").unwrap();
    ring.append(b"secret-2").unwrap();
    ring.append(b"secret-3").unwrap(); // wraps and evicts

    ring.clear_and_zero().unwrap();
    let cleared_bytes = read_property_bytes(&inspector, &[], "events").await;
    let cleared_reader = RingBufferReader::new(&cleared_bytes).unwrap();
    assert_eq!(cleared_reader.header().live_records(), 0);
    assert_eq!(cleared_reader.header().dropped_records(), 0);
    assert_eq!(cleared_reader.header().write_head_wraparounds(), 0);
    assert_eq!(cleared_reader.iter().next(), None);
    assert_eq!(&cleared_bytes[RING_BUFFER_HEADER_SIZE_BYTES..], &[0u8; 16]);

    ring.append(b"fresh").unwrap();
    let reused_bytes = read_property_bytes(&inspector, &[], "events").await;
    let reused_reader = RingBufferReader::new(&reused_bytes).unwrap();
    assert_eq!(reused_reader.header(), ring.header());
    let records: Vec<Vec<u8>> =
        reused_reader.iter().map(|item| item.unwrap().into_owned()).collect();
    assert_eq!(records, vec![b"fresh".to_vec()]);
}

#[fuchsia::test]
async fn round_trip_from_blob_reused_property_cleared_and_written() {
    let inspector = Inspector::default();
    let mut ring = inspector.root().atomic_update(|locked_node| {
        let blob = locked_node.create_blob_property("reused", RING_BUFFER_HEADER_SIZE_BYTES + 20);
        blob.write_at(0, &[0x5Au8; RING_BUFFER_HEADER_SIZE_BYTES + 20]).unwrap();
        RingBuffer::from_blob(blob).unwrap()
    });

    ring.clear_and_zero().unwrap();
    ring.append(b"clean-1").unwrap();
    ring.append(b"clean-2").unwrap();

    let bytes = read_property_bytes(&inspector, &[], "reused").await;
    let reader = RingBufferReader::new(&bytes).unwrap();
    let records: Vec<Vec<u8>> = reader.iter().map(|item| item.unwrap().into_owned()).collect();
    assert_eq!(records, vec![b"clean-1".to_vec(), b"clean-2".to_vec()]);
    // Bytes beyond the written prefix were zeroed by `clear_and_zero()`.
    let written = reader.used_bytes() as usize;
    assert!(bytes[RING_BUFFER_HEADER_SIZE_BYTES + written..].iter().all(|&byte| byte == 0));
}

#[fuchsia::test]
async fn round_trip_multiple_ring_buffers_under_nested_nodes() {
    let inspector = Inspector::default();
    let power = inspector.root().create_child("power");
    let broker_node = power.create_child("broker");
    let sag_node = power.create_child("sag");

    let mut broker_ring = RingBuffer::new(&broker_node, "events", 48).unwrap();
    let mut sag_ring = RingBuffer::new(&sag_node, "events", 32).unwrap();

    broker_ring.append(b"lease-acquire").unwrap();
    broker_ring.append(b"lease-drop").unwrap();
    sag_ring.append(b"suspend").unwrap();
    sag_ring.append(b"resume").unwrap();

    let broker_bytes = read_property_bytes(&inspector, &["power", "broker"], "events").await;
    let sag_bytes = read_property_bytes(&inspector, &["power", "sag"], "events").await;

    let broker_records: Vec<Vec<u8>> = RingBufferReader::new(&broker_bytes)
        .unwrap()
        .iter()
        .map(|item| item.unwrap().into_owned())
        .collect();
    let sag_records: Vec<Vec<u8>> = RingBufferReader::new(&sag_bytes)
        .unwrap()
        .iter()
        .map(|item| item.unwrap().into_owned())
        .collect();

    assert_eq!(broker_records, vec![b"lease-acquire".to_vec(), b"lease-drop".to_vec()]);
    assert_eq!(sag_records, vec![b"suspend".to_vec(), b"resume".to_vec()]);
}

/// Differential test comparing [`RingBuffer`] (read back end-to-end through
/// `fuchsia_inspect::reader` and [`RingBufferReader`]) against a reference [`VecDeque`] model
/// across randomized appends, evictions, and `clear_and_zero()` resets.
///
/// Exercises three capacities to cover key framing boundaries:
/// - `1`: minimal capacity (only zero-length 1-byte varint records fit).
/// - `16`: small capacity that wraps and evicts frequently with 1-byte varint length prefixes.
/// - `135`: crosses the 128-byte varint boundary so both 1-byte and 2-byte length prefixes wrap.
///
/// After every step, verifies that the decoded Inspect blob matches the oracle's exact records,
/// header, and `dropped_records` count, and that at most one record spans the wrap boundary
/// (`Cow::Owned`).
#[fuchsia::test]
async fn round_trip_differential_append_and_clear_against_vec_deque_via_inspector() {
    let mut rng = XorShiftRng::seed_from_u64(0x2026_1222_CAFE_CAFE);
    for capacity in [1usize, 16, 135] {
        let inspector = Inspector::default();
        let mut ring = RingBuffer::new(inspector.root(), "events", capacity).unwrap();

        // Reference model tracking the exact records currently expected in the ring buffer,
        // the total framed bytes they occupy, and the cumulative evicted record count.
        let mut oracle: VecDeque<Vec<u8>> = VecDeque::new();
        let mut oracle_used = 0usize;
        let mut expected_dropped = 0u32;

        // Largest payload whose varint-framed size (`varint_len + payload.len()`) still fits
        // within `capacity` (1-byte varint for lengths < 128, 2-byte varint for >= 128).
        let max_payload = if capacity <= 128 { capacity - 1 } else { capacity - 2 };
        for step in 0..80 {
            if step == 35 || step == 65 {
                // Periodically reset mid-stream to verify clear_and_zero() restores an empty
                // buffer and resets dropped_records across subsequent appends.
                ring.clear_and_zero().unwrap();
                oracle.clear();
                oracle_used = 0;
                expected_dropped = 0;
            } else {
                // Bias record lengths toward edge cases: 1/6 empty, 1/6 max-size (fills the
                // entire buffer and evicts everything), and 4/6 uniform random in 0..=max_payload.
                let record_length = match rng.next_u64() % 6 {
                    0 => 0,
                    1 => max_payload,
                    _ => (rng.next_u64() as usize) % (max_payload + 1),
                };
                let mut payload = vec![0u8; record_length];
                rng.fill_bytes(&mut payload);

                // Mirror RingBuffer's FIFO eviction in the oracle until enough framed space is
                // available for the incoming record.
                let varint_len = if record_length < 128 { 1 } else { 2 };
                let frame_len = varint_len + record_length;
                while capacity - oracle_used < frame_len {
                    let evicted = oracle.pop_front().unwrap();
                    let evicted_varint_len = if evicted.len() < 128 { 1 } else { 2 };
                    oracle_used -= evicted_varint_len + evicted.len();
                    expected_dropped = expected_dropped.saturating_add(1);
                }
                oracle.push_back(payload.clone());
                oracle_used += frame_len;
                ring.append(&payload).unwrap();
            }

            // Read the serialized Inspect blob back through fuchsia_inspect::reader and assert
            // header, drop count, wrap-copy bound, and exact payload sequence equivalence.
            let bytes = read_property_bytes(&inspector, &[], "events").await;
            let reader = RingBufferReader::new(&bytes).unwrap();
            assert_eq!(reader.header(), ring.header(), "capacity={capacity}, step={step}");
            assert_eq!(
                reader.header().dropped_records(),
                expected_dropped,
                "capacity={capacity}, step={step}"
            );

            // In a contiguous circular buffer, at most one record can straddle the end-to-start
            // wrap boundary and require an owned copy (`Cow::Owned`); all others are borrowed.
            let mut owned_count = 0usize;
            let decoded: Vec<Vec<u8>> = reader
                .iter()
                .map(|item| {
                    let record = item.unwrap();
                    if matches!(record, Cow::Owned(_)) {
                        owned_count += 1;
                    }
                    record.into_owned()
                })
                .collect();
            assert!(owned_count <= 1, "capacity={capacity}, step={step}, owned={owned_count}");
            assert_eq!(
                decoded,
                oracle.iter().cloned().collect::<Vec<_>>(),
                "capacity={capacity}, step={step}"
            );
        }
    }
}
