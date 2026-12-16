// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal `vx_std` stand-in for `entry_termination_test`.
#![forbid(unsafe_code)]

/// Panic payload carrying the exit code passed to `vx_std::process::exit`.
pub struct MockExit(pub i32);

pub mod process {
    /// Terminate the test entrypoint by unwinding with [`super::MockExit`].
    pub fn exit(code: i32) -> ! {
        std::panic::panic_any(super::MockExit(code))
    }
}
