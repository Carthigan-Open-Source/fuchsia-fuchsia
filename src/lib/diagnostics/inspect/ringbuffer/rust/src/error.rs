// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Errors returned when validating or reading an `"RB01"` ring buffer snapshot.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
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
