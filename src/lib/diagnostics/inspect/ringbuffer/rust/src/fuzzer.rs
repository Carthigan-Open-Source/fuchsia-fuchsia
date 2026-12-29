// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! LibFuzzer target for `inspect_ringbuffer::RingBuffer`.
//!
//! Drives structured sequences of [`inspect_ringbuffer::RingBuffer::append`] (including
//! zero-length, multi-byte varint, and oversized payloads) and
//! [`inspect_ringbuffer::RingBuffer::clear_and_zero`] across varied usable capacities,
//! cross-checking every step against an independent `VecDeque` reference oracle and parsing back
//! the backing `BlobProperty` bytes with [`inspect_ringbuffer_reader::RingBufferReader`].

use fuzz::fuzz;

// `#[fuzz]` generates the `LLVMFuzzerTestOneInput` C entry point that libFuzzer calls repeatedly
// with coverage-guided mutated byte slices, decoding each slice into a `WriterFuzzInput` via
// `arbitrary::Unstructured` before forwarding it to `fuzz_writer`.
//
// Because `#[fuzz]` expands to `#[unsafe(no_mangle)]` and `unsafe { slice::from_raw_parts }`,
// keep only the thin entry point here and enforce `#![forbid(unsafe_code)]` on the module
// containing all fuzzer logic and tests.
#[fuzz]
fn inspect_ringbuffer_writer_fuzzer(input: writer_fuzzer::WriterFuzzInput) {
    writer_fuzzer::fuzz_writer(input);
}

// Structured fuzzing harness for `RingBuffer`.
//
// Rather than feeding raw bytes directly, the types below derive `arbitrary::Arbitrary` so
// libFuzzer's mutated byte streams are decoded into valid structured inputs: a capacity profile
// (`CapacityKind`), initialization mode (`InitMode`), and a sequence of `Operation` specs
// (`Append(PayloadSpec)` / `ClearAndZero`) bundled in `WriterFuzzInput`.
//
// The main fuzzer implementation to inspect is `fuzz_writer`, which runs each generated operation
// sequence against both `RingBuffer` and `ReferenceOracle` and cross-checks every step with
// `verify_state`.
mod writer_fuzzer {
    #![forbid(unsafe_code)]

    use arbitrary::Arbitrary;
    use fuchsia_inspect::reader::snapshot::Snapshot;
    use fuchsia_inspect::{Inspector, InspectorConfig};
    use inspect_format::constants::MINIMUM_VMO_SIZE_BYTES;
    use inspect_ringbuffer::{
        MAX_RECORD_SIZE, RING_BUFFER_HEADER_SIZE_BYTES, RingBuffer, WriteError,
    };
    use inspect_ringbuffer_reader::RingBufferReader;
    use std::borrow::Cow;
    use std::collections::VecDeque;

    const RING_PROPERTY_NAME: &str = "ring";
    const RING_BLOB_LINK_NAME: &str = "ring-0";

    const TINY_CAPACITY_COUNT: usize = 64;
    const MULTI_BYTE_VARINT_MIN_CAPACITY: usize = 128;
    const MAX_FUZZ_CAPACITY: usize = 512;
    const MAX_OPERATIONS: usize = 128;
    const MAX_PAYLOAD_OVERFLOW_BYTES: usize = 16;

    #[derive(Arbitrary, Debug)]
    pub(super) enum CapacityKind {
        /// Tiny edge capacities in `1..=64`.
        Tiny(u8),
        /// Multi-byte varint capacities in `128..=512`.
        MultiByteVarint(u16),
        /// General capacities across `1..=512`.
        General(u16),
    }

    impl CapacityKind {
        fn resolve(self) -> usize {
            match self {
                Self::Tiny(value) => 1 + (usize::from(value) % TINY_CAPACITY_COUNT),
                Self::MultiByteVarint(value) => {
                    let span = MAX_FUZZ_CAPACITY - MULTI_BYTE_VARINT_MIN_CAPACITY + 1;
                    MULTI_BYTE_VARINT_MIN_CAPACITY + (usize::from(value) % span)
                }
                Self::General(value) => 1 + (usize::from(value) % MAX_FUZZ_CAPACITY),
            }
        }
    }

    #[derive(Arbitrary, Debug)]
    pub(super) enum InitMode {
        New,
        FromDirtyBlob { fill_byte: u8 },
    }

    #[derive(Arbitrary, Debug)]
    pub(super) enum PayloadSpec {
        Empty,
        Raw(Vec<u8>),
        Sized { length: u16, seed: u8 },
        Oversized { extra_bytes: u8, seed: u8 },
    }

    impl PayloadSpec {
        fn build(self, capacity: usize) -> Vec<u8> {
            let max_length = capacity + MAX_PAYLOAD_OVERFLOW_BYTES;
            match self {
                Self::Empty => Vec::new(),
                Self::Raw(mut bytes) => {
                    bytes.truncate(max_length);
                    bytes
                }
                Self::Sized { length, seed } => {
                    let resolved_length = usize::from(length) % (max_length + 1);
                    fill_pattern(resolved_length, seed)
                }
                Self::Oversized { extra_bytes, seed } => {
                    let resolved_length =
                        capacity + (usize::from(extra_bytes) % (MAX_PAYLOAD_OVERFLOW_BYTES + 1));
                    fill_pattern(resolved_length, seed)
                }
            }
        }
    }

    #[derive(Arbitrary, Debug)]
    pub(super) enum Operation {
        Append(PayloadSpec),
        ClearAndZero,
    }

    #[derive(Arbitrary, Debug)]
    pub(super) struct WriterFuzzInput {
        capacity: CapacityKind,
        init_mode: InitMode,
        operations: Vec<Operation>,
    }

    fn fill_pattern(length: usize, seed: u8) -> Vec<u8> {
        (0..length).map(|index| seed.wrapping_add(index as u8) ^ ((index >> 8) as u8)).collect()
    }

    /// Independent canonical unsigned LEB128 byte width for `payload_length <= MAX_RECORD_SIZE`.
    fn canonical_varint_length(payload_length: usize) -> usize {
        match payload_length {
            0..=0x7F => 1,
            0x80..=0x3FFF => 2,
            0x4000..=0x1F_FFFF => 3,
            0x20_0000..=MAX_RECORD_SIZE => 4,
            _ => unreachable!("fuzzer payloads never exceed MAX_RECORD_SIZE"),
        }
    }

    /// Independent `VecDeque`-backed reference model of a `RingBuffer` with a fixed usable
    /// `capacity`.
    ///
    /// Tracks the expected live record payloads, byte offsets (`read_head`, `write_head`,
    /// `used_bytes`), eviction counter (`dropped_records`), wraparound counter
    /// (`write_head_wraparounds`), and cumulative framed bytes written. [`fuzz_writer`] applies
    /// every generated [`Operation`] to both the real [`RingBuffer`] and this oracle, and
    /// [`verify_state`] asserts that the writer's header and serialized bytes match the oracle
    /// after every step.
    struct ReferenceOracle {
        capacity: usize,
        records: VecDeque<Vec<u8>>,
        used_bytes: usize,
        read_head: usize,
        write_head: usize,
        dropped_records: u32,
        write_head_wraparounds: u32,
        total_bytes_written: u64,
    }

    impl ReferenceOracle {
        fn new(capacity: usize) -> Self {
            Self {
                capacity,
                records: VecDeque::new(),
                used_bytes: 0,
                read_head: 0,
                write_head: 0,
                dropped_records: 0,
                write_head_wraparounds: 0,
                total_bytes_written: 0,
            }
        }

        fn clear(&mut self) {
            self.records.clear();
            self.used_bytes = 0;
            self.read_head = 0;
            self.write_head = 0;
            self.dropped_records = 0;
            self.write_head_wraparounds = 0;
            self.total_bytes_written = 0;
        }

        fn append(&mut self, payload: Vec<u8>) -> Result<(), usize> {
            let frame_length = canonical_varint_length(payload.len()) + payload.len();
            if frame_length > self.capacity {
                return Err(frame_length);
            }

            while self.capacity - self.used_bytes < frame_length {
                let evicted = self.records.pop_front().expect("non-empty oracle during eviction");
                let evicted_frame_length = canonical_varint_length(evicted.len()) + evicted.len();
                self.used_bytes -= evicted_frame_length;
                self.read_head = (self.read_head + evicted_frame_length) % self.capacity;
                self.dropped_records = self.dropped_records.saturating_add(1);
            }

            let advanced_write_head = self.write_head + frame_length;
            if advanced_write_head >= self.capacity {
                self.write_head_wraparounds = self.write_head_wraparounds.wrapping_add(1);
            }
            self.write_head = advanced_write_head % self.capacity;
            self.used_bytes += frame_length;
            self.total_bytes_written += frame_length as u64;
            self.records.push_back(payload);
            Ok(())
        }
    }

    #[cfg(target_os = "fuchsia")]
    fn read_blob_payload(inspector: &Inspector, link_name: &str) -> Vec<u8> {
        let copied_vmo = inspector.copy_blob_vmo(link_name).expect("copy blob vmo");
        Snapshot::try_from_blob_vmo(&copied_vmo)
            .expect("writer must always produce a valid blob header")
            .into_blob_payload()
            .expect("writer must always produce a valid blob payload")
    }

    #[cfg(not(target_os = "fuchsia"))]
    fn read_blob_payload(inspector: &Inspector, link_name: &str) -> Vec<u8> {
        let raw_bytes =
            inspector.copy_blob_vmo_data(link_name).expect("copy blob vmo data").into_vec();
        Snapshot::try_from_blob_vmo(&raw_bytes)
            .expect("writer must always produce a valid blob header")
            .into_blob_payload()
            .expect("writer must always produce a valid blob payload")
    }

    /// Cross-checks the live [`RingBuffer`] and its backing `BlobProperty` against
    /// [`ReferenceOracle`] and [`RingBufferReader`].
    ///
    /// Called by [`fuzz_writer`] after construction and after every [`Operation`] to verify:
    /// 1. In-memory [`RingBuffer`] header fields and counters match `oracle`.
    /// 2. The backing `BlobProperty` parses cleanly via [`Snapshot::try_from_blob_vmo`] and its
    ///    payload length equals `RING_BUFFER_HEADER_SIZE_BYTES + oracle.capacity` (and all payload
    ///    bytes are zero when `expect_zeroed_payload` is `true`, i.e. after `RingBuffer::new` or
    ///    `clear_and_zero`).
    /// 3. [`RingBufferReader`] decodes the exact sequence of records stored in `oracle`, with
    ///    accurate `size_hint()` bounds, at most one `Cow::Owned` wrapped allocation, and fused
    ///    exhaustion.
    fn verify_state(
        inspector: &Inspector,
        ring: &RingBuffer,
        oracle: &ReferenceOracle,
        expect_zeroed_payload: bool,
    ) {
        assert_eq!(ring.capacity() as usize, oracle.capacity);
        assert_eq!(ring.live_records() as usize, oracle.records.len());
        assert_eq!(ring.dropped_records(), oracle.dropped_records);
        assert_eq!(ring.write_head_wraparounds(), oracle.write_head_wraparounds);
        assert_eq!(ring.header().read_head() as usize, oracle.read_head);
        assert_eq!(ring.header().write_head() as usize, oracle.write_head);
        assert_eq!(ring.header().reserved(), 0);
        assert_eq!(
            u64::from(ring.write_head_wraparounds()) * (oracle.capacity as u64)
                + u64::from(ring.header().write_head()),
            oracle.total_bytes_written
        );

        let ring_bytes = read_blob_payload(inspector, RING_BLOB_LINK_NAME);
        assert_eq!(ring_bytes.len(), RING_BUFFER_HEADER_SIZE_BYTES + oracle.capacity);

        if expect_zeroed_payload {
            assert!(
                ring_bytes[RING_BUFFER_HEADER_SIZE_BYTES..].iter().all(|&byte| byte == 0),
                "expected all payload bytes to be zeroed"
            );
        }

        let reader = RingBufferReader::new(&ring_bytes)
            .expect("writer must always produce a valid ring buffer");
        assert_eq!(reader.header(), ring.header());
        assert_eq!(reader.used_bytes() as usize, oracle.used_bytes);

        let mut records = (&reader).into_iter();
        assert_eq!(records.size_hint(), (0, Some(oracle.records.len())));

        let mut records_seen: usize = 0;
        let mut owned_records: usize = 0;
        for expected in &oracle.records {
            let record = records
                .next()
                .expect("reader yielded fewer records than oracle")
                .expect("writer produced unreadable record");
            records_seen += 1;
            if matches!(record, Cow::Owned(_)) {
                owned_records += 1;
            }
            assert!(owned_records <= 1, "at most one wrapped record may allocate Cow::Owned");
            assert_eq!(record.as_ref(), expected.as_slice());
            assert_eq!(records.size_hint(), (0, Some(oracle.records.len() - records_seen)));
        }

        assert_eq!(records.size_hint(), (0, Some(0)));
        assert_eq!(records.next(), None);
        assert_eq!(records.next(), None);
    }

    /// Main fuzzer target logic invoked with each `Arbitrary`-generated [`WriterFuzzInput`] from
    /// `inspect_ringbuffer_writer_fuzzer`.
    ///
    /// Constructs a [`RingBuffer`] (via [`RingBuffer::new`] or [`RingBuffer::from_blob`] on a
    /// pre-filled dirty blob) alongside a matching [`ReferenceOracle`], then replays up to
    /// `MAX_OPERATIONS` generated [`Operation`]s (`append`, including oversized-record error
    /// handling, and `clear_and_zero`), calling [`verify_state`] after initialization and after
    /// every operation to confirm the writer, oracle, and [`RingBufferReader`] stay in lockstep.
    pub(super) fn fuzz_writer(input: WriterFuzzInput) {
        let capacity = input.capacity.resolve();
        let inspector = Inspector::new(InspectorConfig::default().size(MINIMUM_VMO_SIZE_BYTES));

        let (mut ring, initially_zeroed) = match input.init_mode {
            InitMode::New => (
                RingBuffer::new(inspector.root(), RING_PROPERTY_NAME, capacity)
                    .expect("valid capacity must construct RingBuffer"),
                true,
            ),
            InitMode::FromDirtyBlob { fill_byte } => {
                let blob_payload_size = RING_BUFFER_HEADER_SIZE_BYTES + capacity;
                let blob =
                    inspector.root().create_blob_property(RING_PROPERTY_NAME, blob_payload_size);
                blob.write_at(0, &vec![fill_byte; blob_payload_size]).expect("dirty pre-fill");
                (RingBuffer::from_blob(blob).expect("valid blob must construct RingBuffer"), false)
            }
        };

        let mut oracle = ReferenceOracle::new(capacity);
        verify_state(&inspector, &ring, &oracle, initially_zeroed);

        for operation in input.operations.into_iter().take(MAX_OPERATIONS) {
            match operation {
                Operation::Append(payload_spec) => {
                    let payload = payload_spec.build(capacity);
                    match oracle.append(payload.clone()) {
                        Ok(()) => {
                            ring.append(&payload).expect("record within capacity must append");
                        }
                        Err(encoded_length) => {
                            assert_eq!(
                                ring.append(&payload),
                                Err(WriteError::RecordExceedsCapacity {
                                    encoded_length,
                                    capacity: capacity as u32,
                                })
                            );
                        }
                    }
                    verify_state(&inspector, &ring, &oracle, false);
                }
                Operation::ClearAndZero => {
                    ring.clear_and_zero().expect("clear_and_zero must succeed");
                    oracle.clear();
                    verify_state(&inspector, &ring, &oracle, true);
                }
            }
        }
    }

    // Host unit tests that smoke-test `fuzz_writer` and `ReferenceOracle` in regular CQ
    // (`fx test --host`). These are not libFuzzer seeds; when fuzzing runs, libFuzzer generates
    // and mutates its own byte inputs via `inspect_ringbuffer_writer_fuzzer`.
    #[cfg(test)]
    mod tests {
        use super::*;
        use arbitrary::Unstructured;

        #[fuchsia::test]
        fn fuzz_writer_tiny_capacities_wrap_evict_and_clear() {
            for capacity_index in [0u8, 1, 4, 7, 15, 63] {
                fuzz_writer(WriterFuzzInput {
                    capacity: CapacityKind::Tiny(capacity_index),
                    init_mode: InitMode::New,
                    operations: vec![
                        Operation::Append(PayloadSpec::Empty),
                        Operation::Append(PayloadSpec::Raw(vec![0x11, 0x22, 0x33])),
                        Operation::Append(PayloadSpec::Oversized { extra_bytes: 0, seed: 7 }),
                        Operation::Append(PayloadSpec::Sized { length: 5, seed: 0xA0 }),
                        Operation::Append(PayloadSpec::Empty),
                        Operation::Append(PayloadSpec::Sized { length: 12, seed: 0x30 }),
                        Operation::ClearAndZero,
                        Operation::Append(PayloadSpec::Raw(vec![0xFF])),
                        Operation::ClearAndZero,
                    ],
                });
            }
        }

        #[fuchsia::test]
        fn fuzz_writer_multi_byte_varint_boundaries() {
            // Exercises capacities 128, 129 (where a 128-byte payload needs 130 bytes and must
            // fail), 130 (exact fit for a 128-byte payload), and 256.
            for offset in [0u16, 1, 2, 128] {
                fuzz_writer(WriterFuzzInput {
                    capacity: CapacityKind::MultiByteVarint(offset),
                    init_mode: InitMode::New,
                    operations: vec![
                        Operation::Append(PayloadSpec::Sized { length: 127, seed: 1 }),
                        Operation::Append(PayloadSpec::Sized { length: 128, seed: 2 }),
                        Operation::Append(PayloadSpec::Sized { length: 129, seed: 3 }),
                        Operation::Append(PayloadSpec::Empty),
                        Operation::Append(PayloadSpec::Sized { length: 64, seed: 4 }),
                        Operation::Append(PayloadSpec::Oversized { extra_bytes: 5, seed: 5 }),
                        Operation::ClearAndZero,
                        Operation::Append(PayloadSpec::Sized { length: 128, seed: 6 }),
                    ],
                });
            }
        }

        #[fuchsia::test]
        fn fuzz_writer_dirty_blob_clear_and_zero_wipes_residual_bytes() {
            fuzz_writer(WriterFuzzInput {
                capacity: CapacityKind::General(31),
                init_mode: InitMode::FromDirtyBlob { fill_byte: 0x5A },
                operations: vec![
                    Operation::ClearAndZero,
                    Operation::Append(PayloadSpec::Raw(b"hello".to_vec())),
                    Operation::Append(PayloadSpec::Sized { length: 20, seed: 9 }),
                    Operation::ClearAndZero,
                ],
            });
        }

        #[fuchsia::test]
        fn fuzz_writer_arbitrary_byte_seeds() {
            let seeds: &[&[u8]] = &[
                &[0, 0, 0, 0, 0, 0, 0, 0],
                &[1, 1, 0, 1, 0x5A, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                &[2, 200, 0, 0, 0xFF, 0x80, 0x7F, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
                &[0, 5, 0, 0, 1, 2, 0xAA, 0xBB, 0, 1, 1, 0, 2, 0xCC, 0xDD, 0xEE, 0xFF],
            ];
            for seed in seeds {
                let mut unstructured = Unstructured::new(seed);
                let input = WriterFuzzInput::arbitrary(&mut unstructured)
                    .expect("seed bytes must decode WriterFuzzInput");
                fuzz_writer(input);
            }
        }
    }
}
