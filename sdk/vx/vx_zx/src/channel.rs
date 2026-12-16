// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zircon bidirectional message channel (`ZX_OBJ_TYPE_CHANNEL`), mirroring
//! upstream `sdk/vx/zx/src/channel.rs`.

use core::mem::MaybeUninit;
use core::ptr;

use vx_sys::{
    ZX_HANDLE_INVALID, ZxChannelCallArgs, ZxHandle, ZxHandleDisposition, ZxHandleInfo, ZxTime,
    zx_channel_call, zx_channel_create, zx_channel_read, zx_channel_read_etc, zx_channel_write,
    zx_channel_write_etc,
};

use crate::handle::{
    HandleDisposition, HandleInfo, HandleOp, NullableHandle, Peered, impl_handle_based,
};
use crate::status::Status;

/// Option flag for `zx_channel_read` / `zx_channel_read_etc`: if the message
/// does not fit in the caller's byte or handle buffer, discard the message (and
/// close any handles it carried) and return [`Status::BUFFER_TOO_SMALL`]
/// instead of leaving the message queued.
pub const ZX_CHANNEL_READ_MAY_DISCARD: u32 = 1;

/// Outcome of [`Channel::read_with_actual`] and [`Channel::read_etc_with_actual`],
/// preserving kernel-populated `actual_bytes` / `actual_handles` on
/// [`Status::BUFFER_TOO_SMALL`], mirroring upstream `zx::ChannelReadResult`.
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum ChannelReadResult {
    /// Message read successfully into caller buffers.
    Ok { actual_bytes: usize, actual_handles: usize },
    /// Caller's byte or handle buffer was too small (`ZX_ERR_BUFFER_TOO_SMALL`);
    /// `bytes_avail` and `handles_avail` carry the kernel-populated message sizes.
    BufferTooSmall { bytes_avail: usize, handles_avail: usize },
    /// Any other Zircon error status.
    Err(Status),
}

impl ChannelReadResult {
    /// Return `true` iff the read succeeded (`ChannelReadResult::Ok`).
    #[inline(always)]
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    /// Convert into `Result<(usize, usize), Status>`, discarding `bytes_avail` /
    /// `handles_avail` on [`Self::BufferTooSmall`].
    #[inline(always)]
    pub const fn into_result(self) -> Result<(usize, usize), Status> {
        match self {
            Self::Ok { actual_bytes, actual_handles } => Ok((actual_bytes, actual_handles)),
            Self::BufferTooSmall { .. } => Err(Status::BUFFER_TOO_SMALL),
            Self::Err(e) => Err(e),
        }
    }
}

impl_handle_based!(
    /// Owned RAII handle to a Zircon channel (`ZX_OBJ_TYPE_CHANNEL`).
    Channel
);

impl Peered for Channel {}

impl Channel {
    /// Create a connected pair of Zircon channel endpoints via `zx_channel_create`.
    #[inline(always)]
    pub fn create() -> Result<(Channel, Channel), Status> {
        let mut h0: ZxHandle = ZX_HANDLE_INVALID;
        let mut h1: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `h0` and `h1` are valid writable out-pointers for `zx_channel_create`.
        let st =
            unsafe { zx_channel_create(0, &mut h0 as *mut ZxHandle, &mut h1 as *mut ZxHandle) };
        Status::ok(st)?;
        // SAFETY: `zx_channel_create` returned `ZX_OK`, transferring sole ownership of two
        // newly created channel handles in `h0` and `h1`.
        Ok((unsafe { Channel::from_raw(h0) }, unsafe { Channel::from_raw(h1) }))
    }

    /// Write `bytes` and transfer all `handles` on this channel via `zx_channel_write`.
    ///
    /// Per Zircon's syscall contract, `zx_channel_write` unconditionally consumes
    /// every handle in `handles` on **both success and error**. Every slot in
    /// `handles` is immediately cleared to [`NullableHandle::invalid()`] after
    /// the syscall so `Drop` never double-closes moved handles.
    ///
    /// Returns `Err(Status::OUT_OF_RANGE)` without invoking the syscall (leaving
    /// `handles` intact for normal RAII cleanup) if `bytes.len()` or `handles.len()`
    /// exceeds `u32::MAX`.
    #[inline(always)]
    pub fn write(&self, bytes: &[u8], handles: &mut [NullableHandle]) -> Result<(), Status> {
        if bytes.len() > (u32::MAX as usize) || handles.len() > (u32::MAX as usize) {
            return Err(Status::OUT_OF_RANGE);
        }
        let bytes_ptr = if bytes.is_empty() { ptr::null() } else { bytes.as_ptr() };
        let handles_ptr =
            if handles.is_empty() { ptr::null() } else { handles.as_ptr() as *const ZxHandle };
        // SAFETY: `bytes_ptr` and `handles_ptr` are valid for reading their respective lengths
        // (verified `<= u32::MAX`), and `NullableHandle` is `#[repr(transparent)]` over `ZxHandle`.
        let st = unsafe {
            zx_channel_write(
                self.raw_handle(),
                0,
                bytes_ptr,
                bytes.len() as u32,
                handles_ptr,
                handles.len() as u32,
            )
        };
        // `zx_channel_write` unconditionally consumes every handle even on error.
        // Forget each moved handle while leaving `NullableHandle::invalid()` in place
        // so `Drop` never double-closes consumed handles.
        for slot in handles.iter_mut() {
            core::mem::forget(slot.take());
        }
        Status::ok(st)
    }

    /// Write `bytes` and transfer `handles` with explicit dispositions via
    /// `zx_channel_write_etc`.
    ///
    /// Per Zircon's syscall contract, `zx_channel_write_etc` unconditionally
    /// consumes every [`HandleOp::Move`] handle on **both success and error**
    /// (and leaves [`HandleOp::Duplicate`] source handles owned by the caller).
    /// Immediately clears every `Move` slot to [`NullableHandle::invalid()`]
    /// while preserving per-handle [`HandleDisposition::result`] codes.
    #[inline(always)]
    pub fn write_etc(
        &self,
        bytes: &[u8],
        handles: &mut [HandleDisposition<'_>],
    ) -> Result<(), Status> {
        if bytes.len() > (u32::MAX as usize) || handles.len() > (u32::MAX as usize) {
            return Err(Status::OUT_OF_RANGE);
        }
        let bytes_ptr = if bytes.is_empty() { ptr::null() } else { bytes.as_ptr() };
        let handles_ptr = if handles.is_empty() {
            ptr::null_mut()
        } else {
            handles.as_mut_ptr() as *mut ZxHandleDisposition
        };
        // SAFETY: `bytes_ptr` is readable for `bytes.len()` bytes, `handles_ptr` is writable for
        // `handles.len()` elements, and `HandleDisposition` is layout-identical to
        // `ZxHandleDisposition` (verified by compile-time layout assertions).
        let st = unsafe {
            zx_channel_write_etc(
                self.raw_handle(),
                0,
                bytes_ptr,
                bytes.len() as u32,
                handles_ptr,
                handles.len() as u32,
            )
        };
        // `zx_channel_write_etc` unconditionally consumes every Move disposition
        // even on error; Duplicate dispositions keep the caller's handle intact.
        for slot in handles.iter_mut() {
            if let HandleOp::Move(h) = &mut *slot.handle_op {
                core::mem::forget(h.take());
            }
        }
        Status::ok(st)
    }

    /// Read a message from this channel into caller-provided `bytes` and `handles`
    /// buffers via `zx_channel_read`, preserving kernel-populated `actual_bytes`
    /// and `actual_handles` on [`Status::BUFFER_TOO_SMALL`].
    ///
    /// Any previously valid handles in `handles` are closed cleanly before the
    /// syscall so no handle can leak by being overwritten.
    #[inline(always)]
    pub fn read_with_actual(
        &self,
        bytes: &mut [u8],
        handles: &mut [NullableHandle],
    ) -> ChannelReadResult {
        self.read_with_actual_options(0, bytes, handles)
    }

    /// Variant of [`Channel::read_with_actual`] passing explicit `zx_channel_read`
    /// `options` (e.g., `0` or [`ZX_CHANNEL_READ_MAY_DISCARD`]).
    #[inline(always)]
    pub fn read_with_actual_options(
        &self,
        options: u32,
        bytes: &mut [u8],
        handles: &mut [NullableHandle],
    ) -> ChannelReadResult {
        let bytes_ptr = if bytes.is_empty() { ptr::null_mut() } else { bytes.as_mut_ptr() };
        // SAFETY: `bytes_ptr` is valid for writing `bytes.len()` bytes.
        unsafe { self.read_raw_actual(options, bytes_ptr, bytes.len(), handles) }
    }

    /// Read a message from this channel into caller-provided `bytes` and `handles`
    /// buffers via `zx_channel_read`, returning `(actual_bytes, actual_handles)`.
    ///
    /// Any previously valid handles in `handles` are closed cleanly before the
    /// syscall so no handle can leak by being overwritten.
    #[inline(always)]
    pub fn read(
        &self,
        bytes: &mut [u8],
        handles: &mut [NullableHandle],
    ) -> Result<(usize, usize), Status> {
        self.read_with_actual(bytes, handles).into_result()
    }

    /// Read a message from this channel into caller-provided `bytes` and `handles`
    /// buffers via `zx_channel_read` with [`ZX_CHANNEL_READ_MAY_DISCARD`].
    ///
    /// If the next queued message does not fit in `bytes` or `handles`, Zircon
    /// discards the message (closing any handles it carried) and returns
    /// `Err(Status::BUFFER_TOO_SMALL)`.
    #[inline(always)]
    pub fn read_may_discard(
        &self,
        bytes: &mut [u8],
        handles: &mut [NullableHandle],
    ) -> Result<(usize, usize), Status> {
        self.read_with_actual_options(ZX_CHANNEL_READ_MAY_DISCARD, bytes, handles).into_result()
    }

    /// Read a message from this channel into an uninitialized byte buffer and
    /// `handles` via `zx_channel_read`, returning `(actual_bytes, actual_handles)`.
    ///
    /// On `Ok((actual_bytes, _))`, the kernel has initialized `bytes[..actual_bytes]`.
    #[inline(always)]
    pub fn read_uninit(
        &self,
        bytes: &mut [MaybeUninit<u8>],
        handles: &mut [NullableHandle],
    ) -> Result<(usize, usize), Status> {
        let bytes_ptr =
            if bytes.is_empty() { ptr::null_mut() } else { bytes.as_mut_ptr() as *mut u8 };
        // SAFETY: `bytes_ptr` is valid for writing `bytes.len()` bytes.
        unsafe { self.read_raw_actual(0, bytes_ptr, bytes.len(), handles).into_result() }
    }

    /// Variant of [`Channel::read_uninit`] passing explicit `zx_channel_read`
    /// `options` (e.g., `0` or [`ZX_CHANNEL_READ_MAY_DISCARD`]).
    #[inline(always)]
    pub fn read_uninit_with_options(
        &self,
        options: u32,
        bytes: &mut [MaybeUninit<u8>],
        handles: &mut [NullableHandle],
    ) -> Result<(usize, usize), Status> {
        let bytes_ptr =
            if bytes.is_empty() { ptr::null_mut() } else { bytes.as_mut_ptr() as *mut u8 };
        // SAFETY: `bytes_ptr` is valid for writing `bytes.len()` bytes.
        unsafe { self.read_raw_actual(options, bytes_ptr, bytes.len(), handles).into_result() }
    }

    /// # Safety
    ///
    /// When `bytes_len > 0`, `bytes_ptr` must be valid for writing `bytes_len` bytes.
    #[inline(always)]
    unsafe fn read_raw_actual(
        &self,
        options: u32,
        bytes_ptr: *mut u8,
        bytes_len: usize,
        handles: &mut [NullableHandle],
    ) -> ChannelReadResult {
        if bytes_len > (u32::MAX as usize) || handles.len() > (u32::MAX as usize) {
            return ChannelReadResult::Err(Status::OUT_OF_RANGE);
        }
        let n_handles = handles.len();
        for slot in handles.iter_mut() {
            drop(slot.take());
        }
        let handles_ptr =
            if n_handles == 0 { ptr::null_mut() } else { handles.as_mut_ptr() as *mut ZxHandle };
        let mut actual_bytes: u32 = 0;
        let mut actual_handles: u32 = 0;
        // SAFETY: Caller guarantees `bytes_ptr` is writable for `bytes_len` bytes, `handles_ptr`
        // is writable for `n_handles` `ZxHandle`s (cleared above), and out-pointers are valid.
        let st = unsafe {
            zx_channel_read(
                self.raw_handle(),
                options,
                bytes_ptr,
                handles_ptr,
                bytes_len as u32,
                n_handles as u32,
                &mut actual_bytes as *mut u32,
                &mut actual_handles as *mut u32,
            )
        };
        match Status::ok(st) {
            Ok(()) => ChannelReadResult::Ok {
                actual_bytes: actual_bytes as usize,
                actual_handles: actual_handles as usize,
            },
            Err(Status::BUFFER_TOO_SMALL) => ChannelReadResult::BufferTooSmall {
                bytes_avail: actual_bytes as usize,
                handles_avail: actual_handles as usize,
            },
            Err(e) => ChannelReadResult::Err(e),
        }
    }

    /// Synchronously write a request and wait for its reply via `zx_channel_call`,
    /// returning `(actual_bytes, actual_handles)` of the reply.
    ///
    /// Mirrors upstream `zx::Channel::call`. The request is `bytes` plus every
    /// handle in `handles`; the reply is read into `rd_bytes` / `rd_handles`.
    ///
    /// - **Transaction id:** the kernel overwrites `bytes[0..4]` *in the message
    ///   it enqueues* with a kernel-allocated txid (the caller's buffer itself is
    ///   not modified) and matches the reply by that txid. `bytes.len()` must be
    ///   at least 4 (the FIDL transaction header); otherwise the kernel returns
    ///   `ZX_ERR_INVALID_ARGS`.
    /// - **Handle consumption:** per Zircon's syscall contract, every handle in
    ///   `handles` is consumed on **both success and error** (once the syscall is
    ///   invoked). Every slot is cleared to [`NullableHandle::invalid()`] after
    ///   the syscall so `Drop` never double-closes moved handles.
    /// - **Reply handles:** any previously valid handles in `rd_handles` are
    ///   closed cleanly before the syscall so none can leak by being overwritten;
    ///   received handles are owned by the `rd_handles` slots via RAII.
    /// - **`Status::BUFFER_TOO_SMALL` & `#![no_std]` stack-budget tradeoff:**
    ///   Unlike upstream `zx::Channel::call` (which requires full
    ///   `ZX_CHANNEL_MAX_MSG_BYTES` (64 KiB) and `ZX_CHANNEL_MAX_MSG_HANDLES`
    ///   (64) reply capacity before issuing the syscall), this `#![no_std]`
    ///   wrapper intentionally accepts caller-sized stack buffers so verified
    ///   components can stay within bounded `max_stack_bytes` frames. Callers
    ///   **must** size `rd_bytes` / `rd_handles` for their protocol's maximum
    ///   reply (or 64 KiB / 64 handles when unbounded): if a reply does not fit,
    ///   Zircon discards the reply and returns `Status::BUFFER_TOO_SMALL`
    ///   without reporting its actual sizes.
    /// - **Hosted visor fibers:** Do **not** call blocking `Channel::call` from
    ///   single-threaded hosted visor components; use non-blocking
    ///   `<Proto>AsyncProxy` / `vx_fidl::AsyncClient` instead.
    /// - **`Status::TIMED_OUT`** if `deadline` passes, **`Status::PEER_CLOSED`**
    ///   if the peer closed before replying.
    ///
    /// Returns `Err(Status::OUT_OF_RANGE)` without invoking the syscall (leaving
    /// every `handles` and `rd_handles` slot intact for normal RAII cleanup) if
    /// any of the four buffer lengths exceeds `u32::MAX`.
    #[inline(always)]
    pub fn call(
        &self,
        deadline: ZxTime,
        bytes: &[u8],
        handles: &mut [NullableHandle],
        rd_bytes: &mut [u8],
        rd_handles: &mut [NullableHandle],
    ) -> Result<(usize, usize), Status> {
        let rd_ptr = if rd_bytes.is_empty() { ptr::null_mut() } else { rd_bytes.as_mut_ptr() };
        // SAFETY: `rd_ptr` is valid for writing `rd_bytes.len()` bytes.
        unsafe { self.call_raw(deadline, bytes, handles, rd_ptr, rd_bytes.len(), rd_handles) }
    }

    /// Variant of [`Channel::call`] receiving reply bytes into an uninitialized
    /// slice. On `Ok((actual_bytes, _))`, `rd_bytes[..actual_bytes]` is initialized.
    #[inline(always)]
    pub fn call_uninit(
        &self,
        deadline: ZxTime,
        bytes: &[u8],
        handles: &mut [NullableHandle],
        rd_bytes: &mut [MaybeUninit<u8>],
        rd_handles: &mut [NullableHandle],
    ) -> Result<(usize, usize), Status> {
        let rd_ptr =
            if rd_bytes.is_empty() { ptr::null_mut() } else { rd_bytes.as_mut_ptr() as *mut u8 };
        // SAFETY: `rd_ptr` is valid for writing `rd_bytes.len()` bytes.
        unsafe { self.call_raw(deadline, bytes, handles, rd_ptr, rd_bytes.len(), rd_handles) }
    }

    /// # Safety
    ///
    /// When `rd_bytes_len > 0`, `rd_bytes_ptr` must be valid for writing `rd_bytes_len` bytes.
    #[inline(always)]
    unsafe fn call_raw(
        &self,
        deadline: ZxTime,
        bytes: &[u8],
        handles: &mut [NullableHandle],
        rd_bytes_ptr: *mut u8,
        rd_bytes_len: usize,
        rd_handles: &mut [NullableHandle],
    ) -> Result<(usize, usize), Status> {
        if bytes.len() > (u32::MAX as usize)
            || handles.len() > (u32::MAX as usize)
            || rd_bytes_len > (u32::MAX as usize)
            || rd_handles.len() > (u32::MAX as usize)
        {
            return Err(Status::OUT_OF_RANGE);
        }
        let n_rd_handles = rd_handles.len();
        for slot in rd_handles.iter_mut() {
            drop(slot.take());
        }
        let rd_h_base = rd_handles.as_mut_ptr();
        let args = ZxChannelCallArgs {
            wr_bytes: if bytes.is_empty() { ptr::null() } else { bytes.as_ptr() },
            wr_handles: if handles.is_empty() {
                ptr::null()
            } else {
                handles.as_ptr() as *const ZxHandle
            },
            rd_bytes: rd_bytes_ptr,
            rd_handles: if n_rd_handles == 0 {
                ptr::null_mut()
            } else {
                rd_h_base as *mut ZxHandle
            },
            wr_num_bytes: bytes.len() as u32,
            wr_num_handles: handles.len() as u32,
            rd_num_bytes: rd_bytes_len as u32,
            rd_num_handles: n_rd_handles as u32,
        };
        let mut actual_bytes: u32 = 0;
        let mut actual_handles: u32 = 0;
        // SAFETY: All pointers in `args` and out-pointers are valid for their respective counts
        // (verified `<= u32::MAX`); `rd_handles` was cleared above and `handles` is forgotten below.
        let st = unsafe {
            zx_channel_call(
                self.raw_handle(),
                0,
                deadline,
                &args as *const ZxChannelCallArgs,
                &mut actual_bytes as *mut u32,
                &mut actual_handles as *mut u32,
            )
        };
        // `zx_channel_call` unconditionally consumes every write handle even on
        // error. Forget each moved handle while leaving `NullableHandle::invalid()`
        // in place so `Drop` never double-closes consumed handles.
        for slot in handles.iter_mut() {
            core::mem::forget(slot.take());
        }
        Status::ok(st)?;
        Ok((actual_bytes as usize, actual_handles as usize))
    }

    /// Read a message and handle metadata into `bytes` and `handles` via
    /// `zx_channel_read_etc`, preserving kernel-populated `actual_bytes` and
    /// `actual_handles` on [`Status::BUFFER_TOO_SMALL`].
    ///
    /// Any previously valid handles in `handles` are closed cleanly before the
    /// syscall so no handle can leak by being overwritten.
    #[inline(always)]
    pub fn read_etc_with_actual(
        &self,
        bytes: &mut [u8],
        handles: &mut [HandleInfo],
    ) -> ChannelReadResult {
        self.read_etc_with_actual_options(0, bytes, handles)
    }

    /// Variant of [`Channel::read_etc_with_actual`] passing explicit
    /// `zx_channel_read_etc` `options` (e.g., `0` or
    /// [`ZX_CHANNEL_READ_MAY_DISCARD`]).
    #[inline(always)]
    pub fn read_etc_with_actual_options(
        &self,
        options: u32,
        bytes: &mut [u8],
        handles: &mut [HandleInfo],
    ) -> ChannelReadResult {
        let bytes_ptr = if bytes.is_empty() { ptr::null_mut() } else { bytes.as_mut_ptr() };
        // SAFETY: `bytes_ptr` is valid for writing `bytes.len()` bytes.
        unsafe { self.read_etc_raw_actual(options, bytes_ptr, bytes.len(), handles) }
    }

    /// Read a message and handle metadata into `bytes` and `handles` via
    /// `zx_channel_read_etc`, returning `(actual_bytes, actual_handles)`.
    ///
    /// Any previously valid handles in `handles` are closed cleanly before the
    /// syscall so no handle can leak by being overwritten.
    #[inline(always)]
    pub fn read_etc(
        &self,
        bytes: &mut [u8],
        handles: &mut [HandleInfo],
    ) -> Result<(usize, usize), Status> {
        self.read_etc_with_actual(bytes, handles).into_result()
    }

    /// Read a message and handle metadata into `bytes` and `handles` via
    /// `zx_channel_read_etc` with [`ZX_CHANNEL_READ_MAY_DISCARD`].
    ///
    /// If the next queued message does not fit in `bytes` or `handles`, Zircon
    /// discards the message (closing any handles it carried) and returns
    /// `Err(Status::BUFFER_TOO_SMALL)`.
    #[inline(always)]
    pub fn read_etc_may_discard(
        &self,
        bytes: &mut [u8],
        handles: &mut [HandleInfo],
    ) -> Result<(usize, usize), Status> {
        self.read_etc_with_actual_options(ZX_CHANNEL_READ_MAY_DISCARD, bytes, handles).into_result()
    }

    /// Variant of [`Channel::read_etc`] receiving message bytes into an
    /// uninitialized slice. On `Ok((actual_bytes, _))`, `bytes[..actual_bytes]`
    /// is initialized.
    #[inline(always)]
    pub fn read_etc_uninit(
        &self,
        bytes: &mut [MaybeUninit<u8>],
        handles: &mut [HandleInfo],
    ) -> Result<(usize, usize), Status> {
        let bytes_ptr =
            if bytes.is_empty() { ptr::null_mut() } else { bytes.as_mut_ptr() as *mut u8 };
        // SAFETY: `bytes_ptr` is valid for writing `bytes.len()` bytes.
        unsafe { self.read_etc_raw_actual(0, bytes_ptr, bytes.len(), handles).into_result() }
    }

    /// Variant of [`Channel::read_etc_uninit`] passing explicit
    /// `zx_channel_read_etc` `options` (e.g., `0` or
    /// [`ZX_CHANNEL_READ_MAY_DISCARD`]).
    #[inline(always)]
    pub fn read_etc_uninit_with_options(
        &self,
        options: u32,
        bytes: &mut [MaybeUninit<u8>],
        handles: &mut [HandleInfo],
    ) -> Result<(usize, usize), Status> {
        let bytes_ptr =
            if bytes.is_empty() { ptr::null_mut() } else { bytes.as_mut_ptr() as *mut u8 };
        // SAFETY: `bytes_ptr` is valid for writing `bytes.len()` bytes.
        unsafe { self.read_etc_raw_actual(options, bytes_ptr, bytes.len(), handles).into_result() }
    }

    /// # Safety
    ///
    /// When `bytes_len > 0`, `bytes_ptr` must be valid for writing `bytes_len` bytes.
    #[inline(always)]
    unsafe fn read_etc_raw_actual(
        &self,
        options: u32,
        bytes_ptr: *mut u8,
        bytes_len: usize,
        handles: &mut [HandleInfo],
    ) -> ChannelReadResult {
        if bytes_len > (u32::MAX as usize) || handles.len() > (u32::MAX as usize) {
            return ChannelReadResult::Err(Status::OUT_OF_RANGE);
        }
        let n_handles = handles.len();
        for slot in handles.iter_mut() {
            slot.clear();
        }
        let handles_ptr = if n_handles == 0 {
            ptr::null_mut()
        } else {
            handles.as_mut_ptr() as *mut ZxHandleInfo
        };
        let mut actual_bytes: u32 = 0;
        let mut actual_handles: u32 = 0;
        // SAFETY: Caller guarantees `bytes_ptr` is writable for `bytes_len` bytes, `handles_ptr`
        // is writable for `n_handles` `ZxHandleInfo` structs (cleared above, layout-identical to
        // `HandleInfo`), and out-pointers are valid.
        let st = unsafe {
            zx_channel_read_etc(
                self.raw_handle(),
                options,
                bytes_ptr,
                handles_ptr,
                bytes_len as u32,
                n_handles as u32,
                &mut actual_bytes as *mut u32,
                &mut actual_handles as *mut u32,
            )
        };
        match Status::ok(st) {
            Ok(()) => ChannelReadResult::Ok {
                actual_bytes: actual_bytes as usize,
                actual_handles: actual_handles as usize,
            },
            Err(Status::BUFFER_TOO_SMALL) => ChannelReadResult::BufferTooSmall {
                bytes_avail: actual_bytes as usize,
                handles_avail: actual_handles as usize,
            },
            Err(e) => ChannelReadResult::Err(e),
        }
    }
}
