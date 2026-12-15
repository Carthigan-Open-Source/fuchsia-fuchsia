// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// Uses std (allocation and formatting) so linking requires Rust libstd.
#[unsafe(no_mangle)]
pub extern "C" fn rustc_staticlib_dynamic_libstd_entry(value: i32) -> usize {
    format!("{value}").len()
}
