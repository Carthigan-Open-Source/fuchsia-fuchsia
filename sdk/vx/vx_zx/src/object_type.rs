// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon kernel object type identifiers (`zx_obj_type_t`), mirroring `zx::ObjectType`.

use vx_sys::{
    ZX_OBJ_TYPE_BTI, ZX_OBJ_TYPE_CHANNEL, ZX_OBJ_TYPE_CLOCK, ZX_OBJ_TYPE_COUNTER,
    ZX_OBJ_TYPE_EVENT, ZX_OBJ_TYPE_EVENTPAIR, ZX_OBJ_TYPE_EXCEPTION, ZX_OBJ_TYPE_FIFO,
    ZX_OBJ_TYPE_GUEST, ZX_OBJ_TYPE_INTERRUPT, ZX_OBJ_TYPE_IOB, ZX_OBJ_TYPE_IOMMU, ZX_OBJ_TYPE_JOB,
    ZX_OBJ_TYPE_LOG, ZX_OBJ_TYPE_MSI, ZX_OBJ_TYPE_NONE, ZX_OBJ_TYPE_PAGER, ZX_OBJ_TYPE_PCI_DEVICE,
    ZX_OBJ_TYPE_PMT, ZX_OBJ_TYPE_PORT, ZX_OBJ_TYPE_PROCESS, ZX_OBJ_TYPE_PROFILE,
    ZX_OBJ_TYPE_RESOURCE, ZX_OBJ_TYPE_SOCKET, ZX_OBJ_TYPE_STREAM, ZX_OBJ_TYPE_SUSPEND_TOKEN,
    ZX_OBJ_TYPE_THREAD, ZX_OBJ_TYPE_TIMER, ZX_OBJ_TYPE_VCPU, ZX_OBJ_TYPE_VMAR, ZX_OBJ_TYPE_VMO,
    ZxObjType,
};

/// Kernel object type identifier (`zx_obj_type_t`), mirroring `zx::ObjectType`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct ObjectType(ZxObjType);

const _: () = assert!(core::mem::size_of::<ObjectType>() == core::mem::size_of::<ZxObjType>());
const _: () = assert!(core::mem::align_of::<ObjectType>() == core::mem::align_of::<ZxObjType>());

impl ObjectType {
    pub const NONE: Self = Self(ZX_OBJ_TYPE_NONE);
    pub const PROCESS: Self = Self(ZX_OBJ_TYPE_PROCESS);
    pub const THREAD: Self = Self(ZX_OBJ_TYPE_THREAD);
    pub const VMO: Self = Self(ZX_OBJ_TYPE_VMO);
    pub const CHANNEL: Self = Self(ZX_OBJ_TYPE_CHANNEL);
    pub const EVENT: Self = Self(ZX_OBJ_TYPE_EVENT);
    pub const PORT: Self = Self(ZX_OBJ_TYPE_PORT);
    pub const INTERRUPT: Self = Self(ZX_OBJ_TYPE_INTERRUPT);
    pub const PCI_DEVICE: Self = Self(ZX_OBJ_TYPE_PCI_DEVICE);
    pub const LOG: Self = Self(ZX_OBJ_TYPE_LOG);
    pub const SOCKET: Self = Self(ZX_OBJ_TYPE_SOCKET);
    pub const RESOURCE: Self = Self(ZX_OBJ_TYPE_RESOURCE);
    pub const EVENTPAIR: Self = Self(ZX_OBJ_TYPE_EVENTPAIR);
    pub const JOB: Self = Self(ZX_OBJ_TYPE_JOB);
    pub const VMAR: Self = Self(ZX_OBJ_TYPE_VMAR);
    pub const FIFO: Self = Self(ZX_OBJ_TYPE_FIFO);
    pub const GUEST: Self = Self(ZX_OBJ_TYPE_GUEST);
    pub const VCPU: Self = Self(ZX_OBJ_TYPE_VCPU);
    pub const TIMER: Self = Self(ZX_OBJ_TYPE_TIMER);
    pub const IOMMU: Self = Self(ZX_OBJ_TYPE_IOMMU);
    pub const BTI: Self = Self(ZX_OBJ_TYPE_BTI);
    pub const PROFILE: Self = Self(ZX_OBJ_TYPE_PROFILE);
    pub const PMT: Self = Self(ZX_OBJ_TYPE_PMT);
    pub const SUSPEND_TOKEN: Self = Self(ZX_OBJ_TYPE_SUSPEND_TOKEN);
    pub const PAGER: Self = Self(ZX_OBJ_TYPE_PAGER);
    pub const EXCEPTION: Self = Self(ZX_OBJ_TYPE_EXCEPTION);
    pub const CLOCK: Self = Self(ZX_OBJ_TYPE_CLOCK);
    pub const STREAM: Self = Self(ZX_OBJ_TYPE_STREAM);
    pub const MSI: Self = Self(ZX_OBJ_TYPE_MSI);
    pub const IOB: Self = Self(ZX_OBJ_TYPE_IOB);
    pub const COUNTER: Self = Self(ZX_OBJ_TYPE_COUNTER);

    /// Wrap a raw `zx_obj_type_t`.
    #[inline(always)]
    pub const fn from_raw(raw: ZxObjType) -> Self {
        Self(raw)
    }

    /// Return the underlying raw `zx_obj_type_t`.
    #[inline(always)]
    pub const fn into_raw(self) -> ZxObjType {
        self.0
    }
}

impl Default for ObjectType {
    #[inline(always)]
    fn default() -> Self {
        Self::NONE
    }
}
