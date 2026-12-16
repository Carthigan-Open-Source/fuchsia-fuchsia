// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Test Rust library used to verify DWARF, .rodata, and rustdoc path remapping.

/// Returns a greeting string from the test library.
#[inline(never)]
pub fn say_hello_from_dylib() -> &'static str {
    "Hello from dylib!"
}

/// Returns this library's source file path and its caller's source file path.
#[inline(never)]
#[track_caller]
pub fn library_and_caller_files() -> (&'static str, &'static str) {
    (file!(), std::panic::Location::caller().file())
}
