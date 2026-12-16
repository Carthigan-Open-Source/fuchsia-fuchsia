// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Guarded Zircon VMO/VMAR region allocation (`//src/vx/visor/region`).
//!
//! Provides runtime-page-size-aware guarded VMO/VMAR region allocation
//! ([`alloc_guarded_region`], [`alloc_guarded_region_into`], [`free_region`])
//! and RAII mapping ownership ([`GuardedRegion`]) with automatic unmap on drop
//! and slice access.
//!
//! Queries the runtime kernel page size via [`vx_zx::system_get_page_size`] so
//! binaries operate cleanly on both 4 KiB and 16 KiB (up to 64 KiB) AArch64
//! kernels.
#![no_std]

use core::mem::{ManuallyDrop, MaybeUninit};
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

use vx_zx::{Status, Unowned, Vmar, VmarFlags, Vmo};

/// Upper bound on runtime AArch64 page size (`ZX_MAX_PAGE_SIZE = 64 KiB`),
/// ensuring `usable_bytes + 2 * page_size` never overflows `usize`.
pub const MAX_PAGE_SIZE: usize = 64 * 1024;

/// Upper bound on a single guarded region allocation (1 GiB), ensuring
/// `usable_bytes + 2 * page_size` never overflows `usize` and `usable_bytes`
/// fits losslessly in `u32`.
pub const MAX_REGION_BYTES: usize = 1usize << 30;

const _: () = assert!(MAX_REGION_BYTES <= u32::MAX as usize);
const _: () = assert!(MAX_PAGE_SIZE != 0 && (MAX_PAGE_SIZE & (MAX_PAGE_SIZE - 1)) == 0);

/// Return `true` iff `page_size` is a non-zero power of two `<= MAX_PAGE_SIZE`.
#[inline(always)]
const fn is_valid_page_size(page_size: usize) -> bool {
    page_size != 0 && (page_size & (page_size - 1)) == 0 && page_size <= MAX_PAGE_SIZE
}

/// Out-parameter core for [`alloc_guarded_region`] avoiding indirect
/// `SRET(x8)` returns.
///
/// Allocates a dedicated child VMAR of `usable_bytes + 2 * page_size` inside
/// `vmar_root` and maps a zero-filled, read-write [`Vmo`] of `usable_bytes`
/// (must be non-zero, aligned to the runtime system page size, and
/// `<= MAX_REGION_BYTES`) at `SPECIFIC` offset `page_size`. Dropping the child
/// VMAR handle leaves the child VMAR reserved inside `vmar_root`, permanently
/// reserving the lower and upper unmapped guard pages against sibling
/// allocations (including inside a `ZX_VM_COMPACT` parent VMAR) until
/// [`free_region`] unmaps the full child VMAR span.
///
/// The temporary [`Vmo`] and child [`Vmar`] handles are closed unconditionally
/// on both success and failure (destroying the child VMAR on rollback) so zero
/// handles or VMAR reservations leak.
#[curry::verified]
pub fn alloc_guarded_region_into(
    vmar_root: &Vmar,
    usable_bytes: usize,
    out_base: &mut usize,
) -> Result<(), Status> {
    *out_base = 0;
    let page_size = vx_zx::system_get_page_size();
    if !is_valid_page_size(page_size) {
        return Err(Status::INVALID_ARGS);
    }
    let page_mask = page_size - 1;
    if usable_bytes == 0 || (usable_bytes & page_mask) != 0 || usable_bytes > MAX_REGION_BYTES {
        return Err(Status::INVALID_ARGS);
    }

    let total_bytes = usable_bytes + (2 * page_size);
    let child_flags =
        VmarFlags::CAN_MAP_READ | VmarFlags::CAN_MAP_WRITE | VmarFlags::CAN_MAP_SPECIFIC;
    let (child_vmar, _raw_base) = vmar_root.allocate(0, total_bytes, child_flags)?;

    let vmo = match Vmo::create(usable_bytes as u64) {
        Ok(vmo) => vmo,
        Err(err) => {
            // SAFETY: `child_vmar` is freshly allocated with zero mappings.
            let _ = unsafe { child_vmar.destroy() };
            return Err(err);
        }
    };
    // SAFETY: `child_vmar` is exclusively owned, has size `usable_bytes + 2 * page_size`,
    // and contains zero mappings, so mapping `usable_bytes` at offset `page_size` leaves
    // lower `[0, page_size)` and upper `[page_size + usable_bytes, total_bytes)` unmapped.
    let map_res = unsafe {
        child_vmar.map(
            page_size,
            &vmo,
            0,
            usable_bytes,
            VmarFlags::SPECIFIC | VmarFlags::PERM_READ | VmarFlags::PERM_WRITE,
        )
    };
    drop(vmo);
    let usable_base = match map_res {
        Ok(addr) => addr,
        Err(err) => {
            // SAFETY: `child_vmar` contains zero mappings because `map` failed.
            let _ = unsafe { child_vmar.destroy() };
            return Err(err);
        }
    };
    // Closing `child_vmar` keeps its address-space reservation and mapping live
    // inside `vmar_root` until `free_region` unmaps `[usable_base - page_size,
    // usable_base + usable_bytes + page_size)`.
    drop(child_vmar);
    *out_base = usable_base;
    Ok(())
}

/// Allocate a zero-filled, read-write virtual memory region of `usable_bytes`
/// (must be non-zero, aligned to the runtime system page size, and
/// `<= MAX_REGION_BYTES`) inside `vmar_root` flanked by unmapped lower and
/// upper guard pages of one runtime page each, returning its base address.
///
/// Queries the runtime kernel page size via [`vx_zx::system_get_page_size`] so
/// binaries operate cleanly on both 4 KiB and 16 KiB AArch64 kernels.
///
/// The temporary [`Vmo`] is closed unconditionally right after `vmar_root.map`
/// (on both success and failure) via RAII so zero VMO handles leak.
#[inline(always)]
pub fn alloc_guarded_region(vmar_root: &Vmar, usable_bytes: usize) -> Result<usize, Status> {
    let mut base = 0usize;
    alloc_guarded_region_into(vmar_root, usable_bytes, &mut base)?;
    Ok(base)
}

/// Unmap a guarded region `[base, base + usable_bytes)` and destroy its
/// enclosing guard-page child VMAR `[base - page_size, base + usable_bytes + page_size)`
/// inside `vmar_root`.
///
/// # Safety
///
/// The caller must ensure `[base, base + usable_bytes)` was allocated by
/// [`alloc_guarded_region`] / [`alloc_guarded_region_into`] inside `vmar_root`
/// and that no live references, active stack frames, or executing code remain
/// inside `[base, base + usable_bytes)`.
#[curry::verified]
pub unsafe fn free_region(
    vmar_root: &Vmar,
    base: usize,
    usable_bytes: usize,
) -> Result<(), Status> {
    let page_size = vx_zx::system_get_page_size();
    if !is_valid_page_size(page_size) {
        return Err(Status::INVALID_ARGS);
    }
    let page_mask = page_size - 1;
    if base < page_size
        || (base & page_mask) != 0
        || usable_bytes == 0
        || usable_bytes > MAX_REGION_BYTES
        || (usable_bytes & page_mask) != 0
        || base > usize::MAX - (usable_bytes + page_size)
    {
        return Err(Status::INVALID_ARGS);
    }
    // SAFETY: Caller guarantees `[base, base + usable_bytes)` is a guarded region
    // allocated inside `vmar_root` with no live references or active code/stack;
    // unmapping the full child-VMAR span atomically unmaps the VMO and destroys
    // the enclosing guard-page child VMAR.
    unsafe { vmar_root.unmap(base - page_size, usable_bytes + (2 * page_size)) }
}

/// Owned RAII handle to a zero-filled, read-write guarded virtual memory
/// region `[base, base + len)` mapped inside a borrowed [`Vmar`], flanked by
/// unmapped lower and upper guard pages of one runtime page each.
///
/// Automatically unmaps `[base, base + len)` on [`Drop`] via [`free_region`],
/// preventing silent VMAR mapping leaks on early returns or error paths.
/// Call [`GuardedRegion::unmap`] to observe any teardown [`Status`], or
/// [`GuardedRegion::into_raw_parts`] to transfer manual ownership (e.g. for a
/// guarded stack or `'static` workspace).
///
/// Layout (`#[repr(C)]`, 16 bytes, 8-byte aligned):
/// - `+0`:  `base: NonNull<u8>`          (non-null runtime-page-aligned base address)
/// - `+8`:  `len: u32`                   (usable byte length, `0 < len <= MAX_REGION_BYTES`)
/// - `+12`: `vmar: Unowned<'vmar, Vmar>` (borrowed owning VMAR handle)
#[curry::opaque(drop = Self::on_drop)]
#[repr(C)]
pub struct GuardedRegion<'vmar> {
    base: NonNull<u8>,
    len: u32,
    vmar: Unowned<'vmar, Vmar>,
}

const _: () = assert!(core::mem::size_of::<GuardedRegion<'static>>() == 16);
const _: () = assert!(core::mem::align_of::<GuardedRegion<'static>>() == 8);

impl<'vmar> GuardedRegion<'vmar> {
    /// Out-parameter constructor for [`GuardedRegion`] avoiding indirect
    /// `SRET(x8)` returns.
    ///
    /// Allocates a zero-filled, read-write guarded region of `usable_bytes`
    /// inside `vmar` (which must belong to the current process's address space)
    /// and initializes `out` on success.
    #[curry::verified]
    pub fn create_into(
        vmar: &'vmar Vmar,
        usable_bytes: usize,
        out: &mut MaybeUninit<Self>,
    ) -> Result<(), Status> {
        let base = alloc_guarded_region(vmar, usable_bytes)?;
        let Some(ptr) = NonNull::new(base as *mut u8) else {
            return Err(Status::INTERNAL);
        };
        // SAFETY: `vmar` is borrowed for `'vmar`, so its underlying Zircon handle remains
        // live and refers to the owning `Vmar` for the entire lifetime of `Self`.
        let vmar_unowned = unsafe { Unowned::from_raw_handle(vmar.raw_handle()) };
        out.write(Self { base: ptr, len: usable_bytes as u32, vmar: vmar_unowned });
        Ok(())
    }

    /// Allocate a zero-filled, read-write guarded region of `usable_bytes`
    /// inside `vmar` (which must belong to the current process's address space).
    #[inline(always)]
    pub fn new(vmar: &'vmar Vmar, usable_bytes: usize) -> Result<Self, Status> {
        let mut slot = MaybeUninit::uninit();
        Self::create_into(vmar, usable_bytes, &mut slot)?;
        // SAFETY: `create_into` returned `Ok(())`, having initialized `slot`.
        Ok(unsafe { slot.assume_init() })
    }

    /// Take RAII ownership of a previously allocated guarded mapping
    /// `[base, base + len)` inside `vmar`.
    ///
    /// Validates runtime page size, non-zero `len <= MAX_REGION_BYTES`,
    /// runtime page alignment of both `base` and `len`, and `base + len`
    /// non-overflow so [`Drop`] can never fail with `INVALID_ARGS` and leak the
    /// mapping.
    ///
    /// # Safety
    ///
    /// - `vmar` must belong to the current process's address space and own the
    ///   live, initialized, read-write mapping `[base, base + len)`.
    /// - The caller must transfer sole ownership with no aliasing references,
    ///   active stack frames, or executing code inside `[base, base + len)`.
    #[inline(always)]
    pub unsafe fn from_raw_parts(
        vmar: &'vmar Vmar,
        base: NonNull<u8>,
        len: usize,
    ) -> Result<Self, Status> {
        let page_size = vx_zx::system_get_page_size();
        if !is_valid_page_size(page_size) {
            return Err(Status::INVALID_ARGS);
        }
        let page_mask = page_size - 1;
        let base_addr = base.as_ptr() as usize;
        if len == 0
            || len > MAX_REGION_BYTES
            || base_addr < page_size
            || (base_addr & page_mask) != 0
            || (len & page_mask) != 0
            || base_addr > usize::MAX - (len + page_size)
        {
            return Err(Status::INVALID_ARGS);
        }
        // SAFETY: `vmar` is borrowed for `'vmar`, keeping its handle live for `Self`.
        let vmar_unowned = unsafe { Unowned::from_raw_handle(vmar.raw_handle()) };
        Ok(Self { base, len: len as u32, vmar: vmar_unowned })
    }

    /// Explicitly unmap `[base, base + len)` from the owning [`Vmar`] and
    /// return any teardown [`Status`], consuming `self` so [`Drop`] does not
    /// unmap a second time.
    #[curry::verified]
    pub fn unmap(self) -> Result<(), Status> {
        let this = ManuallyDrop::new(self);
        // SAFETY: `this` exclusively owns `[base, base + len)` with no live
        // references or active code/stack frames, and `ManuallyDrop` suppresses `Drop`.
        unsafe { free_region(&this.vmar, this.base.as_ptr() as usize, this.len as usize) }
    }

    /// Release RAII ownership and return `(base, len)` without unmapping the
    /// region.
    ///
    /// The caller becomes responsible for eventually calling [`free_region`]
    /// (or intentionally retaining the mapping, e.g. for a guarded stack).
    #[inline(always)]
    pub fn into_raw_parts(self) -> (NonNull<u8>, usize) {
        let this = ManuallyDrop::new(self);
        (this.base, this.len as usize)
    }

    /// Return the base virtual address of this mapping.
    #[curry::verified]
    pub fn base(&self) -> usize {
        self.base.as_ptr() as usize
    }

    /// Return the non-null base pointer of this mapping.
    #[curry::verified]
    pub fn as_non_null(&self) -> NonNull<u8> {
        self.base
    }

    /// Return a read-only raw pointer to the base of this mapping.
    #[curry::verified]
    pub fn as_ptr(&self) -> *const u8 {
        self.base.as_ptr()
    }

    /// Return a mutable raw pointer to the base of this mapping.
    #[curry::verified]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.base.as_ptr()
    }

    /// Return the usable byte length of this mapping.
    #[curry::verified]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// Return `true` iff this mapping has zero usable length (always `false`
    /// for regions created via [`GuardedRegion::new`]).
    #[curry::verified]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrow the entire mapped region as an immutable byte slice.
    #[curry::verified]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self` exclusively owns the live, zero-initialized mapping
        // `[self.base, self.base + self.len)` for the duration of `&self`.
        unsafe { core::slice::from_raw_parts(self.base.as_ptr(), self.len as usize) }
    }

    /// Borrow the entire mapped region as a mutable byte slice.
    #[curry::verified]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self` exclusively owns the live, zero-initialized RW mapping
        // `[self.base, self.base + self.len)` for the duration of `&mut self`.
        unsafe { core::slice::from_raw_parts_mut(self.base.as_ptr(), self.len as usize) }
    }

    /// Pre-drop teardown hook invoked by `#[curry::opaque(drop = Self::on_drop)]`'s
    /// generated non-inlined [`GuardedRegion::sealed_drop`].
    #[inline(always)]
    fn on_drop(&mut self) {
        // SAFETY: `self` exclusively owns `[base, base + len)` and Rust's borrow rules
        // guarantee no live references into the mapping remain when `drop` runs.
        let _ = unsafe { free_region(&self.vmar, self.base.as_ptr() as usize, self.len as usize) };
    }
}

impl Deref for GuardedRegion<'_> {
    type Target = [u8];

    #[inline(always)]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl DerefMut for GuardedRegion<'_> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

impl AsRef<[u8]> for GuardedRegion<'_> {
    #[inline(always)]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsMut<[u8]> for GuardedRegion<'_> {
    #[inline(always)]
    fn as_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}
