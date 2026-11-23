// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Image format utilities.
//!
//! For image layout and display dimension computations (image size, plane offsets and row bytes,
//! minimum bytes per row, display rect and size, and constraints to image format), new code should
//! use the `image_format` crate (`//zircon/system/ulib/image-format/rust/fidl`) instead, which
//! shares its implementation with the C++ image-format library.

// TODO(https://fxbug.dev/585843067): Migrate remaining callers (such as display-tool) to
// `//zircon/system/ulib/image-format/rust/fidl` and delete this crate.

use anyhow::{Error, anyhow};

mod image_format;
mod linux_drm;

pub use image_format::*;
pub use linux_drm::*;

pub fn round_up_to_increment(size: usize, increment: usize) -> Result<usize, Error> {
    let spare = size % increment;
    if spare > 0 {
        size.checked_add(increment - spare).ok_or_else(|| anyhow!("Overflow when adding to size."))
    } else {
        Ok(size)
    }
}
