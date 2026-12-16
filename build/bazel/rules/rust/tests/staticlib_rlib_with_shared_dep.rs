// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

unsafe extern "C" {
    // Defined in staticlib_shared_dep.cc, linked as a shared library.
    fn rustc_staticlib_test_shared_helper() -> i32;
}

pub fn call_shared_helper() -> i32 {
    // SAFETY: The C function takes no arguments and has no side effects.
    unsafe { rustc_staticlib_test_shared_helper() }
}
