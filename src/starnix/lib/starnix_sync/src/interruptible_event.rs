// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::stack_cleaner::{StackCleanGuard, StackCleaner};
use crate::{InterruptibleEventRequeueOwnerLock, LockDepMutex};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// A blocking object that can either be notified normally or interrupted.
///
/// To block using an `InterruptibleEvent`, first call [`Self::begin_wait`] (or
/// [`Self::begin_wait_requeueable`] if the wait should allow dynamic PI owner assignment). At this
/// point, the event is in a waiting state, and future calls to [`Self::notify`] or
/// [`Self::interrupt`] will terminate the wait.
///
/// After `begin_wait` (or `begin_wait_requeueable`) returns, call [`EventWaitGuard::block_until`]
/// (or [`EventWaitGuard::notify_and_block_until`]) on the returned guard to block the current
/// thread until one of the following conditions occurs:
///
///  1. The given deadline expires.
///  2. At least one of the `notify` or `interrupt` functions was called after the wait began.
///
/// Alternatively, dropping the [`EventWaitGuard`] without calling `block_until` (or
/// `notify_and_block_until`) cancels the wait and resets the event back to the ready state.
///
/// It's safe to call `notify` or `interrupt` at any time. However, only one wait cycle can be
/// active at a time: `begin_wait` or `begin_wait_requeueable` cannot be called again until the
/// [`EventWaitGuard`] it returns is consumed by `block_until` (or `notify_and_block_until`) or
/// dropped. When an
/// `InterruptibleEvent` is reused across multiple wait cycles, `notify`, `interrupt`, and
/// [`Self::assign_new_owner`] are not bound to a specific cycle token; see [`Self::begin_wait`] and
/// [`Self::assign_new_owner`] for cross-cycle concurrency considerations.
///
/// `InterruptibleEvent` uses two-phase waiting so that clients can register for notification,
/// perform some related work, and then start blocking. This approach ensures that clients do not
/// miss notifications that arrive after they perform the related work but before they actually
/// start blocking.
///
/// # Priority Inheritance and Dynamic Futex Owner Assignment
///
/// `InterruptibleEvent` supports Zircon Priority Inheritance (PI). If the target owner thread is
/// known at wait time, initiate the wait with [`Self::begin_wait`] and pass the owner thread
/// directly to `block_until` / `zx_futex_wait`.
///
/// When the owner thread is not known when waiting begins (for example, when a transaction is
/// queued to a process-wide worker pool), initiate the wait with [`Self::begin_wait_requeueable`];
/// [`Self::assign_new_owner`] can then be called by the worker thread that later dequeues the work
/// item. `assign_new_owner` uses `zx_futex_requeue` to atomically transfer waiting threads to a
/// secondary `requeue_target` futex while designating the worker thread as the futex PI owner.
/// Waits started with [`Self::begin_wait`] reject `assign_new_owner` so a known PI owner cannot be
/// overridden, unless [`EventWaitGuard::allow_requeue`] is called.
///
/// TODO(https://fxbug.dev/542307988): The long-term solution is a dedicated Zircon syscall (such as
/// `zx_futex_assign_owner`) to assign or update the PI owner of an existing futex without
/// requiring a secondary requeue target futex.
#[derive(Debug)]
pub struct InterruptibleEvent {
    futex: zx::Futex,
    requeue_target: zx::Futex,
    /// Retains the PI owner assigned via `assign_new_owner` for the duration of the wait cycle.
    ///
    /// Keeping an `Arc<zx::Thread>` reference here (rather than only passing the handle once to
    /// `zx_futex_requeue`) is required for three reasons:
    ///  1. When `block_until` wakes for a stack-clean sweep to call `clean_stack()`, `zx_futex_wake`
    ///     clears `requeue_target`'s kernel owner; re-waiting on `requeue_target` must pass the
    ///     owner handle again to preserve PI for the rest of the wait.
    ///  2. If `assign_new_owner` is called after `begin_wait_requeueable` but before the waiting
    ///     thread enters `zx_futex_wait` in the kernel (or if a spurious wakeup occurs),
    ///     `zx_futex_requeue` moves 0 kernel waiters, and a subsequent
    ///     `requeue_target.wait(WAITING, None, ...)` would overwrite `requeue_target`'s kernel
    ///     owner with `None`.
    ///  3. Holding an `Arc<zx::Thread>` guarantees the underlying `zx_handle_t` stays open until
    ///     `reset()`, avoiding `zx_handle_duplicate` syscalls and `ZX_POL_BAD_HANDLE` policy
    ///     exceptions if the worker thread exits during the wait.
    requeue_owner: LockDepMutex<Option<Arc<zx::Thread>>, InterruptibleEventRequeueOwnerLock>,
}

/// The initial state when no wait cycle is active.
///
///  * Transitions to `WAITING` after `begin_wait`, or `WAITING_REQUEUEABLE` after
///    `begin_wait_requeueable`.
const READY: i32 = 0;

/// The event is waiting for a notification or an interruption, and does not allow dynamic PI
/// owner assignment via `assign_new_owner` unless `EventWaitGuard::allow_requeue` is called (also
/// used on `requeue_target` after requeuing).
///
///  * Transitions to `NOTIFIED` after `notify`.
///  * Transitions to `INTERRUPTED` after `interrupt`.
///  * Transitions to `WAITING_REQUEUEABLE` after `EventWaitGuard::allow_requeue` (on the primary
///    `futex` only).
///  * Transitions to `READY` when `EventWaitGuard` is dropped (either at the end of `block_until`
///    or if dropped early).
const WAITING: i32 = 1;

/// The event has been notified and will wake up.
///
///  * Transitions to `READY` when `EventWaitGuard` is dropped.
const NOTIFIED: i32 = 2;

/// The event has been interrupted and will wake up.
///
///  * Transitions to `READY` when `EventWaitGuard` is dropped.
const INTERRUPTED: i32 = 3;

/// The event has been requeued to a secondary futex target with a new PI owner.
///
///  * Transitions to `READY` when `EventWaitGuard` is dropped.
const REQUEUED: i32 = 4;

/// The event is waiting on the primary `futex` and allows dynamic PI owner assignment via
/// `assign_new_owner`.
///
///  * Transitions to `NOTIFIED` after `notify`.
///  * Transitions to `INTERRUPTED` after `interrupt`.
///  * Transitions to `REQUEUED` after `assign_new_owner` (on the primary `futex`; `requeue_target`
///    then transitions to `WAITING`).
///  * Transitions to `READY` when `EventWaitGuard` is dropped (either at the end of `block_until`
///    or if dropped early).
const WAITING_REQUEUEABLE: i32 = 5;

/// A guard object to enforce that clients call `begin_wait` before `block_until` (or
/// `notify_and_block_until`).
///
/// Dropping the guard (whether at the end of `block_until` / `notify_and_block_until` or on an
/// early abort before blocking) resets the underlying [`InterruptibleEvent`] back to the `READY`
/// state so it can be reused.
#[must_use = "call block_until or notify_and_block_until to advance the event state machine"]
#[derive(Debug)]
pub struct EventWaitGuard<'a> {
    event: &'a InterruptibleEvent,
}

impl Drop for EventWaitGuard<'_> {
    fn drop(&mut self) {
        self.event.reset();
    }
}

impl<'a> EventWaitGuard<'a> {
    /// The underlying event associated with this guard.
    pub fn event(&self) -> &'a InterruptibleEvent {
        self.event
    }

    /// Returns the owner of the underlying futex, if any.
    pub fn get_owner(&self) -> Option<zx::Koid> {
        self.event.get_owner()
    }

    /// Enables dynamic PI owner assignment via [`InterruptibleEvent::assign_new_owner`] for
    /// this wait cycle if the event is still in `WAITING`.
    pub fn allow_requeue(&mut self) {
        let _ = self.event.futex.compare_exchange(
            WAITING,
            WAITING_REQUEUEABLE,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }

    /// Block the thread until either `deadline` expires, the event is notified, or the event is
    /// interrupted.
    pub fn block_until(
        self,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), WakeReason> {
        self.event.block_until_with_cleaner(new_owner, deadline, StackCleaner::global())
    }

    /// Notify `wake_event` and block the thread until either `deadline` expires, this event is
    /// notified, or this event is interrupted.
    pub fn notify_and_block_until(
        self,
        wake_event: &InterruptibleEvent,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), WakeReason> {
        self.event.notify_and_wait(wake_event, self, new_owner, deadline)
    }

    #[cfg(test)]
    pub(crate) fn block_until_with_cleaner(
        self,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
        cleaner: &StackCleaner,
    ) -> Result<(), WakeReason> {
        self.event.block_until_with_cleaner(new_owner, deadline, cleaner)
    }
}

/// A description of why a `block_until` returned without the event being notified.
#[derive(Debug, PartialEq, Eq)]
pub enum WakeReason {
    /// `block_until` returned because another thread interrupted the wait using `interrupt`.
    Interrupted,

    /// `block_until` returned because the given deadline expired.
    DeadlineExpired,
}

impl Default for InterruptibleEvent {
    fn default() -> Self {
        InterruptibleEvent {
            futex: zx::Futex::new(READY),
            requeue_target: zx::Futex::new(READY),
            requeue_owner: LockDepMutex::new(None),
        }
    }
}

struct LoadedState<'a> {
    futex: &'a zx::Futex,
    state: i32,
    is_requeued: bool,
}

impl InterruptibleEvent {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Loads the active futex (`self.futex`, or `self.requeue_target` once `assign_new_owner` has
    /// transitioned `self.futex` to `REQUEUED`) together with its current state.
    fn load_state(&self) -> LoadedState<'_> {
        let state = self.futex.load(Ordering::Acquire);
        if state == REQUEUED {
            LoadedState {
                futex: &self.requeue_target,
                state: self.requeue_target.load(Ordering::Acquire),
                is_requeued: true,
            }
        } else {
            LoadedState { futex: &self.futex, state, is_requeued: false }
        }
    }

    /// Returns the owner of the active underlying futex, if any.
    pub fn get_owner(&self) -> Option<zx::Koid> {
        self.load_state().futex.get_owner()
    }

    /// Called to initiate a wait cycle that does not allow dynamic PI owner assignment via
    /// [`Self::assign_new_owner`] unless [`EventWaitGuard::allow_requeue`] is called.
    ///
    /// Calls to [`Self::notify`] or [`Self::interrupt`] after this function returns, and before the
    /// returned [`EventWaitGuard`] is dropped, will cause the event to wake up. Calls that complete
    /// while the event is idle (before `begin_wait` or after the previous `EventWaitGuard` has been
    /// dropped) are ignored.
    ///
    /// Calls to [`Self::assign_new_owner`] during a wait started with `begin_wait` fail with
    /// `Err(zx::Status::BAD_STATE)` unless [`EventWaitGuard::allow_requeue`] is called, preserving
    /// any PI owner passed directly to [`EventWaitGuard::block_until`]. Use
    /// [`Self::begin_wait_requeueable`] when dynamic PI owner assignment is needed.
    ///
    /// When reusing an `InterruptibleEvent` across multiple wait cycles, `notify` and `interrupt`
    /// are not tied to a specific wait cycle: an in-flight call intended for cycle `N` that races
    /// with cycle `N`'s guard drop and cycle `N + 1`'s `begin_wait` can apply to cycle `N + 1`.
    /// Callers reusing an event must tolerate spurious wakeups from a late `notify` (or late
    /// `interrupt`).
    ///
    /// Once called, neither `begin_wait` nor `begin_wait_requeueable` can be called again until the
    /// returned [`EventWaitGuard`] is consumed by [`EventWaitGuard::block_until`] (or
    /// [`EventWaitGuard::notify_and_block_until`]) or dropped.
    ///
    /// # Panics
    ///
    /// Panics if a previous [`EventWaitGuard`] for this event has not yet been dropped.
    pub fn begin_wait(&self) -> EventWaitGuard<'_> {
        self.begin_wait_with_state(WAITING)
    }

    /// Called to initiate a wait cycle that allows dynamic PI owner assignment via
    /// [`Self::assign_new_owner`].
    ///
    /// Behaves like [`Self::begin_wait`], except [`Self::assign_new_owner`] can dynamically requeue
    /// the wait to assign a PI owner once during this wait cycle. Requeue eligibility is cleared
    /// automatically when the returned [`EventWaitGuard`] is dropped (or once `assign_new_owner`,
    /// `notify`, or `interrupt` transitions the event out of `WAITING_REQUEUEABLE`).
    ///
    /// # Panics
    ///
    /// Panics if a previous [`EventWaitGuard`] for this event has not yet been dropped.
    pub fn begin_wait_requeueable(&self) -> EventWaitGuard<'_> {
        self.begin_wait_with_state(WAITING_REQUEUEABLE)
    }

    fn begin_wait_with_state(&self, initial_state: i32) -> EventWaitGuard<'_> {
        self.requeue_target.store(READY, Ordering::Relaxed);
        self.futex
            .compare_exchange(READY, initial_state, Ordering::AcqRel, Ordering::Relaxed)
            .expect("Tried to begin waiting on an event when not ready.");
        EventWaitGuard { event: self }
    }

    /// Assigns `new_owner` as the Priority Inheritance (PI) owner for waiting thread(s).
    ///
    /// If the event is in a requeueable wait (started via [`Self::begin_wait_requeueable`], or via
    /// [`Self::begin_wait`] followed by [`EventWaitGuard::allow_requeue`]), this
    /// dynamically requeues any threads waiting on `futex` to `requeue_target`, designating
    /// `new_owner` as the futex PI owner.
    ///
    /// This establishes Zircon Priority Inheritance (PI) from the waiting thread(s) to
    /// `new_owner` when the owner was not known when waiting began.
    ///
    /// Note: This can only succeed once per [`Self::begin_wait_requeueable`] cycle (while `futex`
    /// is `WAITING_REQUEUEABLE`). Waits started with [`Self::begin_wait`] (unless
    /// [`EventWaitGuard::allow_requeue`] is called), idle events, and events
    /// that have already been requeued or woken return `Err(zx::Status::BAD_STATE)`.
    ///
    /// # Event Reuse and Cycle Turnover
    ///
    /// `assign_new_owner` is not bound to a specific wait-cycle token. Waits started with
    /// [`Self::begin_wait`] use `WAITING` rather than `WAITING_REQUEUEABLE` (unless
    /// [`EventWaitGuard::allow_requeue`] is called), so an in-flight
    /// `assign_new_owner` from an earlier cycle cannot requeue them or override a known `new_owner`
    /// passed to [`EventWaitGuard::block_until`]. However, if an `InterruptibleEvent` is reused
    /// across consecutive [`Self::begin_wait_requeueable`] cycles, an in-flight `assign_new_owner`
    /// from cycle `N` that races with cycle `N`'s [`EventWaitGuard`] drop and cycle `N + 1`'s
    /// `begin_wait_requeueable` can still succeed against cycle `N + 1`.
    ///
    /// TODO(https://fxbug.dev/542307988): Replace this requeue pattern with a dedicated Zircon
    /// syscall to assign a new owner to a futex with waiting threads once available.
    pub fn assign_new_owner(&self, new_owner: &Arc<zx::Thread>) -> Result<(), zx::Status> {
        if self.futex.load(Ordering::Relaxed) != WAITING_REQUEUEABLE {
            return Err(zx::Status::BAD_STATE);
        }
        // Hold `requeue_owner` across the `WAITING_REQUEUEABLE -> REQUEUED` transition,
        // `zx_futex_requeue`, and `requeue_target` initialization so that any thread in
        // `block_until` or `reset` that observes `futex == REQUEUED` and locks `requeue_owner` is
        // serialized after the requeue completes (with kernel Priority Inheritance from
        // `fuchsia_sync::Mutex` if `assign_new_owner` was preempted).
        let mut requeue_owner = self.requeue_owner.lock();
        if self
            .futex
            .compare_exchange(WAITING_REQUEUEABLE, REQUEUED, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            *requeue_owner = Some(Arc::clone(new_owner));
            let res =
                self.futex.requeue(0, REQUEUED, &self.requeue_target, u32::MAX, Some(new_owner));
            // Setting `requeue_target` to `WAITING` after `zx_futex_requeue` ensures that any
            // concurrent `wake()` loop does not issue `requeue_target.wake_all()` until after the
            // kernel wait queue transfer has completed.
            self.requeue_target.store(WAITING, Ordering::Release);
            res
        } else {
            Err(zx::Status::BAD_STATE)
        }
    }

    /// Returns whether `begin_wait` or `begin_wait_requeueable` has been called and the event has
    /// not yet been notified, interrupted, or reset.
    pub fn is_waiting(&self) -> bool {
        let LoadedState { state, is_requeued, .. } = self.load_state();
        // Treat `READY && is_requeued` as waiting: `assign_new_owner` has already claimed `futex`
        // (`REQUEUED`) and is in the middle of transferring waiters before storing `WAITING` into
        // `requeue_target`.
        matches!(state, WAITING | WAITING_REQUEUEABLE) || (state == READY && is_requeued)
    }

    fn reset(&self) {
        // `reset()` is only called when dropping `EventWaitGuard` (either at the end of
        // `block_until` or if the guard is dropped before blocking), which is the unique guard
        // created by `begin_wait` / `begin_wait_requeueable` (when `futex == READY`). Because
        // `futex` is not set back to `READY` until the end of this function, at most one thread can
        // execute `reset()` at a time.
        //
        // `assign_new_owner` can only transition `futex` to `REQUEUED` from `WAITING_REQUEUEABLE`,
        // so we only need to serialize against `assign_new_owner` when `futex` is
        // `WAITING_REQUEUEABLE` or `REQUEUED`.
        //
        // `WAITING -> WAITING_REQUEUEABLE` can only occur via `EventWaitGuard::allow_requeue`,
        // which takes `&mut self` on this unique guard and therefore cannot race with `Drop` /
        // `reset()`. Once `futex` transitions out of `WAITING`, it never returns to `WAITING`
        // during the cycle, so `load(Relaxed)` must observe `WAITING` (if the guard drops without
        // transitioning, e.g. on `WakeReason::DeadlineExpired`, an early `EINTR` before blocking,
        // or an unused guard), `WAITING_REQUEUEABLE`, `REQUEUED`,
        // `NOTIFIED`, or `INTERRUPTED`.
        let observed = self.futex.load(Ordering::Relaxed);
        if matches!(observed, WAITING_REQUEUEABLE | REQUEUED) {
            if self.futex.swap(NOTIFIED, Ordering::AcqRel) == REQUEUED {
                *self.requeue_owner.lock() = None;
            }
            self.requeue_target.store(READY, Ordering::Relaxed);
        }
        // Use `Ordering::Release` so clearing `requeue_owner` and resetting `requeue_target`
        // happen-before a subsequent `begin_wait*()`'s `AcqRel` CAS from `READY`.
        self.futex.store(READY, Ordering::Release);
    }

    fn block_until_with_cleaner(
        &self,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
        cleaner: &StackCleaner,
    ) -> Result<(), WakeReason> {
        self.wait_with_cleaner(None, new_owner, deadline, cleaner)
    }

    fn wait_with_cleaner(
        &self,
        pending_wake_futex: Option<&zx::Futex>,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
        cleaner: &StackCleaner,
    ) -> Result<(), WakeReason> {
        let loaded = self.load_state();
        match loaded.state {
            NOTIFIED => {
                if let Some(wake_futex) = pending_wake_futex {
                    wake_futex.wake_all();
                }
                return Ok(());
            }
            INTERRUPTED => {
                if let Some(wake_futex) = pending_wake_futex {
                    wake_futex.wake_all();
                }
                return Err(WakeReason::Interrupted);
            }
            WAITING | WAITING_REQUEUEABLE => {}
            READY if loaded.is_requeued => {}
            other => panic!("Unexpected event state: {other}"),
        }
        if deadline <= zx::MonotonicInstant::ZERO {
            return self.wait_loop(pending_wake_futex, new_owner, deadline, loaded, None);
        }
        cleaner.with_interruptible_event(self, |clean_guard| {
            self.wait_loop(pending_wake_futex, new_owner, deadline, loaded, Some(clean_guard))
        })
    }

    /// Notifies `wake_event` and blocks the current thread on `self` in a single `zx_futex_swap`
    /// syscall.
    ///
    /// If `wake_event` is currently waiting (`WAITING` or `WAITING_REQUEUEABLE`, including on its
    /// `requeue_target`), transitions `wake_event`'s active futex word to `NOTIFIED` and wakes a
    /// waiter on `wake_event` while atomically entering the wait on `self` (with optional PI owner
    /// `new_owner`, or the owner assigned via `assign_new_owner` if `self` has already been
    /// requeued). Otherwise, it only waits on `self`.
    ///
    /// If `self` is already notified or interrupted before entering the kernel, `zx_futex_swap` is
    /// skipped and `wake_event` is notified and woken with `zx_futex_wake`. If `self` transitions
    /// concurrently before `zx_futex_swap` checks it (`ZX_ERR_BAD_STATE`), `wake_event` is still
    /// notified and woken.
    pub fn notify_and_wait(
        &self,
        wake_event: &InterruptibleEvent,
        guard: EventWaitGuard<'_>,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
    ) -> Result<(), WakeReason> {
        assert!(
            std::ptr::eq(self, guard.event),
            "EventWaitGuard does not belong to this InterruptibleEvent"
        );
        let _guard = guard;
        self.wait_with_cleaner(
            wake_event.prepare_wake(NOTIFIED),
            new_owner,
            deadline,
            StackCleaner::global(),
        )
    }

    fn wait_loop<'a>(
        &'a self,
        mut pending_wake_futex: Option<&zx::Futex>,
        new_owner: Option<&zx::Thread>,
        deadline: zx::MonotonicInstant,
        mut loaded: LoadedState<'a>,
        clean_guard: Option<&StackCleanGuard<'_>>,
    ) -> Result<(), WakeReason> {
        // We need to loop around the call to zx_futex_wait (and zx_futex_swap) because we can
        // receive spurious wakeups or stack-clean wakes from the low-frequency sweeper.
        loop {
            let LoadedState { futex: target_futex, state, is_requeued } = loaded;
            let expected_state = match state {
                WAITING | WAITING_REQUEUEABLE => state,
                // If `assign_new_owner()` set `futex = REQUEUED` before `requeue_target` was
                // initialized to `WAITING`, `state` briefly reads `READY`; locking `requeue_owner`
                // below serializes behind `assign_new_owner()` completing the transition.
                READY if is_requeued => WAITING,
                NOTIFIED => {
                    if let Some(wake_futex) = pending_wake_futex.take() {
                        wake_futex.wake_all();
                    }
                    return Ok(());
                }
                INTERRUPTED => {
                    if let Some(wake_futex) = pending_wake_futex.take() {
                        wake_futex.wake_all();
                    }
                    return Err(WakeReason::Interrupted);
                }
                other => panic!("Unexpected event state: {other}"),
            };

            if let Some(guard) = clean_guard
                && guard.take_clean_requested(Ordering::Relaxed)
            {
                starnix_stack::clean_stack();
                loaded = self.load_state();
                continue;
            }

            let requeued_owner = if is_requeued { self.requeue_owner.lock().clone() } else { None };
            let effective_owner = if is_requeued { requeued_owner.as_deref() } else { new_owner };

            let wait_result = if pending_wake_futex
                .is_some_and(|wf| !std::ptr::eq(wf, target_futex))
            {
                let wake_futex = pending_wake_futex.take().unwrap();
                wake_futex.wake_and_wait(target_futex, expected_state, effective_owner, deadline)
            } else {
                if let Some(wake_futex) = pending_wake_futex.take() {
                    wake_futex.wake_all();
                }
                target_futex.wait(expected_state, effective_owner, deadline)
            };

            match wait_result {
                // The deadline expired while we were sleeping.
                Err(zx::Status::TIMED_OUT) => return Err(WakeReason::DeadlineExpired),
                // The value changed before we went to sleep, or we woke up (possibly due to a
                // stack-clean sweep or a spurious wakeup); the next iteration re-loads the active
                // futex and state via `load_state()`. If `zx_futex_swap` returned `BAD_STATE`, the
                // kernel already performed the wake of `wake_futex`.
                Err(zx::Status::BAD_STATE) | Ok(()) => {}
                Err(e) => panic!("Unexpected error from zx_futex_wait/zx_futex_swap: {e}"),
            }
            loaded = self.load_state();
        }
    }

    /// Wakes a thread blocked in [`EventWaitGuard::block_until`] so it can call
    /// `starnix_stack::clean_stack()` without altering the event's wait state.
    pub(crate) fn wake_for_stack_clean(&self) {
        loop {
            let LoadedState { futex, state, is_requeued } = self.load_state();
            match state {
                WAITING | WAITING_REQUEUEABLE => {
                    futex.wake_all();
                    // If `assign_new_owner()` concurrently transitioned `self.futex` to `REQUEUED`
                    // and moved the waiter onto `self.requeue_target` before `wake_all()`, loop
                    // once more to wake `self.requeue_target`.
                    if !is_requeued && self.futex.load(Ordering::Acquire) == REQUEUED {
                        continue;
                    }
                    return;
                }
                // If `assign_new_owner()` is mid-transition (`REQUEUED` with `requeue_target ==
                // READY`), return without yielding so we do not hold `SWEEPER_BUSY` (which could
                // stall an exiting waiter before `reset()` boosts the assigner). `CLEAN_REQUESTED`
                // stays set and `CLEANED` stays unset, so the next epoch retries.
                READY | NOTIFIED | INTERRUPTED => return,
                other => panic!("Unexpected event state: {other}"),
            }
        }
    }

    /// Wake up the event normally.
    ///
    /// If this function completes while no wait cycle is active (before `begin_wait` /
    /// `begin_wait_requeueable` or after the [`EventWaitGuard`] is dropped), this notification is
    /// ignored; when an event is reused, an in-flight call racing with cycle turnover may wake the
    /// next wait cycle. Calling this function repeatedly within a cycle has no additional effect.
    /// If both `notify` and `interrupt` are called, the state observed by `block_until` is a race.
    pub fn notify(&self) {
        self.wake(NOTIFIED);
    }

    /// Wake up the event because of an interruption.
    ///
    /// If this function completes while no wait cycle is active (before `begin_wait` /
    /// `begin_wait_requeueable` or after the [`EventWaitGuard`] is dropped), this interruption is
    /// ignored; when an event is reused, an in-flight call racing with cycle turnover may interrupt
    /// the next wait cycle. Calling this function repeatedly within a cycle has no additional
    /// effect. If both `notify` and `interrupt` are called, the state observed by `block_until` is
    /// a race.
    pub fn interrupt(&self) {
        self.wake(INTERRUPTED);
    }

    /// Transitions the active futex word to `state` (`NOTIFIED` or `INTERRUPTED`) if the event is
    /// currently waiting, returning a reference to the futex word that must be woken in the kernel.
    fn prepare_wake(&self, state: i32) -> Option<&zx::Futex> {
        // Check `self.futex` in Shared cache state before attempting `compare_exchange` to avoid
        // unnecessary exclusive cache-line invalidations when the event is already READY,
        // NOTIFIED, or INTERRUPTED (see <https://marabos.nl/atomics/hardware.html#failing-compare-exchange>).
        //
        // When `assign_new_owner()` transitions `futex` to `REQUEUED`, there is a brief window
        // before `requeue_target` transitions to `WAITING` (or while `reset()` transitions back to
        // `READY`), so we yield and re-check `load_state()` until the transition settles.
        loop {
            let LoadedState { futex, state: current_state, is_requeued } = self.load_state();
            match current_state {
                NOTIFIED | INTERRUPTED => return None,
                READY if !is_requeued => return None,
                READY => std::thread::yield_now(),
                WAITING | WAITING_REQUEUEABLE => {
                    if futex
                        .compare_exchange(
                            current_state,
                            state,
                            Ordering::Release,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        return Some(futex);
                    }
                }
                other => panic!("Unexpected event state: {other}"),
            }
        }
    }

    fn wake(&self, state: i32) {
        if let Some(futex) = self.prepare_wake(state) {
            futex.wake_all();
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::stack_cleaner::TestStackCleaner;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn test_wait_block_and_notify() {
        let event = InterruptibleEvent::new();

        let guard = event.begin_wait();

        let other_event = Arc::clone(&event);
        let thread = std::thread::spawn(move || {
            other_event.notify();
        });

        guard.block_until(None, zx::MonotonicInstant::INFINITE).expect("failed to be notified");
        thread.join().expect("failed to join thread");
    }

    #[test]
    fn test_wait_block_and_interrupt() {
        let event = InterruptibleEvent::new();

        let guard = event.begin_wait();

        let other_event = Arc::clone(&event);
        let thread = std::thread::spawn(move || {
            other_event.interrupt();
        });

        let result = guard.block_until(None, zx::MonotonicInstant::INFINITE);
        assert_eq!(result, Err(WakeReason::Interrupted));
        thread.join().expect("failed to join thread");
    }

    #[test]
    fn test_wait_block_and_timeout() {
        let event = InterruptibleEvent::new();

        let guard = event.begin_wait();
        let result = guard
            .block_until(None, zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20)));
        assert_eq!(result, Err(WakeReason::DeadlineExpired));
    }

    fn wait_until_futex_blocked(thread: &zx::Thread) {
        while thread.info().unwrap().state != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn test_notify_and_wait_round_trip() {
        let caller_event = InterruptibleEvent::new();
        let server_event = InterruptibleEvent::new();
        let server_guard = server_event.begin_wait();
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();

        std::thread::scope(|s| {
            let server_thread = s.spawn(|| {
                let (server_handle, server_koid) = fuchsia_runtime::with_thread_self(|thread| {
                    (
                        thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                        thread.koid().unwrap(),
                    )
                });
                handle_tx.send(server_handle).unwrap();
                server_guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
                while caller_event.get_owner() != Some(server_koid) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let repark_guard = server_event.begin_wait();
                // Reply + park via `notify_and_wait`, waking `caller_event` and parking on
                // `server_event`.
                server_event.notify_and_wait(
                    &caller_event,
                    repark_guard,
                    None,
                    zx::MonotonicInstant::INFINITE,
                )
            });

            let server_handle = handle_rx.recv().unwrap();
            wait_until_futex_blocked(&server_handle);
            let caller_guard = caller_event.begin_wait();
            caller_guard
                .notify_and_block_until(
                    &server_event,
                    Some(&server_handle),
                    zx::MonotonicInstant::INFINITE,
                )
                .expect("caller should be woken by server notify_and_wait");
            server_event.notify();
            assert_eq!(server_thread.join().unwrap(), Ok(()));
        });
    }

    #[test]
    fn test_allow_requeue_enables_dynamic_pi_owner() {
        let event = InterruptibleEvent::new();
        let (root_thread_handle, root_thread_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });

        let event_for_blocked_thread = Arc::clone(&event);
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        let (allow_tx, allow_rx) = std::sync::mpsc::channel();
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let blocked_thread = std::thread::spawn(move || {
            let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let mut guard = event_for_blocked_thread.begin_wait();
            waiting_tx.send(()).unwrap();
            allow_rx.recv().unwrap();
            guard.allow_requeue();
            handle_tx.send(thread_handle).unwrap();
            guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        });

        waiting_rx.recv().unwrap();
        // Before `allow_requeue`, `begin_wait` rejects dynamic owner assignment.
        assert_eq!(event.assign_new_owner(&root_thread_handle), Err(zx::Status::BAD_STATE));
        allow_tx.send(()).unwrap();

        let blocked_thread_handle = handle_rx.recv().unwrap();
        wait_until_futex_blocked(&blocked_thread_handle);

        // After `allow_requeue`, dynamic owner assignment succeeds and transfers PI ownership.
        event.assign_new_owner(&root_thread_handle).unwrap();
        while event.get_owner() != Some(root_thread_koid) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        event.notify();
        blocked_thread.join().unwrap();

        // `allow_requeue` after `notify` does not revert `NOTIFIED` back to `WAITING_REQUEUEABLE`.
        let mut guard = event.begin_wait();
        event.notify();
        guard.allow_requeue();
        assert_eq!(event.assign_new_owner(&root_thread_handle), Err(zx::Status::BAD_STATE));
        assert_eq!(guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
    }

    #[test]
    fn test_notify_and_wait_still_wakes_when_self_already_notified_or_interrupted() {
        // Case 1: `self` is already NOTIFIED before `notify_and_wait` enters the kernel.
        let wake_event = InterruptibleEvent::new();
        let self_event = InterruptibleEvent::new();
        let wake_for_waiter = Arc::clone(&wake_event);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let guard = wake_for_waiter.begin_wait();
            ready_tx.send(thread_handle).unwrap();
            guard.block_until(None, zx::MonotonicInstant::INFINITE)
        });
        let waiter_handle = ready_rx.recv().unwrap();
        wait_until_futex_blocked(&waiter_handle);

        let self_guard = self_event.begin_wait();
        self_event.notify();
        assert_eq!(
            self_event.notify_and_wait(
                &wake_event,
                self_guard,
                None,
                zx::MonotonicInstant::INFINITE,
            ),
            Ok(())
        );
        assert_eq!(waiter.join().unwrap(), Ok(()));

        // Case 2: `self` is already INTERRUPTED before `notify_and_wait` enters the kernel.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let wake_for_waiter = Arc::clone(&wake_event);
        let waiter = std::thread::spawn(move || {
            let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let guard = wake_for_waiter.begin_wait();
            ready_tx.send(thread_handle).unwrap();
            guard.block_until(None, zx::MonotonicInstant::INFINITE)
        });
        let waiter_handle = ready_rx.recv().unwrap();
        wait_until_futex_blocked(&waiter_handle);

        let self_guard = self_event.begin_wait();
        self_event.interrupt();
        assert_eq!(
            self_event.notify_and_wait(
                &wake_event,
                self_guard,
                None,
                zx::MonotonicInstant::INFINITE,
            ),
            Err(WakeReason::Interrupted)
        );
        assert_eq!(waiter.join().unwrap(), Ok(()));
    }

    #[test]
    fn test_notify_and_wait_with_requeued_events() {
        let (main_handle, main_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });

        // Case 1: `wake_event` has been requeued onto `requeue_target` before `notify_and_wait`.
        let wake_event = InterruptibleEvent::new();
        let caller_event = InterruptibleEvent::new();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let (waiter_handle, waiter_koid) = fuchsia_runtime::with_thread_self(|thread| {
                    (
                        thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
                        thread.koid().unwrap(),
                    )
                });
                let guard = wake_event.begin_wait_requeueable();
                tx.send((waiter_handle, waiter_koid)).unwrap();
                let res = guard.block_until(None, zx::MonotonicInstant::INFINITE);
                while caller_event.get_owner() != Some(waiter_koid) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                caller_event.notify();
                res
            });

            let (waiter_handle, _waiter_koid) = rx.recv().unwrap();
            wait_until_futex_blocked(&waiter_handle);
            wake_event.assign_new_owner(&main_handle).unwrap();
            while wake_event.get_owner() != Some(main_koid) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }

            let caller_guard = caller_event.begin_wait();
            assert_eq!(
                caller_guard.notify_and_block_until(
                    &wake_event,
                    Some(&waiter_handle),
                    zx::MonotonicInstant::INFINITE,
                ),
                Ok(())
            );
            assert_eq!(waiter.join().unwrap(), Ok(()));
        });

        // Case 2: `self` has been requeued before `notify_and_wait`, propagating `requeue_owner`.
        let wake_event = InterruptibleEvent::new();
        let self_event = InterruptibleEvent::new();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                let (waiter_handle, waiter_koid) = fuchsia_runtime::with_thread_self(|thread| {
                    (
                        Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                        thread.koid().unwrap(),
                    )
                });
                let guard = wake_event.begin_wait();
                tx.send((waiter_handle, waiter_koid)).unwrap();
                let res = guard.block_until(None, zx::MonotonicInstant::INFINITE);
                while self_event.get_owner() != Some(waiter_koid) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                self_event.notify();
                res
            });

            let (waiter_handle, _waiter_koid) = rx.recv().unwrap();
            wait_until_futex_blocked(&waiter_handle);

            let self_guard = self_event.begin_wait_requeueable();
            self_event.assign_new_owner(&waiter_handle).unwrap();
            assert_eq!(
                self_event.notify_and_wait(
                    &wake_event,
                    self_guard,
                    None,
                    zx::MonotonicInstant::INFINITE,
                ),
                Ok(())
            );
            assert_eq!(waiter.join().unwrap(), Ok(()));
        });
    }

    #[test]
    fn test_notify_and_wait_timeout_and_interrupt() {
        // Case 1: `notify_and_wait` times out on `self` while still waking `wake_event`.
        let wake_event = InterruptibleEvent::new();
        let self_event = InterruptibleEvent::new();
        let wake_for_waiter = Arc::clone(&wake_event);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let guard = wake_for_waiter.begin_wait();
            ready_tx.send(thread_handle).unwrap();
            guard.block_until(None, zx::MonotonicInstant::INFINITE)
        });
        let waiter_handle = ready_rx.recv().unwrap();
        wait_until_futex_blocked(&waiter_handle);

        let self_guard = self_event.begin_wait();
        assert_eq!(
            self_event.notify_and_wait(
                &wake_event,
                self_guard,
                None,
                zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(10)),
            ),
            Err(WakeReason::DeadlineExpired)
        );
        assert_eq!(waiter.join().unwrap(), Ok(()));

        // Case 2: `notify_and_wait` is interrupted while blocked in `zx_futex_swap`, after waking
        // `wake_event`.
        let caller_handle = fuchsia_runtime::with_thread_self(|thread| {
            thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
        });
        let wake_for_waiter = Arc::clone(&wake_event);
        let self_for_waiter = Arc::clone(&self_event);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let guard = wake_for_waiter.begin_wait();
            ready_tx.send(thread_handle).unwrap();
            let res = guard.block_until(None, zx::MonotonicInstant::INFINITE);
            wait_until_futex_blocked(&caller_handle);
            self_for_waiter.interrupt();
            res
        });
        let waiter_handle = ready_rx.recv().unwrap();
        wait_until_futex_blocked(&waiter_handle);

        let self_guard = self_event.begin_wait();
        assert_eq!(
            self_event.notify_and_wait(
                &wake_event,
                self_guard,
                None,
                zx::MonotonicInstant::INFINITE,
            ),
            Err(WakeReason::Interrupted)
        );
        assert_eq!(waiter.join().unwrap(), Ok(()));
    }

    #[test]
    fn futex_ownership_is_transferred() {
        let event = Arc::new(InterruptibleEvent::new());

        let (root_thread_handle, root_thread_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(), thread.koid().unwrap())
        });

        let event_for_blocked_thread = event.clone();

        let blocked_thread = std::thread::spawn(move || {
            let event = event_for_blocked_thread;
            let guard = event.begin_wait();
            guard.block_until(Some(&root_thread_handle), zx::MonotonicInstant::INFINITE).unwrap();
        });

        // Wait for the correct owner to appear.
        // TODO(b/502692311): Replace this polling loop if it starts timing out.
        while event.get_owner() != Some(root_thread_koid) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        event.notify();
        blocked_thread.join().unwrap();
    }

    #[test]
    fn stale_pi_owner_is_noop() {
        let mut new_owner = None;
        std::thread::scope(|s| {
            s.spawn(|| {
                new_owner = Some(
                    fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::SAME_RIGHTS)
                    })
                    .unwrap(),
                );
            });
        });
        let new_owner = new_owner.unwrap();

        let event = InterruptibleEvent::new();
        let guard = event.begin_wait();
        let result = guard.block_until(
            Some(&new_owner),
            zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20)),
        );
        assert_eq!(result, Err(WakeReason::DeadlineExpired));
    }

    #[test]
    fn futex_ownership_is_transferred_via_requeue() {
        let event = Arc::new(InterruptibleEvent::new());

        let (root_thread_handle, root_thread_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });

        let event_for_blocked_thread = event.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        let blocked_thread = std::thread::spawn(move || {
            let (thread_handle, _) = fuchsia_runtime::with_thread_self(|thread| {
                (thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(), thread.koid().unwrap())
            });
            tx.send(thread_handle).unwrap();
            let event = event_for_blocked_thread;
            let guard = event.begin_wait_requeueable();
            guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        });

        // Wait until the thread starts sleeping on the primary futex in the kernel.
        let blocked_thread_handle = rx.recv().unwrap();
        while blocked_thread_handle.info().unwrap().state
            != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Dynamically assign PI ownership to root_thread_handle.
        event.assign_new_owner(&root_thread_handle).unwrap();

        // Wait for the correct requeue owner to appear.
        while event.get_owner() != Some(root_thread_koid) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        event.notify();
        blocked_thread.join().unwrap();
    }

    #[test]
    fn concurrent_wait_wake_assign_new_owner_stress_test() {
        let root_thread_handle = fuchsia_runtime::with_thread_self(|thread| {
            Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
        });

        for _ in 0..200 {
            let event = Arc::new(InterruptibleEvent::new());
            let barrier = Arc::new(std::sync::Barrier::new(2));

            let event_waiter = event.clone();
            let event_assign = event.clone();
            let event_waker = event.clone();
            let barrier_assign = barrier.clone();
            let barrier_waker = barrier.clone();
            let thread_handle = Arc::clone(&root_thread_handle);

            let waiter = std::thread::spawn(move || {
                let guard = event_waiter.begin_wait_requeueable();
                let _ = guard.block_until(None, zx::MonotonicInstant::INFINITE);
            });

            while event.futex.load(Ordering::Relaxed) != WAITING_REQUEUEABLE {
                std::thread::yield_now();
            }

            let assigner = std::thread::spawn(move || {
                barrier_assign.wait();
                let _ = event_assign.assign_new_owner(&thread_handle);
            });

            let waker = std::thread::spawn(move || {
                barrier_waker.wait();
                event_waker.notify();
            });

            assigner.join().unwrap();
            waker.join().unwrap();
            waiter.join().unwrap();
        }
    }

    #[test]
    fn futex_ownership_is_transferred_when_requeued_before_block() {
        let event = InterruptibleEvent::new();

        let (root_thread_handle, root_thread_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });

        let event_for_blocked_thread = Arc::clone(&event);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let blocked_thread = std::thread::spawn(move || {
            let guard = event_for_blocked_thread.begin_wait_requeueable();
            ready_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        });

        // Call `assign_new_owner` after `begin_wait_requeueable()`, before `block_until()`.
        ready_rx.recv().unwrap();
        event.assign_new_owner(&root_thread_handle).unwrap();
        go_tx.send(()).unwrap();

        while event.get_owner() != Some(root_thread_koid) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        event.notify();
        blocked_thread.join().unwrap();
    }

    #[fuchsia::test]
    fn test_wait_clean_stack_then_notify() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let event = InterruptibleEvent::new();
        let guard = event.begin_wait();
        let waiter_thread = TestStackCleaner::current_thread_handle();

        let other_event = Arc::clone(&event);
        let sweeper_cleaner = Arc::clone(&cleaner);
        let thread = std::thread::spawn(move || {
            scopeguard::defer! {
                other_event.notify();
            }
            sweeper_cleaner.wait_for_blocked_threads(1);
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Futex);
            assert!(sweeper_cleaner.advance_epoch_and_sweep());
            assert_eq!(sweeper_cleaner.wake_count(), 0);
            assert!(sweeper_cleaner.advance_epoch_and_sweep());
            assert_eq!(sweeper_cleaner.wake_count(), 1);
            sweeper_cleaner.wait_for_clean_count(1);
            assert!(!sweeper_cleaner.advance_epoch_and_sweep());
            assert_eq!(sweeper_cleaner.wake_count(), 1);
        });

        guard
            .block_until_with_cleaner(None, zx::MonotonicInstant::INFINITE, cleaner.cleaner())
            .expect("failed to be notified after clean_stack");
        thread.join().expect("failed to join thread");
        assert_eq!(cleaner.clean_count(), 1);
    }

    #[fuchsia::test]
    fn test_wait_clean_stack_then_interrupt() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let event = InterruptibleEvent::new();
        let guard = event.begin_wait();
        let waiter_thread = TestStackCleaner::current_thread_handle();

        let other_event = Arc::clone(&event);
        let sweeper_cleaner = Arc::clone(&cleaner);
        let thread = std::thread::spawn(move || {
            scopeguard::defer! {
                other_event.interrupt();
            }
            sweeper_cleaner.wait_for_blocked_threads(1);
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Futex);
            sweeper_cleaner.advance_epoch_and_sweep();
            sweeper_cleaner.advance_epoch_and_sweep();
            sweeper_cleaner.wait_for_clean_count(1);
        });

        let result =
            guard.block_until_with_cleaner(None, zx::MonotonicInstant::INFINITE, cleaner.cleaner());
        assert_eq!(result, Err(WakeReason::Interrupted));
        thread.join().expect("failed to join thread");
        assert_eq!(cleaner.clean_count(), 1);
    }

    #[fuchsia::test]
    fn test_wait_clean_stack_then_timeout() {
        TestStackCleaner::assert_clean_stack_then_timeout(
            zx::ThreadBlockType::Futex,
            |deadline, cleaner| {
                let event = InterruptibleEvent::new();
                let guard = event.begin_wait();
                assert_eq!(
                    guard.block_until_with_cleaner(None, deadline, cleaner),
                    Err(WakeReason::DeadlineExpired)
                );
            },
        );
    }

    fn assert_requeue_owner_preserved_across_clean_stack(assign_while_blocked: bool) {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let event = InterruptibleEvent::new();

        let (root_thread_handle, root_thread_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });

        let event_for_blocked_thread = Arc::clone(&event);
        let cleaner_for_blocked_thread = Arc::clone(&cleaner);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let blocked_thread = std::thread::spawn(move || {
            let thread_handle = TestStackCleaner::current_thread_handle();
            let guard = event_for_blocked_thread.begin_wait_requeueable();
            ready_tx.send(thread_handle).unwrap();
            if !assign_while_blocked {
                go_rx.recv().unwrap();
            }
            guard
                .block_until_with_cleaner(
                    None,
                    zx::MonotonicInstant::INFINITE,
                    cleaner_for_blocked_thread.cleaner(),
                )
                .unwrap();
        });
        scopeguard::defer! {
            event.notify();
        }

        let blocked_thread_handle = ready_rx.recv().unwrap();
        if assign_while_blocked {
            cleaner.wait_for_blocked_threads(1);
            TestStackCleaner::wait_for_thread_blocked(
                &blocked_thread_handle,
                zx::ThreadBlockType::Futex,
            );
            event.assign_new_owner(&root_thread_handle).unwrap();
        } else {
            event.assign_new_owner(&root_thread_handle).unwrap();
            go_tx.send(()).unwrap();
        }

        while event.get_owner() != Some(root_thread_koid) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        cleaner.wait_for_blocked_threads(1);
        TestStackCleaner::wait_for_thread_blocked(
            &blocked_thread_handle,
            zx::ThreadBlockType::Futex,
        );

        // Sweep across an epoch so the blocked thread wakes, calls `clean_stack()`, and re-waits
        // on `requeue_target` with the preserved PI owner.
        cleaner.advance_epoch_and_sweep();
        assert_eq!(cleaner.wake_count(), 0);
        cleaner.advance_epoch_and_sweep();
        assert_eq!(cleaner.wake_count(), 1);
        cleaner.wait_for_clean_count(1);

        TestStackCleaner::wait_for_thread_blocked(
            &blocked_thread_handle,
            zx::ThreadBlockType::Futex,
        );
        assert_eq!(event.get_owner(), Some(root_thread_koid));

        // Additional sweeps must not wake the already-clean waiter or disturb PI ownership.
        assert!(!cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 1);
        assert_eq!(event.get_owner(), Some(root_thread_koid));

        event.notify();
        blocked_thread.join().unwrap();
    }

    #[fuchsia::test]
    fn futex_requeue_owner_is_preserved_across_clean_stack() {
        assert_requeue_owner_preserved_across_clean_stack(false);
    }

    #[fuchsia::test]
    fn futex_requeue_owner_assigned_while_blocked_is_preserved_across_clean_stack() {
        assert_requeue_owner_preserved_across_clean_stack(true);
    }

    #[fuchsia::test]
    fn futex_known_owner_is_preserved_across_clean_stack() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let event = InterruptibleEvent::new();

        let (root_thread_handle, root_thread_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });

        let event_for_blocked_thread = Arc::clone(&event);
        let cleaner_for_blocked_thread = Arc::clone(&cleaner);
        let owner_for_blocked_thread = Arc::clone(&root_thread_handle);
        let (tx, rx) = std::sync::mpsc::channel();
        let blocked_thread = std::thread::spawn(move || {
            let thread_handle = TestStackCleaner::current_thread_handle();
            tx.send(thread_handle).unwrap();
            let guard = event_for_blocked_thread.begin_wait();
            guard
                .block_until_with_cleaner(
                    Some(&owner_for_blocked_thread),
                    zx::MonotonicInstant::INFINITE,
                    cleaner_for_blocked_thread.cleaner(),
                )
                .unwrap();
        });
        scopeguard::defer! {
            event.notify();
        }

        let blocked_thread_handle = rx.recv().unwrap();
        while event.get_owner() != Some(root_thread_koid) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        cleaner.advance_epoch_and_sweep();
        cleaner.advance_epoch_and_sweep();
        cleaner.wait_for_clean_count(1);

        TestStackCleaner::wait_for_thread_blocked(
            &blocked_thread_handle,
            zx::ThreadBlockType::Futex,
        );
        assert_eq!(event.get_owner(), Some(root_thread_koid));

        event.notify();
        blocked_thread.join().unwrap();
    }

    #[fuchsia::test]
    fn test_concurrent_requeue_and_sweep_stress() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let root_thread_handle = fuchsia_runtime::with_thread_self(|thread| {
            Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
        });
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

        for _ in 0..100 {
            let event = InterruptibleEvent::new();
            let barrier = Arc::new(std::sync::Barrier::new(2));

            let event_waiter = Arc::clone(&event);
            let cleaner_waiter = Arc::clone(&cleaner);
            let event_assign = Arc::clone(&event);
            let event_waker = Arc::clone(&event);
            let barrier_assign = Arc::clone(&barrier);
            let barrier_waker = Arc::clone(&barrier);
            let owner = Arc::clone(&root_thread_handle);

            let waiter = std::thread::spawn(move || {
                let guard = event_waiter.begin_wait_requeueable();
                guard
                    .block_until_with_cleaner(
                        None,
                        zx::MonotonicInstant::INFINITE,
                        cleaner_waiter.cleaner(),
                    )
                    .unwrap();
            });

            while event.futex.load(Ordering::Relaxed) != WAITING_REQUEUEABLE {
                std::thread::yield_now();
            }

            let assigner = std::thread::spawn(move || {
                barrier_assign.wait();
                let _ = event_assign.assign_new_owner(&owner);
            });
            let waker = std::thread::spawn(move || {
                barrier_waker.wait();
                event_waker.notify();
            });

            assigner.join().unwrap();
            waker.join().unwrap();
            waiter.join().unwrap();
            assert!(!event.is_waiting());
            assert_eq!(event.get_owner(), None);
        }

        done.store(true, Ordering::Relaxed);
        sweeper.join().unwrap();
    }

    #[test]
    fn test_stack_allocated_wait_notify_and_interrupt() {
        let event = InterruptibleEvent::default();
        let guard = event.begin_wait();
        std::thread::scope(|s| {
            s.spawn(|| {
                event.notify();
            });
            guard.block_until(None, zx::MonotonicInstant::INFINITE).expect("failed to be notified");
        });

        let guard = event.begin_wait();
        std::thread::scope(|s| {
            s.spawn(|| {
                event.interrupt();
            });
            let result = guard.block_until(None, zx::MonotonicInstant::INFINITE);
            assert_eq!(result, Err(WakeReason::Interrupted));
        });
    }

    #[test]
    fn test_is_waiting_during_requeue_transition() {
        let event = InterruptibleEvent::new();
        assert!(!event.is_waiting());

        let guard = event.begin_wait_requeueable();
        assert!(event.is_waiting());

        // Simulate the mid-transition window in `assign_new_owner` where `futex` has transitioned
        // to `REQUEUED` while `requeue_target` is still `READY`.
        event.futex.store(REQUEUED, Ordering::Release);
        assert_eq!(event.requeue_target.load(Ordering::Relaxed), READY);
        assert!(event.is_waiting());

        drop(guard);
        assert!(!event.is_waiting());

        let guard = event.begin_wait();
        event.notify();
        guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(!event.is_waiting());
    }

    #[fuchsia::test]
    fn test_clean_stack_retries_after_mid_requeue_skip() {
        let cleaner = Arc::new(TestStackCleaner::new_manual());
        let event = InterruptibleEvent::new();
        let (thread_tx, thread_rx) = std::sync::mpsc::channel();

        let waiter = {
            let cleaner = Arc::clone(&cleaner);
            let event = Arc::clone(&event);
            std::thread::spawn(move || {
                thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                let guard = event.begin_wait_requeueable();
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
            if event.futex.load(Ordering::Acquire) == REQUEUED {
                let _ = event.requeue_target.compare_exchange(
                    READY,
                    WAITING,
                    Ordering::Release,
                    Ordering::Relaxed,
                );
            }
            event.notify();
        }

        let waiter_thread = thread_rx.recv().unwrap();
        cleaner.wait_for_blocked_threads(1);
        TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Futex);

        // Simulate the mid-transition window in `assign_new_owner`: `futex` is `REQUEUED` and the
        // waiter has been requeued onto `requeue_target`, while `requeue_target` is still `READY`.
        event.futex.store(REQUEUED, Ordering::Release);
        event.futex.requeue(0, REQUEUED, &event.requeue_target, u32::MAX, None).unwrap();
        assert_eq!(event.requeue_target.load(Ordering::Relaxed), READY);
        assert!(event.is_waiting());

        // First tick advances past the waiter's entry epoch without waking it.
        assert!(cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 0);

        // Second tick attempts to wake during the mid-requeue window: `wake_for_stack_clean` skips
        // without waking `requeue_target`, leaving `CLEAN_REQUESTED` set and `CLEANED` unset.
        assert!(cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 1);
        assert_eq!(cleaner.slot_clean_flags(), (true, false));
        assert_eq!(cleaner.clean_count(), 0);
        assert_eq!(
            waiter_thread.info().unwrap().state,
            zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
        );

        // Finish the requeue transition; the next epoch retries and wakes the waiter to clean its
        // stack.
        event.requeue_target.store(WAITING, Ordering::Release);
        assert!(cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 2);
        cleaner.wait_for_clean_count(1);
        assert_eq!(cleaner.slot_clean_flags(), (false, true));
        assert!(!cleaner.advance_epoch_and_sweep());
        assert_eq!(cleaner.wake_count(), 2);

        event.notify();
        waiter.join().unwrap();
        assert!(!event.is_waiting());
    }

    #[test]
    fn test_dropping_wait_guard_resets_event() {
        let event = InterruptibleEvent::new();
        assert!(!event.is_waiting());
        {
            let _guard = event.begin_wait();
            assert!(event.is_waiting());
        }
        assert!(!event.is_waiting());

        let guard = event.begin_wait();
        event.notify();
        guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(!event.is_waiting());
    }

    #[test]
    fn test_dropping_requeued_wait_guard_releases_owner() {
        let event = InterruptibleEvent::new();
        let owner = fuchsia_runtime::with_thread_self(|thread| {
            Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
        });
        assert_eq!(Arc::strong_count(&owner), 1);

        {
            let _guard = event.begin_wait_requeueable();
            event.assign_new_owner(&owner).unwrap();
            assert!(event.is_waiting());
            assert_eq!(Arc::strong_count(&owner), 2);
        }

        assert!(!event.is_waiting());
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(event.get_owner(), None);

        let guard = event.begin_wait();
        event.notify();
        guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(!event.is_waiting());
    }

    #[test]
    fn test_notify_before_block_resets_event_for_reuse() {
        let event = InterruptibleEvent::new();

        let guard = event.begin_wait();
        event.notify();
        assert!(!event.is_waiting());
        guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(!event.is_waiting());

        let guard = event.begin_wait();
        event.notify();
        guard.block_until(None, zx::MonotonicInstant::INFINITE).unwrap();
        assert!(!event.is_waiting());
    }

    #[test]
    fn test_reuse_after_requeued_block() {
        const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);

        let event = InterruptibleEvent::new();
        let (owner, owner_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });
        assert_eq!(Arc::strong_count(&owner), 1);

        // Cycle 1: Real requeued block woken by `notify()`.
        let event_for_waiter = Arc::clone(&event);
        let (thread_tx, thread_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let guard = event_for_waiter.begin_wait_requeueable();
            thread_tx.send(thread_handle).unwrap();
            guard.block_until(None, zx::MonotonicInstant::INFINITE)
        });

        let waiter_handle = thread_rx.recv().unwrap();
        while waiter_handle.info().unwrap().state
            != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
        {
            std::thread::sleep(POLL_INTERVAL);
        }

        event.assign_new_owner(&owner).unwrap();
        assert_eq!(Arc::strong_count(&owner), 2);
        assert_eq!(event.get_owner(), Some(owner_koid));

        event.notify();
        assert_eq!(waiter.join().unwrap(), Ok(()));
        assert!(!event.is_waiting());
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(event.get_owner(), None);

        // Cycle 2: Reuse the same event for a second real requeued block woken by `interrupt()`.
        let event_for_waiter = Arc::clone(&event);
        let (thread_tx, thread_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
            });
            let guard = event_for_waiter.begin_wait_requeueable();
            thread_tx.send(thread_handle).unwrap();
            guard.block_until(None, zx::MonotonicInstant::INFINITE)
        });

        let waiter_handle = thread_rx.recv().unwrap();
        while waiter_handle.info().unwrap().state
            != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
        {
            std::thread::sleep(POLL_INTERVAL);
        }

        event.assign_new_owner(&owner).unwrap();
        assert_eq!(Arc::strong_count(&owner), 2);
        assert_eq!(event.get_owner(), Some(owner_koid));

        event.interrupt();
        assert_eq!(waiter.join().unwrap(), Err(WakeReason::Interrupted));
        assert!(!event.is_waiting());
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(event.get_owner(), None);
    }

    #[test]
    fn test_reuse_after_timeout_and_interrupt() {
        const SHORT_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(20);

        let event = InterruptibleEvent::new();

        // Spawn a distinct live thread to serve as a valid PI owner while the main thread blocks.
        let (owner_tx, owner_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let owner_thread = std::thread::spawn(move || {
            let handle = fuchsia_runtime::with_thread_self(|thread| {
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            });
            owner_tx.send(handle).unwrap();
            let _ = stop_rx.recv();
        });
        let owner = owner_rx.recv().unwrap();
        assert_eq!(Arc::strong_count(&owner), 1);

        // Cycle 1: Timeout on standard wait.
        let guard = event.begin_wait();
        assert_eq!(
            guard.block_until(None, zx::MonotonicInstant::after(SHORT_TIMEOUT)),
            Err(WakeReason::DeadlineExpired)
        );
        assert!(!event.is_waiting());

        // Cycle 2: Timeout on requeued wait releases `requeue_owner`.
        let guard = event.begin_wait_requeueable();
        event.assign_new_owner(&owner).unwrap();
        assert_eq!(Arc::strong_count(&owner), 2);
        assert_eq!(
            guard.block_until(None, zx::MonotonicInstant::after(SHORT_TIMEOUT)),
            Err(WakeReason::DeadlineExpired)
        );
        assert!(!event.is_waiting());
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(event.get_owner(), None);

        // Cycle 3: Interruption.
        let guard = event.begin_wait();
        let other_event = Arc::clone(&event);
        let interrupter = std::thread::spawn(move || {
            other_event.interrupt();
        });
        assert_eq!(
            guard.block_until(None, zx::MonotonicInstant::INFINITE),
            Err(WakeReason::Interrupted)
        );
        interrupter.join().unwrap();
        assert!(!event.is_waiting());

        // Cycle 4: Normal notification after prior timeouts and interruption.
        let guard = event.begin_wait();
        let other_event = Arc::clone(&event);
        let notifier = std::thread::spawn(move || {
            other_event.notify();
        });
        assert_eq!(guard.block_until(None, zx::MonotonicInstant::INFINITE), Ok(()));
        notifier.join().unwrap();
        assert!(!event.is_waiting());

        drop(stop_tx);
        owner_thread.join().unwrap();
    }

    #[test]
    fn test_concurrent_notify_during_reuse() {
        const REUSE_ITERATIONS: usize = 500;

        let event = InterruptibleEvent::new();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let notifier_event = &event;
            let done_ref = &done;
            scope.spawn(move || {
                while !done_ref.load(Ordering::Relaxed) {
                    notifier_event.notify();
                }
            });
            scopeguard::defer! {
                done.store(true, Ordering::Relaxed);
            }
            for i in 0..REUSE_ITERATIONS {
                let guard = event.begin_wait();
                if i % 4 == 0 {
                    drop(guard);
                } else {
                    assert_eq!(guard.block_until(None, zx::MonotonicInstant::INFINITE), Ok(()));
                }
            }
        });
        assert!(!event.is_waiting());
    }

    #[test]
    fn test_concurrent_interrupt_and_requeue_during_reuse() {
        const REUSE_ITERATIONS: usize = 500;

        let event = InterruptibleEvent::new();
        let (owner_tx, owner_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let owner_thread = std::thread::spawn(move || {
            let handle = fuchsia_runtime::with_thread_self(|thread| {
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            });
            owner_tx.send(handle).unwrap();
            let _ = stop_rx.recv();
        });
        let owner = owner_rx.recv().unwrap();
        assert_eq!(Arc::strong_count(&owner), 1);

        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let interrupter_event = &event;
            let assigner_event = &event;
            let owner_ref = &owner;
            let done_ref = &done;
            scope.spawn(move || {
                while !done_ref.load(Ordering::Relaxed) {
                    interrupter_event.interrupt();
                }
            });
            scope.spawn(move || {
                while !done_ref.load(Ordering::Relaxed) {
                    let _ = assigner_event.assign_new_owner(owner_ref);
                }
            });
            scopeguard::defer! {
                done.store(true, Ordering::Relaxed);
            }
            for i in 0..REUSE_ITERATIONS {
                let guard =
                    if i % 2 == 0 { event.begin_wait_requeueable() } else { event.begin_wait() };
                if i % 4 == 0 {
                    drop(guard);
                } else {
                    assert_eq!(
                        guard.block_until(None, zx::MonotonicInstant::INFINITE),
                        Err(WakeReason::Interrupted)
                    );
                }
            }
        });

        assert!(!event.is_waiting());
        assert_eq!(Arc::strong_count(&owner), 1);
        assert_eq!(event.get_owner(), None);

        drop(stop_tx);
        owner_thread.join().unwrap();
    }

    #[test]
    fn test_non_requeueable_wait_rejects_assign_new_owner() {
        const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);

        let event = InterruptibleEvent::new();
        let (known_owner, known_owner_koid) = fuchsia_runtime::with_thread_self(|thread| {
            (
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
                thread.koid().unwrap(),
            )
        });

        let (other_owner_tx, other_owner_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let other_owner_thread = std::thread::spawn(move || {
            let handle = fuchsia_runtime::with_thread_self(|thread| {
                Arc::new(thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap())
            });
            other_owner_tx.send(handle).unwrap();
            let _ = stop_rx.recv();
        });
        let other_owner = other_owner_rx.recv().unwrap();

        // Cycle 1: Start and drop a requeueable wait so we also verify requeue eligibility does not
        // persist into a subsequent `begin_wait()` cycle.
        drop(event.begin_wait_requeueable());

        // Cycle 2: Standard `begin_wait()` with a known PI owner rejects `assign_new_owner` and
        // preserves `known_owner`.
        std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            let event_ref = &event;
            let known_owner_ref = &known_owner;
            s.spawn(move || {
                let guard = event_ref.begin_wait();
                let waiter_handle = fuchsia_runtime::with_thread_self(|thread| {
                    thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                });
                tx.send(waiter_handle).unwrap();
                guard.block_until(Some(known_owner_ref), zx::MonotonicInstant::INFINITE).unwrap();
            });
            scopeguard::defer! {
                event.notify();
            }

            let waiter_handle = rx.recv().unwrap();
            while waiter_handle.info().unwrap().state
                != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
            {
                std::thread::sleep(POLL_INTERVAL);
            }
            assert_eq!(event.get_owner(), Some(known_owner_koid));

            assert_eq!(event.assign_new_owner(&other_owner), Err(zx::Status::BAD_STATE));
            assert_eq!(Arc::strong_count(&other_owner), 1);
            assert_eq!(event.get_owner(), Some(known_owner_koid));
        });

        drop(stop_tx);
        other_owner_thread.join().unwrap();
    }
}
