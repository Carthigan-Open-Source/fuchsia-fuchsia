// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Wire format, framing, and circular-buffer primitives for the Inspect `"RB01"` binary ring
//! buffer stored inside an Inspect `BlobProperty`.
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

// TODO(https://fxbug.dev/573704688): Remove once the reader and writer modules are added.
#[allow(dead_code)]
pub(crate) mod circular;
mod error;
mod format;
// TODO(https://fxbug.dev/573704688): Remove once the reader and writer modules are added.
#[allow(dead_code)]
pub(crate) mod varint;

pub use error::{ReadError, WriteError};
pub use format::{HEADER_MAGIC, HEADER_SIZE, MAX_CAPACITY, RingBufferHeader};
pub use varint::{MAX_RECORD_SIZE, MAX_VARINT_BYTES};

/// Internal helpers exposed solely for benchmarks (not part of the public API).
#[doc(hidden)]
pub mod __bench {
    pub use crate::circular::CircularSlice;
    pub use crate::varint::{decode_varint, encode_varint};
}
