// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Portable `"RB01"` Inspect ring buffer wire format definitions and framing primitives.
//!
//! This crate has no dependency on `fuchsia_inspect` and builds on both host and Fuchsia targets.
//! For reading `"RB01"` payloads, see `inspect_ringbuffer_reader`; for writing ring buffers into
//! an Inspect `BlobProperty`, see `inspect_ringbuffer`.
//!
//! # Layout
//!
//! Inside a `BlobProperty` payload (after the 32-byte `"BLOB"` header stripped by Archivist):
//!
//! ```text
//! Offset 0        Offset 32                      Offset 32 + capacity
//! +---------------+------------------------------+
//! | "RB01" Header | Usable Ring Data Payload     |
//! | (32 bytes)    | (circular byte storage)      |
//! +---------------+------------------------------+
//! ```
//!
//! Records inside the usable payload are framed with a canonical unsigned LEB128 varint length
//! prefix of 1 to [`MAX_VARINT_BYTES`] bytes (up to [`MAX_RECORD_SIZE`] bytes per record),
//! followed by the record payload bytes. Zero-length records are allowed and are encoded as a
//! single `0x00` varint byte followed by zero payload bytes (for example, an all-default proto3
//! message). Both the varint length prefix and the record payload may wrap around from the end of
//! the usable payload back to offset `0`.

#![forbid(unsafe_code)]

mod circular;
mod error;
mod format;
mod varint;

pub use error::ReadError;
pub use format::{HEADER_MAGIC, MAX_CAPACITY, RING_BUFFER_HEADER_SIZE_BYTES, RingBufferHeader};
pub use varint::{MAX_RECORD_SIZE, MAX_VARINT_BYTES};

/// Internal wire-format primitives shared with `inspect_ringbuffer`,
/// `inspect_ringbuffer_reader`, and microbenchmarks.
///
/// Not part of the public API; external callers should use
/// `inspect_ringbuffer_reader::RingBufferReader` or `inspect_ringbuffer::RingBuffer`.
#[doc(hidden)]
pub mod __internal {
    pub use crate::circular::{CircularSlice, CircularSliceMut, advance_offset};
    pub use crate::error::InternalWriteError;
    pub use crate::varint::{decode_varint, encode_varint};

    use crate::error::ReadError;
    use crate::format::RingBufferHeader;

    #[inline]
    pub const fn header_new(capacity: u32) -> RingBufferHeader {
        RingBufferHeader::new(capacity)
    }

    #[inline]
    pub fn header_parse_from_prefix(
        bytes: &[u8],
    ) -> Result<(RingBufferHeader, &[u8], u32), ReadError> {
        RingBufferHeader::parse_from_prefix(bytes)
    }

    #[inline]
    pub fn header_as_bytes(header: &RingBufferHeader) -> &[u8] {
        header.as_bytes()
    }

    #[inline]
    pub fn header_validate(
        header: &RingBufferHeader,
        payload_length: usize,
    ) -> Result<u32, ReadError> {
        header.validate(payload_length)
    }

    #[inline]
    pub fn header_record_eviction(
        header: &mut RingBufferHeader,
        evicted_bytes: u32,
    ) -> Result<(u32, u32), InternalWriteError> {
        header.record_eviction(evicted_bytes)
    }

    #[inline]
    pub fn header_record_append(
        header: &mut RingBufferHeader,
        written_bytes: u32,
    ) -> Result<(), InternalWriteError> {
        header.record_append(written_bytes)
    }
}
