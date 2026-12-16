// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use futures::Future;
use futures::stream::{FusedStream, Stream};
use std::collections::HashMap;
use std::hash::Hash;
use std::pin::Pin;
use std::task::{Context, Poll};

/// A collection of Future indexed by key, allowing removal by Key. When polled, a FutureMap yields
/// from whichever member future is ready first.
/// The Future type `Fut` can be `?Unpin`, as all futures are stored as pins inside the map. The Key
/// type `K` must be `Unpin`; it is unlikely that an `!Unpin` type would ever be needed as a Key.
/// FutureMap yields items of type Fut::Output.
pub struct FutureMap<K, Fut> {
    inner: HashMap<K, Pin<Box<Fut>>>,
    /// `true` if the most recent `poll_next` returned `Poll::Ready(None)`.
    is_terminated: bool,
}

impl<K, Fut> Default for FutureMap<K, Fut> {
    fn default() -> Self {
        Self { inner: Default::default(), is_terminated: false }
    }
}

impl<K: Unpin, Fut> Unpin for FutureMap<K, Fut> {}

impl<K: Eq + Hash + Unpin, Fut: Future> FutureMap<K, Fut> {
    /// Returns an empty `FutureMap`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a future identified by `key` to the map.
    ///
    /// This method will not call `poll` on the submitted future. The caller must ensure
    /// that `poll_next` is called in order to receive wake-up notifications for the given
    /// future.
    pub fn insert(&mut self, key: K, future: Fut) -> Option<Pin<Box<Fut>>> {
        self.inner.insert(key, Box::new(future).into())
    }

    /// Returns `true` if the `FutureMap` contains `key`.
    pub fn contains_key(&self, key: &K) -> bool {
        self.inner.contains_key(key)
    }

    /// Remove the future identified by `key`, returning it if it exists.
    pub fn remove(&mut self, key: &K) -> Option<Pin<Box<Fut>>> {
        self.inner.remove(key)
    }

    /// Provide mutable access to the inner hashmap.
    /// This is safe as if the future were being polled, we would not be able to access a mutable
    /// reference to self to pass to this method.
    ///
    /// Like [`insert`](Self::insert), adding a future directly to the returned map does not call
    /// `poll` on it. The caller must ensure that `poll_next` is called in order to receive wake-up
    /// notifications for newly inserted futures.
    pub fn inner(&mut self) -> &mut HashMap<K, Pin<Box<Fut>>> {
        &mut self.inner
    }
}

impl<K: Clone + Eq + Hash + Unpin, Fut: Future> Stream for FutureMap<K, Fut> {
    type Item = Fut::Output;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // We can pull the inner value out as FutureMap is `Unpin`
        let Self { inner, is_terminated } = Pin::into_inner(self);

        if inner.is_empty() {
            *is_terminated = true;
            Poll::Ready(None)
        } else {
            *is_terminated = false;
            match inner.iter_mut().find_map(|(key, future)| match Pin::new(future).poll(cx) {
                Poll::Ready(req) => Some((key.clone(), req)),
                Poll::Pending => None,
            }) {
                Some((key, req)) => {
                    assert!(inner.remove(&key).is_some());
                    Poll::Ready(Some(req))
                }
                None => Poll::Pending,
            }
        }
    }
}

impl<K: Clone + Eq + Hash + Unpin, Fut: Future> FusedStream for FutureMap<K, Fut> {
    /// Returns `true` if and only if the most recent `poll_next` call returned `Poll::Ready(None)`
    /// and the map is currently empty.
    ///
    /// Inserting a future into a terminated map via [`FutureMap::insert`] or [`FutureMap::inner`]
    /// immediately makes `is_terminated()` return `false` so callers such as `futures::select!`
    /// resume polling it. Removing that unpolled entry restores `true`; removing an entry after the
    /// map has been polled keeps `is_terminated()` `false` until the next `Poll::Ready(None)`.
    fn is_terminated(&self) -> bool {
        let Self { inner, is_terminated } = self;
        // Futures can be added after termination via `inner()` or `insert()`, so a non-empty map
        // is never considered terminated.
        *is_terminated && inner.is_empty()
    }
}

#[cfg(test)]
mod test {
    //! We validate the behavior of the FutureMap stream by enumerating all possible external
    //! events, and then generating permutations of valid sequences of those events. These model
    //! the possible executions sequences the stream could go through in program execution. We
    //! then assert that:
    //!   a) At all points during execution, all invariants are held
    //!   b) The final result is as expected
    //!
    //! In this case, the invariants are:
    //!   * If the map is empty, it is pending
    //!   * If all futures are pending, the map is pending
    //!   * otherwise the map is ready
    //!
    //! The result is:
    //!   * All test messages have been injected
    //!   * All test messages have been yielded
    //!   * All test futures have terminated
    //!   * No event is yielded with a given key after the future for that key has terminated
    //!
    //! Together these show:
    //!   * Progress is always eventually made - the Stream cannot be stalled
    //!   * All inserted elements will eventually be yielded
    //!   * Elements are never duplicated
    use super::*;
    use crate::stream::WithTag;
    use assert_matches::assert_matches;
    use futures::channel::{mpsc, oneshot};
    use futures::{StreamExt, select};
    use futures_test::task::new_count_waker;
    use proptest::prelude::*;
    use std::collections::HashSet;
    use std::fmt::Debug;
    use std::task::Waker;
    use test_case::test_case;

    /// Possible actions to take in evaluating the stream
    enum Event<K> {
        /// Insert a new future
        InsertFuture(K, oneshot::Receiver<Result<u64, ()>>),
        /// Send a value, completing a future.
        CompleteFuture(K, oneshot::Sender<Result<u64, ()>>),
        /// Schedule the executor. The executor will only run the task if awoken, otherwise it will
        /// do nothing
        Execute,
    }

    impl<K: Debug> Debug for Event<K> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Event::InsertFuture(k, _) => write!(f, "InsertFuture({:?})", k),
                Event::CompleteFuture(k, _) => write!(f, "SendRequest({:?})", k),
                Event::Execute => write!(f, "Execute"),
            }
        }
    }

    fn stream_events<K: Clone + Eq + Hash>(key: K) -> Vec<Event<K>> {
        let (sender, receiver) = oneshot::channel::<Result<u64, ()>>();
        vec![Event::InsertFuture(key.clone(), receiver), Event::CompleteFuture(key, sender)]
    }

    /// Determine how many events are sent on open channels (a channel is open if it has not been
    /// closed, even if it has not yet been inserted into the FutureMap)
    fn expected_yield<K: Eq + Hash>(events: &Vec<Event<K>>) -> usize {
        events
            .iter()
            .fold((HashSet::new(), 0), |(mut terminated, closed), event| match event {
                Event::CompleteFuture(k, _) => {
                    assert!(
                        !terminated.contains(k),
                        "There should be no more than one future per key"
                    );
                    let _: bool = terminated.insert(k);
                    (terminated, closed + 1)
                }
                _ => (terminated, closed),
            })
            .1
    }

    /// Strategy that produces random permutations of a set of events, corresponding to inserting,
    /// sending and completing up to n different streams in random order, also interspersed with
    /// running the executor
    fn execution_sequences(n: u64) -> impl Strategy<Value = Vec<Event<u64>>> {
        fn generate_events(n: u64) -> Vec<Event<u64>> {
            let mut events = (0..n).flat_map(|n| stream_events(n)).collect::<Vec<_>>();
            events.extend(std::iter::repeat_with(|| Event::Execute).take((n * 3) as usize));
            events
        }

        // We want to produce random permutations of these events
        (0..n).prop_map(generate_events).prop_shuffle()
    }

    proptest! {
        #[test]
        fn test_invariants(mut execution in execution_sequences(4)) {
            let expected = expected_yield(&execution);

            // Add enough execution events to ensure we will complete, no matter the order
            execution.extend(std::iter::repeat_with(|| Event::Execute).take((expected * 3) as usize));

            let (waker, count) = futures_test::task::new_count_waker();
            let mut futures = FutureMap::new();
            let expected = expected as u64;
            let mut next_wake = 0;
            let mut yielded = 0;
            let mut inserted = 0;
            let mut events = vec![];
            for event in execution {
                match event {
                    Event::InsertFuture(key, future) => {
                        assert_matches::assert_matches!(futures.insert(key, future.tagged(key)), None);
                        // FutureMap does *not* wake on inserting new futures, matching the
                        // behavior of streams::SelectAll. The client *must* arrange for it to be
                        // polled again after a future is inserted; we model that here by forcing a
                        // wake up
                        next_wake = count.get();
                    }
                    Event::CompleteFuture(_, sender) => {
                        prop_assert_eq!(sender.send(Ok(1)), Ok(()));
                        inserted = inserted + 1;
                    }
                    Event::Execute if count.get() >= next_wake => {
                        match Pin::new(&mut futures.next()).poll(&mut Context::from_waker(&waker)) {
                            Poll::Ready(Some((k, v))) => {
                                events.push((k, v));
                                yielded = yielded + 1;
                                // Ensure that we wake up next time;
                                next_wake = count.get();
                                // Invariant: future(k) must be in the map
                                prop_assert!(!futures.contains_key(&k))
                            }
                            Poll::Ready(None) => {
                                // // the Stream impl for FutureMap never completes
                                // unreachable!()
                                prop_assert!(futures.inner.is_empty());
                            }
                            Poll::Pending => {
                                next_wake = count.get() + 1;
                            }
                        };
                    }
                    Event::Execute => (),
                }
            }
            prop_assert_eq!(inserted, expected, "All expected requests inserted");
            prop_assert_eq!((next_wake, count.get(), yielded), (next_wake, count.get(), expected), "All expected requests yielded");
            let all_keys = 0..expected;
            for k in all_keys {
                prop_assert!(!futures.contains_key(&k), "All futures should now have been removed");
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum InsertMode {
        Insert,
        InnerEntry,
    }

    impl InsertMode {
        fn insert(
            self,
            map: &mut FutureMap<u64, oneshot::Receiver<u64>>,
            key: u64,
            future: oneshot::Receiver<u64>,
        ) {
            match self {
                Self::Insert => assert_matches!(map.insert(key, future), None),
                Self::InnerEntry => {
                    let _ = map.inner().entry(key).or_insert_with(|| Box::pin(future));
                }
            }
        }
    }

    #[test]
    fn empty_map_terminates_and_inner_reads_preserve_terminated() {
        let (waker, count) = new_count_waker();
        let mut context = Context::from_waker(&waker);
        let mut futures = FutureMap::<u64, oneshot::Receiver<u64>>::new();

        // A freshly created map is empty, not yet terminated, and observing `inner()` does not
        // change that.
        assert!(!futures.is_terminated());
        assert!(futures.inner().is_empty());
        assert!(!futures.is_terminated());

        // Polling an empty map yields `None` and transitions it to terminated.
        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(None));
        assert!(futures.is_terminated());

        // Non-inserting operations through `inner()` or `remove()` leave it terminated.
        assert!(futures.inner().is_empty());
        assert_matches!(futures.inner().get(&0), None);
        assert_matches!(futures.remove(&0), None);
        assert!(futures.is_terminated());

        // Subsequent polls keep returning `None` and stay terminated.
        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(None));
        assert!(futures.is_terminated());
        assert_eq!(count.get(), 0);
    }

    #[test_case(InsertMode::Insert ; "insert")]
    #[test_case(InsertMode::InnerEntry ; "inner_entry")]
    fn is_terminated_tracks_repopulation_and_drain(mode: InsertMode) {
        let (waker, count) = new_count_waker();
        let mut context = Context::from_waker(&waker);
        let mut futures = FutureMap::<u64, oneshot::Receiver<u64>>::new();

        // Exhaust the empty map first.
        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(None));
        assert!(futures.is_terminated());

        // Insert a future that is already ready. Even though the map was previously terminated,
        // `is_terminated()` becomes `false` immediately.
        let (sender_ready, receiver_ready) = oneshot::channel();
        sender_ready.send(10).expect("receiver is alive");
        mode.insert(&mut futures, 1, receiver_ready);
        assert!(!futures.is_terminated());

        // Polling yields the ready value and removes it from the map. Because `poll_next` yielded
        // `Some`, `is_terminated()` must remain `false` until the subsequent `Poll::Ready(None)`.
        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(Some(Ok(10))));
        assert!(!futures.contains_key(&1));
        assert!(futures.inner().is_empty());
        assert!(!futures.is_terminated());

        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(None));
        assert!(futures.is_terminated());

        // Re-insert a pending future after the second termination.
        let (sender_pending, receiver_pending) = oneshot::channel();
        mode.insert(&mut futures, 2, receiver_pending);
        assert!(!futures.is_terminated());

        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Pending);
        assert!(!futures.is_terminated());
        assert_eq!(count.get(), 0);

        sender_pending.send(20).expect("receiver is alive");
        assert_eq!(count.get(), 1);
        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(Some(Ok(20))));
        assert!(!futures.contains_key(&2));
        assert!(!futures.is_terminated());

        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(None));
        assert!(futures.is_terminated());

        // Inserting and removing before polling leaves the already-terminated map terminated.
        let (_sender_cancelled, receiver_cancelled) = oneshot::channel();
        mode.insert(&mut futures, 3, receiver_cancelled);
        assert!(!futures.is_terminated());
        assert_matches!(futures.remove(&3), Some(_));
        assert!(futures.is_terminated());

        // Inserting, polling pending, then removing leaves the map active until the next `None`.
        let (_sender_removed, receiver_removed) = oneshot::channel();
        mode.insert(&mut futures, 4, receiver_removed);
        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Pending);
        assert_matches!(futures.remove(&4), Some(_));
        assert!(!futures.is_terminated());
        assert_eq!(futures.poll_next_unpin(&mut context), Poll::Ready(None));
        assert!(futures.is_terminated());
    }

    #[test_case(InsertMode::Insert ; "insert")]
    #[test_case(InsertMode::InnerEntry ; "inner_entry")]
    fn select_polls_futures_inserted_after_termination(mode: InsertMode) {
        #[derive(Debug, PartialEq)]
        enum StreamEvent {
            Item(u64),
            Terminated,
        }

        let (command_sender, mut command_receiver) =
            mpsc::unbounded::<(u64, oneshot::Receiver<u64>)>();
        let (event_sender, mut event_receiver) = mpsc::unbounded::<StreamEvent>();

        let mut loop_future = Box::pin(async move {
            let mut futures = FutureMap::new();
            loop {
                select! {
                    command = command_receiver.next() => match command {
                        Some((key, future)) => mode.insert(&mut futures, key, future),
                        None => break,
                    },
                    item = futures.next() => match item {
                        Some(result) => {
                            let value = result.expect("oneshot sender did not drop");
                            event_sender.unbounded_send(StreamEvent::Item(value)).unwrap();
                        }
                        None => {
                            event_sender.unbounded_send(StreamEvent::Terminated).unwrap();
                        }
                    },
                }
            }
            assert!(futures.inner().is_empty());
            assert!(futures.is_terminated());
        });

        let (waker, count) = new_count_waker();
        let mut context = Context::from_waker(&waker);

        let drain_events = |receiver: &mut mpsc::UnboundedReceiver<StreamEvent>| {
            let mut drained = Vec::new();
            let mut noop_context = Context::from_waker(Waker::noop());
            while let Poll::Ready(Some(event)) = receiver.poll_next_unpin(&mut noop_context) {
                drained.push(event);
            }
            drained
        };

        // Initial poll drains the empty `FutureMap` once, marking it terminated.
        assert_eq!(loop_future.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(drain_events(&mut event_receiver), vec![StreamEvent::Terminated]);

        // Re-polling while idle must not re-yield `None`.
        assert_eq!(loop_future.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(drain_events(&mut event_receiver), vec![]);

        // Insert a pending future after termination; completing it wakes the `select!` loop,
        // yields its output, and subsequently yields `None` once the map is empty again.
        let (sender_one, receiver_one) = oneshot::channel();
        command_sender.unbounded_send((1, receiver_one)).unwrap();
        assert_eq!(loop_future.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(drain_events(&mut event_receiver), vec![]);

        let wakes_before = count.get();
        sender_one.send(42).expect("receiver is alive");
        assert!(count.get() > wakes_before, "completing future must wake select! task");

        assert_eq!(loop_future.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(
            drain_events(&mut event_receiver),
            vec![StreamEvent::Item(42), StreamEvent::Terminated]
        );

        // Insert a second (already-ready) future after the second termination; `select!` must
        // wake, yield it, and re-terminate rather than staying stuck terminated.
        let (sender_two, receiver_two) = oneshot::channel();
        sender_two.send(99).expect("receiver is alive");
        command_sender.unbounded_send((2, receiver_two)).unwrap();

        assert_eq!(loop_future.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(
            drain_events(&mut event_receiver),
            vec![StreamEvent::Item(99), StreamEvent::Terminated]
        );

        // Shut down the command channel and check the map is empty and terminated.
        drop(command_sender);
        assert_eq!(loop_future.as_mut().poll(&mut context), Poll::Ready(()));
    }
}
