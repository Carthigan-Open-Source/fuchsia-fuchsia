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

#![forbid(unsafe_code)]

// TODO(https://fxbug.dev/573704688): Remove once the varint, reader, and writer modules are added.
#[allow(dead_code)]
pub(crate) mod circular;
mod error;

pub use error::{ReadError, WriteError};
