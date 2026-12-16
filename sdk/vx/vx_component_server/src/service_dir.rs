// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Outgoing `"svc/<protocol>"` directory routing and `fuchsia.io/Directory`
//! [`PacketReceiverFn`] dispatch over [`vx_async`] and [`vx_vfs`].

use fidl_fuchsia_io::MAX_PATH_LENGTH;
use vx_async::{
    CHANNEL_WAIT_SIGNALS, PacketAction, PacketReceiverFn, ReceiverSlot, has_raw_handle,
    register_slot,
};
use vx_core::slice::starts_with;
use vx_fidl_wire::FIDL_HEADER_SIZE;
use vx_vfs::{ReadOpenStatus, VfsOpen, is_valid_canonical_path, read_open_into};
use vx_zx::{Channel, Handle, HandleRef, Port, Rights, Signals, Status, Unowned};

/// Subdirectory prefix for published FIDL protocols in an outgoing directory.
const SERVICE_PREFIX: &[u8] = b"svc/";

/// Default minimum Zircon channel rights required on accepted FIDL service channels.
pub const DEFAULT_SERVICE_RIGHTS: Rights = Rights::READ.union(Rights::WRITE).union(Rights::WAIT);

/// Validate that `path` is a strict canonical relative path matching
/// `"svc/" ++ proto`.
#[curry::verified]
pub fn match_service_path(path: &[u8], proto: &[u8]) -> bool {
    let path_len = path.len();
    let proto_len = proto.len();
    if path_len <= SERVICE_PREFIX.len()
        || path_len > MAX_PATH_LENGTH as usize
        || path_len - SERVICE_PREFIX.len() != proto_len
    {
        return false;
    }
    if !is_valid_canonical_path(path) {
        return false;
    }
    let Some(rest) = path.strip_prefix(SERVICE_PREFIX) else {
        return false;
    };
    starts_with(rest, proto)
}

/// Descriptor for one published FIDL service in a served directory.
#[curry::opaque]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ServiceEntry {
    proto: &'static str,
    receiver: PacketReceiverFn,
    ctx: *mut u8,
    required_rights: Rights,
}

const _: () = assert!(core::mem::size_of::<ServiceEntry>() == 40);
const _: () = assert!(core::mem::align_of::<ServiceEntry>() == 8);
const _: () = assert!(core::mem::offset_of!(ServiceEntry, proto) == 0);
const _: () = assert!(core::mem::offset_of!(ServiceEntry, receiver) == 16);
const _: () = assert!(core::mem::offset_of!(ServiceEntry, ctx) == 24);
const _: () = assert!(core::mem::offset_of!(ServiceEntry, required_rights) == 32);

impl ServiceEntry {
    /// Construct a [`ServiceEntry`] from a static protocol name (without
    /// `"svc/"`), required Zircon channel rights, packet receiver callback, and
    /// opaque callback context pointer.
    #[curry::verified]
    pub const fn new(
        proto: &'static str,
        required_rights: Rights,
        receiver: PacketReceiverFn,
        ctx: *mut u8,
    ) -> Self {
        Self { proto, required_rights, receiver, ctx }
    }

    /// Initialize `out` in place from a static protocol name, required rights,
    /// packet receiver callback, and opaque callback context pointer.
    #[curry::verified]
    pub fn init_into(
        proto: &'static str,
        required_rights: Rights,
        receiver: PacketReceiverFn,
        ctx: *mut u8,
        out: &mut Self,
    ) {
        *out = Self { proto, required_rights, receiver, ctx };
    }

    /// Return the static FIDL protocol name (without the `"svc/"` prefix).
    #[curry::verified]
    pub const fn proto(&self) -> &'static str {
        self.proto
    }

    /// Return the packet receiver callback registered for accepted channels.
    #[curry::verified]
    pub const fn receiver(&self) -> PacketReceiverFn {
        self.receiver
    }

    /// Return the opaque callback context pointer passed to [`Self::receiver`].
    #[curry::verified]
    pub const fn ctx(&self) -> *mut u8 {
        self.ctx
    }

    /// Update the opaque callback context pointer passed to [`Self::receiver`].
    #[curry::verified]
    pub fn set_ctx(&mut self, ctx: *mut u8) {
        self.ctx = ctx;
    }

    /// Return the minimum Zircon channel rights required to open this service.
    #[curry::verified]
    pub const fn required_rights(&self) -> Rights {
        self.required_rights
    }
}

/// Context passed to [`DirectoryCtx::on_directory`].
#[curry::opaque]
#[repr(C)]
pub struct DirectoryCtx<'a> {
    entries: &'a [ServiceEntry],
    msg_buf: &'a mut [u8],
}

const _: () = assert!(core::mem::size_of::<DirectoryCtx<'_>>() == 32);
const _: () = assert!(core::mem::align_of::<DirectoryCtx<'_>>() == 8);
const _: () = assert!(core::mem::offset_of!(DirectoryCtx<'_>, entries) == 0);
const _: () = assert!(core::mem::offset_of!(DirectoryCtx<'_>, msg_buf) == 16);

/// Validate that `chan`'s `rights` satisfy `entry.required_rights` and register
/// it into `slots` armed on `port` for [`CHANNEL_WAIT_SIGNALS`].
#[curry::verified]
pub fn accept_channel(
    port: &Port,
    slots: &mut [ReceiverSlot],
    chan: Channel,
    rights: Rights,
    entry: &ServiceEntry,
) -> Result<usize, Status> {
    if !rights.contains(entry.required_rights) {
        return Err(Status::ACCESS_DENIED);
    }
    let handle = Handle::try_from(chan.into_handle())?;
    register_slot(port, slots, handle, CHANNEL_WAIT_SIGNALS, entry.receiver, entry.ctx)
}

/// Check whether any slot in `slots` already holds `chan`'s raw handle, and if
/// not, install `chan` into `slots` using `entries[idx]`.
#[curry::verified]
pub fn install_opened_channel(
    port: &Port,
    slots: &mut [ReceiverSlot],
    entries: &[ServiceEntry],
    chan: Channel,
    rights: Rights,
    idx: usize,
) {
    let raw = chan.raw_handle();
    if raw == port.raw_handle() || has_raw_handle(slots, raw) {
        core::mem::forget(chan);
        return;
    }
    let Some(entry) = entries.get(idx) else {
        return;
    };
    let _ = accept_channel(port, slots, chan, rights, entry);
}

#[curry::verified]
fn lookup_service_in(entries: &[ServiceEntry], path: &[u8]) -> Option<usize> {
    for (i, e) in entries.iter().enumerate() {
        if match_service_path(path, e.proto.as_bytes()) {
            return Some(i);
        }
    }
    None
}

impl<'a> DirectoryCtx<'a> {
    /// Construct a [`DirectoryCtx`] borrowing `entries` and scratch `msg_buf`.
    #[curry::verified]
    pub const fn new(entries: &'a [ServiceEntry], msg_buf: &'a mut [u8]) -> Self {
        Self { entries, msg_buf }
    }

    /// Construct an empty [`DirectoryCtx`] holding empty `entries` and `msg_buf`.
    #[curry::verified]
    pub const fn empty() -> Self {
        Self { entries: &[], msg_buf: &mut [] }
    }

    /// Initialize `out` in place from `entries` and `msg_buf`.
    #[curry::verified]
    pub fn init_into(entries: &'a [ServiceEntry], msg_buf: &'a mut [u8], out: &mut Self) {
        *out = Self { entries, msg_buf };
    }

    /// Return the registered service table slice.
    #[curry::verified]
    pub const fn entries(&self) -> &'a [ServiceEntry] {
        self.entries
    }

    /// Return the number of registered [`ServiceEntry`] descriptors.
    #[curry::verified]
    pub const fn entries_len(&self) -> usize {
        self.entries.len()
    }

    /// Return the scratch message buffer slice.
    #[curry::verified]
    pub const fn msg_buf(&self) -> &[u8] {
        self.msg_buf
    }

    /// Return a mutable borrow of the scratch message buffer slice.
    #[curry::verified]
    pub const fn msg_buf_mut(&mut self) -> &mut [u8] {
        self.msg_buf
    }

    /// Return the byte capacity of the scratch message buffer.
    #[curry::verified]
    pub const fn msg_buf_len(&self) -> usize {
        self.msg_buf.len()
    }

    /// Return `self` as an opaque `*mut u8` context pointer for
    /// [`DirectoryCtx::on_directory`].
    #[curry::verified]
    pub fn as_ctx_ptr(&mut self) -> *mut u8 {
        self as *mut Self as *mut u8
    }

    /// Scan `self.entries` using [`match_service_path`] and return `Some(idx)`
    /// for the first matching [`ServiceEntry`].
    #[curry::verified]
    pub fn lookup_service(&self, path: &[u8]) -> Option<usize> {
        lookup_service_in(self.entries, path)
    }

    /// [`PacketReceiverFn`] serving a `fuchsia.io/Directory` channel via
    /// [`vx_vfs::read_open`], routing `"svc/<protocol>"` paths into `slots`.
    ///
    /// # Safety
    ///
    /// If non-null, `ctx` must point to a valid, properly aligned, uniquely
    /// borrowed [`DirectoryCtx`] for the duration of this call.
    #[curry::verified]
    pub unsafe fn on_directory(
        port: &Port,
        slots: &mut [ReceiverSlot],
        _slot_idx: usize,
        h_dir: HandleRef<'_>,
        observed: Signals,
        ctx: *mut u8,
    ) -> PacketAction {
        if !observed.contains(Signals::CHANNEL_READABLE) || ctx.is_null() {
            return PacketAction::Close;
        }
        // SAFETY: `ctx` points to a valid `DirectoryCtx` for the duration of the event loop.
        let dir_ctx = unsafe { &mut *(ctx as *mut DirectoryCtx<'_>) };
        if dir_ctx.msg_buf.len() < FIDL_HEADER_SIZE
            || ((dir_ctx.msg_buf.as_ptr() as usize) & 7) != 0
        {
            return PacketAction::Close;
        }

        // SAFETY: `h_dir` is a borrowed live channel handle valid for this callback.
        let dir_chan: Unowned<'_, Channel> =
            unsafe { Unowned::from_raw_handle(h_dir.raw_handle()) };
        let mut req = VfsOpen::empty();
        match read_open_into(&dir_chan, dir_ctx.msg_buf, Rights::NONE, &mut req) {
            ReadOpenStatus::Opened => {
                if let Some(idx) = lookup_service_in(dir_ctx.entries, req.path()) {
                    let rights = req.rights();
                    let obj = req.take_object();
                    install_opened_channel(port, slots, dir_ctx.entries, obj, rights, idx);
                }
                PacketAction::Rearm
            }
            ReadOpenStatus::Retry => PacketAction::Rearm,
            ReadOpenStatus::Closed(_) => PacketAction::Close,
        }
    }
}
