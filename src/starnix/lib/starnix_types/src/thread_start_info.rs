// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use starnix_uapi::user_address::UserAddress;
use zx::sys::zx_restricted_state_t;

pub struct ThreadStartInfo {
    pub entry: UserAddress,
    pub stack: UserAddress,
    pub environ: UserAddress,
}

#[cfg(target_arch = "aarch64")]
impl From<ThreadStartInfo> for zx_restricted_state_t {
    fn from(val: ThreadStartInfo) -> Self {
        let mut reg = zx_restricted_state_t::default();
        reg.pc = val.entry.ptr() as u64;
        reg.sp = val.stack.ptr() as u64;
        reg
    }
}

#[cfg(target_arch = "riscv64")]
impl From<ThreadStartInfo> for zx_restricted_state_t {
    fn from(val: ThreadStartInfo) -> Self {
        let mut reg = zx_restricted_state_t::default();
        reg.pc = val.entry.ptr() as u64;
        reg.sp = val.stack.ptr() as u64;
        reg
    }
}

#[cfg(target_arch = "x86_64")]
impl From<ThreadStartInfo> for zx_restricted_state_t {
    fn from(val: ThreadStartInfo) -> Self {
        let mut reg = zx_restricted_state_t::default();
        reg.ip = val.entry.ptr() as u64;
        reg.rsp = val.stack.ptr() as u64;
        reg
    }
}
