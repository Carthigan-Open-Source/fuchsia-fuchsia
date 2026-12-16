// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Validated `fuchsia.io/Directory.Open` reading and decoding over generated
//! `fidl_fuchsia_io::decode_directory_open_request`.

use core::mem::ManuallyDrop;

use fidl_fuchsia_io::{DIRECTORY_OPEN_ORDINAL, Flags, decode_directory_open_request};
use vx_core::slice::{read_u32_le, read_u64_le};
use vx_zx::sys::ZxHandle;
use vx_zx::{Channel, HandleInfo, Rights, Status};

use crate::path::{check_channel_rights, is_valid_canonical_path};

/// Owned, fully validated `fuchsia.io/Directory.Open` request.
///
/// Opaque `#[repr(C)]` aggregate (`32` bytes, `8`-byte aligned; `Option<Self>`
/// is also `32` bytes via the non-null slice niche). `#[curry::opaque]` wires
/// [`Drop`] to a non-inlined teardown path that resets metadata and closes
/// `object` automatically.
#[curry::opaque(drop = Self::clear_metadata)]
#[repr(C)]
pub struct VfsOpen<'a> {
    /// Canonical relative path (borrowed from the message).
    path: &'a [u8],
    /// Decoded `fuchsia.io/Flags` (never contains [`Flags::FLAG_SEND_REPRESENTATION`]).
    flags: Flags,
    /// Owned transferred server-end channel (type/rights checked).
    #[owned]
    object: Channel,
    /// Rights of `object` (a superset of the required rights).
    rights: Rights,
}

const _: () = assert!(core::mem::size_of::<VfsOpen<'_>>() == 32);
const _: () = assert!(core::mem::align_of::<VfsOpen<'_>>() == 8);
const _: () = assert!(core::mem::size_of::<Option<VfsOpen<'_>>>() == 32);
const _: () = assert!(core::mem::offset_of!(VfsOpen<'_>, path) == 0);
const _: () = assert!(core::mem::offset_of!(VfsOpen<'_>, flags) == 16);
const _: () = assert!(core::mem::offset_of!(VfsOpen<'_>, object) == 24);
const _: () = assert!(core::mem::offset_of!(VfsOpen<'_>, rights) == 28);

impl Default for VfsOpen<'_> {
    #[inline(always)]
    fn default() -> Self {
        Self::empty()
    }
}

impl<'a> VfsOpen<'a> {
    #[inline(always)]
    fn clear_metadata(&mut self) {
        self.path = &[];
        self.flags = Flags::EMPTY;
        self.rights = Rights::NONE;
    }

    /// Construct an empty [`VfsOpen`] holding an empty path, [`Flags::EMPTY`],
    /// [`Channel::invalid()`], and [`Rights::NONE`].
    #[curry::verified]
    pub const fn empty() -> Self {
        Self {
            path: &[],
            flags: Flags::EMPTY,
            object: ManuallyDrop::new(Channel::invalid()),
            rights: Rights::NONE,
        }
    }

    /// Reset `self` to [`Self::empty()`] in place, closing any owned [`Channel`]
    /// cleanly via [`Drop`] (idempotent).
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self = Self::empty();
    }

    /// Return the validated canonical relative path borrowed from the request.
    #[curry::verified]
    pub const fn path(&self) -> &'a [u8] {
        self.path
    }

    /// Return the decoded `fuchsia.io/Flags`.
    #[curry::verified]
    pub const fn flags(&self) -> Flags {
        self.flags
    }

    /// Return a shared borrow of the transferred server-end [`Channel`].
    #[curry::verified]
    pub fn object(&self) -> &Channel {
        &self.object
    }

    /// Return the raw Zircon handle of the transferred server-end [`Channel`].
    #[curry::verified]
    pub fn object_raw_handle(&self) -> ZxHandle {
        self.object.raw_handle()
    }

    /// Return the verified rights of the transferred server-end [`Channel`].
    #[curry::verified]
    pub const fn rights(&self) -> Rights {
        self.rights
    }

    /// Extract ownership of the transferred server-end [`Channel`], leaving
    /// [`Channel::invalid()`] in `self` so subsequent drops are a no-op.
    #[curry::verified]
    pub fn take_object(&mut self) -> Channel {
        core::mem::replace(&mut *self.object, Channel::invalid())
    }

    /// Consume `self` and return the transferred server-end [`Channel`].
    #[curry::verified]
    pub fn into_object(mut self) -> Channel {
        let ch = core::mem::replace(&mut *self.object, Channel::invalid());
        core::mem::forget(self);
        ch
    }
}

/// Compact register-sized outcome of [`read_open_into`], paired with an
/// caller-owned `&mut VfsOpen<'a>` out-parameter so cross-crate callers never
/// copy the opaque [`VfsOpen`] aggregate by value.
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ReadOpenStatus {
    /// Validated `Directory.Open` request written into `out`.
    Opened,
    /// Retryable or ignored event; `out` was reset to [`VfsOpen::empty()`].
    Retry,
    /// Fatal channel read error; `out` was reset to [`VfsOpen::empty()`].
    Closed(Status),
}

const _: () = assert!(core::mem::size_of::<ReadOpenStatus>() <= 8);

/// Outcome of reading and decoding one `fuchsia.io/Directory.Open` message via
/// [`read_open`].
#[curry::opaque]
#[repr(C)]
pub enum ReadOpen<'a> {
    /// Validated `Directory.Open` request with a non-self-aliasing,
    /// rights-checked server-end [`Channel`].
    Opened(VfsOpen<'a>),
    /// Retryable or ignored event (`Status::SHOULD_WAIT`,
    /// `Status::BUFFER_TOO_SMALL`, wrong handle count, forged self-alias
    /// handle, or malformed/rejected request): caller should rearm `dir`.
    Retry,
    /// Fatal channel read error (e.g., `Status::BAD_HANDLE` or
    /// `Status::PEER_CLOSED`).
    Closed(Status),
}

/// Validate and decode a `fuchsia.io/Directory.Open` request through the
/// generated `fuchsia.io` bindings, taking ownership of the transferred
/// [`Channel`] handle on success. On `None`, `handles[0]` may already have been
/// moved out and closed (so no handle leaks, though callers must not assume it
/// remains populated).
#[curry::verified]
pub fn decode_open<'a>(
    msg: &'a [u8],
    handles: &mut [HandleInfo],
    required_rights: Rights,
) -> Option<VfsOpen<'a>> {
    let [info] = &*handles else {
        return None;
    };
    let obj_type = info.object_type();
    let obj_rights = info.rights();
    if !check_channel_rights(obj_type, obj_rights, required_rights) {
        return None;
    }
    let msg_base = msg.as_ptr() as usize;
    let (path_start, path_len, flags, object) = match decode_directory_open_request(msg, handles) {
        Some((path, flags, _options, object)) => {
            let path = path.as_bytes();
            if flags.contains(Flags::FLAG_SEND_REPRESENTATION)
                || !is_valid_canonical_path(path)
                || object.is_invalid()
            {
                return None;
            }
            let start = (path.as_ptr() as usize).checked_sub(msg_base)?;
            (start, path.len(), flags, object)
        }
        None => return None,
    };
    let path = msg.get(path_start..path_start.checked_add(path_len)?)?;
    Some(VfsOpen { path, flags, object: ManuallyDrop::new(object), rights: obj_rights })
}

#[curry::verified]
fn finish_read_open_into<'a>(
    msg: &'a [u8],
    handle: &mut HandleInfo,
    dir_raw: ZxHandle,
    required_rights: Rights,
    out: &mut VfsOpen<'a>,
) -> ReadOpenStatus {
    match decode_open(msg, core::slice::from_mut(handle), required_rights) {
        Some(open) if open.object_raw_handle() == dir_raw => {
            core::mem::forget(open.into_object());
            ReadOpenStatus::Retry
        }
        Some(open) => {
            *out = open;
            ReadOpenStatus::Opened
        }
        None => ReadOpenStatus::Retry,
    }
}

/// Out-parameter counterpart to [`read_open`] returning a compact
/// [`ReadOpenStatus`] while writing any validated request directly into `out`.
///
/// Resets `out` to [`VfsOpen::empty()`] on entry so `out` never retains a stale
/// handle or path on [`ReadOpenStatus::Retry`] or [`ReadOpenStatus::Closed`].
/// Non-`Open` / two-way messages (`txid != 0` or ordinal != `Directory.Open`)
/// return [`ReadOpenStatus::Closed`]`(Status::NOT_SUPPORTED)` so callers close
/// the directory channel instead of silently dropping two-way RPCs and hanging
/// clients.
#[curry::verified]
pub fn read_open_into<'a>(
    dir: &Channel,
    msg_buf: &'a mut [u8],
    required_rights: Rights,
    out: &mut VfsOpen<'a>,
) -> ReadOpenStatus {
    out.init_empty();
    if dir.is_invalid() {
        return ReadOpenStatus::Closed(Status::BAD_HANDLE);
    }
    if ((msg_buf.as_ptr() as usize) & 7) != 0 {
        return ReadOpenStatus::Closed(Status::INVALID_ARGS);
    }
    let dir_raw = dir.raw_handle();
    let mut handle = HandleInfo::invalid();
    let (nbytes, nhandles) =
        match dir.read_etc_may_discard(msg_buf, core::slice::from_mut(&mut handle)) {
            Ok(counts) => counts,
            Err(Status::SHOULD_WAIT) => return ReadOpenStatus::Retry,
            Err(st) => return ReadOpenStatus::Closed(st),
        };
    if handle.raw_handle() == dir_raw {
        core::mem::forget(handle.take_handle());
        return ReadOpenStatus::Retry;
    }
    let Some(msg) = msg_buf.get(..nbytes) else {
        return ReadOpenStatus::Closed(Status::INVALID_ARGS);
    };
    if read_u32_le(msg, 0) != Some(0) || read_u64_le(msg, 8) != Some(DIRECTORY_OPEN_ORDINAL) {
        return ReadOpenStatus::Closed(Status::NOT_SUPPORTED);
    }
    if nhandles != 1 || handle.is_invalid() {
        return ReadOpenStatus::Closed(Status::INVALID_ARGS);
    }
    finish_read_open_into(msg, &mut handle, dir_raw, required_rights, out)
}

/// Read one message from `dir` via [`Channel::read_etc_may_discard`] into
/// 8-byte-aligned `msg_buf`, guard against forged self-alias handles echoing
/// `dir.raw_handle()`, and decode `fuchsia.io/Directory.Open` via
/// [`decode_open`] enforcing `required_rights`.
///
/// Immediately returns [`ReadOpen::Closed`]`(Status::BAD_HANDLE)` when `dir` is
/// invalid or [`ReadOpen::Closed`]`(Status::INVALID_ARGS)` when `msg_buf` is
/// not 8-byte aligned without issuing a syscall. Treats `Status::SHOULD_WAIT`
/// and rejected `Directory.Open` requests (invalid path, insufficient rights,
/// wrong object type, or `FLAG_SEND_REPRESENTATION`) as [`ReadOpen::Retry`],
/// forgets any handle whose raw value equals `dir.raw_handle()` so `dir` is
/// never closed, and returns [`ReadOpen::Closed`] for unsupported non-`Open` /
/// two-way messages (`Status::NOT_SUPPORTED`), malformed `Open` handle counts
/// (`Status::INVALID_ARGS`), oversized messages (`Status::BUFFER_TOO_SMALL`),
/// and channel errors (dropping all rejected handles via RAII).
#[curry::verified]
pub fn read_open<'a>(
    dir: &Channel,
    msg_buf: &'a mut [u8],
    required_rights: Rights,
) -> ReadOpen<'a> {
    let mut out = VfsOpen::empty();
    match read_open_into(dir, msg_buf, required_rights, &mut out) {
        ReadOpenStatus::Opened => ReadOpen::Opened(out),
        ReadOpenStatus::Retry => ReadOpen::Retry,
        ReadOpenStatus::Closed(st) => ReadOpen::Closed(st),
    }
}
