// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Test `icu_rustc_library` exercising `//third_party/rust_crates/compat/icu:*`.

use std::convert::TryFrom;

pub fn major_version_from_env() -> u32 {
    env!("RUST_ICU_MAJOR_VERSION_NUMBER").parse::<u32>().expect("valid major version")
}

pub fn normalize_locale(tag: &str) -> Result<String, rust_icu_common::Error> {
    let loc = rust_icu_uloc::ULoc::try_from(tag)?;
    Ok(loc.label().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_locale_and_sets_version() {
        assert!(major_version_from_env() >= 70);
        assert_eq!(normalize_locale("fr-CA").expect("fr-CA"), "fr_CA");
    }
}
