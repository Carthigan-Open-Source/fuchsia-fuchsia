// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

fn main() {
    assert_eq!(check_rustc_proc_macro_fast_path_lto_lib::make_string!(), "hello_world");
    assert_eq!(check_rustc_proc_macro_lib::make_string!(), "hello_world");
}
