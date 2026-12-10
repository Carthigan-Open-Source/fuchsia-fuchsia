// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use beads_rust_example_lib::add;

#[unsafe(no_mangle)]
pub extern "C" fn beads_cdylib_add(a: i32, b: i32) -> i32 {
    if a == i32::MIN {
        panic!("beads_cdylib_add: invalid input");
    }
    add(a, b)
}
