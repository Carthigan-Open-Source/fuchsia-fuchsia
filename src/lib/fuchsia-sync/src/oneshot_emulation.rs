// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host-side emulation of Zircon futexes (`fuchsia_pal`) and `parking_lot_core` (`host_pal`) for
//! Loom permutation testing, Miri undefined-behavior checking, and host emulation tests.
//!
//! Isolating these emulations in a dedicated file keeps the production `oneshot` implementation
//! concise and allows `fuchsia_pal` and `host_pal` to share per-address lock emulation under Loom.

#[cfg(loom)]
pub(crate) use loom::sync::atomic::AtomicI32 as Futex;
#[cfg(not(loom))]
pub(crate) use std::sync::atomic::AtomicI32 as Futex;

use std::time::Duration;

/// Deadline representation for emulated wait calls.
///
/// Under Loom, wall-clock time does not advance deterministically across fiber permutations,
/// so finite timeouts (`recv_for`) are modeled nondeterministically via `Deadline::Finite`.
#[cfg(loom)]
#[derive(Clone, Copy)]
pub(crate) enum Deadline {
    Infinite,
    Finite,
}

#[cfg(not(loom))]
pub(crate) type Deadline = Option<std::time::Instant>;

#[cfg(loom)]
#[inline]
pub(crate) fn deadline_infinite() -> Deadline {
    Deadline::Infinite
}

#[cfg(not(loom))]
#[inline]
pub(crate) fn deadline_infinite() -> Deadline {
    None
}

#[cfg(loom)]
#[inline]
pub(crate) fn deadline_after(_timeout: Duration) -> Deadline {
    Deadline::Finite
}

#[cfg(not(loom))]
#[inline]
pub(crate) fn deadline_after(timeout: Duration) -> Deadline {
    std::time::Instant::now().checked_add(timeout)
}

/// Per-address `loom::sync::Mutex<()>` table modeling Zircon's per-futex `FutexState` lock and
/// `parking_lot_core`'s per-bucket mutex under Loom.
///
/// Acquiring a per-address `loom::sync::Mutex<()>` during emulated `wait`, `requeue`, and `wake`
/// syscalls (and releasing it before sleeping) gives us three properties without relying on any
/// Loom internals:
/// 1. Plain `futex.load(Ordering::Relaxed)` (or `Acquire` in `parking_lot_core::park`'s `validate`)
///    is guaranteed by C11/Loom to observe stores preceding any earlier `wake`/`requeue` on the
///    same address, matching real kernel / `parking_lot_core` lock synchronization.
/// 2. Loom's DPOR automatically explores all interleavings between concurrent `wait`, `requeue`,
///    and `wake` calls on the same address.
/// 3. Distinct addresses (`Header::state` vs `Header::claimed`) never cross-synchronize, and
///    parked waiters check wakeup state without re-acquiring the mutex, so waking a parked waiter
///    never injects a spurious `Release -> Acquire` edge onto the woken thread.
#[cfg(loom)]
mod addr_locks {
    use std::cell::RefCell;
    use std::sync::Arc;

    struct SyncRefCell<T>(RefCell<T>);

    // SAFETY: All Loom fibers execute cooperatively on a single OS thread, and we never hold a
    // `RefCell` borrow across any Loom preemption point.
    unsafe impl<T> Sync for SyncRefCell<T> {}

    loom::lazy_static! {
        static ref LOCKS: SyncRefCell<Vec<(usize, Arc<loom::sync::Mutex<()>>)>> =
            SyncRefCell(RefCell::new(Vec::new()));
    }

    pub(super) fn get(addr: usize) -> Arc<loom::sync::Mutex<()>> {
        if let Some(existing) =
            LOCKS.0.borrow().iter().find(|(k, _)| *k == addr).map(|(_, m)| Arc::clone(m))
        {
            return existing;
        }
        let mutex = Arc::new(loom::sync::Mutex::new(()));
        let mut locks = LOCKS.0.borrow_mut();
        if let Some((_, existing)) = locks.iter().find(|(k, _)| *k == addr) {
            return Arc::clone(existing);
        }
        locks.push((addr, Arc::clone(&mutex)));
        mutex
    }
}

/// Stateful host-side emulation of Zircon's `FutexContext` + `OwnedWaitQueue` (`zx_futex_wait`,
/// `zx_futex_requeue`, `zx_futex_wake`, and `zx_thread_self`) for `#[cfg(loom)]`,
/// `#[cfg(miri)]`, and `#[cfg(oneshot_fuchsia_emulation)]`.
#[cfg(not(oneshot_host_sys))]
pub(super) mod fuchsia_pal {
    pub(crate) use super::{Deadline, Futex, deadline_after, deadline_infinite};

    use super::super::Ordering;
    use super::super::sys::BIT_CLAIMED;
    #[cfg(loom)]
    use super::addr_locks;
    use std::sync::atomic::AtomicU32;

    #[allow(non_camel_case_types)]
    pub(crate) type zx_handle_t = u32;
    #[allow(non_camel_case_types)]
    pub(crate) type zx_status_t = i32;

    pub(crate) const ZX_HANDLE_INVALID: zx_handle_t = 0;
    pub(crate) const ZX_HANDLE_FIXED_BITS_MASK: u32 = 0b11;

    pub(crate) const ZX_OK: zx_status_t = 0;
    pub(crate) const ZX_ERR_INVALID_ARGS: zx_status_t = -10;
    pub(crate) const ZX_ERR_BAD_HANDLE: zx_status_t = -11;
    pub(crate) const ZX_ERR_WRONG_TYPE: zx_status_t = -12;
    pub(crate) const ZX_ERR_BAD_STATE: zx_status_t = -20;
    pub(crate) const ZX_ERR_TIMED_OUT: zx_status_t = -21;

    static NEXT_THREAD_INDEX: AtomicU32 = AtomicU32::new(1);

    /// Allocates a synthetic Zircon handle with low bits `0b11` (`ZX_HANDLE_FIXED_BITS_MASK`),
    /// matching Zircon's real handle encoding so `Header::claim` can pack 2-bit tags into the
    /// low bits of `Header::claimed`.
    fn alloc_thread_handle() -> zx_handle_t {
        let idx = NEXT_THREAD_INDEX.fetch_add(1, Ordering::Relaxed);
        (idx << 2) | ZX_HANDLE_FIXED_BITS_MASK
    }

    struct ThreadHandle(zx_handle_t);

    impl ThreadHandle {
        fn new() -> Self {
            let handle = alloc_thread_handle();
            with_futex_table(|table| table.live_threads.push(handle));
            Self(handle)
        }
    }

    impl Drop for ThreadHandle {
        fn drop(&mut self) {
            with_futex_table(|table| table.live_threads.retain(|&h| h != self.0));
        }
    }

    #[cfg(loom)]
    loom::thread_local! {
        static THREAD_HANDLE: ThreadHandle = ThreadHandle::new();
    }

    #[cfg(not(loom))]
    std::thread_local! {
        static THREAD_HANDLE: ThreadHandle = ThreadHandle::new();
    }

    /// Emulates `zx_thread_self()`, returning the calling thread's synthetic handle (`0b11` in
    /// the low two bits) and automatically deregistering it from `live_threads` on thread exit.
    #[inline]
    pub(crate) unsafe fn zx_thread_self() -> zx_handle_t {
        THREAD_HANDLE.with(|h| h.0)
    }

    struct Waiter {
        id: u64,
        thread: zx_handle_t,
    }

    /// Emulated kernel wait queue for a single futex address (`addr`).
    struct FutexQueue {
        addr: usize,
        /// Current futex owner assigned by `zx_futex_wait` or `zx_futex_requeue` for priority
        /// inheritance (`None` if unowned).
        owner: Option<zx_handle_t>,
        /// FIFO queue of waiters currently blocked on `addr`.
        waiters: Vec<Waiter>,
    }

    /// Emulated Zircon kernel `FutexContext` table.
    ///
    /// Tracks per-address wait queues and PI owners, woken waiter IDs, live thread handles, and
    /// any `ZX_ERR_BAD_HANDLE` errors observed during `zx_futex_wait` / `zx_futex_requeue`.
    struct FutexTable {
        queues: Vec<FutexQueue>,
        woken_waiters: Vec<u64>,
        next_waiter_id: u64,
        live_threads: Vec<zx_handle_t>,
        bad_handle_errors: usize,
    }

    impl FutexTable {
        const fn new() -> Self {
            Self {
                queues: Vec::new(),
                woken_waiters: Vec::new(),
                next_waiter_id: 1,
                live_threads: Vec::new(),
                bad_handle_errors: 0,
            }
        }

        /// Returns `true` if `thread` is currently blocked in the wait queue for `addr`.
        fn is_thread_waiting_on(&self, addr: usize, thread: zx_handle_t) -> bool {
            self.queues
                .iter()
                .find(|q| q.addr == addr)
                .is_some_and(|q| q.waiters.iter().any(|w| w.thread == thread))
        }

        /// Enqueues `caller` on `addr` and sets `addr`'s PI owner to `owner`.
        fn enqueue_waiter(&mut self, addr: usize, caller: zx_handle_t, owner: zx_handle_t) -> u64 {
            let id = self.next_waiter_id;
            self.next_waiter_id += 1;
            let new_owner = (owner != ZX_HANDLE_INVALID).then_some(owner);
            if let Some(q) = self.queues.iter_mut().find(|q| q.addr == addr) {
                q.owner = new_owner;
                q.waiters.push(Waiter { id, thread: caller });
            } else {
                self.queues.push(FutexQueue {
                    addr,
                    owner: new_owner,
                    waiters: vec![Waiter { id, thread: caller }],
                });
            }
            id
        }

        /// Consumes a pending wakeup for `waiter_id` if one was posted by `wake` or `requeue`.
        fn take_woken(&mut self, waiter_id: u64) -> bool {
            if let Some(pos) = self.woken_waiters.iter().position(|&id| id == waiter_id) {
                self.woken_waiters.swap_remove(pos);
                true
            } else {
                false
            }
        }

        /// Removes `waiter_id` from its wait queue on timeout, clearing queue ownership if the
        /// last waiter timed out (matching Zircon's `FutexContext::Wait` timeout behavior).
        fn remove_timed_out_waiter(&mut self, waiter_id: u64) {
            for q in &mut self.queues {
                if let Some(pos) = q.waiters.iter().position(|w| w.id == waiter_id) {
                    q.waiters.remove(pos);
                    if q.waiters.is_empty() {
                        q.owner = None;
                    }
                    break;
                }
            }
            self.queues.retain(|q| !q.waiters.is_empty() || q.owner.is_some());
        }

        /// Wakes up to `count` FIFO waiters on `addr` and unconditionally clears `addr`'s
        /// owner (matching Zircon's `zx_futex_wake` semantics).
        fn wake(&mut self, addr: usize, count: usize) {
            if let Some(q) = self.queues.iter_mut().find(|q| q.addr == addr) {
                let n = count.min(q.waiters.len());
                for w in q.waiters.drain(..n) {
                    self.woken_waiters.push(w.id);
                }
                q.owner = None;
            }
            self.queues.retain(|q| !q.waiters.is_empty() || q.owner.is_some());
        }

        /// Emulates Zircon's `FutexContext::Requeue`: wakes up to `wake_count` waiters on
        /// `wake_addr`, clears `wake_addr`'s owner, moves up to `requeue_count` remaining
        /// waiters onto `requeue_addr`, and assigns `new_requeue_owner` on `requeue_addr` iff
        /// `requeue_addr` ends up with at least one waiter.
        fn requeue(
            &mut self,
            wake_addr: usize,
            wake_count: usize,
            requeue_addr: usize,
            requeue_count: usize,
            new_requeue_owner: zx_handle_t,
        ) {
            let mut moved = Vec::new();
            if let Some(wake_q) = self.queues.iter_mut().find(|q| q.addr == wake_addr) {
                let n_wake = wake_count.min(wake_q.waiters.len());
                for w in wake_q.waiters.drain(..n_wake) {
                    self.woken_waiters.push(w.id);
                }
                let n_req = requeue_count.min(wake_q.waiters.len());
                moved.extend(wake_q.waiters.drain(..n_req));
                wake_q.owner = None;
            }
            if let Some(req_q) = self.queues.iter_mut().find(|q| q.addr == requeue_addr) {
                req_q.waiters.extend(moved);
                req_q.owner = if req_q.waiters.is_empty() || new_requeue_owner == ZX_HANDLE_INVALID
                {
                    None
                } else {
                    Some(new_requeue_owner)
                };
            } else if !moved.is_empty() {
                let owner = (new_requeue_owner != ZX_HANDLE_INVALID).then_some(new_requeue_owner);
                self.queues.push(FutexQueue { addr: requeue_addr, owner, waiters: moved });
            }
            self.queues.retain(|q| !q.waiters.is_empty() || q.owner.is_some());
        }
    }

    // Under Loom, all simulated threads run cooperatively on a single OS thread, so a
    // host `std::thread_local!` safely holds the per-execution futex wait table without
    // injecting artificial happens-before edges into Loom's causality graph.
    #[cfg(loom)]
    std::thread_local! {
        static FUTEX_TABLE: std::cell::RefCell<FutexTable> =
            const { std::cell::RefCell::new(FutexTable::new()) };
    }

    #[cfg(not(loom))]
    static FUTEX_TABLE: std::sync::Mutex<FutexTable> = std::sync::Mutex::new(FutexTable::new());

    #[cfg(loom)]
    fn with_futex_table<R>(f: impl FnOnce(&mut FutexTable) -> R) -> R {
        FUTEX_TABLE.with(|t| f(&mut t.borrow_mut()))
    }

    #[cfg(not(loom))]
    fn with_futex_table<R>(f: impl FnOnce(&mut FutexTable) -> R) -> R {
        f(&mut FUTEX_TABLE.lock().unwrap())
    }

    /// Reads `*futex` under its per-address lock and invokes `f` with the mutable `FutexTable`.
    ///
    /// Under Loom (`#[cfg(loom)]`), we hold the per-address `loom::sync::Mutex<()>` across both
    /// the plain `futex.load(Ordering::Relaxed)` and the `FUTEX_TABLE` update, keeping the
    /// `RefCell` borrow outside the Loom atomic load so fiber switches never panic on `RefCell`.
    /// Under multi-threaded host execution (`#[cfg(not(loom))]`), the global `FUTEX_TABLE` mutex
    /// serializes the load and wait-queue update.
    #[cfg(loom)]
    fn with_locked_futex_value<R>(
        futex: *const Futex,
        f: impl FnOnce(&mut FutexTable, i32) -> R,
    ) -> R {
        let lock = addr_locks::get(futex as usize);
        let _guard = lock.lock().unwrap();
        // SAFETY: Caller guarantees `futex` is a valid aligned pointer.
        let actual = unsafe { (&*futex).load(Ordering::Relaxed) };
        with_futex_table(|table| f(table, actual))
    }

    #[cfg(not(loom))]
    fn with_locked_futex_value<R>(
        futex: *const Futex,
        f: impl FnOnce(&mut FutexTable, i32) -> R,
    ) -> R {
        with_futex_table(|table| {
            // SAFETY: Caller guarantees `futex` is a valid aligned pointer.
            let actual = unsafe { (&*futex).load(Ordering::Relaxed) };
            f(table, actual)
        })
    }

    /// Emulates Zircon's `zx_futex_wait(value_ptr, current_value, new_futex_owner, deadline)`.
    ///
    /// Validates `*futex == expected`, handle liveness (`ZX_ERR_BAD_HANDLE`), self-ownership
    /// or already-waiting owner (`ZX_ERR_INVALID_ARGS`), and enqueues the caller with PI
    /// tracking.
    pub(crate) unsafe fn zx_futex_wait(
        futex: *const Futex,
        expected: i32,
        owner: zx_handle_t,
        deadline: Deadline,
    ) -> zx_status_t {
        // SAFETY: `zx_thread_self` is always safe to call.
        let caller = unsafe { zx_thread_self() };
        let waiter_id = match with_locked_futex_value(futex, |table, actual| {
            if actual != expected {
                return Err(ZX_ERR_BAD_STATE);
            }
            if owner != ZX_HANDLE_INVALID {
                if (owner & ZX_HANDLE_FIXED_BITS_MASK) != ZX_HANDLE_FIXED_BITS_MASK
                    || !table.live_threads.contains(&owner)
                {
                    table.bad_handle_errors += 1;
                    return Err(ZX_ERR_BAD_HANDLE);
                }
                if owner == caller || table.is_thread_waiting_on(futex as usize, owner) {
                    return Err(ZX_ERR_INVALID_ARGS);
                }
            } else {
                assert!(
                    !((expected & 1) != 0
                        && (expected & BIT_CLAIMED) != 0
                        && table.live_threads.len() > 1),
                    "waiting on state with BIT_CLAIMED set without passing owner handle for PI"
                );
            }
            Ok(table.enqueue_waiter(futex as usize, caller, owner))
        }) {
            Ok(id) => id,
            Err(status) => return status,
        };

        #[cfg(loom)]
        {
            let mut spins = 0usize;
            loop {
                loom::thread::yield_now();
                let done = with_futex_table(|table| {
                    if table.take_woken(waiter_id) {
                        Some(ZX_OK)
                    } else if matches!(deadline, Deadline::Finite) {
                        table.remove_timed_out_waiter(waiter_id);
                        Some(ZX_ERR_TIMED_OUT)
                    } else {
                        None
                    }
                });
                if let Some(status) = done {
                    return status;
                }
                spins += 1;
                assert!(spins < 64, "deadlock in zx_futex_wait under loom");
            }
        }

        #[cfg(not(loom))]
        {
            loop {
                std::thread::yield_now();
                let done = with_futex_table(|table| {
                    if table.take_woken(waiter_id) {
                        Some(ZX_OK)
                    } else if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                        table.remove_timed_out_waiter(waiter_id);
                        Some(ZX_ERR_TIMED_OUT)
                    } else {
                        None
                    }
                });
                if let Some(status) = done {
                    return status;
                }
            }
        }
    }

    /// Emulates Zircon's `zx_futex_requeue(wake_ptr, wake_count, current_value, requeue_ptr,
    /// requeue_count, new_requeue_owner)`.
    pub(crate) unsafe fn zx_futex_requeue(
        wake_ptr: *const Futex,
        wake_count: u32,
        expected: i32,
        requeue_ptr: *const Futex,
        requeue_count: u32,
        new_requeue_owner: zx_handle_t,
    ) -> zx_status_t {
        if wake_ptr == requeue_ptr {
            return ZX_ERR_INVALID_ARGS;
        }
        // Under Loom, lock both futex addresses in ascending address order to match Zircon's
        // `FutexContext::FutexRequeue` lock-ordering discipline without risk of lock inversion.
        #[cfg(loom)]
        let (lock_a, lock_b) = {
            let (a, b) = if (wake_ptr as usize) < (requeue_ptr as usize) {
                (wake_ptr as usize, requeue_ptr as usize)
            } else {
                (requeue_ptr as usize, wake_ptr as usize)
            };
            (addr_locks::get(a), addr_locks::get(b))
        };
        #[cfg(loom)]
        let _guard_a = lock_a.lock().unwrap();
        #[cfg(loom)]
        let _guard_b = lock_b.lock().unwrap();
        #[cfg(loom)]
        // SAFETY: Caller guarantees `wake_ptr` is a valid aligned pointer.
        let actual = unsafe { (&*wake_ptr).load(Ordering::Relaxed) };
        let run = |table: &mut FutexTable, actual: i32| {
            if actual != expected {
                return Err(ZX_ERR_BAD_STATE);
            }
            if new_requeue_owner != ZX_HANDLE_INVALID {
                if (new_requeue_owner & ZX_HANDLE_FIXED_BITS_MASK) != ZX_HANDLE_FIXED_BITS_MASK
                    || !table.live_threads.contains(&new_requeue_owner)
                {
                    table.bad_handle_errors += 1;
                    return Err(ZX_ERR_BAD_HANDLE);
                }
                if table.is_thread_waiting_on(wake_ptr as usize, new_requeue_owner)
                    || table.is_thread_waiting_on(requeue_ptr as usize, new_requeue_owner)
                {
                    return Err(ZX_ERR_INVALID_ARGS);
                }
            }
            table.requeue(
                wake_ptr as usize,
                wake_count as usize,
                requeue_ptr as usize,
                requeue_count as usize,
                new_requeue_owner,
            );
            Ok(ZX_OK)
        };
        #[cfg(loom)]
        let res = with_futex_table(|table| run(table, actual));
        #[cfg(not(loom))]
        let res = with_locked_futex_value(wake_ptr, run);
        res.unwrap_or_else(|e| e)
    }

    /// Emulates Zircon's `zx_futex_wake(value_ptr, wake_count)`.
    pub(crate) unsafe fn zx_futex_wake(futex: *const Futex, count: u32) -> zx_status_t {
        #[cfg(loom)]
        let _lock = addr_locks::get(futex as usize);
        #[cfg(loom)]
        let _guard = _lock.lock().unwrap();
        with_futex_table(|table| {
            table.wake(futex as usize, count as usize);
        });
        ZX_OK
    }

    /// Returns the current owner handle recorded in `FUTEX_TABLE` for `futex`, if any.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn futex_owner_handle(futex: &Futex) -> Option<zx_handle_t> {
        let addr = std::ptr::from_ref(futex) as usize;
        with_futex_table(|table| table.queues.iter().find(|q| q.addr == addr).and_then(|q| q.owner))
    }

    /// Returns `true` if `FUTEX_TABLE` currently has at least one waiter parked on `futex`.
    #[cfg(all(test, not(loom)))]
    pub(crate) fn futex_has_waiters(futex: &Futex) -> bool {
        let addr = std::ptr::from_ref(futex) as usize;
        with_futex_table(|table| {
            table.queues.iter().find(|q| q.addr == addr).is_some_and(|q| !q.waiters.is_empty())
        })
    }

    /// Asserts at the end of a Loom test iteration that no waiters, queues, or unexpected
    /// `ZX_ERR_BAD_HANDLE` errors remain in `FUTEX_TABLE`.
    #[cfg(all(test, loom))]
    pub(crate) fn assert_clean_futex_table() {
        with_futex_table(|table| {
            assert!(
                table.queues.is_empty() && table.woken_waiters.is_empty(),
                "leaked futex queues or waiters in table"
            );
            assert_eq!(
                std::mem::take(&mut table.bad_handle_errors),
                0,
                "observed ZX_ERR_BAD_HANDLE during futex operation"
            );
        });
    }

    /// Consumes and asserts that one expected `ZX_ERR_BAD_HANDLE` error occurred (used by
    /// tests that intentionally leak a `ClaimedSender` and exit the claiming thread).
    #[cfg(all(test, loom))]
    pub(crate) fn assert_expected_bad_handle_error() {
        with_futex_table(|table| {
            assert_eq!(
                std::mem::take(&mut table.bad_handle_errors),
                1,
                "expected ZX_ERR_BAD_HANDLE fallback after leaked ClaimedSender thread exit"
            );
        });
    }

    /// Asserts that any non-empty wait queue in `addrs` currently boosts `expected` as its
    /// priority-inheritance owner.
    #[cfg(all(test, loom))]
    pub(crate) fn assert_parked_waiters_boost(addrs: &[usize], expected: zx_handle_t) {
        with_futex_table(|table| {
            for q in &table.queues {
                if addrs.contains(&q.addr) && !q.waiters.is_empty() {
                    assert_eq!(
                        q.owner,
                        Some(expected),
                        "parked waiter on {:#x} did not boost expected owner {expected:#x}",
                        q.addr
                    );
                }
            }
        });
    }
}

/// Stateful host-side emulation of `parking_lot_core::park` and `unpark_all` for Loom
/// permutation testing and Miri undefined-behavior checking of the non-Fuchsia `sys` backend.
#[cfg(all(any(loom, miri), oneshot_host_sys))]
pub(super) mod host_pal {
    pub(crate) use super::{Deadline, Futex, deadline_after, deadline_infinite};

    #[cfg(loom)]
    use super::addr_locks;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct ParkToken(pub(crate) usize);
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct UnparkToken(pub(crate) usize);

    pub(crate) const DEFAULT_PARK_TOKEN: ParkToken = ParkToken(0);
    pub(crate) const DEFAULT_UNPARK_TOKEN: UnparkToken = UnparkToken(0);

    pub(crate) enum ParkResult {
        Unparked(UnparkToken),
        Invalid,
        TimedOut,
    }

    /// Wait queue for a single `parking_lot_core` address (`key`).
    struct ParkQueue {
        key: usize,
        waiters: Vec<u64>,
    }

    /// Emulated `parking_lot_core` global wait table.
    struct ParkTable {
        queues: Vec<ParkQueue>,
        woken_waiters: Vec<u64>,
        next_waiter_id: u64,
    }

    impl ParkTable {
        const fn new() -> Self {
            Self { queues: Vec::new(), woken_waiters: Vec::new(), next_waiter_id: 1 }
        }

        /// Enqueues a new waiter on `key` and returns its unique `waiter_id`.
        fn enqueue(&mut self, key: usize) -> u64 {
            let id = self.next_waiter_id;
            self.next_waiter_id += 1;
            if let Some(q) = self.queues.iter_mut().find(|q| q.key == key) {
                q.waiters.push(id);
            } else {
                self.queues.push(ParkQueue { key, waiters: vec![id] });
            }
            id
        }

        /// Consumes a pending wakeup for `waiter_id` if one was posted by `unpark_all`.
        fn take_woken(&mut self, waiter_id: u64) -> bool {
            if let Some(pos) = self.woken_waiters.iter().position(|&id| id == waiter_id) {
                self.woken_waiters.swap_remove(pos);
                true
            } else {
                false
            }
        }

        /// Removes `waiter_id` from its wait queue on timeout.
        fn remove_timed_out(&mut self, waiter_id: u64) {
            for q in &mut self.queues {
                if let Some(pos) = q.waiters.iter().position(|&id| id == waiter_id) {
                    q.waiters.remove(pos);
                    break;
                }
            }
            self.queues.retain(|q| !q.waiters.is_empty());
        }

        /// Wakes all waiters currently queued on `key`.
        fn unpark_all(&mut self, key: usize) -> usize {
            let mut count = 0;
            if let Some(q) = self.queues.iter_mut().find(|q| q.key == key) {
                count = q.waiters.len();
                self.woken_waiters.extend(q.waiters.drain(..));
            }
            self.queues.retain(|q| !q.waiters.is_empty());
            count
        }
    }

    #[cfg(loom)]
    std::thread_local! {
        static PARK_TABLE: std::cell::RefCell<ParkTable> =
            const { std::cell::RefCell::new(ParkTable::new()) };
    }

    #[cfg(not(loom))]
    static PARK_TABLE: std::sync::Mutex<ParkTable> = std::sync::Mutex::new(ParkTable::new());

    #[cfg(loom)]
    fn with_park_table<R>(f: impl FnOnce(&mut ParkTable) -> R) -> R {
        PARK_TABLE.with(|t| f(&mut t.borrow_mut()))
    }

    #[cfg(not(loom))]
    fn with_park_table<R>(f: impl FnOnce(&mut ParkTable) -> R) -> R {
        f(&mut PARK_TABLE.lock().unwrap())
    }

    /// Emulates `parking_lot_core::park`: runs `validate()` and enqueues the caller under the
    /// per-key lock if valid, then blocks until woken by `unpark_all` or `deadline` expires.
    pub(crate) unsafe fn park(
        key: usize,
        validate: impl FnOnce() -> bool,
        before_sleep: impl FnOnce(),
        timed_out: impl FnOnce(usize, bool),
        _park_token: ParkToken,
        deadline: Deadline,
    ) -> ParkResult {
        #[cfg(loom)]
        let waiter_id = {
            let lock = addr_locks::get(key);
            let _guard = lock.lock().unwrap();
            if !validate() {
                return ParkResult::Invalid;
            }
            with_park_table(|table| table.enqueue(key))
        };

        #[cfg(not(loom))]
        let waiter_id = match with_park_table(|table| {
            if !validate() {
                return None;
            }
            Some(table.enqueue(key))
        }) {
            Some(id) => id,
            None => return ParkResult::Invalid,
        };

        before_sleep();

        #[cfg(loom)]
        {
            let mut spins = 0usize;
            loop {
                loom::thread::yield_now();
                let done = with_park_table(|table| {
                    if table.take_woken(waiter_id) {
                        Some(true)
                    } else if matches!(deadline, Deadline::Finite) {
                        table.remove_timed_out(waiter_id);
                        Some(false)
                    } else {
                        None
                    }
                });
                if let Some(unparked) = done {
                    return if unparked {
                        ParkResult::Unparked(DEFAULT_UNPARK_TOKEN)
                    } else {
                        timed_out(key, true);
                        ParkResult::TimedOut
                    };
                }
                spins += 1;
                assert!(spins < 64, "deadlock in park under loom");
            }
        }

        #[cfg(not(loom))]
        {
            loop {
                std::thread::yield_now();
                let done = with_park_table(|table| {
                    if table.take_woken(waiter_id) {
                        Some(true)
                    } else if deadline.is_some_and(|dl| std::time::Instant::now() >= dl) {
                        table.remove_timed_out(waiter_id);
                        Some(false)
                    } else {
                        None
                    }
                });
                if let Some(unparked) = done {
                    return if unparked {
                        ParkResult::Unparked(DEFAULT_UNPARK_TOKEN)
                    } else {
                        timed_out(key, true);
                        ParkResult::TimedOut
                    };
                }
            }
        }
    }

    /// Emulates `parking_lot_core::unpark_all`: wakes all waiters currently parked on `key`.
    pub(crate) unsafe fn unpark_all(key: usize, _unpark_token: UnparkToken) -> usize {
        #[cfg(loom)]
        let lock = addr_locks::get(key);
        #[cfg(loom)]
        let _guard = lock.lock().unwrap();
        with_park_table(|table| table.unpark_all(key))
    }

    /// Asserts at the end of a Loom test iteration that no waiters or queues remain in
    /// `PARK_TABLE`.
    #[cfg(all(test, loom))]
    pub(crate) fn assert_clean_futex_table() {
        with_park_table(|table| {
            assert!(
                table.queues.is_empty() && table.woken_waiters.is_empty(),
                "leaked park queues or waiters in table"
            );
        });
    }

    #[cfg(all(test, loom))]
    pub(crate) fn assert_expected_bad_handle_error() {}

    #[cfg(all(test, loom))]
    pub(crate) unsafe fn zx_thread_self() -> u32 {
        0
    }

    #[cfg(all(test, loom))]
    pub(crate) fn assert_parked_waiters_boost(_addrs: &[usize], _expected: u32) {}
}
