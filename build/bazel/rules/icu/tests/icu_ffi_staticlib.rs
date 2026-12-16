// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Test `icu_rustc_staticlib` exercising `RUST_ICU_MAJOR_VERSION_NUMBER` and `rust_icu_uloc`.

use std::convert::TryFrom;

#[unsafe(no_mangle)]
pub extern "C" fn icu_test_ffi_major_version() -> u32 {
    env!("RUST_ICU_MAJOR_VERSION_NUMBER").parse::<u32>().unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn icu_test_ffi_uloc_canonical_ok() -> bool {
    match rust_icu_uloc::ULoc::try_from("en-US") {
        Ok(loc) => loc.label() == "en_US",
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_helpers_work() {
        assert!(icu_test_ffi_major_version() >= 70);
        assert!(icu_test_ffi_uloc_canonical_ok());
    }
}
