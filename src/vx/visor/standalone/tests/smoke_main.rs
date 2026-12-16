// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Minimal `#![no_std]` `#![forbid(unsafe_code)]` standalone ELF-runner smoke
//! test component exercising `_start` -> `apply_self_relocs_or_trap` ->
//! `vx_vdso_init` -> `zx_cprng_draw` -> `protect_relro` -> guarded
//! ShadowCallStack -> `visor_standalone::StandaloneRuntime` -> `vx_std` heap
//! allocation -> `vx_runtime` FLS handle lookup -> `vx_std::process::exit(0)`.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use vx_runtime::{HandleInfo, take_namespace_dir, take_startup_handle};
use vx_std::boxed::Box;
use vx_std::process;
use vx_std::vec::Vec;

#[doc(hidden)]
#[inline(never)]
pub fn __vx_component_main() -> ! {
    // Exercise both FLS startup hooks (`__vx_take_startup_handle` and
    // `__vx_take_namespace_dir`).
    let _dir_req = take_startup_handle(HandleInfo::DIRECTORY_REQUEST);
    let _svc_dir = take_namespace_dir("/svc");

    // Exercise slab allocation and large guarded-VMO allocation through
    // `vx_std` -> `__vx_alloc` / `__vx_dealloc` on the standalone heap.
    let Ok(boxed) = Box::try_new(0x5658_534Du64) else {
        process::exit(10);
    };
    if *boxed != 0x5658_534Du64 {
        process::exit(11);
    }
    let Ok(mut large) = Vec::try_with_capacity(8192) else {
        process::exit(12);
    };
    if large.try_push(0x42u8).is_err() || large.len() != 1 || large[0] != 0x42u8 {
        process::exit(13);
    }
    drop(large);
    drop(boxed);

    process::exit(0)
}
