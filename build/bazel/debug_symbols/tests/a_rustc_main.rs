// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(not(debug_symbols_test_build_flag))]
compile_error!("missing debug_symbols_test_build_flag from per-target build_flags");

a_test_proc_macro::assert_exec_file_unprefixed!();

fn main() {
    let greeting = a_rustc_library::say_hello_from_dylib();
    let (library_file, caller_file) = a_rustc_library::library_and_caller_files();
    println!("{greeting}: file={} lib={library_file} caller={caller_file}", file!());
}
