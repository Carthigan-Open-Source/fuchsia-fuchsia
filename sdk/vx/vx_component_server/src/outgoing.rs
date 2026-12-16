// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Outgoing component directory handle (`PA_DIRECTORY_REQUEST`), single-message
//! `Directory.Open` reading ([`read_outgoing_open_into`]), and reactor serving
//! entry points.

use core::mem::ManuallyDrop;

use vx_async::{CHANNEL_WAIT_SIGNALS, Executor, PacketAction, ReceiverSlot};
use vx_core::slice::copy_into;
use vx_fidl_wire::FIDL_HEADER_SIZE;
use vx_runtime::{HandleInfo as StartupHandleInfo, take_startup_handle};
use vx_vfs::{ReadOpenStatus, VfsOpen, read_open_into};
use vx_zx::sys::ZxHandle;
use vx_zx::{Channel, Handle, HandleRef, NullableHandle, Port, Signals, Status};

use crate::service_dir::{DEFAULT_SERVICE_RIGHTS, DirectoryCtx, ServiceEntry};

/// Default 8-byte-aligned receive buffer capacity (in bytes) for
/// `fuchsia.io/Directory.Open` requests on `PA_DIRECTORY_REQUEST`.
pub const DEFAULT_DIR_MSG_BUF_CAP: usize = 256;

/// Owned RAII handle to a component's `PA_DIRECTORY_REQUEST` outgoing
/// directory channel.
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct OutgoingDir(Channel);

impl Default for OutgoingDir {
    #[inline(always)]
    fn default() -> Self {
        Self::from_channel(Channel::invalid())
    }
}

impl OutgoingDir {
    /// Wrap an owned Zircon [`Channel`] as an `OutgoingDir`.
    #[inline(always)]
    pub const fn from_channel(channel: Channel) -> Self {
        Self(channel)
    }

    /// Consume this wrapper and return the underlying owned [`Channel`].
    #[inline(always)]
    pub fn into_channel(self) -> Channel {
        self.0
    }

    /// Borrow the underlying [`Channel`].
    #[inline(always)]
    pub const fn as_channel(&self) -> &Channel {
        &self.0
    }

    /// Wrap a raw `PA_DIRECTORY_REQUEST` channel handle.
    ///
    /// # Safety
    ///
    /// `handle` must be an owned Zircon channel handle (or `ZX_HANDLE_INVALID`,
    /// which [`OutgoingDir::serve`] rejects cleanly).
    #[inline(always)]
    pub const unsafe fn from_raw(handle: ZxHandle) -> Self {
        // SAFETY: Caller guarantees sole ownership transfer of `handle` as a Zircon channel
        // (or `ZX_HANDLE_INVALID`).
        Self(unsafe { Channel::from_raw(handle) })
    }

    /// Consume this wrapper and return the raw Zircon channel handle without closing it.
    #[inline(always)]
    pub fn into_raw(self) -> ZxHandle {
        self.0.into_raw()
    }

    /// Register `self` on a caller-owned [`Executor`] backed by `dir_ctx`.
    ///
    /// Returns the allocated slot index, or `Err(Status::INVALID_ARGS)` if
    /// `dir_ctx.msg_buf()` is not 8-byte aligned or shorter than
    /// [`FIDL_HEADER_SIZE`] bytes. Callers needing additional pre-opened server
    /// channels (such as a `fuchsia.inspect/Tree` published to `InspectSink`)
    /// can register them directly on the same `exec` before running it.
    ///
    /// # Safety
    ///
    /// `dir_ctx` must remain at its current memory address, valid, and not
    /// mutably aliased for as long as the registered slot remains active on
    /// `exec` (i.e. declare `dir_ctx` before `exec` or close/drop `exec` first).
    #[curry::verified]
    pub unsafe fn register_on(
        self,
        exec: &mut Executor<'_>,
        dir_ctx: &mut DirectoryCtx<'_>,
    ) -> Result<usize, Status> {
        let dir_handle = validate_serve_args(self, dir_ctx.msg_buf())?;
        exec.register(dir_handle, CHANNEL_WAIT_SIGNALS, local_dir_receiver, dir_ctx.as_ctx_ptr())
    }

    /// Serve `self` on a freshly created Zircon port using `entries`, `slots`,
    /// and 8-byte-aligned `dir_buf` (at least [`FIDL_HEADER_SIZE`] bytes),
    /// running [`vx_async::Executor::run_singlethreaded_in_place`] until clean
    /// shutdown or port error.
    #[curry::verified]
    pub fn serve(
        self,
        entries: &[ServiceEntry],
        slots: &mut [ReceiverSlot],
        dir_buf: &mut [u8],
    ) -> Result<(), Status> {
        if !is_valid_dir_buf(dir_buf) {
            return Err(Status::INVALID_ARGS);
        }
        let mut dir_ctx = DirectoryCtx::new(entries, dir_buf);
        let mut exec = Executor::empty();
        Executor::new_into(slots, &mut exec)?;
        // SAFETY: `dir_ctx` is declared before `exec` (so `exec` drops and
        // clears all slots first) and is never moved or aliased while `exec` runs.
        unsafe { self.register_on(&mut exec, &mut dir_ctx)? };
        exec.run_singlethreaded_in_place()
    }
}

/// Take ownership of the component's `PA_DIRECTORY_REQUEST` [`OutgoingDir`]
/// channel from startup handles (`vx_runtime::take_startup_handle`).
///
/// Returns `Err(Status::NOT_FOUND)` if `PA_DIRECTORY_REQUEST` is absent or was
/// already taken.
#[curry::verified]
pub fn take_outgoing_dir() -> Result<OutgoingDir, Status> {
    let Some(raw) = take_startup_handle(StartupHandleInfo::DIRECTORY_REQUEST) else {
        return Err(Status::NOT_FOUND);
    };
    let Ok(handle) = Handle::try_from(raw) else {
        return Err(Status::NOT_FOUND);
    };
    Ok(OutgoingDir::from_channel(Channel::from(handle)))
}

#[inline(always)]
fn is_valid_dir_buf(dir_buf: &[u8]) -> bool {
    dir_buf.len() >= FIDL_HEADER_SIZE && ((dir_buf.as_ptr() as usize) & 7) == 0
}

#[curry::verified]
fn validate_serve_args(dir: OutgoingDir, dir_buf: &[u8]) -> Result<Handle, Status> {
    if !is_valid_dir_buf(dir_buf) {
        return Err(Status::INVALID_ARGS);
    }
    Handle::try_from(dir.into_channel().into_handle())
}

fn local_dir_receiver(
    port: &Port,
    slots: &mut [ReceiverSlot],
    slot_idx: usize,
    h_dir: HandleRef<'_>,
    observed: Signals,
    ctx: *mut u8,
) -> PacketAction {
    // SAFETY: `local_dir_receiver` is private and only registered by
    // `OutgoingDir::register_on` with a live, uniquely borrowed `DirectoryCtx`.
    unsafe { DirectoryCtx::on_directory(port, slots, slot_idx, h_dir, observed, ctx) }
}

/// Ergonomic pattern-matching view of [`OutgoingOpenEvent`].
#[curry::opaque]
#[repr(C)]
pub enum OutgoingOpen {
    /// A valid `fuchsia.io/Directory.Open` request was decoded; its canonical
    /// relative path bytes were copied into `out_path[..path_len]` and
    /// `channel` is the owned, rights-checked, non-self-aliasing server end.
    Opened { path_len: usize, channel: Channel },
    /// Retryable or ignored event: caller should rearm the directory channel.
    Retry,
    /// Fatal directory channel error (e.g., `Status::PEER_CLOSED` or
    /// `Status::BAD_HANDLE`).
    Closed(Status),
}

/// Compact 2-scalar `#[repr(C)]` outcome of reading and decoding one
/// `fuchsia.io/Directory.Open` message via [`read_outgoing_open_into`].
#[curry::opaque(drop = Self::reset_meta)]
#[repr(C)]
pub struct OutgoingOpenEvent {
    meta: i64,
    #[owned]
    channel: Channel,
}

const _: () = assert!(core::mem::size_of::<OutgoingOpenEvent>() == 16);
const _: () = assert!(core::mem::align_of::<OutgoingOpenEvent>() == 8);
const _: () = assert!(core::mem::offset_of!(OutgoingOpenEvent, meta) == 0);
const _: () = assert!(core::mem::offset_of!(OutgoingOpenEvent, channel) == 8);

impl Default for OutgoingOpenEvent {
    #[inline(always)]
    fn default() -> Self {
        Self::retry()
    }
}

impl OutgoingOpenEvent {
    #[inline(always)]
    fn reset_meta(&mut self) {
        self.meta = 0;
    }

    /// Construct an `Opened` outcome (`path_len` in `1..=i64::MAX as usize`,
    /// valid owned `channel`; `0` or values `> i64::MAX as usize` encode
    /// `Retry` / `Closed` and discard `channel`).
    #[inline(always)]
    pub const fn opened(path_len: usize, channel: Channel) -> Self {
        Self { meta: path_len as i64, channel: ManuallyDrop::new(channel) }
    }

    /// Construct a `Retry` outcome (`meta = 0`, invalid no-op-drop channel).
    #[inline(always)]
    pub const fn retry() -> Self {
        Self {
            meta: 0,
            channel: ManuallyDrop::new(Channel::from_handle(NullableHandle::invalid())),
        }
    }

    /// Construct a `Closed(status)` outcome (`meta < 0`, invalid channel).
    #[inline(always)]
    pub const fn closed(status: Status) -> Self {
        let raw = status.into_raw();
        let code = if raw < 0 { raw as i64 } else { Status::INTERNAL.into_raw() as i64 };
        Self {
            meta: code,
            channel: ManuallyDrop::new(Channel::from_handle(NullableHandle::invalid())),
        }
    }

    /// Return `true` iff this event is a retryable/ignored directory event.
    #[inline(always)]
    pub const fn is_retry(&self) -> bool {
        self.meta == 0
    }

    /// Return `true` iff this event is a fatal directory channel error.
    #[inline(always)]
    pub const fn is_closed(&self) -> bool {
        self.meta < 0
    }

    /// Return the fatal [`Status`] iff [`Self::is_closed`] holds.
    #[inline(always)]
    pub const fn closed_status(&self) -> Option<Status> {
        if self.meta < 0 { Some(Status::err_from_raw(self.meta as i32)) } else { None }
    }

    /// Convert into an ergonomic [`OutgoingOpen`] enum for `match` dispatch.
    #[inline(always)]
    pub fn into_open(mut self) -> OutgoingOpen {
        if self.meta > 0 {
            let path_len = self.meta as usize;
            let channel = core::mem::take(&mut *self.channel);
            core::mem::forget(self);
            OutgoingOpen::Opened { path_len, channel }
        } else if self.meta == 0 {
            OutgoingOpen::Retry
        } else {
            OutgoingOpen::Closed(Status::err_from_raw(self.meta as i32))
        }
    }
}

/// Read and decode one `fuchsia.io/Directory.Open` request from `dir` using
/// [`vx_vfs::read_open`] with [`DEFAULT_SERVICE_RIGHTS`], copying the canonical
/// path into `out_path[..path_len]` (closing the channel and returning
/// [`OutgoingOpenEvent::retry`] if `out_path` is too small).
#[curry::verified]
pub fn read_outgoing_open_into(
    dir: &Channel,
    msg_buf: &mut [u8],
    out_path: &mut [u8],
) -> OutgoingOpenEvent {
    let mut open = VfsOpen::empty();
    match read_open_into(dir, msg_buf, DEFAULT_SERVICE_RIGHTS, &mut open) {
        ReadOpenStatus::Opened => match copy_into(open.path(), out_path) {
            Some(path_len) if path_len > 0 => {
                OutgoingOpenEvent::opened(path_len, open.take_object())
            }
            _ => OutgoingOpenEvent::retry(),
        },
        ReadOpenStatus::Retry => OutgoingOpenEvent::retry(),
        ReadOpenStatus::Closed(st) => OutgoingOpenEvent::closed(st),
    }
}
