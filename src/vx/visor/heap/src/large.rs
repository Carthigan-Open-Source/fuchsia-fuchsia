// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Out-of-band descriptors, per-tenant intrusive ownership lists, and
//! [`crate::Heap`] operations for large (`> 4096` B) direct guarded VMO
//! allocations.

use core::mem::{align_of, offset_of, size_of};
use core::ptr::NonNull;

use visor_abi::TenantId;
use visor_region::{MAX_REGION_BYTES, alloc_guarded_region, free_region};

use crate::slab::MAX_SLAB_CLASS_BYTES;
use crate::tenant::{HeapError, NONE_IDX};

/// Maximum number of concurrent large (`> 4096` B) guarded VMO allocations tracked
/// across all tenants in a [`crate::Heap`].
pub const MAX_LARGE_ALLOCS: usize = 64;

const _: () = assert!(MAX_LARGE_ALLOCS < (NONE_IDX as usize));

/// Descriptor for a direct guarded VMO mapping (`> 4096` B, `#[repr(C)]`, 24 bytes).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct LargeDesc {
    /// Usable mapped base address returned by `visor_region::alloc_guarded_region` (`0` if unused).
    pub base: usize,
    /// Page-aligned usable byte length.
    pub len: usize,
    /// Owning [`TenantId`].
    pub tenant: TenantId,
    pub _pad: u16,
    /// Previous entry in owning tenant's large-allocation list (`NONE_IDX` if head).
    pub tenant_prev: u16,
    /// Next entry in owning tenant's large-allocation list, OR next free descriptor when unused.
    pub tenant_next: u16,
}

const _: () = assert!(size_of::<LargeDesc>() == 24);
const _: () = assert!(align_of::<LargeDesc>() == 8);
const _: () = assert!(offset_of!(LargeDesc, base) == 0);
const _: () = assert!(offset_of!(LargeDesc, len) == 8);
const _: () = assert!(offset_of!(LargeDesc, tenant) == 16);
const _: () = assert!(offset_of!(LargeDesc, tenant_prev) == 20);
const _: () = assert!(offset_of!(LargeDesc, tenant_next) == 22);

impl LargeDesc {
    /// Const empty descriptor value.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            base: 0,
            len: 0,
            tenant: TenantId::HOST,
            _pad: 0,
            tenant_prev: NONE_IDX,
            tenant_next: NONE_IDX,
        }
    }
}

/// Round a large effective allocation size (`> 4096` B) up to a multiple of
/// the runtime `page_size` without overflow, enforcing `<= MAX_REGION_BYTES`.
#[curry::verified]
pub fn round_up_large_size(effective: usize, page_size: usize) -> Option<usize> {
    if effective <= MAX_SLAB_CLASS_BYTES || page_size == 0 || (page_size & (page_size - 1)) != 0 {
        return None;
    }
    let mask = page_size - 1;
    if effective > MAX_REGION_BYTES || effective > usize::MAX - mask {
        return None;
    }
    let usable = (effective + mask) & !mask;
    if usable == 0 || usable > MAX_REGION_BYTES {
        return None;
    }
    Some(usable)
}

/// Push `idx` onto the front of a tenant's doubly-linked `large_head` list in O(1).
#[curry::verified]
pub fn link_large_to_tenant(descs: &mut [LargeDesc; MAX_LARGE_ALLOCS], head: &mut u16, idx: u16) {
    let old_head = *head;
    if let Some(cur) = descs.get_mut(idx as usize) {
        cur.tenant_prev = NONE_IDX;
        cur.tenant_next = old_head;
    } else {
        return;
    }
    if old_head != NONE_IDX {
        if let Some(next_desc) = descs.get_mut(old_head as usize) {
            next_desc.tenant_prev = idx;
        }
    }
    *head = idx;
}

/// Remove `idx` from a tenant's doubly-linked `large_head` list in O(1).
#[curry::verified]
pub fn unlink_large_from_tenant(
    descs: &mut [LargeDesc; MAX_LARGE_ALLOCS],
    head: &mut u16,
    idx: u16,
) {
    let (prev, next) = match descs.get_mut(idx as usize) {
        Some(cur) => {
            let p = cur.tenant_prev;
            let n = cur.tenant_next;
            cur.tenant_prev = NONE_IDX;
            cur.tenant_next = NONE_IDX;
            (p, n)
        }
        None => return,
    };
    if prev != NONE_IDX {
        if let Some(p) = descs.get_mut(prev as usize) {
            p.tenant_next = next;
        }
    } else if *head == idx {
        *head = next;
    }
    if next != NONE_IDX {
        if let Some(n) = descs.get_mut(next as usize) {
            n.tenant_prev = prev;
        }
    }
}

/// Search a single tenant's large-allocation list for an entry matching `addr`.
/// Bounded by `MAX_LARGE_ALLOCS` for guaranteed termination and cross-tenant isolation.
#[curry::verified]
pub fn find_large_for_tenant(descs: &[LargeDesc; MAX_LARGE_ALLOCS], head: u16, addr: usize) -> u16 {
    if addr == 0 {
        return NONE_IDX;
    }
    let mut cur = head;
    let mut steps: usize = 0;
    while cur != NONE_IDX && steps < MAX_LARGE_ALLOCS {
        let Some(desc) = descs.get(cur as usize) else {
            return NONE_IDX;
        };
        if desc.base == addr {
            return cur;
        }
        cur = desc.tenant_next;
        steps += 1;
    }
    NONE_IDX
}

impl crate::Heap {
    /// Pop one free `LargeDesc` index from `self.free_large_head`.
    #[curry::verified]
    pub(crate) fn pop_free_large_desc(&mut self) -> Option<u16> {
        let idx = self.free_large_head;
        if idx == NONE_IDX {
            return None;
        }
        let next = self.large_allocs.get(idx as usize)?.tenant_next;
        self.free_large_head = next;
        Some(idx)
    }

    /// Return a cleared `LargeDesc` index back onto `self.free_large_head`.
    #[curry::verified]
    pub(crate) fn push_free_large_desc(&mut self, idx: u16) {
        if let Some(d) = self.large_allocs.get_mut(idx as usize) {
            d.base = 0;
            d.len = 0;
            d.tenant = TenantId::HOST;
            d._pad = 0;
            d.tenant_prev = NONE_IDX;
            d.tenant_next = self.free_large_head;
            self.free_large_head = idx;
        }
    }

    /// Record a freshly mapped guarded large VMO region in `self.large_allocs`,
    /// link it to `tenant`, and charge `usable` bytes.
    #[curry::verified]
    pub(crate) fn record_new_large(
        &mut self,
        large_idx: u16,
        tenant: TenantId,
        base: usize,
        usable: usize,
    ) {
        if let Some(d) = self.large_allocs.get_mut(large_idx as usize) {
            d.base = base;
            d.len = usable;
            d.tenant = tenant;
            d._pad = 0;
        }
        if let Some(slot) = self.tenants.get_mut(tenant.as_usize()) {
            link_large_to_tenant(&mut self.large_allocs, &mut slot.large_head, large_idx);
            slot.large_count = slot.large_count.wrapping_add(1);
            slot.used_bytes += usable;
        }
        self.active_large = self.active_large.wrapping_add(1);
    }

    /// Allocate a direct guarded VMO mapping (`> 4096` B) for validated `tenant`.
    #[curry::verified]
    pub(crate) fn alloc_large_for_tenant(
        &mut self,
        tenant: TenantId,
        effective: usize,
        align: usize,
    ) -> Result<NonNull<u8>, HeapError> {
        if align > self.page_size {
            return Err(HeapError::InvalidArgs);
        }
        let Some(usable) = round_up_large_size(effective, self.page_size) else {
            return Err(HeapError::OutOfMemory);
        };
        {
            let Some(slot) = self.tenants.get(tenant.as_usize()) else {
                return Err(HeapError::InvalidTenant);
            };
            if !slot.can_charge(usable) {
                return Err(HeapError::QuotaExceeded);
            }
        }
        let Some(large_idx) = self.pop_free_large_desc() else {
            return Err(HeapError::OutOfMemory);
        };
        let base = match alloc_guarded_region(&self.vmar, usable) {
            Ok(addr) => addr,
            Err(_) => {
                self.push_free_large_desc(large_idx);
                return Err(HeapError::OutOfMemory);
            }
        };
        let Some(ptr) = NonNull::new(base as *mut u8) else {
            // SAFETY: Roll back freshly mapped unexposed region.
            unsafe {
                let _ = free_region(&self.vmar, base, usable);
            }
            self.push_free_large_desc(large_idx);
            return Err(HeapError::VmarError);
        };
        self.record_new_large(large_idx, tenant, base, usable);
        Ok(ptr)
    }

    /// Free one direct guarded VMO allocation (`> 4096` B) owned by `tenant`.
    #[curry::verified]
    pub(crate) fn free_large_for_tenant(
        &mut self,
        tenant: TenantId,
        addr: usize,
        effective: usize,
    ) -> Result<(), HeapError> {
        let Some(expected_len) = round_up_large_size(effective, self.page_size) else {
            return Err(HeapError::InvalidArgs);
        };
        let tidx = tenant.as_usize();
        let large_head = match self.tenants.get(tidx) {
            Some(slot) => slot.large_head,
            None => return Err(HeapError::InvalidTenant),
        };
        let idx = find_large_for_tenant(&self.large_allocs, large_head, addr);
        if idx == NONE_IDX {
            return Err(HeapError::InvalidPointer);
        }
        let len = match self.large_allocs.get(idx as usize) {
            Some(d) if d.tenant == tenant && d.len == expected_len => d.len,
            _ => return Err(HeapError::InvalidPointer),
        };
        if let Some(slot) = self.tenants.get_mut(tidx) {
            unlink_large_from_tenant(&mut self.large_allocs, &mut slot.large_head, idx);
            slot.large_count = slot.large_count.saturating_sub(1);
            slot.used_bytes = slot.used_bytes.saturating_sub(len);
        }
        // SAFETY: Caller transfers sole ownership of the guarded region back to the heap.
        let res = unsafe { free_region(&self.vmar, addr, len) };
        self.push_free_large_desc(idx);
        self.active_large = self.active_large.saturating_sub(1);
        res.map_err(|_| HeapError::VmarError)
    }

    /// Unmap and reclaim all direct guarded VMO allocations owned by tenant `tidx` in O(k).
    #[curry::verified]
    pub(crate) fn reclaim_tenant_large(&mut self, tidx: usize) -> Result<(), HeapError> {
        let mut cur = match self.tenants.get(tidx) {
            Some(slot) => slot.large_head,
            None => return Err(HeapError::InvalidTenant),
        };
        let mut first_err: Result<(), HeapError> = Ok(());
        let mut steps: usize = 0;
        while cur != NONE_IDX && steps < MAX_LARGE_ALLOCS {
            let (base, len, next) = match self.large_allocs.get(cur as usize) {
                Some(d) => (d.base, d.len, d.tenant_next),
                None => break,
            };
            if base != 0 && len != 0 {
                // SAFETY: Reclaiming tenant `tidx`; caller guarantees tenant execution has stopped.
                if unsafe { free_region(&self.vmar, base, len) }.is_err() && first_err.is_ok() {
                    first_err = Err(HeapError::VmarError);
                }
            }
            self.push_free_large_desc(cur);
            self.active_large = self.active_large.saturating_sub(1);
            cur = next;
            steps += 1;
        }
        first_err
    }
}
