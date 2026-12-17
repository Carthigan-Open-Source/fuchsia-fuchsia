// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Errors returned when validating or reading an `"RB01"` ring buffer snapshot.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// A circular read offset fell outside `[0, capacity)` or length exceeded `capacity`.
    #[error("circular access at offset {offset} with length {length} exceeds capacity {capacity}")]
    OffsetOutOfBounds { offset: u32, length: u32, capacity: u32 },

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
