// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! V1 standalone process bootstrap, FLS startup context, and `HandleLinear`-safe
//! teardown (`//src/vx/visor/standalone`).
//!
//! Linked into standalone `PT_INTERP`-free binaries by `vx_rust_binary` so
//! SDK crates in `//sdk/vx/*` never depend on `//src/vx/*` and instead invoke
//! the uniform link-time C-ABI hooks:
//! - [`__vx_take_startup_handle`]
//! - [`__vx_take_namespace_dir`]
//! - [`__vx_exit`]
//!
//! # Architecture
//! - [`startup`]: `#![forbid(unsafe_code)]` [`StandaloneStartupCtx`] owning
//!   parsed `processargs` `PA_*` startup handles and namespace directory entries
//!   in RAII [`vx_zx::NullableHandle`] slots (withholding `PA_VMAR_ROOT` from
//!   component code so ambient root VMAR access is never exposed).
//! - [`runtime`]: [`StandaloneRuntime`] and [`StandaloneConfig`] composing a
//!   single-tenant [`visor_heap::Heap`] (backed by an owned `ZX_VM_COMPACT`
//!   sub-VMAR) with [`visor_abi::VisorContext`] (`VisorMode::StandaloneRoot`,
//!   `TenantId::HOST`, `hash_seed`, `heap`, `startup`), plus guarded-region
//!   storage allocation via `//src/vx/visor/region`.
//! - [`abi_exports`]: C-ABI runtime entrypoints resolving `tpidr_el0` strictly
//!   through `//src/vx/visor/abi` (zero inline `mrs`/`msr` instructions) and
//!   providing `HandleLinear`-safe teardown in [`__vx_exit`].
#![no_std]

pub mod abi_exports;
pub mod reloc;
pub mod runtime;
pub mod startup;

pub use abi_exports::{
    __vx_exit, __vx_sleep_until, __vx_take_namespace_dir, __vx_take_startup_handle,
};
pub use reloc::{
    RelocError, apply_self_relocs, apply_self_relocs_or_trap, find_relro_range, protect_relro,
};
pub use runtime::{
    DEFAULT_HASH_SEED, DEFAULT_HEAP_QUOTA_BYTES, DEFAULT_HEAP_VMAR_BYTES,
    GUARDED_SHADOW_CALL_STACK_BYTES, StandaloneConfig, StandaloneRuntime, runtime_region_bytes,
};
pub use startup::{
    BOOTSTRAP_BUF_CAP, INITIAL_BOOTSTRAP_BUF_CAP, MAX_NS_ENTRIES, MAX_NS_PATH_LEN,
    MAX_STARTUP_HANDLES, NamespaceEntry, StandaloneError, StandaloneStartupCtx, StartupHandleEntry,
};
