// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Usage predicates, overflow-checked alignment/rounding helpers, scheduler role helpers, and DMA
//! memory barriers.

use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use bind_fuchsia_sysmem_heap as sysmem_heap;
use fidl_fuchsia_scheduler as fscheduler;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol_sync;

/// Returns `true` if `buffer_usage` requests any CPU, Vulkan, or Video write usage.
pub fn is_write_usage(buffer_usage: &fsysmem2::BufferUsage) -> bool {
    const CPU_WRITE_BITS: u32 = fsysmem2::CPU_USAGE_WRITE_OFTEN | fsysmem2::CPU_USAGE_WRITE;
    // This list may not be complete.
    const VULKAN_WRITE_BITS: u32 = fsysmem2::VULKAN_IMAGE_USAGE_TRANSFER_DST
        | fsysmem2::VULKAN_IMAGE_USAGE_STORAGE
        | fsysmem2::VULKAN_BUFFER_USAGE_TRANSFER_DST
        | fsysmem2::VULKAN_BUFFER_USAGE_STORAGE_BUFFER;
    // Display usages don't include any writing.
    const VIDEO_WRITE_BITS: u32 = fsysmem2::VIDEO_USAGE_HW_DECODER
        | fsysmem2::VIDEO_USAGE_HW_DECODER_INTERNAL
        | fsysmem2::VIDEO_USAGE_DECRYPTOR_OUTPUT
        | fsysmem2::VIDEO_USAGE_HW_ENCODER;

    let cpu = buffer_usage.cpu.unwrap_or(0);
    let vulkan = buffer_usage.vulkan.unwrap_or(0);
    let video = buffer_usage.video.unwrap_or(0);

    (cpu & CPU_WRITE_BITS) != 0
        || (vulkan & VULKAN_WRITE_BITS) != 0
        || (video & VIDEO_WRITE_BITS) != 0
}

/// Returns `true` if `buffer_usage` specifies any non-zero CPU usage bits.
pub fn is_cpu_usage(buffer_usage: &fsysmem2::BufferUsage) -> bool {
    buffer_usage.cpu.unwrap_or(0) != 0
}

/// Returns `true` if `buffer_usage` specifies any non-zero real usage bits (CPU, Vulkan, Display,
/// or Video). `none` is intentionally excluded.
pub fn is_any_usage(buffer_usage: &fsysmem2::BufferUsage) -> bool {
    // `none` is intentionally missing here.
    let cpu = buffer_usage.cpu.unwrap_or(0);
    let vulkan = buffer_usage.vulkan.unwrap_or(0);
    let display = buffer_usage.display.unwrap_or(0);
    let video = buffer_usage.video.unwrap_or(0);
    cpu != 0 || vulkan != 0 || display != 0 || video != 0
}

/// Returns `true` if `buffer_usage.none` sets [`fsysmem2::NONE_USAGE_PERMIT_ALLOCATION`].
pub fn is_none_usage_permit_allocation(buffer_usage: &fsysmem2::BufferUsage) -> bool {
    let none = buffer_usage.none.unwrap_or(0);
    (none & fsysmem2::NONE_USAGE_PERMIT_ALLOCATION) != 0
}

/// Rounds `val` down to a multiple of `multiple`, returning `None` if `multiple == 0`.
pub const fn check_round_down_u64(val: u64, multiple: u64) -> Option<u64> {
    if multiple == 0 {
        return None;
    }
    Some((val / multiple) * multiple)
}

/// Rounds `val` up to a multiple of `multiple`, returning `None` if `multiple == 0` or on `u64`
/// overflow.
pub const fn check_round_up_u64(val: u64, multiple: u64) -> Option<u64> {
    val.checked_next_multiple_of(multiple)
}

/// Rounds `val` down to a multiple of `multiple`, returning `None` if `multiple == 0`.
pub const fn check_round_down_u32(val: u32, multiple: u32) -> Option<u32> {
    if multiple == 0 {
        return None;
    }
    Some((val / multiple) * multiple)
}

/// Rounds `val` up to a multiple of `multiple`, returning `None` if `multiple == 0` or on `u32`
/// overflow.
pub const fn check_round_up_u32(val: u32, multiple: u32) -> Option<u32> {
    val.checked_next_multiple_of(multiple)
}

/// Computes the greatest common divisor of `a` and `b`.
pub const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// Computes the least common multiple of `a` and `b`, returning `None` if either argument is `0`
/// or on `u64` overflow.
pub const fn checked_lcm_u64(a: u64, b: u64) -> Option<u64> {
    if a == 0 || b == 0 {
        return None;
    }
    (a / gcd_u64(a, b)).checked_mul(b)
}

/// Computes the least common multiple of `a` and `b`, returning `None` if either argument is `0`
/// or on `u32` overflow.
pub const fn checked_lcm_u32(a: u32, b: u32) -> Option<u32> {
    match checked_lcm_u64(a as u64, b as u64) {
        Some(v) if v <= u32::MAX as u64 => Some(v as u32),
        _ => None,
    }
}

/// Hardware full-system data synchronization barrier issued after a cache flush before memory is
/// made accessible to DMA engines or MMIO.
///
/// Matches `//sdk/lib/memory_barriers/include/lib/memory_barriers/memory_barriers.h`:
/// * `aarch64`: `dsb sy` (ARMv8 ARM B2.3.5 / K11.5.4 - waits for prior cache maintenance and
///   accesses to complete across the full system shareability domain, unlike `atomic::fence` which
///   only emits `dmb ish`).
/// * `x86_64`: `mfence` (orders prior non-temporal or string-operation stores before MMIO/DMA).
/// * `riscv64`: `fence iorw,iorw`.
#[inline]
pub fn barrier_after_flush() {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: `dsb sy` is an unprivileged architectural barrier instruction with no register
        // inputs/outputs. `nomem` is intentionally omitted from `options(...)` so the compiler
        // also treats this as a full memory barrier and cannot reorder loads/stores across it.
        unsafe {
            std::arch::asm!("dsb sy", options(nostack, preserves_flags));
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `mfence` is an unprivileged architectural barrier instruction with no register
        // inputs/outputs. `nomem` is intentionally omitted from `options(...)` so the compiler
        // also treats this as a full memory barrier and cannot reorder loads/stores across it.
        unsafe {
            std::arch::asm!("mfence", options(nostack, preserves_flags));
        }
    }
    #[cfg(target_arch = "riscv64")]
    {
        // SAFETY: `fence iorw,iorw` is an unprivileged architectural barrier instruction with no
        // register inputs/outputs. `nomem` is intentionally omitted from `options(...)` so the
        // compiler also treats this as a full memory barrier and cannot reorder loads/stores
        // across it.
        unsafe {
            std::arch::asm!("fence iorw,iorw", options(nostack, preserves_flags));
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64", target_arch = "riscv64")))]
    {
        compile_error!("barrier_after_flush() is not implemented for this architecture");
    }
}

/// Returns `true` if `buffer_settings` describes a non-contiguous System RAM (`heap.id == 0`)
/// allocation.
pub(crate) fn is_non_contiguous_system_ram(
    buffer_settings: &fsysmem2::BufferMemorySettings,
) -> bool {
    buffer_settings.is_physically_contiguous == Some(false)
        && buffer_settings.heap.as_ref().is_some_and(|h| {
            h.heap_type.as_deref() == Some(sysmem_heap::HEAP_TYPE_SYSTEM_RAM) && h.id == Some(0)
        })
}

/// Error returned by [`set_thread_role`], preserving both the failure phase/underlying error for
/// diagnostics and the mapped `zx::Status`.
#[derive(Debug)]
pub(crate) enum SetThreadRoleError {
    Connect(String),
    DuplicateHandle(zx::Status),
    Fidl(fidl::Error),
    RoleManager(zx::Status),
}

impl SetThreadRoleError {
    pub(crate) fn status(&self) -> zx::Status {
        match self {
            Self::Connect(_) | Self::Fidl(_) => zx::Status::INTERNAL,
            Self::DuplicateHandle(status) | Self::RoleManager(status) => *status,
        }
    }
}

impl std::fmt::Display for SetThreadRoleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(err) => write!(f, "connect to RoleManager failed: {err}"),
            Self::DuplicateHandle(status) => write!(f, "duplicate thread handle failed: {status}"),
            Self::Fidl(err) => write!(f, "RoleManager.SetRole FIDL failed: {err:?}"),
            Self::RoleManager(status) => write!(f, "RoleManager.SetRole returned: {status}"),
        }
    }
}

/// Applies a `fuchsia.scheduler.RoleManager` scheduler role to the calling thread.
///
/// Returns a [`SetThreadRoleError`] without logging so callers can log at their own severity.
pub(crate) fn set_thread_role(role_name: &str) -> Result<(), SetThreadRoleError> {
    let role_manager = connect_to_protocol_sync::<fscheduler::RoleManagerMarker>()
        .map_err(|err| SetThreadRoleError::Connect(format!("{err:?}")))?;
    let thr_dup =
        fuchsia_runtime::with_thread_self(|thr| thr.duplicate_handle(zx::Rights::SAME_RIGHTS))
            .map_err(SetThreadRoleError::DuplicateHandle)?;
    let req = fscheduler::RoleManagerSetRoleRequest {
        target: Some(fscheduler::RoleTarget::Thread(thr_dup)),
        role: Some(fscheduler::RoleName { role: role_name.to_string() }),
        ..Default::default()
    };
    match role_manager.set_role(req, zx::MonotonicInstant::INFINITE) {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(status_raw)) => {
            Err(SetThreadRoleError::RoleManager(zx::Status::err_from_raw(status_raw)))
        }
        Err(err) => Err(SetThreadRoleError::Fidl(err)),
    }
}

/// Thin newtype implementing [`zx::AsHandleRef`] for `Rc<T>` so [`fasync::OnSignals`] can watch a
/// handle owned by `Rc<T>` without duplicating its kernel handle.
pub(crate) struct RcHandle<T>(pub(crate) Rc<T>);

impl<T> Clone for RcHandle<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T: zx::AsHandleRef> zx::AsHandleRef for RcHandle<T> {
    fn as_handle_ref(&self) -> zx::HandleRef<'_> {
        self.0.as_handle_ref()
    }
}

/// Shared, synchronously cancellable slot wrapping [`fasync::OnSignals`] over an [`RcHandle`].
///
/// Dropping a [`fasync::Task`] on `fuchsia_async` may defer dropping its future onto the
/// executor's run queue. Clearing the inner `Option` synchronously drops the `OnSignals` (calling
/// `zx_port_cancel_key` and releasing its `Rc<T>` clone) immediately. Uses `Cell` rather than `RefCell`
/// so completion callbacks can mutate owning state without borrow conflicts.
pub(crate) type OnSignalsSlot<T> =
    Rc<Cell<Option<Pin<Box<fasync::OnSignals<'static, RcHandle<T>>>>>>>;

/// Future polling an [`OnSignalsSlot`], returning `None` if cancelled before completion.
pub(crate) struct SharedOnSignals<T: zx::AsHandleRef + 'static>(pub(crate) OnSignalsSlot<T>);

impl<T: zx::AsHandleRef + 'static> Future for SharedOnSignals<T> {
    type Output = Option<Result<zx::Signals, zx::Status>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Some(mut fut) = self.0.take() else {
            return Poll::Ready(None);
        };
        match fut.as_mut().poll(cx) {
            Poll::Pending => {
                self.0.set(Some(fut));
                Poll::Pending
            }
            Poll::Ready(res) => {
                // `fut` drops before returning `Ready`, releasing its `Rc<T>` clone immediately so
                // callers such as `Rc::try_unwrap` observe the updated strong count.
                Poll::Ready(Some(res))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn rounding_edge_cases() {
        assert_eq!(check_round_down_u64(10, 0), None);
        assert_eq!(check_round_up_u64(10, 0), None);
        assert_eq!(check_round_down_u64(0, 4), Some(0));
        assert_eq!(check_round_up_u64(0, 4), Some(0));
        assert_eq!(check_round_down_u64(7, 4), Some(4));
        assert_eq!(check_round_up_u64(7, 4), Some(8));
        assert_eq!(check_round_up_u64(8, 4), Some(8));
        assert_eq!(check_round_up_u64(u64::MAX, 2), None);
        assert_eq!(check_round_up_u64(u64::MAX, 1), Some(u64::MAX));
        assert_eq!(check_round_up_u32(4294950912, 344064), Some(4294950912));
        assert_eq!(check_round_up_u32(u32::MAX, 2), None);
        assert_eq!(check_round_down_u32(15, 4), Some(12));
    }

    #[fuchsia::test]
    fn lcm_and_gcd() {
        assert_eq!(gcd_u64(12, 18), 6);
        assert_eq!(checked_lcm_u64(0, 5), None);
        assert_eq!(checked_lcm_u64(5, 0), None);
        assert_eq!(checked_lcm_u32(0, 5), None);
        assert_eq!(checked_lcm_u64(12, 18), Some(36));
        assert_eq!(checked_lcm_u32(6, 8), Some(24));
        assert_eq!(checked_lcm_u32(u32::MAX, 2), None);
    }

    #[fuchsia::test]
    fn usage_predicates() {
        let empty = fsysmem2::BufferUsage::default();
        assert!(!is_write_usage(&empty));
        assert!(!is_cpu_usage(&empty));
        assert!(!is_any_usage(&empty));
        assert!(!is_none_usage_permit_allocation(&empty));

        let none_permit = fsysmem2::BufferUsage {
            none: Some(fsysmem2::NONE_USAGE_PERMIT_ALLOCATION),
            ..Default::default()
        };
        assert!(!is_any_usage(&none_permit));
        assert!(is_none_usage_permit_allocation(&none_permit));

        let cpu_read =
            fsysmem2::BufferUsage { cpu: Some(fsysmem2::CPU_USAGE_READ), ..Default::default() };
        assert!(is_cpu_usage(&cpu_read));
        assert!(is_any_usage(&cpu_read));
        assert!(!is_write_usage(&cpu_read));

        let cpu_write =
            fsysmem2::BufferUsage { cpu: Some(fsysmem2::CPU_USAGE_WRITE), ..Default::default() };
        assert!(is_write_usage(&cpu_write));

        let display_layer = fsysmem2::BufferUsage {
            display: Some(fsysmem2::DISPLAY_USAGE_LAYER),
            ..Default::default()
        };
        assert!(is_any_usage(&display_layer));
        assert!(!is_write_usage(&display_layer));

        let video_dec = fsysmem2::BufferUsage {
            video: Some(fsysmem2::VIDEO_USAGE_HW_DECODER),
            ..Default::default()
        };
        assert!(is_write_usage(&video_dec));
    }
}
