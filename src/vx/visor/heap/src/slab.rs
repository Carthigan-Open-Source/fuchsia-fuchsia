// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Out-of-band slab descriptors, size-class math, slab-page mapping, intrusive
//! freelist operations, doubly-linked slab lists, and tombstone-free
//! open-addressed page lookup table.

use core::mem::{align_of, offset_of, size_of};
use core::ptr::{read_volatile, write_volatile};

use visor_abi::TenantId;
use visor_region::MAX_PAGE_SIZE;
use vx_zx::{Vmar, VmarFlags, Vmo};

use crate::tenant::{HeapError, NONE_IDX, NUM_SIZE_CLASSES};

/// Smallest slab size class (32 bytes = `1 << 5`).
pub const MIN_SLAB_CLASS_BYTES: usize = 32;

/// Bit shift of the smallest slab size class (`32 == 1 << 5`).
pub const MIN_SLAB_CLASS_SHIFT: usize = 5;

/// Largest slab size class (4096 bytes = `1 << 12`). Allocations larger than
/// this threshold use direct guarded VMO mappings.
pub const MAX_SLAB_CLASS_BYTES: usize = 4096;

/// Maximum number of concurrently active slab pages in a [`crate::Heap`].
pub const MAX_SLABS: usize = 256;

/// Capacity of the open-addressed page-base -> slab-index hash table.
/// Always at least `2 * MAX_SLABS` (load factor <= 50%) and a power of 2.
pub const SLAB_HASH_CAP: usize = 512;

/// Bitmask for indexing into `slab_hash` (`SLAB_HASH_CAP - 1`).
pub const SLAB_HASH_MASK: usize = SLAB_HASH_CAP - 1;

const _: () = assert!((SLAB_HASH_CAP & (SLAB_HASH_CAP - 1)) == 0);
const _: () = assert!(SLAB_HASH_CAP >= MAX_SLABS * 2);
const _: () = assert!(MAX_SLABS < (NONE_IDX as usize));

/// State transition returned when pushing a freed block back onto a [`SlabDesc`].
///
/// Uses `#[repr(usize)]` so `Result<SlabReturnOutcome, HeapError>` lowers to an
/// AArch64 `(x0, x1)` `ScalarPair` with zero indirect `SRET(x8)` framing.
#[curry::stable]
#[repr(usize)]
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub enum SlabReturnOutcome {
    /// Slab was already on `class_heads` and still holds at least one live block.
    RemainsPartial = 0,
    /// Slab transitioned from full to partial and must be re-linked onto `class_heads`.
    BecamePartial = 1,
    /// Slab is now empty (`in_use == 0`) and was previously full (not on `class_heads`).
    EmptyFromFull = 2,
    /// Slab is now empty (`in_use == 0`) and was previously partial (still on `class_heads`).
    EmptyFromPartial = 3,
}

const _: () = assert!(size_of::<SlabReturnOutcome>() == size_of::<usize>());
const _: () = assert!(size_of::<Result<SlabReturnOutcome, HeapError>>() == 2 * size_of::<usize>());

/// Out-of-band descriptor for a single VMO-backed slab page (`#[repr(C)]`, 32 bytes).
///
/// Storing all slab metadata out-of-band inside [`crate::Heap`] keeps allocator
/// metadata cleanly separated from tenant-owned slab pages.
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SlabDesc {
    /// Mapped virtual base address of this slab page (`0` when descriptor is unused).
    pub base: usize,
    /// Head pointer of the intrusive block freelist inside the page (`0` when full/unused).
    pub free_head: usize,
    /// Owning [`TenantId`].
    pub tenant: TenantId,
    /// Number of currently allocated blocks (`0 <= in_use <= capacity`).
    pub in_use: u16,
    /// Total number of blocks in this page (`page_size >> (5 + class_idx)`).
    pub capacity: u16,
    /// Size class index (`0..NUM_SIZE_CLASSES`).
    pub class_idx: u8,
    pub _pad: u8,
    /// Previous slab in owning tenant's all-slabs list (`NONE_IDX` if head).
    pub tenant_prev: u16,
    /// Next slab in owning tenant's all-slabs list (`NONE_IDX` if tail).
    pub tenant_next: u16,
    /// Previous slab in `(tenant, class)` non-full list (`NONE_IDX` if head).
    pub class_prev: u16,
    /// Next slab in `(tenant, class)` non-full list, OR next free descriptor when unused.
    pub class_next: u16,
}

const _: () = assert!(size_of::<SlabDesc>() == 32);
const _: () = assert!(align_of::<SlabDesc>() == 8);
const _: () = assert!(offset_of!(SlabDesc, base) == 0);
const _: () = assert!(offset_of!(SlabDesc, free_head) == 8);
const _: () = assert!(offset_of!(SlabDesc, tenant) == 16);
const _: () = assert!(offset_of!(SlabDesc, in_use) == 18);
const _: () = assert!(offset_of!(SlabDesc, capacity) == 20);
const _: () = assert!(offset_of!(SlabDesc, class_idx) == 22);
const _: () = assert!(offset_of!(SlabDesc, tenant_prev) == 24);
const _: () = assert!(offset_of!(SlabDesc, tenant_next) == 26);
const _: () = assert!(offset_of!(SlabDesc, class_prev) == 28);
const _: () = assert!(offset_of!(SlabDesc, class_next) == 30);

impl SlabDesc {
    /// Const empty descriptor value.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            base: 0,
            free_head: 0,
            tenant: TenantId::HOST,
            in_use: 0,
            capacity: 0,
            class_idx: 0,
            _pad: 0,
            tenant_prev: NONE_IDX,
            tenant_next: NONE_IDX,
            class_prev: NONE_IDX,
            class_next: NONE_IDX,
        }
    }
}

/// Validate a runtime Zircon page size (`[4096, MAX_PAGE_SIZE]`, power of 2) and
/// return its base-2 logarithm (`page_shift` in `12..=16`).
#[curry::verified]
pub fn validate_page_size(page_size: usize) -> Option<u8> {
    if page_size < MAX_SLAB_CLASS_BYTES
        || page_size > MAX_PAGE_SIZE
        || (page_size & (page_size - 1)) != 0
    {
        return None;
    }
    let mut shift: u8 = 0;
    let mut v = page_size;
    while v > 1 {
        v >>= 1;
        shift += 1;
    }
    Some(shift)
}

/// Map a non-zero effective allocation size (`max(size, align)`) in `1..=4096`
/// to its smallest enclosing power-of-2 size class index (`0..8`), or `None` if
/// `effective == 0` or `effective > 4096`.
#[curry::verified]
pub fn size_to_class(effective: usize) -> Option<u8> {
    if effective == 0 || effective > MAX_SLAB_CLASS_BYTES {
        return None;
    }
    if effective <= 32 {
        Some(0)
    } else if effective <= 64 {
        Some(1)
    } else if effective <= 128 {
        Some(2)
    } else if effective <= 256 {
        Some(3)
    } else if effective <= 512 {
        Some(4)
    } else if effective <= 1024 {
        Some(5)
    } else if effective <= 2048 {
        Some(6)
    } else {
        Some(7)
    }
}

/// Return the block size in bytes (`32 << class_idx`) for a valid class index `0..8`,
/// or `0` if out of range.
#[curry::verified]
pub fn class_block_size(class_idx: u8) -> usize {
    if (class_idx as usize) >= NUM_SIZE_CLASSES {
        return 0;
    }
    MIN_SLAB_CLASS_BYTES << (class_idx as usize)
}

/// Shift-xor hash of a page-aligned base address into `0..SLAB_HASH_CAP`.
/// Uses zero `mul`/`udiv`/`umulh` instructions and produces zero collisions for
/// contiguous pages at any runtime `page_shift`.
#[curry::verified]
pub fn hash_page_addr(base: usize, page_shift: u8) -> usize {
    let shift = (page_shift & 63) as usize;
    let p = base >> shift;
    (p ^ (p >> 9) ^ (p >> 18)) & SLAB_HASH_MASK
}

/// Map a single runtime-page-sized slab VMO into `vmar` and close the temporary
/// VMO handle unconditionally (zero leaked VMO handles).
#[curry::verified]
pub fn map_slab_page(vmar: &Vmar, page_size: usize) -> Result<usize, HeapError> {
    let vmo = Vmo::create(page_size as u64).map_err(|_| HeapError::OutOfMemory)?;
    // SAFETY: `vmar_offset == 0` without `SPECIFIC_OVERWRITE` asks Zircon for a fresh
    // unused virtual address range inside the compact sub-VMAR.
    let map_res =
        unsafe { vmar.map(0, &vmo, 0, page_size, VmarFlags::PERM_READ | VmarFlags::PERM_WRITE) };
    drop(vmo);
    let base = map_res.map_err(|_| HeapError::OutOfMemory)?;
    if base == 0 || (base & (page_size - 1)) != 0 || base > usize::MAX - page_size {
        if base != 0 {
            // SAFETY: Roll back invalid/unaligned fresh mapping before exposing it.
            unsafe {
                let _ = vmar.unmap(base, page_size);
            }
        }
        return Err(HeapError::VmarError);
    }
    Ok(base)
}

/// Initialize the intrusive singly-linked freelist across `capacity` blocks of
/// `block_size` bytes starting at `base`.
///
/// # Safety
///
/// `[base, base + capacity * block_size)` must be a freshly mapped, writable,
/// `block_size`-aligned (`>= 8`) region with no live references.
#[curry::verified]
pub unsafe fn init_slab_freelist(base: usize, block_size: usize, capacity: u16) {
    if capacity == 0 || block_size < size_of::<usize>() {
        return;
    }
    let mut cur = base;
    let mut rem = capacity;
    while rem > 1 {
        let next = cur + block_size;
        // SAFETY: Caller guarantees each block start is 8-byte aligned and writable.
        // Volatile write avoids LLVM loop-idiom libc/compiler-rt lowering.
        unsafe { write_volatile(cur as *mut usize, next) };
        cur = next;
        rem -= 1;
    }
    // SAFETY: Final block start is 8-byte aligned and writable inside the mapped slab.
    unsafe { write_volatile(cur as *mut usize, 0) };
}

/// Pop one block from `slab`'s intrusive freelist in O(1), clearing the 8-byte
/// link word before returning the block address (`0` if the freelist is empty).
///
/// # Safety
///
/// If `slab.free_head != 0`, it must point to a mapped, 8-byte-aligned free
/// block containing either `0` or another valid free block pointer.
#[curry::verified]
pub unsafe fn pop_free_block(slab: &mut SlabDesc) -> usize {
    let head = slab.free_head;
    if head == 0 {
        return 0;
    }
    // SAFETY: Caller guarantees `head` is a valid, mapped, 8-byte-aligned free block.
    let next = unsafe { read_volatile(head as *const usize) };
    // Clear the freelist link so stale heap pointers are never exposed to tenants.
    // SAFETY: `head` is uniquely owned by the allocator until returned.
    unsafe { write_volatile(head as *mut usize, 0) };
    slab.free_head = next;
    slab.in_use = slab.in_use.wrapping_add(1);
    head
}

/// Push `addr` back onto `slab`'s intrusive freelist in O(1) and decrement `in_use`.
///
/// # Safety
///
/// `addr` must be a uniquely owned, mapped, 8-byte-aligned block belonging to `slab`
/// with no remaining live references.
#[curry::verified]
pub unsafe fn push_free_block(slab: &mut SlabDesc, addr: usize) {
    let old_head = slab.free_head;
    // SAFETY: Caller transfers sole ownership of the aligned block at `addr`.
    unsafe { write_volatile(addr as *mut usize, old_head) };
    slab.free_head = addr;
    slab.in_use = slab.in_use.wrapping_sub(1);
}

/// O(1) expected lookup of a slab index by its page-aligned `base` address.
/// Returns `NONE_IDX` if not present.
#[curry::verified]
pub fn slab_hash_lookup(
    table: &[u16; SLAB_HASH_CAP],
    slabs: &[SlabDesc; MAX_SLABS],
    base: usize,
    page_shift: u8,
) -> u16 {
    if base == 0 {
        return NONE_IDX;
    }
    let mut pos = hash_page_addr(base, page_shift);
    let mut steps: usize = 0;
    while steps < SLAB_HASH_CAP {
        let idx = match table.get(pos) {
            Some(&v) => v,
            None => return NONE_IDX,
        };
        if idx == NONE_IDX {
            return NONE_IDX;
        }
        if let Some(desc) = slabs.get(idx as usize) {
            if desc.base == base {
                return idx;
            }
        }
        pos = (pos + 1) & SLAB_HASH_MASK;
        steps += 1;
    }
    NONE_IDX
}

/// Insert `(base -> slab_idx)` into the open-addressed slab hash table.
/// Returns `false` if `base == 0`, already present, or the table is full.
#[curry::verified]
pub fn slab_hash_insert(
    table: &mut [u16; SLAB_HASH_CAP],
    slabs: &[SlabDesc; MAX_SLABS],
    slab_idx: u16,
    base: usize,
    page_shift: u8,
) -> bool {
    if base == 0 || (slab_idx as usize) >= MAX_SLABS {
        return false;
    }
    let mut pos = hash_page_addr(base, page_shift);
    let mut steps: usize = 0;
    while steps < SLAB_HASH_CAP {
        let cur = match table.get(pos) {
            Some(&v) => v,
            None => return false,
        };
        if cur == NONE_IDX {
            if let Some(cell) = table.get_mut(pos) {
                *cell = slab_idx;
                return true;
            }
            return false;
        }
        if let Some(desc) = slabs.get(cur as usize) {
            if desc.base == base {
                return false;
            }
        }
        pos = (pos + 1) & SLAB_HASH_MASK;
        steps += 1;
    }
    false
}

/// Find the hash-table slot containing `base` (helper for [`slab_hash_remove`]).
#[curry::verified]
fn slab_hash_find_pos(
    table: &[u16; SLAB_HASH_CAP],
    slabs: &[SlabDesc; MAX_SLABS],
    base: usize,
    page_shift: u8,
) -> Option<usize> {
    let mut pos = hash_page_addr(base, page_shift);
    let mut steps: usize = 0;
    while steps < SLAB_HASH_CAP {
        let idx = match table.get(pos) {
            Some(&v) => v,
            None => return None,
        };
        if idx == NONE_IDX {
            return None;
        }
        if let Some(desc) = slabs.get(idx as usize) {
            if desc.base == base {
                return Some(pos);
            }
        }
        pos = (pos + 1) & SLAB_HASH_MASK;
        steps += 1;
    }
    None
}

/// Remove `base` from the open-addressed slab hash table using Knuth Algorithm R
/// backward-shift deletion (zero tombstones ever accumulate).
#[curry::verified]
pub fn slab_hash_remove(
    table: &mut [u16; SLAB_HASH_CAP],
    slabs: &[SlabDesc; MAX_SLABS],
    base: usize,
    page_shift: u8,
) -> bool {
    if base == 0 {
        return false;
    }
    let Some(start) = slab_hash_find_pos(table, slabs, base, page_shift) else {
        return false;
    };
    let mut hole = start;
    let mut cur = (start + 1) & SLAB_HASH_MASK;
    let mut steps: usize = 0;
    while steps < SLAB_HASH_CAP {
        let idx = match table.get(cur) {
            Some(&v) => v,
            None => break,
        };
        if idx == NONE_IDX {
            break;
        }
        let cur_base = match slabs.get(idx as usize) {
            Some(d) => d.base,
            None => break,
        };
        let home = hash_page_addr(cur_base, page_shift);
        let dist_cur = cur.wrapping_sub(home) & SLAB_HASH_MASK;
        let dist_hole = hole.wrapping_sub(home) & SLAB_HASH_MASK;
        if dist_hole < dist_cur {
            if let Some(cell) = table.get_mut(hole) {
                *cell = idx;
            }
            hole = cur;
        }
        cur = (cur + 1) & SLAB_HASH_MASK;
        steps += 1;
    }
    if let Some(cell) = table.get_mut(hole) {
        *cell = NONE_IDX;
    }
    true
}

/// Push `idx` onto the front of a tenant's doubly-linked `slab_head` list in O(1).
#[curry::verified]
pub fn link_slab_to_tenant(slabs: &mut [SlabDesc; MAX_SLABS], head: &mut u16, idx: u16) {
    let old_head = *head;
    if let Some(cur) = slabs.get_mut(idx as usize) {
        cur.tenant_prev = NONE_IDX;
        cur.tenant_next = old_head;
    } else {
        return;
    }
    if old_head != NONE_IDX {
        if let Some(next_desc) = slabs.get_mut(old_head as usize) {
            next_desc.tenant_prev = idx;
        }
    }
    *head = idx;
}

/// Remove `idx` from a tenant's doubly-linked `slab_head` list in O(1).
#[curry::verified]
pub fn unlink_slab_from_tenant(slabs: &mut [SlabDesc; MAX_SLABS], head: &mut u16, idx: u16) {
    let (prev, next) = match slabs.get_mut(idx as usize) {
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
        if let Some(p) = slabs.get_mut(prev as usize) {
            p.tenant_next = next;
        }
    } else if *head == idx {
        *head = next;
    }
    if next != NONE_IDX {
        if let Some(n) = slabs.get_mut(next as usize) {
            n.tenant_prev = prev;
        }
    }
}

/// Push `idx` onto the front of a `(tenant, class)` non-full slab list in O(1).
#[curry::verified]
pub fn link_slab_to_class(slabs: &mut [SlabDesc; MAX_SLABS], head: &mut u16, idx: u16) {
    let old_head = *head;
    if let Some(cur) = slabs.get_mut(idx as usize) {
        cur.class_prev = NONE_IDX;
        cur.class_next = old_head;
    } else {
        return;
    }
    if old_head != NONE_IDX {
        if let Some(next_desc) = slabs.get_mut(old_head as usize) {
            next_desc.class_prev = idx;
        }
    }
    *head = idx;
}

/// Remove `idx` from a `(tenant, class)` non-full slab list in O(1).
#[curry::verified]
pub fn unlink_slab_from_class(slabs: &mut [SlabDesc; MAX_SLABS], head: &mut u16, idx: u16) {
    let (prev, next) = match slabs.get_mut(idx as usize) {
        Some(cur) => {
            let p = cur.class_prev;
            let n = cur.class_next;
            cur.class_prev = NONE_IDX;
            cur.class_next = NONE_IDX;
            (p, n)
        }
        None => return,
    };
    if prev != NONE_IDX {
        if let Some(p) = slabs.get_mut(prev as usize) {
            p.class_next = next;
        }
    } else if *head == idx {
        *head = next;
    }
    if next != NONE_IDX {
        if let Some(n) = slabs.get_mut(next as usize) {
            n.class_prev = prev;
        }
    }
}
