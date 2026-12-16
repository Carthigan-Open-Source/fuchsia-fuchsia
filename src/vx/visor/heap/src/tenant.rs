// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tenant accounting, error types, and per-tenant slab/large ownership heads
//! for `//src/vx/visor/heap` (`#[forbid(unsafe_code)]`).

use core::mem::{align_of, offset_of, size_of};

pub use visor_abi::TenantId;

/// Number of power-of-2 slab size classes (`32, 64, 128, 256, 512, 1024, 2048, 4096`).
pub const NUM_SIZE_CLASSES: usize = 8;

/// Maximum number of concurrent tenants tracked by a [`crate::Heap`].
pub const MAX_TENANTS: usize = 64;

/// Intrusive index sentinel indicating an empty list link (`u16::MAX`).
pub const NONE_IDX: u16 = u16::MAX;

/// Fallible error codes returned by [`crate::Heap`] operations (zero panics).
///
/// Uses `#[repr(usize)]` with non-zero discriminants so `Result<(), HeapError>`
/// (single register `x0` via niche) and `Result<NonNull<u8>, HeapError>` /
/// `Result<usize, HeapError>` / `Result<SlabReturnOutcome, HeapError>`
/// (two registers `(x0, x1)` `ScalarPair`) return directly in registers with
/// zero indirect `SRET(x8)` framing on AArch64.
#[curry::stable]
#[repr(usize)]
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub enum HeapError {
    /// Invalid size, alignment, runtime page size, or VMAR argument.
    InvalidArgs = 1,
    /// Tenant ID out of range or not registered.
    InvalidTenant = 2,
    /// Allocation would exceed the tenant's configured `quota_bytes`.
    QuotaExceeded = 3,
    /// Allocator metadata pool or backing Zircon VMO/VMAR exhausted.
    OutOfMemory = 4,
    /// Pointer does not match an active allocation owned by the specified tenant/class.
    InvalidPointer = 5,
    /// Underlying Zircon VMAR map/unmap/allocate/destroy syscall returned an error.
    VmarError = 6,
    /// Heap has not been initialized with a backing VMAR.
    NotInitialized = 7,
    /// Tenant ID is already active in the tenant table.
    TenantAlreadyRegistered = 8,
}

const _: () = assert!(size_of::<HeapError>() == size_of::<usize>());
const _: () = assert!(size_of::<Result<(), HeapError>>() == size_of::<usize>());
const _: () = assert!(size_of::<Result<usize, HeapError>>() == 2 * size_of::<usize>());
const _: () =
    assert!(size_of::<Result<core::ptr::NonNull<u8>, HeapError>>() == 2 * size_of::<usize>());

/// Fixed-size per-tenant accounting and intrusive ownership heads (`#[repr(C)]`, 48 bytes).
///
/// Because every slab page in [`crate::Heap`] is exclusively owned by a single
/// [`TenantId`], each tenant keeps a flat `class_heads: [u16; NUM_SIZE_CLASSES]`
/// table (one non-full slab list per power-of-2 size class).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct TenantSlot {
    /// Total allocated bytes currently charged to this tenant (slabs + large VMOs).
    pub used_bytes: usize,
    /// Hard upper bound on `used_bytes` enforced on every allocation.
    pub quota_bytes: usize,
    /// Per-size-class head of non-full slabs (`NONE_IDX` if empty).
    pub class_heads: [u16; NUM_SIZE_CLASSES],
    /// Head of the doubly-linked list of ALL slabs owned by this tenant.
    pub slab_head: u16,
    /// Head of the doubly-linked list of ALL large `> 4096` B mappings owned by this tenant.
    pub large_head: u16,
    /// Total live slabs owned by this tenant.
    pub slab_count: u16,
    /// Total live large VMO mappings owned by this tenant.
    pub large_count: u16,
    /// `true` if registered and active, `false` if free.
    pub active: bool,
    pub _pad: [u8; 7],
}

const _: () = assert!(size_of::<TenantSlot>() == 48);
const _: () = assert!(align_of::<TenantSlot>() == 8);
const _: () = assert!(offset_of!(TenantSlot, used_bytes) == 0);
const _: () = assert!(offset_of!(TenantSlot, quota_bytes) == 8);
const _: () = assert!(offset_of!(TenantSlot, class_heads) == 16);
const _: () = assert!(offset_of!(TenantSlot, slab_head) == 32);
const _: () = assert!(offset_of!(TenantSlot, large_head) == 34);
const _: () = assert!(offset_of!(TenantSlot, slab_count) == 36);
const _: () = assert!(offset_of!(TenantSlot, large_count) == 38);
const _: () = assert!(offset_of!(TenantSlot, active) == 40);

impl TenantSlot {
    /// Const empty slot value for in-place initialization.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            used_bytes: 0,
            quota_bytes: 0,
            class_heads: [NONE_IDX; NUM_SIZE_CLASSES],
            slab_head: NONE_IDX,
            large_head: NONE_IDX,
            slab_count: 0,
            large_count: 0,
            active: false,
            _pad: [0; 7],
        }
    }

    /// Clear all allocation links and byte/object counters while preserving
    /// `active` and `quota_bytes`.
    #[curry::verified]
    pub fn clear_alloc_links(&mut self) {
        self.used_bytes = 0;
        self.slab_head = NONE_IDX;
        self.large_head = NONE_IDX;
        self.slab_count = 0;
        self.large_count = 0;
        let mut c: usize = 0;
        while c < NUM_SIZE_CLASSES {
            if let Some(cell) = self.class_heads.get_mut(c) {
                *cell = NONE_IDX;
            }
            c += 1;
        }
    }

    /// Check overflow-safely whether this active tenant has quota remaining for `bytes`.
    #[curry::verified]
    pub fn can_charge(&self, bytes: usize) -> bool {
        self.active
            && self.used_bytes <= self.quota_bytes
            && bytes <= self.quota_bytes - self.used_bytes
    }
}

impl crate::Heap {
    /// Register `tenant` with a hard byte quota of `quota_bytes`.
    #[curry::verified]
    pub fn register_tenant(
        &mut self,
        tenant: TenantId,
        quota_bytes: usize,
    ) -> Result<(), HeapError> {
        if !self.initialized {
            return Err(HeapError::NotInitialized);
        }
        let Some(slot) = self.tenants.get_mut(tenant.as_usize()) else {
            return Err(HeapError::InvalidTenant);
        };
        if slot.active {
            return Err(HeapError::TenantAlreadyRegistered);
        }
        slot.active = true;
        slot.quota_bytes = quota_bytes;
        slot.clear_alloc_links();
        Ok(())
    }

    /// Update the configured byte quota of an already-registered tenant.
    #[curry::verified]
    pub fn set_tenant_quota(
        &mut self,
        tenant: TenantId,
        quota_bytes: usize,
    ) -> Result<(), HeapError> {
        if !self.initialized {
            return Err(HeapError::NotInitialized);
        }
        let Some(slot) = self.tenants.get_mut(tenant.as_usize()) else {
            return Err(HeapError::InvalidTenant);
        };
        if !slot.active {
            return Err(HeapError::InvalidTenant);
        }
        slot.quota_bytes = quota_bytes;
        Ok(())
    }

    /// Reclaim all resources owned by `tenant` and mark the tenant slot inactive.
    #[curry::verified]
    pub fn unregister_tenant(&mut self, tenant: TenantId) -> Result<(), HeapError> {
        let res = self.reclaim_tenant(tenant);
        if let Some(slot) = self.tenants.get_mut(tenant.as_usize()) {
            slot.active = false;
            slot.quota_bytes = 0;
        }
        res
    }

    /// Return `used_bytes` currently charged to `tenant` (`0` if invalid/inactive).
    #[curry::verified]
    pub fn tenant_used_bytes(&self, tenant: TenantId) -> usize {
        match self.tenants.get(tenant.as_usize()) {
            Some(slot) if slot.active => slot.used_bytes,
            _ => 0,
        }
    }

    /// Return `quota_bytes` configured for `tenant` (`0` if invalid/inactive).
    #[curry::verified]
    pub fn tenant_quota_bytes(&self, tenant: TenantId) -> usize {
        match self.tenants.get(tenant.as_usize()) {
            Some(slot) if slot.active => slot.quota_bytes,
            _ => 0,
        }
    }

    /// Return the count of live slab pages owned by `tenant` (`0` if invalid/inactive).
    #[curry::verified]
    pub fn tenant_slab_count(&self, tenant: TenantId) -> u16 {
        match self.tenants.get(tenant.as_usize()) {
            Some(slot) if slot.active => slot.slab_count,
            _ => 0,
        }
    }

    /// Return the count of live large (`> 4096` B) guarded VMO mappings owned by `tenant`.
    #[curry::verified]
    pub fn tenant_large_count(&self, tenant: TenantId) -> u16 {
        match self.tenants.get(tenant.as_usize()) {
            Some(slot) if slot.active => slot.large_count,
            _ => 0,
        }
    }
}
