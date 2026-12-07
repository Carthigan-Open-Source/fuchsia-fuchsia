// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Resource object (`ZX_OBJ_TYPE_RESOURCE`), mirroring upstream
//! `sdk/rust/zx/src/resource.rs`.

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_RSRC_FLAG_EXCLUSIVE, ZX_RSRC_FLAGS_MASK, ZX_RSRC_KIND_IOPORT,
    ZX_RSRC_KIND_IRQ, ZX_RSRC_KIND_MMIO, ZX_RSRC_KIND_SMC, ZX_RSRC_KIND_SYSTEM,
    ZX_RSRC_SYSTEM_COUNT, ZX_RSRC_SYSTEM_VMEX_BASE, ZxHandle, zx_resource_create,
};

use crate::handle::impl_handle_based;
use crate::rights::Rights;
use crate::status::Status;

/// Resource kinds (`zx_rsrc_kind_t`), mirroring `zircon/syscalls/resource.h`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct ResourceKind(u32);

impl ResourceKind {
    pub const MMIO: Self = Self(ZX_RSRC_KIND_MMIO);
    pub const IRQ: Self = Self(ZX_RSRC_KIND_IRQ);
    pub const IOPORT: Self = Self(ZX_RSRC_KIND_IOPORT);
    pub const SMC: Self = Self(ZX_RSRC_KIND_SMC);
    pub const SYSTEM: Self = Self(ZX_RSRC_KIND_SYSTEM);

    #[inline(always)]
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    #[inline(always)]
    pub const fn into_raw(self) -> u32 {
        self.0
    }
}

/// Resource creation flags (`zx_rsrc_flags_t`), mirroring `zircon/syscalls/resource.h`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct ResourceFlags(u32);

impl ResourceFlags {
    pub const EMPTY: Self = Self(0);
    pub const EXCLUSIVE: Self = Self(ZX_RSRC_FLAG_EXCLUSIVE);
    pub const MASK: Self = Self(ZX_RSRC_FLAGS_MASK);

    #[inline(always)]
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    #[inline(always)]
    pub const fn bits(self) -> u32 {
        self.0
    }
}

/// System-resource base indices (`zx_rsrc_system_base_t`).
pub const SYSTEM_VMEX_BASE: u64 = ZX_RSRC_SYSTEM_VMEX_BASE;
pub const SYSTEM_COUNT: u64 = ZX_RSRC_SYSTEM_COUNT;

impl_handle_based!(
    /// Owned RAII handle to a Zircon Resource (`ZX_OBJ_TYPE_RESOURCE`).
    Resource
);

impl Resource {
    /// Create a child resource of `kind` and `flags` scoped to `[base, base + size)`
    /// under `self` via `zx_resource_create` (mirroring upstream `zx::Resource::create_child`).
    #[inline(always)]
    pub fn create_child(
        &self,
        kind: ResourceKind,
        flags: ResourceFlags,
        base: u64,
        size: usize,
        name: &[u8],
    ) -> Result<Resource, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        let options = kind.into_raw() | flags.bits();
        // SAFETY: `self` is a borrowed resource handle, `name.as_ptr()` is valid for
        // `name.len()` readable bytes (and kernel skips reads when `name.len() == 0`),
        // and `out` is a valid writable out-pointer.
        let st = unsafe {
            zx_resource_create(
                self.raw_handle(),
                options,
                base,
                size,
                name.as_ptr(),
                name.len(),
                &mut out as *mut ZxHandle,
            )
        };
        Status::ok(st)?;
        // SAFETY: `zx_resource_create` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Resource::from_raw(out) })
    }

    /// Derive a VMEX resource (`ResourceKind::SYSTEM`, `ZX_RSRC_SYSTEM_VMEX_BASE`, size 1)
    /// from a system root resource.
    #[inline(always)]
    pub fn create_vmex(&self) -> Result<Resource, Status> {
        self.create_child(
            ResourceKind::SYSTEM,
            ResourceFlags::EMPTY,
            ZX_RSRC_SYSTEM_VMEX_BASE,
            1,
            b"vmex",
        )
    }

    /// Duplicate this resource handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Resource, Status> {
        self.0.duplicate(rights).map(Resource)
    }
}
