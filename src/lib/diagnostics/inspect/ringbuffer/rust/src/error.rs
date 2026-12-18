// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Errors returned when validating or reading an `"RB01"` ring buffer snapshot.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// The input byte slice is shorter than the 32-byte [`crate::RingBufferHeader`].
    #[error("ring buffer slice length {actual} is smaller than header size {min}")]
    BufferTooSmall { actual: usize, min: usize },

    /// The 4-byte magic identifier did not match [`crate::HEADER_MAGIC`] (`"RB01"`).
    #[error("invalid ring buffer magic: {actual:?}")]
    InvalidMagic { actual: [u8; 4] },

    /// The header reported a usable payload capacity of zero bytes.
    #[error("ring buffer capacity must be non-zero")]
    ZeroCapacity,

    /// The header reported a usable payload capacity larger than [`crate::MAX_CAPACITY`].
    #[error("ring buffer capacity {capacity} exceeds maximum {max}")]
    CapacityExceedsMax { capacity: u32, max: usize },

    /// The payload slice length after the header did not match the header's `capacity`.
    #[error("ring buffer payload length mismatch: header declares {expected}, got {actual}")]
    PayloadLengthMismatch { expected: u32, actual: usize },

    /// `read_head` was greater than or equal to `capacity`.
    #[error("read_head {read_head} is out of bounds for capacity {capacity}")]
    ReadHeadOutOfBounds { read_head: u32, capacity: u32 },

    /// `write_head` was greater than or equal to `capacity`.
    #[error("write_head {write_head} is out of bounds for capacity {capacity}")]
    WriteHeadOutOfBounds { write_head: u32, capacity: u32 },

    /// `live_records` was `0`, but `read_head` or `write_head` was non-zero.
    #[error(
        "empty ring buffer must have zeroed heads, got read_head={read_head}, write_head={write_head}"
    )]
    NonZeroEmptyHeads { read_head: u32, write_head: u32 },

    /// `live_records` exceeded `used_bytes` (every record requires at least a 1-byte varint).
    #[error("live_records {live_records} exceeds used_bytes {used_bytes}")]
    LiveRecordsExceedsUsedBytes { live_records: u32, used_bytes: u32 },

    /// A circular read offset fell outside `[0, capacity)` or length exceeded `capacity`.
    #[error("circular access at offset {offset} with length {length} exceeds capacity {capacity}")]
    OffsetOutOfBounds { offset: u32, length: u32, capacity: u32 },

    /// A varint length prefix ended before reaching a terminating byte (MSB `0`).
    #[error("truncated LEB128 varint length prefix")]
    TruncatedVarint,

    /// A multi-byte varint length prefix (within the 4-byte limit) unnecessarily used more bytes
    /// than required to encode its value, as evidenced by its final (most-significant) byte being
    /// `0x00` (for example, `[0x85, 0x00]` instead of `[0x05]`).
    #[error("non-canonical (overlong) LEB128 varint length prefix")]
    NonCanonicalVarint,

    /// A varint length prefix exceeded the [`crate::MAX_VARINT_BYTES`] (4-byte) limit.
    #[error("LEB128 varint length prefix exceeds maximum 4-byte width")]
    VarintTooLong,

    /// Checked offset or length arithmetic overflowed.
    #[error("arithmetic overflow while computing ring buffer bounds")]
    ArithmeticOverflow,
}

/// Errors returned when writing to an `"RB01"` ring buffer.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    /// The write start offset was greater than or equal to `capacity`.
    #[error("circular write offset {offset} is out of bounds for capacity {capacity}")]
    OffsetOutOfBounds { offset: u32, capacity: u32 },

    /// The input slice length exceeded `capacity`.
    #[error("circular write length {length} exceeds capacity {capacity}")]
    LengthExceedsCapacity { length: usize, capacity: u32 },

    /// Checked offset, length, or index arithmetic overflowed.
    #[error("arithmetic overflow while computing circular write bounds")]
    ArithmeticOverflow,
}
