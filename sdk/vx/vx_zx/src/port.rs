// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon wait port (`ZX_OBJ_TYPE_PORT`), mirroring upstream `sdk/vx/zx/src/port.rs`.

use core::mem::MaybeUninit;

use vx_sys::{
    ZX_HANDLE_INVALID, ZxHandle, ZxPortPacket, ZxTime, zx_port_cancel, zx_port_cancel_key,
    zx_port_create, zx_port_wait,
};

use crate::handle::{HandleRef, impl_handle_based};
use crate::rights::Rights;
use crate::status::Status;

impl_handle_based!(
    /// Owned RAII handle to a Zircon wait port (`ZX_OBJ_TYPE_PORT`).
    Port
);

impl Port {
    /// Create a Zircon port via `zx_port_create`.
    #[inline(always)]
    pub fn create() -> Result<Port, Status> {
        let mut h: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `h` is a valid writable out-pointer for `zx_port_create`.
        let st = unsafe { zx_port_create(0, &mut h as *mut ZxHandle) };
        Status::ok(st)?;
        // SAFETY: `zx_port_create` returned `ZX_OK`, transferring sole ownership of the new port.
        Ok(unsafe { Port::from_raw(h) })
    }

    /// Duplicate this port handle with `rights`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Port, Status> {
        self.0.duplicate(rights).map(Port)
    }

    /// Wait for the next packet on this port until `deadline` via `zx_port_wait`.
    #[inline(always)]
    pub fn wait(&self, deadline: ZxTime) -> Result<ZxPortPacket, Status> {
        let mut pkt = MaybeUninit::<ZxPortPacket>::uninit();
        // SAFETY: `pkt.as_mut_ptr()` is a valid aligned writable pointer to a `ZxPortPacket`.
        let st = unsafe { zx_port_wait(self.raw_handle(), deadline, pkt.as_mut_ptr()) };
        Status::ok(st)?;
        // SAFETY: `zx_port_wait` returned `ZX_OK`, initializing the full `ZxPortPacket`.
        Ok(unsafe { pkt.assume_init() })
    }

    /// Wait for the next packet on this port directly into `out`, avoiding a
    /// stack copy on the return path.
    #[inline(always)]
    pub fn wait_into(&self, deadline: ZxTime, out: &mut ZxPortPacket) -> Result<(), Status> {
        // SAFETY: `out` is a valid uniquely borrowed mutable `ZxPortPacket`.
        let st = unsafe { zx_port_wait(self.raw_handle(), deadline, out as *mut ZxPortPacket) };
        Status::ok(st)
    }

    /// Cancel pending `zx_object_wait_async` calls (and any queued packets) on
    /// this port matching `key` via `zx_port_cancel_key`, mirroring upstream
    /// `sdk/rust/zx/src/port.rs` (`Port::cancel`).
    #[inline(always)]
    pub fn cancel(&self, key: u64) -> Result<(), Status> {
        // SAFETY: `self` is a valid borrowed Zircon port handle; `options` is `0`.
        let st = unsafe { zx_port_cancel_key(self.raw_handle(), 0, key) };
        Status::ok(st)
    }

    /// Cancel pending `zx_object_wait_async` registrations (and any queued signal
    /// packets) on this port matching `(source, key)` via `zx_port_cancel`.
    #[inline(always)]
    pub fn cancel_source(&self, source: HandleRef<'_>, key: u64) -> Result<(), Status> {
        // SAFETY: `self` and `source` are valid borrowed Zircon handles;
        // `zx_port_cancel` takes no pointers.
        let st = unsafe { zx_port_cancel(self.raw_handle(), source.raw_handle(), key) };
        Status::ok(st)
    }
}
