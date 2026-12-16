// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A synchronous single-producer, single-consumer oneshot channel supporting zero-allocation
//! stack pinning and Fuchsia futex priority inheritance.
//!
//! # Stack Allocation
//!
//! Use [`Oneshot`] with [`std::pin::pin!`] to allocate the channel state on the stack without heap
//! allocation. Even when stack-allocated, [`Sender<T>`] has no lifetime parameter (it is `'static`
//! when `T: 'static`), so it can be moved into `'static` closures or callbacks:
//!
//! ```ignore
//! use fuchsia_sync::oneshot::Oneshot;
//! use std::pin::pin;
//!
//! let mut channel = pin!(Oneshot::new());
//! let (sender, receiver) = channel.as_mut().split();
//! std::thread::spawn(move || {
//!     let _ = sender.send(42);
//! });
//! assert_eq!(receiver.recv(), Ok(42));
//! ```
//!
//! ## Subtlety with Timeouts (`recv_for` / `recv_until`) and Early Drops
//!
//! Because [`Sender<T>`] has no lifetime tying it to the stack frame, dropping a split [`Oneshot`]
//! **must block without a timeout** until the [`Sender`] (or [`ClaimedSender`]) has either sent a
//! value or been dropped, ensuring the stack allocation is never invalidated while referenced by
//! the producer.
//!
//! Consequently, if you use a stack-pinned [`Oneshot`] with [`Receiver::recv_for`],
//! `Receiver::recv_until`, or [`Receiver::try_recv`] and the receive times out (or returns
//! [`TryRecvError::Empty`]), **exiting the scope where [`Oneshot`] is pinned will still block in
//! `Oneshot::drop` waiting for the [`Sender`] to finish**. Stack-pinned [`Oneshot`] should only be
//! combined with timed receives when polling in a loop that stays within the pinned scope until the
//! [`Sender`] completes (or when cancelling and joining the producer before [`Oneshot`] is
//! dropped). If you want a timeout so you can abandon a potentially hung background operation and
//! return early while the [`Sender`] remains alive, use heap-allocated [`channel`] instead.
//!
//! # Heap Allocation
//!
//! Use [`channel`] when [`Receiver`] needs to be `'static`, outlive the creating stack frame, or
//! return early on a timeout without waiting for the [`Sender`] to finish:
//!
//! ```ignore
//! let (sender, receiver) = fuchsia_sync::oneshot::channel();
//! let _ = sender.send("hello");
//! assert_eq!(receiver.recv(), Ok("hello"));
//! ```
//!
//! # Priority Inheritance
//!
//! On Fuchsia, a worker thread fulfilling a request can call [`Sender::claim`] when starting work
//! to obtain a thread-bound [`ClaimedSender`]. If a [`Receiver`] is already blocked waiting on the
//! channel, [`Sender::claim`] atomically requeues the waiter via `zx_futex_requeue` with the
//! calling thread as the futex owner; if a [`Receiver`] blocks later, it passes the calling
//! thread's handle to `zx_futex_wait`. In both cases, the kernel boosts the claiming thread's
//! priority to at least the blocked waiter's priority until [`ClaimedSender::send`] is called or
//! the [`ClaimedSender`] is dropped.
//!
//! # Host Support
//!
//! On non-Fuchsia host targets, this module provides an intentionally simpler compatibility
//! implementation backed by `parking_lot_core`'s global wait table rather than direct futexes:
//! [`Sender::claim`] is a no-op (no priority inheritance) that still enforces the `!Send`
//! thread-local bound on [`ClaimedSender`].

use self::loom_support::{AbortOnUnwind, HeaderLiveness, ValueCell};
use std::error::Error;
use std::fmt;
use std::marker::{PhantomData, PhantomPinned};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Uninitialized state of [`Oneshot::new`] prior to [`Oneshot::split`].
const STATE_UNSPLIT: i32 = 0;

/// Set once the channel has been initialized via [`Oneshot::split`] or [`channel`].
const BIT_INITIALIZED: i32 = 1 << 0;
/// Set when `Inner<T>` was heap-allocated by [`channel`].
const BIT_HEAP: i32 = 1 << 1;
/// Set when [`Receiver`] has been dropped.
const BIT_RX_CLOSED: i32 = 1 << 2;
/// Set when [`Receiver`] has moved the sent value out of `Inner::value`.
const BIT_TAKEN: i32 = 1 << 3;
/// Set when [`Sender::send`] has written an initialized `T` into `Inner::value`.
const BIT_SENT: i32 = 1 << 4;
/// Set when [`Sender`] has completed (`send` or `Drop`). Once set, [`Sender`] never dereferences
/// `Inner<T>` again unless freeing a heap allocation as the final endpoint.
const BIT_TX_DONE: i32 = 1 << 5;
/// Set when a waiter may be parked on `Header::state`.
const BIT_UNCLAIMED_WAITER: i32 = 1 << 6;

/// Creates a new heap-allocated oneshot channel, returning the sender and receiver halves.
#[must_use]
#[inline]
pub fn channel<T>() -> (Sender<T>, Receiver<'static, T>) {
    let ptr = Box::into_non_null(Box::new(Inner::new(BIT_INITIALIZED | BIT_HEAP)));
    (Sender { inner: ptr }, Receiver { inner: ptr, _marker: PhantomData })
}

/// Error returned from [`Sender::send`] and [`ClaimedSender::send`] when the [`Receiver`] was
/// dropped before the value could be sent.
///
/// Wraps the unsent value so it can be recovered via `err.0`. Like [`std::sync::mpsc::SendError`],
/// [`fmt::Debug`] and [`fmt::Display`] are implemented unconditionally without requiring
/// `T: fmt::Debug`, so `.unwrap()` and `.expect(...)` work even when sending closures or other
/// non-`Debug` types.
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct SendError<T>(pub T);

impl<T> fmt::Debug for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SendError").finish_non_exhaustive()
    }
}

impl<T> fmt::Display for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("sending on a closed oneshot channel")
    }
}

impl<T> Error for SendError<T> {}

/// Error returned from [`Receiver::recv`] when the [`Sender`] was dropped without sending a value.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct Disconnected;

impl fmt::Display for Disconnected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("receiving on a closed oneshot channel")
    }
}

impl Error for Disconnected {}

/// Error returned from [`Receiver::try_recv`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum TryRecvError {
    /// No value has been sent yet, and the [`Sender`] is still alive.
    Empty,
    /// The [`Sender`] was dropped without sending a value (or the value was already taken).
    Disconnected,
}

impl fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("receiving on an empty oneshot channel"),
            Self::Disconnected => f.write_str("receiving on a closed oneshot channel"),
        }
    }
}

impl Error for TryRecvError {}

/// Error returned from [`Receiver::recv_for`] and, on Fuchsia, `Receiver::recv_until`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RecvTimeoutError {
    /// The timeout or deadline elapsed before a value was sent or the [`Sender`] dropped.
    Timeout,
    /// The [`Sender`] was dropped without sending a value (or the value was already taken).
    Disconnected,
}

impl fmt::Display for RecvTimeoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("timed out waiting on oneshot channel"),
            Self::Disconnected => f.write_str("receiving on a closed oneshot channel"),
        }
    }
}

impl Error for RecvTimeoutError {}

/// Stack-pinnable storage for a synchronous oneshot channel.
///
/// Construct with [`Oneshot::new`], pin on the stack with [`std::pin::pin!`], and call
/// [`Oneshot::split`] to obtain a `(Sender<T>, Receiver<'_, T>)` pair without heap allocation.
///
/// # Blocking on Drop, Timeouts, & Deadlock Considerations
///
/// Once [`Oneshot::split`] has been called, `<Oneshot<T> as Drop>::drop` blocks without a timeout
/// until the paired [`Sender`] (or [`ClaimedSender`]) has either sent a value or been dropped,
/// ensuring the stack allocation can never be invalidated while referenced. Consequently:
///
/// - **Timeouts and early return**: If [`Receiver::recv_for`], `Receiver::recv_until`, or
///   [`Receiver::try_recv`] returns a timeout or [`TryRecvError::Empty`] and the caller then exits
///   the scope where `Oneshot` is pinned while the [`Sender`] is still alive, `Oneshot::drop`
///   **will still block** waiting for the [`Sender`] to finish. To abandon a potentially slow or
///   stuck producer on timeout and return early, use heap-allocated [`channel`] instead.
/// - **Same-thread drop**: Dropping a split `Oneshot` on the same thread that still holds its
///   uncompleted [`Sender`] or [`ClaimedSender`] (for example when `Sender` is declared in an outer
///   scope on the same thread) will deadlock.
/// - **Leaked sender**: Leaking the paired [`Sender`] or [`ClaimedSender`] via [`std::mem::forget`]
///   will cause `Oneshot::drop` to block forever.
pub struct Oneshot<T> {
    inner: Inner<T>,
    /// Load-bearing for both the [`Pin`] drop guarantee and Stacked/Tree Borrows aliasing: marking
    /// `Oneshot<T>: !Unpin` suppresses unique (`noalias`) retagging of `&mut self` in `Drop::drop`
    /// and `Pin<Box<Oneshot<T>>>` moves while `Sender` holds a raw pointer to `self.inner`.
    _pinned: PhantomPinned,
}

impl<T> Oneshot<T> {
    /// Creates a new unsplit `Oneshot` ready to be pinned and split via [`Oneshot::split`].
    #[must_use]
    #[inline]
    pub fn new() -> Self {
        Self { inner: Inner::new(STATE_UNSPLIT), _pinned: PhantomPinned }
    }

    /// Splits this pinned `Oneshot` into a [`Sender`] and [`Receiver`] pair.
    ///
    /// Once split, dropping `self` will block until the returned [`Sender`] (or a
    /// [`ClaimedSender`] derived from it) has either sent a value or been dropped, even if the
    /// [`Receiver`] was dropped early after [`Receiver::recv_for`] or `Receiver::recv_until` timed
    /// out.
    ///
    /// # Panics
    ///
    /// Panics if `split` has already been called on `self`.
    #[must_use]
    #[inline]
    pub fn split(self: Pin<&mut Self>) -> (Sender<T>, Receiver<'_, T>) {
        let this = self.into_ref().get_ref();
        let prev = this.inner.header.state.load(Ordering::Relaxed);
        assert_eq!(prev, STATE_UNSPLIT, "Oneshot::split called more than once");
        this.inner.header.state.store(BIT_INITIALIZED, Ordering::Relaxed);
        let ptr = NonNull::from(&this.inner);
        (Sender { inner: ptr }, Receiver { inner: ptr, _marker: PhantomData })
    }
}

impl<T> Default for Oneshot<T> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<T> fmt::Debug for Oneshot<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.header.state.load(Ordering::Relaxed);
        f.debug_struct("Oneshot")
            .field("split", &((state & BIT_INITIALIZED) != 0))
            .field("done", &((state & BIT_TX_DONE) != 0))
            .finish()
    }
}

impl<T> Drop for Oneshot<T> {
    #[inline]
    fn drop(&mut self) {
        let state = self.inner.header.state.load(Ordering::Acquire);
        if state == STATE_UNSPLIT {
            // `Oneshot::split` was never called, so no `Sender` or `Receiver` exists.
            return;
        }
        if (state & BIT_TX_DONE) == 0 {
            // `Receiver<'a, T>` was dropped (or forgotten) before `Sender` finished. Because
            // `Sender<T>` has no lifetime tying it to this stack frame, we must block here until
            // `Sender` sets `BIT_TX_DONE` so it cannot access dangling stack memory.
            let guard = AbortOnUnwind;
            self.inner.header.wait_slow();
            guard.disarm();
        }
        // Re-load with `Acquire` to synchronize with `Sender`'s write to `self.inner.value` in case
        // `Sender::send` completed before (or raced with) `Receiver::drop` without `Receiver`
        // reading the value.
        let final_state = self.inner.header.state.load(Ordering::Acquire);
        if (final_state & BIT_SENT) != 0 && (final_state & BIT_TAKEN) == 0 {
            // SAFETY: `Sender` has completed (`BIT_TX_DONE`), wrote an initialized `T`
            // (`BIT_SENT`), and `Receiver` is already gone (since `&mut self` requires the `'a`
            // borrow of `Receiver<'a, T>` to have ended) without taking the value (`!BIT_TAKEN`).
            unsafe {
                self.inner.drop_value_in_place();
            }
        }
        self.inner.header.liveness.record_deallocation();
    }
}

/// The sending half of a oneshot channel.
///
/// Created by [`Oneshot::split`] or [`channel`]. If dropped without calling [`Sender::send`], the
/// paired [`Receiver`] wakes and observes [`Disconnected`].
pub struct Sender<T> {
    /// Invariant in `T` through `Inner<T>`'s `UnsafeCell<MaybeUninit<T>>` (required so a
    /// `Sender<&'static U>` cannot be coerced into sending a shorter-lived borrow) while keeping
    /// `Sender<T>: Unpin` regardless of whether `T: Unpin`.
    inner: NonNull<Inner<T>>,
}

// SAFETY: `Sender<T>` uniquely owns the producer side of `Inner<T>` and transfers `T` across
// threads with `Release`/`Acquire` synchronization, which is sound whenever `T: Send`.
unsafe impl<T: Send> Send for Sender<T> {}

// SAFETY: Shared references (`&Sender<T>`) only permit `is_closed` and `Debug::fmt`, which perform
// atomic loads on `Header::state` without accessing `Inner::value`; `send` and `claim` consume
// `Sender<T>` by value.
unsafe impl<T: Send> Sync for Sender<T> {}

impl<T> Sender<T> {
    /// Sends `value` to the paired [`Receiver`], waking it if blocked.
    ///
    /// Returns `Err(SendError(value))` if the [`Receiver`] was already dropped before `send` ran.
    #[inline]
    pub fn send(self, value: T) -> Result<(), SendError<T>> {
        let this = ManuallyDrop::new(self);
        // SAFETY: `this` is wrapped in `ManuallyDrop`, so `complete_tx` is called once for this
        // `Sender` and consumes its producer ownership.
        unsafe { complete_tx(this.inner, Some(value)) }
    }

    /// Claims ownership of this sender on the calling thread for priority inheritance.
    ///
    /// On Fuchsia, any [`Receiver`] currently blocked (or subsequently blocking) on this channel
    /// assigns futex ownership to the calling thread until [`ClaimedSender::send`] is called or
    /// the returned [`ClaimedSender`] is dropped. On non-Fuchsia host targets, this is a no-op
    /// that still returns a `!Send` [`ClaimedSender`].
    #[must_use]
    #[inline]
    pub fn claim(self) -> ClaimedSender<T> {
        // SAFETY: `self.inner` is valid for the lifetime of `Sender<T>` prior to `BIT_TX_DONE`.
        let header = unsafe { &self.inner.as_ref().header };
        header.liveness.record_sender_access();
        header.claim();
        header.liveness.record_sender_access();
        ClaimedSender { sender: self, _not_send: PhantomData }
    }

    /// Returns `true` if the paired [`Receiver`] has been dropped.
    #[inline]
    pub fn is_closed(&self) -> bool {
        // SAFETY: `self.inner` is valid for the lifetime of `Sender<T>` prior to `BIT_TX_DONE`.
        unsafe { self.inner.as_ref().header.is_closed() }
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender").field("is_closed", &self.is_closed()).finish()
    }
}

impl<T> Drop for Sender<T> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: Called once in `Drop::drop` when `Sender::send` was not called.
        let _ = unsafe { complete_tx(self.inner, None) };
    }
}

/// A [`Sender`] bound to the calling thread by [`Sender::claim`] for priority inheritance.
///
/// This type is `!Send` and `!Sync` because Zircon futex priority inheritance references the
/// claiming thread's handle until the sender completes or is dropped. Note that leaking a
/// `ClaimedSender` via [`std::mem::forget`] and exiting the claiming thread leaves a closed handle
/// in the channel state, which on Fuchsia may trigger `ZX_POL_BAD_HANDLE` if a waiter subsequently
/// blocks on the channel.
pub struct ClaimedSender<T> {
    sender: Sender<T>,
    _not_send: PhantomData<*mut ()>,
}

impl<T> ClaimedSender<T> {
    /// Sends `value` to the paired [`Receiver`], waking it and releasing futex ownership.
    ///
    /// Returns `Err(SendError(value))` if the [`Receiver`] was already dropped before `send` ran.
    #[inline]
    pub fn send(self, value: T) -> Result<(), SendError<T>> {
        self.sender.send(value)
    }

    /// Returns `true` if the paired [`Receiver`] has been dropped.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
}

impl<T> fmt::Debug for ClaimedSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaimedSender").field("is_closed", &self.is_closed()).finish()
    }
}

/// The receiving half of a oneshot channel.
///
/// Created by [`Oneshot::split`] (borrowing the stack-pinned [`Oneshot`] for `'a`) or [`channel`]
/// (`'static`, without requiring `T: 'static`). Calling [`Receiver::recv`] on the same thread that
/// holds the paired uncompleted [`Sender`] or [`ClaimedSender`] will deadlock.
pub struct Receiver<'a, T> {
    inner: NonNull<Inner<T>>,
    /// Ties `'a` mutably to the `Pin<&'a mut Oneshot<T>>` borrow from [`Oneshot::split`] without
    /// adding an implied `T: 'a` bound (so `channel::<&'short U>()` works with `'a = 'static`),
    /// while keeping `Receiver: !Sync`.
    _marker: PhantomData<(&'a mut (), *mut ())>,
}

// SAFETY: `Receiver<'a, T>` uniquely owns the consumer side of `Inner<T>` and receives `T` across
// threads with `Release`/`Acquire` synchronization, which is sound whenever `T: Send`.
unsafe impl<T: Send> Send for Receiver<'_, T> {}

impl<T> Receiver<'_, T> {
    /// Blocks the current thread until a value is sent or the [`Sender`] is dropped.
    #[inline]
    pub fn recv(mut self) -> Result<T, Disconnected> {
        // SAFETY: `self.inner` is valid while `Receiver` is alive.
        let header = unsafe { &self.inner.as_ref().header };
        header.wait();
        self.take_completed_value().ok_or(Disconnected)
    }

    /// Attempts to return a sent value without blocking.
    ///
    /// Note that if this `Receiver` was created from a stack-pinned [`Oneshot::split`] and is
    /// dropped after returning `Err(TryRecvError::Empty)`, dropping the pinned [`Oneshot`] will
    /// still block until the [`Sender`] completes.
    #[inline]
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        // SAFETY: `self.inner` is valid while `Receiver` is alive.
        let header = unsafe { &self.inner.as_ref().header };
        if !header.is_done() {
            return Err(TryRecvError::Empty);
        }
        self.take_completed_value().ok_or(TryRecvError::Disconnected)
    }

    /// Blocks the current thread until a value is sent, the [`Sender`] is dropped, or `timeout`
    /// elapses.
    ///
    /// # Stack-Pinned Channels
    ///
    /// If this `Receiver` was created from a stack-pinned [`Oneshot::split`] and this call returns
    /// `Err(RecvTimeoutError::Timeout)`, dropping the `Receiver` and exiting the scope of the
    /// pinned [`Oneshot`] **will still block without a timeout** in `<Oneshot<T> as Drop>::drop`
    /// until the [`Sender`] sends a value or is dropped. To abandon a slow or hung operation on
    /// timeout and return early while the [`Sender`] remains alive, use a heap-allocated
    /// [`channel`] instead.
    #[inline]
    pub fn recv_for(&mut self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        // SAFETY: `self.inner` is valid while `Receiver` is alive.
        let header = unsafe { &self.inner.as_ref().header };
        if !header.wait_for(timeout) {
            return Err(RecvTimeoutError::Timeout);
        }
        self.take_completed_value().ok_or(RecvTimeoutError::Disconnected)
    }

    /// Blocks the current thread until a value is sent, the [`Sender`] is dropped, or `deadline`
    /// is reached. Available on Fuchsia targets only.
    ///
    /// # Stack-Pinned Channels
    ///
    /// If this `Receiver` was created from a stack-pinned [`Oneshot::split`] and this call returns
    /// `Err(RecvTimeoutError::Timeout)`, dropping the `Receiver` and exiting the scope of the
    /// pinned [`Oneshot`] **will still block without a timeout** in `<Oneshot<T> as Drop>::drop`
    /// until the [`Sender`] sends a value or is dropped. To abandon a slow or hung operation on
    /// timeout and return early while the [`Sender`] remains alive, use a heap-allocated
    /// [`channel`] instead.
    #[cfg(target_os = "fuchsia")]
    #[inline]
    pub fn recv_until(&mut self, deadline: zx::MonotonicInstant) -> Result<T, RecvTimeoutError> {
        // SAFETY: `self.inner` is valid while `Receiver` is alive.
        let header = unsafe { &self.inner.as_ref().header };
        if !header.wait_until(deadline) {
            return Err(RecvTimeoutError::Timeout);
        }
        self.take_completed_value().ok_or(RecvTimeoutError::Disconnected)
    }

    /// Reads the value out of `Inner::value` once `BIT_TX_DONE` has been observed with `Acquire`
    /// ordering. Returns `None` if no value was sent or if the value was already taken.
    #[inline]
    fn take_completed_value(&mut self) -> Option<T> {
        // SAFETY: `self.inner` is valid while `Receiver` is alive.
        let inner = unsafe { self.inner.as_ref() };
        let prev = inner.header.state.fetch_or(BIT_TAKEN, Ordering::AcqRel);
        debug_assert_ne!(prev & BIT_TX_DONE, 0, "take_completed_value called before BIT_TX_DONE");
        if (prev & BIT_SENT) != 0 && (prev & BIT_TAKEN) == 0 {
            // SAFETY: `BIT_TX_DONE` and `BIT_SENT` were observed (`Acquire`), so `Sender` finished
            // writing an initialized `T` to `inner.value`, and `prev & BIT_TAKEN == 0` guarantees
            // we are the sole reader taking ownership of it.
            Some(unsafe { inner.take_value() })
        } else {
            None
        }
    }
}

impl<T> fmt::Debug for Receiver<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: `self.inner` is valid while `Receiver` is alive.
        let state = unsafe { self.inner.as_ref().header.state.load(Ordering::Relaxed) };
        f.debug_struct("Receiver")
            .field("done", &((state & BIT_TX_DONE) != 0))
            .field("taken", &((state & BIT_TAKEN) != 0))
            .finish()
    }
}

impl<T> Drop for Receiver<'_, T> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: Called once in `Drop::drop` while `Receiver`'s borrow or heap ownership is valid.
        unsafe {
            close_rx(self.inner);
        }
    }
}

/// Type-independent synchronization header for [`Inner<T>`].
///
/// Keeping the futex/park state machine out of generic code avoids monomorphizing the slow-path
/// wait and claim logic for every message type `T`.
struct Header {
    /// Channel lifecycle flags, and on Fuchsia the futex on which waiters park before
    /// [`Sender::claim`] is called.
    state: sys::AtomicState,
    /// Separate futex used on Fuchsia once [`Sender::claim`] binds an owning thread handle (`()`
    /// on non-Fuchsia host targets).
    ///
    /// On Fuchsia, we use two `zx_futex_t`s rather than bit-packing into one because
    /// `zx_futex_requeue` requires distinct wake and requeue futex addresses (`ZX_ERR_INVALID_ARGS`
    /// when equal). Keeping a dedicated `claimed` futex lets [`Sender::claim`] atomically move an
    /// already-parked waiter and assign futex ownership in a single syscall with zero context
    /// switches (instead of waking the waiter to re-read the handle and call `zx_futex_wait` a
    /// second time), and keeps channel lifecycle flags orthogonal to the 30 mixed upper bits of
    /// `zx_handle_t`.
    claimed: sys::ClaimedFutex,
    /// Tracks `Header` liveness under Loom to verify that no sender path accesses `Header` after
    /// `BIT_TX_DONE` allows the channel storage to be reclaimed (zero-sized no-op outside Loom).
    liveness: HeaderLiveness,
}

impl Header {
    #[inline]
    fn new(initial_state: i32) -> Self {
        Self {
            state: sys::AtomicState::new(initial_state),
            claimed: sys::new_claimed_futex(),
            liveness: HeaderLiveness::new(),
        }
    }

    #[inline]
    fn is_done(&self) -> bool {
        (self.state.load(Ordering::Acquire) & BIT_TX_DONE) != 0
    }

    #[inline]
    fn is_closed(&self) -> bool {
        (self.state.load(Ordering::Acquire) & BIT_RX_CLOSED) != 0
    }

    #[inline]
    fn wait(&self) {
        if !self.is_done() {
            self.wait_slow();
        }
    }

    #[inline]
    fn wait_for(&self, timeout: Duration) -> bool {
        self.is_done() || self.wait_for_slow(timeout)
    }
}

#[cfg(any(
    target_os = "fuchsia",
    all(any(loom, miri, oneshot_fuchsia_emulation), not(oneshot_host_sys))
))]
mod sys {
    //! Fuchsia futex implementation with priority inheritance via `zx_futex_wait` and
    //! `zx_futex_requeue`.
    //!
    //! # Design: Two Futexes and the `claimed` Tag State Machine
    //!
    //! ## Why two futexes (`Header::state` and `Header::claimed`)?
    //!
    //! 1. Before [`Sender::claim`] is called, no owning thread is known, so a blocked receiver
    //!    parks on `Header::state` with `ZX_HANDLE_INVALID` (setting `BIT_UNCLAIMED_WAITER`).
    //! 2. When a worker thread calls [`Sender::claim`], we want to bind `zx_thread_self()` as the
    //!    futex owner. If a receiver is already sleeping on `Header::state`, `zx_futex_requeue`
    //!    can atomically move the waiter and assign ownership in a single syscall with zero context
    //!    switches, but Zircon requires the wake and requeue futexes to have distinct addresses
    //!    (`ZX_ERR_INVALID_ARGS` when equal).
    //! 3. Zircon handles use a random mixer across bits `[31:2]`, leaving only the low two bits
    //!    (`ZX_HANDLE_FIXED_BITS_MASK = 0b11`) free for tagging. Keeping `Header::claimed` separate
    //!    leaves `Header::state` free for lifecycle flags (`BIT_INITIALIZED`, `BIT_HEAP`,
    //!    `BIT_RX_CLOSED`, `BIT_TAKEN`, `BIT_SENT`, `BIT_TX_DONE`, `BIT_UNCLAIMED_WAITER`,
    //!    `BIT_CLAIMED`).
    //!
    //! ## Encoding of `Header::claimed` (`HANDLE_TAG_MASK = 0b11`)
    //!
    //! Every valid Zircon `zx_handle_t` has its low two bits equal to `0b11`. We use those low two
    //! bits in `Header::claimed` to track four states while preserving bits `[31:2]` of the owning
    //! thread handle:
    //!
    //! - **`CLAIMED_EMPTY` (`0`, tag `0b00`)**: Initial state before `Sender::claim` is called.
    //! - **Uncontested (`owner_handle`, tag `0b11` = `CLAIMED_UNCONTESTED_TAG`)**: `Sender::claim`
    //!   stored the claiming thread's raw `zx_handle_t`, and no waiter has parked on (or been
    //!   requeued onto) `Header::claimed`. If the sender completes while `claimed` still has tag
    //!   `0b11`, no waiter is sleeping on `claimed`, so `zx_futex_wake(&claimed)` is skipped.
    //! - **Contested (`owner_handle & !0b01`, tag `0b10` = `CLAIMED_CONTESTED_TAG`)**: A waiter is
    //!   (or may be) parked on `Header::claimed`. Clearing bit 0 (`CLAIMED_CONTESTED_CLEAR_BIT`)
    //!   marks `claimed` contested while keeping bits `[31:2]` intact:
    //!   - When a waiter arrives *after* `claim()`, it CASes `claimed` from `0b11` to `0b10` and
    //!     calls `zx_futex_wait(&claimed, contested_val, owner_handle, deadline)`.
    //!   - When a waiter arrives *Again* while `claimed` is already `0b10` (for example after a
    //!     `recv_for` timeout followed by another wait, or `Oneshot::drop` after `Receiver` timed
    //!     out and dropped), it reconstructs the original valid handle via
    //!     `owner_handle = claimed_state | 0b01` and passes `claimed_state` (`0b10`) as the
    //!     expected futex value to `zx_futex_wait`.
    //! - **Done (`(owner_handle & !0b11) | 0b01`, tag `0b01` = `CLAIMED_DONE_TAG`)**: Stored via
    //!   `claimed.swap(owner_bits | CLAIMED_DONE_TAG, AcqRel)` when the sender completes
    //!   (`prepare_wake_claimed`). Keeping bits `[31:2]` intact means even if a waiter arrives in
    //!   the brief window after `prepare_wake_claimed` and before `state.fetch_or(BIT_TX_DONE)`, it
    //!   can still reconstruct `owner_handle = claimed_state | 0b11` and assign futex ownership to
    //!   the sender while waiting on `state`. If the previous `claimed` value had tag `0b10`
    //!   (`CLAIMED_CONTESTED_TAG`), `wake_claimed` calls `zx_futex_wake(&claimed, u32::MAX)`, which
    //!   wakes any waiter on `claimed` and clears the kernel's futex owner.
    //!
    //! ## Protocol Walkthrough & Race Analysis
    //!
    //! - **Path A (`claim()` before `wait()`)**:
    //!   1. `claim()` stores `owner_val` (`0b11`) into `claimed` (`Release`), then sets
    //!      `BIT_CLAIMED` in `state` (`Release`). Seeing `BIT_UNCLAIMED_WAITER == 0`, it returns
    //!      without making any syscall.
    //!   2. `wait_until_slow()` loads `state` (`Acquire`), sees `BIT_CLAIMED`, loads `claimed`
    //!      (`0b11`), CASes `claimed` to `0b10`, and calls `zx_futex_wait(&claimed, ...)`.
    //!   3. If the sender completes concurrently before `zx_futex_wait` enters the kernel,
    //!      `claimed` already has `CLAIMED_DONE_TAG` (`0b01`), so `zx_futex_wait` immediately
    //!      returns `ZX_ERR_BAD_STATE`.
    //!
    //! - **Path B (`wait()` before `claim()` -- requeue path)**:
    //!   1. `wait_until_slow()` sees `BIT_CLAIMED == 0`, sets `BIT_UNCLAIMED_WAITER` in `state`,
    //!      and calls `zx_futex_wait(&state, wait_state, ZX_HANDLE_INVALID, deadline)`.
    //!   2. `claim()` stores `owner_val` (`0b11`) into `claimed`, then CASes `state` to clear
    //!      `BIT_UNCLAIMED_WAITER` and set `BIT_CLAIMED`.
    //!   3. Seeing `BIT_UNCLAIMED_WAITER` in `prev_state`, `claim()` transitions `claimed` from
    //!      `0b11` to `0b10` (`CLAIMED_CONTESTED_TAG`) and calls
    //!      `zx_futex_requeue(&state, 0, next_state, &claimed, u32::MAX, raw_owner)`:
    //!      - If the waiter is already asleep on `state`, the kernel atomically moves it to
    //!        `claimed` and assigns `raw_owner` as `claimed`'s futex owner.
    //!      - If the waiter has not yet entered `zx_futex_wait(&state, ...)`, its `zx_futex_wait`
    //!        observes `state != wait_state` (`ZX_ERR_BAD_STATE`), loops, sees `BIT_CLAIMED` and
    //!        `claimed` (`0b10`), reconstructs `owner = claimed_state | 0b11`, and waits on
    //!        `claimed`.
    //!      - Note that `claim()` uses `compare_exchange(owner_val, contested_val)` rather than an
    //!        unconditional `store(contested_val)`: if the waiter saw `ZX_ERR_BAD_STATE`, looped,
    //!        timed out, and a *new* waiter or nothing else changed `claimed`, `compare_exchange`
    //!        never clobbers a concurrent transition.
    //!
    //! - **Path C (Sender completion vs. waiter & stack lifetime)**:
    //!   1. `prepare_wake_claimed` swaps `claimed`'s tag to `CLAIMED_DONE_TAG` (`0b01`, preserving
    //!      the upper 30 handle bits) *before* `finish_tx_header` sets `BIT_TX_DONE` in `state`.
    //!   2. Ordering the `claimed` swap before `state.fetch_or(BIT_TX_DONE)` is critical for
    //!      stack-pinned `Oneshot`: once `BIT_TX_DONE` is visible in `state`, the receiver can
    //!      return and deallocate the stack frame immediately, so the sender must not read or write
    //!      `Header::claimed` after setting `BIT_TX_DONE` (`zx_futex_wake` only treats the pointer
    //!      as an opaque virtual-address key).
    //!   3. If a waiter observes `BIT_CLAIMED` in `state` during the brief window after `claimed`
    //!      was tagged `CLAIMED_DONE_TAG` (`0b01`) but before `BIT_TX_DONE` was set in `state`,
    //!      the waiter reconstructs `owner = claimed_state | 0b11` from the preserved upper bits
    //!      and falls through to wait on `state` with `owner` as the futex owner. Then either
    //!      `state.fetch_or(BIT_TX_DONE)` causes `zx_futex_wait(&state, ...)` to return
    //!      `ZX_ERR_BAD_STATE`, or `finish_tx_header` observes `BIT_UNCLAIMED_WAITER` in
    //!      `prev_state` and wakes it via `wake_state` (releasing futex ownership on `state`).

    use super::{BIT_TX_DONE, BIT_UNCLAIMED_WAITER, Duration, Header, Ordering};

    #[cfg(target_os = "fuchsia")]
    pub(super) mod pal {
        use std::time::Duration;
        pub(super) use zx::MonotonicInstant as Deadline;
        pub(super) use zx::sys::{
            ZX_ERR_BAD_HANDLE, ZX_ERR_BAD_STATE, ZX_ERR_INVALID_ARGS, ZX_ERR_TIMED_OUT,
            ZX_ERR_WRONG_TYPE, ZX_HANDLE_FIXED_BITS_MASK, ZX_HANDLE_INVALID, ZX_OK,
            zx_futex_requeue, zx_futex_t as Futex, zx_futex_wake, zx_handle_t, zx_status_t,
        };

        unsafe extern "C" {
            pub(crate) fn zx_thread_self() -> zx_handle_t;
        }

        #[inline]
        pub(super) fn deadline_infinite() -> Deadline {
            zx::MonotonicInstant::INFINITE
        }

        #[inline]
        pub(super) fn deadline_after(timeout: Duration) -> Deadline {
            i64::try_from(timeout.as_nanos())
                .map(|nanos| zx::MonotonicInstant::after(zx::MonotonicDuration::from_nanos(nanos)))
                .unwrap_or(zx::MonotonicInstant::INFINITE)
        }

        #[inline]
        pub(super) unsafe fn zx_futex_wait(
            futex: *const Futex,
            expected: i32,
            owner: zx_handle_t,
            deadline: Deadline,
        ) -> zx_status_t {
            // SAFETY: Caller upholds `zx_futex_wait` preconditions.
            unsafe { zx::sys::zx_futex_wait(futex, expected, owner, deadline.into_nanos()) }
        }
    }

    #[cfg(not(target_os = "fuchsia"))]
    pub(super) use super::emulation::fuchsia_pal as pal;

    pub(super) type AtomicState = pal::Futex;
    pub(super) type ClaimedFutex = pal::Futex;

    /// Set when [`Sender::claim`] has published an owner handle in `Header::claimed`.
    pub(super) const BIT_CLAIMED: i32 = 1 << 7;
    /// Initial unclaimed value of `Header::claimed`.
    const CLAIMED_EMPTY: i32 = 0;
    /// Mask for the low two bits (`ZX_HANDLE_FIXED_BITS_MASK`) of a Zircon handle.
    const HANDLE_TAG_MASK: i32 = 0b11;
    /// Low-two-bit tag on `Header::claimed` when [`ClaimedSender`] finishes (`0b01`), while bits
    /// `[31:2]` continue to hold the upper 30 bits of the owner handle.
    const CLAIMED_DONE_TAG: i32 = 0b01;
    /// Low-two-bit tag on `Header::claimed` for an uncontested owner handle (`0b11`).
    const CLAIMED_UNCONTESTED_TAG: i32 = 0b11;
    /// Low-two-bit tag on `Header::claimed` for an owner handle with a parked waiter (`0b10`).
    const CLAIMED_CONTESTED_TAG: i32 = 0b10;
    /// Bit cleared in a valid Zircon handle (`0b11 -> 0b10`) to mark `Header::claimed` contested.
    const CLAIMED_CONTESTED_CLEAR_BIT: i32 = 0b01;

    const _: () = assert!(pal::ZX_HANDLE_FIXED_BITS_MASK == HANDLE_TAG_MASK as u32);

    #[inline]
    pub(super) fn new_claimed_futex() -> ClaimedFutex {
        pal::Futex::new(CLAIMED_EMPTY)
    }

    pub(super) struct ClaimedWake {
        claimed_ptr: *const ClaimedFutex,
        wake: bool,
    }

    /// Transitions `(*header_ptr).claimed`'s tag to `CLAIMED_DONE_TAG` (`0b01`, preserving the
    /// upper 30 handle bits) before `BIT_TX_DONE` is published.
    ///
    /// # Safety
    ///
    /// `header_ptr` must point to a valid `Header` prior to setting `BIT_TX_DONE`.
    #[inline]
    pub(super) unsafe fn prepare_wake_claimed(
        header_ptr: *const Header,
        initial_state: i32,
    ) -> ClaimedWake {
        // SAFETY: `header_ptr` is valid prior to setting `BIT_TX_DONE`. Only `Sender` ever sets
        // `BIT_CLAIMED`, so `initial_state` is authoritative for whether `claim()` was called.
        // We must update `claimed` *before* setting `BIT_TX_DONE` on `state`: once `BIT_TX_DONE`
        // is visible, a waking stack `Oneshot` can immediately pop its stack frame, after which
        // `header_ptr` can no longer be dereferenced.
        unsafe { (*header_ptr).liveness.record_sender_access() };
        let claimed_ptr = unsafe { &raw const (*header_ptr).claimed };
        let wake = if (initial_state & BIT_CLAIMED) != 0 {
            // Waiters only ever mutate the low two tag bits (`HANDLE_TAG_MASK = 0b11`) of `claimed`
            // (`0b11 -> 0b10`), leaving the upper 30 handle bits (`!HANDLE_TAG_MASK`) constant
            // after `claim()`. Preserving those upper 30 bits when swapping the tag to
            // `CLAIMED_DONE_TAG` (`0b01`) ensures that a waiter arriving between this swap and
            // `state.fetch_or(BIT_TX_DONE)` can still reconstruct the owner handle and boost the
            // sender thread while waiting on `state`.
            // SAFETY: `claimed_ptr` is valid prior to `BIT_TX_DONE`.
            let owner_bits = unsafe { (*claimed_ptr).load(Ordering::Relaxed) } & !HANDLE_TAG_MASK;
            // SAFETY: `claimed_ptr` is valid prior to `BIT_TX_DONE`.
            let prev_claimed =
                unsafe { (*claimed_ptr).swap(owner_bits | CLAIMED_DONE_TAG, Ordering::AcqRel) };
            // A `zx_futex_wake` on `claimed` is only needed if a waiter actually transitioned
            // `claimed` to `CLAIMED_CONTESTED_TAG` (`0b10`) via `wait_until_slow` or `claim`
            // requeue. If `prev_claimed` still had `CLAIMED_UNCONTESTED_TAG` (`0b11`), no waiter
            // ever slept on `claimed` or assigned kernel futex ownership.
            (prev_claimed & HANDLE_TAG_MASK) == CLAIMED_CONTESTED_TAG
        } else {
            false
        };
        ClaimedWake { claimed_ptr, wake }
    }

    #[inline]
    pub(super) fn wake_claimed(claimed_wake: ClaimedWake) {
        if claimed_wake.wake {
            // SAFETY: `zx_futex_wake` uses `claimed_ptr` solely as a virtual-address key and has no
            // memory liveness requirements. Waking `u32::MAX` wakes any parked waiter and clears
            // kernel futex ownership of `claimed_ptr`.
            let status = unsafe { pal::zx_futex_wake(claimed_wake.claimed_ptr, u32::MAX) };
            debug_assert_eq!(status, pal::ZX_OK);
        }
    }

    #[inline]
    pub(super) fn wake_state(state_ptr: *const AtomicState) {
        // SAFETY: `zx_futex_wake` uses `state_ptr` solely as a virtual-address key and has no
        // memory liveness requirements.
        let status = unsafe { pal::zx_futex_wake(state_ptr, u32::MAX) };
        debug_assert_eq!(status, pal::ZX_OK);
    }

    impl Header {
        #[cold]
        pub(super) fn claim(&self) {
            // SAFETY: `zx_thread_self` is a thread-safe function returning the calling thread's
            // borrowed `zx_handle_t`.
            let raw_owner = unsafe { pal::zx_thread_self() };
            let owner_val = raw_owner as i32;
            // Valid Zircon handles always have low bits `0b11` (`CLAIMED_UNCONTESTED_TAG`).
            if (owner_val & HANDLE_TAG_MASK) != CLAIMED_UNCONTESTED_TAG {
                return;
            }

            // Step 1: Publish the uncontested owner handle (`0b11`) to `self.claimed` *before*
            // setting `BIT_CLAIMED` in `self.state`. Any waiter that subsequently observes
            // `BIT_CLAIMED` in `self.state` (`Acquire`) is guaranteed to see this handle in
            // `self.claimed` rather than `CLAIMED_EMPTY`.
            self.claimed.store(owner_val, Ordering::Release);

            // Step 2: Set `BIT_CLAIMED` in `self.state` and simultaneously clear
            // `BIT_UNCLAIMED_WAITER`. Clearing `BIT_UNCLAIMED_WAITER` hands wake responsibility
            // for any already-parked waiter over to `self.claimed` (via the requeue below).
            let mut prev_state = self.state.load(Ordering::Relaxed);
            let next_state = loop {
                debug_assert_eq!(prev_state & BIT_CLAIMED, 0, "Sender claimed more than once");
                let next_state = (prev_state & !BIT_UNCLAIMED_WAITER) | BIT_CLAIMED;
                match self.state.compare_exchange_weak(
                    prev_state,
                    next_state,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break next_state,
                    Err(actual) => prev_state = actual,
                }
            };

            // Step 3: If a waiter had already set `BIT_UNCLAIMED_WAITER` on `self.state`, move it
            // from `self.state` onto `self.claimed` and assign `raw_owner` as futex owner.
            if (prev_state & BIT_UNCLAIMED_WAITER) != 0 {
                // Mark `self.claimed` as contested (`0b11 -> 0b10`) before requeuing so that:
                // (a) `prepare_wake_claimed` knows it must call `zx_futex_wake(&self.claimed)` when
                //     the sender completes, and
                // (b) if the waiter had not entered `zx_futex_wait(&self.state)` yet and gets
                //     `ZX_ERR_BAD_STATE`, it sees `CLAIMED_CONTESTED_TAG` (`0b10`) on its retry.
                // We use `compare_exchange` rather than `store` in case a racing waiter already
                // saw `BIT_CLAIMED` and transitioned `self.claimed` itself.
                let contested_val = owner_val & !CLAIMED_CONTESTED_CLEAR_BIT;
                let _ = self.claimed.compare_exchange(
                    owner_val,
                    contested_val,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );

                // `zx_futex_requeue` verifies `*self.state == next_state` (the value Step 2 just
                // stored) under the kernel's futex lock before moving waiters to `self.claimed`
                // with `raw_owner` as owner. `ZX_ERR_BAD_STATE` is benign here: the only
                // concurrent mutation to `self.state` while `Sender` is alive is `close_rx`
                // setting `BIT_RX_CLOSED` after a timed-out `recv_for` / `recv_until`. In that
                // case no thread is sleeping on `self.state` during `Receiver::drop`, and when
                // `Oneshot::drop` subsequently waits, it will observe `BIT_CLAIMED` and wait on
                // `self.claimed` directly.
                // SAFETY: `self.state` and `self.claimed` are distinct, aligned `zx_futex_t`s, and
                // `raw_owner` is the calling thread's valid handle (which cannot be parked on
                // either futex while executing here).
                let status = unsafe {
                    pal::zx_futex_requeue(
                        std::ptr::addr_of!(self.state),
                        0,
                        next_state,
                        std::ptr::addr_of!(self.claimed),
                        u32::MAX,
                        raw_owner,
                    )
                };
                assert!(
                    status == pal::ZX_OK || status == pal::ZX_ERR_BAD_STATE,
                    "unexpected zx_futex_requeue status: {status}",
                );
            }
        }

        #[cold]
        pub(super) fn wait_slow(&self) {
            let completed = self.wait_until_slow(pal::deadline_infinite());
            assert!(completed, "infinite oneshot wait timed out");
        }

        #[inline]
        pub(super) fn wait_for_slow(&self, timeout: Duration) -> bool {
            self.wait_until_slow(pal::deadline_after(timeout))
        }

        #[cfg(target_os = "fuchsia")]
        #[inline]
        pub(super) fn wait_until(&self, deadline: zx::MonotonicInstant) -> bool {
            self.is_done() || self.wait_until_slow(deadline)
        }

        #[cold]
        fn wait_until_slow(&self, deadline: pal::Deadline) -> bool {
            loop {
                let state = self.state.load(Ordering::Acquire);
                if (state & BIT_TX_DONE) != 0 {
                    return true;
                }

                // Fast check for whether `Sender::claim` has published an owning thread handle.
                let mut state_wait_owner = pal::ZX_HANDLE_INVALID;
                if (state & BIT_CLAIMED) != 0 {
                    let claimed_state = self.claimed.load(Ordering::Acquire);
                    // Every post-`claim()` value in `self.claimed` preserves bits `[31:2]` of the
                    // claiming thread's handle; ORing `CLAIMED_UNCONTESTED_TAG` (`0b11`) restores
                    // the valid `zx_handle_t` regardless of whether the tag is `0b11`, `0b10`, or
                    // `0b01` (`CLAIMED_DONE_TAG`).
                    let owner = (claimed_state | CLAIMED_UNCONTESTED_TAG) as pal::zx_handle_t;
                    match claimed_state & HANDLE_TAG_MASK {
                        CLAIMED_UNCONTESTED_TAG => {
                            // `claimed_state` holds the raw `zx_handle_t` (low bits `0b11`).
                            // Clear bit 0 (`0b11 -> 0b10`) to mark `self.claimed` contested before
                            // sleeping so `prepare_wake_claimed` knows to wake `self.claimed`.
                            let contested = claimed_state & !CLAIMED_CONTESTED_CLEAR_BIT;
                            if self
                                .claimed
                                .compare_exchange_weak(
                                    claimed_state,
                                    contested,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                )
                                .is_err()
                            {
                                // `claimed` changed concurrently (e.g. to `CLAIMED_DONE_TAG`);
                                // retry.
                                continue;
                            }
                            if !Self::futex_wait(&self.claimed, contested, owner, deadline) {
                                return self.is_done();
                            }
                            continue;
                        }
                        CLAIMED_CONTESTED_TAG => {
                            // `self.claimed` is already marked contested (`0b10`), either because
                            // `claim()` pre-marked it before `zx_futex_requeue` or because an
                            // earlier timed wait (`recv_for` / `recv_until`) timed out after
                            // setting `CLAIMED_CONTESTED_TAG`.
                            if !Self::futex_wait(&self.claimed, claimed_state, owner, deadline) {
                                return self.is_done();
                            }
                            continue;
                        }
                        _ => {
                            // `CLAIMED_DONE_TAG` (`0b01`): the sender has just executed
                            // `prepare_wake_claimed` and is about to set `BIT_TX_DONE` on
                            // `self.state` in `finish_tx_header`. Fall through to wait on
                            // `self.state` using `owner` so the sender still inherits our priority
                            // if it was preempted between `prepare_wake_claimed` and
                            // `state.fetch_or(BIT_TX_DONE)`.
                            debug_assert_eq!(
                                claimed_state & HANDLE_TAG_MASK,
                                CLAIMED_DONE_TAG,
                                "BIT_CLAIMED observed before the owner handle was published"
                            );
                            state_wait_owner = owner;
                        }
                    }
                }

                // Either `Sender::claim` has not been called yet (`state_wait_owner` is
                // `ZX_HANDLE_INVALID`), or `self.claimed` just reached `CLAIMED_DONE_TAG`
                // (`state_wait_owner` is the sender's thread handle). Advertise
                // `BIT_UNCLAIMED_WAITER` on `self.state` and park.
                let wait_state = state | BIT_UNCLAIMED_WAITER;
                if (state & BIT_UNCLAIMED_WAITER) == 0
                    && self
                        .state
                        .compare_exchange_weak(
                            state,
                            wait_state,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err()
                {
                    continue;
                }

                if !Self::futex_wait(&self.state, wait_state, state_wait_owner, deadline) {
                    return self.is_done();
                }
            }
        }

        fn futex_wait(
            futex: &pal::Futex,
            expected: i32,
            owner: pal::zx_handle_t,
            deadline: pal::Deadline,
        ) -> bool {
            // SAFETY: `futex` is a valid, aligned `Futex`, and the kernel validates `owner` in
            // `zx_futex_wait`.
            let mut status =
                unsafe { pal::zx_futex_wait(std::ptr::from_ref(futex), expected, owner, deadline) };
            if matches!(
                status,
                pal::ZX_ERR_BAD_HANDLE | pal::ZX_ERR_WRONG_TYPE | pal::ZX_ERR_INVALID_ARGS
            ) {
                // This cold path is only reached if:
                // - the calling thread previously called `Sender::claim` on this channel and is
                //   now attempting to wait on the same thread (`ZX_ERR_INVALID_ARGS` because a
                //   thread cannot assign futex ownership to itself), or
                // - safe code leaked a `ClaimedSender` via `mem::forget` and exited the claiming
                //   thread (without `ZX_POL_BAD_HANDLE` terminating the process).
                // Fall back to an ownerless wait rather than panicking.
                // SAFETY: `futex` is a valid, aligned `Futex`.
                status = unsafe {
                    pal::zx_futex_wait(
                        std::ptr::from_ref(futex),
                        expected,
                        pal::ZX_HANDLE_INVALID,
                        deadline,
                    )
                };
            }
            match status {
                pal::ZX_OK | pal::ZX_ERR_BAD_STATE => true,
                pal::ZX_ERR_TIMED_OUT => false,
                other => panic!("unexpected zx_futex_wait status: {other}"),
            }
        }
    }
}

/// Non-Fuchsia platform backend using `parking_lot_core`'s global wait table.
///
/// This host implementation is intentionally much simpler than the Fuchsia backend: it exists for
/// host tools, host-side tests, and cross-platform compatibility rather than latency- or
/// priority-sensitive target workloads. In particular, it provides no priority inheritance
/// (`Sender::claim` is a no-op and `ClaimedFutex` is `()`), and all blocking/waking goes through
/// `parking_lot_core`'s global hash table (`park` / `unpark_all`) on the single `Header::state`
/// word rather than direct per-address futex syscalls.
#[cfg(not(any(
    target_os = "fuchsia",
    all(any(loom, miri, oneshot_fuchsia_emulation), not(oneshot_host_sys))
)))]
mod sys {
    use super::{BIT_TX_DONE, BIT_UNCLAIMED_WAITER, Duration, Header, Ordering};

    #[cfg(not(any(loom, miri)))]
    pub(super) mod pal {
        pub(super) use parking_lot_core::{
            DEFAULT_PARK_TOKEN, DEFAULT_UNPARK_TOKEN, ParkResult, park, unpark_all,
        };
        pub(super) use std::sync::atomic::AtomicI32 as Futex;
        pub(super) type Deadline = Option<std::time::Instant>;

        #[inline]
        pub(super) fn deadline_infinite() -> Deadline {
            None
        }

        #[inline]
        pub(super) fn deadline_after(timeout: std::time::Duration) -> Deadline {
            std::time::Instant::now().checked_add(timeout)
        }
    }

    #[cfg(any(loom, miri))]
    pub(super) use super::emulation::host_pal as pal;

    pub(super) type AtomicState = pal::Futex;
    pub(super) type ClaimedFutex = ();

    #[inline]
    pub(super) const fn new_claimed_futex() -> ClaimedFutex {}

    pub(super) struct ClaimedWake;

    #[inline]
    pub(super) unsafe fn prepare_wake_claimed(
        header_ptr: *const Header,
        _initial_state: i32,
    ) -> ClaimedWake {
        // SAFETY: `header_ptr` is valid prior to setting `BIT_TX_DONE`.
        unsafe { (*header_ptr).liveness.record_sender_access() };
        ClaimedWake
    }

    #[inline]
    pub(super) fn wake_claimed(_claimed_wake: ClaimedWake) {}

    #[inline]
    pub(super) fn wake_state(state_ptr: *const AtomicState) {
        // SAFETY: `unpark_all` uses the integer address solely as a hash-table key and never
        // dereferences `state_ptr`.
        unsafe {
            pal::unpark_all(state_ptr as usize, pal::DEFAULT_UNPARK_TOKEN);
        }
    }

    impl Header {
        #[inline]
        pub(super) fn claim(&self) {
            let () = self.claimed;
        }

        #[cold]
        pub(super) fn wait_slow(&self) {
            let completed = self.wait_with_deadline_slow(pal::deadline_infinite());
            assert!(completed, "infinite oneshot wait timed out");
        }

        #[inline]
        pub(super) fn wait_for_slow(&self, timeout: Duration) -> bool {
            self.wait_with_deadline_slow(pal::deadline_after(timeout))
        }

        #[cold]
        fn wait_with_deadline_slow(&self, deadline: pal::Deadline) -> bool {
            let key = std::ptr::addr_of!(self.state) as usize;
            loop {
                let state = self.state.load(Ordering::Acquire);
                if (state & BIT_TX_DONE) != 0 {
                    return true;
                }
                if (state & BIT_UNCLAIMED_WAITER) == 0
                    && self
                        .state
                        .compare_exchange_weak(
                            state,
                            state | BIT_UNCLAIMED_WAITER,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err()
                {
                    continue;
                }

                // SAFETY: `key` is the address of `self.state`, which remains valid for the
                // duration of `park` (`&self`), and none of the closures call `parking_lot_core`
                // APIs recursively.
                let park_result = unsafe {
                    pal::park(
                        key,
                        || (self.state.load(Ordering::Acquire) & BIT_TX_DONE) == 0,
                        || {},
                        |_, _| {},
                        pal::DEFAULT_PARK_TOKEN,
                        deadline,
                    )
                };
                match park_result {
                    pal::ParkResult::Unparked(token) => {
                        debug_assert_eq!(token, pal::DEFAULT_UNPARK_TOKEN);
                    }
                    pal::ParkResult::Invalid => {}
                    pal::ParkResult::TimedOut => return self.is_done(),
                }
            }
        }
    }
}

struct Inner<T> {
    header: Header,
    value: ValueCell<T>,
}

impl<T> Inner<T> {
    #[inline]
    fn new(initial_state: i32) -> Self {
        Self { header: Header::new(initial_state), value: ValueCell::new_uninit() }
    }

    /// Writes `val` into `self.value`.
    ///
    /// # Safety
    ///
    /// Caller must have exclusive write access to `self.value` prior to setting `BIT_SENT`.
    #[inline]
    unsafe fn write_value(&self, val: T) {
        self.value.with_mut(|ptr| {
            // SAFETY: Caller guarantees exclusive write access to `self.value`.
            unsafe {
                ptr.write(MaybeUninit::new(val));
            }
        });
    }

    /// Reads and takes ownership of the initialized `T` from `self.value`.
    ///
    /// # Safety
    ///
    /// `self.value` must contain an initialized `T` (`BIT_SENT` observed with `Acquire`), and
    /// the caller must have exclusive ownership to take it (`BIT_TAKEN` or final endpoint).
    #[inline]
    unsafe fn take_value(&self) -> T {
        self.value.with_mut(|ptr| {
            // SAFETY: Caller guarantees `self.value` is initialized and exclusively taken once.
            unsafe { (*ptr).assume_init_read() }
        })
    }

    /// Drops the initialized `T` in `self.value` in place.
    ///
    /// # Safety
    ///
    /// `self.value` must contain an initialized, untaken `T`, and the caller must have exclusive
    /// access to `self`.
    #[inline]
    unsafe fn drop_value_in_place(&self) {
        self.value.with_mut(|ptr| {
            // SAFETY: Caller guarantees `self.value` is initialized and exclusively owned.
            unsafe {
                (*ptr).assume_init_drop();
            }
        });
    }
}

/// Publishes producer completion on `header_ptr` and wakes any parked waiter if we are not the
/// final endpoint of a heap-allocated channel.
///
/// Returns `true` if `header_ptr` belongs to a heap-allocated `Inner<T>` whose `Receiver` has
/// already dropped (meaning the caller has exclusive ownership of `Inner<T>` and must free it).
///
/// # Safety
///
/// `header_ptr` must point to a valid `Header` up until `BIT_TX_DONE` is set by this function, and
/// must be called at most once for the unique `Sender`.
#[inline]
unsafe fn finish_tx_header(header_ptr: *const Header, initial_state: i32, sent: bool) -> bool {
    // SAFETY: `header_ptr` is valid prior to setting `BIT_TX_DONE`.
    unsafe { (*header_ptr).liveness.record_sender_access() };
    let state_ptr = unsafe { &raw const (*header_ptr).state };
    // SAFETY: `header_ptr` is valid prior to setting `BIT_TX_DONE`.
    let claimed_wake = unsafe { sys::prepare_wake_claimed(header_ptr, initial_state) };

    let set_bits = if sent { BIT_SENT | BIT_TX_DONE } else { BIT_TX_DONE };

    // Once this `fetch_or` publishes `BIT_TX_DONE`, `header_ptr` must NOT be dereferenced again
    // unless `Receiver` already dropped on a heap channel (`is_last_heap_ref`).
    // SAFETY: `state_ptr` is valid up to and including the atomic `fetch_or` setting `BIT_TX_DONE`.
    let prev_state = unsafe { (*state_ptr).fetch_or(set_bits, Ordering::AcqRel) };

    let is_last_heap_ref = (prev_state & BIT_HEAP) != 0 && (prev_state & BIT_RX_CLOSED) != 0;
    if !is_last_heap_ref {
        // Note: For a stack `Oneshot`, the waiter may already have observed `BIT_TX_DONE` and
        // reclaimed the stack frame before these wake calls run. Both `zx_futex_wake` and
        // `parking_lot_core::unpark_all` treat the address strictly as an opaque wait-queue key
        // without dereferencing memory; if the stack address was already reused for another futex,
        // any spurious wakeup/ownership reset there self-heals when that waiter re-checks its state
        // and re-waits.
        sys::wake_claimed(claimed_wake);
        if (prev_state & BIT_UNCLAIMED_WAITER) != 0 {
            sys::wake_state(state_ptr);
        }
    }
    is_last_heap_ref
}

/// Completes the producer half (`Sender::send` when `value.is_some()`, or `Sender::drop` when
/// `value.is_none()`).
///
/// # Safety
///
/// Must be called at most once for the unique `Sender<T>` associated with `inner`, while `Sender`'s
/// producer ownership of `inner` is still active (`BIT_TX_DONE` not yet set).
#[inline]
unsafe fn complete_tx<T>(inner: NonNull<Inner<T>>, value: Option<T>) -> Result<(), SendError<T>> {
    let raw = inner.as_ptr();
    // SAFETY: `raw` is valid prior to setting `BIT_TX_DONE` (guaranteed by `Oneshot::drop` waiting
    // for `BIT_TX_DONE` on stack channels, and by `Sender`'s heap ownership on heap channels).
    let header_ptr = unsafe { &raw const (*raw).header };
    // SAFETY: `header_ptr` is valid prior to `BIT_TX_DONE`.
    let initial_state = unsafe { (*header_ptr).state.load(Ordering::Acquire) };

    let mut sent = false;
    let mut unreturned = None;
    if let Some(val) = value {
        if (initial_state & BIT_RX_CLOSED) != 0 {
            // Fast path: `Receiver` already dropped before `send`, so don't bother writing `val`
            // into `Inner::value` only to read it back out; return `Err(SendError(val))` directly
            // to caller.
            // Note that we still must call `finish_tx_header` below because a stack-allocated
            // `Oneshot::drop` may be blocked waiting for `BIT_TX_DONE`!
            unreturned = Some(val);
        } else {
            // Write `val` into `Inner::value` before publishing `BIT_SENT | BIT_TX_DONE`.
            // If `Receiver` drops concurrently while we are writing, whichever side runs last
            // drops `val` (`Oneshot::drop` for stack channels, or `close_rx` -> `free_heap_inner`
            // for heap channels).
            // SAFETY: Only `Sender` writes to `value`, at most once, before setting `BIT_SENT`.
            // Readers only access `value` after observing `BIT_SENT` with `Acquire` ordering.
            unsafe {
                (*raw).write_value(val);
            }
            sent = true;
        }
    }

    // SAFETY: `header_ptr` is valid prior to `BIT_TX_DONE` and called once for this `Sender`.
    let is_last_heap_ref = unsafe { finish_tx_header(header_ptr, initial_state, sent) };
    if is_last_heap_ref {
        // `Receiver` already dropped before `BIT_TX_DONE` was set, so `BIT_TAKEN` cannot be set.
        // SAFETY: Both endpoints of this `BIT_HEAP` allocation have finished, and `value` is
        // initialized iff `sent` is true.
        unsafe {
            free_heap_inner(inner, sent);
        }
    }

    match unreturned {
        Some(val) => Err(SendError(val)),
        None => Ok(()),
    }
}

/// Marks the consumer half (`Receiver`) closed and frees `inner` if it is a heap channel whose
/// `Sender` has already completed.
///
/// # Safety
///
/// Must be called at most once for the unique `Receiver` associated with `inner`, while
/// `Receiver`'s borrow or heap ownership is still active.
#[inline]
unsafe fn close_rx<T>(inner: NonNull<Inner<T>>) {
    let raw = inner.as_ptr();
    // SAFETY: `raw` is valid while `Receiver`'s stack borrow or heap ownership is active.
    let state_ptr = unsafe { &raw const (*raw).header.state };
    // SAFETY: `state_ptr` is valid up to and including the `fetch_or` releasing `Receiver`.
    let prev_state = unsafe { (*state_ptr).fetch_or(BIT_RX_CLOSED, Ordering::AcqRel) };

    let is_last_heap_ref = (prev_state & BIT_HEAP) != 0 && (prev_state & BIT_TX_DONE) != 0;
    if is_last_heap_ref {
        let has_unread_value = (prev_state & BIT_SENT) != 0 && (prev_state & BIT_TAKEN) == 0;
        // SAFETY: Both endpoints of this `BIT_HEAP` allocation have finished (`BIT_TX_DONE` was
        // already set), and `has_unread_value` is true iff an initialized `T` remains unread.
        unsafe {
            free_heap_inner(inner, has_unread_value);
        }
    }
}

/// Frees a heap-allocated `Inner<T>` once both endpoints have finished, dropping any unread `T`
/// *after* deallocating the `Box` so a panicking `T::drop` cannot leak the heap allocation.
///
/// # Safety
///
/// `inner` must have been allocated via `Box::into_non_null` in `channel()`, both `Sender` and
/// `Receiver` must have finished with `AcqRel` synchronization, and `has_unread_value` must be
/// `true` iff `inner.as_ptr()`'s `value` holds an initialized, untaken `T`.
#[cold]
unsafe fn free_heap_inner<T>(inner: NonNull<Inner<T>>, has_unread_value: bool) {
    let raw = inner.as_ptr();
    let unread_value = if has_unread_value {
        // SAFETY: Caller guarantees `(*raw).value` holds an initialized, untaken `T` and that we
        // have exclusive ownership of `raw`.
        Some(unsafe { (*raw).take_value() })
    } else {
        None
    };
    // SAFETY: Caller guarantees exclusive ownership of `raw`.
    unsafe {
        (*raw).header.liveness.record_deallocation();
    }
    // SAFETY: `inner` was allocated by `Box::into_non_null` in `channel()`. `Inner<T>` stores
    // `MaybeUninit<T>`, so dropping the `Box` only frees the heap memory without dropping `T`.
    unsafe {
        drop(Box::from_non_null(inner));
    }
    drop(unread_value);
}

/// Loom-aware instrumentation and zero-cost production wrappers.
///
/// Isolates Loom's `UnsafeCell` causal tracking, `Header` deallocation checks, and unwind-abort
/// guards so the main `oneshot` implementation remains free of `#[cfg(loom)]` clutter.
mod loom_support {
    use std::mem::MaybeUninit;

    /// Interior-mutable storage for the channel payload `MaybeUninit<T>`.
    ///
    /// - In production (`#[cfg(not(loom))]`), this wraps `std::cell::UnsafeCell<MaybeUninit<T>>`.
    /// - Under Loom (`#[cfg(loom)]`), this wraps `loom::cell::UnsafeCell<MaybeUninit<T>>`, which
    ///   tracks causal access histories across fibers and panics if `Sender::send` and
    ///   `Receiver::recv` / `drop` ever access the payload concurrently without happens-before
    ///   synchronization.
    pub(super) struct ValueCell<T>(
        #[cfg(not(loom))] std::cell::UnsafeCell<MaybeUninit<T>>,
        #[cfg(loom)] loom::cell::UnsafeCell<MaybeUninit<T>>,
    );

    impl<T> ValueCell<T> {
        #[inline]
        pub(super) fn new_uninit() -> Self {
            #[cfg(not(loom))]
            {
                Self(std::cell::UnsafeCell::new(MaybeUninit::uninit()))
            }
            #[cfg(loom)]
            {
                Self(loom::cell::UnsafeCell::new(MaybeUninit::uninit()))
            }
        }

        /// Runs `f` with a raw mutable pointer to the underlying `MaybeUninit<T>`.
        ///
        /// Under Loom, `with_mut` records a mutable access in Loom's causality tracker, asserting
        /// that no other fiber is concurrently reading or writing the cell and that all prior
        /// accesses happen-before this call.
        #[inline]
        pub(super) fn with_mut<R>(&self, f: impl FnOnce(*mut MaybeUninit<T>) -> R) -> R {
            #[cfg(not(loom))]
            {
                f(self.0.get())
            }
            #[cfg(loom)]
            {
                self.0.with_mut(f)
            }
        }
    }

    /// Tracks whether a `Header` (either in a stack-pinned `Oneshot<T>` or a heap-allocated
    /// `Inner<T>`) is still live, catching use-after-free bugs in `Sender` under Loom.
    ///
    /// Why this exists:
    /// Once `Sender` sets `BIT_TX_DONE` in `finish_tx_header`, a waiting `Oneshot::drop` (for a
    /// stack channel) or `Receiver::drop` (for a heap channel) can immediately observe
    /// `BIT_TX_DONE` and reclaim the `Header`'s memory. Therefore, `Sender` must compute any
    /// addresses it needs from `Header` *before* setting `BIT_TX_DONE` and must never dereference
    /// `header_ptr` afterward.
    ///
    /// - In production (`#[cfg(not(loom))]`), `HeaderLiveness` is a zero-sized no-op (`()`).
    /// - Under Loom (`#[cfg(loom)]`), `HeaderLiveness` wraps a `loom::cell::UnsafeCell<()>` that
    ///   records shared accesses via [`Self::record_sender_access`] and exclusive deallocation via
    ///   [`Self::record_deallocation`]. If `Sender` accesses `Header` concurrently with or after
    ///   `Oneshot::drop` / `free_heap_inner` reclaims it without an `Acquire`/`Release`
    ///   happens-before edge, Loom panics immediately.
    pub(super) struct HeaderLiveness(#[cfg(loom)] loom::cell::UnsafeCell<()>);

    impl HeaderLiveness {
        #[inline]
        pub(super) fn new() -> Self {
            Self(
                #[cfg(loom)]
                loom::cell::UnsafeCell::new(()),
            )
        }

        /// Records that `Sender` is reading or preparing to wake `Header` (`claim`,
        /// `prepare_wake_claimed`, or `finish_tx_header`).
        ///
        /// Zero-cost no-op in production builds. Under Loom, records an immutable access on the
        /// `Header`'s `UnsafeCell<()>` so Loom verifies that this access happens-before the
        /// `Header` is deallocated.
        #[inline]
        pub(super) fn record_sender_access(&self) {
            #[cfg(loom)]
            self.0.with(|_| {});
        }

        /// Records that the `Header` is being reclaimed (`Oneshot::drop` for stack channels or
        /// `free_heap_inner` for heap channels) and must never be accessed again.
        ///
        /// Zero-cost no-op in production builds. Under Loom, records a mutable access on the
        /// `Header`'s `UnsafeCell<()>` so Loom verifies that all prior `record_sender_access`
        /// calls happen-before deallocation.
        #[inline]
        pub(super) fn record_deallocation(&self) {
            #[cfg(loom)]
            self.0.with_mut(|_| {});
        }
    }

    /// Guard used in `Oneshot::drop` while waiting for an live `Sender` to set `BIT_TX_DONE`.
    ///
    /// If `wait_slow()` were ever to unwind while `Sender` is still live, stack frames could be
    /// reclaimed while `Sender` still holds a raw pointer into the stack-allocated `Oneshot<T>`.
    ///
    /// - In production (`#[cfg(not(loom))]`), dropping an active `AbortOnUnwind` calls
    ///   `std::process::abort()`.
    /// - Under Loom (`#[cfg(loom)]`), Loom aborts failing executions by unwinding the fiber stack
    ///   with a panic, so `AbortOnUnwind` is a no-op during unwinding to allow Loom to report test
    ///   failures instead of aborting the test runner process.
    pub(super) struct AbortOnUnwind;

    impl AbortOnUnwind {
        /// Disarms the guard once `wait_slow()` returns normally.
        #[inline]
        pub(super) fn disarm(self) {
            std::mem::forget(self);
        }
    }

    #[cfg(not(loom))]
    impl Drop for AbortOnUnwind {
        fn drop(&mut self) {
            std::process::abort();
        }
    }
}

#[cfg(any(loom, miri, oneshot_fuchsia_emulation))]
#[path = "oneshot_emulation.rs"]
mod emulation;

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Barrier};

    const _: () = {
        const fn assert_send<T: Send>() {}
        const fn assert_unpin<T: Unpin>() {}
        assert_send::<Oneshot<u32>>();
        assert_send::<Sender<u32>>();
        assert_send::<Receiver<'static, u32>>();
        assert_unpin::<Sender<PhantomPinned>>();
        assert_unpin::<ClaimedSender<PhantomPinned>>();
        assert_unpin::<Receiver<'static, PhantomPinned>>();
    };

    struct CountDrops(Arc<AtomicUsize>, u32);

    impl Drop for CountDrops {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn test_channel_send_then_recv() {
        let (tx, rx) = channel();
        assert!(!tx.is_closed());
        assert_eq!(tx.send(123), Ok(()));
        assert_eq!(rx.recv(), Ok(123));
    }

    #[test]
    fn test_channel_recv_then_send() {
        let (tx, rx) = channel();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            assert_eq!(tx.send("message"), Ok(()));
        });
        assert_eq!(rx.recv(), Ok("message"));
        handle.join().unwrap();
    }

    #[test]
    fn test_zst_and_non_static_borrowed_payload() {
        // ZST on stack and heap.
        let mut slot = pin!(Oneshot::<()>::new());
        let (tx, rx) = slot.as_mut().split();
        assert_eq!(tx.send(()), Ok(()));
        assert_eq!(rx.recv(), Ok(()));

        let (tx_heap, rx_heap) = channel::<()>();
        assert_eq!(tx_heap.send(()), Ok(()));
        assert_eq!(rx_heap.recv(), Ok(()));

        // Non-'static `T` over heap `channel()` inside `std::thread::scope`.
        let local_string = String::from("borrowed across scope");
        let borrowed: &str = local_string.as_str();
        std::thread::scope(|s| {
            let (tx_ref, rx_ref) = channel::<&str>();
            s.spawn(move || {
                assert_eq!(tx_ref.send(borrowed), Ok(()));
            });
            assert_eq!(rx_ref.recv(), Ok("borrowed across scope"));
        });
    }

    #[test]
    fn test_stack_oneshot_send_then_recv_and_box_pin_loop() {
        for i in 0..16 {
            let mut slot = pin!(Oneshot::new());
            let (tx, rx) = slot.as_mut().split();
            assert_eq!(tx.send(i), Ok(()));
            assert_eq!(rx.recv(), Ok(i));
        }

        let mut boxed_slot = Box::pin(Oneshot::default());
        let (tx, rx) = boxed_slot.as_mut().split();
        assert_eq!(tx.send(42), Ok(()));
        assert_eq!(rx.recv(), Ok(42));
    }

    #[test]
    fn test_stack_oneshot_recv_then_send_static_sender() {
        let mut slot = pin!(Oneshot::new());
        let (tx, rx) = slot.as_mut().split();
        // `tx` satisfies `'static` even though `slot` lives on this stack frame.
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            assert_eq!(tx.send(String::from("from worker")), Ok(()));
        });
        assert_eq!(rx.recv().as_deref(), Ok("from worker"));
        handle.join().unwrap();
    }

    #[test]
    fn test_stack_oneshot_drop_waits_for_sender() {
        let sender_finished = Arc::new(AtomicBool::new(false));
        let sender_finished_clone = sender_finished.clone();
        let rx_dropped_barrier = Arc::new(Barrier::new(2));
        let rx_dropped_barrier_worker = rx_dropped_barrier.clone();
        let handle;
        {
            let mut slot = pin!(Oneshot::new());
            let (tx, mut rx) = slot.as_mut().split();
            handle = std::thread::spawn(move || {
                rx_dropped_barrier_worker.wait();
                std::thread::sleep(Duration::from_millis(15));
                sender_finished_clone.store(true, Ordering::SeqCst);
                assert_eq!(tx.send(7), Err(SendError(7)));
            });
            assert_eq!(rx.recv_for(Duration::from_millis(2)), Err(RecvTimeoutError::Timeout));
            drop(rx);
            rx_dropped_barrier.wait();
            // Exiting this block drops `slot`, which must wait for `tx` to finish.
        }
        assert!(sender_finished.load(Ordering::SeqCst));
        handle.join().unwrap();
    }

    #[test]
    fn test_sender_dropped_returns_disconnected() {
        let mut slot = pin!(Oneshot::<u32>::new());
        let (tx, mut rx) = slot.as_mut().split();
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            drop(tx);
        });
        assert_eq!(rx.recv_for(Duration::from_secs(5)), Err(RecvTimeoutError::Disconnected));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(rx.recv(), Err(Disconnected));
        handle.join().unwrap();
    }

    #[test]
    fn test_receiver_dropped_send_returns_err() {
        let (tx, rx) = channel::<u64>();
        assert!(!tx.is_closed());
        let claimed = tx.claim();
        assert!(!claimed.is_closed());
        drop(rx);
        assert!(claimed.is_closed());
        assert_eq!(claimed.send(99), Err(SendError(99)));
    }

    #[test]
    fn test_value_dropped_exactly_once_across_all_lifecycle_paths() {
        // 1. Heap: send then recv.
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let (tx, rx) = channel();
            assert!(tx.send(CountDrops(drops.clone(), 1)).is_ok());
            let v = rx.recv().unwrap();
            assert_eq!(v.1, 1);
            assert_eq!(drops.load(Ordering::SeqCst), 0);
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // 2. Heap: send then drop receiver without reading.
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let (tx, rx) = channel();
            assert!(tx.send(CountDrops(drops.clone(), 2)).is_ok());
            assert_eq!(drops.load(Ordering::SeqCst), 0);
            drop(rx);
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // 3. Stack: send then drop receiver without reading.
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let mut slot = pin!(Oneshot::new());
            let (tx, rx) = slot.as_mut().split();
            assert!(tx.send(CountDrops(drops.clone(), 3)).is_ok());
            drop(rx);
            assert_eq!(drops.load(Ordering::SeqCst), 0);
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // 4. Stack: send then `mem::forget(rx)` -- `Oneshot::drop` still drops unread value.
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let mut slot = pin!(Oneshot::new());
            let (tx, rx) = slot.as_mut().split();
            assert!(tx.send(CountDrops(drops.clone(), 4)).is_ok());
            std::mem::forget(rx);
            assert_eq!(drops.load(Ordering::SeqCst), 0);
        }
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // 5. Unsplit `Oneshot` dropped without ever splitting.
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let _slot = Oneshot::<CountDrops>::new();
        }
        assert_eq!(drops.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn test_concurrent_send_vs_receiver_drop_race_drops_value_once() {
        let iters = if cfg!(miri) { 8 } else { 250 };
        for i in 0..iters {
            let drops = Arc::new(AtomicUsize::new(0));
            let barrier = Arc::new(Barrier::new(2));
            let barrier_worker = barrier.clone();
            let (tx, rx) = channel();
            let drops_worker = drops.clone();
            let handle = std::thread::spawn(move || {
                barrier_worker.wait();
                let _ = tx.send(CountDrops(drops_worker, i));
            });
            barrier.wait();
            drop(rx);
            handle.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[cfg(panic = "unwind")]
    #[test]
    fn test_panicking_value_drop_on_heap_channel() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("intentional drop panic");
            }
        }

        let (tx, rx) = channel();
        assert!(tx.send(PanicOnDrop).is_ok());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drop(rx);
        }));
        assert!(result.is_err());
    }

    #[test]
    fn test_same_thread_claim_and_recv_for_timeout_and_duration_max() {
        // Same-thread `claim()` + `recv_for` timeout exercises the self-owner guard.
        let mut slot = pin!(Oneshot::<u32>::new());
        let (tx, mut rx) = slot.as_mut().split();
        let claimed = tx.claim();
        assert_eq!(rx.recv_for(Duration::from_millis(5)), Err(RecvTimeoutError::Timeout));
        assert_eq!(claimed.send(44), Ok(()));
        assert_eq!(rx.recv_for(Duration::MAX), Ok(44));

        // Blocking `recv_for(Duration::MAX)` wakes properly without `i64` duration overflow.
        let (tx2, mut rx2) = channel();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            tx2.send(66).unwrap();
        });
        assert_eq!(rx2.recv_for(Duration::MAX), Ok(66));
        handle.join().unwrap();
    }

    #[test]
    fn test_try_recv_and_recv_for_timeout_then_success_and_formatting() {
        let slot_unsplit = Oneshot::<i32>::new();
        assert!(!format!("{slot_unsplit:?}").is_empty());

        let mut slot = pin!(Oneshot::new());
        let (tx, mut rx) = slot.as_mut().split();
        assert!(!format!("{tx:?}").is_empty());
        assert!(!format!("{rx:?}").is_empty());
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(rx.recv_for(Duration::from_millis(5)), Err(RecvTimeoutError::Timeout));

        let claimed = tx.claim();
        assert!(!format!("{claimed:?}").is_empty());
        assert_eq!(claimed.send(55), Ok(()));
        assert_eq!(rx.recv_for(Duration::from_secs(1)), Ok(55));
        // Once taken, subsequent attempts return `Disconnected`.
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));

        assert!(!format!("{}", SendError(1)).is_empty());
        assert!(!format!("{:?}", SendError(|| {})).is_empty());
        assert!(!format!("{}", Disconnected).is_empty());
        assert!(!format!("{}", TryRecvError::Empty).is_empty());
        assert!(!format!("{}", TryRecvError::Disconnected).is_empty());
        assert!(!format!("{}", RecvTimeoutError::Timeout).is_empty());
        assert!(!format!("{}", RecvTimeoutError::Disconnected).is_empty());
    }

    #[test]
    #[should_panic(expected = "Oneshot::split called more than once")]
    fn test_split_twice_panics() {
        let mut slot = pin!(Oneshot::<u32>::new());
        let (tx1, rx1) = slot.as_mut().split();
        drop(rx1);
        drop(tx1);
        let _ = slot.as_mut().split();
    }

    #[cfg(any(
        target_os = "fuchsia",
        all(any(miri, oneshot_fuchsia_emulation), not(oneshot_host_sys))
    ))]
    mod fuchsia_pi_tests {
        use super::*;

        #[cfg(target_os = "fuchsia")]
        type OwnerId = zx::Koid;
        #[cfg(not(target_os = "fuchsia"))]
        type OwnerId = sys::pal::zx_handle_t;

        #[cfg(target_os = "fuchsia")]
        type WaiterToken = zx::Thread;
        #[cfg(not(target_os = "fuchsia"))]
        type WaiterToken = ();

        #[cfg(target_os = "fuchsia")]
        fn current_thread_unowned() -> zx::Unowned<'static, zx::Thread> {
            // SAFETY: `zx_thread_self` returns the valid handle for the calling thread, which stays
            // valid for the lifetime of the thread.
            unsafe { zx::Unowned::from_raw_handle(sys::pal::zx_thread_self()) }
        }

        #[cfg(target_os = "fuchsia")]
        fn current_thread_owner_id() -> OwnerId {
            current_thread_unowned().koid().unwrap()
        }

        #[cfg(not(target_os = "fuchsia"))]
        fn current_thread_owner_id() -> OwnerId {
            // SAFETY: `zx_thread_self` is always safe to call.
            unsafe { sys::pal::zx_thread_self() }
        }

        #[cfg(target_os = "fuchsia")]
        fn current_waiter_token() -> WaiterToken {
            current_thread_unowned().duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
        }

        #[cfg(not(target_os = "fuchsia"))]
        fn current_waiter_token() -> WaiterToken {}

        #[cfg(target_os = "fuchsia")]
        fn futex_owner(futex: &sys::AtomicState) -> Option<OwnerId> {
            let mut koid = zx::sys::ZX_KOID_INVALID;
            // SAFETY: `futex` and `&mut koid` are valid aligned pointers.
            zx::Status::ok(unsafe {
                zx::sys::zx_futex_get_owner(std::ptr::addr_of!(*futex), &mut koid)
            })
            .unwrap();
            (koid != zx::sys::ZX_KOID_INVALID).then_some(zx::Koid::from_raw(koid))
        }

        #[cfg(not(target_os = "fuchsia"))]
        fn futex_owner(futex: &sys::AtomicState) -> Option<OwnerId> {
            sys::pal::futex_owner_handle(futex)
        }

        #[cfg(target_os = "fuchsia")]
        fn wait_until_blocked_on_futex(thread: &WaiterToken, _futex: &sys::AtomicState) {
            let deadline = zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(10));
            loop {
                let info = thread.info().unwrap();
                if info.state == zx::ThreadState::Blocked(zx::ThreadBlockType::Futex) {
                    return;
                }
                assert!(
                    zx::MonotonicInstant::get() < deadline,
                    "timed out waiting for thread to block on futex; state={:?}",
                    info.state,
                );
                std::thread::yield_now();
            }
        }

        #[cfg(not(target_os = "fuchsia"))]
        fn wait_until_blocked_on_futex(_token: &WaiterToken, futex: &sys::AtomicState) {
            let start = std::time::Instant::now();
            while !sys::pal::futex_has_waiters(futex) {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "timed out waiting for thread to block on futex"
                );
                std::thread::yield_now();
            }
        }

        fn wait_until_futex_owner(futex: &sys::AtomicState, expected: OwnerId) {
            let start = std::time::Instant::now();
            loop {
                if futex_owner(futex) == Some(expected) {
                    return;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "timed out waiting for futex owner {expected:?}; actual={:?}",
                    futex_owner(futex),
                );
                std::thread::yield_now();
            }
        }

        #[derive(Clone, Copy)]
        struct SendInnerPtr(*const Inner<i32>);
        // SAFETY: Used in tests to inspect `Header` atomics while `Inner<i32>` is pinned and live.
        unsafe impl Send for SendInnerPtr {}
        unsafe impl Sync for SendInnerPtr {}

        impl SendInnerPtr {
            unsafe fn as_ref<'a>(self) -> &'a Inner<i32> {
                // SAFETY: Caller guarantees `self.0` is live for `'a`.
                unsafe { &*self.0 }
            }
        }

        #[cfg(target_os = "fuchsia")]
        #[test]
        fn test_recv_until_deadline() {
            let mut slot = pin!(Oneshot::<u32>::new());
            let (tx, mut rx) = slot.as_mut().split();
            let deadline = zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(5));
            assert_eq!(rx.recv_until(deadline), Err(RecvTimeoutError::Timeout));
            assert_eq!(tx.send(88), Ok(()));
            assert_eq!(rx.recv_until(zx::MonotonicInstant::INFINITE_PAST), Ok(88));
        }

        #[test]
        fn test_claim_before_recv_assigns_futex_owner() {
            let mut slot = pin!(Oneshot::new());
            let (tx, rx) = slot.as_mut().split();
            let inner_ptr = SendInnerPtr(tx.inner.as_ptr());

            let claimed_barrier = Arc::new(Barrier::new(2));
            let claimed_barrier_worker = claimed_barrier.clone();
            let release_barrier = Arc::new(Barrier::new(2));
            let release_barrier_worker = release_barrier.clone();

            let (koid_tx, koid_rx) = channel();
            let worker = std::thread::spawn(move || {
                let worker_koid = current_thread_owner_id();
                let claimed = tx.claim();
                koid_tx.send(worker_koid).unwrap();
                claimed_barrier_worker.wait();

                release_barrier_worker.wait();
                claimed.send(777).unwrap();
            });

            let worker_koid = koid_rx.recv().unwrap();
            claimed_barrier.wait();

            std::thread::scope(|s| {
                let waiter = s.spawn(move || rx.recv());

                // SAFETY: `slot` remains pinned on this stack frame until `s` and `worker` join.
                let inner = unsafe { inner_ptr.as_ref() };
                wait_until_futex_owner(&inner.header.claimed, worker_koid);

                release_barrier.wait();
                assert_eq!(waiter.join().unwrap(), Ok(777));
            });

            worker.join().unwrap();
            // SAFETY: `slot` is still live on this stack frame.
            let inner = unsafe { inner_ptr.as_ref() };
            assert_eq!(futex_owner(&inner.header.claimed), None);
        }

        #[test]
        fn test_claim_while_recv_blocked_requeues_and_assigns_futex_owner() {
            let mut slot = pin!(Oneshot::new());
            let (tx, rx) = slot.as_mut().split();
            let inner_ptr = SendInnerPtr(tx.inner.as_ptr());

            std::thread::scope(|s| {
                let (waiter_thread_tx, waiter_thread_rx) = channel();
                let waiter = s.spawn(move || {
                    waiter_thread_tx.send(current_waiter_token()).unwrap();
                    rx.recv()
                });

                let waiter_thread = waiter_thread_rx.recv().unwrap();
                // SAFETY: `slot` remains pinned on this stack frame until `s` joins.
                let inner = unsafe { inner_ptr.as_ref() };
                wait_until_blocked_on_futex(&waiter_thread, &inner.header.state);
                assert_eq!(futex_owner(&inner.header.state), None);
                assert_eq!(futex_owner(&inner.header.claimed), None);

                let worker = std::thread::spawn(move || {
                    let worker_koid = current_thread_owner_id();
                    let claimed = tx.claim();
                    // `zx_futex_requeue` must have atomically transferred the sleeping waiter onto
                    // `inner.header.claimed` with `worker_koid` as the futex owner.
                    // SAFETY: `slot` remains pinned on the parent stack frame until `worker` joins.
                    let inner = unsafe { inner_ptr.as_ref() };
                    assert_eq!(futex_owner(&inner.header.claimed), Some(worker_koid));
                    claimed.send(888).unwrap();
                });

                worker.join().unwrap();
                assert_eq!(waiter.join().unwrap(), Ok(888));
            });

            // SAFETY: `slot` is still live on this stack frame.
            let inner = unsafe { inner_ptr.as_ref() };
            assert_eq!(futex_owner(&inner.header.claimed), None);
        }

        #[test]
        fn test_claimed_sender_drop_wakes_waiter_and_clears_owner() {
            let (tx, rx) = channel::<i32>();
            let inner_ptr = SendInnerPtr(tx.inner.as_ptr());

            let (waiter_thread_tx, waiter_thread_rx) = channel();
            let waiter = std::thread::spawn(move || {
                waiter_thread_tx.send(current_waiter_token()).unwrap();
                rx.recv()
            });

            let waiter_thread = waiter_thread_rx.recv().unwrap();
            // SAFETY: `waiter` still holds its heap `Receiver` ownership.
            let inner = unsafe { inner_ptr.as_ref() };
            wait_until_blocked_on_futex(&waiter_thread, &inner.header.state);

            let worker = std::thread::spawn(move || {
                let worker_koid = current_thread_owner_id();
                let claimed = tx.claim();
                // SAFETY: `waiter` still holds its heap `Receiver` ownership until `claimed` drops.
                let inner = unsafe { inner_ptr.as_ref() };
                assert_eq!(futex_owner(&inner.header.claimed), Some(worker_koid));
                drop(claimed);
            });

            worker.join().unwrap();
            assert_eq!(waiter.join().unwrap(), Err(Disconnected));
        }

        #[test]
        fn test_timeout_then_rewait_preserves_futex_owner() {
            let mut slot = pin!(Oneshot::new());
            let (tx, mut rx) = slot.as_mut().split();
            let inner_ptr = SendInnerPtr(tx.inner.as_ptr());

            let claimed_barrier = Arc::new(Barrier::new(2));
            let claimed_barrier_worker = claimed_barrier.clone();
            let release_barrier = Arc::new(Barrier::new(2));
            let release_barrier_worker = release_barrier.clone();

            let (koid_tx, koid_rx) = channel();
            let worker = std::thread::spawn(move || {
                let worker_koid = current_thread_owner_id();
                let claimed = tx.claim();
                koid_tx.send(worker_koid).unwrap();
                claimed_barrier_worker.wait();

                release_barrier_worker.wait();
                claimed.send(999).unwrap();
            });

            let worker_koid = koid_rx.recv().unwrap();
            claimed_barrier.wait();

            // First wait times out after transitioning `claimed` to `CLAIMED_CONTESTED_TAG`.
            assert_eq!(rx.recv_for(Duration::from_millis(5)), Err(RecvTimeoutError::Timeout));

            // Second wait hits `CLAIMED_CONTESTED_TAG` and must still assign `worker_koid`.
            std::thread::scope(|s| {
                let waiter = s.spawn(move || rx.recv());

                // SAFETY: `slot` remains pinned on this stack frame until `s` and `worker` join.
                let inner = unsafe { inner_ptr.as_ref() };
                wait_until_futex_owner(&inner.header.claimed, worker_koid);

                release_barrier.wait();
                assert_eq!(waiter.join().unwrap(), Ok(999));
            });

            worker.join().unwrap();
        }

        #[test]
        fn test_oneshot_drop_assigns_futex_owner_when_receiver_dropped_early() {
            let release_barrier = Arc::new(Barrier::new(2));
            let release_barrier_worker = release_barrier.clone();

            let (info_tx, info_rx) = channel();
            let dropper = std::thread::spawn(move || {
                let worker;
                {
                    let mut slot = pin!(Oneshot::<i32>::new());
                    let (tx, rx) = slot.as_mut().split();
                    let inner_ptr = SendInnerPtr(tx.inner.as_ptr());
                    drop(rx);

                    let (claimed_tx, claimed_rx) = channel();
                    worker = std::thread::spawn(move || {
                        let worker_koid = current_thread_owner_id();
                        let claimed = tx.claim();
                        claimed_tx.send(worker_koid).unwrap();

                        release_barrier_worker.wait();
                        assert_eq!(claimed.send(111), Err(SendError(111)));
                    });

                    let worker_koid = claimed_rx.recv().unwrap();
                    info_tx.send((inner_ptr, worker_koid)).unwrap();
                    // Exiting this inner block immediately enters `Oneshot::drop`.
                }
                worker.join().unwrap();
            });

            let (inner_ptr, worker_koid) = info_rx.recv().unwrap();

            // SAFETY: `dropper` cannot exit its inner block before `release_barrier` is signaled,
            // so `slot` on `dropper`'s stack remains live and pinned until then.
            let inner = unsafe { inner_ptr.as_ref() };
            wait_until_futex_owner(&inner.header.claimed, worker_koid);

            release_barrier.wait();
            dropper.join().unwrap();
        }
    }
}

/// Exhaustive concurrency permutation tests under Loom (`#[cfg(loom)]`).
///
/// Compiled twice by `BUILD.gn`:
/// - `fuchsia-sync-loom-tests` tests the Fuchsia two-futex PI state machine (`fuchsia_pal`).
/// - `fuchsia-sync-loom-host-tests` (`--cfg=oneshot_host_sys`) tests the host `parking_lot_core`
///   state machine (`host_pal`).
#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug)]
    struct CountDrops(Arc<AtomicUsize>, usize);

    impl Drop for CountDrops {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Verifies all interleavings of `Sender::send` and `Receiver::recv` on a heap channel,
    /// including joint `Box<Inner<T>>` deallocation and single-drop of `T`.
    #[test]
    fn loom_heap_send_and_recv() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let (tx, rx) = channel();
            let drops_tx = drops.clone();
            let worker = loom::thread::spawn(move || {
                tx.send(CountDrops(drops_tx, 42)).unwrap();
            });
            let val = rx.recv().unwrap();
            assert_eq!(val.1, 42);
            drop(val);
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies that dropping a stack `Oneshot` immediately after `Receiver::recv` returns does
    /// not race with `Sender`'s trailing `wake_state` call (`HeaderLiveness` check).
    #[test]
    fn loom_stack_send_and_recv_immediate_drop() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let worker;
            {
                let mut slot = pin!(Oneshot::new());
                let (tx, rx) = slot.as_mut().split();
                let drops_tx = drops.clone();
                worker = loom::thread::spawn(move || {
                    tx.send(CountDrops(drops_tx, 99)).unwrap();
                });
                let val = rx.recv().unwrap();
                assert_eq!(val.1, 99);
                // `slot` drops here immediately after `rx.recv()`, potentially before `worker`
                // executes `wake_state`.
            }
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies all interleavings of `Sender::claim` + `ClaimedSender::send` against
    /// `Receiver::recv`, checking PI boost propagation and that `prepare_wake_claimed` reads
    /// `Header::claimed` before publishing `BIT_TX_DONE`.
    #[test]
    fn loom_claim_and_send_vs_recv() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let worker;
            {
                let mut slot = pin!(Oneshot::new());
                let state_addr = std::ptr::from_ref(&slot.inner.header.state) as usize;
                let claimed_addr = std::ptr::from_ref(&slot.inner.header.claimed) as usize;
                let (tx, rx) = slot.as_mut().split();
                let drops_tx = drops.clone();
                worker = loom::thread::spawn(move || {
                    let owner = unsafe { sys::pal::zx_thread_self() };
                    let claimed = tx.claim();
                    sys::pal::assert_parked_waiters_boost(&[state_addr, claimed_addr], owner);
                    loom::thread::yield_now();
                    sys::pal::assert_parked_waiters_boost(&[state_addr, claimed_addr], owner);
                    claimed.send(CountDrops(drops_tx, 77)).unwrap();
                });
                let val = rx.recv().unwrap();
                assert_eq!(val.1, 77);
                // `slot` drops immediately after `rx.recv()`, testing that
                // `prepare_wake_claimed` never touches `Header::claimed` after publishing
                // `BIT_TX_DONE`.
            }
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies that `Sender::claim` followed by dropping `ClaimedSender` without sending wakes a
    /// blocked `Receiver::recv` with `Err(Disconnected)` and clears futex ownership.
    #[test]
    fn loom_claim_and_drop_vs_recv() {
        loom::model(|| {
            let mut slot = pin!(Oneshot::<usize>::new());
            let state_addr = std::ptr::from_ref(&slot.inner.header.state) as usize;
            let claimed_addr = std::ptr::from_ref(&slot.inner.header.claimed) as usize;
            let (tx, rx) = slot.as_mut().split();
            let worker = loom::thread::spawn(move || {
                let owner = unsafe { sys::pal::zx_thread_self() };
                let claimed = tx.claim();
                sys::pal::assert_parked_waiters_boost(&[state_addr, claimed_addr], owner);
                drop(claimed);
            });
            assert_eq!(rx.recv(), Err(Disconnected));
            worker.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies the race between `Sender::send` and `Receiver::drop` on a heap channel, ensuring
    /// the sent value is dropped exactly once and the heap allocation is freed by the last side.
    #[test]
    fn loom_send_vs_receiver_drop_heap() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let (tx, rx) = channel();
            let drops_tx = drops.clone();
            let worker = loom::thread::spawn(move || {
                let _ = tx.send(CountDrops(drops_tx, 1));
            });
            drop(rx);
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies `ClaimedSender::send` racing against `Receiver::recv_for` timeout followed by
    /// `Receiver::drop` and `Oneshot::drop` (which blocks with PI until `ClaimedSender` finishes).
    #[test]
    fn loom_claim_send_vs_timeout_and_oneshot_drop() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(4);
        builder.check(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let worker;
            {
                let mut slot = pin!(Oneshot::new());
                let state_addr = std::ptr::from_ref(&slot.inner.header.state) as usize;
                let claimed_addr = std::ptr::from_ref(&slot.inner.header.claimed) as usize;
                let (tx, mut rx) = slot.as_mut().split();
                let drops_tx = drops.clone();
                worker = loom::thread::spawn(move || {
                    let owner = unsafe { sys::pal::zx_thread_self() };
                    let claimed = tx.claim();
                    sys::pal::assert_parked_waiters_boost(&[state_addr, claimed_addr], owner);
                    let _ = claimed.send(CountDrops(drops_tx, 55));
                });
                if let Ok(val) = rx.recv_for(Duration::from_millis(1)) {
                    assert_eq!(val.1, 55);
                }
                drop(rx);
                // Exiting this scope drops `slot`, waiting for `claimed` to finish if `rx` timed
                // out and dropping the unread value if `claimed.send` succeeded concurrently.
            }
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies that a timed-out `recv_for` followed by a subsequent `recv()` re-establishes
    /// priority inheritance on `Header::claimed` and wakes cleanly when `ClaimedSender::send`
    /// completes.
    #[test]
    fn loom_timeout_then_rewait_with_claim() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(4);
        builder.check(|| {
            let mut slot = pin!(Oneshot::new());
            let state_addr = std::ptr::from_ref(&slot.inner.header.state) as usize;
            let claimed_addr = std::ptr::from_ref(&slot.inner.header.claimed) as usize;
            let (tx, mut rx) = slot.as_mut().split();
            let worker = loom::thread::spawn(move || {
                let owner = unsafe { sys::pal::zx_thread_self() };
                let claimed = tx.claim();
                sys::pal::assert_parked_waiters_boost(&[state_addr, claimed_addr], owner);
                loom::thread::yield_now();
                sys::pal::assert_parked_waiters_boost(&[state_addr, claimed_addr], owner);
                claimed.send(123usize).unwrap();
            });
            match rx.recv_for(Duration::from_millis(1)) {
                Ok(v) => assert_eq!(v, 123),
                Err(RecvTimeoutError::Timeout) => assert_eq!(rx.recv(), Ok(123)),
                Err(RecvTimeoutError::Disconnected) => panic!("unexpected disconnect"),
            }
            worker.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies that if a stack `Oneshot` completes and its stack address is immediately reused for
    /// a second `Oneshot` before the first `Sender`'s trailing `wake_state` executes, any spurious
    /// wakeup on the recycled address self-heals without losing wakeups or corrupting state.
    #[test]
    fn loom_recycled_stack_address_spurious_wake() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let mut reused_slot = std::mem::MaybeUninit::<Oneshot<usize>>::uninit();
            let w1;
            {
                let slot1 = unsafe {
                    reused_slot.write(Oneshot::new());
                    std::pin::Pin::new_unchecked(reused_slot.assume_init_mut())
                };
                let (tx1, rx1) = slot1.split();
                w1 = loom::thread::spawn(move || {
                    tx1.send(10).unwrap();
                });
                assert_eq!(rx1.recv(), Ok(10));
                unsafe {
                    reused_slot.assume_init_drop();
                }
            }
            let w2;
            {
                let slot2 = unsafe {
                    reused_slot.write(Oneshot::new());
                    std::pin::Pin::new_unchecked(reused_slot.assume_init_mut())
                };
                let (tx2, rx2) = slot2.split();
                w2 = loom::thread::spawn(move || {
                    tx2.send(20).unwrap();
                });
                assert_eq!(rx2.recv(), Ok(20));
                unsafe {
                    reused_slot.assume_init_drop();
                }
            }
            w1.join().unwrap();
            w2.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Same recycled stack-address test as `loom_recycled_stack_address_spurious_wake`, but with
    /// `Sender::claim()` enabled so trailing `wake_claimed` / `wake_state` calls from the first
    /// channel can interleave with `claim()` and `wait_slow()` on the second channel.
    #[test]
    fn loom_recycled_stack_address_with_claim_spurious_wake() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let mut reused_slot = std::mem::MaybeUninit::<Oneshot<usize>>::uninit();
            let w1;
            {
                let slot1 = unsafe {
                    reused_slot.write(Oneshot::new());
                    std::pin::Pin::new_unchecked(reused_slot.assume_init_mut())
                };
                let (tx1, rx1) = slot1.split();
                w1 = loom::thread::spawn(move || {
                    tx1.claim().send(10).unwrap();
                });
                assert_eq!(rx1.recv(), Ok(10));
                unsafe {
                    reused_slot.assume_init_drop();
                }
            }
            let w2;
            {
                let slot2 = unsafe {
                    reused_slot.write(Oneshot::new());
                    std::pin::Pin::new_unchecked(reused_slot.assume_init_mut())
                };
                let (tx2, rx2) = slot2.split();
                w2 = loom::thread::spawn(move || {
                    tx2.claim().send(20).unwrap();
                });
                assert_eq!(rx2.recv(), Ok(20));
                unsafe {
                    reused_slot.assume_init_drop();
                }
            }
            w1.join().unwrap();
            w2.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies `Sender::send` racing with `Receiver::try_recv` + `Receiver::drop` on a heap
    /// channel, ensuring `BIT_TAKEN` and `BIT_RX_CLOSED` never double-drop or leak `T`.
    #[test]
    fn loom_send_then_concurrent_receiver_drop() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let (tx, mut rx) = channel();
            let drops_tx = drops.clone();
            let worker = loom::thread::spawn(move || {
                let _ = tx.send(CountDrops(drops_tx, 7));
            });
            let _ = rx.try_recv();
            drop(rx);
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies `Sender::send` racing with immediate `Receiver::drop` and `Oneshot::drop` on a
    /// stack channel (`Oneshot::drop` waits for `BIT_TX_DONE` and drops any unread value).
    #[test]
    fn loom_send_vs_immediate_receiver_drop_and_oneshot_drop() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let worker;
            {
                let mut slot = pin!(Oneshot::new());
                let (tx, rx) = slot.as_mut().split();
                let drops_tx = drops.clone();
                worker = loom::thread::spawn(move || {
                    let _ = tx.send(CountDrops(drops_tx, 11));
                });
                drop(rx);
            }
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies unclaimed `Sender::send` racing with `Receiver::recv_for` timeout,
    /// `Receiver::drop`, and `Oneshot::drop`.
    #[test]
    fn loom_unclaimed_send_vs_timeout_and_oneshot_drop() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(4);
        builder.check(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let worker;
            {
                let mut slot = pin!(Oneshot::new());
                let (tx, mut rx) = slot.as_mut().split();
                let drops_tx = drops.clone();
                worker = loom::thread::spawn(move || {
                    let _ = tx.send(CountDrops(drops_tx, 66));
                });
                if let Ok(val) = rx.recv_for(Duration::from_millis(1)) {
                    assert_eq!(val.1, 66);
                }
                drop(rx);
            }
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies unclaimed `Receiver::recv_for` timeout followed by blocking `Receiver::recv()`.
    #[test]
    fn loom_unclaimed_timeout_then_rewait() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(4);
        builder.check(|| {
            let mut slot = pin!(Oneshot::new());
            let (tx, mut rx) = slot.as_mut().split();
            let worker = loom::thread::spawn(move || {
                tx.send(456usize).unwrap();
            });
            match rx.recv_for(Duration::from_millis(1)) {
                Ok(v) => assert_eq!(v, 456),
                Err(RecvTimeoutError::Timeout) => assert_eq!(rx.recv(), Ok(456)),
                Err(RecvTimeoutError::Disconnected) => panic!("unexpected disconnect"),
            }
            worker.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies `Sender::claim` + `ClaimedSender::drop` racing with `Receiver::recv_for` timeout
    /// and `Oneshot::drop`.
    #[test]
    fn loom_claim_drop_vs_timeout_and_oneshot_drop() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(4);
        builder.check(|| {
            let worker;
            {
                let mut slot = pin!(Oneshot::<usize>::new());
                let (tx, mut rx) = slot.as_mut().split();
                worker = loom::thread::spawn(move || {
                    let claimed = tx.claim();
                    drop(claimed);
                });
                let _ = rx.recv_for(Duration::from_millis(1));
                drop(rx);
            }
            worker.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies non-blocking `Receiver::try_recv` racing with `Sender::send` followed by a
    /// fallback `Receiver::recv()`.
    #[test]
    fn loom_try_recv_vs_send() {
        loom::model(|| {
            let drops = Arc::new(AtomicUsize::new(0));
            let (tx, mut rx) = channel();
            let drops_tx = drops.clone();
            let worker = loom::thread::spawn(move || {
                tx.send(CountDrops(drops_tx, 88)).unwrap();
            });
            match rx.try_recv() {
                Ok(v) => assert_eq!(v.1, 88),
                Err(TryRecvError::Empty) => assert_eq!(rx.recv().unwrap().1, 88),
                Err(TryRecvError::Disconnected) => panic!("unexpected disconnect"),
            }
            worker.join().unwrap();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies monotonic consistency between `Sender::is_closed() == true` and subsequent
    /// `Sender::send` returning `Err(SendError)`.
    #[test]
    fn loom_is_closed_vs_receiver_drop() {
        loom::model(|| {
            let (tx, rx) = channel::<usize>();
            let worker = loom::thread::spawn(move || {
                let closed = tx.is_closed();
                let res = tx.send(1);
                if closed {
                    assert_eq!(res, Err(SendError(1)));
                }
            });
            drop(rx);
            worker.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies that calling `Sender::claim()` and `Receiver::recv_for` on the *same* thread hits
    /// the self-ownership fallback (`ZX_ERR_INVALID_ARGS` -> `ZX_HANDLE_INVALID`) without
    /// panicking, and still wakes when `ClaimedSender` is sent from another thread.
    #[test]
    fn loom_same_thread_claim_and_wait() {
        loom::model(|| {
            let mut slot = pin!(Oneshot::new());
            let (tx, mut rx) = slot.as_mut().split();
            let claimed = tx.claim();
            assert_eq!(rx.recv_for(Duration::from_millis(1)), Err(RecvTimeoutError::Timeout));
            let worker = loom::thread::spawn(move || {
                claimed.send(321usize).unwrap();
            });
            assert_eq!(rx.recv(), Ok(321));
            worker.join().unwrap();
            sys::pal::assert_clean_futex_table();
        });
    }

    /// Verifies that if safe code leaks a `ClaimedSender` (`mem::forget`) and exits the claiming
    /// thread, a subsequent `Receiver::recv_for` handles `ZX_ERR_BAD_HANDLE` via the ownerless
    /// wait fallback instead of panicking.
    #[test]
    fn loom_leaked_claimed_sender_thread_exit() {
        loom::model(|| {
            let (tx, mut rx) = channel::<usize>();
            let worker = loom::thread::spawn(move || {
                let claimed = tx.claim();
                std::mem::forget(claimed);
            });
            worker.join().unwrap();
            assert_eq!(rx.recv_for(Duration::from_millis(1)), Err(RecvTimeoutError::Timeout));
            std::mem::forget(rx);
            sys::pal::assert_expected_bad_handle_error();
            sys::pal::assert_clean_futex_table();
        });
    }
}
