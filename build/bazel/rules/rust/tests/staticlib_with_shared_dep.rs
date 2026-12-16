// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[unsafe(no_mangle)]
pub extern "C" fn rustc_staticlib_test_entry() -> i32 {
    staticlib_rlib_with_shared_dep::call_shared_helper()
}
