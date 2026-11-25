// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal Rust cdylib for testing `rust_driver()`.

#[unsafe(no_mangle)]
pub static __fuchsia_driver_registration__: u8 = 0;

/// Exercises the generated Rust DML metadata parser.
pub fn parse_empty(bytes: &[u8]) -> bool {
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
