// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Owned and borrowed Zircon handle primitives, traits, and transfer
//! descriptors, mirroring upstream `sdk/vx/zx/src/handle.rs`.

use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::num::NonZeroU32;
use core::ops::Deref;

use vx_sys::{
    ZX_HANDLE_INVALID, ZX_HANDLE_OP_DUPLICATE, ZX_HANDLE_OP_MOVE, ZxHandle, ZxHandleDisposition,
    ZxHandleInfo, ZxHandleOp, ZxSignals, ZxStatus, ZxTime, zx_handle_close, zx_handle_duplicate,
    zx_handle_replace, zx_object_get_property, zx_object_set_property, zx_object_signal,
    zx_object_signal_peer, zx_object_wait_async, zx_object_wait_one,
};

use crate::object_type::ObjectType;
use crate::port::Port;
use crate::rights::Rights;
use crate::signals::Signals;
use crate::status::Status;

// ---------------------------------------------------------------------------
// Handle (non-zero owned handle)
// ---------------------------------------------------------------------------

/// Outcome of [`Handle::wait_one_observed`] and [`AsHandleRef::wait_one_observed`],
/// preserving kernel-populated `observed` signals on [`Status::TIMED_OUT`] and
/// [`Status::CANCELED`], mirroring upstream `zx::WaitResult`.
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum WaitResult {
    /// One or more requested signals were observed (`ZX_OK`).
    Ok(Signals),
    /// Deadline expired before any requested signal became active (`ZX_ERR_TIMED_OUT`),
    /// carrying the signals observed at timeout.
    TimedOut(Signals),
    /// Handle was closed while waiting (`ZX_ERR_CANCELED`), carrying the signals
    /// observed at cancellation (including `ZX_SIGNAL_HANDLE_CLOSED`).
    Canceled(Signals),
    /// Any other Zircon error status (e.g., `BAD_HANDLE`, `ACCESS_DENIED`).
    Err(Status),
}

impl WaitResult {
    /// Convert into `Result<Signals, Status>`, discarding `observed` on timeout/cancel.
    #[inline(always)]
    pub const fn to_result(self) -> Result<Signals, Status> {
        match self {
            Self::Ok(s) => Ok(s),
            Self::TimedOut(_) => Err(Status::TIMED_OUT),
            Self::Canceled(_) => Err(Status::CANCELED),
            Self::Err(e) => Err(e),
        }
    }

    /// Return the observed signals when reported (`Ok`, `TimedOut`, or `Canceled`).
    #[inline(always)]
    pub const fn observed(self) -> Option<Signals> {
        match self {
            Self::Ok(s) | Self::TimedOut(s) | Self::Canceled(s) => Some(s),
            Self::Err(_) => None,
        }
    }
}

/// Owned, guaranteed non-zero Zircon handle (`zx_handle_t != ZX_HANDLE_INVALID`).
///
/// Mirrors upstream `zx::Handle`: `Option<Handle>` has the exact 4-byte
/// `ZxHandle` niche ABI (`None == 0 == ZX_HANDLE_INVALID`), and `Drop` closes
/// unconditionally via `zx_handle_close` with zero branch overhead.
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct Handle(NonZeroU32);

const _: () = assert!(ZX_HANDLE_INVALID == 0);
const _: () = assert!(core::mem::size_of::<Handle>() == core::mem::size_of::<ZxHandle>());
const _: () = assert!(core::mem::align_of::<Handle>() == core::mem::align_of::<ZxHandle>());
const _: () = assert!(core::mem::size_of::<Option<Handle>>() == core::mem::size_of::<ZxHandle>());
const _: () = assert!(core::mem::align_of::<Option<Handle>>() == core::mem::align_of::<ZxHandle>());

impl Handle {
    /// Take ownership of a raw Zircon handle, returning `None` for
    /// [`ZX_HANDLE_INVALID`].
    ///
    /// # Safety
    ///
    /// If `raw != ZX_HANDLE_INVALID`, the caller must transfer sole ownership
    /// of a live Zircon handle to the returned [`Handle`].
    #[inline(always)]
    pub const unsafe fn from_raw(raw: ZxHandle) -> Option<Self> {
        match NonZeroU32::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Take ownership of a raw non-zero Zircon handle without checking for
    /// [`ZX_HANDLE_INVALID`].
    ///
    /// # Safety
    ///
    /// `raw` must be non-zero (`raw != ZX_HANDLE_INVALID`) and the caller must
    /// transfer sole ownership of a live Zircon handle.
    #[inline(always)]
    pub const unsafe fn from_raw_unchecked(raw: ZxHandle) -> Self {
        // SAFETY: Caller guarantees `raw != ZX_HANDLE_INVALID` (non-zero).
        Self(unsafe { NonZeroU32::new_unchecked(raw) })
    }

    /// Borrow the raw non-zero Zircon handle value without transferring ownership.
    #[inline(always)]
    pub const fn raw_handle(&self) -> ZxHandle {
        self.0.get()
    }

    /// Release ownership and return the raw Zircon handle without closing it.
    #[inline(always)]
    pub fn into_raw(self) -> ZxHandle {
        let h = self.0.get();
        core::mem::forget(self);
        h
    }

    /// Duplicate this handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Self, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `self.0` is an owned live handle and `out` is a valid writable out-pointer.
        let st =
            unsafe { zx_handle_duplicate(self.0.get(), rights.bits(), &mut out as *mut ZxHandle) };
        Status::ok(st)?;
        match NonZeroU32::new(out) {
            Some(nz) => Ok(Self(nz)),
            None => Err(Status::BAD_HANDLE),
        }
    }

    /// Replace this handle with an equivalent handle having `rights` via
    /// `zx_handle_replace`, consuming `self` unconditionally.
    ///
    /// Per Zircon's syscall contract (`@release`), `self` is **always**
    /// consumed by the kernel on both success and failure (such as rights
    /// escalation), so `self` is moved by value and never closed by `Drop`.
    #[inline(always)]
    pub fn replace(self, rights: Rights) -> Result<Self, Status> {
        let raw = self.into_raw();
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `raw` ownership is transferred to `zx_handle_replace` (which unconditionally
        // consumes `raw` on both success and error), and `out` is a valid writable out-pointer.
        let st = unsafe { zx_handle_replace(raw, rights.bits(), &mut out as *mut ZxHandle) };
        Status::ok(st)?;
        match NonZeroU32::new(out) {
            Some(nz) => Ok(Self(nz)),
            None => Err(Status::BAD_HANDLE),
        }
    }

    /// Synchronously wait for `signals` until `deadline` via `zx_object_wait_one`,
    /// preserving kernel-populated `observed` signals on [`Status::TIMED_OUT`]
    /// and [`Status::CANCELED`].
    #[inline(always)]
    pub fn wait_one_observed(&self, signals: Signals, deadline: ZxTime) -> WaitResult {
        let mut observed: ZxSignals = 0;
        // SAFETY: `self.0` is an owned live handle and `observed` is a valid writable out-pointer.
        let st = unsafe {
            zx_object_wait_one(
                self.0.get(),
                signals.bits(),
                deadline,
                &mut observed as *mut ZxSignals,
            )
        };
        let obs = Signals::from_bits_retain(observed);
        match Status::ok(st) {
            Ok(()) => WaitResult::Ok(obs),
            Err(Status::TIMED_OUT) => WaitResult::TimedOut(obs),
            Err(Status::CANCELED) => WaitResult::Canceled(obs),
            Err(e) => WaitResult::Err(e),
        }
    }

    /// Synchronously wait for `signals` until `deadline` via `zx_object_wait_one`.
    #[inline(always)]
    pub fn wait_one(&self, signals: Signals, deadline: ZxTime) -> Result<Signals, Status> {
        self.wait_one_observed(signals, deadline).to_result()
    }

    /// Register an asynchronous wait on `port` via `zx_object_wait_async`.
    #[inline(always)]
    pub fn wait_async(
        &self,
        port: &Port,
        key: u64,
        signals: Signals,
        options: u32,
    ) -> Result<(), Status> {
        // SAFETY: `self.0` and `port` are valid borrowed handle values for the syscall.
        let st = unsafe {
            zx_object_wait_async(self.0.get(), port.raw_handle(), key, signals.bits(), options)
        };
        Status::ok(st)
    }
}

impl Drop for Handle {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: `Handle` holds sole ownership of `self.0`, so closing it once on drop is sound.
        unsafe {
            let _ = zx_handle_close(self.0.get());
        }
    }
}

impl AsHandleRef for Handle {
    #[inline(always)]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        // SAFETY: `self` owns `self.0` and keeps it alive for the returned borrow's lifetime.
        unsafe { HandleRef::from_raw_handle(self.0.get()) }
    }
}

// ---------------------------------------------------------------------------
// NullableHandle (owned handle that may be ZX_HANDLE_INVALID)
// ---------------------------------------------------------------------------

/// Owned RAII Zircon handle that may be [`ZX_HANDLE_INVALID`] (`None`),
/// mirroring upstream `zx::NullableHandle`.
///
/// Shares the exact 4-byte `ZxHandle` ABI (`None == 0 == ZX_HANDLE_INVALID`)
/// and closes the underlying handle on `Drop` iff valid (`Some`).
#[curry::stable(handle_leaf)]
#[repr(transparent)]
pub struct NullableHandle(Option<Handle>);

const _: () = assert!(core::mem::size_of::<NullableHandle>() == core::mem::size_of::<ZxHandle>());
const _: () = assert!(core::mem::align_of::<NullableHandle>() == core::mem::align_of::<ZxHandle>());

impl NullableHandle {
    /// Construct the invalid handle sentinel (`ZX_HANDLE_INVALID`).
    #[inline(always)]
    pub const fn invalid() -> Self {
        Self(None)
    }

    /// Return `true` iff this handle is [`ZX_HANDLE_INVALID`].
    #[inline(always)]
    pub const fn is_invalid(&self) -> bool {
        self.0.is_none()
    }

    /// Borrow the raw Zircon handle value without transferring ownership.
    #[inline(always)]
    pub const fn raw_handle(&self) -> ZxHandle {
        match &self.0 {
            Some(h) => h.raw_handle(),
            None => ZX_HANDLE_INVALID,
        }
    }

    /// Take ownership of a raw Zircon handle (`ZX_HANDLE_INVALID` yields an
    /// invalid no-op `Drop` sentinel).
    ///
    /// # Safety
    ///
    /// If `raw != ZX_HANDLE_INVALID`, the caller must transfer sole ownership
    /// of a live Zircon handle to the returned [`NullableHandle`].
    #[inline(always)]
    pub const unsafe fn from_raw(raw: ZxHandle) -> Self {
        // SAFETY: Caller upholds the ownership transfer contract for `raw`.
        Self(unsafe { Handle::from_raw(raw) })
    }

    /// Release ownership and return the raw Zircon handle without closing it.
    #[inline(always)]
    pub fn into_raw(self) -> ZxHandle {
        match self.0 {
            Some(h) => h.into_raw(),
            None => ZX_HANDLE_INVALID,
        }
    }

    /// Move ownership out of `&mut self`, leaving [`NullableHandle::invalid()`].
    #[inline(always)]
    pub fn take(&mut self) -> Self {
        Self(self.0.take())
    }

    /// Duplicate this handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<Self, Status> {
        let mut out: ZxHandle = ZX_HANDLE_INVALID;
        // SAFETY: `self.raw_handle()` is either a valid owned handle or `ZX_HANDLE_INVALID`
        // (rejected by Zircon), and `out` is a valid writable out-pointer.
        let st = unsafe {
            zx_handle_duplicate(self.raw_handle(), rights.bits(), &mut out as *mut ZxHandle)
        };
        Status::ok(st)?;
        // SAFETY: `zx_handle_duplicate` returned `ZX_OK`, transferring sole ownership of `out`.
        Ok(unsafe { Self::from_raw(out) })
    }

    /// Replace this handle with an equivalent handle having `rights` via
    /// `zx_handle_replace`, consuming `self` unconditionally.
    ///
    /// Mirrors upstream `zx::NullableHandle::replace_handle`: replacing an
    /// invalid handle (`ZX_HANDLE_INVALID`) returns `Ok(NullableHandle::invalid())`
    /// without invoking `zx_handle_replace`.
    #[inline(always)]
    pub fn replace(self, rights: Rights) -> Result<Self, Status> {
        match self.0 {
            Some(inner) => inner.replace(rights).map(|h| Self(Some(h))),
            None => Ok(Self(None)),
        }
    }
}

impl Default for NullableHandle {
    #[inline(always)]
    fn default() -> Self {
        Self::invalid()
    }
}

impl From<Handle> for NullableHandle {
    #[inline(always)]
    fn from(handle: Handle) -> Self {
        Self(Some(handle))
    }
}

impl From<Option<Handle>> for NullableHandle {
    #[inline(always)]
    fn from(handle: Option<Handle>) -> Self {
        Self(handle)
    }
}

impl From<NullableHandle> for Option<Handle> {
    #[inline(always)]
    fn from(handle: NullableHandle) -> Self {
        handle.0
    }
}

impl TryFrom<NullableHandle> for Handle {
    type Error = Status;

    #[inline(always)]
    fn try_from(handle: NullableHandle) -> Result<Self, Status> {
        handle.0.ok_or(Status::BAD_HANDLE)
    }
}

impl AsHandleRef for NullableHandle {
    #[inline(always)]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        // SAFETY: `self` keeps any owned handle alive for the returned borrow's lifetime.
        unsafe { HandleRef::from_raw_handle(self.raw_handle()) }
    }
}

impl HandleBased for NullableHandle {}

// ---------------------------------------------------------------------------
// Unowned<'a, T> & HandleRef<'a>
// ---------------------------------------------------------------------------

/// Borrowed view of a Zircon handle value valid for lifetime `'a` that never
/// closes the underlying handle on `Drop`, mirroring `zx::Unowned`.
#[curry::stable(generic)]
#[repr(transparent)]
pub struct Unowned<'a, T> {
    inner: ManuallyDrop<T>,
    marker: PhantomData<&'a T>,
}

const _: () = assert!(
    core::mem::size_of::<Unowned<'static, NullableHandle>>() == core::mem::size_of::<ZxHandle>()
);
const _: () = assert!(
    core::mem::align_of::<Unowned<'static, NullableHandle>>() == core::mem::align_of::<ZxHandle>()
);

impl<T: ::curry_abi::StableLayout> Deref for Unowned<'_, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<'a, T: HandleBased + ::curry_abi::StableLayout> Unowned<'a, T> {
    /// Construct an [`Unowned`] handle wrapper from a raw `ZxHandle`.
    ///
    /// # Safety
    ///
    /// If `handle != ZX_HANDLE_INVALID`, `handle` must remain valid and of the
    /// matching kernel object type for the entire lifetime `'a`.
    #[inline(always)]
    pub unsafe fn from_raw_handle(handle: ZxHandle) -> Self {
        // SAFETY: `ManuallyDrop` ensures `T::drop` never closes the handle; caller guarantees
        // `handle` remains live and of the matching object type for `'a`.
        Self { inner: ManuallyDrop::new(unsafe { T::from_raw(handle) }), marker: PhantomData }
    }

    /// Construct an [`Unowned`] handle wrapper borrowing a [`HandleRef`].
    ///
    /// # Safety
    ///
    /// If `!handle.is_invalid()`, `handle` must refer to a live kernel object
    /// of the matching type for `'a`.
    #[inline(always)]
    pub unsafe fn from_handle_ref(handle: HandleRef<'a>) -> Self {
        // SAFETY: Caller guarantees `handle` has the matching kernel object type for `'a`.
        unsafe { Self::from_raw_handle(handle.raw_handle()) }
    }
}

impl<T: AsHandleRef + ::curry_abi::StableLayout> AsHandleRef for Unowned<'_, T> {
    #[inline(always)]
    fn as_handle_ref(&self) -> HandleRef<'_> {
        self.inner.as_handle_ref()
    }
}

/// Borrowed reference to an untyped Zircon handle, mirroring `zx::HandleRef`.
pub type HandleRef<'a> = Unowned<'a, NullableHandle>;

impl HandleRef<'_> {
    /// Construct an invalid borrowed [`HandleRef`] (`ZX_HANDLE_INVALID`).
    #[inline(always)]
    pub const fn invalid() -> Self {
        Self { inner: ManuallyDrop::new(NullableHandle::invalid()), marker: PhantomData }
    }

    /// Return the underlying raw Zircon handle value.
    #[inline(always)]
    pub fn raw_handle(&self) -> ZxHandle {
        self.inner.raw_handle()
    }

    /// Return `true` iff this handle reference is [`ZX_HANDLE_INVALID`].
    #[inline(always)]
    pub fn is_invalid(&self) -> bool {
        self.inner.is_invalid()
    }

    /// Duplicate the referenced handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    pub fn duplicate(&self, rights: Rights) -> Result<NullableHandle, Status> {
        self.inner.duplicate(rights)
    }
}

// ---------------------------------------------------------------------------
// Core Traits: AsHandleRef, HandleBased, Peered
// ---------------------------------------------------------------------------

/// Shared operations on borrowed Zircon handles, mirroring `zx::AsHandleRef`.
pub trait AsHandleRef {
    /// Borrow this object as an untyped [`HandleRef`].
    fn as_handle_ref(&self) -> HandleRef<'_>;

    /// Return the underlying raw Zircon handle value.
    #[inline(always)]
    fn raw_handle(&self) -> ZxHandle {
        self.as_handle_ref().raw_handle()
    }

    /// Return `true` iff this handle is [`ZX_HANDLE_INVALID`].
    #[inline(always)]
    fn is_invalid(&self) -> bool {
        self.as_handle_ref().is_invalid()
    }

    /// Duplicate this handle with `rights` via `zx_handle_duplicate`.
    #[inline(always)]
    fn duplicate_handle(&self, rights: Rights) -> Result<NullableHandle, Status> {
        self.as_handle_ref().duplicate(rights)
    }

    /// Synchronously wait for `signals` until `deadline` via `zx_object_wait_one`,
    /// preserving kernel-populated `observed` signals on [`Status::TIMED_OUT`]
    /// and [`Status::CANCELED`].
    #[inline(always)]
    fn wait_one_observed(&self, signals: Signals, deadline: ZxTime) -> WaitResult {
        let mut observed: ZxSignals = 0;
        // SAFETY: `self.raw_handle()` is borrowed for the call and `observed` is a valid out-pointer.
        let st = unsafe {
            zx_object_wait_one(
                self.raw_handle(),
                signals.bits(),
                deadline,
                &mut observed as *mut ZxSignals,
            )
        };
        let obs = Signals::from_bits_retain(observed);
        match Status::ok(st) {
            Ok(()) => WaitResult::Ok(obs),
            Err(Status::TIMED_OUT) => WaitResult::TimedOut(obs),
            Err(Status::CANCELED) => WaitResult::Canceled(obs),
            Err(e) => WaitResult::Err(e),
        }
    }

    /// Synchronously wait for `signals` until `deadline` via `zx_object_wait_one`.
    #[inline(always)]
    fn wait_one(&self, signals: Signals, deadline: ZxTime) -> Result<Signals, Status> {
        self.wait_one_observed(signals, deadline).to_result()
    }

    /// Register an asynchronous wait on `port` via `zx_object_wait_async`.
    #[inline(always)]
    fn wait_async(
        &self,
        port: &Port,
        key: u64,
        signals: Signals,
        options: u32,
    ) -> Result<(), Status> {
        // SAFETY: `self.raw_handle()` and `port.raw_handle()` are valid borrowed handles for the call.
        let st = unsafe {
            zx_object_wait_async(self.raw_handle(), port.raw_handle(), key, signals.bits(), options)
        };
        Status::ok(st)
    }

    /// Query a kernel object property into `buf` via `zx_object_get_property`.
    #[inline(always)]
    fn get_property(&self, property: u32, buf: &mut [u8]) -> Result<(), Status> {
        // SAFETY: `self.raw_handle()` is borrowed for the call and `buf.as_mut_ptr()` is
        // guaranteed non-null (even when empty, matching Zircon's non-null `value` check)
        // and valid for writing `buf.len()` bytes.
        let st = unsafe {
            zx_object_get_property(self.raw_handle(), property, buf.as_mut_ptr(), buf.len())
        };
        Status::ok(st)
    }

    /// Set a kernel object property from `data` via `zx_object_set_property`.
    #[inline(always)]
    fn set_property(&self, property: u32, data: &[u8]) -> Result<(), Status> {
        // SAFETY: `self.raw_handle()` is borrowed for the call and `data.as_ptr()` is
        // guaranteed non-null (even when empty, matching Zircon's non-null `value` check)
        // and valid for reading `data.len()` bytes.
        let st = unsafe {
            zx_object_set_property(self.raw_handle(), property, data.as_ptr(), data.len())
        };
        Status::ok(st)
    }

    /// Clear and assert user/object signals on this handle via `zx_object_signal`.
    #[inline(always)]
    fn signal_handle(&self, clear_mask: Signals, set_mask: Signals) -> Result<(), Status> {
        // SAFETY: `self.raw_handle()` is borrowed for the duration of `zx_object_signal`.
        let st = unsafe { zx_object_signal(self.raw_handle(), clear_mask.bits(), set_mask.bits()) };
        Status::ok(st)
    }
}

/// Conversions between typed Zircon handle wrappers, [`NullableHandle`], and
/// raw [`ZxHandle`] values, mirroring `zx::HandleBased`.
pub trait HandleBased: Sized + AsHandleRef + From<NullableHandle> + Into<NullableHandle> {
    /// Wrap an untyped [`NullableHandle`] into this typed wrapper.
    #[inline(always)]
    fn from_handle(handle: NullableHandle) -> Self {
        Self::from(handle)
    }

    /// Unwrap this typed wrapper into an untyped [`NullableHandle`].
    #[inline(always)]
    fn into_handle(self) -> NullableHandle {
        self.into()
    }

    /// Replace this typed handle with an equivalent handle having `rights` via
    /// `zx_handle_replace`, consuming `self` unconditionally.
    #[inline(always)]
    fn replace_handle(self, rights: Rights) -> Result<Self, Status> {
        self.into_handle().replace(rights).map(Self::from_handle)
    }

    /// Release ownership and return the raw Zircon handle without closing it.
    #[inline(always)]
    fn into_raw(self) -> ZxHandle {
        self.into_handle().into_raw()
    }

    /// Take ownership of a raw Zircon handle as this typed wrapper.
    ///
    /// # Safety
    ///
    /// If `raw != ZX_HANDLE_INVALID`, the caller must transfer sole ownership
    /// of a live Zircon handle of the matching kernel object type.
    #[inline(always)]
    unsafe fn from_raw(raw: ZxHandle) -> Self {
        // SAFETY: Caller guarantees sole ownership transfer of `raw` with matching object type.
        Self::from_handle(unsafe { NullableHandle::from_raw(raw) })
    }
}

/// Marker trait for Zircon handle types that come in connected peer pairs
/// (such as [`Channel`](crate::Channel), [`EventPair`](crate::EventPair), and
/// [`Iob`](crate::Iob)), mirroring `zx::Peered`.
pub trait Peered: AsHandleRef {
    /// Clear and assert user/object signals on the peer endpoint via `zx_object_signal_peer`.
    #[inline(always)]
    fn signal_peer(&self, clear_mask: Signals, set_mask: Signals) -> Result<(), Status> {
        // SAFETY: `self.raw_handle()` is borrowed for the duration of `zx_object_signal_peer`.
        let st =
            unsafe { zx_object_signal_peer(self.raw_handle(), clear_mask.bits(), set_mask.bits()) };
        Status::ok(st)
    }
}

// ---------------------------------------------------------------------------
// Channel Transfer Wrappers (`HandleOp`, `HandleDisposition`, `HandleInfo`)
// ---------------------------------------------------------------------------

/// Handle transfer operation in a [`HandleDisposition`], layout-identical to
/// the leading `(operation, handle)` pair of [`ZxHandleDisposition`].
#[curry::opaque(align = 4)]
#[repr(C, u32)]
pub enum HandleOp<'a> {
    /// Transfer ownership of the handle (`ZX_HANDLE_OP_MOVE`).
    Move(NullableHandle) = ZX_HANDLE_OP_MOVE,
    /// Duplicate the borrowed handle (`ZX_HANDLE_OP_DUPLICATE`).
    Duplicate(HandleRef<'a>) = ZX_HANDLE_OP_DUPLICATE,
}

impl Default for HandleOp<'_> {
    #[inline(always)]
    fn default() -> Self {
        Self::Move(NullableHandle::invalid())
    }
}

const _: () = assert!(core::mem::size_of::<HandleOp<'static>>() == 8);
const _: () = assert!(core::mem::align_of::<HandleOp<'static>>() == 4);

/// RAII handle transfer descriptor for [`Channel::write_etc`](crate::Channel::write_etc),
/// layout-identical to [`ZxHandleDisposition`].
///
/// - [`HandleOp::Move`] takes ownership of a [`NullableHandle`]. If dropped
///   before `write_etc`, `Drop` closes the handle so early `?` returns never
///   leak. Once `write_etc` runs, Zircon unconditionally consumes every `Move`
///   handle (even on error), and `write_etc` clears the slot to invalid while
///   preserving [`Self::result`].
/// - [`HandleOp::Duplicate`] borrows a handle for `'a`; neither `write_etc`
///   nor `Drop` closes the caller's handle.
#[curry::opaque(align = 4)]
#[repr(C)]
pub struct HandleDisposition<'a> {
    #[owned]
    pub(crate) handle_op: HandleOp<'a>,
    object_type: ObjectType,
    rights: Rights,
    result: ZxStatus,
}

const _: () = assert!(
    core::mem::size_of::<HandleDisposition<'static>>()
        == core::mem::size_of::<ZxHandleDisposition>()
);
const _: () = assert!(
    core::mem::align_of::<HandleDisposition<'static>>()
        == core::mem::align_of::<ZxHandleDisposition>()
);
const _: () = assert!(
    core::mem::offset_of!(HandleDisposition<'static>, handle_op)
        == core::mem::offset_of!(ZxHandleDisposition, operation)
);
const _: () = assert!(
    core::mem::offset_of!(HandleDisposition<'static>, object_type)
        == core::mem::offset_of!(ZxHandleDisposition, type_)
);
const _: () = assert!(
    core::mem::offset_of!(HandleDisposition<'static>, rights)
        == core::mem::offset_of!(ZxHandleDisposition, rights)
);
const _: () = assert!(
    core::mem::offset_of!(HandleDisposition<'static>, result)
        == core::mem::offset_of!(ZxHandleDisposition, result)
);
const _: () = {
    let move_disp = ManuallyDrop::new(HandleDisposition {
        // SAFETY: Compile-time layout test only; wrapped in `ManuallyDrop` so never dropped/closed.
        handle_op: ManuallyDrop::new(HandleOp::Move(unsafe { NullableHandle::from_raw(0x1234) })),
        object_type: ObjectType::CHANNEL,
        rights: Rights::SAME_RIGHTS,
        result: vx_sys::ZX_OK,
    });
    // SAFETY: Compile-time layout verification between `#[repr(C)]` `HandleDisposition` and
    // `ZxHandleDisposition` (size, alignment, and field offsets asserted above).
    let raw: ZxHandleDisposition = unsafe { core::mem::transmute(move_disp) };
    assert!(raw.operation == ZX_HANDLE_OP_MOVE);
    assert!(raw.handle == 0x1234);
    assert!(raw.type_ == ObjectType::CHANNEL.into_raw());
    assert!(raw.rights == Rights::SAME_RIGHTS.bits());
    assert!(raw.result == vx_sys::ZX_OK);

    let dup_disp = ManuallyDrop::new(HandleDisposition {
        handle_op: ManuallyDrop::new(HandleOp::Duplicate(HandleRef {
            // SAFETY: Compile-time layout test only; wrapped in `ManuallyDrop` so never dropped/closed.
            inner: ManuallyDrop::new(unsafe { NullableHandle::from_raw(0x5678) }),
            marker: PhantomData,
        })),
        object_type: ObjectType::EVENTPAIR,
        rights: Rights::TRANSFER,
        result: Status::ACCESS_DENIED.into_raw(),
    });
    // SAFETY: Compile-time layout verification between `#[repr(C)]` `HandleDisposition` and
    // `ZxHandleDisposition`.
    let raw_dup: ZxHandleDisposition = unsafe { core::mem::transmute(dup_disp) };
    assert!(raw_dup.operation == ZX_HANDLE_OP_DUPLICATE);
    assert!(raw_dup.handle == 0x5678);
    assert!(raw_dup.type_ == ObjectType::EVENTPAIR.into_raw());
    assert!(raw_dup.rights == Rights::TRANSFER.bits());
    assert!(raw_dup.result == Status::ACCESS_DENIED.into_raw());
};

impl HandleDisposition<'static> {
    /// Construct a `ZX_HANDLE_OP_MOVE` disposition taking ownership of `handle`.
    #[inline(always)]
    pub const fn move_handle(
        handle: NullableHandle,
        object_type: ObjectType,
        rights: Rights,
    ) -> Self {
        Self {
            handle_op: ManuallyDrop::new(HandleOp::Move(handle)),
            object_type,
            rights,
            result: vx_sys::ZX_OK,
        }
    }
}

impl<'a> HandleDisposition<'a> {
    /// Construct a disposition directly from its ABI fields.
    #[inline(always)]
    pub const fn new(
        handle_op: HandleOp<'a>,
        object_type: ObjectType,
        rights: Rights,
        result: Result<(), Status>,
    ) -> Self {
        Self {
            handle_op: ManuallyDrop::new(handle_op),
            object_type,
            rights,
            result: Status::result_into_raw(result),
        }
    }

    /// Construct a `ZX_HANDLE_OP_DUPLICATE` disposition borrowing `handle` for `'a`.
    #[inline(always)]
    pub fn duplicate_handle<T: AsHandleRef + ?Sized>(
        handle: &'a T,
        object_type: ObjectType,
        rights: Rights,
    ) -> Self {
        Self {
            handle_op: ManuallyDrop::new(HandleOp::Duplicate(handle.as_handle_ref())),
            object_type,
            rights,
            result: vx_sys::ZX_OK,
        }
    }

    /// Return the disposition operation (`ZX_HANDLE_OP_MOVE` or `ZX_HANDLE_OP_DUPLICATE`).
    #[inline(always)]
    pub fn operation(&self) -> ZxHandleOp {
        match *self.handle_op {
            HandleOp::Move(_) => ZX_HANDLE_OP_MOVE,
            HandleOp::Duplicate(_) => ZX_HANDLE_OP_DUPLICATE,
        }
    }

    /// Return the raw handle value currently stored in this disposition.
    #[inline(always)]
    pub fn raw_handle(&self) -> ZxHandle {
        match &*self.handle_op {
            HandleOp::Move(h) => h.raw_handle(),
            HandleOp::Duplicate(h) => h.raw_handle(),
        }
    }

    /// Return the expected kernel object type.
    #[inline(always)]
    pub const fn object_type(&self) -> ObjectType {
        self.object_type
    }

    /// Return the target handle rights.
    #[inline(always)]
    pub const fn rights(&self) -> Rights {
        self.rights
    }

    /// Return the per-handle status written by `zx_channel_write_etc`.
    #[inline(always)]
    pub const fn result(&self) -> Result<(), Status> {
        Status::ok(self.result)
    }

    /// Return the raw per-handle `zx_status_t` written by `zx_channel_write_etc`.
    #[inline(always)]
    pub const fn result_raw(&self) -> ZxStatus {
        self.result
    }
}

/// Owned RAII handle metadata returned by [`Channel::read_etc`](crate::Channel::read_etc),
/// layout-identical to [`ZxHandleInfo`].
///
/// Closes its owned handle on `Drop` unless extracted via [`Self::take_handle`]
/// or [`Self::into_handle`].
#[curry::opaque(align = 4)]
#[repr(C)]
pub struct HandleInfo {
    #[owned]
    handle: NullableHandle,
    object_type: ObjectType,
    rights: Rights,
    _unused: u32,
}

const _: () = assert!(core::mem::size_of::<HandleInfo>() == core::mem::size_of::<ZxHandleInfo>());
const _: () = assert!(core::mem::align_of::<HandleInfo>() == core::mem::align_of::<ZxHandleInfo>());
const _: () = assert!(
    core::mem::offset_of!(HandleInfo, handle) == core::mem::offset_of!(ZxHandleInfo, handle)
);
const _: () = assert!(
    core::mem::offset_of!(HandleInfo, object_type) == core::mem::offset_of!(ZxHandleInfo, ty)
);
const _: () = assert!(
    core::mem::offset_of!(HandleInfo, rights) == core::mem::offset_of!(ZxHandleInfo, rights)
);
const _: () = assert!(
    core::mem::offset_of!(HandleInfo, _unused) == core::mem::offset_of!(ZxHandleInfo, unused)
);

impl HandleInfo {
    /// Construct an empty `HandleInfo` holding [`NullableHandle::invalid()`].
    #[inline(always)]
    pub const fn invalid() -> Self {
        Self {
            handle: ManuallyDrop::new(NullableHandle::invalid()),
            object_type: ObjectType::NONE,
            rights: Rights::NONE,
            _unused: 0,
        }
    }

    /// Construct a `HandleInfo` from an owned handle and metadata.
    #[inline(always)]
    pub const fn new(handle: NullableHandle, object_type: ObjectType, rights: Rights) -> Self {
        Self { handle: ManuallyDrop::new(handle), object_type, rights, _unused: 0 }
    }

    /// Wrap a raw [`ZxHandleInfo`], taking ownership of its handle field.
    ///
    /// # Safety
    ///
    /// If `raw.handle != ZX_HANDLE_INVALID`, the caller must transfer sole
    /// ownership of `raw.handle` to the returned [`HandleInfo`].
    #[inline(always)]
    pub const unsafe fn from_raw(raw: ZxHandleInfo) -> Self {
        Self {
            // SAFETY: Caller guarantees sole ownership transfer of `raw.handle`.
            handle: ManuallyDrop::new(unsafe { NullableHandle::from_raw(raw.handle) }),
            object_type: ObjectType::from_raw(raw.ty),
            rights: Rights::from_bits_retain(raw.rights),
            _unused: raw.unused,
        }
    }

    /// Return `true` iff the contained handle is [`ZX_HANDLE_INVALID`].
    #[inline(always)]
    pub fn is_invalid(&self) -> bool {
        self.handle.is_invalid()
    }

    /// Borrow the raw handle value.
    #[inline(always)]
    pub fn raw_handle(&self) -> ZxHandle {
        self.handle.raw_handle()
    }

    /// Return the kernel object type reported by `zx_channel_read_etc`.
    #[inline(always)]
    pub const fn object_type(&self) -> ObjectType {
        self.object_type
    }

    /// Update the recorded kernel object type metadata.
    #[inline(always)]
    pub fn set_object_type(&mut self, object_type: ObjectType) {
        self.object_type = object_type;
    }

    /// Return the handle rights reported by `zx_channel_read_etc`.
    #[inline(always)]
    pub const fn rights(&self) -> Rights {
        self.rights
    }

    /// Close any owned handle in this slot and reset metadata to empty/invalid.
    #[inline(always)]
    pub fn clear(&mut self) {
        drop(self.handle.take());
        self.object_type = ObjectType::NONE;
        self.rights = Rights::NONE;
        self._unused = 0;
    }

    /// Move ownership of the handle out of `&mut self`, leaving [`NullableHandle::invalid()`].
    #[inline(always)]
    pub fn take_handle(&mut self) -> NullableHandle {
        self.handle.take()
    }

    /// Consume this `HandleInfo` and return its owned [`NullableHandle`].
    #[inline(always)]
    pub fn into_handle(mut self) -> NullableHandle {
        let h = self.handle.take();
        core::mem::forget(self);
        h
    }
}

impl Default for HandleInfo {
    #[inline(always)]
    fn default() -> Self {
        Self::invalid()
    }
}

// ---------------------------------------------------------------------------
// Internal helper macro for typed `NullableHandle` newtype wrappers
// ---------------------------------------------------------------------------

macro_rules! impl_handle_based {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[curry::stable(handle_leaf)]
        #[repr(transparent)]
        pub struct $name($crate::handle::NullableHandle);

        const _: () = assert!(
            core::mem::size_of::<$name>() == core::mem::size_of::<vx_sys::ZxHandle>()
        );
        const _: () = assert!(
            core::mem::align_of::<$name>() == core::mem::align_of::<vx_sys::ZxHandle>()
        );

        impl $name {
            /// Construct an invalid handle sentinel of this type.
            #[inline(always)]
            pub const fn invalid() -> Self {
                Self($crate::handle::NullableHandle::invalid())
            }

            /// Return `true` iff this handle is `ZX_HANDLE_INVALID`.
            #[inline(always)]
            pub const fn is_invalid(&self) -> bool {
                self.0.is_invalid()
            }

            /// Borrow the raw Zircon handle value without transferring ownership.
            #[inline(always)]
            pub const fn raw_handle(&self) -> vx_sys::ZxHandle {
                self.0.raw_handle()
            }

            /// Borrow the underlying [`NullableHandle`](crate::handle::NullableHandle).
            #[inline(always)]
            pub const fn as_handle(&self) -> &$crate::handle::NullableHandle {
                &self.0
            }

            /// Wrap an owned untyped [`NullableHandle`](crate::handle::NullableHandle).
            #[inline(always)]
            pub const fn from_handle(handle: $crate::handle::NullableHandle) -> Self {
                Self(handle)
            }

            /// Unwrap into an untyped [`NullableHandle`](crate::handle::NullableHandle).
            #[inline(always)]
            pub fn into_handle(self) -> $crate::handle::NullableHandle {
                self.0
            }

            /// Take ownership of a raw Zircon handle.
            ///
            /// # Safety
            ///
            /// If `raw != ZX_HANDLE_INVALID`, the caller must transfer sole ownership
            /// of a live Zircon handle of the matching kernel object type.
            #[inline(always)]
            pub const unsafe fn from_raw(raw: vx_sys::ZxHandle) -> Self {
                // SAFETY: Caller guarantees sole ownership transfer of `raw` with matching type.
                Self(unsafe { $crate::handle::NullableHandle::from_raw(raw) })
            }

            /// Borrow a [`HandleRef`] as an [`Unowned`] view of this typed handle.
            ///
            /// # Safety
            ///
            /// If `!handle.is_invalid()`, `handle` must refer to a live kernel
            /// object of the matching type for the borrowed lifetime.
            #[inline(always)]
            pub unsafe fn from_handle_ref(
                handle: $crate::handle::HandleRef<'_>,
            ) -> $crate::handle::Unowned<'_, Self> {
                // SAFETY: Caller guarantees `handle` has the matching kernel object type for its borrow.
                unsafe { $crate::handle::Unowned::from_raw_handle(handle.raw_handle()) }
            }

            /// Release ownership and return the raw Zircon handle without closing it.
            #[inline(always)]
            pub fn into_raw(self) -> vx_sys::ZxHandle {
                self.0.into_raw()
            }
        }

        impl Default for $name {
            #[inline(always)]
            fn default() -> Self {
                Self::invalid()
            }
        }

        impl $crate::handle::AsHandleRef for $name {
            #[inline(always)]
            fn as_handle_ref(&self) -> $crate::handle::HandleRef<'_> {
                self.0.as_handle_ref()
            }
        }

        impl $crate::handle::HandleBased for $name {}

        impl From<$crate::handle::Handle> for $name {
            #[inline(always)]
            fn from(handle: $crate::handle::Handle) -> Self {
                Self($crate::handle::NullableHandle::from(handle))
            }
        }

        impl From<$crate::handle::NullableHandle> for $name {
            #[inline(always)]
            fn from(handle: $crate::handle::NullableHandle) -> Self {
                Self(handle)
            }
        }

        impl From<$name> for $crate::handle::NullableHandle {
            #[inline(always)]
            fn from(typed: $name) -> $crate::handle::NullableHandle {
                typed.0
            }
        }

        impl TryFrom<$name> for $crate::handle::Handle {
            type Error = $crate::status::Status;

            #[inline(always)]
            fn try_from(typed: $name) -> Result<Self, $crate::status::Status> {
                Self::try_from(typed.0)
            }
        }
    };
}

pub(crate) use impl_handle_based;
