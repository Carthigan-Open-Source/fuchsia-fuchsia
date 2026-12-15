// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This crate implements a lockup detector for Starnix kernel threads.
//! It tracks the operations running on threads and reports threads that run for too long
//! without pausing or stopping the operation.
//!
//! It uses a global registry to track active operations across all threads.

use pin_project::pin_project;
use starnix_sync::{
    LockDepMutex, LockDepRwLock, ThreadLockupDetectorFirstSeenLock,
    ThreadLockupDetectorRegistryLock,
};
use std::borrow::Borrow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

#[derive(Debug, Default)]
pub struct ThreadLockupDetector;

/// Thread-local state that registers the thread in the global registry on creation
/// and removes it on drop.
struct ThreadState {
    /// The KOID of the thread, used as the key for removal in `Drop`.
    koid: zx::Koid,
}

impl ThreadState {
    /// Creates a new `ThreadState`, registering the current thread in the global `REGISTRY`.
    fn new() -> Self {
        let handle = fuchsia_runtime::with_thread_self(|thread| thread.raw_handle());
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();
        let ptr = OPERATION_GENERATION.with(|atomic| atomic as *const AtomicU64);

        let mut rcu_nesting_level = std::ptr::null();
        let mut rcu_counter_index = std::ptr::null();
        fuchsia_rcu::with_thread_block_counters(|nesting_ptr, counter_ptr| {
            rcu_nesting_level = nesting_ptr;
            rcu_counter_index = counter_ptr;
        });

        let registered = RegisteredThread {
            // SAFETY: `handle` comes from `zx_thread_self()` and stays valid until the thread
            // exits. `ThreadState::drop` acquires `REGISTRY.write()` and removes this entry during
            // TLS destruction before the thread exits, so the handle is valid whenever accessed
            // under `REGISTRY.read()`. Any handle outliving `REGISTRY.read()` must be duplicated
            // into an owned `zx::Thread`.
            thread: unsafe { zx::Unowned::from_raw_handle(handle) },
            koid,
            atomic: ptr,
            rcu_nesting_level,
            rcu_counter_index,
        };
        REGISTRY.write().insert(registered);
        Self { koid }
    }
}

impl Drop for ThreadState {
    /// Removes the thread from the global `REGISTRY` when the thread exits.
    fn drop(&mut self) {
        REGISTRY.write().remove(&self.koid);
        IS_REGISTERED.set(false);
    }
}

thread_local! {
    static THREAD_STATE: RefCell<Option<ThreadState>> = const { RefCell::new(None) };

    /// The generation of the operation running on the current thread, or 0 if no operation is
    /// running.
    ///
    /// This is a `const`-initialized thread-local without a destructor, so accessing it is cheap and
    /// its storage remains valid until the thread exits. `ThreadState::new` registers its address
    /// in `REGISTRY`, and dropping the `ThreadState` removes it again.
    static OPERATION_GENERATION: AtomicU64 = const { AtomicU64::new(0) };

    /// Last generation published by the current thread (never 0 once an operation started).
    static LAST_GENERATION: Cell<u64> = const { Cell::new(0) };

    /// Whether the current thread's `OPERATION_GENERATION` is registered in `REGISTRY`.
    static IS_REGISTERED: Cell<bool> = const { Cell::new(false) };
}

/// The information stored in the global registry for each tracked thread.
struct RegisteredThread {
    /// An unowned handle to the thread, valid only while the thread remains registered in
    /// `REGISTRY` (i.e. while holding `REGISTRY.read()`). Callers needing a handle that outlives
    /// `REGISTRY.read()` must duplicate it into an owned `zx::Thread`.
    thread: zx::Unowned<'static, zx::Thread>,
    /// The KOID of the thread.
    koid: zx::Koid,
    /// Pointer to the thread's `OPERATION_GENERATION` thread-local.
    atomic: *const AtomicU64,
    /// Pointer to the RCU nesting level.
    rcu_nesting_level: *const AtomicUsize,
    /// Pointer to the RCU counter index.
    rcu_counter_index: *const AtomicU8,
}

// We only hash and compare by `koid` to allow lookup and removal by `koid`
// in the `HashSet`.
impl std::hash::Hash for RegisteredThread {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.koid.hash(state);
    }
}

impl PartialEq for RegisteredThread {
    fn eq(&self, other: &Self) -> bool {
        self.koid == other.koid
    }
}

impl Eq for RegisteredThread {}

impl Borrow<zx::Koid> for RegisteredThread {
    fn borrow(&self) -> &zx::Koid {
        &self.koid
    }
}

// SAFETY: Access to the pointers in the global REGISTRY is protected by a LockDepRwLock,
// ensuring that a thread cannot free its data while another thread is reading it.
unsafe impl Send for RegisteredThread {}
// SAFETY: Same as above.
unsafe impl Sync for RegisteredThread {}

#[derive(Debug)]
pub struct ThreadLockupInfo {
    /// An owned handle to the thread, duplicated while holding the registry read lock so it
    /// remains valid even if the thread subsequently unregisters and exits.
    pub thread: zx::Thread,
    pub koid: zx::Koid,
    /// When `get_long_running_threads` first observed the operation. The operation started at or
    /// before this time.
    pub start_time: zx::MonotonicInstant,
}

/// For each thread running an operation, the generation of that operation and the time at which
/// `get_long_running_threads` first observed it.
static FIRST_SEEN: LazyLock<
    LockDepMutex<HashMap<zx::Koid, (u64, zx::MonotonicInstant)>, ThreadLockupDetectorFirstSeenLock>,
> = LazyLock::new(|| Default::default());

/// Global registry of all tracked threads.
static REGISTRY: LazyLock<
    LockDepRwLock<HashSet<RegisteredThread>, ThreadLockupDetectorRegistryLock>,
> = LazyLock::new(|| Default::default());

impl ThreadLockupDetector {
    /// Starts an operation by publishing a new, non-zero operation generation in the
    /// thread-local atomic.
    ///
    /// This runs on every syscall, so it avoids reading the monotonic clock, which is a
    /// significant part of the cost of a trivial syscall. Instead, `get_long_running_threads`
    /// timestamps each operation the first time it observes it.
    #[inline]
    fn start_operation() {
        if !IS_REGISTERED.get() {
            Self::register_current_thread();
        }
        let next = LAST_GENERATION.get().wrapping_add(1).max(1);
        LAST_GENERATION.set(next);
        OPERATION_GENERATION.with(|gen_atomic| gen_atomic.store(next, Ordering::Relaxed));
    }

    /// Registers the current thread in `REGISTRY` the first time it starts an operation.
    #[cold]
    #[inline(never)]
    fn register_current_thread() {
        // `try_with` fails once `THREAD_STATE` has been destroyed during thread exit. The thread
        // is no longer tracked from that point on.
        let _ = THREAD_STATE.try_with(|state| {
            state.borrow_mut().get_or_insert_with(ThreadState::new);
            IS_REGISTERED.set(true);
        });
    }

    /// Stops an operation by storing 0 in the thread-local atomic.
    #[inline]
    fn stop_operation() {
        OPERATION_GENERATION.with(|gen_atomic| gen_atomic.store(0, Ordering::Relaxed));
    }

    /// Iterates over the registry, finds threads that have been running an operation for at least
    /// the threshold, and returns their `ThreadLockupInfo`.
    ///
    /// Operations are timestamped by the first call that observes them, not when they start: an
    /// operation is reported once the call that first observed it is at least `threshold` old.
    /// When called periodically, this delays reports by at most one period.
    pub fn get_long_running_threads(threshold: zx::MonotonicDuration) -> Vec<ThreadLockupInfo> {
        let now = zx::MonotonicInstant::get();
        let mut first_seen = FIRST_SEEN.lock();
        let registry = REGISTRY.read();
        // Forget threads that are idle or gone.
        first_seen.retain(|koid, _| {
            registry.get(koid).is_some_and(|registered| {
                // SAFETY: We hold the read lock on REGISTRY, so the thread-local is still alive
                // (see below).
                unsafe { &*registered.atomic }.load(Ordering::Relaxed) != 0
            })
        });
        registry
            .iter()
            .filter_map(|registered| {
                // SAFETY: We hold the read lock on REGISTRY. Any thread exiting must
                // acquire the write lock to remove its pointer before freeing the memory.
                // So the pointer is valid as long as we hold the read lock.
                let atomic = unsafe { &*registered.atomic };
                let generation = atomic.load(Ordering::Relaxed);
                if generation == 0 {
                    return None;
                }
                // The operation started no later than the first scan that observed this
                // generation.
                let entry = first_seen.entry(registered.koid).or_insert((generation, now));
                if entry.0 != generation {
                    *entry = (generation, now);
                }
                let start_time = entry.1;
                if now - start_time >= threshold {
                    let thread =
                        registered.thread.duplicate_handle(zx::Rights::SAME_RIGHTS).ok()?;
                    Some(ThreadLockupInfo { thread, koid: registered.koid, start_time })
                } else {
                    None
                }
            })
            .collect()
    }

    /// Starts tracking the current operation on the current thread.
    /// Returns a guard that stops tracking when dropped.
    pub fn track() -> LockupDetectorGuard {
        LockupDetectorGuard::new()
    }

    /// Pauses tracking for the current operation on the current thread.
    /// Returns a guard that resumes tracking when dropped.
    pub fn pause_tracking() -> LockupDetectorWaitingGuard {
        LockupDetectorWaitingGuard::new()
    }

    /// Wraps a future to track its execution when polled.
    pub fn track_future<F>(inner: F) -> LockupDetectorFuture<F> {
        LockupDetectorFuture::new(inner)
    }

    /// Creates a channel where the receiver pauses tracking while waiting for messages.
    pub fn tracked_channel<T>() -> (std::sync::mpsc::Sender<T>, LockupDetectorReceiver<T>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        (sender, LockupDetectorReceiver::new(receiver))
    }

    /// Invokes `check` for each registered thread currently holding an RCU read lock, passing the
    /// thread handle, its KOID, and its current RCU counter index.
    ///
    /// `check` is invoked while holding the `REGISTRY` read lock, so callers must not acquire
    /// `LockDep` locks or re-enter registry write paths (such as registering or unregistering
    /// threads).
    pub fn active_rcu_read_locks<F>(mut check: F)
    where
        F: FnMut(&zx::Thread, zx::Koid, u8),
    {
        let registry = REGISTRY.read();
        for registered in registry.iter() {
            if registered.rcu_nesting_level.is_null() || registered.rcu_counter_index.is_null() {
                continue;
            }
            // SAFETY: The pointers point to thread-local storage of the registered thread.
            // Before the thread exits, its `ThreadState` is dropped, which acquires a write
            // lock on `REGISTRY` before the thread-local storage is destroyed. Since we hold the
            // read lock on `REGISTRY` here, the thread cannot complete its cleanup and destroy the
            // TLS until we release the lock, ensuring the pointers remain valid.
            let (nesting_level, counter_index) = unsafe {
                (
                    (*registered.rcu_nesting_level).load(Ordering::Relaxed),
                    (*registered.rcu_counter_index).load(Ordering::Relaxed),
                )
            };
            if nesting_level > 0 {
                check(&registered.thread, registered.koid, counter_index);
            }
        }
    }
}

#[derive(Debug)]
pub struct LockupDetectorGuard;

impl LockupDetectorGuard {
    fn new() -> Self {
        ThreadLockupDetector::start_operation();
        Self
    }
}

impl Drop for LockupDetectorGuard {
    fn drop(&mut self) {
        ThreadLockupDetector::stop_operation();
    }
}

#[derive(Debug)]
pub struct LockupDetectorWaitingGuard;

impl LockupDetectorWaitingGuard {
    fn new() -> Self {
        ThreadLockupDetector::stop_operation();
        Self
    }
}

impl Drop for LockupDetectorWaitingGuard {
    fn drop(&mut self) {
        ThreadLockupDetector::start_operation();
    }
}

#[pin_project]
pub struct LockupDetectorFuture<F> {
    #[pin]
    inner: F,
}

impl<F> std::fmt::Debug for LockupDetectorFuture<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockupDetectorFuture").finish_non_exhaustive()
    }
}

impl<F> LockupDetectorFuture<F> {
    fn new(inner: F) -> Self {
        Self { inner }
    }
}

impl<F: std::future::Future> std::future::Future for LockupDetectorFuture<F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let _guard = LockupDetectorGuard::new();
        let this = self.project();
        this.inner.poll(cx)
    }
}

pub struct LockupDetectorReceiver<T> {
    inner: std::sync::mpsc::Receiver<T>,
}

impl<T> std::fmt::Debug for LockupDetectorReceiver<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockupDetectorReceiver").field("inner", &self.inner).finish()
    }
}

impl<T> LockupDetectorReceiver<T> {
    fn new(inner: std::sync::mpsc::Receiver<T>) -> Self {
        Self { inner }
    }

    pub fn recv(&self) -> Result<T, std::sync::mpsc::RecvError> {
        let _guard = LockupDetectorWaitingGuard::new();
        self.inner.recv()
    }

    pub fn try_iter(&self) -> std::sync::mpsc::TryIter<'_, T> {
        self.inner.try_iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_long_running_koids() -> Vec<zx::Koid> {
        ThreadLockupDetector::get_long_running_threads(zx::MonotonicDuration::from_nanos(0))
            .iter()
            .map(|r| r.koid)
            .collect()
    }

    #[test]
    fn test_lockup_detector() {
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();

        {
            let _guard = ThreadLockupDetector::track();

            // Exceed threshold immediately with zero duration.
            assert!(get_long_running_koids().contains(&koid));

            // After triggering, it still contains it (we don't reset).
            assert!(get_long_running_koids().contains(&koid));
        }

        // Guard dropped.
        assert!(!get_long_running_koids().contains(&koid));
    }

    #[test]
    fn test_guard() {
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();

        {
            let _guard = ThreadLockupDetector::track();
            assert!(get_long_running_koids().contains(&koid));
        }

        // Guard dropped.
        assert!(!get_long_running_koids().contains(&koid));
    }

    #[test]
    fn test_start_time_is_recorded() {
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();

        let _guard = ThreadLockupDetector::track();
        let before = zx::MonotonicInstant::get();
        let first =
            ThreadLockupDetector::get_long_running_threads(zx::MonotonicDuration::from_nanos(0))
                .into_iter()
                .find(|info| info.koid == koid)
                .expect("current thread is tracked");
        let after = zx::MonotonicInstant::get();
        assert!(before <= first.start_time && first.start_time <= after);

        // Subsequent scans of the same operation generation preserve the first-seen timestamp.
        std::thread::sleep(std::time::Duration::from_millis(1));
        let second =
            ThreadLockupDetector::get_long_running_threads(zx::MonotonicDuration::from_nanos(0))
                .into_iter()
                .find(|info| info.koid == koid)
                .expect("current thread is still tracked");
        assert_eq!(first.start_time, second.start_time);
    }

    #[test]
    fn test_new_operation_resets_start_time() {
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();
        let start_time = || {
            ThreadLockupDetector::get_long_running_threads(zx::MonotonicDuration::from_nanos(0))
                .into_iter()
                .find(|info| info.koid == koid)
                .expect("current thread is tracked")
                .start_time
        };

        let first = {
            let _guard = ThreadLockupDetector::track();
            start_time()
        };
        std::thread::sleep(std::time::Duration::from_millis(1));

        // A new operation does not inherit the timestamp of the previous one.
        let _guard = ThreadLockupDetector::track();
        assert!(start_time() > first);
    }

    #[test]
    fn test_thread_exit_unregisters_thread() {
        let koid = std::thread::spawn(|| {
            let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();
            // Leak the guard so that the operation is still active when the thread exits.
            std::mem::forget(ThreadLockupDetector::track());
            assert!(REGISTRY.read().contains(&koid));
            koid
        })
        .join()
        .unwrap();

        // Exiting the thread must remove the pointer to its thread-local from the registry.
        assert!(!REGISTRY.read().contains(&koid));
        assert!(!get_long_running_koids().contains(&koid));
    }

    #[test]
    fn test_returned_handle_remains_valid_after_thread_exits() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();

        let worker = std::thread::Builder::new()
            .name("lockup-exit-test".to_string())
            .spawn(move || {
                let _guard = ThreadLockupDetector::track();
                let (koid, raw_handle) = fuchsia_runtime::with_thread_self(|thread| {
                    (thread.koid().unwrap(), thread.raw_handle())
                });
                started_tx.send((koid, raw_handle)).unwrap();
                exit_rx.recv().unwrap();
            })
            .unwrap();

        let (worker_koid, worker_self_handle) = started_rx.recv().unwrap();
        let info =
            ThreadLockupDetector::get_long_running_threads(zx::MonotonicDuration::from_nanos(0))
                .into_iter()
                .find(|info| info.koid == worker_koid)
                .expect("worker thread is tracked");

        // The returned handle must be an independently owned duplicate, not the thread's own
        // `zx_thread_self()` handle.
        assert_ne!(info.thread.raw_handle(), worker_self_handle);
        assert_eq!(info.thread.koid().unwrap(), worker_koid);
        assert_eq!(info.thread.get_name().unwrap(), "lockup-exit-test");

        // Allow the worker thread to unregister and exit while we still hold `ThreadLockupInfo`.
        exit_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(!REGISTRY.read().contains(&worker_koid));
        assert!(!get_long_running_koids().contains(&worker_koid));

        // The owned handle must stay valid after thread unregistration and termination.
        info.thread
            .wait_one(zx::Signals::THREAD_TERMINATED, zx::MonotonicInstant::INFINITE)
            .to_result()
            .unwrap();
        assert_eq!(info.thread.koid().unwrap(), worker_koid);
        assert_eq!(info.thread.info().unwrap().state, zx::ThreadState::Dead);
    }

    #[test]
    fn test_waiting_guard() {
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();

        let _guard = ThreadLockupDetector::track();

        {
            let _waiting_guard = ThreadLockupDetector::pause_tracking();
            // Operation stopped during wait.
            assert!(!get_long_running_koids().contains(&koid));
        }

        // Guard dropped, operation restarted.
        assert!(get_long_running_koids().contains(&koid));
    }

    #[test]
    fn test_track_future() {
        let (koid_tx, koid_rx) = std::sync::mpsc::channel();
        let (signal_tx, signal_rx) = futures::channel::oneshot::channel::<()>();

        let t = std::thread::spawn(move || {
            let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();
            koid_tx.send(koid).unwrap();

            let fut = ThreadLockupDetector::track_future(async move {
                signal_rx.await.unwrap();
            });

            fuchsia_async::LocalExecutor::default().run_singlethreaded(fut);

            koid
        });

        let spawned_koid = koid_rx.recv().unwrap();

        // Wait a bit to ensure it entered the future and is waiting.
        std::thread::sleep(std::time::Duration::from_millis(100));

        // Check that spawned_koid is NOT in long running koids.
        assert!(!get_long_running_koids().contains(&spawned_koid));

        // Now signal to unblock it.
        signal_tx.send(()).unwrap();

        t.join().unwrap();
    }

    #[test]
    fn test_track_future_polling() {
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();

        // Before polling, should not be found.
        assert!(!get_long_running_koids().contains(&koid));

        let fut = ThreadLockupDetector::track_future(async {
            assert!(get_long_running_koids().contains(&koid));
        });

        fuchsia_async::LocalExecutor::default().run_singlethreaded(fut);

        // After polling, should not be found.
        assert!(!get_long_running_koids().contains(&koid));
    }

    #[test]
    fn test_track_channel() {
        let (koid_tx, koid_rx) = std::sync::mpsc::channel();
        let (tx, rx) = ThreadLockupDetector::tracked_channel();

        let t = std::thread::spawn(move || {
            let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();
            koid_tx.send(koid).unwrap();

            let _guard = ThreadLockupDetector::track();

            // This will block.
            rx.recv().unwrap();

            koid
        });

        let spawned_koid = koid_rx.recv().unwrap();

        // Wait a bit to ensure it entered rx.recv()
        std::thread::sleep(std::time::Duration::from_millis(100));

        // Check that spawned_koid is NOT in long running koids.
        assert!(!get_long_running_koids().contains(&spawned_koid));

        // Now send data to unblock it.
        tx.send(()).unwrap();

        t.join().unwrap();
    }

    #[test]
    fn test_active_rcu_read_locks() {
        let koid = fuchsia_runtime::with_thread_self(|thread| thread.koid()).unwrap();
        let active_rcu_koids = || {
            let mut koids = Vec::new();
            ThreadLockupDetector::active_rcu_read_locks(|thread, thread_koid, _counter_index| {
                assert_eq!(thread.koid().unwrap(), thread_koid);
                koids.push(thread_koid);
            });
            koids
        };

        let _guard = ThreadLockupDetector::track();
        assert!(!active_rcu_koids().contains(&koid));

        {
            let _outer = fuchsia_rcu::RcuReadScope::new();
            assert!(active_rcu_koids().contains(&koid));

            {
                let _inner = fuchsia_rcu::RcuReadScope::new();
                assert!(active_rcu_koids().contains(&koid));
            }

            // Still active while outer scope is held.
            assert!(active_rcu_koids().contains(&koid));
        }

        // All RCU read scopes dropped.
        assert!(!active_rcu_koids().contains(&koid));
    }
}
