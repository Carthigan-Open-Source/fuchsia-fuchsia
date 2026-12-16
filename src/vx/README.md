# VX Runtime Components

This directory contains runtime implementation crates for VX (`#![no_std]`
Fuchsia components):

* `//src/vx/visor/abi`: Visor identity types (`TenantId`, `ProgramId`,
  `FiberId`), `VisorMode`, `VisorContext`, and `tpidr_el0` fiber-local storage
  accessors.
* `//src/vx/visor/region`: Runtime-page-size-aware guarded Zircon VMO/VMAR
  region allocation (`GuardedRegion`).
* `//src/vx/visor/heap`: `#![no_std]` multi-tenant segregated slab and guarded
  large-VMO allocator exporting `__vx_alloc`, `__vx_dealloc`, and
  `__vx_hash_seed`.
* `//src/vx/visor/standalone`: Standalone `PT_INTERP`-free process bootstrap
  and FLS startup context (`StandaloneRuntime`) exporting
  `__vx_take_startup_handle`, `__vx_take_namespace_dir`, `__vx_exit`, and
  `__vx_sleep_until` for `//sdk/vx/vx_runtime` and `//sdk/vx/vx_std::process`.
