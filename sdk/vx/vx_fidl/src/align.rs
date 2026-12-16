// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! 8-byte FIDL v2 alignment helper (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

/// Round `len` up to the next 8-byte FIDL v2 alignment boundary, returning
/// `None` on `usize` overflow.
#[inline(always)]
pub const fn pad8(len: usize) -> Option<usize> {
    match len.checked_add(7) {
        Some(n) => Some(n & !7usize),
        None => None,
    }
}
