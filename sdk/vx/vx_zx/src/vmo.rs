// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Virtual Memory Object (`ZX_OBJ_TYPE_VMO`), mirroring upstream
//! `sdk/vx/zx/src/vmo.rs`.

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_PROP_VMO_CONTENT_SIZE, ZX_VMO_CHILD_NO_WRITE, ZX_VMO_CHILD_REFERENCE,
    ZX_VMO_CHILD_RESIZABLE, ZX_VMO_CHILD_SLICE, ZX_VMO_CHILD_SNAPSHOT,
    ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE, ZX_VMO_CHILD_SNAPSHOT_MODIFIED, ZxHandle,
    zx_vmo_create, zx_vmo_create_child, zx_vmo_get_size, zx_vmo_read, zx_vmo_replace_as_executable,
    zx_vmo_write,
};

use crate::bitflags::impl_bitflags;
use crate::handle::{AsHandleRef, impl_handle_based};
use crate::resource::Resource;
use crate::rights::Rights;
use crate::status::Status;

/// Options bitmask for [`Vmo::create_child`], mirroring `zx::VmoChildOptions`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct VmoChildOptions(u32);

impl VmoChildOptions {
    pub const EMPTY: Self = Self(0);
    pub const SNAPSHOT: Self = Self(ZX_VMO_CHILD_SNAPSHOT);
    pub const RESIZABLE: Self = Self(ZX_VMO_CHILD_RESIZABLE);
    pub const SLICE: Self = Self(ZX_VMO_CHILD_SLICE);
    pub const SNAPSHOT_AT_LEAST_ON_WRITE: Self = Self(ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE);
    pub const NO_WRITE: Self = Self(ZX_VMO_CHILD_NO_WRITE);
    pub const REFERENCE: Self = Self(ZX_VMO_CHILD_REFERENCE);
    pub const SNAPSHOT_MODIFIED: Self = Self(ZX_VMO_CHILD_SNAPSHOT_MODIFIED);

    const ALL_BITS: u32 = ZX_VMO_CHILD_SNAPSHOT
        | ZX_VMO_CHILD_RESIZABLE
        | ZX_VMO_CHILD_SLICE
        | ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE
        | ZX_VMO_CHILD_NO_WRITE
        | ZX_VMO_CHILD_REFERENCE
        | ZX_VMO_CHILD_SNAPSHOT_MODIFIED;
}

impl_bitflags!(VmoChildOptions, u32, EMPTY, Self::ALL_BITS);

impl_handle_based!(
    /// Owned RAII handle to a Zircon Virtual Memory Object (`ZX_OBJ_TYPE_VMO`).
    Vmo
);

impl Vmo {
    /// Create a Zircon VMO of `size` bytes via `zx_vmo_create`.
    #[inline(always)]
    pub fn create(size: u64) -> Result<Vmo, Status> {
        let mut h: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `h` is a valid writable out-pointer for `zx_vmo_create`.
        let st = unsafe { zx_vmo_create(size, 0, &mut h as *mut ZxHandle) };
        Status::ok(st)?;
        // SAFETY: `zx_vmo_create` returned `ZX_OK`, transferring sole ownership of the new VMO.
        Ok(unsafe { Vmo::from_raw(h) })
    }

    /// Read `buf.len()` bytes starting at `offset` from this VMO via `zx_vmo_read`.
    #[inline(always)]
    pub fn read(&self, buf: &mut [u8], offset: u64) -> Result<(), Status> {
        // SAFETY: `self` is a borrowed handle and `buf.as_mut_ptr()` is valid for writing
        // `buf.len()` bytes.
        let st = unsafe { zx_vmo_read(self.raw_handle(), buf.as_mut_ptr(), offset, buf.len()) };
        Status::ok(st)
    }

    /// Write `data` starting at `offset` into this VMO via `zx_vmo_write`.
    #[inline(always)]
    pub fn write(&self, data: &[u8], offset: u64) -> Result<(), Status> {
        // SAFETY: `self` is a borrowed handle and `data.as_ptr()` is valid for reading
        // `data.len()` bytes.
        let st = unsafe { zx_vmo_write(self.raw_handle(), data.as_ptr(), offset, data.len()) };
        Status::ok(st)
    }

    /// Create a child VMO of this VMO with `options`, `offset`, and `size` via
    /// `zx_vmo_create_child`.
    #[inline(always)]
    pub fn create_child(
        &self,
        options: VmoChildOptions,
        offset: u64,
        size: u64,
    ) -> Result<Vmo, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `self` is a borrowed handle and `out` is a valid writable out-pointer.
        let st = unsafe {
            zx_vmo_create_child(
                self.raw_handle(),
                options.bits(),
                offset,
                size,
                &mut out as *mut ZxHandle,
            )
        };
        Status::ok(st)?;
        // SAFETY: `zx_vmo_create_child` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Vmo::from_raw(out) })
    }

    /// Return the current byte size of this VMO via `zx_vmo_get_size`.
    #[inline(always)]
    pub fn get_size(&self) -> Result<u64, Status> {
        let mut size: u64 = 0;
        // SAFETY: `self` is a borrowed handle and `size` is a valid writable out-pointer.
        let st = unsafe { zx_vmo_get_size(self.raw_handle(), &mut size as *mut u64) };
        Status::ok(st)?;
        Ok(size)
    }

    /// Query `ZX_PROP_VMO_CONTENT_SIZE` via `zx_object_get_property`.
    #[inline(always)]
    pub fn get_content_size(&self) -> Result<u64, Status> {
        let mut buf = [0u8; 8];
        self.get_property(ZX_PROP_VMO_CONTENT_SIZE, &mut buf)?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Set `ZX_PROP_VMO_CONTENT_SIZE` via `zx_object_set_property`.
    #[inline(always)]
    pub fn set_content_size(&self, size: u64) -> Result<(), Status> {
        self.set_property(ZX_PROP_VMO_CONTENT_SIZE, &size.to_le_bytes())
    }

    /// Duplicate this VMO handle with `rights`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Vmo, Status> {
        self.0.duplicate(rights).map(Vmo)
    }

    /// Consume this VMO handle and return an executable replacement handle with
    /// `ZX_RIGHT_EXECUTE` added, authorized by `vmex`, via `zx_vmo_replace_as_executable`.
    ///
    /// Matches Zircon `@release` semantics: `self` is unconditionally consumed even
    /// when `zx_vmo_replace_as_executable` returns an error (preventing double-close).
    #[inline(always)]
    pub fn replace_as_executable(self, vmex: &Resource) -> Result<Vmo, Status> {
        let raw = self.into_raw();
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `raw` ownership is transferred to Zircon (`@release`), `vmex` is a
        // borrowed resource handle, and `out` is a valid writable out-pointer.
        let st = unsafe {
            zx_vmo_replace_as_executable(raw, vmex.raw_handle(), &mut out as *mut ZxHandle)
        };
        Status::ok(st)?;
        // SAFETY: `zx_vmo_replace_as_executable` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Vmo::from_raw(out) })
    }
}
