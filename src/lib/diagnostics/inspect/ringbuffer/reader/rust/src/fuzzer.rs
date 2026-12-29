// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! LibFuzzer target for `inspect_ringbuffer_reader::RingBufferReader`.
//!
//! Feeds arbitrary untrusted byte slices into [`inspect_ringbuffer_reader::RingBufferReader::new`]
//! and exhaustively iterates all records to assert defensive parsing, allocation, and
//! iterator-fusing invariants.

use fuzz::fuzz;

// `#[fuzz]` generates the `LLVMFuzzerTestOneInput` C entry point that libFuzzer calls repeatedly
// with coverage-guided mutated byte slices, forwarding each input to `fuzz_reader`.
//
// Because `#[fuzz]` expands to `#[unsafe(no_mangle)]` and `unsafe { slice::from_raw_parts }`,
// keep only the thin entry point here and enforce `#![forbid(unsafe_code)]` on the module
// containing all fuzzer logic and tests.
#[fuzz]
fn inspect_ringbuffer_reader_fuzzer(bytes: &[u8]) {
    reader_fuzzer::fuzz_reader(bytes);
}

mod reader_fuzzer {
    #![forbid(unsafe_code)]

    use inspect_ringbuffer_reader::{
        HEADER_MAGIC, MAX_CAPACITY, MAX_VARINT_BYTES, RING_BUFFER_HEADER_SIZE_BYTES, ReadError,
        RingBufferReader,
    };
    use std::borrow::Cow;

    /// Main fuzzer target logic invoked with each raw byte slice from
    /// `inspect_ringbuffer_reader_fuzzer`.
    ///
    /// Exercises `RingBufferReader` parsing and error handling on untrusted bytes, asserting header
    /// bounds, allocation limits, iterator fusing, and that `ReadError::ArithmeticOverflow` is
    /// never returned.
    pub(super) fn fuzz_reader(bytes: &[u8]) {
        let reader = match RingBufferReader::new(bytes) {
            Ok(reader) => reader,
            Err(err) => {
                assert_ne!(
                    err,
                    ReadError::ArithmeticOverflow,
                    "RingBufferReader::new returned unreachable ReadError::ArithmeticOverflow"
                );
                return;
            }
        };

        let header = reader.header();
        let capacity = header.capacity();
        let used_bytes = reader.used_bytes();
        let expected_live_records = header.live_records() as usize;

        assert_eq!(header.magic(), HEADER_MAGIC);
        assert!(capacity > 0);
        assert!((capacity as usize) <= MAX_CAPACITY);
        assert_eq!(capacity as usize, bytes.len() - RING_BUFFER_HEADER_SIZE_BYTES);
        assert!(header.read_head() < capacity);
        assert!(header.write_head() < capacity);
        assert!(used_bytes <= capacity);
        assert!(header.live_records() <= used_bytes);
        if expected_live_records == 0 {
            assert_eq!(header.read_head(), 0);
            assert_eq!(header.write_head(), 0);
            assert_eq!(used_bytes, 0);
        }

        let mut records = (&reader).into_iter();
        assert_eq!(records.size_hint(), (0, Some(expected_live_records)));

        let mut records_seen: usize = 0;
        let mut owned_records: usize = 0;
        let mut total_payload_bytes: u64 = 0;
        let mut saw_error = false;

        while let Some(item) = records.next() {
            assert!(!saw_error, "iterator yielded an item after returning Err");
            match item {
                Ok(record) => {
                    records_seen += 1;
                    assert!(records_seen <= expected_live_records);
                    if matches!(record, Cow::Owned(_)) {
                        owned_records += 1;
                    }
                    assert!(
                        owned_records <= 1,
                        "at most one wrapped record may allocate Cow::Owned"
                    );
                    total_payload_bytes += record.len() as u64;
                    assert!(total_payload_bytes <= u64::from(used_bytes));
                    assert_eq!(
                        records.size_hint(),
                        (0, Some(expected_live_records - records_seen))
                    );
                }
                Err(err) => {
                    assert_ne!(
                        err,
                        ReadError::ArithmeticOverflow,
                        "Iter::next returned unreachable ReadError::ArithmeticOverflow"
                    );
                    saw_error = true;
                    assert_eq!(records.size_hint(), (0, Some(0)));
                }
            }
        }

        assert_eq!(records.size_hint(), (0, Some(0)));
        assert_eq!(records.next(), None);
        assert_eq!(records.next(), None);

        if !saw_error {
            assert_eq!(records_seen, expected_live_records);
            let minimum_framed_bytes = total_payload_bytes + (records_seen as u64);
            let maximum_framed_bytes =
                total_payload_bytes + (records_seen as u64) * (MAX_VARINT_BYTES as u64);
            assert!(minimum_framed_bytes <= u64::from(used_bytes));
            assert!(u64::from(used_bytes) <= maximum_framed_bytes);
        }
    }

    // Host unit tests that smoke-test `fuzz_reader` in regular CQ (`fx test --host`). These are
    // not libFuzzer seeds; when fuzzing runs, libFuzzer generates and mutates its own byte inputs
    // via `inspect_ringbuffer_reader_fuzzer`.
    #[cfg(test)]
    mod tests {
        use super::*;

        fn build_raw_buffer(
            capacity: u32,
            read_head: u32,
            write_head: u32,
            live_records: u32,
            payload: &[u8],
        ) -> Vec<u8> {
            let mut buffer = Vec::with_capacity(RING_BUFFER_HEADER_SIZE_BYTES + payload.len());
            buffer.extend_from_slice(&HEADER_MAGIC);
            buffer.extend_from_slice(&capacity.to_le_bytes());
            buffer.extend_from_slice(&read_head.to_le_bytes());
            buffer.extend_from_slice(&write_head.to_le_bytes());
            buffer.extend_from_slice(&live_records.to_le_bytes());
            buffer.extend_from_slice(&0u32.to_le_bytes()); // dropped_records
            buffer.extend_from_slice(&0u32.to_le_bytes()); // write_head_wraparounds
            buffer.extend_from_slice(&0u32.to_le_bytes()); // reserved
            buffer.extend_from_slice(payload);
            buffer
        }

        #[fuchsia::test]
        fn fuzz_reader_handles_invalid_and_empty_inputs() {
            fuzz_reader(&[]);
            fuzz_reader(&[0u8; RING_BUFFER_HEADER_SIZE_BYTES - 1]);
            fuzz_reader(&[0xFFu8; 64]);

            // Valid empty buffer.
            let empty = build_raw_buffer(16, 0, 0, 0, &[0xAA; 16]);
            fuzz_reader(&empty);
        }

        #[fuchsia::test]
        fn fuzz_reader_handles_valid_contiguous_wrapped_and_full_buffers() {
            // Contiguous records: "ab", "", "c".
            let mut contiguous_payload = [0u8; 10];
            contiguous_payload[0..6].copy_from_slice(&[2, b'a', b'b', 0, 1, b'c']);
            let contiguous = build_raw_buffer(10, 0, 6, 3, &contiguous_payload);
            fuzz_reader(&contiguous);

            // Wrapped record "wxyz" across end of capacity-8 buffer, followed by contiguous "q".
            let mut wrapped_payload = [0u8; 8];
            wrapped_payload[5] = 4;
            wrapped_payload[6] = b'w';
            wrapped_payload[7] = b'x';
            wrapped_payload[0] = b'y';
            wrapped_payload[1] = b'z';
            wrapped_payload[2] = 1;
            wrapped_payload[3] = b'q';
            let wrapped = build_raw_buffer(8, 5, 4, 2, &wrapped_payload);
            fuzz_reader(&wrapped);

            // Full 1-byte buffer containing a single zero-length record.
            let single_byte = build_raw_buffer(1, 0, 0, 1, &[0x00]);
            fuzz_reader(&single_byte);
        }

        #[fuchsia::test]
        fn fuzz_reader_handles_mid_stream_corruption() {
            // Truncated varint.
            let truncated_varint = build_raw_buffer(8, 0, 1, 1, &[0x80, 0, 0, 0, 0, 0, 0, 0]);
            fuzz_reader(&truncated_varint);

            // Non-canonical (overlong) varint.
            let non_canonical = build_raw_buffer(8, 0, 2, 1, &[0x80, 0x00, 0, 0, 0, 0, 0, 0]);
            fuzz_reader(&non_canonical);

            // 5-byte varint exceeding MAX_VARINT_BYTES.
            let varint_too_long =
                build_raw_buffer(8, 0, 5, 1, &[0x80, 0x80, 0x80, 0x80, 0x01, 0, 0, 0]);
            fuzz_reader(&varint_too_long);

            // Valid first record followed by truncated payload.
            let truncated_payload =
                build_raw_buffer(8, 0, 5, 2, &[1, b'a', 4, b'x', b'y', 0, 0, 0]);
            fuzz_reader(&truncated_payload);

            // Trailing unconsumed bytes on final record (UsedBytesMismatch).
            let trailing_bytes = build_raw_buffer(8, 0, 5, 1, &[1, b'a', 0, 0, 0, 0, 0, 0]);
            fuzz_reader(&trailing_bytes);
        }
    }
}
