// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Utility struct for constructing a shutdown observer compatible with rust callbacks.

use fdf_sys::*;

use core::ptr::NonNull;

use crate::dispatcher::{DriverDispatcherRef, ShutdownObserverFn};

/// A shutdown observer for [`fdf_dispatcher_create`] that can call any kind of callback instead of
/// just a C-compatible function when a dispatcher is shutdown.
///
/// # Safety
///
/// This object relies on a specific layout to allow it to be cast between a
/// `*mut fdf_dispatcher_shutdown_observer` and a `*mut ShutdownObserver`. To that end,
/// it is important that this struct stay both `#[repr(C)]` and that `observer` be its first member.
#[repr(C)]
pub struct ShutdownObserver {
    observer: fdf_dispatcher_shutdown_observer,
    shutdown_fn: Box<dyn ShutdownObserverFn>,
}

impl ShutdownObserver {
    /// Creates a new [`ShutdownObserver`] with `f` as the callback to run when a dispatcher
    /// finishes shutting down.
    pub fn new<F: ShutdownObserverFn>(f: F) -> Self {
        let shutdown_fn = Box::new(f);
        Self {
            observer: fdf_dispatcher_shutdown_observer { handler: Some(Self::handler) },
            shutdown_fn,
        }
    }

    /// Turns this object into a stable pointer suitable for passing to [`fdf_dispatcher_create`]
    /// by wrapping it in a [`Box`] and leaking it to be reconstituded by [`Self::handler`] when
    /// the dispatcher is shut down.
    pub fn into_ptr(self) -> *mut fdf_dispatcher_shutdown_observer {
        // Note: this relies on the assumption that `self.observer` is at the beginning of the
        // struct.
        Box::leak(Box::new(self)) as *mut _ as *mut _
    }

    /// Reclaims a pointer previously returned by [`Self::into_ptr`] when dispatcher creation
    /// failed or was never called, or inside `Self::handler`.
    ///
    /// # Safety
    ///
    /// `ptr` must have been produced by [`Self::into_ptr`] (keeping full-`Self` provenance),
    /// still point to a valid, unmodified `Self`, and not have been reclaimed already. Except
    /// when called from `Self::handler` as the driver runtime's shutdown callback for `ptr`,
    /// `ptr` must not have been passed to a successful or in-flight dispatcher-creation call
    /// (such as [`fdf_dispatcher_create`] or [`fdf_env_dispatcher_create_with_owner`]), and
    /// any failed call must have returned without retaining `ptr` or scheduling its handler.
    /// No live reference to the allocation may exist, and neither `ptr` nor any other pointer
    /// to it (except through the returned [`Box`]) may be used to access the allocation
    /// concurrently with or after this call.
    pub unsafe fn from_ptr(ptr: *mut fdf_dispatcher_shutdown_observer) -> Box<Self> {
        // SAFETY: `Self` is `#[repr(C)]` with `observer` as its first field, `into_ptr`
        // allocated it with `Box::new` and cast from the full `Box::leak` pointer, and the
        // caller upholds the safety preconditions above.
        unsafe { Box::from_raw(ptr as *mut Self) }
    }

    /// The callback that is registered with the dispatcher that will be called when the dispatcher
    /// is shut down.
    ///
    /// # Safety
    ///
    /// This function should only ever be called by the driver runtime at dispatcher shutdown
    /// time, must only ever be called once for any given [`ShutdownObserver`] object, and
    /// that [`ShutdownObserver`] object must have previously been made into a pointer by
    /// [`Self::into_ptr`].
    unsafe extern "C" fn handler(
        dispatcher: *mut fdf_dispatcher_t,
        observer: *mut fdf_dispatcher_shutdown_observer_t,
    ) {
        // SAFETY: The driver framework promises to only call this function once, so we can
        // safely take ownership of the [`Box`] and deallocate it when this function ends.
        let observer = unsafe { Self::from_ptr(observer) };
        // SAFETY: `dispatcher` is the dispatcher being shut down, so it can't be non-null.
        let dispatcher_ref =
            unsafe { DriverDispatcherRef::from_raw(NonNull::new_unchecked(dispatcher)) };
        (observer.shutdown_fn)(dispatcher_ref);
        // SAFETY: we only shutdown the dispatcher when the dispatcher is dropped, and we only ever
        // instantiate one owned copy of `Dispatcher` for a given dispatcher.
        unsafe { fdf_dispatcher_destroy(dispatcher) };
    }
}
