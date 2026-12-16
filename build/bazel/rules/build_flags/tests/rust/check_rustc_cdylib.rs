// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(not(rustflags_work))]
compile_error!("rustflags attribute not correctly passed!");

const RUSTENV_VAL: &str = env!("RUSTENV_TEST_VAR");

unsafe extern "C" {
    fn build_flags_rust_c_helper_value() -> i32;
}

#[unsafe(no_mangle)]
pub extern "C" fn check_cdylib_c_helper_value() -> i32 {
    assert_eq!(RUSTENV_VAL, "hello_world");
    // SAFETY: The linked C test helper takes no arguments, has no preconditions
    // or side effects, and returns an i32 matching its declaration.
    unsafe { build_flags_rust_c_helper_value() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cdylib_links_c_helper() {
        assert_eq!(RUSTENV_VAL, "hello_world");
        assert_eq!(check_cdylib_c_helper_value(), 42);
    }
}
