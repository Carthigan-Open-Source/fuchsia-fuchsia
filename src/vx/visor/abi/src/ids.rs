// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Canonical visor identity newtypes and execution mode enum (`#[forbid(unsafe_code)]`).

use core::mem::{align_of, size_of};

/// Canonical tenant identifier used across visor heap, scheduler, handle table,
/// and instance lifecycle layers.
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub struct TenantId(pub u16);

impl TenantId {
    /// Reserved tenant identifier for the visor host/supervisor itself.
    pub const HOST: Self = Self(0);

    /// Sentinel indicating no tenant (`u16::MAX`).
    pub const NONE: Self = Self(u16::MAX);

    /// Return the raw numeric identifier as `usize`.
    #[inline(always)]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }

    /// Return `true` iff this identifier is [`TenantId::NONE`].
    #[inline(always)]
    pub const fn is_none(self) -> bool {
        self.0 == Self::NONE.0
    }
}

/// Canonical static program identifier within a visor program registry.
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub struct ProgramId(pub u16);

impl ProgramId {
    /// Sentinel indicating no program (`u16::MAX`).
    pub const NONE: Self = Self(u16::MAX);

    /// Return the raw numeric identifier as `usize`.
    #[inline(always)]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }

    /// Return `true` iff this identifier is [`ProgramId::NONE`].
    #[inline(always)]
    pub const fn is_none(self) -> bool {
        self.0 == Self::NONE.0
    }
}

/// Canonical cooperative fiber identifier within a single-threaded visor scheduler.
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub struct FiberId(pub u16);

impl FiberId {
    /// Sentinel indicating no fiber (`u16::MAX`).
    pub const NONE: Self = Self(u16::MAX);

    /// Return the raw numeric identifier as `usize`.
    #[inline(always)]
    pub const fn as_usize(self) -> usize {
        self.0 as usize
    }

    /// Return `true` iff this identifier is [`FiberId::NONE`].
    #[inline(always)]
    pub const fn is_none(self) -> bool {
        self.0 == Self::NONE.0
    }
}

/// Execution mode recorded in [`crate::VisorContext`] to distinguish supervisor,
/// hosted guest fiber, and standalone root component execution.
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq)]
#[cfg_attr(not(target_arch = "aarch64"), derive(Debug))]
pub enum VisorMode {
    /// Executing on the visor host / scheduler thread.
    VisorHost = 0,
    /// Executing inside a hosted guest component fiber.
    GuestFiber = 1,
    /// Executing as a standalone single-tenant component root.
    StandaloneRoot = 2,
}

impl VisorMode {
    /// Decode a raw ABI discriminant byte into [`VisorMode`].
    #[inline(always)]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::VisorHost),
            1 => Some(Self::GuestFiber),
            2 => Some(Self::StandaloneRoot),
            _ => None,
        }
    }

    /// Encode this execution mode as its canonical `u8` ABI discriminant.
    #[inline(always)]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Return `true` iff executing as the visor supervisor host.
    #[inline(always)]
    pub const fn is_host(self) -> bool {
        matches!(self, Self::VisorHost)
    }

    /// Return `true` iff executing inside a hosted guest fiber.
    #[inline(always)]
    pub const fn is_guest(self) -> bool {
        matches!(self, Self::GuestFiber)
    }

    /// Return `true` iff executing in standalone root mode.
    #[inline(always)]
    pub const fn is_standalone(self) -> bool {
        matches!(self, Self::StandaloneRoot)
    }
}

const _: () = assert!(size_of::<TenantId>() == 2);
const _: () = assert!(align_of::<TenantId>() == 2);
const _: () = assert!(size_of::<ProgramId>() == 2);
const _: () = assert!(align_of::<ProgramId>() == 2);
const _: () = assert!(size_of::<FiberId>() == 2);
const _: () = assert!(align_of::<FiberId>() == 2);
const _: () = assert!(size_of::<VisorMode>() == 1);
const _: () = assert!(align_of::<VisorMode>() == 1);
