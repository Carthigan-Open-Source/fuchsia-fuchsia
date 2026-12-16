// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Opaque `#[curry::opaque]` fiber-local storage context pointed to by `tpidr_el0`.
//!
//! All field reads, field writes, resets, and out-parameter constructors are
//! sealed behind non-inlined `#[curry::verified]` methods so FLS struct offsets
//! and 48-byte zero-stores never inline into downstream visor crates.
//!
//! # Internal `#[repr(C)]` Layout (`48` bytes, `8`-byte aligned, crate-private)
//!
//! | Offset | Size | Field        | Type        | Description |
//! |-------:|-----:|--------------|-------------|-------------|
//! | `+0`   | `1`  | `mode`       | `VisorMode` | Active execution mode (`0=Host`, `1=Guest`, `2=Standalone`) |
//! | `+1`   | `1`  | `_pad0`      | `u8`        | Explicit zero padding |
//! | `+2`   | `2`  | `tenant_id`  | `TenantId`  | Owning tenant identifier |
//! | `+4`   | `2`  | `program_id` | `ProgramId` | Static program registry identifier |
//! | `+6`   | `2`  | `fiber_id`   | `FiberId`   | Cooperative fiber identifier |
//! | `+8`   | `8`  | `hash_seed`  | `u64`       | Per-tenant/fiber hash seed (`__vx_hash_seed`) |
//! | `+16`  | `8`  | `heap`       | `*mut u8`   | Opaque pointer to active `visor_heap::Heap` |
//! | `+24`  | `8`  | `vdso`       | `*mut u8`   | Opaque pointer to active `VirtualVdsoState` |
//! | `+32`  | `8`  | `startup`    | `*mut u8`   | Opaque pointer to active `StartupCtx` |
//! | `+40`  | `8`  | `sched`      | `*mut u8`   | Opaque pointer to active `Scheduler` |

#[cfg(not(target_arch = "aarch64"))]
use core::fmt;
use core::mem::{MaybeUninit, align_of, offset_of, size_of};
use core::ptr::null_mut;

use crate::ids::{FiberId, ProgramId, TenantId, VisorMode};

/// Opaque fiber-local storage block pointed to by `tpidr_el0` while a visor
/// host, hosted guest fiber, or standalone root component is executing.
///
/// Annotated with `#[curry::opaque]`: fields are private and every accessor and
/// in-place initializer is a non-inlined `#[curry::verified]` boundary so
/// downstream visor crates never inline FLS field offsets.
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct VisorContext {
    mode: VisorMode,
    _pad0: u8,
    tenant_id: TenantId,
    program_id: ProgramId,
    fiber_id: FiberId,
    hash_seed: u64,
    heap: *mut u8,
    vdso: *mut u8,
    startup: *mut u8,
    sched: *mut u8,
}

const _: () = assert!(size_of::<VisorContext>() == 48);
const _: () = assert!(align_of::<VisorContext>() == 8);
const _: () = assert!(offset_of!(VisorContext, mode) == 0);
const _: () = assert!(offset_of!(VisorContext, _pad0) == 1);
const _: () = assert!(offset_of!(VisorContext, tenant_id) == 2);
const _: () = assert!(offset_of!(VisorContext, program_id) == 4);
const _: () = assert!(offset_of!(VisorContext, fiber_id) == 6);
const _: () = assert!(offset_of!(VisorContext, hash_seed) == 8);
const _: () = assert!(offset_of!(VisorContext, heap) == 16);
const _: () = assert!(offset_of!(VisorContext, vdso) == 24);
const _: () = assert!(offset_of!(VisorContext, startup) == 32);
const _: () = assert!(offset_of!(VisorContext, sched) == 40);

impl VisorContext {
    /// Zeroed host-mode [`VisorContext`] with null subsystem pointers and
    /// sentinel `NONE` program/fiber IDs (for `const` / static / array
    /// initializers).
    pub const EMPTY: Self = Self {
        mode: VisorMode::VisorHost,
        _pad0: 0,
        tenant_id: TenantId::HOST,
        program_id: ProgramId::NONE,
        fiber_id: FiberId::NONE,
        hash_seed: 0,
        heap: null_mut(),
        vdso: null_mut(),
        startup: null_mut(),
        sched: null_mut(),
    };

    /// Initialize an uninitialized `out` slot to [`VisorContext::EMPTY`]
    /// (`VisorMode::VisorHost`, null subsystem pointers). Non-`sret`
    /// out-parameter constructor so callers never inline 48-byte zero-stores.
    #[curry::verified]
    pub fn init_empty_uninit(out: &mut MaybeUninit<Self>) {
        out.write(Self::EMPTY);
    }

    /// Construct an empty [`VisorContext`] (`VisorMode::VisorHost`, null
    /// pointers) via [`Self::init_empty_uninit`].
    #[inline(always)]
    pub fn empty() -> Self {
        let mut out = MaybeUninit::<Self>::uninit();
        Self::init_empty_uninit(&mut out);
        // SAFETY: `init_empty_uninit` unconditionally initializes `out`.
        unsafe { out.assume_init() }
    }

    /// Initialize an uninitialized `out` slot with explicit identity and
    /// `hash_seed` and null subsystem pointers. Non-`sret` out-parameter
    /// constructor so callers never inline field offsets or zero-stores.
    #[curry::verified]
    pub fn init_uninit(
        out: &mut MaybeUninit<Self>,
        mode: VisorMode,
        tenant_id: TenantId,
        program_id: ProgramId,
        fiber_id: FiberId,
        hash_seed: u64,
    ) {
        out.write(Self {
            mode,
            _pad0: 0,
            tenant_id,
            program_id,
            fiber_id,
            hash_seed,
            heap: null_mut(),
            vdso: null_mut(),
            startup: null_mut(),
            sched: null_mut(),
        });
    }

    /// Construct a [`VisorContext`] with explicit identity and `hash_seed` and
    /// null subsystem pointers via [`Self::init_uninit`].
    #[inline(always)]
    pub fn new(
        mode: VisorMode,
        tenant_id: TenantId,
        program_id: ProgramId,
        fiber_id: FiberId,
        hash_seed: u64,
    ) -> Self {
        let mut out = MaybeUninit::<Self>::uninit();
        Self::init_uninit(&mut out, mode, tenant_id, program_id, fiber_id, hash_seed);
        // SAFETY: `init_uninit` unconditionally initializes `out`.
        unsafe { out.assume_init() }
    }

    /// Reset all fields of `self` in place back to [`VisorContext::EMPTY`].
    #[curry::verified]
    pub fn clear(&mut self) {
        self.mode = VisorMode::VisorHost;
        self._pad0 = 0;
        self.tenant_id = TenantId::HOST;
        self.program_id = ProgramId::NONE;
        self.fiber_id = FiberId::NONE;
        self.hash_seed = 0;
        self.heap = null_mut();
        self.vdso = null_mut();
        self.startup = null_mut();
        self.sched = null_mut();
    }

    /// Return the active [`VisorMode`].
    #[curry::verified]
    pub const fn mode(&self) -> VisorMode {
        self.mode
    }

    /// Set the active [`VisorMode`].
    #[curry::verified]
    pub fn set_mode(&mut self, mode: VisorMode) {
        self.mode = mode;
    }

    /// Return the owning [`TenantId`].
    #[curry::verified]
    pub const fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    /// Set the owning [`TenantId`].
    #[curry::verified]
    pub fn set_tenant_id(&mut self, tenant_id: TenantId) {
        self.tenant_id = tenant_id;
    }

    /// Return the [`ProgramId`].
    #[curry::verified]
    pub const fn program_id(&self) -> ProgramId {
        self.program_id
    }

    /// Set the [`ProgramId`].
    #[curry::verified]
    pub fn set_program_id(&mut self, program_id: ProgramId) {
        self.program_id = program_id;
    }

    /// Return the [`FiberId`].
    #[curry::verified]
    pub const fn fiber_id(&self) -> FiberId {
        self.fiber_id
    }

    /// Set the [`FiberId`].
    #[curry::verified]
    pub fn set_fiber_id(&mut self, fiber_id: FiberId) {
        self.fiber_id = fiber_id;
    }

    /// Return the per-context 64-bit hash seed.
    #[curry::verified]
    pub const fn hash_seed(&self) -> u64 {
        self.hash_seed
    }

    /// Set the per-context 64-bit hash seed.
    #[curry::verified]
    pub fn set_hash_seed(&mut self, hash_seed: u64) {
        self.hash_seed = hash_seed;
    }

    /// Return the opaque `heap` subsystem pointer.
    #[curry::verified]
    pub const fn heap(&self) -> *mut u8 {
        self.heap
    }

    /// Set the opaque `heap` subsystem pointer.
    #[curry::verified]
    pub fn set_heap(&mut self, heap: *mut u8) {
        self.heap = heap;
    }

    /// Return the `heap` subsystem pointer cast to `*mut T` via [`Self::heap`].
    #[inline(always)]
    pub const fn heap_as<T>(&self) -> *mut T {
        self.heap().cast::<T>()
    }

    /// Set the `heap` subsystem pointer from a typed `*mut T` via [`Self::set_heap`].
    #[inline(always)]
    pub fn set_heap_typed<T>(&mut self, heap: *mut T) {
        self.set_heap(heap.cast::<u8>());
    }

    /// Return the opaque `vdso` subsystem pointer.
    #[curry::verified]
    pub const fn vdso(&self) -> *mut u8 {
        self.vdso
    }

    /// Set the opaque `vdso` subsystem pointer.
    #[curry::verified]
    pub fn set_vdso(&mut self, vdso: *mut u8) {
        self.vdso = vdso;
    }

    /// Return the `vdso` subsystem pointer cast to `*mut T` via [`Self::vdso`].
    #[inline(always)]
    pub const fn vdso_as<T>(&self) -> *mut T {
        self.vdso().cast::<T>()
    }

    /// Set the `vdso` subsystem pointer from a typed `*mut T` via [`Self::set_vdso`].
    #[inline(always)]
    pub fn set_vdso_typed<T>(&mut self, vdso: *mut T) {
        self.set_vdso(vdso.cast::<u8>());
    }

    /// Return the opaque `startup` subsystem pointer.
    #[curry::verified]
    pub const fn startup(&self) -> *mut u8 {
        self.startup
    }

    /// Set the opaque `startup` subsystem pointer.
    #[curry::verified]
    pub fn set_startup(&mut self, startup: *mut u8) {
        self.startup = startup;
    }

    /// Return the `startup` subsystem pointer cast to `*mut T` via [`Self::startup`].
    #[inline(always)]
    pub const fn startup_as<T>(&self) -> *mut T {
        self.startup().cast::<T>()
    }

    /// Set the `startup` subsystem pointer from a typed `*mut T` via [`Self::set_startup`].
    #[inline(always)]
    pub fn set_startup_typed<T>(&mut self, startup: *mut T) {
        self.set_startup(startup.cast::<u8>());
    }

    /// Return the opaque `sched` subsystem pointer.
    #[curry::verified]
    pub const fn sched(&self) -> *mut u8 {
        self.sched
    }

    /// Set the opaque `sched` subsystem pointer.
    #[curry::verified]
    pub fn set_sched(&mut self, sched: *mut u8) {
        self.sched = sched;
    }

    /// Return the `sched` subsystem pointer cast to `*mut T` via [`Self::sched`].
    #[inline(always)]
    pub const fn sched_as<T>(&self) -> *mut T {
        self.sched().cast::<T>()
    }

    /// Set the `sched` subsystem pointer from a typed `*mut T` via [`Self::set_sched`].
    #[inline(always)]
    pub fn set_sched_typed<T>(&mut self, sched: *mut T) {
        self.set_sched(sched.cast::<u8>());
    }
}

impl Default for VisorContext {
    #[inline(always)]
    fn default() -> Self {
        Self::empty()
    }
}

#[cfg(not(target_arch = "aarch64"))]
impl fmt::Debug for VisorContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VisorContext")
            .field("mode", &self.mode)
            .field("tenant_id", &self.tenant_id)
            .field("program_id", &self.program_id)
            .field("fiber_id", &self.fiber_id)
            .field("hash_seed", &self.hash_seed)
            .field("heap", &self.heap)
            .field("vdso", &self.vdso)
            .field("startup", &self.startup)
            .field("sched", &self.sched)
            .finish()
    }
}
