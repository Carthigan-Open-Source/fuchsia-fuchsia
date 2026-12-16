// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use std::sync::Arc;

fn main() -> Result<(), Error> {
    starnix_kernel_lib::main_with_modules(Arc::new(starnix_modules::default_registry()))
}

#[cfg(test)]
mod tests {
    #[fuchsia::test]
    fn zxio_fault_catching_is_enabled() {
        type FaultableCopyFn = unsafe extern "C" fn(*mut u8, *const u8, usize, bool) -> bool;

        starnix_kernel_lib::ensure_zxio_fault_catcher_linked();
        // Verify that external C callers (such as zxio_static) resolve our strong overrides
        // rather than zxio_static's weak defaults.
        unsafe extern "C" {
            fn zxio_fault_catching_disabled() -> bool;
            fn zxio_maybe_faultable_copy(
                dest: *mut u8,
                src: *const u8,
                count: usize,
                ret_dest: bool,
            ) -> bool;
            fn zxio_default_maybe_faultable_copy(
                dest: *mut u8,
                src: *const u8,
                count: usize,
                ret_dest: bool,
            ) -> bool;
        }
        // SAFETY: `zxio_fault_catching_disabled` has no preconditions and returns a bool.
        assert!(!unsafe { zxio_fault_catching_disabled() });
        assert!(!std::ptr::fn_addr_eq(
            zxio_maybe_faultable_copy as FaultableCopyFn,
            zxio_default_maybe_faultable_copy as FaultableCopyFn,
        ));
    }
}
