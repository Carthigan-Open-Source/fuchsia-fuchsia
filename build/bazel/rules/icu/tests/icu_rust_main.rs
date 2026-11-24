// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Test `icu_rustc_binary` entrypoint.

fn main() {
    let normalized = test_icu_rust_lib::normalize_locale("en-GB").expect("en-GB");
    assert_eq!(normalized, "en_GB");
    assert!(test_icu_rust_lib::major_version_from_env() >= 70);
}
