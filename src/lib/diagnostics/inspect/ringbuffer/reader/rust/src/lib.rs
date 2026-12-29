// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Portable, zero-copy reader ([`RingBufferReader`]) for `"RB01"` Inspect ring buffers.
//!
//! This crate has no dependency on `fuchsia_inspect` and builds on both host and Fuchsia targets
//! so off-target decoders and host tools can read `"RB01"` payloads with minimal dependencies.
//! For writing ring buffers into an Inspect `BlobProperty`, see `inspect_ringbuffer`.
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

mod reader;

pub use inspect_ringbuffer_format::{
    HEADER_MAGIC, MAX_CAPACITY, MAX_RECORD_SIZE, MAX_VARINT_BYTES, RING_BUFFER_HEADER_SIZE_BYTES,
    ReadError, RingBufferHeader,
};
pub use reader::{Iter, RingBufferReader};
