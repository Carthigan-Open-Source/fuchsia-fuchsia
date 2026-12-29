// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Writer ([`RingBuffer`]) for the Inspect `"RB01"` binary ring buffer stored inside an Inspect
//! `BlobProperty`.
//!
//! This crate intentionally exposes only the writer API and shared wire-format constants/header
//! metadata ([`RingBuffer`], [`WriteError`], [`ReadError`], [`RingBufferHeader`], and format
//! constants). For reading or decoding `"RB01"` ring buffers (for example in host tools or tests
//! without depending on `fuchsia_inspect`), use `inspect_ringbuffer_reader::RingBufferReader`.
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

mod error;
mod writer;

pub use error::WriteError;
pub use inspect_ringbuffer_format::{
    HEADER_MAGIC, MAX_CAPACITY, MAX_RECORD_SIZE, MAX_VARINT_BYTES, RING_BUFFER_HEADER_SIZE_BYTES,
    ReadError, RingBufferHeader,
};
pub use writer::RingBuffer;
