// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This module defines a framework for using the crate::expectations module in
//! asynchronous situations, where you wish you detect the satisfiability of the
//! expectations at some undetermined point in the future.
//!
//! An `ExpectationFuture` implements `Future` and will complete when the
//! underlying state satisfies the predicate. Failure can be detected by wrapping
//! the future in a timeout, as is implemented by the method `when_satisfied`.
//!
//! To use `ExpectationFuture`s, you must implement `ExpectableState` for the
//! type of state you wish to track, which defines how the state will update and
//! notify tasks that are waiting on state changes.
//!
//! A common pattern is to await the expectation of a given state, and then
//! check further predicate expectations to determine success or failure at that
//! point in time.
//!
//! e.g.
//!
//!   ```ignore
//!   // Wait for the action to have completed one way or the other
//!   let state = state.when_satisfied(action_complete, timeout).await?;
//!   // Then check that the action completed successfully
//!   action_success.satisfied(state)
//!   ```
#![cfg(target_os = "fuchsia")]
use anyhow::{Error, format_err};
use fuchsia_async::{DurationExt, TimeoutExt};
use fuchsia_sync::{MappedRwLockWriteGuard, RwLock, RwLockWriteGuard};
use futures::FutureExt;
use futures::future::BoxFuture;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task;
use std::task::Poll;

use crate::expectation::Predicate;

/// Future that completes once a Predicate is satisfied for the `T::State` type
/// where `T` is some type that allows monitoring of State updates
#[must_use = "futures do nothing unless polled"]
pub struct ExpectationFuture<T: ExpectableState> {
    state: T,
    expectation: Predicate<T::State>,
    waker_key: Option<usize>,
}

impl<T: ExpectableState> ExpectationFuture<T> {
    fn new(state: T, expectation: Predicate<T::State>) -> ExpectationFuture<T> {
        ExpectationFuture { state, expectation, waker_key: None }
    }

    fn clear_waker(&mut self) {
        if let Some(key) = self.waker_key {
            self.state.remove_task(key);
            self.waker_key = None;
        }
    }

    fn store_task(&mut self, cx: &mut task::Context<'_>) {
        let key = self.state.store_task(cx);
        self.waker_key = Some(key);
    }
}

impl<T: ExpectableState> Drop for ExpectationFuture<T> {
    fn drop(&mut self) {
        self.clear_waker();
    }
}

impl<T: ExpectableState> std::marker::Unpin for ExpectationFuture<T> {}

impl<T: ExpectableState> Future for ExpectationFuture<T> {
    type Output = T::State;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<Self::Output> {
        self.clear_waker();
        let state = self.state.read();
        if self.expectation.satisfied(&state) {
            return Poll::Ready(state);
        }

        self.store_task(cx);

        // Re-check after registering the waker so a concurrent state update and notification
        // between the initial read and `store_task` cannot lose the wakeup.
        let state = self.state.read();
        if self.expectation.satisfied(&state) {
            self.clear_waker();
            Poll::Ready(state)
        } else {
            Poll::Pending
        }
    }
}

/// Trait for objects that allow futures to trigger based on state changes
///
/// This trait will commonly be used via the `ExpectableStateExt` extension
/// trait which provides the convenient `when_satisfied` function.
///
/// You can implement this trait for your own types which implement their own
/// state tracking and notification of futures, or you can use the
/// `ExpectationHarness` struct in this module which provides a ready to use
/// implementation.
pub trait ExpectableState: Clone {
    /// Type of current state we are tracking
    type State: 'static;

    /// Register a task as needing waking when state changes
    fn store_task(&mut self, cx: &mut task::Context<'_>) -> usize;

    /// Remove a task from being tracked. Called by `ExpectationFuture` when
    /// polled or dropped.
    fn remove_task(&mut self, key: usize);

    /// Notify all pending tasks that state has changed
    fn notify_state_changed(&self);

    /// Read a snapshot of the current State
    fn read(&self) -> Self::State;
}

pub trait ExpectableStateExt: ExpectableState + Sized {
    /// Convenience method for awaiting expectations on the underlying state
    /// Provides a simple syntax for asynchronously awaiting expectations:
    ///
    ///  ```ignore
    ///    // Wait for the action to have completed one way or the other
    ///    let state = state.when_satisfied(action_complete, timeout).await?;
    ///  ```
    fn when_satisfied(
        &self,
        expectation: Predicate<Self::State>,
        timeout: zx::MonotonicDuration,
    ) -> BoxFuture<'_, Result<Self::State, Error>>;
}

impl<T: ExpectableState + Sized> ExpectableStateExt for T
where
    T: Send + Sync + 'static,
    T::State: Send + Sync + 'static,
{
    fn when_satisfied(
        &self,
        expectation: Predicate<T::State>,
        timeout: zx::MonotonicDuration,
    ) -> BoxFuture<'_, Result<Self::State, Error>> {
        let state = self.clone();
        let exp = expectation.clone();
        ExpectationFuture::new(self.clone(), expectation)
            .map(|s| Ok(s))
            .on_timeout(timeout.after_now(), move || {
                let state = state.read();
                let result = exp.assert_satisfied(&state);
                result.map(|_| state).map_err(|err| {
                    format_err!("Timed out waiting for expectation, last result:\n{:?}", err)
                })
            })
            .boxed()
    }
}

/// Inner state for the `Expectable` helper type
pub struct ExpectableInner<S, A> {
    // Current state
    pub state: S,

    // Pending Tasks
    tasks: HashMap<usize, task::Waker>,

    // Monotonically increasing key for pending tasks so stale keys are never reused.
    next_task_key: usize,

    // Auxillary shared data
    pub aux: A,
}

/// `Expectable<S,A>` is an easy way to build an implementation of `ExpectableState` to await upon.
/// The Aux type `A` is commonly used to hold a FIDL Proxy to drive the behavior under test.
pub type Expectable<S, A> = Arc<RwLock<ExpectableInner<S, A>>>;

pub fn expectable<S, A>(state: S, aux: A) -> Expectable<S, A> {
    Arc::new(RwLock::new(ExpectableInner { state, tasks: HashMap::new(), next_task_key: 0, aux }))
}

impl<S: Clone + 'static, A> ExpectableState for Expectable<S, A> {
    type State = S;

    /// Register a task as needing waking when state changes
    fn store_task(&mut self, cx: &mut task::Context<'_>) -> usize {
        let mut harness = self.write();
        let key = harness.next_task_key;
        harness.next_task_key = key.checked_add(1).expect("task key overflow");
        let _ = harness.tasks.insert(key, cx.waker().clone());
        key
    }

    /// Remove a task from being tracked
    fn remove_task(&mut self, key: usize) {
        let waker = self.write().tasks.remove(&key);
        drop(waker);
    }

    /// Notify all pending tasks that state has changed
    fn notify_state_changed(&self) {
        let wakers: Vec<_> = self.write().tasks.drain().map(|(_, waker)| waker).collect();
        for waker in wakers {
            waker.wake();
        }
    }

    fn read(&self) -> Self::State {
        RwLock::read(self).state.clone()
    }
}

/// A trait to provide convenience methods on Expectable types held within wrapping harnesses
pub trait ExpectableExt<S, A> {
    /// Mutable access the auxilliary data
    fn aux(&self) -> MappedRwLockWriteGuard<'_, A>;

    /// Mutable access to the state
    fn write_state(&self) -> MappedRwLockWriteGuard<'_, S>;
}

// All `Expectable<S,A>` provide these methods, and thus so do any types implementing `Deref` whose
// targets are `Expectable<S,A>`
impl<S, A> ExpectableExt<S, A> for Expectable<S, A> {
    fn aux(&self) -> MappedRwLockWriteGuard<'_, A> {
        RwLockWriteGuard::map(self.write(), |harness| &mut harness.aux)
    }

    fn write_state(&self) -> MappedRwLockWriteGuard<'_, S> {
        RwLockWriteGuard::map(self.write(), |harness| &mut harness.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_sync::Mutex;
    use futures_test::task::new_count_waker;
    use std::task::{Context, Wake, Waker};

    #[derive(Clone)]
    struct UpdateBeforeStoreTask {
        inner: Expectable<u32, ()>,
        next_state: Arc<Mutex<Option<u32>>>,
    }

    impl ExpectableState for UpdateBeforeStoreTask {
        type State = u32;

        fn store_task(&mut self, cx: &mut task::Context<'_>) -> usize {
            if let Some(value) = self.next_state.lock().take() {
                *self.inner.write_state() = value;
                self.inner.notify_state_changed();
            }
            self.inner.store_task(cx)
        }

        fn remove_task(&mut self, key: usize) {
            self.inner.remove_task(key);
        }

        fn notify_state_changed(&self) {
            self.inner.notify_state_changed();
        }

        fn read(&self) -> Self::State {
            self.inner.read()
        }
    }

    #[fuchsia::test]
    fn poll_rechecks_state_after_storing_waker() {
        let inner = expectable(0u32, ());
        let state = UpdateBeforeStoreTask {
            inner: inner.clone(),
            next_state: Arc::new(Mutex::new(Some(1))),
        };
        let mut future = ExpectationFuture::new(state, Predicate::equal(1));

        let (waker, counter) = new_count_waker();
        let mut context = Context::from_waker(&waker);

        assert_eq!(Pin::new(&mut future).poll(&mut context), Poll::Ready(1));

        // Completing on the re-check clears the stored waker instead of leaking it until drop.
        inner.notify_state_changed();
        assert_eq!(counter.get(), 0);
    }

    #[fuchsia::test]
    fn concurrent_waiters_survive_reversed_poll_order() {
        let state = expectable(0u32, ());
        let mut first_future = ExpectationFuture::new(state.clone(), Predicate::equal(1));
        let mut second_future = ExpectationFuture::new(state.clone(), Predicate::equal(2));

        let (first_waker, first_counter) = new_count_waker();
        let mut first_context = Context::from_waker(&first_waker);

        let (second_waker, second_counter) = new_count_waker();
        let mut second_context = Context::from_waker(&second_waker);

        assert_eq!(Pin::new(&mut first_future).poll(&mut first_context), Poll::Pending);
        assert_eq!(Pin::new(&mut second_future).poll(&mut second_context), Poll::Pending);

        *state.write_state() = 1;
        state.notify_state_changed();
        assert_eq!(first_counter.get(), 1);
        assert_eq!(second_counter.get(), 1);

        // Poll `second_future` before `first_future` so `first_future` clears its stale key after
        // `second_future` has re-registered.
        assert_eq!(Pin::new(&mut second_future).poll(&mut second_context), Poll::Pending);
        assert_eq!(Pin::new(&mut first_future).poll(&mut first_context), Poll::Ready(1));

        *state.write_state() = 2;
        state.notify_state_changed();
        assert_eq!(first_counter.get(), 1);
        assert_eq!(second_counter.get(), 2);
        assert_eq!(Pin::new(&mut second_future).poll(&mut second_context), Poll::Ready(2));
    }

    #[fuchsia::test]
    fn dropping_unsatisfied_future_removes_waker() {
        let state = expectable(0u32, ());
        let mut dropped_future = ExpectationFuture::new(state.clone(), Predicate::equal(1));
        let mut active_future = ExpectationFuture::new(state.clone(), Predicate::equal(1));

        let (dropped_waker, dropped_counter) = new_count_waker();
        let mut dropped_context = Context::from_waker(&dropped_waker);

        let (active_waker, active_counter) = new_count_waker();
        let mut active_context = Context::from_waker(&active_waker);

        assert_eq!(Pin::new(&mut dropped_future).poll(&mut dropped_context), Poll::Pending);
        assert_eq!(Pin::new(&mut active_future).poll(&mut active_context), Poll::Pending);

        drop(dropped_future);

        *state.write_state() = 1;
        state.notify_state_changed();
        assert_eq!(dropped_counter.get(), 0);
        assert_eq!(active_counter.get(), 1);
        assert_eq!(Pin::new(&mut active_future).poll(&mut active_context), Poll::Ready(1));
    }

    #[fuchsia::test]
    fn dropping_woken_future_after_other_waiter_reregisters_preserves_other_waker() {
        let state = expectable(0u32, ());
        let mut first_future = ExpectationFuture::new(state.clone(), Predicate::equal(1));
        let mut second_future = ExpectationFuture::new(state.clone(), Predicate::equal(2));

        let (first_waker, first_counter) = new_count_waker();
        let mut first_context = Context::from_waker(&first_waker);

        let (second_waker, second_counter) = new_count_waker();
        let mut second_context = Context::from_waker(&second_waker);

        assert_eq!(Pin::new(&mut first_future).poll(&mut first_context), Poll::Pending);
        assert_eq!(Pin::new(&mut second_future).poll(&mut second_context), Poll::Pending);

        *state.write_state() = 1;
        state.notify_state_changed();
        assert_eq!(first_counter.get(), 1);
        assert_eq!(second_counter.get(), 1);

        // `second_future` re-registers before `first_future` is dropped with its stale key.
        assert_eq!(Pin::new(&mut second_future).poll(&mut second_context), Poll::Pending);
        drop(first_future);

        *state.write_state() = 2;
        state.notify_state_changed();
        assert_eq!(first_counter.get(), 1);
        assert_eq!(second_counter.get(), 2);
        assert_eq!(Pin::new(&mut second_future).poll(&mut second_context), Poll::Ready(2));
    }

    struct StateReadingWaker {
        state: Expectable<u32, ()>,
        observed_on_wake: Mutex<Vec<u32>>,
    }

    impl Wake for StateReadingWaker {
        fn wake(self: Arc<Self>) {
            assert!(
                self.state.try_write().is_some(),
                "notify_state_changed must release lock before waking"
            );
            self.observed_on_wake.lock().push(self.state.read());
        }
    }

    #[fuchsia::test]
    fn notify_state_changed_wakes_outside_lock() {
        let state = expectable(0u32, ());
        let mut future = ExpectationFuture::new(state.clone(), Predicate::equal(1));

        let custom_waker = Arc::new(StateReadingWaker {
            state: state.clone(),
            observed_on_wake: Mutex::new(Vec::new()),
        });
        let waker = Waker::from(custom_waker.clone());
        let mut context = Context::from_waker(&waker);

        assert_eq!(Pin::new(&mut future).poll(&mut context), Poll::Pending);

        *state.write_state() = 1;
        state.notify_state_changed();
        assert_eq!(*custom_waker.observed_on_wake.lock(), vec![1]);
        assert_eq!(Pin::new(&mut future).poll(&mut context), Poll::Ready(1));
    }

    struct StateCheckingDropWaker {
        state: Expectable<u32, ()>,
        dropped_unlocked: Arc<Mutex<Option<bool>>>,
    }

    impl Wake for StateCheckingDropWaker {
        fn wake(self: Arc<Self>) {}
    }

    impl Drop for StateCheckingDropWaker {
        fn drop(&mut self) {
            *self.dropped_unlocked.lock() = Some(self.state.try_write().is_some());
        }
    }

    #[fuchsia::test]
    fn remove_task_drops_waker_outside_lock() {
        let state = expectable(0u32, ());
        let mut future = ExpectationFuture::new(state.clone(), Predicate::equal(1));
        let dropped_unlocked = Arc::new(Mutex::new(None));

        let waker = Waker::from(Arc::new(StateCheckingDropWaker {
            state: state.clone(),
            dropped_unlocked: dropped_unlocked.clone(),
        }));
        let mut context = Context::from_waker(&waker);
        assert_eq!(Pin::new(&mut future).poll(&mut context), Poll::Pending);

        // Drop the local waker so `state`'s task map owns the last reference.
        drop(waker);
        assert_eq!(*dropped_unlocked.lock(), None);

        drop(future);
        assert_eq!(*dropped_unlocked.lock(), Some(true));
    }
}
