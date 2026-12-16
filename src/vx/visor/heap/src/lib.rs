// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verification-friendly `#![no_std]` multi-tenant segregated slab allocator
//! (`//src/vx/visor/heap`, V1).
//!
//! # Architecture
//! - **Segregated power-of-2 size classes (flat per-tenant `class_heads[8]`):**
//!   `32, 64, 128, 256, 512, 1024, 2048, 4096` B with out-of-band [`SlabDesc`]
//!   metadata, intrusive block freelists, and tombstone-free page-base lookup
//!   (`O(1)` alloc/free). Because every slab page is exclusively owned by one
//!   [`TenantId`], each tenant owns a flat 8-class non-full slab array.
//! - **Runtime page size:** queries [`vx_zx::system_get_page_size`] (never
//!   hardcoding 4 KiB) so binaries run cleanly on 4 KiB, 16 KiB, and 64 KiB
//!   AArch64 kernels.
//! - **Direct guarded VMO mappings:** allocations with `max(size, align) > 4096` B
//!   use [`visor_region::alloc_guarded_region`] / [`visor_region::free_region`] and are
//!   tracked per tenant for leak-free teardown (see [`large`]).
//! - **Per-tenant ownership, quotas & O(k) reclamation:** every slab and large
//!   VMO belongs exclusively to one [`TenantId`], enforcing
//!   `used + alloc_size <= quota` and reclaiming 100% of a tenant's resources
//!   in [`Heap::reclaim_tenant`]. Note that the out-of-band descriptor pools
//!   ([`MAX_SLABS`] = 256 slab pages, [`MAX_LARGE_ALLOCS`] = 64 concurrent
//!   large mappings) are fixed-size arrays shared across all tenants in a
//!   [`Heap`], so concurrent small-object storage is capped at
//!   `min(quota, MAX_SLABS * page_size)` (`1 MiB` on 4 KiB kernels, `4 MiB` on
//!   16 KiB kernels) while large allocations may consume up to the full quota.
//! - **Zero mutable global `static`s & FLS C-ABI exports:** all allocator state
//!   lives inside [`Heap`]; [`__vx_alloc`], [`__vx_dealloc`], and
//!   [`__vx_hash_seed`] resolve the active `(Heap, TenantId, hash_seed)` via
//!   `//src/vx/visor/abi`'s `tpidr_el0` FLS (see [`abi_exports`]).
#![no_std]

pub(crate) mod abi_exports;
pub mod large;
pub mod slab;
#[forbid(unsafe_code)]
pub mod tenant;

use core::ptr::NonNull;

use vx_zx::{Vmar, system_get_page_size};

pub use abi_exports::{__vx_alloc, __vx_dealloc, __vx_hash_seed, FALLBACK_HASH_SEED};
pub use large::{LargeDesc, MAX_LARGE_ALLOCS, round_up_large_size};
pub use slab::{
    MAX_SLAB_CLASS_BYTES, MAX_SLABS, MIN_SLAB_CLASS_BYTES, MIN_SLAB_CLASS_SHIFT, SLAB_HASH_CAP,
    SlabDesc, SlabReturnOutcome, class_block_size, hash_page_addr, map_slab_page, size_to_class,
    validate_page_size,
};
pub use tenant::{HeapError, MAX_TENANTS, NONE_IDX, NUM_SIZE_CLASSES, TenantId, TenantSlot};

use slab::{
    init_slab_freelist, link_slab_to_class, link_slab_to_tenant, pop_free_block, push_free_block,
    slab_hash_insert, slab_hash_lookup, slab_hash_remove, unlink_slab_from_class,
    unlink_slab_from_tenant,
};

/// Multi-tenant segregated slab allocator state (zero mutable global `static`s).
///
/// Construct in-place via [`Heap::empty`] followed by [`Heap::init_with_vmar`]
/// (taking an owned `ZX_VM_COMPACT` sub-VMAR) so large stack returns (`SRET(x8)`)
/// are never emitted on verified AArch64 seams. Dropping an initialized `Heap`
/// invokes [`Heap::destroy`] automatically to prevent VMAR/mapping leaks.
#[curry::opaque(drop = Self::on_drop)]
#[repr(C)]
pub struct Heap {
    /// Backing `ZX_VM_COMPACT` sub-VMAR used for slab pages and guarded large VMOs.
    #[owned]
    pub(crate) vmar: Vmar,
    /// Base-2 logarithm of `page_size` (`12..=16`).
    pub(crate) page_shift: u8,
    /// `true` once initialized with a valid VMAR and runtime page size.
    pub(crate) initialized: bool,
    _pad0: [u8; 2],
    /// Runtime Zircon page size queried from `vx_zx::system_get_page_size()`.
    pub(crate) page_size: usize,
    /// Head of the free [`SlabDesc`] pool (`NONE_IDX` when exhausted).
    pub(crate) free_slab_head: u16,
    /// Head of the free [`LargeDesc`] pool (`NONE_IDX` when exhausted).
    pub(crate) free_large_head: u16,
    /// Total currently mapped slab pages across all tenants.
    pub(crate) active_slabs: u16,
    /// Total currently mapped large guarded VMOs across all tenants.
    pub(crate) active_large: u16,
    /// Per-tenant accounting and ownership heads.
    pub(crate) tenants: [TenantSlot; MAX_TENANTS],
    /// Out-of-band slab descriptor pool.
    pub(crate) slabs: [SlabDesc; MAX_SLABS],
    /// Open-addressed page-base -> slab-index lookup table.
    pub(crate) slab_hash: [u16; SLAB_HASH_CAP],
    /// Out-of-band large guarded-VMO descriptor pool.
    pub(crate) large_allocs: [LargeDesc; MAX_LARGE_ALLOCS],
}

const _: () = assert!(core::mem::size_of::<Heap>() == 13848);
const _: () = assert!(core::mem::align_of::<Heap>() == 8);
const _: () = assert!(core::mem::offset_of!(Heap, vmar) == 0);
const _: () = assert!(core::mem::offset_of!(Heap, page_shift) == 4);
const _: () = assert!(core::mem::offset_of!(Heap, initialized) == 5);
const _: () = assert!(core::mem::offset_of!(Heap, _pad0) == 6);
const _: () = assert!(core::mem::offset_of!(Heap, page_size) == 8);
const _: () = assert!(core::mem::offset_of!(Heap, free_slab_head) == 16);
const _: () = assert!(core::mem::offset_of!(Heap, free_large_head) == 18);
const _: () = assert!(core::mem::offset_of!(Heap, active_slabs) == 20);
const _: () = assert!(core::mem::offset_of!(Heap, active_large) == 22);
const _: () = assert!(core::mem::offset_of!(Heap, tenants) == 24);
const _: () = assert!(core::mem::offset_of!(Heap, slabs) == 3096);
const _: () = assert!(core::mem::offset_of!(Heap, slab_hash) == 11288);
const _: () = assert!(core::mem::offset_of!(Heap, large_allocs) == 12312);

impl Heap {
    /// Pre-drop teardown hook invoked by `#[curry::opaque(drop = Self::on_drop)]`'s
    /// generated non-inlined [`Heap::sealed_drop`].
    #[inline(always)]
    fn on_drop(&mut self) {
        let _ = self.destroy();
    }

    /// Const uninitialized [`Heap`] shell for in-place initialization.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            vmar: core::mem::ManuallyDrop::new(Vmar::invalid()),
            page_shift: 0,
            initialized: false,
            _pad0: [0; 2],
            page_size: 0,
            free_slab_head: NONE_IDX,
            free_large_head: NONE_IDX,
            active_slabs: 0,
            active_large: 0,
            tenants: [TenantSlot::empty(); MAX_TENANTS],
            slabs: [SlabDesc::empty(); MAX_SLABS],
            slab_hash: [NONE_IDX; SLAB_HASH_CAP],
            large_allocs: [LargeDesc::empty(); MAX_LARGE_ALLOCS],
        }
    }

    /// Initialize the free slab descriptor pool and empty slab hash table in place.
    #[curry::verified]
    fn init_slab_tables(&mut self) {
        let mut i: usize = 0;
        while i < MAX_SLABS {
            let next = if i + 1 < MAX_SLABS { (i + 1) as u16 } else { NONE_IDX };
            if let Some(d) = self.slabs.get_mut(i) {
                d.base = 0;
                d.free_head = 0;
                d.tenant = TenantId::HOST;
                d.in_use = 0;
                d.capacity = 0;
                d.class_idx = 0;
                d._pad = 0;
                d.tenant_prev = NONE_IDX;
                d.tenant_next = NONE_IDX;
                d.class_prev = NONE_IDX;
                d.class_next = next;
            }
            i += 1;
        }
        self.free_slab_head = 0;
        self.active_slabs = 0;

        let mut h: usize = 0;
        while h < SLAB_HASH_CAP {
            if let Some(cell) = self.slab_hash.get_mut(h) {
                *cell = NONE_IDX;
            }
            h += 1;
        }
    }

    /// Initialize the tenant table and free large-allocation descriptor pool in place.
    #[curry::verified]
    fn init_tenant_and_large_tables(&mut self) {
        let mut t: usize = 0;
        while t < MAX_TENANTS {
            if let Some(slot) = self.tenants.get_mut(t) {
                slot.active = false;
                slot.quota_bytes = 0;
                slot.clear_alloc_links();
            }
            t += 1;
        }
        let mut i: usize = 0;
        while i < MAX_LARGE_ALLOCS {
            let next = if i + 1 < MAX_LARGE_ALLOCS { (i + 1) as u16 } else { NONE_IDX };
            if let Some(d) = self.large_allocs.get_mut(i) {
                d.base = 0;
                d.len = 0;
                d.tenant = TenantId::HOST;
                d._pad = 0;
                d.tenant_prev = NONE_IDX;
                d.tenant_next = next;
            }
            i += 1;
        }
        self.free_large_head = 0;
        self.active_large = 0;
    }

    /// Initialize this heap in place using a caller-provided `ZX_VM_COMPACT`
    /// sub-VMAR handle, querying the runtime page size via
    /// [`vx_zx::system_get_page_size`].
    #[curry::verified]
    pub fn init_with_vmar(&mut self, compact_vmar: Vmar) -> Result<(), HeapError> {
        if compact_vmar.is_invalid() {
            return Err(HeapError::InvalidArgs);
        }
        let ps = system_get_page_size();
        let Some(shift) = validate_page_size(ps) else {
            return Err(HeapError::InvalidArgs);
        };
        *self.vmar = compact_vmar;
        self.page_size = ps;
        self.page_shift = shift;
        self.init_slab_tables();
        self.init_tenant_and_large_tables();
        self.initialized = true;
        Ok(())
    }

    /// Return the validated runtime page size in bytes (`0` if uninitialized).
    #[curry::verified]
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Return the total number of currently mapped slab pages across all tenants.
    #[curry::verified]
    pub fn active_slabs(&self) -> u16 {
        self.active_slabs
    }

    /// Return the total number of currently mapped large guarded VMOs across all tenants.
    #[curry::verified]
    pub fn active_large(&self) -> u16 {
        self.active_large
    }

    /// Pop one free `SlabDesc` index from `self.free_slab_head`.
    #[curry::verified]
    fn pop_free_slab_desc(&mut self) -> Option<u16> {
        let idx = self.free_slab_head;
        if idx == NONE_IDX {
            return None;
        }
        let next = self.slabs.get(idx as usize)?.class_next;
        self.free_slab_head = next;
        Some(idx)
    }

    /// Return a cleared `SlabDesc` index back onto `self.free_slab_head`.
    #[curry::verified]
    fn push_free_slab_desc(&mut self, idx: u16) {
        if let Some(d) = self.slabs.get_mut(idx as usize) {
            d.base = 0;
            d.free_head = 0;
            d.tenant = TenantId::HOST;
            d.in_use = 0;
            d.capacity = 0;
            d.class_idx = 0;
            d._pad = 0;
            d.tenant_prev = NONE_IDX;
            d.tenant_next = NONE_IDX;
            d.class_prev = NONE_IDX;
            d.class_next = self.free_slab_head;
            self.free_slab_head = idx;
        }
    }

    /// Initialize `self.slabs[slab_idx]` and its intrusive block freelist for a
    /// freshly mapped page at `base`.
    ///
    /// # Safety
    ///
    /// `[base, base + self.page_size)` must be a freshly mapped, writable slab page.
    #[curry::verified]
    unsafe fn init_slab_desc(
        &mut self,
        slab_idx: u16,
        base: usize,
        tenant: TenantId,
        class_idx: u8,
    ) {
        let block_size = class_block_size(class_idx);
        let capacity = (self.page_size >> (MIN_SLAB_CLASS_SHIFT + (class_idx as usize))) as u16;
        // SAFETY: Caller guarantees `[base, base + self.page_size)` is freshly mapped and writable.
        unsafe { init_slab_freelist(base, block_size, capacity) };
        if let Some(desc) = self.slabs.get_mut(slab_idx as usize) {
            desc.base = base;
            desc.free_head = base;
            desc.tenant = tenant;
            desc.in_use = 0;
            desc.capacity = capacity;
            desc.class_idx = class_idx;
            desc._pad = 0;
            desc.tenant_prev = NONE_IDX;
            desc.tenant_next = NONE_IDX;
            desc.class_prev = NONE_IDX;
            desc.class_next = NONE_IDX;
        }
    }

    /// Map and register one fresh slab page for `(tenant, class_idx)`.
    /// Rolls back cleanly on any failure so zero VMOs, mappings, or descriptors leak.
    #[curry::verified]
    fn grow_slab(&mut self, tenant: TenantId, class_idx: u8) -> Result<usize, HeapError> {
        let Some(slab_idx) = self.pop_free_slab_desc() else {
            return Err(HeapError::OutOfMemory);
        };
        let ps = self.page_size;
        let base = match map_slab_page(&self.vmar, ps) {
            Ok(addr) => addr,
            Err(e) => {
                self.push_free_slab_desc(slab_idx);
                return Err(e);
            }
        };
        // SAFETY: `[base, base + ps)` is a freshly mapped writable page with no aliases.
        unsafe { self.init_slab_desc(slab_idx, base, tenant, class_idx) };
        if !slab_hash_insert(&mut self.slab_hash, &self.slabs, slab_idx, base, self.page_shift) {
            // SAFETY: Fresh mapping was never exposed to any caller.
            unsafe {
                let _ = self.vmar.unmap(base, ps);
            }
            self.push_free_slab_desc(slab_idx);
            return Err(HeapError::OutOfMemory);
        }
        self.link_new_slab(tenant.as_usize(), slab_idx, class_idx);
        Ok(slab_idx as usize)
    }

    /// Link a freshly populated slab into its owning tenant's lists and counters.
    #[curry::verified]
    fn link_new_slab(&mut self, tidx: usize, slab_idx: u16, class_idx: u8) {
        if let Some(slot) = self.tenants.get_mut(tidx) {
            link_slab_to_tenant(&mut self.slabs, &mut slot.slab_head, slab_idx);
            if let Some(head) = slot.class_heads.get_mut(class_idx as usize) {
                link_slab_to_class(&mut self.slabs, head, slab_idx);
            }
            slot.slab_count = slot.slab_count.wrapping_add(1);
        }
        self.active_slabs = self.active_slabs.wrapping_add(1);
    }

    /// Pop one block from an active non-full slab `slab_idx`, unlinking it from
    /// `class_heads` if it becomes full, and charging `block_size` to `tidx`.
    #[curry::verified]
    fn pop_from_slab(
        &mut self,
        slab_idx: u16,
        tidx: usize,
        class_idx: u8,
        block_size: usize,
    ) -> Result<NonNull<u8>, HeapError> {
        let (addr, now_full) = {
            let Some(desc) = self.slabs.get_mut(slab_idx as usize) else {
                return Err(HeapError::OutOfMemory);
            };
            // SAFETY: `desc` is an active non-full slab whose freelist is valid.
            let a = unsafe { pop_free_block(desc) };
            (a, desc.free_head == 0)
        };
        let Some(ptr) = NonNull::new(addr as *mut u8) else {
            return Err(HeapError::OutOfMemory);
        };
        if let Some(slot) = self.tenants.get_mut(tidx) {
            if now_full {
                if let Some(head) = slot.class_heads.get_mut(class_idx as usize) {
                    unlink_slab_from_class(&mut self.slabs, head, slab_idx);
                }
            }
            slot.used_bytes += block_size;
        }
        Ok(ptr)
    }

    /// Allocate one slab block of `class_idx` (`0..8`) for validated `tenant`.
    #[curry::verified]
    fn alloc_slab_for_tenant(
        &mut self,
        tenant: TenantId,
        class_idx: u8,
    ) -> Result<NonNull<u8>, HeapError> {
        let tidx = tenant.as_usize();
        let block_size = class_block_size(class_idx);
        let head = {
            let Some(slot) = self.tenants.get(tidx) else {
                return Err(HeapError::InvalidTenant);
            };
            if !slot.can_charge(block_size) {
                return Err(HeapError::QuotaExceeded);
            }
            match slot.class_heads.get(class_idx as usize) {
                Some(&idx) => idx,
                None => return Err(HeapError::InvalidArgs),
            }
        };
        let slab_idx =
            if head != NONE_IDX { head } else { self.grow_slab(tenant, class_idx)? as u16 };
        self.pop_from_slab(slab_idx, tidx, class_idx, block_size)
    }

    /// Allocate `size` bytes with power-of-2 alignment `align` for `tenant`.
    ///
    /// Enforces per-tenant byte quota (`used + alloc_size <= quota`) and never panics.
    #[curry::verified]
    pub fn alloc(
        &mut self,
        tenant: TenantId,
        size: usize,
        align: usize,
    ) -> Result<NonNull<u8>, HeapError> {
        if !self.initialized {
            return Err(HeapError::NotInitialized);
        }
        if size == 0 || align == 0 || (align & (align - 1)) != 0 {
            return Err(HeapError::InvalidArgs);
        }
        match self.tenants.get(tenant.as_usize()) {
            Some(slot) if slot.active => {}
            _ => return Err(HeapError::InvalidTenant),
        }
        let effective = if align > size { align } else { size };
        if let Some(class_idx) = size_to_class(effective) {
            self.alloc_slab_for_tenant(tenant, class_idx)
        } else {
            self.alloc_large_for_tenant(tenant, effective, align)
        }
    }

    /// Unlink, unmap, and release an empty slab (`in_use == 0`) back to the OS and
    /// free descriptor pool.
    #[curry::verified]
    fn release_empty_slab(
        &mut self,
        slab_idx: u16,
        tidx: usize,
        was_on_class_list: bool,
    ) -> Result<(), HeapError> {
        let (base, class_idx) = match self.slabs.get(slab_idx as usize) {
            Some(d) => (d.base, d.class_idx),
            None => return Err(HeapError::InvalidPointer),
        };
        if let Some(slot) = self.tenants.get_mut(tidx) {
            if was_on_class_list {
                if let Some(head) = slot.class_heads.get_mut(class_idx as usize) {
                    unlink_slab_from_class(&mut self.slabs, head, slab_idx);
                }
            }
            unlink_slab_from_tenant(&mut self.slabs, &mut slot.slab_head, slab_idx);
            slot.slab_count = slot.slab_count.saturating_sub(1);
        }
        let _ = slab_hash_remove(&mut self.slab_hash, &self.slabs, base, self.page_shift);
        // SAFETY: `in_use == 0`, so zero live allocations remain inside `[base, base + page_size)`.
        let unmap_res = unsafe { self.vmar.unmap(base, self.page_size) };
        self.push_free_slab_desc(slab_idx);
        self.active_slabs = self.active_slabs.saturating_sub(1);
        unmap_res.map_err(|_| HeapError::VmarError)
    }

    /// Re-link a previously full slab back onto `tenant.class_heads[class]`.
    #[curry::verified]
    fn relink_slab_to_class(&mut self, tidx: usize, slab_idx: u16, class_idx: u8) {
        if let Some(slot) = self.tenants.get_mut(tidx) {
            if let Some(head) = slot.class_heads.get_mut(class_idx as usize) {
                link_slab_to_class(&mut self.slabs, head, slab_idx);
            }
        }
    }

    /// Validate `slab_idx` matches `(page_base, tenant, class_idx)` and push `addr`
    /// onto the slab's intrusive freelist.
    #[curry::verified]
    fn return_block_to_slab_desc(
        &mut self,
        slab_idx: u16,
        page_base: usize,
        tenant: TenantId,
        class_idx: u8,
        addr: usize,
    ) -> Result<SlabReturnOutcome, HeapError> {
        let Some(desc) = self.slabs.get_mut(slab_idx as usize) else {
            return Err(HeapError::InvalidPointer);
        };
        if desc.base != page_base
            || desc.tenant != tenant
            || desc.class_idx != class_idx
            || desc.in_use == 0
        {
            return Err(HeapError::InvalidPointer);
        }
        let was_partial = desc.free_head != 0;
        // SAFETY: Ownership and alignment of `addr` in `desc` were validated above.
        unsafe { push_free_block(desc, addr) };
        let outcome = match (was_partial, desc.in_use == 0) {
            (true, true) => SlabReturnOutcome::EmptyFromPartial,
            (false, true) => SlabReturnOutcome::EmptyFromFull,
            (false, false) => SlabReturnOutcome::BecamePartial,
            (true, false) => SlabReturnOutcome::RemainsPartial,
        };
        Ok(outcome)
    }

    /// Free one slab block at `addr` belonging to `tenant` and `class_idx` in O(1).
    #[curry::verified]
    fn free_slab_for_tenant(
        &mut self,
        tenant: TenantId,
        addr: usize,
        class_idx: u8,
    ) -> Result<(), HeapError> {
        let block_size = class_block_size(class_idx);
        if block_size == 0 || (addr & (block_size - 1)) != 0 {
            return Err(HeapError::InvalidPointer);
        }
        let page_base = addr & !(self.page_size - 1);
        let slab_idx = slab_hash_lookup(&self.slab_hash, &self.slabs, page_base, self.page_shift);
        if slab_idx == NONE_IDX {
            return Err(HeapError::InvalidPointer);
        }
        let outcome =
            self.return_block_to_slab_desc(slab_idx, page_base, tenant, class_idx, addr)?;
        let tidx = tenant.as_usize();
        if let Some(slot) = self.tenants.get_mut(tidx) {
            slot.used_bytes = slot.used_bytes.saturating_sub(block_size);
        }
        match outcome {
            SlabReturnOutcome::EmptyFromPartial => self.release_empty_slab(slab_idx, tidx, true),
            SlabReturnOutcome::EmptyFromFull => self.release_empty_slab(slab_idx, tidx, false),
            SlabReturnOutcome::BecamePartial => {
                self.relink_slab_to_class(tidx, slab_idx, class_idx);
                Ok(())
            }
            SlabReturnOutcome::RemainsPartial => Ok(()),
        }
    }

    /// Free an allocation previously returned by [`Heap::alloc`] for `tenant`
    /// with matching `(size, align)`.
    ///
    /// Rejects pointers owned by any other tenant (`Err(HeapError::InvalidPointer)`).
    ///
    /// # Safety
    ///
    /// The caller must ensure `ptr` is a live allocation obtained from `self.alloc`
    /// for `tenant` with `(size, align)` and that no live references remain into it.
    #[curry::verified]
    pub unsafe fn free(
        &mut self,
        tenant: TenantId,
        ptr: NonNull<u8>,
        size: usize,
        align: usize,
    ) -> Result<(), HeapError> {
        if !self.initialized {
            return Err(HeapError::NotInitialized);
        }
        if size == 0 || align == 0 || (align & (align - 1)) != 0 {
            return Err(HeapError::InvalidArgs);
        }
        match self.tenants.get(tenant.as_usize()) {
            Some(slot) if slot.active => {}
            _ => return Err(HeapError::InvalidTenant),
        }
        let addr = ptr.as_ptr() as usize;
        let effective = if align > size { align } else { size };
        if let Some(class_idx) = size_to_class(effective) {
            self.free_slab_for_tenant(tenant, addr, class_idx)
        } else {
            self.free_large_for_tenant(tenant, addr, effective)
        }
    }

    /// Unmap and reclaim all slab pages owned by tenant `tidx` in O(k).
    #[curry::verified]
    fn reclaim_tenant_slabs(&mut self, tidx: usize) -> Result<(), HeapError> {
        let mut cur = match self.tenants.get(tidx) {
            Some(slot) => slot.slab_head,
            None => return Err(HeapError::InvalidTenant),
        };
        let mut first_err: Result<(), HeapError> = Ok(());
        let mut steps: usize = 0;
        while cur != NONE_IDX && steps < MAX_SLABS {
            let (base, next) = match self.slabs.get(cur as usize) {
                Some(d) => (d.base, d.tenant_next),
                None => break,
            };
            if base != 0 {
                let _ = slab_hash_remove(&mut self.slab_hash, &self.slabs, base, self.page_shift);
                // SAFETY: Reclaiming tenant `tidx`; caller guarantees tenant execution has stopped.
                if unsafe { self.vmar.unmap(base, self.page_size) }.is_err() && first_err.is_ok() {
                    first_err = Err(HeapError::VmarError);
                }
            }
            self.push_free_slab_desc(cur);
            self.active_slabs = self.active_slabs.saturating_sub(1);
            cur = next;
            steps += 1;
        }
        first_err
    }

    /// Unconditionally reclaim 100% of slabs, blocks, and large guarded VMO mappings
    /// owned by `tenant` in O(k), leaving `tenant_used_bytes(tenant) == 0` with zero
    /// cross-tenant interference.
    #[curry::verified]
    pub fn reclaim_tenant(&mut self, tenant: TenantId) -> Result<(), HeapError> {
        if !self.initialized {
            return Err(HeapError::NotInitialized);
        }
        let tidx = tenant.as_usize();
        match self.tenants.get(tidx) {
            Some(slot) if slot.active => {}
            _ => return Err(HeapError::InvalidTenant),
        }
        let slab_res = self.reclaim_tenant_slabs(tidx);
        let large_res = self.reclaim_tenant_large(tidx);
        if let Some(slot) = self.tenants.get_mut(tidx) {
            slot.clear_alloc_links();
        }
        slab_res?;
        large_res
    }

    /// Reclaim all active tenants and release the backing VMAR handle.
    #[curry::verified]
    pub fn destroy(&mut self) -> Result<(), HeapError> {
        if !self.initialized {
            return Ok(());
        }
        let mut first_err: Result<(), HeapError> = Ok(());
        let mut t: usize = 0;
        while t < MAX_TENANTS {
            let active = match self.tenants.get(t) {
                Some(slot) => slot.active,
                None => false,
            };
            if active {
                if let Err(e) = self.unregister_tenant(TenantId(t as u16)) {
                    if first_err.is_ok() {
                        first_err = Err(e);
                    }
                }
            }
            t += 1;
        }
        *self.vmar = Vmar::invalid();
        self.initialized = false;
        first_err
    }
}
