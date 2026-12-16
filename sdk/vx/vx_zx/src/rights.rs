// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon handle rights bitmask (`zx_rights_t`), mirroring `zx::Rights`.

use vx_sys::{
    ZX_DEFAULT_CHANNEL_RIGHTS, ZX_DEFAULT_EVENT_RIGHTS, ZX_DEFAULT_EVENTPAIR_RIGHTS,
    ZX_DEFAULT_PORT_RIGHTS, ZX_DEFAULT_VMAR_RIGHTS, ZX_DEFAULT_VMO_RIGHTS, ZX_RIGHT_APPLY_PROFILE,
    ZX_RIGHT_ATTACH_VMO, ZX_RIGHT_DESTROY, ZX_RIGHT_DUPLICATE, ZX_RIGHT_ENUMERATE,
    ZX_RIGHT_EXECUTE, ZX_RIGHT_GET_POLICY, ZX_RIGHT_GET_PROPERTY, ZX_RIGHT_INSPECT,
    ZX_RIGHT_MANAGE_JOB, ZX_RIGHT_MANAGE_PROCESS, ZX_RIGHT_MANAGE_SOCKET, ZX_RIGHT_MANAGE_THREAD,
    ZX_RIGHT_MANAGE_VMO, ZX_RIGHT_MAP, ZX_RIGHT_NONE, ZX_RIGHT_OP_CHILDREN, ZX_RIGHT_READ,
    ZX_RIGHT_RESIZE, ZX_RIGHT_SAME_RIGHTS, ZX_RIGHT_SET_POLICY, ZX_RIGHT_SET_PROPERTY,
    ZX_RIGHT_SIGNAL, ZX_RIGHT_SIGNAL_PEER, ZX_RIGHT_TRANSFER, ZX_RIGHT_WAIT, ZX_RIGHT_WRITE,
    ZX_RIGHTS_BASIC, ZX_RIGHTS_IO, ZX_RIGHTS_POLICY, ZX_RIGHTS_PROPERTY, ZxRights,
};

use crate::bitflags::impl_bitflags;

/// Rights associated with a Zircon handle (`zx_rights_t`), mirroring `zx::Rights`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Rights(ZxRights);

impl Rights {
    pub const NONE: Self = Self(ZX_RIGHT_NONE);
    pub const DUPLICATE: Self = Self(ZX_RIGHT_DUPLICATE);
    pub const TRANSFER: Self = Self(ZX_RIGHT_TRANSFER);
    pub const READ: Self = Self(ZX_RIGHT_READ);
    pub const WRITE: Self = Self(ZX_RIGHT_WRITE);
    pub const EXECUTE: Self = Self(ZX_RIGHT_EXECUTE);
    pub const MAP: Self = Self(ZX_RIGHT_MAP);
    pub const GET_PROPERTY: Self = Self(ZX_RIGHT_GET_PROPERTY);
    pub const SET_PROPERTY: Self = Self(ZX_RIGHT_SET_PROPERTY);
    pub const ENUMERATE: Self = Self(ZX_RIGHT_ENUMERATE);
    pub const DESTROY: Self = Self(ZX_RIGHT_DESTROY);
    pub const SET_POLICY: Self = Self(ZX_RIGHT_SET_POLICY);
    pub const GET_POLICY: Self = Self(ZX_RIGHT_GET_POLICY);
    pub const SIGNAL: Self = Self(ZX_RIGHT_SIGNAL);
    pub const SIGNAL_PEER: Self = Self(ZX_RIGHT_SIGNAL_PEER);
    pub const WAIT: Self = Self(ZX_RIGHT_WAIT);
    pub const INSPECT: Self = Self(ZX_RIGHT_INSPECT);
    pub const MANAGE_JOB: Self = Self(ZX_RIGHT_MANAGE_JOB);
    pub const MANAGE_PROCESS: Self = Self(ZX_RIGHT_MANAGE_PROCESS);
    pub const MANAGE_THREAD: Self = Self(ZX_RIGHT_MANAGE_THREAD);
    pub const APPLY_PROFILE: Self = Self(ZX_RIGHT_APPLY_PROFILE);
    pub const MANAGE_SOCKET: Self = Self(ZX_RIGHT_MANAGE_SOCKET);
    pub const OP_CHILDREN: Self = Self(ZX_RIGHT_OP_CHILDREN);
    pub const RESIZE: Self = Self(ZX_RIGHT_RESIZE);
    pub const ATTACH_VMO: Self = Self(ZX_RIGHT_ATTACH_VMO);
    pub const MANAGE_VMO: Self = Self(ZX_RIGHT_MANAGE_VMO);
    pub const SAME_RIGHTS: Self = Self(ZX_RIGHT_SAME_RIGHTS);

    pub const BASIC: Self = Self(ZX_RIGHTS_BASIC);
    pub const IO: Self = Self(ZX_RIGHTS_IO);
    pub const PROPERTY: Self = Self(ZX_RIGHTS_PROPERTY);
    pub const POLICY: Self = Self(ZX_RIGHTS_POLICY);

    pub const CHANNEL_DEFAULT: Self = Self(ZX_DEFAULT_CHANNEL_RIGHTS);
    pub const EVENT_DEFAULT: Self = Self(ZX_DEFAULT_EVENT_RIGHTS);
    pub const EVENTPAIR_DEFAULT: Self = Self(ZX_DEFAULT_EVENTPAIR_RIGHTS);
    pub const PORT_DEFAULT: Self = Self(ZX_DEFAULT_PORT_RIGHTS);
    pub const VMO_DEFAULT: Self = Self(ZX_DEFAULT_VMO_RIGHTS);
    pub const VMAR_DEFAULT: Self = Self(ZX_DEFAULT_VMAR_RIGHTS);

    const ALL_BITS: ZxRights = ZX_RIGHT_DUPLICATE
        | ZX_RIGHT_TRANSFER
        | ZX_RIGHT_READ
        | ZX_RIGHT_WRITE
        | ZX_RIGHT_EXECUTE
        | ZX_RIGHT_MAP
        | ZX_RIGHT_GET_PROPERTY
        | ZX_RIGHT_SET_PROPERTY
        | ZX_RIGHT_ENUMERATE
        | ZX_RIGHT_DESTROY
        | ZX_RIGHT_SET_POLICY
        | ZX_RIGHT_GET_POLICY
        | ZX_RIGHT_SIGNAL
        | ZX_RIGHT_SIGNAL_PEER
        | ZX_RIGHT_WAIT
        | ZX_RIGHT_INSPECT
        | ZX_RIGHT_MANAGE_JOB
        | ZX_RIGHT_MANAGE_PROCESS
        | ZX_RIGHT_MANAGE_THREAD
        | ZX_RIGHT_APPLY_PROFILE
        | ZX_RIGHT_MANAGE_SOCKET
        | ZX_RIGHT_OP_CHILDREN
        | ZX_RIGHT_RESIZE
        | ZX_RIGHT_ATTACH_VMO
        | ZX_RIGHT_MANAGE_VMO
        | ZX_RIGHT_SAME_RIGHTS;
}

impl_bitflags!(Rights, ZxRights, NONE, Self::ALL_BITS);
