// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verification-friendly `#![no_std]` `#![forbid(unsafe_code)]` Fuchsia VFS
//! path validation, channel rights enforcement, and `fuchsia.io/Directory.Open`
//! reading/decoding layered directly over build-time generated
//! `fidl_fuchsia_io` bindings.
//!
//! Pure VFS layer: zero executor, `processargs`, `PA_DIRECTORY_REQUEST`, or
//! component-service routing dependencies.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod open;
mod path;

pub use open::{ReadOpen, ReadOpenStatus, VfsOpen, decode_open, read_open, read_open_into};
pub use path::{check_channel_rights, is_valid_canonical_path};
