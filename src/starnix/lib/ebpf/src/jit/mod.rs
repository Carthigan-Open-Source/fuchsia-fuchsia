// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{EbpfInstruction, HelperLinkage, JitError};

#[cfg(target_arch = "aarch64")]
pub mod arm64;
#[cfg(target_arch = "aarch64")]
use arm64 as arch;

#[cfg(not(target_arch = "aarch64"))]
mod stub {
    use crate::{EbpfInstruction, HelperLinkage, JitError};

    pub const IS_SUPPORTED: bool = false;

    pub fn compile(
        _code: &[EbpfInstruction],
        _helpers: &[HelperLinkage],
        _packet_load_fn_addr: Option<u64>,
    ) -> Result<Vec<u8>, JitError> {
        Err(JitError::UnsupportedArchitecture)
    }
}
#[cfg(not(target_arch = "aarch64"))]
use stub as arch;

#[cfg(target_os = "fuchsia")]
mod fuchsia;

#[cfg(target_os = "fuchsia")]
pub use fuchsia::*;

/// Whether JIT compilation is supported on the current target architecture.
pub const IS_SUPPORTED: bool = arch::IS_SUPPORTED;

/// Entry point signature for JIT-compiled eBPF programs.
pub type JitFn =
    unsafe extern "C" fn(run_context: *mut (), r1: u64, r2: u64, r3: u64, r4: u64, r5: u64) -> u64;

/// Compiles relocated eBPF instructions into target architecture machine code.
pub fn compile(
    code: &[EbpfInstruction],
    helpers: &[HelperLinkage],
    packet_load_fn_addr: Option<u64>,
) -> Result<Vec<u8>, JitError> {
    arch::compile(code, helpers, packet_load_fn_addr)
}
