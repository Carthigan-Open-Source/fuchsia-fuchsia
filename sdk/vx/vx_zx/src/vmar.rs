// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Virtual Memory Address Region (`ZX_OBJ_TYPE_VMAR`), mirroring
//! upstream `sdk/vx/zx/src/vmar.rs`, plus [`ChildVmar`] for safe manipulation
//! of a child process's disjoint address space.

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_VM_ALIGN_1GB, ZX_VM_ALIGN_1KB, ZX_VM_ALIGN_1MB, ZX_VM_ALIGN_2GB,
    ZX_VM_ALIGN_2KB, ZX_VM_ALIGN_2MB, ZX_VM_ALIGN_4GB, ZX_VM_ALIGN_4KB, ZX_VM_ALIGN_4MB,
    ZX_VM_ALIGN_8KB, ZX_VM_ALIGN_8MB, ZX_VM_ALIGN_16KB, ZX_VM_ALIGN_16MB, ZX_VM_ALIGN_32KB,
    ZX_VM_ALIGN_32MB, ZX_VM_ALIGN_64KB, ZX_VM_ALIGN_64MB, ZX_VM_ALIGN_128KB, ZX_VM_ALIGN_128MB,
    ZX_VM_ALIGN_256KB, ZX_VM_ALIGN_256MB, ZX_VM_ALIGN_512KB, ZX_VM_ALIGN_512MB, ZX_VM_ALIGN_BASE,
    ZX_VM_ALLOW_FAULTS, ZX_VM_CAN_MAP_EXECUTE, ZX_VM_CAN_MAP_READ, ZX_VM_CAN_MAP_SPECIFIC,
    ZX_VM_CAN_MAP_WRITE, ZX_VM_COMPACT, ZX_VM_FAULT_BEYOND_STREAM_SIZE, ZX_VM_MAP_RANGE,
    ZX_VM_OFFSET_IS_UPPER_LIMIT, ZX_VM_PERM_EXECUTE, ZX_VM_PERM_READ,
    ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED, ZX_VM_PERM_WRITE, ZX_VM_REQUIRE_NON_RESIZABLE,
    ZX_VM_SPECIFIC, ZX_VM_SPECIFIC_OVERWRITE, ZxHandle, ZxVaddr, ZxVmOption, zx_vm_align,
    zx_vmar_allocate, zx_vmar_destroy, zx_vmar_map, zx_vmar_protect, zx_vmar_unmap,
};

use crate::bitflags::impl_bitflags;
use crate::handle::{AsHandleRef, Handle, HandleRef, NullableHandle, impl_handle_based};
use crate::rights::Rights;
use crate::status::Status;
use crate::vmo::Vmo;

/// Safe flags for [`Vmar::map`] / [`Vmar::allocate`] (`zx_vm_option_t`),
/// mirroring upstream `zx::VmarFlags`.
///
/// Overwriting existing mappings via `ZX_VM_SPECIFIC_OVERWRITE` is separated
/// into [`VmarFlagsExtended`] (used with [`Vmar::map_unsafe`]), matching
/// upstream `sdk/rust/zx/src/vmar.rs`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct VmarFlags(ZxVmOption);

impl VmarFlags {
    pub const EMPTY: Self = Self(0);
    pub const PERM_READ: Self = Self(ZX_VM_PERM_READ);
    pub const PERM_WRITE: Self = Self(ZX_VM_PERM_WRITE);
    pub const PERM_EXECUTE: Self = Self(ZX_VM_PERM_EXECUTE);
    pub const COMPACT: Self = Self(ZX_VM_COMPACT);
    pub const SPECIFIC: Self = Self(ZX_VM_SPECIFIC);
    pub const CAN_MAP_SPECIFIC: Self = Self(ZX_VM_CAN_MAP_SPECIFIC);
    pub const CAN_MAP_READ: Self = Self(ZX_VM_CAN_MAP_READ);
    pub const CAN_MAP_WRITE: Self = Self(ZX_VM_CAN_MAP_WRITE);
    pub const CAN_MAP_EXECUTE: Self = Self(ZX_VM_CAN_MAP_EXECUTE);
    pub const MAP_RANGE: Self = Self(ZX_VM_MAP_RANGE);
    pub const REQUIRE_NON_RESIZABLE: Self = Self(ZX_VM_REQUIRE_NON_RESIZABLE);
    pub const ALLOW_FAULTS: Self = Self(ZX_VM_ALLOW_FAULTS);
    pub const OFFSET_IS_UPPER_LIMIT: Self = Self(ZX_VM_OFFSET_IS_UPPER_LIMIT);
    pub const PERM_READ_IF_XOM_UNSUPPORTED: Self = Self(ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED);
    pub const FAULT_BEYOND_STREAM_SIZE: Self = Self(ZX_VM_FAULT_BEYOND_STREAM_SIZE);

    pub const ALIGN_1KB: Self = Self(ZX_VM_ALIGN_1KB);
    pub const ALIGN_2KB: Self = Self(ZX_VM_ALIGN_2KB);
    pub const ALIGN_4KB: Self = Self(ZX_VM_ALIGN_4KB);
    pub const ALIGN_8KB: Self = Self(ZX_VM_ALIGN_8KB);
    pub const ALIGN_16KB: Self = Self(ZX_VM_ALIGN_16KB);
    pub const ALIGN_32KB: Self = Self(ZX_VM_ALIGN_32KB);
    pub const ALIGN_64KB: Self = Self(ZX_VM_ALIGN_64KB);
    pub const ALIGN_128KB: Self = Self(ZX_VM_ALIGN_128KB);
    pub const ALIGN_256KB: Self = Self(ZX_VM_ALIGN_256KB);
    pub const ALIGN_512KB: Self = Self(ZX_VM_ALIGN_512KB);
    pub const ALIGN_1MB: Self = Self(ZX_VM_ALIGN_1MB);
    pub const ALIGN_2MB: Self = Self(ZX_VM_ALIGN_2MB);
    pub const ALIGN_4MB: Self = Self(ZX_VM_ALIGN_4MB);
    pub const ALIGN_8MB: Self = Self(ZX_VM_ALIGN_8MB);
    pub const ALIGN_16MB: Self = Self(ZX_VM_ALIGN_16MB);
    pub const ALIGN_32MB: Self = Self(ZX_VM_ALIGN_32MB);
    pub const ALIGN_64MB: Self = Self(ZX_VM_ALIGN_64MB);
    pub const ALIGN_128MB: Self = Self(ZX_VM_ALIGN_128MB);
    pub const ALIGN_256MB: Self = Self(ZX_VM_ALIGN_256MB);
    pub const ALIGN_512MB: Self = Self(ZX_VM_ALIGN_512MB);
    pub const ALIGN_1GB: Self = Self(ZX_VM_ALIGN_1GB);
    pub const ALIGN_2GB: Self = Self(ZX_VM_ALIGN_2GB);
    pub const ALIGN_4GB: Self = Self(ZX_VM_ALIGN_4GB);

    const ALL_BITS: ZxVmOption = ZX_VM_PERM_READ
        | ZX_VM_PERM_WRITE
        | ZX_VM_PERM_EXECUTE
        | ZX_VM_COMPACT
        | ZX_VM_SPECIFIC
        | ZX_VM_CAN_MAP_SPECIFIC
        | ZX_VM_CAN_MAP_READ
        | ZX_VM_CAN_MAP_WRITE
        | ZX_VM_CAN_MAP_EXECUTE
        | ZX_VM_MAP_RANGE
        | ZX_VM_REQUIRE_NON_RESIZABLE
        | ZX_VM_ALLOW_FAULTS
        | ZX_VM_OFFSET_IS_UPPER_LIMIT
        | ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED
        | ZX_VM_FAULT_BEYOND_STREAM_SIZE
        | (0xff << ZX_VM_ALIGN_BASE);

    /// Encode a power-of-2 alignment exponent (`10..=32`, or `0` for default)
    /// into [`VmarFlags`] bits `[31:24]`.
    #[inline(always)]
    pub const fn align(pow2: u32) -> Self {
        Self(zx_vm_align(pow2))
    }
}

impl_bitflags!(VmarFlags, ZxVmOption, EMPTY, Self::ALL_BITS);

/// Full VMAR flags including [`Self::SPECIFIC_OVERWRITE`], mirroring upstream
/// `zx::VmarFlagsExtended`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct VmarFlagsExtended(ZxVmOption);

impl VmarFlagsExtended {
    pub const EMPTY: Self = Self(0);
    pub const PERM_READ: Self = Self(ZX_VM_PERM_READ);
    pub const PERM_WRITE: Self = Self(ZX_VM_PERM_WRITE);
    pub const PERM_EXECUTE: Self = Self(ZX_VM_PERM_EXECUTE);
    pub const COMPACT: Self = Self(ZX_VM_COMPACT);
    pub const SPECIFIC: Self = Self(ZX_VM_SPECIFIC);
    pub const SPECIFIC_OVERWRITE: Self = Self(ZX_VM_SPECIFIC_OVERWRITE);
    pub const CAN_MAP_SPECIFIC: Self = Self(ZX_VM_CAN_MAP_SPECIFIC);
    pub const CAN_MAP_READ: Self = Self(ZX_VM_CAN_MAP_READ);
    pub const CAN_MAP_WRITE: Self = Self(ZX_VM_CAN_MAP_WRITE);
    pub const CAN_MAP_EXECUTE: Self = Self(ZX_VM_CAN_MAP_EXECUTE);
    pub const MAP_RANGE: Self = Self(ZX_VM_MAP_RANGE);
    pub const REQUIRE_NON_RESIZABLE: Self = Self(ZX_VM_REQUIRE_NON_RESIZABLE);
    pub const ALLOW_FAULTS: Self = Self(ZX_VM_ALLOW_FAULTS);
    pub const OFFSET_IS_UPPER_LIMIT: Self = Self(ZX_VM_OFFSET_IS_UPPER_LIMIT);
    pub const PERM_READ_IF_XOM_UNSUPPORTED: Self = Self(ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED);
    pub const FAULT_BEYOND_STREAM_SIZE: Self = Self(ZX_VM_FAULT_BEYOND_STREAM_SIZE);

    pub const ALIGN_1KB: Self = Self(ZX_VM_ALIGN_1KB);
    pub const ALIGN_2KB: Self = Self(ZX_VM_ALIGN_2KB);
    pub const ALIGN_4KB: Self = Self(ZX_VM_ALIGN_4KB);
    pub const ALIGN_8KB: Self = Self(ZX_VM_ALIGN_8KB);
    pub const ALIGN_16KB: Self = Self(ZX_VM_ALIGN_16KB);
    pub const ALIGN_32KB: Self = Self(ZX_VM_ALIGN_32KB);
    pub const ALIGN_64KB: Self = Self(ZX_VM_ALIGN_64KB);
    pub const ALIGN_128KB: Self = Self(ZX_VM_ALIGN_128KB);
    pub const ALIGN_256KB: Self = Self(ZX_VM_ALIGN_256KB);
    pub const ALIGN_512KB: Self = Self(ZX_VM_ALIGN_512KB);
    pub const ALIGN_1MB: Self = Self(ZX_VM_ALIGN_1MB);
    pub const ALIGN_2MB: Self = Self(ZX_VM_ALIGN_2MB);
    pub const ALIGN_4MB: Self = Self(ZX_VM_ALIGN_4MB);
    pub const ALIGN_8MB: Self = Self(ZX_VM_ALIGN_8MB);
    pub const ALIGN_16MB: Self = Self(ZX_VM_ALIGN_16MB);
    pub const ALIGN_32MB: Self = Self(ZX_VM_ALIGN_32MB);
    pub const ALIGN_64MB: Self = Self(ZX_VM_ALIGN_64MB);
    pub const ALIGN_128MB: Self = Self(ZX_VM_ALIGN_128MB);
    pub const ALIGN_256MB: Self = Self(ZX_VM_ALIGN_256MB);
    pub const ALIGN_512MB: Self = Self(ZX_VM_ALIGN_512MB);
    pub const ALIGN_1GB: Self = Self(ZX_VM_ALIGN_1GB);
    pub const ALIGN_2GB: Self = Self(ZX_VM_ALIGN_2GB);
    pub const ALIGN_4GB: Self = Self(ZX_VM_ALIGN_4GB);

    const ALL_BITS: ZxVmOption = VmarFlags::ALL_BITS | ZX_VM_SPECIFIC_OVERWRITE;

    /// Encode a power-of-2 alignment exponent (`10..=32`, or `0` for default)
    /// into [`VmarFlagsExtended`] bits `[31:24]`.
    #[inline(always)]
    pub const fn align(pow2: u32) -> Self {
        Self(zx_vm_align(pow2))
    }
}

impl_bitflags!(VmarFlagsExtended, ZxVmOption, EMPTY, Self::ALL_BITS);

impl From<VmarFlags> for VmarFlagsExtended {
    #[inline(always)]
    fn from(flags: VmarFlags) -> Self {
        Self(flags.bits())
    }
}

impl_handle_based!(
    /// Owned RAII handle to a Zircon Virtual Memory Address Region (`ZX_OBJ_TYPE_VMAR`).
    Vmar
);

impl Vmar {
    /// Allocate a subregion of `size` bytes inside this VMAR at `vmar_offset`
    /// with `flags` via `zx_vmar_allocate`, returning `(child_vmar, child_addr)`.
    ///
    /// Safe because `zx_vmar_allocate` only reserves unmapped address space and
    /// never overwrites or unmaps existing mappings.
    #[inline(always)]
    pub fn allocate(
        &self,
        vmar_offset: usize,
        size: usize,
        flags: VmarFlags,
    ) -> Result<(Vmar, usize), Status> {
        let mut child_h: ZxHandle = ZX_HANDLE_INVALID;
        let mut child_addr: ZxVaddr = 0;
        // SAFETY: `self` is a borrowed handle and `child_h`/`child_addr` are valid writable
        // out-pointers; `zx_vmar_allocate` never modifies or unmaps existing mappings.
        let st = unsafe {
            zx_vmar_allocate(
                self.raw_handle(),
                flags.bits(),
                vmar_offset,
                size,
                &mut child_h as *mut ZxHandle,
                &mut child_addr as *mut ZxVaddr,
            )
        };
        Status::ok(st)?;
        // SAFETY: `zx_vmar_allocate` returned `ZX_OK`, transferring sole ownership of `child_h`.
        Ok((unsafe { Vmar::from_raw(child_h) }, child_addr))
    }

    /// Map `len` bytes of `vmo` starting at `vmo_offset` into this VMAR at
    /// `vmar_offset` with `flags` via `zx_vmar_map`, returning the mapped
    /// virtual address.
    ///
    /// # Safety
    ///
    /// The caller must ensure the resulting mapping (including any raw bits via
    /// [`VmarFlags::from_bits_retain`]) does not overwrite or alias active code,
    /// stack pages, or memory backing live Rust references.
    #[inline(always)]
    pub unsafe fn map(
        &self,
        vmar_offset: usize,
        vmo: &Vmo,
        vmo_offset: u64,
        len: usize,
        flags: VmarFlags,
    ) -> Result<usize, Status> {
        // SAFETY: Caller upholds all mapping safety invariants for `flags`.
        unsafe {
            self.map_unsafe(vmar_offset, vmo, vmo_offset, len, VmarFlagsExtended::from(flags))
        }
    }

    /// Directly invoke `zx_vmar_map` with [`VmarFlagsExtended`] (including
    /// [`VmarFlagsExtended::SPECIFIC_OVERWRITE`]), mirroring upstream
    /// `zx::Vmar::map_unsafe`.
    ///
    /// # Safety
    ///
    /// The caller must ensure the resulting mapping (especially when using
    /// [`VmarFlagsExtended::SPECIFIC_OVERWRITE`]) does not overwrite or alias
    /// active code, stack pages, or memory backing live Rust references.
    #[inline(always)]
    pub unsafe fn map_unsafe(
        &self,
        vmar_offset: usize,
        vmo: &Vmo,
        vmo_offset: u64,
        len: usize,
        flags: VmarFlagsExtended,
    ) -> Result<usize, Status> {
        let mut mapped_addr: ZxVaddr = 0;
        // SAFETY: `self` and `vmo` are valid handle values, `mapped_addr` is a valid out-pointer,
        // and the caller guarantees the requested mapping does not clobber live memory.
        let st = unsafe {
            zx_vmar_map(
                self.raw_handle(),
                flags.bits(),
                vmar_offset,
                vmo.raw_handle(),
                vmo_offset,
                len,
                &mut mapped_addr as *mut ZxVaddr,
            )
        };
        Status::ok(st)?;
        Ok(mapped_addr)
    }

    /// Unmap `[addr, addr + len)` from this VMAR via `zx_vmar_unmap`.
    ///
    /// # Safety
    ///
    /// The caller must ensure no live references or active code/stack pointers
    /// remain inside `[addr, addr + len)`.
    #[inline(always)]
    pub unsafe fn unmap(&self, addr: usize, len: usize) -> Result<(), Status> {
        // SAFETY: `self` is a valid VMAR handle and the caller guarantees `[addr, addr + len)`
        // contains no live references, active code, or active stack frames.
        let st = unsafe { zx_vmar_unmap(self.raw_handle(), addr as ZxVaddr, len) };
        Status::ok(st)
    }

    /// Alter page access protections for `[addr, addr + len)` inside this VMAR
    /// via `zx_vmar_protect`.
    ///
    /// # Safety
    ///
    /// The caller must ensure no live references or executing code rely on
    /// permissions being revoked from `[addr, addr + len)`.
    #[inline(always)]
    pub unsafe fn protect(&self, addr: usize, len: usize, flags: VmarFlags) -> Result<(), Status> {
        // SAFETY: `self` is a valid VMAR handle and the caller guarantees reducing
        // permissions on `[addr, addr + len)` does not violate live references.
        let st = unsafe { zx_vmar_protect(self.raw_handle(), flags.bits(), addr as ZxVaddr, len) };
        Status::ok(st)
    }

    /// Destroy this VMAR and unmap all mappings and subregions contained within
    /// it via `zx_vmar_destroy`.
    ///
    /// # Safety
    ///
    /// The caller must ensure no live references, active stack frames, or
    /// executing code reside anywhere inside this VMAR.
    #[inline(always)]
    pub unsafe fn destroy(&self) -> Result<(), Status> {
        // SAFETY: `self` is a borrowed handle and the caller guarantees no live memory
        // references or executing code reside inside this VMAR.
        let st = unsafe { zx_vmar_destroy(self.raw_handle()) };
        Status::ok(st)
    }

    /// Duplicate this VMAR handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Vmar, Status> {
        self.0.duplicate(rights).map(Vmar)
    }
}

// ---------------------------------------------------------------------------
// ChildVmar (safe VMAR handle strictly referring to a child process's aspace)
// ---------------------------------------------------------------------------

/// Owned RAII handle to a **child process's** Zircon VMAR (`ZX_OBJ_TYPE_VMAR`).
///
/// Unlike [`Vmar`] (which may refer to the current process's own address space),
/// a valid `ChildVmar` is guaranteed to belong to a distinct child process's
/// address space, so [`ChildVmar::map`], [`ChildVmar::unmap`], and
/// [`ChildVmar::destroy`] cannot clobber or unmap the current process's live
/// Rust references, stack, or code, making them completely safe (`#![forbid(unsafe_code)]`).
///
/// To preserve this invariant, `ChildVmar` intentionally does **not** implement
/// `From<Vmar>`, `From<NullableHandle>`, or [`crate::HandleBased`]: safe code
/// can only obtain a live `ChildVmar` from [`crate::Process::create`],
/// [`ChildVmar::allocate`], [`ChildVmar::duplicate`], or [`ChildVmar::replace`].
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct ChildVmar(NullableHandle);

const _: () = assert!(core::mem::size_of::<ChildVmar>() == core::mem::size_of::<ZxHandle>());
const _: () = assert!(core::mem::align_of::<ChildVmar>() == core::mem::align_of::<ZxHandle>());

impl ChildVmar {
    /// Construct an invalid [`ChildVmar`] sentinel (`ZX_HANDLE_INVALID`).
    #[inline(always)]
    pub const fn invalid() -> Self {
        Self(NullableHandle::invalid())
    }

    /// Return `true` iff this handle is `ZX_HANDLE_INVALID`.
    #[inline(always)]
    pub const fn is_invalid(&self) -> bool {
        self.0.is_invalid()
    }

    /// Borrow the raw Zircon handle value without transferring ownership.
    #[inline(always)]
    pub const fn raw_handle(&self) -> ZxHandle {
        self.0.raw_handle()
    }

    /// Borrow the underlying [`NullableHandle`].
    #[inline(always)]
    pub const fn as_handle(&self) -> &NullableHandle {
        &self.0
    }

    /// Unwrap into an untyped [`NullableHandle`].
    #[inline(always)]
    pub fn into_handle(self) -> NullableHandle {
        self.0
    }

    /// Downgrade this [`ChildVmar`] into a general [`Vmar`].
    #[inline(always)]
    pub fn into_vmar(self) -> Vmar {
        Vmar::from_handle(self.0)
    }

    /// Release ownership and return the raw Zircon handle without closing it.
    #[inline(always)]
    pub fn into_raw(self) -> ZxHandle {
        self.0.into_raw()
    }

    /// Take ownership of a raw Zircon VMAR handle belonging to a **child** process.
    ///
    /// # Safety
    ///
    /// If `raw != ZX_HANDLE_INVALID`, the caller must transfer sole ownership
    /// of a live `ZX_OBJ_TYPE_VMAR` handle whose address space is strictly
    /// disjoint from the current process's address space.
    #[inline(always)]
    pub const unsafe fn from_raw(raw: ZxHandle) -> Self {
        // SAFETY: Caller guarantees `raw` is owned and belongs to a child address space.
        Self(unsafe { NullableHandle::from_raw(raw) })
    }

    /// Wrap an untyped [`NullableHandle`] belonging to a **child** process's VMAR.
    ///
    /// # Safety
    ///
    /// If `!handle.is_invalid()`, `handle` must refer to a `ZX_OBJ_TYPE_VMAR`
    /// whose address space is strictly disjoint from the current process.
    #[inline(always)]
    pub const unsafe fn from_handle(handle: NullableHandle) -> Self {
        Self(handle)
    }

    /// Promote a [`Vmar`] known to belong to a **child** process into [`ChildVmar`].
    ///
    /// # Safety
    ///
    /// If `!vmar.is_invalid()`, `vmar` must belong to a child process's address
    /// space disjoint from the current process.
    #[inline(always)]
    pub unsafe fn from_vmar(vmar: Vmar) -> Self {
        Self(vmar.into_handle())
    }

    /// Allocate a subregion of `size` bytes inside this child VMAR at
    /// `vmar_offset` with `flags` via `zx_vmar_allocate`, returning
    /// `(child_sub_vmar, child_addr)`.
    #[inline(always)]
    pub fn allocate(
        &self,
        vmar_offset: usize,
        size: usize,
        flags: VmarFlags,
    ) -> Result<(ChildVmar, usize), Status> {
        let mut child_h: ZxHandle = ZX_HANDLE_INVALID;
        let mut child_addr: ZxVaddr = 0;
        // SAFETY: `self` belongs to a child process's address space, and `child_h`/`child_addr`
        // are valid writable out-pointers.
        let st = unsafe {
            zx_vmar_allocate(
                self.raw_handle(),
                flags.bits(),
                vmar_offset,
                size,
                &mut child_h as *mut ZxHandle,
                &mut child_addr as *mut ZxVaddr,
            )
        };
        Status::ok(st)?;
        // SAFETY: `zx_vmar_allocate` returned `ZX_OK`, transferring ownership of a subregion
        // within the same disjoint child-process address space.
        Ok((unsafe { ChildVmar::from_raw(child_h) }, child_addr))
    }

    /// Safely map `len` bytes of `vmo` starting at `vmo_offset` into this child
    /// process's VMAR at `vmar_offset` with `flags` via `zx_vmar_map`.
    #[inline(always)]
    pub fn map(
        &self,
        vmar_offset: usize,
        vmo: &Vmo,
        vmo_offset: u64,
        len: usize,
        flags: VmarFlags,
    ) -> Result<usize, Status> {
        self.map_extended(vmar_offset, vmo, vmo_offset, len, VmarFlagsExtended::from(flags))
    }

    /// Safely map `len` bytes of `vmo` into this child process's VMAR using
    /// [`VmarFlagsExtended`] (including [`VmarFlagsExtended::SPECIFIC_OVERWRITE`]).
    #[inline(always)]
    pub fn map_extended(
        &self,
        vmar_offset: usize,
        vmo: &Vmo,
        vmo_offset: u64,
        len: usize,
        flags: VmarFlagsExtended,
    ) -> Result<usize, Status> {
        let mut mapped_addr: ZxVaddr = 0;
        // SAFETY: `self` refers to a child process's disjoint address space (or invalid handle),
        // so mapping into it cannot alias or overwrite the current process's memory.
        let st = unsafe {
            zx_vmar_map(
                self.raw_handle(),
                flags.bits(),
                vmar_offset,
                vmo.raw_handle(),
                vmo_offset,
                len,
                &mut mapped_addr as *mut ZxVaddr,
            )
        };
        Status::ok(st)?;
        Ok(mapped_addr)
    }

    /// Safely unmap `[addr, addr + len)` from this child process's VMAR via
    /// `zx_vmar_unmap`.
    #[inline(always)]
    pub fn unmap(&self, addr: usize, len: usize) -> Result<(), Status> {
        // SAFETY: `self` refers to a child process's disjoint address space (or invalid handle),
        // so unmapping from it cannot unmap any live memory of the current process.
        let st = unsafe { zx_vmar_unmap(self.raw_handle(), addr as ZxVaddr, len) };
        Status::ok(st)
    }

    /// Safely destroy this child process's VMAR via `zx_vmar_destroy`.
    #[inline(always)]
    pub fn destroy(&self) -> Result<(), Status> {
        // SAFETY: `self` refers to a child process's disjoint address space (or invalid handle),
        // so destroying it cannot unmap any live memory of the current process.
        let st = unsafe { zx_vmar_destroy(self.raw_handle()) };
        Status::ok(st)
    }

    /// Duplicate this child VMAR handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<ChildVmar, Status> {
        self.0.duplicate(rights).map(ChildVmar)
    }

    /// Replace this child VMAR handle with reduced `rights` via
    /// `zx_handle_replace`, consuming `self` unconditionally.
    #[inline(always)]
    pub fn replace(self, rights: Rights) -> Result<ChildVmar, Status> {
        self.0.replace(rights).map(ChildVmar)
    }
}

impl Default for ChildVmar {
    #[inline(always)]
    fn default() -> Self {
        Self::invalid()
    }
}

impl AsHandleRef for ChildVmar {
    #[inline(always)]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        self.0.as_handle_ref()
    }
}

impl From<ChildVmar> for NullableHandle {
    #[inline(always)]
    fn from(vmar: ChildVmar) -> NullableHandle {
        vmar.0
    }
}

impl From<ChildVmar> for Vmar {
    #[inline(always)]
    fn from(vmar: ChildVmar) -> Vmar {
        vmar.into_vmar()
    }
}

impl TryFrom<ChildVmar> for Handle {
    type Error = Status;

    #[inline(always)]
    fn try_from(vmar: ChildVmar) -> Result<Handle, Status> {
        Handle::try_from(vmar.0)
    }
}

impl Vmar {
    /// Apply a memory [`Profile`](crate::Profile) to this VMAR via `zx_object_set_profile`.
    #[inline(always)]
    pub fn set_profile(&self, profile: &crate::Profile) -> Result<(), Status> {
        // SAFETY: Both handles are borrowed for the duration of `zx_object_set_profile`.
        let st =
            unsafe { vx_sys::zx_object_set_profile(self.raw_handle(), profile.raw_handle(), 0) };
        Status::ok(st)
    }
}
