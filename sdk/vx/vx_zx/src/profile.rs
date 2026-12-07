// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon Profile object (`ZX_OBJ_TYPE_PROFILE`), mirroring upstream
//! `sdk/rust/zx/src/profile.rs`.

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_PROFILE_INFO_FLAG_CPU_MASK, ZX_PROFILE_INFO_FLAG_CRITICAL,
    ZX_PROFILE_INFO_FLAG_DEADLINE, ZX_PROFILE_INFO_FLAG_MEMORY_PRIORITY,
    ZX_PROFILE_INFO_FLAG_NO_INHERIT, ZX_PROFILE_INFO_FLAG_PRIORITY, ZxCpuSet, ZxDurationMono,
    ZxHandle, ZxProfileInfo, ZxProfileInfoUnion, ZxProfilePriorityParams, ZxSchedDeadlineParams,
    zx_profile_create,
};

use crate::handle::impl_handle_based;
use crate::resource::Resource;
use crate::rights::Rights;
use crate::status::Status;

/// Safe constructor helpers around [`ZxProfileInfo`].
#[curry::stable]
#[derive(Copy, Clone)]
#[repr(transparent)]
pub struct ProfileInfo(pub ZxProfileInfo);

impl ProfileInfo {
    /// Construct a priority scheduler profile (`ZX_PROFILE_INFO_FLAG_PRIORITY`).
    #[inline(always)]
    pub const fn priority(priority: i32) -> Self {
        Self(ZxProfileInfo {
            flags: ZX_PROFILE_INFO_FLAG_PRIORITY,
            padding1: [0; 4],
            union_data: ZxProfileInfoUnion {
                priority_params: ZxProfilePriorityParams { priority, padding2: [0; 20] },
            },
            cpu_affinity_mask: ZxCpuSet { mask: [0; 8] },
        })
    }

    /// Construct a deadline scheduler profile (`ZX_PROFILE_INFO_FLAG_DEADLINE`).
    #[inline(always)]
    pub const fn deadline(
        capacity: ZxDurationMono,
        relative_deadline: ZxDurationMono,
        period: ZxDurationMono,
    ) -> Self {
        Self(ZxProfileInfo {
            flags: ZX_PROFILE_INFO_FLAG_DEADLINE,
            padding1: [0; 4],
            union_data: ZxProfileInfoUnion {
                deadline_params: ZxSchedDeadlineParams { capacity, relative_deadline, period },
            },
            cpu_affinity_mask: ZxCpuSet { mask: [0; 8] },
        })
    }

    /// Construct a memory priority profile (`ZX_PROFILE_INFO_FLAG_MEMORY_PRIORITY`).
    #[inline(always)]
    pub const fn memory_priority(priority: i32) -> Self {
        Self(ZxProfileInfo {
            flags: ZX_PROFILE_INFO_FLAG_MEMORY_PRIORITY,
            padding1: [0; 4],
            union_data: ZxProfileInfoUnion {
                priority_params: ZxProfilePriorityParams { priority, padding2: [0; 20] },
            },
            cpu_affinity_mask: ZxCpuSet { mask: [0; 8] },
        })
    }

    /// Construct a CPU-affinity-only thread profile (`ZX_PROFILE_INFO_FLAG_CPU_MASK`).
    #[inline(always)]
    pub const fn cpu_affinity(mask: [u64; 8]) -> Self {
        Self(ZxProfileInfo {
            flags: ZX_PROFILE_INFO_FLAG_CPU_MASK,
            padding1: [0; 4],
            union_data: ZxProfileInfoUnion {
                deadline_params: ZxSchedDeadlineParams {
                    capacity: 0,
                    relative_deadline: 0,
                    period: 0,
                },
            },
            cpu_affinity_mask: ZxCpuSet { mask },
        })
    }

    /// Attach a CPU affinity mask (`ZX_PROFILE_INFO_FLAG_CPU_MASK`).
    #[inline(always)]
    pub const fn with_cpu_affinity(mut self, mask: [u64; 8]) -> Self {
        self.0.flags |= ZX_PROFILE_INFO_FLAG_CPU_MASK;
        self.0.cpu_affinity_mask = ZxCpuSet { mask };
        self
    }

    /// Mark a priority profile as non-inheritable (`ZX_PROFILE_INFO_FLAG_NO_INHERIT`).
    #[inline(always)]
    pub const fn with_no_inherit(mut self) -> Self {
        self.0.flags |= ZX_PROFILE_INFO_FLAG_NO_INHERIT;
        self
    }

    /// Mark a deadline profile as critical (`ZX_PROFILE_INFO_FLAG_CRITICAL`).
    #[inline(always)]
    pub const fn with_critical(mut self) -> Self {
        self.0.flags |= ZX_PROFILE_INFO_FLAG_CRITICAL;
        self
    }

    /// Return a reference to the raw ABI [`ZxProfileInfo`].
    #[inline(always)]
    pub const fn as_raw(&self) -> &ZxProfileInfo {
        &self.0
    }
}

impl_handle_based!(
    /// Owned RAII handle to a Zircon Profile (`ZX_OBJ_TYPE_PROFILE`).
    Profile
);

impl Profile {
    /// Create a new Zircon profile using `profile_rsrc` via `zx_profile_create`.
    #[inline(always)]
    pub fn create(profile_rsrc: &Resource, info: &ProfileInfo) -> Result<Profile, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `profile_rsrc` is borrowed, `info.as_raw()` is a valid 96-byte `ZxProfileInfo`,
        // and `out` is a valid writable out-pointer.
        let st = unsafe {
            zx_profile_create(
                profile_rsrc.raw_handle(),
                0,
                info.as_raw() as *const ZxProfileInfo,
                &mut out as *mut ZxHandle,
            )
        };
        Status::ok(st)?;
        // SAFETY: `zx_profile_create` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Profile::from_raw(out) })
    }

    /// Duplicate this profile handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Profile, Status> {
        self.0.duplicate(rights).map(Profile)
    }
}
