// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon object signals bitmask (`zx_signals_t`), mirroring `zx::Signals`.

use vx_sys::{
    ZX_CHANNEL_PEER_CLOSED, ZX_CHANNEL_READABLE, ZX_CHANNEL_WRITABLE, ZX_EVENT_SIGNALED,
    ZX_EVENTPAIR_PEER_CLOSED, ZX_EVENTPAIR_SIGNALED, ZX_SIGNAL_HANDLE_CLOSED, ZX_SIGNAL_NONE,
    ZxSignals,
};

use crate::bitflags::impl_bitflags;

/// Signals assertable on a Zircon kernel object (`zx_signals_t`), mirroring `zx::Signals`.
#[curry::stable]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct Signals(ZxSignals);

impl Signals {
    pub const NONE: Self = Self(ZX_SIGNAL_NONE);

    // Common object signals
    pub const OBJECT_PEER_CLOSED: Self = Self(ZX_CHANNEL_PEER_CLOSED);
    pub const OBJECT_HANDLE_CLOSED: Self = Self(ZX_SIGNAL_HANDLE_CLOSED);

    // Channel signals
    pub const CHANNEL_READABLE: Self = Self(ZX_CHANNEL_READABLE);
    pub const CHANNEL_WRITABLE: Self = Self(ZX_CHANNEL_WRITABLE);
    pub const CHANNEL_PEER_CLOSED: Self = Self(ZX_CHANNEL_PEER_CLOSED);

    // Event / EventPair signals
    pub const EVENT_SIGNALED: Self = Self(ZX_EVENT_SIGNALED);
    pub const EVENTPAIR_PEER_CLOSED: Self = Self(ZX_EVENTPAIR_PEER_CLOSED);
    pub const EVENTPAIR_SIGNALED: Self = Self(ZX_EVENTPAIR_SIGNALED);

    // User signals (bits 24..=31)
    pub const USER_0: Self = Self(1 << 24);
    pub const USER_1: Self = Self(1 << 25);
    pub const USER_2: Self = Self(1 << 26);
    pub const USER_3: Self = Self(1 << 27);
    pub const USER_4: Self = Self(1 << 28);
    pub const USER_5: Self = Self(1 << 29);
    pub const USER_6: Self = Self(1 << 30);
    pub const USER_7: Self = Self(1 << 31);
    pub const USER_ALL: Self = Self(0xff00_0000);
}

impl_bitflags!(Signals, ZxSignals, NONE, !0);
