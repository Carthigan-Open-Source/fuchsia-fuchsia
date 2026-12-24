// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use inspect_ringbuffer_format::__internal::InternalWriteError;
use inspect_ringbuffer_format::ReadError;

/// Errors returned when initializing or writing to an `"RB01"` ring buffer.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum WriteError {
    /// Checked offset, length, or index arithmetic overflowed.
    #[error("arithmetic overflow while computing circular write bounds")]
    ArithmeticOverflow,

    /// The backing buffer was too small to hold the header and at least one payload byte.
    #[error("backing buffer size {actual} is smaller than minimum ring buffer size {min}")]
    BufferTooSmall { actual: usize, min: usize },

    /// The usable payload capacity exceeded [`crate::MAX_CAPACITY`].
    #[error("ring buffer capacity {capacity} exceeds maximum {max}")]
    CapacityExceedsMax { capacity: usize, max: usize },

    /// The ring buffer header was invalid or inconsistent with the backing payload.
    #[error("ring buffer header is corrupted")]
    CorruptedHeader,

    /// Evicting the final live record still left non-zero occupied bytes in the ring buffer.
    #[error("evicting the last live record left {remaining_used_bytes} used bytes")]
    DroppingLastRecordLeftUsedBytes { remaining_used_bytes: u32 },

    /// The evicted record length exceeded the header's occupied bytes.
    #[error("evicted record length {evicted_bytes} exceeds used bytes {used_bytes}")]
    EvictionExceedsUsedBytes { evicted_bytes: u32, used_bytes: u32 },

    /// The underlying Inspect `BlobProperty` operation failed.
    #[error("inspect blob operation failed: {0}")]
    Inspect(#[source] fuchsia_inspect::Error),

    /// A record's varint length prefix encountered during eviction was invalid.
    #[error("invalid record length prefix during eviction: {0}")]
    InvalidRecordLengthPrefix(#[source] ReadError),

    /// An internal ring buffer implementation invariant was violated.
    #[error("internal ring buffer invariant failed")]
    InvariantFailed,

    /// The backing `BlobProperty` was a no-op (for example, from a no-op `Inspector` or failed
    /// allocation).
    #[error("backing blob property is a no-op")]
    NoOp,

    /// The encoded record frame (varint length prefix plus payload) exceeded `capacity`.
    #[error("encoded record length {encoded_length} exceeds capacity {capacity}")]
    RecordExceedsCapacity { encoded_length: usize, capacity: u32 },

    /// The record payload length exceeded [`crate::MAX_RECORD_SIZE`].
    #[error("record length {length} exceeds maximum record size {max_record_size}")]
    RecordTooLarge { length: usize, max_record_size: usize },

    /// The requested usable payload capacity was zero bytes.
    #[error("ring buffer capacity must be non-zero")]
    ZeroCapacity,
}

impl From<InternalWriteError> for WriteError {
    fn from(error: InternalWriteError) -> Self {
        match error {
            InternalWriteError::ArithmeticOverflow => Self::ArithmeticOverflow,
            InternalWriteError::CorruptedHeader => Self::CorruptedHeader,
            InternalWriteError::DroppingLastRecordLeftUsedBytes { remaining_used_bytes } => {
                Self::DroppingLastRecordLeftUsedBytes { remaining_used_bytes }
            }
            InternalWriteError::EvictionExceedsUsedBytes { evicted_bytes, used_bytes } => {
                Self::EvictionExceedsUsedBytes { evicted_bytes, used_bytes }
            }
            InternalWriteError::AttemptedToAppendZeroBytes
            | InternalWriteError::AttemptedToEvictZeroBytes
            | InternalWriteError::InsufficientSpace { .. }
            | InternalWriteError::NoLiveRecords
            | InternalWriteError::OffsetOutOfBounds { .. } => Self::InvariantFailed,
            InternalWriteError::LengthExceedsCapacity { length, capacity } => {
                Self::RecordExceedsCapacity { encoded_length: length, capacity }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn internal_write_error_maps_to_write_error() {
        assert_eq!(
            WriteError::from(InternalWriteError::LengthExceedsCapacity { length: 7, capacity: 6 }),
            WriteError::RecordExceedsCapacity { encoded_length: 7, capacity: 6 }
        );
        assert_eq!(
            WriteError::from(InternalWriteError::EvictionExceedsUsedBytes {
                evicted_bytes: 5,
                used_bytes: 4,
            }),
            WriteError::EvictionExceedsUsedBytes { evicted_bytes: 5, used_bytes: 4 }
        );
        assert_eq!(
            WriteError::from(InternalWriteError::DroppingLastRecordLeftUsedBytes {
                remaining_used_bytes: 2,
            }),
            WriteError::DroppingLastRecordLeftUsedBytes { remaining_used_bytes: 2 }
        );
        assert_eq!(
            WriteError::from(InternalWriteError::AttemptedToAppendZeroBytes),
            WriteError::InvariantFailed
        );
        assert_eq!(
            WriteError::from(InternalWriteError::AttemptedToEvictZeroBytes),
            WriteError::InvariantFailed
        );
        assert_eq!(
            WriteError::from(InternalWriteError::InsufficientSpace { needed: 4, available: 2 }),
            WriteError::InvariantFailed
        );
        assert_eq!(
            WriteError::from(InternalWriteError::NoLiveRecords),
            WriteError::InvariantFailed
        );
        assert_eq!(
            WriteError::from(InternalWriteError::OffsetOutOfBounds { offset: 6, capacity: 6 }),
            WriteError::InvariantFailed
        );
        assert_eq!(
            WriteError::from(InternalWriteError::CorruptedHeader),
            WriteError::CorruptedHeader
        );
        assert_eq!(
            WriteError::from(InternalWriteError::ArithmeticOverflow),
            WriteError::ArithmeticOverflow
        );
    }
}
