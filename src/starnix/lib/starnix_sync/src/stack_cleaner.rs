// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Low-frequency epoch-based stack cleaning for long-running blocking waits.
//!
//! Blocking waits in Starnix (`InterruptibleEvent`, `PortEvent`, `ObjectWaiter`) typically pass
//! `zx::MonotonicInstant::INFINITE` and wake up in microseconds or milliseconds. Passing a
//! per-wait finite deadline (such as `now + 5s`) to Zircon syscalls would turn every short sleep
//! into a timed wait, bypassing Zircon's infinite-deadline fast path and contending on the global
//! kernel timer lock.
//!
//! Instead, this module tracks each thread's active wait in a cache-line-aligned thread-local slot
//! and runs a single background sweeper thread that advances a global epoch every
//! [`STACK_CLEAN_INTERVAL`]. Wait entry records the current epoch and target wait primitive in the
//! thread-local slot with no global lock, no allocation, and no clock read; wait exit clears the
//! slot. Every [`STACK_CLEAN_INTERVAL`], the sweeper wakes only threads that have remained blocked
//! across a full epoch and have not yet cleaned their stack during the current wait. Woken threads
//! call `starnix_stack::clean_stack()` on their own stack and return to waiting with their real
//! deadline. When no uncleaned threads are blocked, the sweeper parks indefinitely until a thread
//! enters a new wait.

use crate::interruptible_event::InterruptibleEvent;
use crate::object_waiter::ObjectWaiter;
use crate::port_event::PortEvent;
use crate::{LockDepMutex, StackCleanerRegistryLock};
use std::cell::{Cell, RefCell, UnsafeCell};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Interval between epoch ticks on the global stack-cleaning sweeper.
///
/// A thread that remains continuously blocked across a full interval (between 1x and 2x this
/// duration, or ~1x when waking the sweeper from idle) is woken once to decommit unused stack
/// pages via `starnix_stack::clean_stack()`.
const STACK_CLEAN_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

// `StackCleaner::epoch_and_state` (`AtomicU64`) bit layout (MSB 63 .. LSB 0):
//
//  63..62  61                                                           1   0
// +-------+--------------------------------------------------------------+---+
// |  --   |                     epoch (61 bits, >= 1)                    | P |
// +-------+--------------------------------------------------------------+---+
//     ^     incremented by `EPOCH_INCREMENT` (1 << 1); masked on read      ^
//     |     with `(raw >> 1) & EPOCH_MASK`                                 |
//     +-- unused (masked off on read)   `SWEEPER_PARKED_BIT` (1 << 0) -----+

/// Bit in [`StackCleaner::epoch_and_state`] indicating the sweeper is currently parked.
const SWEEPER_PARKED_BIT: u64 = 1;

/// Increment added to [`StackCleaner::epoch_and_state`] to advance the epoch by 1 without
/// disturbing [`SWEEPER_PARKED_BIT`].
const EPOCH_INCREMENT: u64 = 1 << 1;

// `ThreadSlot::state` (`AtomicU64`) bit layout (MSB 63 .. LSB 0):
//
//  63  62  61  60                                                           0
// +---+---+---+--------------------------------------------------------------+
// | B | R | C |                   blocked_epoch (61 bits)                    |
// +---+---+---+--------------------------------------------------------------+
//   |   |   |   `EPOCH_MASK` ((1 << 61) - 1): 0 = idle; >= 1 = entry epoch
//   |   |   +-- `CLEANED` (1 << 61): waiter consumed request / cleaned stack
//   |   +------ `CLEAN_REQUESTED` (1 << 62): sweeper requested a stack clean
//   +---------- `SWEEPER_BUSY` (1 << 63): sweeper borrows `slot.target`
//
// Key transitions:
// - `enter_wait`: 0 -> `epoch` (waiter)
// - sweep claim CAS: `epoch` (or `epoch | R` on retry) -> `epoch | B | R` (sweeper)
// - `take_clean_requested`: clears `R`, sets `C`, preserves `epoch` and `B` (waiter)
// - sweep release: clears `B` via `fetch_and(!SWEEPER_BUSY)` (sweeper)
// - `exit_wait`: clears `epoch | R | C`, preserves `B` via `fetch_and(SWEEPER_BUSY)` (waiter)

/// Mask for the 61-bit epoch stored in [`ThreadSlot::state`] (bits 0..61).
/// `0` means the thread is not currently waiting; non-zero values are `>= 1`.
const EPOCH_MASK: u64 = (1u64 << 61) - 1;

/// Bit in [`ThreadSlot::state`] set by the waiting thread once it has consumed a clean request and
/// is cleaning (or has cleaned) its stack for the current wait.
const CLEANED: u64 = 1u64 << 61;

/// Bit in [`ThreadSlot::state`] set by the sweeper when requesting a stack clean for the current
/// wait.
const CLEAN_REQUESTED: u64 = 1u64 << 62;

/// Bit in [`ThreadSlot::state`] held by the sweeper while it is reading [`ThreadSlot::target`] and
/// issuing a wake on the wait primitive. The waiting thread must not exit its wait (and potentially
/// drop the wait primitive) while this bit is set.
const SWEEPER_BUSY: u64 = 1u64 << 63;

/// [`StackCleaner::sweeper_futex`] value while the sweeper is active (sleeping between sweeps).
const SWEEPER_FUTEX_RUNNING: i32 = 0;

/// [`StackCleaner::sweeper_futex`] value while the sweeper is parked indefinitely (idle).
const SWEEPER_FUTEX_PARKED: i32 = 1;

/// Type-erased pointer to the wait primitive a thread is currently blocked on.
///
/// Dereferencing any pointer variant is only valid while [`SWEEPER_BUSY`] is held on the owning
/// [`ThreadSlot`], which prevents the waiting thread from returning from its wait call (and thus
/// dropping or resetting the primitive).
#[derive(Clone, Copy)]
enum WakeTarget {
    InterruptibleEvent(*const InterruptibleEvent),
    PortEvent(*const PortEvent),
    ObjectWaiter(*const ObjectWaiter),
    #[cfg(test)]
    TestCallback {
        wake_fn: fn(*const ()),
        context: *const (),
    },
}

// SAFETY: `InterruptibleEvent`, `PortEvent`, and `ObjectWaiter` are `Sync`, and the target
// pointee is guaranteed to remain live for the duration of `SWEEPER_BUSY` (and test callbacks
// follow the same contract).
unsafe impl Send for WakeTarget {}

impl WakeTarget {
    /// Wakes the underlying wait primitive so the blocked thread can clean its stack.
    ///
    /// # Safety
    /// The caller must hold [`SWEEPER_BUSY`] on the [`ThreadSlot`] that published this target,
    /// guaranteeing the pointee remains live and in the same wait call for the duration of `wake`.
    unsafe fn wake(self) {
        match self {
            // SAFETY: Guaranteed live by the `SWEEPER_BUSY` protocol.
            WakeTarget::InterruptibleEvent(ptr) => unsafe { (*ptr).wake_for_stack_clean() },
            // SAFETY: Guaranteed live by the `SWEEPER_BUSY` protocol.
            WakeTarget::PortEvent(ptr) => unsafe { (*ptr).wake_for_stack_clean() },
            // SAFETY: Guaranteed live by the `SWEEPER_BUSY` protocol.
            WakeTarget::ObjectWaiter(ptr) => unsafe { (*ptr).wake_for_stack_clean() },
            #[cfg(test)]
            WakeTarget::TestCallback { wake_fn, context } => wake_fn(context),
        }
    }
}

/// Per-thread slot shared between the owning thread (fast wait entry/exit) and the sweeper thread
/// (rare periodic scans). Aligned to a cache line to prevent false sharing between threads.
#[repr(align(64))]
struct ThreadSlot {
    /// Packed state bitfield: `SWEEPER_BUSY | CLEAN_REQUESTED | CLEANED | blocked_epoch`.
    state: AtomicU64,
    /// Active wait target, written by the owning thread before publishing a non-zero epoch in
    /// `state` and read by the sweeper only while holding `SWEEPER_BUSY`.
    target: UnsafeCell<Option<WakeTarget>>,
    /// Monotonic notification counter used only when the owning thread finishes waiting while
    /// `SWEEPER_BUSY` is still set, so it can block until the sweeper releases `target`.
    sweeper_done_futex: zx::Futex,
}

// SAFETY: `state` and `sweeper_done_futex` are atomic, and access to `target` is strictly
// synchronized via `state`'s `blocked_epoch` and `SWEEPER_BUSY` handshake.
unsafe impl Sync for ThreadSlot {}

impl ThreadSlot {
    fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            target: UnsafeCell::new(None),
            sweeper_done_futex: zx::Futex::new(0),
        }
    }
}

/// Keeps `epoch_and_state` on its own cache line so infrequent registry mutations do not false-share
/// with the read-mostly epoch line read on every blocking wait.
#[repr(align(64))]
struct AlignedEpoch(AtomicU64);

/// Coordinates epoch progression, per-thread wait registration, and periodic stack-clean sweeps.
pub(crate) struct StackCleaner {
    /// Bits 1..62 hold the current epoch (`>= 1`); bit 0 is [`SWEEPER_PARKED_BIT`].
    epoch_and_state: AlignedEpoch,
    /// Futex used by the sweeper thread for timed intervals (`SWEEPER_FUTEX_RUNNING`) and idle
    /// parking (`SWEEPER_FUTEX_PARKED`).
    sweeper_futex: zx::Futex,
    /// Tracks whether the global sweeper thread has been spawned (`true` from construction for
    /// isolated test cleaners, so they never spawn the global sweeper).
    sweeper_started: AtomicBool,
    /// Handle to the sweeper thread running [`Self::run_sweeper_loop`], captured on entry so an
    /// exiting waiter blocking on [`ThreadSlot::sweeper_done_futex`] can PI-boost it.
    sweeper_thread: OnceLock<zx::Thread>,
    /// Duration between sweeper ticks.
    interval: zx::MonotonicDuration,
    /// Registered thread slots. Never locked on the hot wait entry/exit path.
    registry: LockDepMutex<Vec<Arc<ThreadSlot>>, StackCleanerRegistryLock>,
    /// Test-only state and hooks for isolated [`TestStackCleaner`] instances.
    #[cfg(test)]
    test_state: test::TestState,
}

static GLOBAL_STACK_CLEANER: StackCleaner = StackCleaner::new_global();

/// Mirrors `thrd_zx_create_handles_t` in `<zircon/threads.h>`.
#[repr(C)]
struct ThrdZxCreateHandles {
    process: zx::sys::zx_handle_t,
    machine_stack_vmar: zx::sys::zx_handle_t,
    security_stack_vmar: zx::sys::zx_handle_t,
    thread_block_vmar: zx::sys::zx_handle_t,
}

unsafe extern "C" {
    fn thrd_set_zx_create_handles(handles: ThrdZxCreateHandles) -> ThrdZxCreateHandles;
}

/// Spawns a thread inside the root Zircon process (`zx_process_self`) using the root VMAR
/// (`zx_vmar_root_self`), regardless of what creation handles the calling thread inherited via
/// `thrd_set_zx_create_handles` or `thrd_set_zx_process`.
///
/// In Starnix, user-task threads inherit their Linux process's shared child `zx::Process` handle
/// and `ThreadCreateVmars` handles. Spawning the long-lived `starnix-stack-cleaner` thread without
/// resetting creation handles would attach it to whichever Linux process happened to trigger the
/// first blocking wait (typically `init`), preventing that Zircon process from terminating during
/// container shutdown and keeping mappings alive in `ThreadCreateVmars`.
fn spawn_in_root_process<F>(name: &str, f: F) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    // SAFETY: `zx_process_self()` returns the unowned startup handle to the initial root process
    // (unlike `fuchsia_runtime::process_self()`, which returns `thrd_get_zx_process()` and may
    // point to a shared child process). Both `zx_process_self()` and `vmar_root_self()` remain
    // valid for the entire lifetime of the root process.
    let root_process = unsafe { fuchsia_runtime::zx_process_self() };
    let root_vmar = fuchsia_runtime::vmar_root_self().raw_handle();
    let root_handles = ThrdZxCreateHandles {
        process: root_process,
        machine_stack_vmar: root_vmar,
        security_stack_vmar: root_vmar,
        thread_block_vmar: root_vmar,
    };
    // SAFETY: `thrd_set_zx_create_handles` only mutates thread-creation handles for the calling
    // thread, and `_restore_handles` unconditionally restores `previous_handles` on return or
    // unwind.
    let previous_handles = unsafe { thrd_set_zx_create_handles(root_handles) };
    let _restore_handles = scopeguard::guard(previous_handles, |handles| {
        // SAFETY: Restores the calling thread's previous thread-creation handles.
        unsafe {
            thrd_set_zx_create_handles(handles);
        }
    });
    std::thread::Builder::new().name(name.to_string()).spawn(f)
}

/// Owns the current thread's [`ThreadSlot`] registered with [`GLOBAL_STACK_CLEANER`] and removes
/// it from the registry when the thread exits.
struct GlobalRegisteredSlot {
    slot: Arc<ThreadSlot>,
}

impl Drop for GlobalRegisteredSlot {
    fn drop(&mut self) {
        CACHED_GLOBAL_SLOT.set(std::ptr::null());
        GLOBAL_STACK_CLEANER.unregister(&self.slot);
    }
}

thread_local! {
    /// Cached raw pointer to the current thread's [`ThreadSlot`] owned by [`GLOBAL_THREAD_SLOT`].
    ///
    /// `const`-initialized with no destructor so hot-path access compiles to a single TLS load.
    /// Cleared back to null in [`GlobalRegisteredSlot::drop`] before the `Arc<ThreadSlot>` is
    /// dropped.
    static CACHED_GLOBAL_SLOT: Cell<*const ThreadSlot> = const { Cell::new(std::ptr::null()) };

    /// Owns the `Arc<ThreadSlot>` for [`GLOBAL_STACK_CLEANER`] on the current thread.
    static GLOBAL_THREAD_SLOT: RefCell<Option<GlobalRegisteredSlot>> = const { RefCell::new(None) };
}

/// RAII guard representing an active blocking wait registered with a [`StackCleaner`].
///
/// Created and owned exclusively by [`StackCleaner::with_wait`] so callers cannot leak or
/// `std::mem::forget` it before the wait primitive is dropped. While alive, the sweeper may wake
/// the registered wait primitive if the thread stays blocked across a full epoch. Dropping the
/// guard (or finishing it when the closure returns) unregisters the wait and waits for any
/// in-flight sweeper wake to complete before returning.
pub(crate) struct StackCleanGuard<'a> {
    slot: Option<&'a ThreadSlot>,
    cleaner: &'a StackCleaner,
    // `'a` binds to `&'a StackCleaner` (the wait primitive's lifetime is enforced by `with_wait`'s
    // closure scope); `*const ()` makes the guard `!Send + !Sync` because `slot` is backed by
    // thread-local storage on the current thread.
    _marker: PhantomData<*const ()>,
}

impl<'a> StackCleanGuard<'a> {
    /// Returns `true` (at most once per wait) if the sweeper requested a stack clean for this
    /// wait, marking the slot as [`CLEANED`] so subsequent epochs will not wake it again.
    ///
    /// `load_ordering` is used for the initial check of `ThreadSlot::state`:
    /// - Callers whose wake path is already serialized by a kernel wait queue (such as
    ///   `InterruptibleEvent` or `PortEvent` in futex mode) pass `Ordering::Relaxed` on the hot
    ///   path.
    /// - Callers pairing this check with a preceding `Ordering::SeqCst` write or observation of a
    ///   separate target-side atomic `flag` (such as `PortEvent::futex` or
    ///   `PortEvent::has_pending_stack_clean_packet`) must pass `Ordering::SeqCst`. Here the two
    ///   atomics are `ThreadSlot::state` and `flag`: the sweeper sets `CLEAN_REQUESTED` on
    ///   `ThreadSlot::state` (`SeqCst`) before accessing `flag` (`SeqCst`), and the waiter writes
    ///   or observes the updated `flag` (`SeqCst`) before calling this method. `AcqRel` (or
    ///   `Acquire`/`Release`) is not strong enough because no synchronizes-with edge connects the
    ///   sweeper's `ThreadSlot::state` write to the waiter or the waiter's `flag` store to the
    ///   sweeper, so store-load reordering could let the sweeper read the stale `flag` value
    ///   (skipping the wake) while this load reads `CLEAN_REQUESTED == 0` and the waiter blocks.
    ///   With `SeqCst`, all participating operations share a single total order, guaranteeing one
    ///   of:
    ///   a) The sweeper's `SeqCst` access to `flag` follows the `SeqCst` update to `flag`, so the
    ///      sweeper observes the updated `flag` and issues the wake.
    ///   b) The sweeper's `SeqCst` access to `flag` precedes the `SeqCst` update to `flag` (which
    ///      is at or before the waiter's `SeqCst` write or observation of `flag`), so by
    ///      transitivity the sweeper's `CLEAN_REQUESTED` store precedes this `SeqCst` load of
    ///      `ThreadSlot::state`, and this call observes `CLEAN_REQUESTED` (unless already consumed
    ///      earlier in this wait) before the waiter blocks.
    #[inline]
    pub(crate) fn take_clean_requested(&self, load_ordering: Ordering) -> bool {
        let Some(slot) = self.slot else {
            return false;
        };
        if (slot.state.load(load_ordering) & CLEAN_REQUESTED) == 0 {
            return false;
        }
        self.take_clean_requested_slow(slot)
    }

    #[cold]
    #[inline(never)]
    fn take_clean_requested_slow(&self, slot: &ThreadSlot) -> bool {
        let mut state = slot.state.load(Ordering::Acquire);
        loop {
            if (state & CLEAN_REQUESTED) == 0 {
                return false;
            }
            // Clear `CLEAN_REQUESTED` and set `CLEANED`, preserving `blocked_epoch` and
            // `SWEEPER_BUSY`.
            let next = (state & !CLEAN_REQUESTED) | CLEANED;
            match slot.state.compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    #[cfg(test)]
                    self.cleaner.test_state.on_clean();
                    return true;
                }
                Err(current) => state = current,
            }
        }
    }

    /// Ends stack-clean tracking for this wait and returns `true` if a sweeper requested a stack
    /// clean at any point during this wait (even if the wake raced with wait exit).
    #[inline]
    fn finish(self) -> bool {
        let slot = self.slot;
        let cleaner = self.cleaner;
        std::mem::forget(self);
        match slot {
            Some(slot) => exit_wait(slot, cleaner),
            None => false,
        }
    }
}

impl Drop for StackCleanGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            exit_wait(slot, self.cleaner);
        }
    }
}

#[inline]
fn exit_wait(slot: &ThreadSlot, cleaner: &StackCleaner) -> bool {
    // Clear `blocked_epoch`, `CLEANED`, and `CLEAN_REQUESTED`, keeping only `SWEEPER_BUSY` if the
    // sweeper currently holds a borrow on `slot.target`.
    let prev = slot.state.fetch_and(SWEEPER_BUSY, Ordering::AcqRel);
    if (prev & SWEEPER_BUSY) != 0 {
        wait_for_sweeper_done(slot, cleaner.sweeper_thread.get());
    }
    // SAFETY: `slot.state` is now `0` and our `Acquire` (here or in `wait_for_sweeper_done`)
    // synchronizes-with the sweeper's `Release` clear of `SWEEPER_BUSY` (directly, or transitively
    // via `sweeper_done_futex`), so the sweeper cannot read `slot.target` again until we publish a
    // new non-zero epoch.
    unsafe {
        *slot.target.get() = None;
    }
    (prev & (CLEAN_REQUESTED | CLEANED)) != 0
}

#[cold]
#[inline(never)]
fn wait_for_sweeper_done(slot: &ThreadSlot, sweeper_thread: Option<&zx::Thread>) {
    loop {
        // `Acquire` pairs with the sweeper's `Release` `fetch_add(1)` on `sweeper_done_futex`, and
        // the `Acquire` load below pairs with its `Release` clear of `SWEEPER_BUSY`. See the
        // ordering proof in `advance_epoch_and_sweep_with_scratch`.
        let seq = slot.sweeper_done_futex.load(Ordering::Acquire);
        if (slot.state.load(Ordering::Acquire) & SWEEPER_BUSY) == 0 {
            return;
        }
        match slot.sweeper_done_futex.wait(seq, sweeper_thread, zx::MonotonicInstant::INFINITE) {
            Ok(()) | Err(zx::Status::BAD_STATE) => {}
            Err(status) => {
                panic!("Unexpected error from sweeper_done zx_futex_wait: {status}");
            }
        }
    }
}

impl StackCleaner {
    const fn new_global() -> Self {
        Self {
            epoch_and_state: AlignedEpoch(AtomicU64::new(EPOCH_INCREMENT | SWEEPER_PARKED_BIT)),
            sweeper_futex: zx::Futex::new(SWEEPER_FUTEX_PARKED),
            sweeper_started: AtomicBool::new(false),
            sweeper_thread: OnceLock::new(),
            interval: STACK_CLEAN_INTERVAL,
            registry: LockDepMutex::new(Vec::new()),
            #[cfg(test)]
            test_state: test::TestState::new_global(),
        }
    }

    /// Returns the process-global [`StackCleaner`] instance.
    #[inline]
    pub(crate) fn global() -> &'static Self {
        &GLOBAL_STACK_CLEANER
    }

    /// Runs `body` while the current thread is registered as blocked on `event`.
    #[inline]
    pub(crate) fn with_interruptible_event<R>(
        &self,
        event: &InterruptibleEvent,
        body: impl FnOnce(&StackCleanGuard<'_>) -> R,
    ) -> R {
        // SAFETY: `event` is borrowed for the entire duration of `with_wait`, which finishes or
        // drops the guard (waiting for `SWEEPER_BUSY` to clear) before returning or unwinding.
        unsafe { self.with_wait(WakeTarget::InterruptibleEvent(event as *const _), body).0 }
    }

    /// Runs `body` while the current thread is registered as blocked on `event`.
    #[inline]
    pub(crate) fn with_port_event<R>(
        &self,
        event: &PortEvent,
        body: impl FnOnce(&StackCleanGuard<'_>) -> R,
    ) -> R {
        // SAFETY: `event` is borrowed for the entire duration of `with_wait`, which finishes or
        // drops the guard (waiting for `SWEEPER_BUSY` to clear) before returning or unwinding.
        unsafe { self.with_wait(WakeTarget::PortEvent(event as *const _), body).0 }
    }

    /// Runs `body` while the current thread is registered as blocked on `waiter`.
    ///
    /// Returns `(result, clean_requested)`, where `clean_requested` is `true` if a sweeper
    /// requested a stack clean at any point during the wait (even if it raced with exit).
    #[inline]
    pub(crate) fn with_object_waiter<R>(
        &self,
        waiter: &ObjectWaiter,
        body: impl FnOnce(&StackCleanGuard<'_>) -> R,
    ) -> (R, bool) {
        // SAFETY: `waiter` is borrowed for the entire duration of `with_wait`, which finishes or
        // drops the guard (waiting for `SWEEPER_BUSY` to clear) before returning or unwinding.
        unsafe { self.with_wait(WakeTarget::ObjectWaiter(waiter as *const _), body) }
    }

    /// Registers `target` on the current thread's slot for the duration of `body`, guaranteeing
    /// that wait exit completes before returning or unwinding.
    ///
    /// # Safety
    /// Any pointer inside `target` must remain valid to wake via [`WakeTarget::wake`] from the
    /// sweeper thread for the entire duration of `with_wait` (including if `body` unwinds).
    #[inline]
    unsafe fn with_wait<R>(
        &self,
        target: WakeTarget,
        body: impl FnOnce(&StackCleanGuard<'_>) -> R,
    ) -> (R, bool) {
        // SAFETY: `guard` stays on our stack and is either finished below or dropped on unwind
        // before `with_wait` returns, so the pointee remains valid while registered.
        let guard = unsafe { self.enter_wait(target) };
        let result = body(&guard);
        let clean_requested = guard.finish();
        (result, clean_requested)
    }

    /// # Safety
    /// The caller must ensure the returned [`StackCleanGuard`] is dropped or finished (never
    /// leaked via `std::mem::forget`) before any pointer stored in `target` becomes invalid and
    /// before the current thread exits / runs TLS teardown.
    #[inline]
    unsafe fn enter_wait<'a>(&'a self, target: WakeTarget) -> StackCleanGuard<'a> {
        // SAFETY: The returned reference is stored in `StackCleanGuard` (which is `!Send + !Sync`)
        // and the caller guarantees it will not outlive the current thread's stack frame / TLS
        // teardown.
        let Some(slot) = (unsafe { self.current_thread_slot() }) else {
            return StackCleanGuard { slot: None, cleaner: self, _marker: PhantomData };
        };

        let epoch = (self.epoch_and_state.0.load(Ordering::Relaxed) >> 1) & EPOCH_MASK;
        assert_ne!(epoch, 0);
        assert_eq!(
            slot.state.load(Ordering::Relaxed),
            0,
            "nested stack-cleaned waits on the same thread are not supported"
        );

        // SAFETY: `slot` belongs exclusively to the current thread and `slot.state == 0`, so the
        // sweeper cannot read `slot.target` until we publish a non-zero epoch below.
        unsafe {
            *slot.target.get() = Some(target);
        }

        // `SeqCst` publishes `slot.target` (Release) and establishes a Dekker total order with
        // `try_park()`'s `SeqCst` `fetch_or(SWEEPER_PARKED_BIT)` + `SeqCst` load of `slot.state`.
        slot.state.store(epoch, Ordering::SeqCst);
        let guard = StackCleanGuard { slot: Some(slot), cleaner: self, _marker: PhantomData };
        if (self.epoch_and_state.0.load(Ordering::SeqCst) & SWEEPER_PARKED_BIT) != 0 {
            self.wake_sweeper();
        }
        guard
    }

    /// Returns a reference to the current thread's [`ThreadSlot`] registered with `self`, lazily
    /// registering the thread on its first blocking wait. Returns `None` only if called during
    /// thread exit after TLS destruction.
    ///
    /// # Safety
    /// The returned reference is backed by thread-local storage on the calling thread even though
    /// its lifetime is tied to `&self` (which is `'static` for the global cleaner). The caller
    /// must ensure the reference neither leaves the current thread nor survives TLS teardown.
    #[inline]
    unsafe fn current_thread_slot(&self) -> Option<&ThreadSlot> {
        #[cfg(test)]
        if self.test_state.is_isolated() {
            // SAFETY: Upheld by the caller.
            return unsafe { self.test_state.current_thread_slot(self) };
        }

        let ptr = CACHED_GLOBAL_SLOT.get();
        if !ptr.is_null() {
            // SAFETY: `CACHED_GLOBAL_SLOT` is non-null only while `GLOBAL_THREAD_SLOT` owns the
            // `Arc<ThreadSlot>` on the current thread, and `GlobalRegisteredSlot::drop` clears it
            // before dropping the `Arc`. The caller guarantees the reference stays on the current
            // thread and does not survive TLS teardown.
            return Some(unsafe { &*ptr });
        }
        // SAFETY: Upheld by the caller.
        unsafe { self.register_global_thread_slot() }
    }

    /// # Safety
    /// Same contract as [`Self::current_thread_slot`]: the returned reference is backed by the
    /// calling thread's TLS and must neither leave the current thread nor survive TLS teardown.
    #[cold]
    #[inline(never)]
    unsafe fn register_global_thread_slot(&self) -> Option<&ThreadSlot> {
        let ptr = GLOBAL_THREAD_SLOT
            .try_with(|cell| {
                let mut guard = cell.borrow_mut();
                let entry = guard.get_or_insert_with(|| {
                    let slot = Arc::new(ThreadSlot::new());
                    self.register(&slot);
                    GlobalRegisteredSlot { slot }
                });
                let ptr = Arc::as_ptr(&entry.slot);
                CACHED_GLOBAL_SLOT.set(ptr);
                ptr
            })
            .ok()?;
        // SAFETY: `GLOBAL_THREAD_SLOT` now owns `Arc<ThreadSlot>` for the remainder of this
        // thread's execution until TLS teardown, and the caller guarantees the reference stays on
        // the current thread and does not outlive TLS teardown.
        Some(unsafe { &*ptr })
    }

    fn register(&self, slot: &Arc<ThreadSlot>) {
        self.registry.lock().push(Arc::clone(slot));
    }

    fn unregister(&self, slot: &Arc<ThreadSlot>) {
        let mut slots = self.registry.lock();
        if let Some(pos) = slots.iter().position(|entry| Arc::ptr_eq(entry, slot)) {
            slots.swap_remove(pos);
        }
    }

    #[cold]
    #[inline(never)]
    fn wake_sweeper(&self) {
        if !self.sweeper_started.load(Ordering::Acquire)
            && !self.sweeper_started.swap(true, Ordering::AcqRel)
        {
            debug_assert!(std::ptr::eq(self, &GLOBAL_STACK_CLEANER));
            spawn_in_root_process("starnix-stack-cleaner", || {
                GLOBAL_STACK_CLEANER.run_sweeper_loop()
            })
            .expect("failed to spawn starnix-stack-cleaner thread");
        }
        let prev = self.epoch_and_state.0.fetch_and(!SWEEPER_PARKED_BIT, Ordering::AcqRel);
        if (prev & SWEEPER_PARKED_BIT) != 0
            && self
                .sweeper_futex
                .compare_exchange(
                    SWEEPER_FUTEX_PARKED,
                    SWEEPER_FUTEX_RUNNING,
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            self.sweeper_futex.wake_all();
        }
    }

    fn advance_epoch(&self) -> u64 {
        let prev_raw = self.epoch_and_state.0.fetch_add(EPOCH_INCREMENT, Ordering::Relaxed);
        (prev_raw >> 1) & EPOCH_MASK
    }

    /// Advances the global epoch and wakes every registered thread that has remained blocked
    /// across a full epoch without yet cleaning its stack.
    ///
    /// Returns `true` if any registered thread is currently blocked and not yet marked [`CLEANED`].
    fn advance_epoch_and_sweep_with_scratch(&self, scratch: &mut Vec<Arc<ThreadSlot>>) -> bool {
        let prev_epoch = self.advance_epoch();
        #[cfg(test)]
        self.test_state.on_sweep();

        scratch.clear();
        scratch.extend(self.registry.lock().iter().cloned());
        let mut any_uncleaned = false;
        for slot in scratch.iter() {
            let state = slot.state.load(Ordering::Acquire);
            let blocked_epoch = state & EPOCH_MASK;
            if blocked_epoch == 0 || (state & CLEANED) != 0 {
                continue;
            }
            any_uncleaned = true;
            // Only wake threads whose wait started strictly before `prev_epoch`, meaning they have
            // stayed blocked across at least one full `interval`.
            if blocked_epoch < prev_epoch && (state & SWEEPER_BUSY) == 0 {
                let new_state = state | SWEEPER_BUSY | CLEAN_REQUESTED;
                // Use `Ordering::SeqCst` (not `AcqRel`) on success. `Acquire` synchronizes-with
                // `enter_wait`'s `SeqCst` store of `slot.state` so `slot.target` is visible, and
                // `Release` publishes `CLEAN_REQUESTED` and orders against `exit_wait`'s `AcqRel`
                // `fetch_and` on `slot.state`. `SeqCst` additionally enters `slot.state` into the
                // single total order with any subsequent `SeqCst` access to a separate target-side
                // atomic `flag` inside `WakeTarget::wake` (such as a wait-mode transition or
                // wake-coalescing bit) when the waiter performs a `SeqCst` write or observation of
                // `flag` followed by a `SeqCst` load of `slot.state` before blocking.
                // (`InterruptibleEvent` alone serializes wait/wake through Zircon's futex lock
                // without a `SeqCst` `flag`, so `AcqRel` would suffice for it alone.)
                //
                // With `AcqRel`, this write is omitted from the `SeqCst` total order. When no
                // synchronizes-with edge connects the sweeper to the waiter (or a thread updating
                // `flag`), `target.wake` could read the pre-update `flag` (skipping a wake) while
                // the waiter simultaneously reads `CLEAN_REQUESTED == 0` and sleeps. With `SeqCst`,
                // we are guaranteed one of the following orderings in the total order:
                // a) `target.wake`'s `SeqCst` access to `flag` follows the `SeqCst` update to
                //    `flag`, so `target.wake` sees the updated `flag` and ensures a wake is issued.
                // b) `target.wake`'s `SeqCst` access to `flag` precedes the `SeqCst` update to
                //    `flag` (which is at or before the waiter's `SeqCst` observation of `flag`), so
                //    by transitivity this `CLEAN_REQUESTED` store precedes the waiter's `SeqCst`
                //    load of `slot.state`; the waiter sees `CLEAN_REQUESTED` and cleans its stack.
                if slot
                    .state
                    .compare_exchange(state, new_state, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
                {
                    #[cfg(test)]
                    self.test_state.on_wake();
                    // SAFETY: `blocked_epoch != 0` and we hold `SWEEPER_BUSY` (with `SeqCst`
                    // synchronizing-with the waiter's `SeqCst` store after writing `target`). The
                    // waiter cannot exit its wait or overwrite `target` until `SWEEPER_BUSY` is
                    // cleared below.
                    let target = unsafe { (*slot.target.get()).expect("target set while waiting") };
                    // SAFETY: We hold `SWEEPER_BUSY` on `slot`.
                    unsafe {
                        target.wake();
                    }
                    // `Release` (not `SeqCst`) suffices on both RMWs below: clearing `SWEEPER_BUSY`
                    // on `slot.state` and incrementing `sweeper_done_futex` form a release/acquire
                    // message-passing pair with `wait_for_sweeper_done`, not a store-load cycle.
                    //
                    // First, this RMW and `exit_wait`'s `AcqRel` `fetch_and(SWEEPER_BUSY)` operate
                    // on the single atomic `slot.state`, so its modification order gives:
                    // a) This clear precedes `exit_wait`: `exit_wait` sees `SWEEPER_BUSY == 0` and
                    //    its `Acquire` synchronizes-with this `Release`, ordering the `slot.target`
                    //    read and `target.wake()` before clearing `slot.target` and returning.
                    // b) `exit_wait` precedes this clear: `exit_wait` sees `SWEEPER_BUSY != 0`,
                    //    clears `EPOCH_MASK` to 0 (preventing a new sweep claim until wait exit
                    //    returns), and enters `wait_for_sweeper_done`; this clear sees
                    //    `EPOCH_MASK == 0` and increments `sweeper_done_futex` from `k` to `k + 1`
                    //    before `wake_all()`.
                    //
                    // In case (b), `wait_for_sweeper_done` loads `sweeper_done_futex` (`Acquire`)
                    // and then `slot.state` (`Acquire`), yielding one of three outcomes:
                    // 1) It reads `k + 1` (or a later RMW in this release sequence): the `Release`
                    //    `fetch_add(1)` synchronizes-with that `Acquire` load, so clearing
                    //    `SWEEPER_BUSY` happens-before the `slot.state` load; it is guaranteed to
                    //    read `SWEEPER_BUSY == 0` and return after `target.wake()`.
                    // 2) It reads `k` and then `SWEEPER_BUSY == 0`: this `Release` clear
                    //    synchronizes-with the `Acquire` load of `slot.state`, so it returns safely
                    //    after `target.wake()`.
                    // 3) It reads `k` and then `SWEEPER_BUSY != 0`: `sweeper_done_futex.wait(k,
                    //    ...)` serializes against `wake_all()` after the `Release` increment to
                    //    `k + 1`, so it either returns `ZX_ERR_BAD_STATE` or is woken and retries.
                    //
                    // Neither `Release` can be weakened to `Relaxed`: clearing `SWEEPER_BUSY` must
                    // publish `target.wake()`, and incrementing `sweeper_done_futex` must forbid
                    // observing `(k + 1, SWEEPER_BUSY != 0)` (which could block forever in
                    // `wait(k + 1, ...)`).
                    let prev = slot.state.fetch_and(!SWEEPER_BUSY, Ordering::Release);
                    if (prev & EPOCH_MASK) == 0 {
                        slot.sweeper_done_futex.fetch_add(1, Ordering::Release);
                        slot.sweeper_done_futex.wake_all();
                    }
                }
            }
        }
        scratch.clear();
        any_uncleaned
    }

    fn sleep_interval(&self) -> bool {
        let deadline = zx::MonotonicInstant::after(self.interval);
        loop {
            match self.sweeper_futex.wait(SWEEPER_FUTEX_RUNNING, None, deadline) {
                Err(zx::Status::TIMED_OUT) => return true,
                #[cfg(test)]
                Ok(()) | Err(zx::Status::BAD_STATE)
                    if self.test_state.is_shutdown(&self.sweeper_futex) =>
                {
                    return false;
                }
                Ok(()) => {}
                Err(status) => panic!("Unexpected error from sweeper zx_futex_wait: {status}"),
            }
        }
    }

    fn try_park(&self) -> bool {
        if self
            .sweeper_futex
            .compare_exchange(
                SWEEPER_FUTEX_RUNNING,
                SWEEPER_FUTEX_PARKED,
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return true;
        }
        self.epoch_and_state.0.fetch_or(SWEEPER_PARKED_BIT, Ordering::SeqCst);

        // Re-scan after publishing `SWEEPER_PARKED_BIT` to close the Dekker race against threads
        // entering a wait concurrently. `StackCleanerRegistryLock` is terminal and threads cannot
        // publish an epoch before releasing it, so scanning directly under the lock avoids cloning
        // every `Arc<ThreadSlot>`.
        let any_uncleaned = self.registry.lock().iter().any(|slot| {
            let state = slot.state.load(Ordering::SeqCst);
            (state & EPOCH_MASK) != 0 && (state & CLEANED) == 0
        });

        if any_uncleaned {
            self.epoch_and_state.0.fetch_and(!SWEEPER_PARKED_BIT, Ordering::AcqRel);
            let _ = self.sweeper_futex.compare_exchange(
                SWEEPER_FUTEX_PARKED,
                SWEEPER_FUTEX_RUNNING,
                Ordering::Release,
                Ordering::Relaxed,
            );
            return false;
        }
        true
    }

    fn run_sweeper_loop(&self) {
        if let Ok(thread) = fuchsia_runtime::with_thread_self(|thread| {
            thread.duplicate_handle(zx::Rights::SAME_RIGHTS)
        }) {
            let _ = self.sweeper_thread.set(thread);
        }
        let mut scratch: Vec<Arc<ThreadSlot>> = Vec::new();
        loop {
            while self.sweeper_futex.load(Ordering::Acquire) == SWEEPER_FUTEX_PARKED {
                match self.sweeper_futex.wait(
                    SWEEPER_FUTEX_PARKED,
                    None,
                    zx::MonotonicInstant::INFINITE,
                ) {
                    Ok(()) | Err(zx::Status::BAD_STATE) => {}
                    Err(status) => {
                        panic!("Unexpected error from parked sweeper zx_futex_wait: {status}");
                    }
                }
            }
            #[cfg(test)]
            if self.test_state.is_shutdown(&self.sweeper_futex) {
                return;
            }
            // Clear the parked bit in case a delayed wake from an earlier cycle cleared
            // `sweeper_futex` after we set `SWEEPER_PARKED_BIT`.
            self.epoch_and_state.0.fetch_and(!SWEEPER_PARKED_BIT, Ordering::Relaxed);
            // Bump the epoch once upon waking from idle so threads that just entered and triggered
            // the wake are cleaned after one `interval` instead of two.
            self.advance_epoch();

            loop {
                if !self.sleep_interval() {
                    return;
                }
                let any_uncleaned = self.advance_epoch_and_sweep_with_scratch(&mut scratch);
                if !any_uncleaned && self.try_park() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) use test::TestStackCleaner;

#[cfg(test)]
mod test {
    use super::*;
    use crate::{InterruptibleEvent, NotifyKind, ObjectWaiter, PortEvent, PortWaitResult};
    use std::collections::HashMap;
    use std::sync::Weak;
    use std::sync::atomic::AtomicUsize;

    /// [`StackCleaner::sweeper_futex`] value instructing a test sweeper thread to exit.
    const SWEEPER_FUTEX_SHUTDOWN: i32 = 2;

    struct TestRegisteredSlot {
        slot: Arc<ThreadSlot>,
        cleaner: Weak<StackCleaner>,
    }

    impl Drop for TestRegisteredSlot {
        fn drop(&mut self) {
            if let Some(cleaner) = self.cleaner.upgrade() {
                cleaner.unregister(&self.slot);
            }
        }
    }

    thread_local! {
        /// Per-thread slots for isolated [`TestStackCleaner`] instances, keyed by
        /// [`TestState::id`]. Entries stay inserted until thread exit so raw pointers to the
        /// heap-allocated [`ThreadSlot`] remain valid across map growth.
        static TEST_THREAD_SLOTS: RefCell<HashMap<u64, TestRegisteredSlot>> =
            RefCell::new(HashMap::new());
    }

    /// Test-only state and hooks embedded in [`StackCleaner`] for isolated [`TestStackCleaner`]
    /// instances (`id == 0` for `GLOBAL_STACK_CLEANER`).
    pub(super) struct TestState {
        /// Unique identifier (`0` for `GLOBAL_STACK_CLEANER`, non-zero for isolated test
        /// instances).
        id: u64,
        /// Weak self-reference used by isolated test instances for thread-exit deregistration.
        self_weak: Weak<StackCleaner>,
        /// Number of times the sweeper issued a wake on a blocked thread.
        wake_count: AtomicUsize,
        /// Number of times a waiting thread consumed a clean request.
        clean_count: AtomicUsize,
        /// Number of sweep passes executed.
        sweep_count: AtomicUsize,
    }

    impl TestState {
        pub(super) const fn new_global() -> Self {
            Self {
                id: 0,
                self_weak: Weak::new(),
                wake_count: AtomicUsize::new(0),
                clean_count: AtomicUsize::new(0),
                sweep_count: AtomicUsize::new(0),
            }
        }

        fn new_isolated(self_weak: Weak<StackCleaner>) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            Self {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                self_weak,
                wake_count: AtomicUsize::new(0),
                clean_count: AtomicUsize::new(0),
                sweep_count: AtomicUsize::new(0),
            }
        }

        pub(super) fn is_isolated(&self) -> bool {
            self.id != 0
        }

        pub(super) fn on_clean(&self) {
            self.clean_count.fetch_add(1, Ordering::Release);
        }

        pub(super) fn on_sweep(&self) {
            self.sweep_count.fetch_add(1, Ordering::Release);
        }

        pub(super) fn on_wake(&self) {
            self.wake_count.fetch_add(1, Ordering::Release);
        }

        pub(super) fn is_shutdown(&self, sweeper_futex: &zx::Futex) -> bool {
            sweeper_futex.load(Ordering::Acquire) == SWEEPER_FUTEX_SHUTDOWN
        }

        /// # Safety
        /// Same contract as [`StackCleaner::current_thread_slot`]: the returned reference is
        /// backed by the calling thread's TLS and must neither leave the current thread nor
        /// survive TLS teardown.
        pub(super) unsafe fn current_thread_slot<'a>(
            &self,
            cleaner: &'a StackCleaner,
        ) -> Option<&'a ThreadSlot> {
            debug_assert!(self.is_isolated());
            let id = self.id;
            let ptr = TEST_THREAD_SLOTS
                .try_with(|cell| {
                    let mut map = cell.borrow_mut();
                    let entry = map.entry(id).or_insert_with(|| {
                        let slot = Arc::new(ThreadSlot::new());
                        cleaner.register(&slot);
                        TestRegisteredSlot { slot, cleaner: self.self_weak.clone() }
                    });
                    Arc::as_ptr(&entry.slot)
                })
                .ok()?;
            // SAFETY: `TEST_THREAD_SLOTS` owns `Arc<ThreadSlot>` until thread exit, moving the
            // `Arc` on map rehash does not relocate the heap-allocated `ThreadSlot`, and the
            // caller guarantees the reference stays on the current thread and does not outlive
            // TLS teardown.
            Some(unsafe { &*ptr })
        }
    }

    /// Isolated [`StackCleaner`] wrapper for unit tests, supporting both deterministic manual
    /// sweeps and timer-driven sweeps with clean shutdown on drop.
    pub(crate) struct TestStackCleaner {
        inner: Arc<StackCleaner>,
        sweeper: Option<std::thread::JoinHandle<()>>,
    }

    impl TestStackCleaner {
        /// Creates an isolated cleaner with no background thread; tests drive epochs explicitly via
        /// [`Self::advance_epoch_and_sweep`].
        pub(crate) fn new_manual() -> Self {
            let inner = Arc::new_cyclic(|self_weak| StackCleaner {
                epoch_and_state: AlignedEpoch(AtomicU64::new(EPOCH_INCREMENT)),
                sweeper_futex: zx::Futex::new(SWEEPER_FUTEX_RUNNING),
                sweeper_started: AtomicBool::new(true),
                sweeper_thread: OnceLock::new(),
                interval: zx::MonotonicDuration::ZERO,
                registry: LockDepMutex::new(Vec::new()),
                test_state: TestState::new_isolated(self_weak.clone()),
            });
            Self { inner, sweeper: None }
        }

        /// Creates an isolated cleaner with a real background sweeper thread ticking every
        /// `interval`. The sweeper starts parked and is joined cleanly when `TestStackCleaner` is
        /// dropped.
        pub(crate) fn new_with_interval(interval: zx::MonotonicDuration) -> Self {
            let inner = Arc::new_cyclic(|self_weak| StackCleaner {
                epoch_and_state: AlignedEpoch(AtomicU64::new(EPOCH_INCREMENT | SWEEPER_PARKED_BIT)),
                sweeper_futex: zx::Futex::new(SWEEPER_FUTEX_PARKED),
                sweeper_started: AtomicBool::new(true),
                sweeper_thread: OnceLock::new(),
                interval,
                registry: LockDepMutex::new(Vec::new()),
                test_state: TestState::new_isolated(self_weak.clone()),
            });
            let sweeper_inner = Arc::clone(&inner);
            let sweeper = spawn_in_root_process("starnix-stack-cleaner-test", move || {
                sweeper_inner.run_sweeper_loop()
            })
            .expect("failed to spawn test stack cleaner thread");
            Self { inner, sweeper: Some(sweeper) }
        }

        pub(crate) fn cleaner(&self) -> &StackCleaner {
            &self.inner
        }

        pub(crate) fn advance_epoch_and_sweep(&self) -> bool {
            let mut scratch = Vec::new();
            self.inner.advance_epoch_and_sweep_with_scratch(&mut scratch)
        }

        pub(crate) fn wake_count(&self) -> usize {
            self.inner.test_state.wake_count.load(Ordering::Acquire)
        }

        pub(crate) fn clean_count(&self) -> usize {
            self.inner.test_state.clean_count.load(Ordering::Acquire)
        }

        pub(crate) fn sweep_count(&self) -> usize {
            self.inner.test_state.sweep_count.load(Ordering::Acquire)
        }

        pub(crate) fn registered_thread_count(&self) -> usize {
            self.inner.registry.lock().len()
        }

        /// Returns `(any_clean_requested, any_cleaned)` across all currently registered thread
        /// slots.
        pub(crate) fn slot_clean_flags(&self) -> (bool, bool) {
            let slots = self.inner.registry.lock();
            let mut any_clean_requested = false;
            let mut any_cleaned = false;
            for slot in slots.iter() {
                let state = slot.state.load(Ordering::Acquire);
                any_clean_requested |= (state & CLEAN_REQUESTED) != 0;
                any_cleaned |= (state & CLEANED) != 0;
            }
            (any_clean_requested, any_cleaned)
        }

        pub(crate) fn is_parked(&self) -> bool {
            (self.inner.epoch_and_state.0.load(Ordering::Acquire) & SWEEPER_PARKED_BIT) != 0
                && self.inner.sweeper_futex.load(Ordering::Acquire) == SWEEPER_FUTEX_PARKED
        }

        /// Returns a duplicated handle to the calling thread for observing its kernel block state.
        pub(crate) fn current_thread_handle() -> zx::Thread {
            fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            })
        }

        fn poll_until(cancel: Option<&AtomicBool>, mut is_ready: impl FnMut() -> bool) -> bool {
            while !is_ready() {
                if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            true
        }

        /// Waits until `thread` is blocked in the kernel with `block_type`.
        pub(crate) fn wait_for_thread_blocked(
            thread: &zx::Thread,
            block_type: zx::ThreadBlockType,
        ) {
            let _ = Self::poll_until(None, || {
                thread.info().unwrap().state == zx::ThreadState::Blocked(block_type)
            });
        }

        fn wait_for_thread_blocked_until(
            thread: &zx::Thread,
            block_type: zx::ThreadBlockType,
            cancel: &AtomicBool,
        ) -> bool {
            Self::poll_until(Some(cancel), || {
                thread.info().unwrap().state == zx::ThreadState::Blocked(block_type)
            })
        }

        /// Waits until `clean_count()` reaches at least `expected`.
        pub(crate) fn wait_for_clean_count(&self, expected: usize) {
            let _ = Self::poll_until(None, || self.clean_count() >= expected);
        }

        /// Waits until `clean_count()` reaches at least `expected`, returning `false` if `cancel`
        /// becomes `true` first.
        fn wait_for_clean_count_until(&self, expected: usize, cancel: &AtomicBool) -> bool {
            Self::poll_until(Some(cancel), || self.clean_count() >= expected)
        }

        fn blocked_uncleaned_thread_count(&self) -> usize {
            self.inner
                .registry
                .lock()
                .iter()
                .filter(|slot| {
                    let state = slot.state.load(Ordering::Acquire);
                    (state & EPOCH_MASK) != 0 && (state & CLEANED) == 0
                })
                .count()
        }

        /// Waits until at least `expected` threads are registered and blocked in an uncleaned
        /// wait.
        pub(crate) fn wait_for_blocked_threads(&self, expected: usize) {
            let _ = Self::poll_until(None, || self.blocked_uncleaned_thread_count() >= expected);
        }

        /// Waits until at least `expected` threads are registered and blocked in an uncleaned
        /// wait, returning `false` if `cancel` becomes `true` first.
        fn wait_for_blocked_threads_until(&self, expected: usize, cancel: &AtomicBool) -> bool {
            Self::poll_until(Some(cancel), || self.blocked_uncleaned_thread_count() >= expected)
        }

        /// Repeatedly runs `wait_until_deadline` with exponentially increasing deadlines while a
        /// companion thread drives manual sweeps, verifying that the wait cleans its stack once,
        /// ignores subsequent epochs, and blocks until the real deadline expires.
        pub(crate) fn assert_clean_stack_then_timeout(
            block_type: zx::ThreadBlockType,
            mut wait_until_deadline: impl FnMut(zx::MonotonicInstant, &StackCleaner),
        ) {
            const MAX_ATTEMPTS: usize = 6;

            let waiter_thread = Self::current_thread_handle();
            let mut cleaned = false;
            for attempt in 0..MAX_ATTEMPTS {
                let timeout_ms = 100i64 << attempt;
                let cleaner = Arc::new(Self::new_manual());
                let ready = Arc::new(std::sync::Barrier::new(2));
                let done = Arc::new(AtomicBool::new(false));

                let sweeper = {
                    let cleaner = Arc::clone(&cleaner);
                    let ready = Arc::clone(&ready);
                    let done = Arc::clone(&done);
                    let waiter_thread =
                        waiter_thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
                    std::thread::spawn(move || {
                        ready.wait();
                        if !cleaner.wait_for_blocked_threads_until(1, &done)
                            || !Self::wait_for_thread_blocked_until(
                                &waiter_thread,
                                block_type,
                                &done,
                            )
                        {
                            return;
                        }
                        cleaner.advance_epoch_and_sweep();
                        assert_eq!(cleaner.wake_count(), 0);
                        cleaner.advance_epoch_and_sweep();
                        if !cleaner.wait_for_clean_count_until(1, &done) {
                            return;
                        }
                        // Already-clean waiter must not be woken again before the real deadline.
                        assert!(!cleaner.advance_epoch_and_sweep());
                    })
                };

                let deadline = {
                    scopeguard::defer! {
                        done.store(true, Ordering::Release);
                    }
                    ready.wait();
                    let deadline =
                        zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(timeout_ms));
                    wait_until_deadline(deadline, cleaner.cleaner());
                    deadline
                };
                assert!(zx::MonotonicInstant::get() >= deadline);
                sweeper.join().expect("failed to join sweeper");
                if cleaner.clean_count() == 1 {
                    assert_eq!(cleaner.wake_count(), 1);
                    cleaned = true;
                    break;
                }
                // Scheduling jitter let the deadline expire before the sweeper ran; retry with a
                // longer timeout so we verify the clean-then-timeout path deterministically.
            }
            assert!(
                cleaned,
                "expected stack-clean wake before deadline expired within {MAX_ATTEMPTS} attempts (up to {}ms)",
                100i64 << (MAX_ATTEMPTS - 1),
            );
        }

        /// Runs `body` while registered as blocked on an arbitrary callback (for testing sweeper
        /// concurrency and `SWEEPER_BUSY` synchronization directly).
        ///
        /// # Safety
        /// `wake_fn(context)` must be safe to call from the sweeper thread for the entire duration
        /// of `with_test_callback` (including if `body` unwinds).
        unsafe fn with_test_callback<R>(
            &self,
            wake_fn: fn(*const ()),
            context: *const (),
            body: impl FnOnce(&StackCleanGuard<'_>) -> R,
        ) -> (R, bool) {
            // SAFETY: Upheld by the caller.
            unsafe { self.inner.with_wait(WakeTarget::TestCallback { wake_fn, context }, body) }
        }
    }

    impl Drop for TestStackCleaner {
        fn drop(&mut self) {
            if let Some(sweeper) = self.sweeper.take() {
                self.inner.sweeper_futex.store(SWEEPER_FUTEX_SHUTDOWN, Ordering::Release);
                self.inner.sweeper_futex.wake_all();
                sweeper.join().expect("join test stack cleaner thread");
            }
        }
    }

    #[fuchsia::test]
    fn test_epoch_sweep_wakes_only_waiters_spanning_full_epoch_once() {
        let cleaner = TestStackCleaner::new_manual();

        let wakes = AtomicUsize::new(0);
        fn count_wake(context: *const ()) {
            // SAFETY: `context` points to `wakes`, which outlives `with_test_callback`.
            let wakes = unsafe { &*(context as *const AtomicUsize) };
            wakes.fetch_add(1, Ordering::Relaxed);
        }

        // Waiter enters in epoch 1.
        // SAFETY: `wakes` outlives the closure and `count_wake` only performs an atomic fetch_add.
        let ((), clean_requested) = unsafe {
            cleaner.with_test_callback(count_wake, (&raw const wakes).cast(), |guard| {
                // First tick bumps epoch 1 -> 2 (`prev_epoch == 1`): waiter started in epoch 1,
                // so it has not yet spanned a full epoch and must NOT be woken.
                assert!(cleaner.advance_epoch_and_sweep());
                assert_eq!(wakes.load(Ordering::Relaxed), 0);
                assert_eq!(cleaner.wake_count(), 0);
                assert!(!guard.take_clean_requested(Ordering::Relaxed));

                // Second tick bumps epoch 2 -> 3 (`prev_epoch == 2`): waiter has spanned
                // epoch 2 and MUST be woken once.
                assert!(cleaner.advance_epoch_and_sweep());
                assert_eq!(wakes.load(Ordering::Relaxed), 1);
                assert_eq!(cleaner.wake_count(), 1);
                assert!(guard.take_clean_requested(Ordering::Relaxed));
                // Consuming the clean request marks the slot `CLEANED`, so it only triggers
                // once.
                assert!(!guard.take_clean_requested(Ordering::Relaxed));
                assert_eq!(cleaner.clean_count(), 1);

                // Subsequent ticks must leave the already-clean waiter alone and report no
                // uncleaned waiters remaining.
                assert!(!cleaner.advance_epoch_and_sweep());
                assert!(!cleaner.advance_epoch_and_sweep());
                assert_eq!(wakes.load(Ordering::Relaxed), 1);
                assert_eq!(cleaner.wake_count(), 1);
            })
        };
        assert!(clean_requested);

        // A subsequent wait on the same thread starts fresh and can be cleaned again.
        // SAFETY: `wakes` outlives the closure and `count_wake` only performs an atomic fetch_add.
        let ((), clean_requested) = unsafe {
            cleaner.with_test_callback(count_wake, (&raw const wakes).cast(), |guard| {
                assert!(cleaner.advance_epoch_and_sweep());
                assert_eq!(wakes.load(Ordering::Relaxed), 1);
                assert!(cleaner.advance_epoch_and_sweep());
                assert_eq!(wakes.load(Ordering::Relaxed), 2);
                assert!(guard.take_clean_requested(Ordering::Relaxed));
                assert_eq!(cleaner.clean_count(), 2);
            })
        };
        assert!(clean_requested);
    }

    #[fuchsia::test]
    fn test_recently_blocked_waiter_spared_while_older_waiter_is_woken() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let old_event = InterruptibleEvent::new();
        let new_event = InterruptibleEvent::new();

        let (old_thread_tx, old_thread_rx) = std::sync::mpsc::channel();
        let (old_cleaned_tx, old_cleaned_rx) = std::sync::mpsc::channel();
        let old_thread = {
            let cleaner = Arc::clone(&cleaner);
            let event = Arc::clone(&old_event);
            std::thread::spawn(move || {
                old_thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                let guard = event.begin_wait();
                let result = guard.block_until_with_cleaner(
                    None,
                    zx::MonotonicInstant::INFINITE,
                    cleaner.cleaner(),
                );
                old_cleaned_tx.send(result).unwrap();
            })
        };
        scopeguard::defer! {
            old_event.notify();
        }

        let old_thread_handle = old_thread_rx.recv().unwrap();
        cleaner.wait_for_blocked_threads(1);
        TestStackCleaner::wait_for_thread_blocked(&old_thread_handle, zx::ThreadBlockType::Futex);

        // First tick advances epoch 1 -> 2. `old_thread` is still in its first epoch.
        assert!(cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 0);

        // Start a second waiter during epoch 2.
        let (new_thread_tx, new_thread_rx) = std::sync::mpsc::channel();
        let new_thread = {
            let cleaner = Arc::clone(&cleaner);
            let event = Arc::clone(&new_event);
            std::thread::spawn(move || {
                new_thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                let guard = event.begin_wait();
                guard
                    .block_until_with_cleaner(
                        None,
                        zx::MonotonicInstant::INFINITE,
                        cleaner.cleaner(),
                    )
                    .unwrap();
            })
        };
        scopeguard::defer! {
            new_event.notify();
        }
        let new_thread_handle = new_thread_rx.recv().unwrap();
        cleaner.wait_for_blocked_threads(2);
        TestStackCleaner::wait_for_thread_blocked(&new_thread_handle, zx::ThreadBlockType::Futex);

        // Second tick advances epoch 2 -> 3 (`prev_epoch == 2`): `old_thread` (blocked in epoch 1)
        // is woken, while `new_thread` (blocked in epoch 2) is NOT woken yet.
        assert!(cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 1);
        cleaner.wait_for_clean_count(1);

        // Third tick advances epoch 3 -> 4 (`prev_epoch == 3`): `old_thread` is already clean,
        // while `new_thread` (blocked in epoch 2) is now woken.
        assert!(cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 2);
        cleaner.wait_for_clean_count(2);

        // Fourth tick: both are already clean, so nobody is woken.
        assert!(!cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 2);

        old_event.notify();
        new_event.notify();
        assert_eq!(old_cleaned_rx.recv().unwrap(), Ok(()));
        old_thread.join().unwrap();
        new_thread.join().unwrap();
    }

    #[fuchsia::test]
    fn test_short_wait_exiting_before_sweep_is_not_woken() {
        let cleaner = TestStackCleaner::new_manual();
        let wakes = AtomicUsize::new(0);
        fn count_wake(context: *const ()) {
            // SAFETY: `context` points to `wakes`.
            let wakes = unsafe { &*(context as *const AtomicUsize) };
            wakes.fetch_add(1, Ordering::Relaxed);
        }

        // SAFETY: `wakes` outlives `with_test_callback`.
        let ((), clean_requested) =
            unsafe { cleaner.with_test_callback(count_wake, (&raw const wakes).cast(), |_| {}) };
        assert!(!clean_requested);

        assert!(!cleaner.advance_epoch_and_sweep());
        assert!(!cleaner.advance_epoch_and_sweep());
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        assert_eq!(cleaner.wake_count(), 0);
    }

    #[fuchsia::test]
    fn test_thread_exit_deregisters_slot() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        assert_eq!(cleaner.registered_thread_count(), 0);

        let registered_barrier = Arc::new(std::sync::Barrier::new(9));
        let exit_barrier = Arc::new(std::sync::Barrier::new(9));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let cleaner = Arc::clone(&cleaner);
            let registered_barrier = Arc::clone(&registered_barrier);
            let exit_barrier = Arc::clone(&exit_barrier);
            threads.push(std::thread::spawn(move || {
                let event = InterruptibleEvent::default();
                let guard = event.begin_wait();
                let _ = guard.block_until_with_cleaner(
                    None,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(1)),
                    cleaner.cleaner(),
                );
                registered_barrier.wait();
                exit_barrier.wait();
            }));
        }

        registered_barrier.wait();
        let registered_count = cleaner.registered_thread_count();
        exit_barrier.wait();

        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(registered_count, 8);
        assert_eq!(cleaner.registered_thread_count(), 0);
    }

    #[fuchsia::test]
    fn test_nonblocking_and_already_ready_waits_skip_registration() {
        let cleaner = TestStackCleaner::new_with_interval(zx::MonotonicDuration::from_millis(20));
        assert!(cleaner.is_parked());
        assert_eq!(cleaner.registered_thread_count(), 0);

        // Non-blocking `InterruptibleEvent` polls and already-notified waits do not register.
        let interruptible_event = InterruptibleEvent::default();
        assert_eq!(
            interruptible_event.begin_wait().block_until_with_cleaner(
                None,
                zx::MonotonicInstant::ZERO,
                cleaner.cleaner(),
            ),
            Err(crate::WakeReason::DeadlineExpired)
        );
        let guard = interruptible_event.begin_wait();
        interruptible_event.notify();
        assert_eq!(
            guard.block_until_with_cleaner(None, zx::MonotonicInstant::INFINITE, cleaner.cleaner()),
            Ok(())
        );

        // Non-blocking `PortEvent` polls (both futex and port modes) and already-notified waits do
        // not register.
        let port_event = PortEvent::new();
        assert_eq!(
            port_event.wait_with_cleaner(zx::MonotonicInstant::ZERO, cleaner.cleaner()),
            PortWaitResult::TimedOut
        );
        port_event.notify(NotifyKind::Regular);
        assert_eq!(
            port_event.wait_with_cleaner(zx::MonotonicInstant::INFINITE, cleaner.cleaner()),
            PortWaitResult::Notification { kind: NotifyKind::Regular }
        );
        let object = zx::Event::create();
        port_event
            .object_wait_async(&object, 1, zx::Signals::USER_0, zx::WaitAsyncOpts::empty())
            .unwrap();
        assert_eq!(
            port_event.wait_with_cleaner(zx::MonotonicInstant::INFINITE_PAST, cleaner.cleaner()),
            PortWaitResult::TimedOut
        );

        // Non-blocking `ObjectWaiter` polls do not register.
        let waiter = ObjectWaiter::new();
        assert_eq!(
            waiter.begin_wait().wait_many_with_cleaner(
                [object.wait_item(zx::Signals::USER_0)],
                zx::MonotonicInstant::ZERO,
                cleaner.cleaner(),
            ),
            Err(crate::ObjectWaitError::DeadlineExpired)
        );

        assert_eq!(cleaner.registered_thread_count(), 0);
        assert!(cleaner.is_parked());
        assert_eq!(cleaner.sweep_count(), 0);
    }

    #[fuchsia::test]
    fn test_timer_driven_sweeper_unparks_cleans_and_reparks_when_idle() {
        let cleaner =
            Arc::new(TestStackCleaner::new_with_interval(zx::MonotonicDuration::from_millis(15)));

        // Starts parked and performs zero sweeps while idle.
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(cleaner.is_parked());
        assert_eq!(cleaner.sweep_count(), 0);

        let event = InterruptibleEvent::new();
        let thread = {
            let cleaner = Arc::clone(&cleaner);
            let event = Arc::clone(&event);
            std::thread::spawn(move || {
                let guard = event.begin_wait();
                guard
                    .block_until_with_cleaner(
                        None,
                        zx::MonotonicInstant::INFINITE,
                        cleaner.cleaner(),
                    )
                    .unwrap();
            })
        };
        scopeguard::defer! {
            event.notify();
        }

        // Sweeper unparks, wakes the blocked thread to clean its stack, and then re-parks once all
        // blocked threads are clean.
        cleaner.wait_for_clean_count(1);
        while !cleaner.is_parked() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let sweeps_when_parked = cleaner.sweep_count();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(cleaner.is_parked());
        assert_eq!(cleaner.sweep_count(), sweeps_when_parked);
        assert!(cleaner.wake_count() >= 1);
        assert_eq!(cleaner.clean_count(), 1);

        event.notify();
        thread.join().unwrap();
    }

    #[fuchsia::test]
    fn test_exit_wait_blocks_until_in_flight_sweeper_finishes() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        struct HookState {
            entered: zx::Event,
            release: zx::Event,
            still_alive: AtomicBool,
        }
        fn blocking_wake(context: *const ()) {
            // SAFETY: `exit_wait` must wait until `SWEEPER_BUSY` is cleared before returning and
            // dropping `HookState`.
            let state = unsafe { &*(context as *const HookState) };
            assert!(state.still_alive.load(Ordering::Acquire));
            state.entered.signal(zx::Signals::NONE, zx::Signals::USER_0).unwrap();
            state.release.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).unwrap();
            assert!(state.still_alive.load(Ordering::Acquire));
        }

        let hook_state = HookState {
            entered: zx::Event::create(),
            release: zx::Event::create(),
            still_alive: AtomicBool::new(true),
        };

        let (exiting_tx, exiting_rx) = std::sync::mpsc::channel();
        let (exited_tx, exited_rx) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            let cleaner_ref = &cleaner;
            let hook_ref = &hook_state;
            scopeguard::defer! {
                let _ = hook_ref.release.signal(zx::Signals::NONE, zx::Signals::USER_0);
            }
            scope.spawn(move || {
                // SAFETY: `hook_ref` remains live until after `with_test_callback` returns, which
                // waits for `SWEEPER_BUSY` to clear.
                let ((), clean_requested) = unsafe {
                    cleaner_ref.with_test_callback(
                        blocking_wake,
                        (hook_ref as *const HookState).cast(),
                        |_guard| {
                            // Advance first epoch so the next sweep will invoke `blocking_wake`.
                            cleaner_ref.advance_epoch_and_sweep();
                            exiting_tx.send(()).unwrap();
                            // Wait until sweeper has entered `blocking_wake` (holding
                            // `SWEEPER_BUSY`).
                            hook_ref
                                .entered
                                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                                .unwrap();
                            // Returning exits the wait; `finish()` must block until
                            // `blocking_wake` returns.
                        },
                    )
                };
                assert!(clean_requested);
                // Mark dead only after `with_test_callback` returned.
                hook_ref.still_alive.store(false, Ordering::Release);
                exited_tx.send(()).unwrap();
            });

            exiting_rx.recv().unwrap();
            let cleaner_for_sweep = Arc::clone(&cleaner);
            let sweeper = std::thread::spawn(move || {
                cleaner_for_sweep.advance_epoch_and_sweep();
            });

            // Wait until the sweeper has actually entered `blocking_wake`.
            hook_state
                .entered
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .unwrap();

            // Verify wait exit has not returned while sweeper is in `blocking_wake`.
            assert!(exited_rx.recv_timeout(std::time::Duration::from_millis(30)).is_err());

            // Release the sweeper; now both sweeper and wait exit must complete cleanly.
            hook_state.release.signal(zx::Signals::NONE, zx::Signals::USER_0).unwrap();
            exited_rx.recv().unwrap();
            sweeper.join().unwrap();
        });
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "nested stack-cleaned waits on the same thread are not supported")]
    fn test_nested_wait_panics() {
        let cleaner = TestStackCleaner::new_manual();
        let outer_event = InterruptibleEvent::default();
        let inner_event = InterruptibleEvent::default();

        cleaner.cleaner().with_interruptible_event(&outer_event, |_outer_guard| {
            cleaner.cleaner().with_interruptible_event(&inner_event, |_inner_guard| {});
        });
    }

    #[fuchsia::test]
    fn test_concurrent_wait_wake_sweep_stress() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let done = Arc::new(AtomicBool::new(false));

        let sweeper = {
            let cleaner = Arc::clone(&cleaner);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    cleaner.advance_epoch_and_sweep();
                }
            })
        };
        scopeguard::defer! {
            done.store(true, Ordering::Relaxed);
        }

        std::thread::scope(|scope| {
            // Stack-allocated `InterruptibleEvent` rapid create/wait/notify/drop under concurrent
            // sweeps.
            let cleaner_ref = &cleaner;
            scope.spawn(move || {
                for _ in 0..300 {
                    let event = InterruptibleEvent::default();
                    let guard = event.begin_wait();
                    std::thread::scope(|inner| {
                        let event_ref = &event;
                        inner.spawn(move || event_ref.notify());
                        assert_eq!(
                            guard.block_until_with_cleaner(
                                None,
                                zx::MonotonicInstant::INFINITE,
                                cleaner_ref.cleaner(),
                            ),
                            Ok(())
                        );
                    });
                }
            });

            // Stack-allocated `PortEvent` (both futex and port paths) under concurrent sweeps.
            let cleaner_ref = &cleaner;
            scope.spawn(move || {
                for i in 0..300 {
                    let event = PortEvent::new();
                    let object = zx::Event::create();
                    if i % 2 == 0 {
                        event
                            .object_wait_async(
                                &object,
                                1,
                                zx::Signals::USER_0,
                                zx::WaitAsyncOpts::empty(),
                            )
                            .unwrap();
                    }
                    std::thread::scope(|inner| {
                        let event_ref = &event;
                        inner.spawn(move || event_ref.notify(NotifyKind::Regular));
                        assert_eq!(
                            event.wait_with_cleaner(
                                zx::MonotonicInstant::INFINITE,
                                cleaner_ref.cleaner(),
                            ),
                            PortWaitResult::Notification { kind: NotifyKind::Regular }
                        );
                    });
                }
            });

            // `ObjectWaiter` rapid create/wait/signal-or-interrupt/drop under concurrent sweeps.
            let cleaner_ref = &cleaner;
            scope.spawn(move || {
                for i in 0..300 {
                    let waiter = ObjectWaiter::new();
                    let object = zx::Event::create();
                    let guard = waiter.begin_wait();
                    std::thread::scope(|inner| {
                        let waiter_ref = &waiter;
                        let object_ref = &object;
                        let expected = if i % 2 == 0 {
                            inner.spawn(move || {
                                object_ref.signal(zx::Signals::NONE, zx::Signals::USER_0).unwrap();
                            });
                            Ok([zx::Signals::USER_0])
                        } else {
                            inner.spawn(move || waiter_ref.interrupt());
                            Err(crate::ObjectWaitError::Interrupted)
                        };
                        let result = guard.wait_many_with_cleaner(
                            [object.wait_item(zx::Signals::USER_0)],
                            zx::MonotonicInstant::INFINITE,
                            cleaner_ref.cleaner(),
                        );
                        assert_eq!(result, expected);
                    });
                }
            });
        });

        done.store(true, Ordering::Relaxed);
        sweeper.join().unwrap();
    }

    #[fuchsia::test]
    fn test_spawn_in_root_process_ignores_overridden_thread_create_handles() {
        // Run on a dedicated thread so temporarily overriding its thread-creation handles stays
        // isolated from the test harness thread.
        std::thread::spawn(|| {
            // SAFETY: `zx_process_self()` returns the valid startup handle to the root process.
            let root_process = unsafe { fuchsia_runtime::zx_process_self() };
            let invalid_handles = ThrdZxCreateHandles {
                process: zx::sys::ZX_HANDLE_INVALID,
                machine_stack_vmar: zx::sys::ZX_HANDLE_INVALID,
                security_stack_vmar: zx::sys::ZX_HANDLE_INVALID,
                thread_block_vmar: zx::sys::ZX_HANDLE_INVALID,
            };
            // SAFETY: Only affects this thread's creation handles and is restored by the guard.
            let original_handles = unsafe { thrd_set_zx_create_handles(invalid_handles) };
            let restore = scopeguard::guard(original_handles, |handles| {
                // SAFETY: Restores the original thread-creation handles on return or unwind.
                unsafe {
                    thrd_set_zx_create_handles(handles);
                }
            });

            assert_eq!(fuchsia_runtime::process_self().raw_handle(), zx::sys::ZX_HANDLE_INVALID);

            let (process_tx, process_rx) = std::sync::mpsc::channel();
            let handle = spawn_in_root_process("test-root-process-spawn", move || {
                process_tx.send(fuchsia_runtime::process_self().raw_handle()).unwrap();
            })
            .expect("spawn_in_root_process should succeed even with invalid caller create handles");

            // Calling thread's previous creation handles must be restored after spawning.
            assert_eq!(fuchsia_runtime::process_self().raw_handle(), zx::sys::ZX_HANDLE_INVALID);
            assert_eq!(process_rx.recv().unwrap(), root_process);
            handle.join().unwrap();

            drop(restore);
            assert_eq!(fuchsia_runtime::process_self().raw_handle(), root_process);
        })
        .join()
        .unwrap();
    }

    #[fuchsia::test]
    fn test_exit_wait_pi_boosts_sweeper_thread() {
        let cleaner =
            Arc::new(TestStackCleaner::new_with_interval(zx::MonotonicDuration::from_millis(10)));
        struct HookState {
            entered: zx::Event,
            release: zx::Event,
        }
        fn blocking_wake(context: *const ()) {
            // SAFETY: `exit_wait` waits until `SWEEPER_BUSY` clears before returning and dropping
            // `HookState`.
            let state = unsafe { &*(context as *const HookState) };
            state.entered.signal(zx::Signals::NONE, zx::Signals::USER_0).unwrap();
            state.release.wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE).unwrap();
        }

        let hook_state = HookState { entered: zx::Event::create(), release: zx::Event::create() };
        let (thread_tx, thread_rx) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            let cleaner_ref = &cleaner;
            let hook_ref = &hook_state;
            scopeguard::defer! {
                let _ = hook_ref.release.signal(zx::Signals::NONE, zx::Signals::USER_0);
            }
            scope.spawn(move || {
                thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                // SAFETY: `hook_ref` stays live until after `with_test_callback` returns.
                let ((), clean_requested) = unsafe {
                    cleaner_ref.with_test_callback(
                        blocking_wake,
                        (hook_ref as *const HookState).cast(),
                        |_guard| {
                            // Stay registered until the timer-driven sweeper enters
                            // `blocking_wake`, then immediately exit the wait so `exit_wait`
                            // blocks on `slot.sweeper_done_futex` while `SWEEPER_BUSY` is held.
                            hook_ref
                                .entered
                                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                                .unwrap();
                        },
                    )
                };
                assert!(clean_requested);
            });

            let waiter_thread = thread_rx.recv().unwrap();
            hook_state
                .entered
                .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                .unwrap();
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Futex);

            let sweeper_koid = cleaner
                .inner
                .sweeper_thread
                .get()
                .expect("sweeper thread handle should be captured")
                .koid()
                .unwrap();
            let futex_owner = {
                let slots = cleaner.inner.registry.lock();
                assert_eq!(slots.len(), 1);
                slots[0].sweeper_done_futex.get_owner()
            };
            assert_eq!(futex_owner, Some(sweeper_koid));

            hook_state.release.signal(zx::Signals::NONE, zx::Signals::USER_0).unwrap();
        });
    }
}
