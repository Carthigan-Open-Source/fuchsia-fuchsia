// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Non-generic verified `ServiceFs` registration, state-binding, child-slot,
//! and directory-serving primitives plus slice-backed [`ServiceFsCore`].

use core::mem::MaybeUninit;

use vx_async::{CHANNEL_WAIT_SIGNALS, PacketReceiverFn, ReceiverSlot, clear_slots};
use vx_fidl::zero_init_bytes;
use vx_zx::{Handle, Port, Rights, Status};

use crate::outgoing::{OutgoingDir, take_outgoing_dir};
use crate::service_dir::{DirectoryCtx, ServiceEntry};

/// Bitmask type tracking which registered service entries use shared state.
type StateMask = u64;

/// Maximum service entry index count supported by [`ServiceFsCore`] /
/// [`crate::ServiceFs`] stateful-entry tracking (one bit per entry in
/// [`StateMask`]).
pub const MAX_STATEFUL_SERVICES: usize = StateMask::BITS as usize;

/// Bind `entry.ctx = state_ptr` for every entry index `i < num_entries`
/// whose bit is set in `state_mask`.
#[curry::verified]
pub(crate) fn bind_state_entries_masked(
    entries: &mut [ServiceEntry],
    num_entries: usize,
    state_mask: StateMask,
    state_ptr: *mut u8,
) {
    let mut i: usize = 0;
    while i < num_entries {
        if i < MAX_STATEFUL_SERVICES
            && ((state_mask >> i) & 1) != 0
            && let Some(entry) = entries.get_mut(i)
        {
            entry.set_ctx(state_ptr);
        }
        i += 1;
    }
}

/// Internal `#[repr(C)]` registration metadata shared by [`crate::ServiceFs`]
/// and [`ServiceFsCore`].
#[repr(C)]
pub(crate) struct ServiceFsMeta {
    pub(crate) num_entries: usize,
    pub(crate) state_mask: StateMask,
}

const _: () = assert!(core::mem::size_of::<ServiceFsMeta>() == 16);
const _: () = assert!(core::mem::align_of::<ServiceFsMeta>() == 8);
const _: () = assert!(core::mem::offset_of!(ServiceFsMeta, num_entries) == 0);
const _: () = assert!(core::mem::offset_of!(ServiceFsMeta, state_mask) == 8);

impl ServiceFsMeta {
    pub(crate) const EMPTY: Self = Self { num_entries: 0, state_mask: 0 };

    #[inline(always)]
    fn next_slot(&self, uses_state: bool) -> Result<usize, Status> {
        let idx = self.num_entries;
        if uses_state && idx >= MAX_STATEFUL_SERVICES { Err(Status::NO_RESOURCES) } else { Ok(idx) }
    }

    #[inline(always)]
    fn commit_slot(&mut self, idx: usize, uses_state: bool) {
        if uses_state {
            self.state_mask |= (1 as StateMask) << idx;
        }
        self.num_entries = idx + 1;
    }
}

/// Append `entry` into uninitialized `entries[meta.num_entries]`, recording
/// `uses_state` in `meta.state_mask` and incrementing `meta.num_entries`.
///
/// Returns `Err(Status::NO_RESOURCES)` if `entries` is full or if `uses_state`
/// is `true` and [`MAX_STATEFUL_SERVICES`] is exceeded.
#[curry::verified]
pub(crate) fn push_uninit_service_entry(
    meta: &mut ServiceFsMeta,
    entries: &mut [MaybeUninit<ServiceEntry>],
    entry: &ServiceEntry,
    uses_state: bool,
) -> Result<(), Status> {
    let idx = meta.next_slot(uses_state)?;
    let dst = entries.get_mut(idx).ok_or(Status::NO_RESOURCES)?;
    dst.write(*entry);
    meta.commit_slot(idx, uses_state);
    Ok(())
}

/// Construct and append a stateless or raw [`ServiceEntry`].
///
/// Returns `Err(Status::NO_RESOURCES)` if `entries` is full.
#[curry::verified]
pub(crate) fn push_uninit_service_raw(
    meta: &mut ServiceFsMeta,
    entries: &mut [MaybeUninit<ServiceEntry>],
    proto: &'static str,
    required_rights: Rights,
    receiver: PacketReceiverFn,
    ctx: *mut u8,
) -> Result<(), Status> {
    let entry = ServiceEntry::new(proto, required_rights, receiver, ctx);
    push_uninit_service_entry(meta, entries, &entry, false)
}

/// Construct and append a stateful [`ServiceEntry`] (whose `ctx` will be bound
/// to `&mut state` at serve time).
///
/// Returns `Err(Status::NO_RESOURCES)` if `entries` is full or
/// [`MAX_STATEFUL_SERVICES`] is exceeded.
#[curry::verified]
pub(crate) fn push_uninit_service_stateful(
    meta: &mut ServiceFsMeta,
    entries: &mut [MaybeUninit<ServiceEntry>],
    proto: &'static str,
    required_rights: Rights,
    receiver: PacketReceiverFn,
) -> Result<(), Status> {
    let entry = ServiceEntry::new(proto, required_rights, receiver, core::ptr::null_mut());
    push_uninit_service_entry(meta, entries, &entry, true)
}

/// Count active deferred child slots currently registered in `slots` for
/// `child_rx`.
#[curry::verified]
pub fn count_child_slots(slots: &[ReceiverSlot], child_rx: PacketReceiverFn) -> usize {
    let mut active_child_slots: usize = 0;
    let mut i: usize = 0;
    while let Some(slot) = slots.get(i) {
        if slot.is_active() && slot.receiver().is_some_and(|r| core::ptr::fn_addr_eq(r, child_rx)) {
            active_child_slots += 1;
        }
        i += 1;
    }
    active_child_slots
}

/// Register deferred child channel `h` into `slots` with `child_rx`,
/// discarding the registration `Result` cleanly (`register_slot` closes `h`
/// via RAII on error).
#[curry::verified]
pub fn register_child_slot(
    port: &Port,
    slots: &mut [ReceiverSlot],
    h: Handle,
    child_rx: PacketReceiverFn,
) {
    let _ = vx_async::register_slot(
        port,
        slots,
        h,
        CHANNEL_WAIT_SIGNALS,
        child_rx,
        core::ptr::null_mut(),
    );
}

/// Register deferred child channel `h` into `slots` with `child_rx` if fewer
/// than `max_child_slots` child channels are currently active; otherwise drop
/// `h` cleanly via RAII.
#[curry::verified]
pub fn register_child_slot_capped(
    slots: &mut [ReceiverSlot],
    port: &Port,
    h: Handle,
    child_rx: PacketReceiverFn,
    max_child_slots: usize,
) {
    if count_child_slots(slots, child_rx) >= max_child_slots {
        drop(h);
        return;
    }
    register_child_slot(port, slots, h, child_rx);
}

/// Bind stateful entries to `state_ptr` and zero-initialize `dir_buf`, returning
/// the initialized [`ServiceEntry`] prefix and directory scratch buffer.
///
/// # Safety
///
/// `entries[..meta.num_entries.min(entries.len())]` must have been initialized.
#[inline(always)]
pub(crate) unsafe fn prepare_service_fs_core<'a>(
    meta: &ServiceFsMeta,
    entries: &'a mut [MaybeUninit<ServiceEntry>],
    state_ptr: *mut u8,
    dir_buf: &'a mut [MaybeUninit<u8>],
) -> (&'a [ServiceEntry], &'a mut [u8]) {
    let active_len = meta.num_entries.min(entries.len());
    // SAFETY: Caller guarantees `entries[..active_len]` are initialized `ServiceEntry`s.
    let active = unsafe {
        core::slice::from_raw_parts_mut(entries.as_mut_ptr().cast::<ServiceEntry>(), active_len)
    };
    bind_state_entries_masked(active, active_len, meta.state_mask, state_ptr);
    (active, zero_init_bytes(dir_buf))
}

/// Non-generic verified serve path backing [`crate::ServiceFs::serve`].
///
/// # Safety
///
/// `entries[..meta.num_entries.min(entries.len())]` must have been initialized.
#[curry::verified]
pub(crate) unsafe fn serve_service_fs_core(
    meta: &ServiceFsMeta,
    entries: &mut [MaybeUninit<ServiceEntry>],
    state_ptr: *mut u8,
    slots: &mut [ReceiverSlot],
    dir_buf: &mut [MaybeUninit<u8>],
    dir: OutgoingDir,
) -> Result<(), Status> {
    // SAFETY: Caller guarantees `entries[..active_len]` are initialized.
    let (active, buf) = unsafe { prepare_service_fs_core(meta, entries, state_ptr, dir_buf) };
    dir.serve(active, slots, buf)
}

/// Non-generic verified serve path backing
/// [`crate::ServiceFs::take_and_serve_directory`].
///
/// # Safety
///
/// `entries[..meta.num_entries.min(entries.len())]` must be initialized.
#[curry::verified]
pub(crate) unsafe fn take_and_serve_service_fs_core(
    meta: &ServiceFsMeta,
    entries: &mut [MaybeUninit<ServiceEntry>],
    state_ptr: *mut u8,
    slots: &mut [ReceiverSlot],
    dir_buf: &mut [MaybeUninit<u8>],
) -> Result<(), Status> {
    let dir = take_outgoing_dir()?;
    // SAFETY: Caller upholds the initialized-prefix precondition on `entries`.
    unsafe { serve_service_fs_core(meta, entries, state_ptr, slots, dir_buf, dir) }
}

/// Non-generic verified core of [`crate::ServiceFs`] (`64` bytes, `8`-byte aligned).
#[curry::opaque(drop = Self::clear_state)]
#[repr(C)]
pub struct ServiceFsCore<'a> {
    entries: &'a mut [ServiceEntry],
    slots: &'a mut [ReceiverSlot],
    dir_buf: &'a mut [u8],
    meta: ServiceFsMeta,
}

const _: () = assert!(core::mem::size_of::<ServiceFsCore<'_>>() == 64);
const _: () = assert!(core::mem::align_of::<ServiceFsCore<'_>>() == 8);
const _: () = assert!(core::mem::offset_of!(ServiceFsCore<'_>, entries) == 0);
const _: () = assert!(core::mem::offset_of!(ServiceFsCore<'_>, slots) == 16);
const _: () = assert!(core::mem::offset_of!(ServiceFsCore<'_>, dir_buf) == 32);
const _: () = assert!(core::mem::offset_of!(ServiceFsCore<'_>, meta) == 48);

impl<'a> ServiceFsCore<'a> {
    #[inline(always)]
    fn clear_state(&mut self) {
        clear_slots(self.slots);
        self.entries = &mut [];
        self.slots = &mut [];
        self.dir_buf = &mut [];
        self.meta = ServiceFsMeta::EMPTY;
    }

    /// Initialize an uninitialized `out` slot to the empty inactive [`ServiceFsCore`].
    #[curry::verified]
    pub fn init_empty_uninit(out: &mut MaybeUninit<Self>) {
        out.write(Self::empty());
    }

    /// Construct an empty inactive [`ServiceFsCore`].
    #[curry::verified]
    pub const fn empty() -> Self {
        Self { entries: &mut [], slots: &mut [], dir_buf: &mut [], meta: ServiceFsMeta::EMPTY }
    }

    /// Reset an initialized [`ServiceFsCore`] to the empty inactive state in
    /// place, closing any active handles in `slots` first.
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self = Self::empty();
    }

    /// Initialize an uninitialized `out` slot from caller-owned `entries`,
    /// `slots`, and `dir_buf` slices.
    #[curry::verified]
    pub fn init_into(
        entries: &'a mut [ServiceEntry],
        slots: &'a mut [ReceiverSlot],
        dir_buf: &'a mut [u8],
        out: &mut MaybeUninit<Self>,
    ) {
        out.write(Self::new(entries, slots, dir_buf));
    }

    /// Rebind an initialized [`ServiceFsCore`] to new caller-owned slices,
    /// closing any previously active handles in `self.slots` first.
    #[curry::verified]
    pub fn reset_into(
        &mut self,
        entries: &'a mut [ServiceEntry],
        slots: &'a mut [ReceiverSlot],
        dir_buf: &'a mut [u8],
    ) {
        *self = Self::new(entries, slots, dir_buf);
    }

    /// Construct a [`ServiceFsCore`] borrowing `entries`, `slots`, and `dir_buf`.
    #[curry::verified]
    pub const fn new(
        entries: &'a mut [ServiceEntry],
        slots: &'a mut [ReceiverSlot],
        dir_buf: &'a mut [u8],
    ) -> Self {
        Self { entries, slots, dir_buf, meta: ServiceFsMeta::EMPTY }
    }

    /// Number of registered services.
    #[curry::verified]
    pub const fn len(&self) -> usize {
        self.meta.num_entries
    }

    /// Whether zero services have been registered.
    #[curry::verified]
    pub const fn is_empty(&self) -> bool {
        self.meta.num_entries == 0
    }

    /// Total capacity of the borrowed `entries` slice.
    #[curry::verified]
    pub const fn capacity(&self) -> usize {
        self.entries.len()
    }

    /// Register `entry` into the next free slot in `self.entries`.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `self.entries` is full or if
    /// `uses_state` is `true` and [`MAX_STATEFUL_SERVICES`] is exceeded.
    ///
    /// # Safety
    ///
    /// If `uses_state` is `false`, `entry.ctx` must satisfy `entry.receiver`'s
    /// preconditions when dispatched. If `uses_state` is `true`, `entry.receiver`
    /// must accept the `state_ptr` later passed to [`Self::bind_state`] / [`Self::serve*`].
    #[curry::verified]
    pub unsafe fn add_entry(
        &mut self,
        entry: &ServiceEntry,
        uses_state: bool,
    ) -> Result<(), Status> {
        let idx = self.meta.next_slot(uses_state)?;
        let dst = self.entries.get_mut(idx).ok_or(Status::NO_RESOURCES)?;
        *dst = *entry;
        self.meta.commit_slot(idx, uses_state);
        Ok(())
    }

    /// Register a low-level [`PacketReceiverFn`] service under `"svc/<proto>"`.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `self.entries` is full.
    ///
    /// # Safety
    ///
    /// `ctx` must satisfy `receiver`'s pointer, alignment, and aliasing
    /// preconditions whenever dispatched.
    #[curry::verified]
    pub unsafe fn add_raw_service(
        &mut self,
        proto: &'static str,
        required_rights: Rights,
        receiver: PacketReceiverFn,
        ctx: *mut u8,
    ) -> Result<(), Status> {
        let entry = ServiceEntry::new(proto, required_rights, receiver, ctx);
        // SAFETY: Caller upholds the `ctx` precondition for `receiver`.
        unsafe { self.add_entry(&entry, false) }
    }

    /// Bind `entry.ctx = state_ptr` for every registered entry flagged as stateful.
    ///
    /// # Safety
    ///
    /// `state_ptr` must satisfy every stateful registered entry receiver's
    /// pointer, alignment, and aliasing preconditions while active.
    #[curry::verified]
    pub unsafe fn bind_state(&mut self, state_ptr: *mut u8) {
        bind_state_entries_masked(
            self.entries,
            self.meta.num_entries,
            self.meta.state_mask,
            state_ptr,
        );
    }

    /// Bind stateful entry contexts to `state_ptr` and serve `dir`.
    ///
    /// # Safety
    ///
    /// `state_ptr` must satisfy every stateful registered entry receiver's
    /// preconditions for the duration of this call.
    #[curry::verified]
    pub unsafe fn serve(&mut self, dir: OutgoingDir, state_ptr: *mut u8) -> Result<(), Status> {
        // SAFETY: Caller upholds `state_ptr` validity for the duration of serving.
        unsafe { self.bind_state(state_ptr) };
        let active = self.entries.get(..self.meta.num_entries).unwrap_or(&[]);
        dir.serve(active, self.slots, self.dir_buf)
    }

    /// Bind stateful entry contexts to `state_ptr` and return a [`DirectoryCtx`]
    /// borrowing `self`'s active entries and scratch buffer for registration on
    /// a caller-owned [`vx_async::Executor`] via [`OutgoingDir::register_on`].
    ///
    /// # Safety
    ///
    /// `state_ptr` must satisfy every stateful registered entry receiver's
    /// preconditions while any slot referencing the returned [`DirectoryCtx`]
    /// (or channels opened through it) remains active.
    #[inline(always)]
    pub unsafe fn bind_dir_ctx(&mut self, state_ptr: *mut u8) -> DirectoryCtx<'_> {
        // SAFETY: Caller upholds `state_ptr` validity while the context is used.
        unsafe { self.bind_state(state_ptr) };
        let active = self.entries.get(..self.meta.num_entries).unwrap_or(&[]);
        DirectoryCtx::new(active, self.dir_buf)
    }

    /// Take the `PA_DIRECTORY_REQUEST` startup handle and serve it via [`Self::serve`].
    ///
    /// # Safety
    ///
    /// `state_ptr` must satisfy every stateful registered entry receiver's
    /// preconditions for the duration of this call.
    #[curry::verified]
    pub unsafe fn take_and_serve_directory(&mut self, state_ptr: *mut u8) -> Result<(), Status> {
        let dir = take_outgoing_dir()?;
        // SAFETY: Caller upholds `state_ptr` validity for the duration of serving.
        unsafe { self.serve(dir, state_ptr) }
    }
}
