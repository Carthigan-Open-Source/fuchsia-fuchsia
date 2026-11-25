// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal Rust cdylib for testing `rust_driver()`.

#[unsafe(no_mangle)]
pub static __fuchsia_driver_registration__: u8 = 0;

/// Exercises the generated Rust DML metadata parser and structured config crate.
pub fn parse_empty(bytes: &[u8]) -> bool {
    let _ = core::mem::size_of::<test_config_driver_rust_config::Config>();
    test_driver_dml_parser_rust::TestDriverMetadata::parse_bytes(bytes).is_some()
}

#[cfg(test)]
mod tests {
    #[test]
    fn registration_symbol_is_zero() {
        assert_eq!(super::__fuchsia_driver_registration__, 0);
        assert!(!super::parse_empty(&[]));
    }
}
