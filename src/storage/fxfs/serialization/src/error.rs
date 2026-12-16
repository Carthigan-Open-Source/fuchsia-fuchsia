// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Error types for [`crate::FxfsSerialization`] serialization and deserialization.
//!
//! Both [`SerializeError`] and [`DeserializeError`] are intentionally designed as 1-byte fieldless
//! `Copy` enums rather than carrying heap-allocated strings or `anyhow::Error` payloads. Keeping
//! the error representation to a single byte allows `Result<T, DeserializeError>` for small types
//! (such as `()`, `u32`, and `u64`) to be returned directly in CPU registers without stack spills
//! or allocations on the hot deserialization path.

use thiserror::Error;

/// Errors that can occur while serializing a value into a [`crate::Writer`].
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum SerializeError {
    /// Fixed-size destination buffer does not have enough space remaining.
    #[error("Destination buffer is too small")]
    BufferTooSmall,

    /// Serialization exceeded the byte limit configured on a [`crate::LimitedWriter`].
    #[error("Exceeded maximum serialized size limit")]
    LimitExceeded,

    /// Attempted to serialize an enum variant annotated with `#[fxfs_serialize(skip)]`.
    #[error("Attempted to serialize a skipped enum variant")]
    SkippedVariant,

    /// Sequence or string length fell outside the compile-time bounds declared via
    /// `#[fxfs_serialize(min_length = ..., max_length = ...)]`.
    #[error("Value length is outside allowed bounds")]
    InvalidLength,
}

/// Errors that can occur while deserializing a value from a [`crate::Reader`].
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum DeserializeError {
    /// Input buffer ended before the value was completely read.
    #[error("Unexpected end of file/buffer")]
    UnexpectedEof,

    /// Encountered an unrecognized varint tag byte (such as `0xff`, or a tag wider than the target
    /// integer type).
    #[error("Invalid varint encoding")]
    InvalidVarint,

    /// Encountered a byte other than `0` or `1` when deserializing a `bool`.
    #[error("Invalid boolean value")]
    InvalidBool,

    /// Encountered a byte other than `0` or `1` when deserializing an `Option<T>`.
    #[error("Invalid Option tag")]
    InvalidOptionTag,

    /// Encountered an enum discriminant that does not match any variant of the target enum.
    #[error("Invalid enum discriminant")]
    InvalidEnumTag,

    /// Encountered `0` when deserializing a non-zero integer type (such as `NonZeroU64`).
    #[error("Invalid non-zero integer (was 0)")]
    InvalidNonZero,

    /// Byte sequence for a `String` was not valid UTF-8.
    #[error("Invalid UTF-8 string")]
    InvalidUtf8,

    /// Deserialized `BitVec<u32>` storage block count did not match `nbits.div_ceil(32)`, or
    /// trailing unused bits in the final `u32` block were non-zero.
    #[error("Invalid bit vector: storage length or unused bits mismatch")]
    InvalidBitVec,

    /// A decoded integer or collection length overflowed the target type or address space.
    #[error("Integer or length overflow")]
    Overflow,

    /// Attempted to deserialize an enum variant annotated with `#[fxfs_serialize(skip)]`.
    #[error("Attempted to deserialize a skipped enum variant")]
    SkippedVariant,

    /// Decoded sequence or string length fell outside the compile-time bounds declared via
    /// `#[fxfs_serialize(min_length = ..., max_length = ...)]`.
    #[error("Length is outside allowed bounds")]
    InvalidLength,
}
