// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Standalone runtime lifecycle: single-tenant [`visor_heap::Heap`] +
//! [`visor_abi::VisorContext`] (`VisorMode::StandaloneRoot`, `TenantId(0)`) +
//! `visor_region` guarded storage and `HandleLinear`-safe teardown.

use core::mem::{align_of, size_of};
use core::ptr::{addr_of_mut, null_mut};

use visor_abi::{
    FiberId, ProgramId, TenantId, VisorContext, VisorMode, current_context, set_current_context,
};
use visor_heap::{FALLBACK_HASH_SEED, Heap};
use visor_region::{MAX_PAGE_SIZE, alloc_guarded_region, free_region};
use vx_zx::{Channel, NullableHandle, Rights, Vmar, VmarFlags, system_get_page_size};

use crate::reloc::protect_relro;
use crate::startup::{
    INITIAL_BOOTSTRAP_BUF_CAP, MAX_STARTUP_HANDLES, StandaloneError, StandaloneStartupCtx,
    extract_root_vmar_from_bootstrap, read_bootstrap_channel,
};

/// Default virtual address span reserved for the standalone compact heap
/// sub-VMAR (`16 MiB`).
pub const DEFAULT_HEAP_VMAR_BYTES: usize = 16 * 1024 * 1024;

/// Default single-tenant heap byte quota (`8 MiB`) for `TenantId(0)`.
///
/// Note that [`visor_heap::Heap`] has fixed out-of-band descriptor pools
/// ([`visor_heap::MAX_SLABS`] = 256 pages, [`visor_heap::MAX_LARGE_ALLOCS`] = 64
/// large mappings), so small-object storage is bounded by
/// `min(DEFAULT_HEAP_QUOTA_BYTES, MAX_SLABS * page_size)` while large
/// allocations may use up to the full quota.
pub const DEFAULT_HEAP_QUOTA_BYTES: usize = 8 * 1024 * 1024;

/// Default per-process 64-bit hash seed when no entropy seed is supplied.
/// Production `_start` shims override this with entropy from
/// [`vx_zx::cprng_draw`].
pub const DEFAULT_HASH_SEED: u64 = FALLBACK_HASH_SEED;

/// Usable byte size (`16 KiB`, 2,048 AArch64 call frames) of the guarded
/// ShadowCallStack allocated inside a dedicated guard-page child VMAR during
/// [`StandaloneRuntime::bootstrap_for_entry`].
pub const GUARDED_SHADOW_CALL_STACK_BYTES: usize = 16 * 1024;

/// Configuration parameters for bootstrapping a [`StandaloneRuntime`].
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub struct StandaloneConfig {
    /// Size in bytes of the `ZX_VM_COMPACT` sub-VMAR allocated for the heap.
    pub heap_vmar_bytes: usize,
    /// Hard byte quota enforced for `TenantId::HOST` (`TenantId(0)`).
    pub heap_quota_bytes: usize,
    /// 64-bit per-process hash seed exposed via `__vx_hash_seed`.
    pub hash_seed: u64,
}

impl StandaloneConfig {
    /// Default standalone runtime configuration (`16 MiB` compact VMAR,
    /// `8 MiB` heap quota, default non-zero hash seed).
    pub const DEFAULT: Self = Self {
        heap_vmar_bytes: DEFAULT_HEAP_VMAR_BYTES,
        heap_quota_bytes: DEFAULT_HEAP_QUOTA_BYTES,
        hash_seed: DEFAULT_HASH_SEED,
    };
}

impl Default for StandaloneConfig {
    #[inline(always)]
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Compute the runtime-page-aligned byte size required to host a
/// [`StandaloneRuntime`] inside a `visor_region` guarded region.
#[curry::verified]
pub fn runtime_region_bytes(page_size: usize) -> Option<usize> {
    if page_size == 0 || (page_size & (page_size - 1)) != 0 || page_size > MAX_PAGE_SIZE {
        return None;
    }
    let raw = size_of::<StandaloneRuntime>();
    let mask = page_size - 1;
    let rounded = (raw.checked_add(mask)?) & !mask;
    if rounded == 0 { None } else { Some(rounded) }
}

/// Destroy and close `vmar` iff it is valid.
///
/// # Safety
///
/// Caller guarantees no live references, stack frames, or executing code reside
/// inside `vmar` (e.g., `visor_heap::Heap::destroy` has already unmapped every
/// slab and large guarded VMO).
#[curry::verified]
pub(crate) unsafe fn destroy_and_close_vmar(vmar: Vmar) {
    if !vmar.is_invalid() {
        // SAFETY: Caller guarantees `vmar` contains no live mappings or active code/stack.
        let _ = unsafe { vmar.destroy() };
        drop(vmar);
    }
}

/// Owning container for a standalone `PT_INTERP`-free process's FLS runtime:
/// - [`VisorContext`] (`VisorMode::StandaloneRoot`, `TenantId::HOST`)
/// - [`StandaloneStartupCtx`] (parsed `PA_*` handles + namespace entries +
///   optional owned compact sub-VMAR handle)
/// - Single-tenant [`visor_heap::Heap`]
///
/// # Placement & Safety Invariants
/// - Because [`Heap`] is ~13.8 KiB, production `_start` entrypoints allocate
///   [`StandaloneRuntime`] inside a guarded VMO region rather than on the
///   initial `_start` stack (`vx_rust_binary` links with `-z stack-size=65536`).
///   [`StandaloneRuntime::bootstrap_for_entry`] reads the bootstrap channel
///   (up to 4 KiB) on the initial stack, protects `PT_GNU_RELRO` read-only,
///   allocates a guarded 16 KiB ShadowCallStack and a guarded
///   [`StandaloneRuntime`] region from `PA_VMAR_ROOT`, initializes
///   [`StandaloneRuntime`] in place, drops `PA_VMAR_ROOT`, and installs
///   `tpidr_el0`.
/// - Neither [`StandaloneRuntime`] itself nor any active call stack may reside
///   inside the compact heap sub-VMAR (i.e., never allocated via `__vx_alloc`),
///   ensuring `heap.destroy()` and `zx_vmar_destroy` on teardown never unmap
///   live runtime state or active stack frames.
#[curry::opaque(drop = Self::teardown)]
#[repr(C)]
pub struct StandaloneRuntime {
    ctx: VisorContext,
    // Kept in `ManuallyDrop` directly rather than `#[owned]` (and torn down in
    // place by `Self::teardown`) so generated `sealed_drop` does not move
    // ~15 KiB of `StandaloneStartupCtx` + `Heap` through `core::mem::take` on
    // the 64 KiB initial stack.
    startup: core::mem::ManuallyDrop<StandaloneStartupCtx>,
    heap: core::mem::ManuallyDrop<Heap>,
}

const _: () = assert!(align_of::<StandaloneRuntime>() >= align_of::<VisorContext>());
const _: () = assert!(align_of::<StandaloneRuntime>() >= align_of::<Heap>());

impl StandaloneRuntime {
    /// Construct an uninitialized [`StandaloneRuntime`] shell for in-place
    /// initialization.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            ctx: VisorContext::EMPTY,
            startup: core::mem::ManuallyDrop::new(StandaloneStartupCtx::empty()),
            heap: core::mem::ManuallyDrop::new(Heap::empty()),
        }
    }

    /// Return `true` iff this runtime is currently initialized in
    /// [`VisorMode::StandaloneRoot`].
    #[curry::verified]
    pub fn is_initialized(&self) -> bool {
        self.ctx.mode().is_standalone()
    }

    /// Borrow the underlying [`VisorContext`].
    #[curry::verified]
    pub fn context(&self) -> &VisorContext {
        &self.ctx
    }

    /// Borrow the [`StandaloneStartupCtx`].
    #[curry::verified]
    pub fn startup(&self) -> &StandaloneStartupCtx {
        &self.startup
    }

    /// Mutably borrow the [`StandaloneStartupCtx`].
    #[curry::verified]
    pub fn startup_mut(&mut self) -> &mut StandaloneStartupCtx {
        &mut self.startup
    }

    /// Borrow the single-tenant [`Heap`].
    #[curry::verified]
    pub fn heap(&self) -> &Heap {
        &self.heap
    }

    /// Mutably borrow the single-tenant [`Heap`].
    #[curry::verified]
    pub fn heap_mut(&mut self) -> &mut Heap {
        &mut self.heap
    }

    /// Initialize `self.heap` with `compact_vmar` (recording `owned_vmar` for
    /// `zx_vmar_destroy` on teardown), register `TenantId::HOST`, and populate
    /// `self.ctx` metadata without touching `tpidr_el0`.
    #[curry::verified]
    fn init_heap_and_ctx(
        &mut self,
        compact_vmar: Vmar,
        owned_vmar: Vmar,
        config: StandaloneConfig,
    ) -> Result<(), StandaloneError> {
        if self.heap.init_with_vmar(compact_vmar).is_err() {
            // SAFETY: Heap failed to initialize; no live mappings exist in `owned_vmar`.
            unsafe { destroy_and_close_vmar(owned_vmar) };
            return Err(StandaloneError::HeapInitFailed);
        }
        if self.heap.register_tenant(TenantId::HOST, config.heap_quota_bytes).is_err() {
            let _ = self.heap.destroy();
            // SAFETY: `heap.destroy()` released all mappings in `owned_vmar`.
            unsafe { destroy_and_close_vmar(owned_vmar) };
            return Err(StandaloneError::HeapInitFailed);
        }
        self.startup.set_owned_heap_vmar(owned_vmar);
        self.ctx = VisorContext::new(
            VisorMode::StandaloneRoot,
            TenantId::HOST,
            ProgramId::NONE,
            FiberId::NONE,
            config.hash_seed,
        );
        Ok(())
    }

    /// Allocate a `ZX_VM_COMPACT` sub-VMAR inside `vmar_root`, duplicate its
    /// handle so teardown can destroy the sub-VMAR cleanly, and initialize the
    /// single-tenant heap and [`VisorContext`].
    #[curry::verified]
    fn init_heap_from_root_vmar(
        &mut self,
        vmar_root: &Vmar,
        config: StandaloneConfig,
    ) -> Result<(), StandaloneError> {
        let flags = VmarFlags::COMPACT | VmarFlags::CAN_MAP_READ | VmarFlags::CAN_MAP_WRITE;
        let Ok((compact_vmar, _base)) = vmar_root.allocate(0, config.heap_vmar_bytes, flags) else {
            return Err(StandaloneError::ZirconError);
        };
        let Ok(owned_vmar) = compact_vmar.duplicate(Rights::SAME_RIGHTS) else {
            // SAFETY: Freshly allocated `compact_vmar` contains zero mappings.
            unsafe { destroy_and_close_vmar(compact_vmar) };
            return Err(StandaloneError::ZirconError);
        };
        self.init_heap_and_ctx(compact_vmar, owned_vmar, config)
    }

    /// Bootstrap `self` in place from a `processargs` `bootstrap` channel using
    /// caller-provided scratch buffer `buf` (up to [`crate::BOOTSTRAP_BUF_CAP`]
    /// = 4 KiB, ideal when running on a guarded stack):
    /// 1. Reads and closes `bootstrap` unconditionally via RAII.
    /// 2. Parses all `PA_*` handles and `PA_NS_DIR` namespace entries into
    ///    `self.startup` while extracting `PA_VMAR_ROOT` privately.
    /// 3. Allocates a `ZX_VM_COMPACT` sub-VMAR from `PA_VMAR_ROOT`, drops
    ///    `PA_VMAR_ROOT` immediately, initializes `visor_heap::Heap` for
    ///    `TenantId::HOST`, and populates `VisorContext` (`StandaloneRoot`).
    ///
    /// On any error, drains all startup handles and destroys/closes all created
    /// VMARs so zero handles or mappings leak.
    #[curry::verified]
    pub fn init_from_bootstrap_with_buf(
        &mut self,
        bootstrap: Channel,
        buf: &mut [u8],
        config: StandaloneConfig,
    ) -> Result<(), StandaloneError> {
        if self.is_initialized() {
            return Err(StandaloneError::BadState);
        }
        if config.heap_vmar_bytes == 0 || config.heap_quota_bytes == 0 {
            return Err(StandaloneError::InvalidConfig);
        }
        let mut vmar_root = Vmar::invalid();
        self.startup.parse_bootstrap_channel_with_buf(bootstrap, buf, &mut vmar_root)?;
        if vmar_root.is_invalid() {
            self.startup.drain_handles();
            return Err(StandaloneError::MissingRootVmar);
        }
        let res = self.init_heap_from_root_vmar(&vmar_root, config);
        drop(vmar_root);
        if let Err(err) = res {
            self.startup.drain_handles();
            return Err(err);
        }
        Ok(())
    }

    /// Bootstrap `self` in place from a `processargs` `bootstrap` channel using
    /// a bounded [`INITIAL_BOOTSTRAP_BUF_CAP`]-byte stack scratch buffer.
    ///
    /// Call [`StandaloneRuntime::install_fls`] (or [`Self::install_fls_ptr`])
    /// once `self` is pinned at its stable address to publish `self` into
    /// `tpidr_el0`.
    #[curry::verified]
    pub fn init_from_bootstrap(
        &mut self,
        bootstrap: Channel,
        config: StandaloneConfig,
    ) -> Result<(), StandaloneError> {
        let mut buf = [0u8; INITIAL_BOOTSTRAP_BUF_CAP];
        self.init_from_bootstrap_with_buf(bootstrap, &mut buf, config)
    }

    /// Phase-2 helper for [`Self::bootstrap_into_guarded_region`]: allocate a
    /// guarded runtime region inside `vmar_root`, parse remaining bootstrap
    /// handles into it in place, initialize the compact heap sub-VMAR and
    /// [`VisorContext`], and install `tpidr_el0` -- rolling back every mapping
    /// and handle on any error.
    #[curry::verified]
    fn finish_bootstrap_in_guarded_region(
        vmar_root: &Vmar,
        msg: &[u8],
        handles: &mut [NullableHandle; MAX_STARTUP_HANDLES],
        nhandles: usize,
        config: StandaloneConfig,
        out_ptr: &mut *mut Self,
        out_len: &mut usize,
    ) -> Result<(), StandaloneError> {
        let mut rt_ptr: *mut Self = null_mut();
        let mut rt_len: usize = 0;
        Self::alloc_in_guarded_region(vmar_root, &mut rt_ptr, &mut rt_len)?;
        // SAFETY: `alloc_in_guarded_region` returned a freshly zeroed, aligned,
        // exclusively owned `StandaloneRuntime` backing region.
        let parse_res = unsafe {
            let mut unused_root = Vmar::invalid();
            (*rt_ptr).startup.parse_bootstrap_message(msg, handles, nhandles, &mut unused_root)
        };
        if let Err(err) = parse_res {
            // SAFETY: Rolling back the freshly allocated guarded region on error.
            let _ = unsafe { Self::free_guarded_region(vmar_root, rt_ptr, rt_len) };
            return Err(err);
        }
        // SAFETY: `rt_ptr` is exclusively owned and not yet exposed in FLS.
        if let Err(err) = unsafe { (*rt_ptr).init_heap_from_root_vmar(vmar_root, config) } {
            // SAFETY: Rolling back the freshly allocated guarded region on error.
            let _ = unsafe { Self::free_guarded_region(vmar_root, rt_ptr, rt_len) };
            return Err(err);
        }
        // SAFETY: `rt_ptr` lives in a pinned guarded VMO region that will not move.
        if let Err(err) = unsafe { Self::install_fls_ptr(rt_ptr) } {
            // SAFETY: Rolling back the freshly allocated guarded region on error.
            let _ = unsafe { Self::free_guarded_region(vmar_root, rt_ptr, rt_len) };
            return Err(err);
        }
        *out_ptr = rt_ptr;
        *out_len = rt_len;
        Ok(())
    }

    /// Inner two-phase helper using caller-owned `buf` and `handles` scratch
    /// buffers (keeping each verified function well under 80 instructions).
    #[curry::verified]
    fn bootstrap_with_scratch(
        bootstrap: Channel,
        buf: &mut [u8],
        handles: &mut [NullableHandle; MAX_STARTUP_HANDLES],
        config: StandaloneConfig,
        out_ptr: &mut *mut Self,
        out_len: &mut usize,
    ) -> Result<(), StandaloneError> {
        let mut nbytes: usize = 0;
        let mut nhandles: usize = 0;
        read_bootstrap_channel(bootstrap, buf, handles, &mut nbytes, &mut nhandles)?;
        let Some(msg) = buf.get(..nbytes) else {
            return Err(StandaloneError::InvalidBootstrap);
        };
        let mut vmar_root = Vmar::invalid();
        extract_root_vmar_from_bootstrap(msg, handles, nhandles, &mut vmar_root)?;
        Self::finish_bootstrap_in_guarded_region(
            &vmar_root, msg, handles, nhandles, config, out_ptr, out_len,
        )
    }

    /// Two-phase standalone bootstrap using caller-provided scratch buffer `buf`
    /// (up to [`crate::BOOTSTRAP_BUF_CAP`] = 4 KiB):
    /// 1. Reads and closes `bootstrap` into `buf` and extracts `PA_VMAR_ROOT`.
    /// 2. Allocates a guarded [`StandaloneRuntime`] region inside
    ///    `PA_VMAR_ROOT` via `//src/vx/visor/region`, parses all remaining
    ///    startup handles and namespace entries in place, initializes the
    ///    single-tenant `ZX_VM_COMPACT` heap and `StandaloneRoot`
    ///    [`VisorContext`], installs `tpidr_el0`, and immediately closes
    ///    `PA_VMAR_ROOT`.
    ///
    /// On any error (including an already-installed `tpidr_el0`), closes every
    /// handle and unmaps every allocated region so zero resources leak.
    #[curry::verified]
    pub fn bootstrap_with_buf_into_guarded_region(
        bootstrap: Channel,
        buf: &mut [u8],
        config: StandaloneConfig,
        out_ptr: &mut *mut Self,
        out_len: &mut usize,
    ) -> Result<(), StandaloneError> {
        *out_ptr = null_mut();
        *out_len = 0;
        if !current_context().is_null() {
            return Err(StandaloneError::BadState);
        }
        if config.heap_vmar_bytes == 0 || config.heap_quota_bytes == 0 {
            return Err(StandaloneError::InvalidConfig);
        }
        let mut handles = [const { NullableHandle::invalid() }; MAX_STARTUP_HANDLES];
        Self::bootstrap_with_scratch(bootstrap, buf, &mut handles, config, out_ptr, out_len)
    }

    /// Production two-phase standalone `_start` bootstrap on the initial stack
    /// (`INITIAL_BOOTSTRAP_BUF_CAP` = 4 KiB scratch buffer on `vx_rust_binary`'s
    /// 64 KiB `-z stack-size=65536` stack), breaking the initial-stack
    /// circularity without requiring any caller-supplied outer VMAR.
    #[curry::verified]
    pub fn bootstrap_into_guarded_region(
        bootstrap: Channel,
        config: StandaloneConfig,
        out_ptr: &mut *mut Self,
        out_len: &mut usize,
    ) -> Result<(), StandaloneError> {
        let mut buf = [0u8; INITIAL_BOOTSTRAP_BUF_CAP];
        Self::bootstrap_with_buf_into_guarded_region(bootstrap, &mut buf, config, out_ptr, out_len)
    }

    /// Full standalone `_start` bootstrap executed before dropping `PA_VMAR_ROOT`:
    /// 1. Reads the `processargs` bootstrap message (up to 4 KiB) and extracts
    ///    `PA_VMAR_ROOT`.
    /// 2. Re-protects `PT_GNU_RELRO` as read-only via `zx_vmar_protect` (when
    ///    `load_bias != 0`).
    /// 3. Allocates a guarded [`GUARDED_SHADOW_CALL_STACK_BYTES`] (16 KiB)
    ///    ShadowCallStack mapping flanked by kernel-enforced unmapped guard
    ///    pages, writing its usable base address to `out_scs_base`.
    /// 4. Allocates and initializes [`StandaloneRuntime`] in a guarded region,
    ///    installs `tpidr_el0`, and closes `PA_VMAR_ROOT`.
    ///
    /// Rolls back the guarded ShadowCallStack mapping and all handles on error.
    ///
    /// # Safety
    ///
    /// When `load_bias != 0`, `load_bias` must point to the running image's
    /// mapped ELF64 header after [`crate::apply_self_relocs`] has completed.
    #[curry::verified]
    pub unsafe fn bootstrap_for_entry(
        bootstrap: Channel,
        load_bias: usize,
        config: StandaloneConfig,
        out_scs_base: &mut usize,
    ) -> Result<(*mut Self, usize), StandaloneError> {
        *out_scs_base = 0;
        if !current_context().is_null() {
            return Err(StandaloneError::BadState);
        }
        if config.heap_vmar_bytes == 0 || config.heap_quota_bytes == 0 {
            return Err(StandaloneError::InvalidConfig);
        }
        let mut buf = [0u8; INITIAL_BOOTSTRAP_BUF_CAP];
        let mut handles = [const { NullableHandle::invalid() }; MAX_STARTUP_HANDLES];
        let mut nbytes: usize = 0;
        let mut nhandles: usize = 0;
        read_bootstrap_channel(bootstrap, &mut buf, &mut handles, &mut nbytes, &mut nhandles)?;
        let Some(msg) = buf.get(..nbytes) else {
            return Err(StandaloneError::InvalidBootstrap);
        };
        let mut vmar_root = Vmar::invalid();
        extract_root_vmar_from_bootstrap(msg, &mut handles, nhandles, &mut vmar_root)?;

        let ps = system_get_page_size();
        if ps == 0 || (ps & (ps - 1)) != 0 || ps > MAX_PAGE_SIZE {
            return Err(StandaloneError::InvalidConfig);
        }

        if load_bias != 0 {
            // SAFETY: Caller guarantees `load_bias` points to the mapped ELF64
            // header and self-relocation has already completed.
            if unsafe { protect_relro(&vmar_root, load_bias, ps) }.is_err() {
                return Err(StandaloneError::ZirconError);
            }
        }

        let scs_bytes =
            if GUARDED_SHADOW_CALL_STACK_BYTES < ps { ps } else { GUARDED_SHADOW_CALL_STACK_BYTES };
        let scs_base = match alloc_guarded_region(&vmar_root, scs_bytes) {
            Ok(base) => base,
            Err(_) => return Err(StandaloneError::ZirconError),
        };

        let mut rt_ptr: *mut Self = null_mut();
        let mut rt_len: usize = 0;
        if let Err(err) = Self::finish_bootstrap_in_guarded_region(
            &vmar_root,
            msg,
            &mut handles,
            nhandles,
            config,
            &mut rt_ptr,
            &mut rt_len,
        ) {
            // SAFETY: `scs_base` was freshly allocated above and is not yet active in `x18`.
            let _ = unsafe { free_region(&vmar_root, scs_base, scs_bytes) };
            return Err(err);
        }

        *out_scs_base = scs_base;
        Ok((rt_ptr, rt_len))
    }

    /// Ergonomic wrapper around [`Self::bootstrap_into_guarded_region`]
    /// returning `(runtime_ptr, region_bytes)`.
    #[inline(always)]
    pub fn bootstrap(
        bootstrap: Channel,
        config: StandaloneConfig,
    ) -> Result<(*mut Self, usize), StandaloneError> {
        let mut ptr: *mut Self = null_mut();
        let mut len: usize = 0;
        Self::bootstrap_into_guarded_region(bootstrap, config, &mut ptr, &mut len)?;
        Ok((ptr, len))
    }

    /// Initialize `self` with an explicit backing `compact_vmar` without
    /// reading a `processargs` bootstrap channel (preserving any handles
    /// already staged in `self.startup`).
    ///
    /// When `owns_vmar` is `true`, teardown invokes `zx_vmar_destroy` on
    /// `compact_vmar` after `heap.destroy()`. When `false`, teardown only
    /// unmaps slabs/large allocations and closes the heap's VMAR handle.
    #[curry::verified]
    pub fn init_with_vmar(
        &mut self,
        compact_vmar: Vmar,
        owns_vmar: bool,
        config: StandaloneConfig,
    ) -> Result<(), StandaloneError> {
        if self.is_initialized() {
            return Err(StandaloneError::BadState);
        }
        if compact_vmar.is_invalid() || config.heap_quota_bytes == 0 {
            return Err(StandaloneError::InvalidConfig);
        }
        let owned_vmar = if owns_vmar {
            match compact_vmar.duplicate(Rights::SAME_RIGHTS) {
                Ok(dup) => dup,
                Err(_) => {
                    // SAFETY: Caller transferred ownership (`owns_vmar = true`) of an
                    // unused VMAR; destroy & close it cleanly on rollback.
                    unsafe { destroy_and_close_vmar(compact_vmar) };
                    return Err(StandaloneError::ZirconError);
                }
            }
        } else {
            Vmar::invalid()
        };
        self.init_heap_and_ctx(compact_vmar, owned_vmar, config)
    }

    /// Wire `ctx`'s `heap` and `startup` pointers using `addr_of_mut!` from a
    /// single raw `*mut Self` (clean Stacked Borrows provenance) and install
    /// `ctx` into `tpidr_el0` via [`visor_abi::set_current_context`].
    ///
    /// Fails with [`StandaloneError::BadState`] if `tpidr_el0` is already
    /// non-null or if `*rt` has not been initialized in `StandaloneRoot` mode.
    ///
    /// # Safety
    ///
    /// - `rt` must point to a pinned, live, initialized [`StandaloneRuntime`]
    ///   that remains at its current memory address until
    ///   [`StandaloneRuntime::uninstall_fls`], [`StandaloneRuntime::teardown`],
    ///   [`crate::abi_exports::teardown_current_standalone`], [`crate::__vx_exit`], or
    ///   [`Drop`] runs.
    /// - While installed in `tpidr_el0`, access the runtime exclusively through
    ///   the FLS hooks (`__vx_*`, `teardown_current_standalone`) or uninstall
    ///   FLS before forming `&mut StandaloneRuntime` again.
    #[curry::verified]
    pub unsafe fn install_fls_ptr(rt: *mut Self) -> Result<(), StandaloneError> {
        if rt.is_null() || ((rt as usize) & (align_of::<Self>() - 1)) != 0 {
            return Err(StandaloneError::InvalidConfig);
        }
        if !current_context().is_null() {
            return Err(StandaloneError::BadState);
        }
        // SAFETY: `rt` is non-null, aligned, and points to a pinned live
        // `StandaloneRuntime`; deriving all three field pointers via
        // `addr_of_mut!` from one `*mut Self` avoids intermediate `&mut`
        // retags under Stacked Borrows.
        let ctx_ptr = unsafe { addr_of_mut!((*rt).ctx) };
        let startup_ptr = unsafe { addr_of_mut!((*rt).startup).cast::<StandaloneStartupCtx>() };
        let heap_ptr = unsafe { addr_of_mut!((*rt).heap).cast::<Heap>() };
        // SAFETY: `ctx_ptr` points to the live `VisorContext` inside `*rt`.
        if !unsafe { (*ctx_ptr).mode().is_standalone() } {
            return Err(StandaloneError::BadState);
        }
        // SAFETY: Caller guarantees `*rt` stays pinned and uniquely accessed
        // via FLS while installed in `tpidr_el0`.
        unsafe {
            (*ctx_ptr).set_heap_typed(heap_ptr);
            (*ctx_ptr).set_startup_typed(startup_ptr);
            set_current_context(ctx_ptr);
        }
        Ok(())
    }

    /// Convenience wrapper around [`Self::install_fls_ptr`] for a pinned
    /// `&mut self`.
    ///
    /// # Safety
    ///
    /// Same pinning and FLS-exclusivity requirements as
    /// [`Self::install_fls_ptr`].
    #[inline(always)]
    pub unsafe fn install_fls(&mut self) -> Result<(), StandaloneError> {
        // SAFETY: Caller upholds `install_fls_ptr`'s pinning and exclusivity contract.
        unsafe { Self::install_fls_ptr(self as *mut Self) }
    }

    /// Clear `tpidr_el0` back to null iff it currently points to `self.ctx`.
    #[curry::verified]
    pub fn uninstall_fls(&mut self) {
        let self_ctx = &mut self.ctx as *mut VisorContext;
        if current_context() == self_ctx {
            // SAFETY: Clearing `tpidr_el0` to null is always valid.
            unsafe { set_current_context(null_mut()) };
        }
    }

    /// Idempotent, `HandleLinear`-safe teardown of `self`:
    /// 1. Clears `tpidr_el0` if currently installed for `self`.
    /// 2. Drains and closes every unconsumed startup handle and namespace dir.
    /// 3. Calls `heap.destroy()` to unmap all slabs and large guarded VMOs and
    ///    close the heap's VMAR handle.
    /// 4. Invokes `zx_vmar_destroy` and closes the owned compact sub-VMAR (if
    ///    owned).
    /// 5. Clears `self.ctx`.
    #[curry::verified]
    pub fn teardown(&mut self) {
        self.uninstall_fls();
        self.startup.drain_handles();
        let _ = self.heap.destroy();
        let owned_vmar = self.startup.take_owned_heap_vmar();
        // SAFETY: `self.heap.destroy()` unmapped every slab and large VMO
        // inside `owned_vmar`, and no active code or stack resides within it.
        unsafe { destroy_and_close_vmar(owned_vmar) };
        self.ctx.clear();
    }

    /// Allocate a zero-initialized, guard-page-flanked [`StandaloneRuntime`]
    /// storage region inside `vmar_root` via `//src/vx/visor/region`, writing
    /// the initialized pointer and region length to `out_ptr` / `out_len` (zero
    /// `SRET(x8)` framing and zero ~15 KiB stack allocation).
    #[curry::verified]
    pub fn alloc_in_guarded_region(
        vmar_root: &Vmar,
        out_ptr: &mut *mut Self,
        out_len: &mut usize,
    ) -> Result<(), StandaloneError> {
        *out_ptr = null_mut();
        *out_len = 0;
        let ps = system_get_page_size();
        let Some(region_bytes) = runtime_region_bytes(ps) else {
            return Err(StandaloneError::InvalidConfig);
        };
        let Ok(base) = alloc_guarded_region(vmar_root, region_bytes) else {
            return Err(StandaloneError::ZirconError);
        };
        let ptr = base as *mut Self;
        // SAFETY: Zircon guarantees freshly mapped VMO pages are zero-filled
        // and page-aligned (`>= align_of::<StandaloneRuntime>()`), and every
        // field of `StandaloneRuntime` has a valid all-zero representation.
        let rt = unsafe { &mut *ptr };
        rt.ctx.clear();
        *out_ptr = ptr;
        *out_len = region_bytes;
        Ok(())
    }

    /// Tear down a [`StandaloneRuntime`] previously allocated via
    /// [`StandaloneRuntime::alloc_in_guarded_region`] and unmap its guarded
    /// region from `vmar_root`.
    ///
    /// # Safety
    ///
    /// `ptr` and `region_len` must be a live region returned by
    /// [`StandaloneRuntime::alloc_in_guarded_region`] in `vmar_root` with no
    /// remaining live references into `*ptr`.
    #[curry::verified]
    pub unsafe fn free_guarded_region(
        vmar_root: &Vmar,
        ptr: *mut Self,
        region_len: usize,
    ) -> Result<(), StandaloneError> {
        if ptr.is_null() {
            return Err(StandaloneError::InvalidConfig);
        }
        // SAFETY: Caller guarantees exclusive ownership of the live `StandaloneRuntime` at `ptr`.
        unsafe { (*ptr).teardown() };
        // SAFETY: `teardown()` cleared FLS and dropped all internal handles; no
        // references remain into `[ptr, ptr + region_len)`.
        if unsafe { free_region(vmar_root, ptr as usize, region_len) }.is_err() {
            return Err(StandaloneError::ZirconError);
        }
        Ok(())
    }
}
