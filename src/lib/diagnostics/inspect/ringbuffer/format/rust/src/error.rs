// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Errors returned when validating or reading an `"RB01"` ring buffer.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// Checked offset or length arithmetic overflowed.
    #[error("arithmetic overflow while computing ring buffer bounds")]
    ArithmeticOverflow,

    /// The input byte slice is shorter than the 32-byte [`crate::RingBufferHeader`].
    #[error("ring buffer slice length {actual} is smaller than header size {min}")]
    BufferTooSmall { actual: usize, min: usize },

    /// The header reported a usable payload capacity larger than [`crate::MAX_CAPACITY`].
    #[error("ring buffer capacity {capacity} exceeds maximum {max}")]
    CapacityExceedsMax { capacity: u32, max: usize },

    /// The 4-byte magic identifier did not match [`crate::HEADER_MAGIC`] (`"RB01"`).
    #[error("invalid ring buffer magic: {actual:?}")]
    InvalidMagic { actual: [u8; 4] },

    /// `live_records` exceeded `used_bytes` (every record requires at least a 1-byte varint).
    #[error("live_records {live_records} exceeds used_bytes {used_bytes}")]
    LiveRecordsExceedsUsedBytes { live_records: u32, used_bytes: u32 },

    /// A multi-byte varint length prefix (within the 4-byte limit) unnecessarily used more bytes
    /// than required to encode its value, as evidenced by its final (most-significant) byte being
    /// `0x00` (for example, `[0x85, 0x00]` instead of `[0x05]`).
    #[error("non-canonical (overlong) LEB128 varint length prefix")]
    NonCanonicalVarint,

    /// `live_records` was `0`, but `read_head` or `write_head` was non-zero.
    #[error(
        "empty ring buffer must have zeroed heads, got read_head={read_head}, write_head={write_head}"
    )]
    NonZeroEmptyHeads { read_head: u32, write_head: u32 },

    /// A circular read offset fell outside `[0, capacity)` or length exceeded `capacity`.
    #[error("circular access at offset {offset} with length {length} exceeds capacity {capacity}")]
    OffsetOutOfBounds { offset: u32, length: u32, capacity: u32 },

    /// The payload slice length after the header did not match the header's `capacity`.
    #[error("ring buffer payload length mismatch: header declares {expected}, got {actual}")]
    PayloadLengthMismatch { expected: u32, actual: usize },

    /// `read_head` was greater than or equal to `capacity`.
    #[error("read_head {read_head} is out of bounds for capacity {capacity}")]
    ReadHeadOutOfBounds { read_head: u32, capacity: u32 },

    /// A record's declared payload length exceeded the remaining bytes in the used region.
    #[error("record payload length {record_length} exceeds remaining used bytes {remaining_bytes}")]
    RecordTruncated { record_length: u32, remaining_bytes: u32 },

    /// A varint length prefix ended before reaching a terminating byte (MSB `0`).
    #[error("truncated LEB128 varint length prefix")]
    TruncatedVarint,

    /// Decoding `live_records` frames did not consume the exact `used_bytes` implied by the header.
    #[error("decoded record bytes {actual} did not match header used_bytes {expected}")]
    UsedBytesMismatch { expected: u32, actual: u32 },

    /// A varint length prefix exceeded the [`crate::MAX_VARINT_BYTES`] (4-byte) limit.
    #[error("LEB128 varint length prefix exceeds maximum 4-byte width")]
    VarintTooLong,

    /// `write_head` was greater than or equal to `capacity`.
    #[error("write_head {write_head} is out of bounds for capacity {capacity}")]
    WriteHeadOutOfBounds { write_head: u32, capacity: u32 },

    /// The header reported a usable payload capacity of zero bytes.
    #[error("ring buffer capacity must be non-zero")]
    ZeroCapacity,
}

/// Internal errors returned by header-transition and circular-slice write helpers.
///
/// Mapped onto `WriteError` at the `inspect_ringbuffer` writer boundary via `From` so helper-only
/// precondition failures map to `WriteError::InvariantFailed` and [`Self::LengthExceedsCapacity`]
/// maps to `WriteError::RecordExceedsCapacity` rather than exposing helper-internal variants on
/// the public `WriteError` enum.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InternalWriteError {
    /// Checked offset, length, or index arithmetic overflowed.
    #[error("arithmetic overflow while computing circular write bounds")]
    ArithmeticOverflow,

    /// An append transition was called with a zero-byte record frame length.
    #[error("attempted to append zero bytes")]
    AttemptedToAppendZeroBytes,

    /// An eviction transition was called with a zero-byte record frame length.
    #[error("attempted to evict zero bytes")]
    AttemptedToEvictZeroBytes,

    /// The ring buffer header was invalid or inconsistent with the backing payload.
    #[error("ring buffer header is corrupted")]
    CorruptedHeader,

    /// Evicting the final live record still left non-zero occupied bytes in the ring buffer.
    #[error("evicting the last live record left {remaining_used_bytes} used bytes")]
    DroppingLastRecordLeftUsedBytes { remaining_used_bytes: u32 },

    /// The evicted record length exceeded the header's occupied bytes.
    #[error("evicted record length {evicted_bytes} exceeds used bytes {used_bytes}")]
    EvictionExceedsUsedBytes { evicted_bytes: u32, used_bytes: u32 },

    /// The encoded record frame exceeded available free bytes without evicting older records first.
    #[error("insufficient free space: need {needed} bytes, only {available} available")]
    InsufficientSpace { needed: u32, available: u32 },

    /// The write or frame length exceeded `capacity`.
    #[error("write length {length} exceeds capacity {capacity}")]
    LengthExceedsCapacity { length: usize, capacity: u32 },

    /// Eviction was requested on a ring buffer header with no live records.
    #[error("cannot evict from an empty ring buffer")]
    NoLiveRecords,

    /// The write start offset was greater than or equal to `capacity`.
    #[error("circular write offset {offset} is out of bounds for capacity {capacity}")]
    OffsetOutOfBounds { offset: u32, capacity: u32 },
}
