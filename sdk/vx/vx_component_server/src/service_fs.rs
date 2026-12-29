// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Thin generic fixed-capacity [`ServiceFs`] storage wrapper mirroring
//! Fuchsia's `fuchsia_component::server::ServiceFs`.

use core::marker::PhantomData;
use core::mem::{ManuallyDrop, MaybeUninit};

use vx_async::{CHANNEL_WAIT_SIGNALS, Executor, PacketReceiverFn, ReceiverSlot, clear_slots};
use vx_core::{assert_zst, instantiate_zst};
use vx_fidl::{AlignedBuf, FidlProtocol};
use vx_fidl_wire::FIDL_HEADER_SIZE;
use vx_zx::{Channel, Handle, Rights, Status};

use crate::outgoing::{DEFAULT_DIR_MSG_BUF_CAP, OutgoingDir};
use crate::service_dir::{DEFAULT_SERVICE_RIGHTS, DirectoryCtx, ServiceEntry};
use crate::service_fs_core::{
    ServiceFsMeta, prepare_service_fs_core, push_uninit_service_entry, push_uninit_service_raw,
    push_uninit_service_stateful, serve_service_fs_core, take_and_serve_service_fs_core,
};
use crate::session::{PerConnectionSession, SessionPool};
use crate::trampolines::{
    local_service_receiver, local_service_receiver_bounded,
    local_service_receiver_bounded_stateless, local_service_receiver_extra_channel,
    local_service_receiver_extra_channel_with, local_service_receiver_per_connection,
    local_service_receiver_per_connection_bounded, local_service_receiver_spawning_channel,
    local_service_receiver_spawning_channel_with, local_service_receiver_stateless,
};

#[inline(always)]
const fn assert_valid_msg_buf_cap<const MSG_BUF_CAP: usize>() {
    const {
        assert!(
            MSG_BUF_CAP >= FIDL_HEADER_SIZE && (MSG_BUF_CAP & 7) == 0,
            "MSG_BUF_CAP must be at least FIDL_HEADER_SIZE and 8-byte aligned"
        );
    }
}

/// Wrap a zero-sized stateless handler `F` into the stateful `FnMut(&mut (), ...)`
/// signature expected by `local_service_receiver_*_stateless`, without capturing `F`.
#[inline(always)]
fn stateless_adapter<P, F>(
    _handler: F,
) -> impl FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static
where
    P: FidlProtocol,
    F: Fn(P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
{
    assert_zst::<F>();
    move |_state: &mut (), req: P::Request<'_>, control: P::ControlHandle<'_>| {
        // SAFETY: `_handler: F` witnesses that `F` is inhabited, and `assert_zst` verified it is a ZST.
        let f: F = unsafe { instantiate_zst::<F>() };
        f(req, control)
    }
}

/// Scoped registration handle passed to the `setup` callback of
/// [`ServiceFs::serve_with`], allowing safe registration of any number of
/// pre-opened server [`Channel`]s sharing `&mut S` (or borrowing external
/// `&'env T` values that outlive `serve_with`) on the same [`Executor`].
#[curry::opaque]
#[repr(C)]
pub struct ServiceReactor<'a, 'b, 'env, S> {
    exec: &'a mut Executor<'b>,
    state_ptr: *mut u8,
    _state: PhantomData<&'a mut S>,
    _env: PhantomData<&'env ()>,
}

impl<'env, S> ServiceReactor<'_, '_, 'env, S> {
    /// Borrow the shared `ServiceFs` state while registering extra channels
    /// before the reactor loop begins (for example, taking an owned
    /// `fuchsia.inspect/Tree` channel from a `HealthPublisher` stored in `S`).
    #[inline(always)]
    pub fn state_mut(&mut self) -> &mut S {
        // SAFETY: `ServiceFs::serve_with` created `self` from `&mut self.state`
        // and `exec` has not started polling yet, so `&mut self` grants unique
        // access to `S` without aliasing any receiver callback.
        unsafe { &mut *self.state_ptr.cast::<S>() }
    }

    /// Register a pre-opened server [`Channel`] handled by stateless closure
    /// `_handler` with shared access to `&mut S`.
    ///
    /// Returning `Ok(_)` (either `true` or `false`) re-arms `chan` (so helpers
    /// like `serve_tree_once` fit directly); returning `Err(_)` closes `chan`.
    #[inline(always)]
    pub fn add_channel<F>(&mut self, chan: Channel, _handler: F) -> Result<(), Status>
    where
        F: FnMut(&mut S, &Channel) -> Result<bool, Status> + Copy + 'static,
    {
        assert_zst::<F>();
        let h = Handle::try_from(chan.into_handle())?;
        let _ = self.exec.register(
            h,
            CHANNEL_WAIT_SIGNALS,
            local_service_receiver_extra_channel::<S, F>,
            self.state_ptr,
        )?;
        Ok(())
    }

    /// Register a pre-opened server [`Channel`] that may spawn up to
    /// `MAX_CHILD_SLOTS` deferred child channels handled by `_child_handler`.
    ///
    /// Returning `Ok(false)` from `_child_handler` re-arms the child channel;
    /// `Ok(true)` or `Err(_)` closes it.
    #[inline(always)]
    pub fn add_spawning_channel<const MAX_CHILD_SLOTS: usize, F, C>(
        &mut self,
        chan: Channel,
        _handler: F,
        _child_handler: C,
    ) -> Result<(), Status>
    where
        F: FnMut(&mut S, &Channel) -> Result<Option<Handle>, Status> + Copy + 'static,
        C: FnMut(&Channel) -> Result<bool, Status> + Copy + 'static,
    {
        assert_zst::<F>();
        assert_zst::<C>();
        let h = Handle::try_from(chan.into_handle())?;
        let _ = self.exec.register(
            h,
            CHANNEL_WAIT_SIGNALS,
            local_service_receiver_spawning_channel::<MAX_CHILD_SLOTS, S, F, C>,
            self.state_ptr,
        )?;
        Ok(())
    }

    /// Register a pre-opened server [`Channel`] handled by stateless closure
    /// `_handler` with shared read-only access to an external `ctx: &'env T`
    /// that outlives the enclosing [`ServiceFs::serve_with`] call (so `T` does
    /// not need to live inside `S`).
    ///
    /// Returning `Ok(_)` re-arms `chan`; returning `Err(_)` closes `chan`.
    #[inline(always)]
    pub fn add_channel_with<T, F>(
        &mut self,
        chan: Channel,
        ctx: &'env T,
        _handler: F,
    ) -> Result<(), Status>
    where
        F: FnMut(&T, &Channel) -> Result<bool, Status> + Copy + 'static,
    {
        assert_zst::<F>();
        let h = Handle::try_from(chan.into_handle())?;
        let _ = self.exec.register(
            h,
            CHANNEL_WAIT_SIGNALS,
            local_service_receiver_extra_channel_with::<T, F>,
            (ctx as *const T).cast_mut().cast::<u8>(),
        )?;
        Ok(())
    }

    /// Register a pre-opened server [`Channel`] borrowing an external
    /// `ctx: &'env T` (outliving [`ServiceFs::serve_with`]) that may spawn up
    /// to `MAX_CHILD_SLOTS` deferred child channels handled by `_child_handler`
    /// (for example, `HealthPublisher::serve_channel` paired with
    /// `serve_empty_tree_name_iterator_once`).
    ///
    /// Returning `Ok(false)` from `_child_handler` re-arms the child channel;
    /// `Ok(true)` or `Err(_)` closes it.
    #[inline(always)]
    pub fn add_spawning_channel_with<const MAX_CHILD_SLOTS: usize, T, F, C>(
        &mut self,
        chan: Channel,
        ctx: &'env T,
        _handler: F,
        _child_handler: C,
    ) -> Result<(), Status>
    where
        F: FnMut(&T, &Channel) -> Result<Option<Handle>, Status> + Copy + 'static,
        C: FnMut(&Channel) -> Result<bool, Status> + Copy + 'static,
    {
        assert_zst::<F>();
        assert_zst::<C>();
        let h = Handle::try_from(chan.into_handle())?;
        let _ = self.exec.register(
            h,
            CHANNEL_WAIT_SIGNALS,
            local_service_receiver_spawning_channel_with::<MAX_CHILD_SLOTS, T, F, C>,
            (ctx as *const T).cast_mut().cast::<u8>(),
        )?;
        Ok(())
    }
}

/// Unified declarative `#![no_std]` outgoing service directory mirroring
/// Fuchsia's `fuchsia_component::server::ServiceFs`.
#[curry::opaque]
#[repr(C)]
pub struct ServiceFs<
    const MAX_SERVICES: usize,
    const MAX_SLOTS: usize,
    S = (),
    const DIR_BUF_CAP: usize = DEFAULT_DIR_MSG_BUF_CAP,
> {
    state: S,
    entries: [MaybeUninit<ServiceEntry>; MAX_SERVICES],
    slots: ManuallyDrop<[ReceiverSlot; MAX_SLOTS]>,
    dir_buf: AlignedBuf<DIR_BUF_CAP>,
    meta: ServiceFsMeta,
}

impl<const MAX_SERVICES: usize, const MAX_SLOTS: usize, S, const DIR_BUF_CAP: usize> Drop
    for ServiceFs<MAX_SERVICES, MAX_SLOTS, S, DIR_BUF_CAP>
{
    #[inline(always)]
    fn drop(&mut self) {
        clear_slots(&mut *self.slots);
    }
}

impl<const MAX_SERVICES: usize, const MAX_SLOTS: usize, const DIR_BUF_CAP: usize>
    ServiceFs<MAX_SERVICES, MAX_SLOTS, (), DIR_BUF_CAP>
{
    /// Create an empty stateless outgoing service directory.
    #[inline(always)]
    pub const fn new() -> Self {
        Self::with_state(())
    }

    /// Publish FIDL protocol `P` under `"svc/<P::PROTOCOL_NAME>"` requiring
    /// [`DEFAULT_SERVICE_RIGHTS`].
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` is exceeded.
    #[inline(always)]
    pub fn add_fidl_service<P, F>(&mut self, marker: P, handler: F) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: Fn(P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
    {
        self.add_fidl_service_at(P::PROTOCOL_NAME, marker, handler)
    }

    /// Publish FIDL protocol `P` under `"svc/<path>"` requiring [`DEFAULT_SERVICE_RIGHTS`].
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_at<P, F>(
        &mut self,
        path: &'static str,
        _marker: P,
        handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: Fn(P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
    {
        self.register_stateless_adapter::<P, _>(path, stateless_adapter::<P, F>(handler))
    }

    /// Publish FIDL protocol `P` under `"svc/<P::PROTOCOL_NAME>"` with explicit `MSG_BUF_CAP`.
    ///
    /// If an incoming message exceeds `MSG_BUF_CAP`, closed protocols close the
    /// channel immediately, while ajar/open protocols attempt a cold drain up to
    /// `vx_fidl::server::UNKNOWN_DRAIN_BYTES` / `UNKNOWN_DRAIN_HANDLES` to handle
    /// RFC-0138 unknown flexible interactions before closing the channel.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_with_buf<const MSG_BUF_CAP: usize, P, F>(
        &mut self,
        marker: P,
        handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: Fn(P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
    {
        self.add_fidl_service_at_with_buf::<MSG_BUF_CAP, P, F>(P::PROTOCOL_NAME, marker, handler)
    }

    /// Publish FIDL protocol `P` under `"svc/<path>"` with explicit `MSG_BUF_CAP`.
    ///
    /// See [`Self::add_fidl_service_with_buf`] for oversized-message behavior.
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_at_with_buf<const MSG_BUF_CAP: usize, P, F>(
        &mut self,
        path: &'static str,
        _marker: P,
        handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: Fn(P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status> + Copy + 'static,
    {
        assert_valid_msg_buf_cap::<MSG_BUF_CAP>();
        self.register_stateless_bounded_adapter::<MSG_BUF_CAP, P, _>(
            path,
            stateless_adapter::<P, F>(handler),
        )
    }

    #[inline(always)]
    fn register_stateless_adapter<P, A>(
        &mut self,
        path: &'static str,
        _adapter: A,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        A: FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        self.push_raw(
            path,
            DEFAULT_SERVICE_RIGHTS,
            local_service_receiver_stateless::<P, A>,
            core::ptr::null_mut(),
        )
    }

    #[inline(always)]
    fn register_stateless_bounded_adapter<const MSG_BUF_CAP: usize, P, A>(
        &mut self,
        path: &'static str,
        _adapter: A,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        A: FnMut(&mut (), P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        self.push_raw(
            path,
            DEFAULT_SERVICE_RIGHTS,
            local_service_receiver_bounded_stateless::<P, A, MSG_BUF_CAP>,
            core::ptr::null_mut(),
        )
    }
}

impl<const MAX_SERVICES: usize, const MAX_SLOTS: usize, S, const DIR_BUF_CAP: usize>
    ServiceFs<MAX_SERVICES, MAX_SLOTS, S, DIR_BUF_CAP>
{
    /// Create an empty outgoing service directory owning `state`.
    ///
    /// Enforces at compile time that `DIR_BUF_CAP >= FIDL_HEADER_SIZE` and is
    /// 8-byte aligned.
    #[inline(always)]
    pub const fn with_state(state: S) -> Self {
        assert_valid_msg_buf_cap::<DIR_BUF_CAP>();
        Self {
            state,
            entries: [const { MaybeUninit::uninit() }; MAX_SERVICES],
            slots: ManuallyDrop::new([const { ReceiverSlot::EMPTY }; MAX_SLOTS]),
            dir_buf: AlignedBuf::uninit(),
            meta: ServiceFsMeta::EMPTY,
        }
    }

    /// Publish FIDL protocol `P` under `"svc/<P::PROTOCOL_NAME>"`, passing `&mut S`.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_with_state<P, F>(&mut self, marker: P, handler: F) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        self.add_fidl_service_at_with_state(P::PROTOCOL_NAME, marker, handler)
    }

    /// Publish FIDL protocol `P` under `"svc/<path>"`, passing `&mut S`.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_at_with_state<P, F>(
        &mut self,
        path: &'static str,
        _marker: P,
        _handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        assert_zst::<F>();
        self.push_stateful(path, local_service_receiver::<P, S, F>)
    }

    /// Publish FIDL protocol `P` under `"svc/<P::PROTOCOL_NAME>"` with `MSG_BUF_CAP` and `&mut S`.
    ///
    /// If an incoming message exceeds `MSG_BUF_CAP`, closed protocols close the
    /// channel immediately, while ajar/open protocols attempt a cold drain up to
    /// `vx_fidl::server::UNKNOWN_DRAIN_BYTES` / `UNKNOWN_DRAIN_HANDLES` to handle
    /// RFC-0138 unknown flexible interactions before closing the channel.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_with_state_and_buf<const MSG_BUF_CAP: usize, P, F>(
        &mut self,
        marker: P,
        handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        self.add_fidl_service_at_with_state_and_buf::<MSG_BUF_CAP, P, F>(
            P::PROTOCOL_NAME,
            marker,
            handler,
        )
    }

    /// Publish FIDL protocol `P` under `"svc/<path>"` with `MSG_BUF_CAP` and `&mut S`.
    ///
    /// See [`Self::add_fidl_service_with_state_and_buf`] for oversized-message behavior.
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_at_with_state_and_buf<const MSG_BUF_CAP: usize, P, F>(
        &mut self,
        path: &'static str,
        _marker: P,
        _handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        assert_zst::<F>();
        assert_valid_msg_buf_cap::<MSG_BUF_CAP>();
        self.push_stateful(path, local_service_receiver_bounded::<P, S, F, MSG_BUF_CAP>)
    }

    /// Borrow the owned server state.
    #[inline(always)]
    pub const fn state(&self) -> &S {
        &self.state
    }

    /// Mutably borrow the owned server state.
    #[inline(always)]
    pub fn state_mut(&mut self) -> &mut S {
        &mut self.state
    }

    /// Register a low-level [`PacketReceiverFn`] service under `"svc/<proto>"`.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` is exceeded.
    ///
    /// # Safety
    ///
    /// `ctx` must satisfy `receiver`'s pointer, alignment, and aliasing
    /// preconditions whenever `receiver` runs while this [`ServiceFs`] serves.
    #[inline(always)]
    pub unsafe fn add_raw_service(
        &mut self,
        proto: &'static str,
        required_rights: Rights,
        receiver: PacketReceiverFn,
        ctx: *mut u8,
    ) -> Result<(), Status> {
        self.push_raw(proto, required_rights, receiver, ctx)
    }

    /// Register a pre-built [`ServiceEntry`] descriptor.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` is exceeded.
    ///
    /// # Safety
    ///
    /// `entry.ctx` must satisfy `entry.receiver`'s pointer, alignment, and
    /// aliasing preconditions whenever `entry.receiver` runs while this
    /// [`ServiceFs`] serves.
    #[inline(always)]
    pub unsafe fn add_entry(&mut self, entry: ServiceEntry) -> Result<(), Status> {
        push_uninit_service_entry(&mut self.meta, &mut self.entries, &entry, false)
    }

    #[inline(always)]
    fn push_raw(
        &mut self,
        proto: &'static str,
        required_rights: Rights,
        receiver: PacketReceiverFn,
        ctx: *mut u8,
    ) -> Result<(), Status> {
        push_uninit_service_raw(
            &mut self.meta,
            &mut self.entries,
            proto,
            required_rights,
            receiver,
            ctx,
        )
    }

    #[inline(always)]
    fn push_stateful(
        &mut self,
        path: &'static str,
        receiver: PacketReceiverFn,
    ) -> Result<(), Status> {
        push_uninit_service_stateful(
            &mut self.meta,
            &mut self.entries,
            path,
            DEFAULT_SERVICE_RIGHTS,
            receiver,
        )
    }

    /// Number of registered services.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        self.meta.num_entries
    }

    /// Whether zero services have been registered.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.meta.num_entries == 0
    }

    /// Serve `dir` on a freshly created Zircon port until clean shutdown or port error.
    ///
    /// When `S` is a [`SessionPool`], early reactor exit (e.g., `PacketAction::Stop`
    /// or a port error) closes open channels without invoking
    /// [`PerConnectionSession::reset`]; callers reusing this [`ServiceFs`] must
    /// call `self.sessions_mut().reset_all()` before serving again.
    #[inline(always)]
    pub fn serve(&mut self, dir: OutgoingDir) -> Result<(), Status> {
        let state_ptr = (&mut self.state as *mut S).cast::<u8>();
        // SAFETY: `self.entries[..self.meta.num_entries]` were initialized via
        // `push_uninit_service_*`.
        unsafe {
            serve_service_fs_core(
                &self.meta,
                &mut self.entries,
                state_ptr,
                &mut *self.slots,
                self.dir_buf.as_uninit_bytes_mut(),
                dir,
            )
        }
    }

    /// Serve `dir` on a fresh [`Executor`], invoking `setup` with a
    /// [`ServiceReactor`] before entering the reactor loop so callers can
    /// register any number of additional pre-opened channels (such as a
    /// `fuchsia.inspect/Tree` published to `InspectSink`) sharing `&mut S` on
    /// the same single-threaded executor.
    ///
    /// If registering `dir` or `setup` returns an error, all already-registered
    /// channels and the port are closed cleanly before returning. When `S` is a
    /// [`SessionPool`], call `self.sessions_mut().reset_all()` before
    /// re-serving after an early exit (see [`Self::serve`]).
    #[inline(always)]
    pub fn serve_with<'env, R>(&mut self, dir: OutgoingDir, setup: R) -> Result<(), Status>
    where
        R: FnOnce(&mut ServiceReactor<'_, '_, 'env, S>) -> Result<(), Status>,
    {
        let state_ptr = (&mut self.state as *mut S).cast::<u8>();
        // SAFETY: `self.entries[..self.meta.num_entries]` were initialized via
        // `push_uninit_service_*`.
        let (active, buf) = unsafe {
            prepare_service_fs_core(
                &self.meta,
                &mut self.entries,
                state_ptr,
                self.dir_buf.as_uninit_bytes_mut(),
            )
        };
        // Declare `dir_ctx` before `exec` so `exec` drops and clears all slots
        // before `dir_ctx` goes out of scope on every return path.
        let mut dir_ctx = DirectoryCtx::new(active, buf);
        let mut exec = Executor::empty();
        Executor::new_into(&mut *self.slots, &mut exec)?;
        // SAFETY: `dir_ctx` outlives `exec` and is never moved or aliased while
        // `exec` runs.
        unsafe { dir.register_on(&mut exec, &mut dir_ctx)? };
        let mut reactor =
            ServiceReactor { exec: &mut exec, state_ptr, _state: PhantomData, _env: PhantomData };
        setup(&mut reactor)?;
        exec.run_singlethreaded_in_place()
    }

    /// Take the `PA_DIRECTORY_REQUEST` startup handle and serve it via [`Self::serve`].
    #[inline(always)]
    pub fn take_and_serve_directory(&mut self) -> Result<(), Status> {
        let state_ptr = (&mut self.state as *mut S).cast::<u8>();
        // SAFETY: `self.entries[..self.meta.num_entries]` were initialized via
        // `push_uninit_service_*`.
        unsafe {
            take_and_serve_service_fs_core(
                &self.meta,
                &mut self.entries,
                state_ptr,
                &mut *self.slots,
                self.dir_buf.as_uninit_bytes_mut(),
            )
        }
    }
}

impl<
    const MAX_SERVICES: usize,
    const MAX_SLOTS: usize,
    S: PerConnectionSession,
    const DIR_BUF_CAP: usize,
> ServiceFs<MAX_SERVICES, MAX_SLOTS, SessionPool<S, MAX_SLOTS>, DIR_BUF_CAP>
{
    /// Create an empty outgoing service directory owning a per-connection [`SessionPool`].
    ///
    /// Note: early reactor exit does not invoke [`PerConnectionSession::reset`]
    /// on still-open connections; call [`Self::sessions_mut`]`().reset_all()`
    /// before re-serving (dropping the [`ServiceFs`] calls `reset_all()` automatically).
    #[inline(always)]
    pub const fn with_sessions(pool: SessionPool<S, MAX_SLOTS>) -> Self {
        Self::with_state(pool)
    }

    /// Borrow the owned per-connection [`SessionPool`].
    #[inline(always)]
    pub const fn sessions(&self) -> &SessionPool<S, MAX_SLOTS> {
        &self.state
    }

    /// Mutably borrow the owned per-connection [`SessionPool`].
    #[inline(always)]
    pub fn sessions_mut(&mut self) -> &mut SessionPool<S, MAX_SLOTS> {
        &mut self.state
    }

    /// Publish FIDL protocol `P` under `"svc/<P::PROTOCOL_NAME>"` with per-connection `&mut S`.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_per_connection<P, F>(
        &mut self,
        marker: P,
        handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        self.add_fidl_service_per_connection_at(P::PROTOCOL_NAME, marker, handler)
    }

    /// Publish FIDL protocol `P` under `"svc/<path>"` with per-connection `&mut S`.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_per_connection_at<P, F>(
        &mut self,
        path: &'static str,
        _marker: P,
        _handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        assert_zst::<F>();
        self.push_stateful(path, local_service_receiver_per_connection::<P, S, F, MAX_SLOTS>)
    }

    /// Publish FIDL protocol `P` under `"svc/<P::PROTOCOL_NAME>"` with `MSG_BUF_CAP` and per-connection `&mut S`.
    ///
    /// If an incoming message exceeds `MSG_BUF_CAP`, closed protocols close the
    /// channel immediately, while ajar/open protocols attempt a cold drain up to
    /// `vx_fidl::server::UNKNOWN_DRAIN_BYTES` / `UNKNOWN_DRAIN_HANDLES` to handle
    /// RFC-0138 unknown flexible interactions before closing the channel.
    ///
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_per_connection_bounded<const MSG_BUF_CAP: usize, P, F>(
        &mut self,
        marker: P,
        handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        self.add_fidl_service_per_connection_at_bounded::<MSG_BUF_CAP, P, F>(
            P::PROTOCOL_NAME,
            marker,
            handler,
        )
    }

    /// Publish FIDL protocol `P` under `"svc/<path>"` with `MSG_BUF_CAP` and per-connection `&mut S`.
    ///
    /// See [`Self::add_fidl_service_per_connection_bounded`] for oversized-message behavior.
    /// Returns `Err(Status::NO_RESOURCES)` if `MAX_SERVICES` or
    /// [`crate::MAX_STATEFUL_SERVICES`] is exceeded.
    #[inline(always)]
    pub fn add_fidl_service_per_connection_at_bounded<const MSG_BUF_CAP: usize, P, F>(
        &mut self,
        path: &'static str,
        _marker: P,
        _handler: F,
    ) -> Result<(), Status>
    where
        P: FidlProtocol,
        F: FnMut(&mut S, P::Request<'_>, P::ControlHandle<'_>) -> Result<(), Status>
            + Copy
            + 'static,
    {
        assert_zst::<F>();
        assert_valid_msg_buf_cap::<MSG_BUF_CAP>();
        self.push_stateful(
            path,
            local_service_receiver_per_connection_bounded::<P, S, F, MAX_SLOTS, MSG_BUF_CAP>,
        )
    }
}

impl<const MAX_SERVICES: usize, const MAX_SLOTS: usize, const DIR_BUF_CAP: usize> Default
    for ServiceFs<MAX_SERVICES, MAX_SLOTS, (), DIR_BUF_CAP>
{
    #[inline(always)]
    fn default() -> Self {
        Self::new()
    }
}
