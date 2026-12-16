// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fast `#![no_std]` `#![forbid(unsafe_code)]` Fuchsia filesystem client
//! (`//sdk/vx/vx_fs`, Layer 4 SDK), mirroring `//src/lib/fuchsia-fs`:
//! - [`directory`]: opening entries/files, whole-file directory helpers, and
//!   non-blocking `Directory.ReadDirents` / packed dirent iteration.
//! - [`file`]: RAII [`file::File`] combining a `vx_zx::Stream` fast path with
//!   generated `fidl_fuchsia_io::FileAsyncProxy` RPCs and strict
//!   `stream`-before-`channel` drop ordering.
//! - [`node`]: awaiting `Node.OnRepresentation` over `vx_fidl_async_client`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod directory;
pub mod file;
pub mod node;
mod stream;

pub use fidl_fuchsia_io::{DirentType, Flags, SeekOrigin};

/// `fuchsia.io/MAX_TRANSFER_SIZE` (`8192` bytes).
pub const MAX_TRANSFER_SIZE: usize = fidl_fuchsia_io::MAX_TRANSFER_SIZE as usize;
