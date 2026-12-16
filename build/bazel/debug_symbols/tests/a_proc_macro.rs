// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verifies at macro-expansion time that `exec`-configured Rust compiles
//! (including per-target `build_flags` slow-path targets) omit
//! `--remap-path-prefix==../..` so `file!()` stays execroot-relative, while
//! non-`exec` call sites retain execroot-relative `Span::local_file()` paths
//! alongside remapped `Span::file()` display paths.

use proc_macro::{Span, TokenStream};
use std::path::Path;

#[cfg(not(debug_symbols_test_build_flag))]
compile_error!("missing debug_symbols_test_build_flag from per-target build_flags");

/// Asserts that `file!()` inside this `exec`-configured proc-macro crate stays
/// execroot-relative (`build/bazel/debug_symbols/tests/a_proc_macro.rs`), while
/// the non-`exec` call site's `Span::file()` carries `../../` and
/// `Span::local_file()` retains the execroot-relative disk path.
#[proc_macro]
pub fn assert_exec_file_unprefixed(_input: TokenStream) -> TokenStream {
    assert_eq!(
        file!(),
        "build/bazel/debug_symbols/tests/a_proc_macro.rs",
        "exec proc-macro file!() must stay execroot-relative without ../../ or sandbox prefixes",
    );
    let call_site = Span::call_site();
    assert_eq!(
        call_site.file(),
        "../../build/bazel/debug_symbols/tests/a_rustc_main.rs",
        "non-exec call-site Span::file() must carry remapped ../../ prefix",
    );
    assert_eq!(
        call_site.local_file().as_deref(),
        Some(Path::new("build/bazel/debug_symbols/tests/a_rustc_main.rs")),
        "non-exec call-site Span::local_file() must retain execroot-relative disk path",
    );
    TokenStream::new()
}
