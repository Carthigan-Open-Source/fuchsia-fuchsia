// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::stack_cleaner::{StackCleanGuard, StackCleaner};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// A [`PortEvent`] is interested only in events originating from within the
/// process (see [`PortEvent.futex`] for more details), and the waiter is
/// may be notified up.
const FUTEX_WAITING: i32 = 0;
/// A [`PortEvent`] is interested only in events originating from within the
/// process (see [`PortEvent.futex`] for more details), and the waiter is
/// has been notified of an event.
const FUTEX_NOTIFIED: i32 = 1;
/// A [`PortEvent`] is interested only in events originating from within the
/// process (see [`PortEvent.futex`] for more details), and the waiter is
/// has been notified of an interrupt.
const FUTEX_INTERRUPTED: i32 = 2;
/// A [`PortEvent`] is interested in events originating from outside of
/// process (see [`PortEvent.futex`] for more details). The waiter's `zx::Port`
/// should be used instead of the Futex.
const FUTEX_USE_PORT: i32 = 3;

/// Status value used on user packets queued to `port` to wake a thread for stack cleaning.
/// Distinct from `ZX_OK` (regular notifications and `SignalOne`) and `ZX_ERR_CANCELED`
/// (interrupts).
const STACK_CLEAN_PACKET_STATUS: i32 = zx::sys::ZX_ERR_SHOULD_WAIT;

/// Specifies the ordering for atomics accessed by both the "notifier" and
/// "notifee" (the waiter).
///
/// Relaxed ordering because the [`PortEvent`] does not provide synchronization
/// between the "notifier" and the "notifee". If a notifiee needs synchronization,
/// it needs to perform that synchronization itself.
///
/// See [`PortEvent.wait`] for more details.
const ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE: Ordering = Ordering::Relaxed;

/// A wrapper around a [`zx::Port`] that optimizes for the case where events are
/// signaled within a process.
///
/// This object will prefer to use a Futex for notifications/interrupts but will
/// fallback to a `zx::Port` when the port is subscribed for events on an object
/// with [`PortEvent.object_wait_async`].
///
/// Note that the `PortEvent` does not provide any synchronization between a
/// notifier (caller of [`PortEvent.notify`]) and a notifiee/waiter (caller of
/// [`PortEvent.wait`].
#[derive(Debug)]
pub struct PortEvent {
    /// The Futex used to wake up a thread when this waiter is waiting for
    /// events that don't depend on a `zx::Port`.
    ///
    /// This mode is subject to spurious wakeups.
    /// See more in https://fuchsia.dev/reference/syscalls/futex_wait?hl=en#spurious_wakeups
    futex: zx::Futex,
    /// The underlying Zircon port that the waiter waits on when it is
    /// interested in events that cross process boundaries.
    ///
    /// Lazily allocated to optimize for the case where waiters are interested
    /// only in events triggered within a process.
    port: LazyLock<zx::Port>,
    /// Indicates whether a user packet is sitting in the `zx::Port` to wake up
    /// waiter after handling user events.
    has_pending_user_packet: AtomicBool,
    /// Indicates whether a stack-clean user packet is sitting in `port`, coalescing duplicate
    /// sweeper packets so they cannot accumulate in the port queue.
    has_pending_stack_clean_packet: AtomicBool,
}

/// The kind of notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyKind {
    Regular,
    Interrupt,
}

/// The result of a call to [`PortEvent.wait`].
#[derive(Debug, Eq, PartialEq)]
pub enum PortWaitResult {
    /// Signals asserted on an object.
    Signal { key: u64, observed: zx::Signals },
    /// A notification to wake up waiters.
    Notification { kind: NotifyKind },
    /// Wait timed out.
    TimedOut,
}

impl PortWaitResult {
    const NOTIFY_REGULAR: Self = Self::Notification { kind: NotifyKind::Regular };
    const NOTIFY_INTERRUPT: Self = Self::Notification { kind: NotifyKind::Interrupt };
}

impl PortEvent {
    /// Returns a new `PortEvent`.
    pub fn new() -> Self {
        Self {
            futex: zx::Futex::new(FUTEX_WAITING),
            port: LazyLock::new(zx::Port::create),
            has_pending_user_packet: Default::default(),
            has_pending_stack_clean_packet: Default::default(),
        }
    }

    /// Wait for an event to occur, or the deadline has been reached.
    pub fn wait(&self, deadline: zx::MonotonicInstant) -> PortWaitResult {
        self.wait_with_cleaner(deadline, StackCleaner::global())
    }

    pub(crate) fn wait_with_cleaner(
        &self,
        deadline: zx::MonotonicInstant,
        cleaner: &StackCleaner,
    ) -> PortWaitResult {
        let mut state = self.futex.load(ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE);
        // Fast path for already-notified waits and non-blocking polls: avoid registering with the
        // stack cleaner when we will not block.
        loop {
            match state {
                FUTEX_WAITING => {
                    // A deadline of ZERO (or earlier) only checks for a pending notification, which
                    // the load above already did: zx_futex_wait() could only time out or observe a
                    // state change that the next wait observes as well, so skip the syscall.
                    if deadline <= zx::MonotonicInstant::ZERO {
                        return PortWaitResult::TimedOut;
                    }
                    break;
                }
                FUTEX_NOTIFIED | FUTEX_INTERRUPTED => {
                    match self.try_consume_futex_notification(state) {
                        Ok(result) => return result,
                        Err(new_state) => state = new_state,
                    }
                }
                FUTEX_USE_PORT => break,
                state => unreachable!("unexpected value = {state}"),
            }
        }

        if deadline <= zx::MonotonicInstant::ZERO {
            return self.wait_port_loop(deadline, None);
        }

        cleaner.with_port_event(self, |clean_guard| {
            self.wait_blocking_loop(state, deadline, clean_guard)
        })
    }

    fn try_consume_futex_notification(&self, state: i32) -> Result<PortWaitResult, i32> {
        debug_assert!(matches!(state, FUTEX_NOTIFIED | FUTEX_INTERRUPTED));
        match self.futex.compare_exchange(
            state,
            FUTEX_WAITING,
            ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE,
            ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE,
        ) {
            Ok(new_state) => {
                debug_assert_eq!(new_state, state);
                Ok(if new_state == FUTEX_INTERRUPTED {
                    PortWaitResult::NOTIFY_INTERRUPT
                } else {
                    PortWaitResult::NOTIFY_REGULAR
                })
            }
            Err(new_state) => {
                debug_assert_ne!(new_state, state);
                Err(new_state)
            }
        }
    }

    fn wait_blocking_loop(
        &self,
        mut state: i32,
        deadline: zx::MonotonicInstant,
        clean_guard: &StackCleanGuard<'_>,
    ) -> PortWaitResult {
        loop {
            match state {
                FUTEX_WAITING => {
                    if clean_guard.take_clean_requested(Ordering::Relaxed) {
                        starnix_stack::clean_stack();
                        state = self.futex.load(ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE);
                        continue;
                    }
                    match self.futex.wait(FUTEX_WAITING, None, deadline) {
                        Ok(()) | Err(zx::Status::BAD_STATE) => {
                            state =
                                self.futex.load(ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE);
                        }
                        Err(zx::Status::TIMED_OUT) => {
                            return PortWaitResult::TimedOut;
                        }
                        Err(e) => panic!("Unexpected error from zx_futex_wait: {e}"),
                    }
                }
                FUTEX_NOTIFIED | FUTEX_INTERRUPTED => {
                    match self.try_consume_futex_notification(state) {
                        Ok(result) => return result,
                        Err(new_state) => state = new_state,
                    }
                }
                FUTEX_USE_PORT => break,
                state => unreachable!("unexpected value = {state}"),
            }
        }

        self.wait_port_loop(deadline, Some(clean_guard))
    }

    fn wait_port_loop(
        &self,
        deadline: zx::MonotonicInstant,
        clean_guard: Option<&StackCleanGuard<'_>>,
    ) -> PortWaitResult {
        if let Some(guard) = clean_guard {
            // Order `PortEvent::futex` against `ThreadSlot::state` across `object_wait_async`'s
            // `SeqCst` swap to `FUTEX_USE_PORT`, `wake_for_stack_clean`'s `SeqCst` load of
            // `futex`, the sweeper's `SeqCst` CAS setting `CLEAN_REQUESTED` on
            // `ThreadSlot::state`, this `SeqCst` load of `futex`, and
            // `take_clean_requested(Ordering::SeqCst)`. `AcqRel` is not strong enough: no
            // synchronizes-with edge connects the sweeper to `object_wait_async` or this waiter,
            // so `wake_for_stack_clean` could read a pre-`FUTEX_USE_PORT` state (skipping port
            // notification) while `take_clean_requested` reads `CLEAN_REQUESTED == 0`. Both loads
            // here must be `SeqCst` (not `Acquire`) so reading `FUTEX_USE_PORT` enters the
            // `SeqCst` total order after the first `swap(FUTEX_USE_PORT)` (even when
            // `object_wait_async` ran on a third thread) and orders `CLEAN_REQUESTED` against it.
            // Because `FUTEX_USE_PORT` is never overwritten, we are guaranteed one of:
            // a) The first `swap(FUTEX_USE_PORT)` precedes `wake_for_stack_clean`'s `futex` load
            //    in the `SeqCst` total order, so the sweeper observes `FUTEX_USE_PORT` and calls
            //    `queue_stack_clean_packet()`.
            // b) `wake_for_stack_clean`'s `futex` load precedes the first `swap(FUTEX_USE_PORT)`,
            //    which precedes this `futex` load (since it reads `FUTEX_USE_PORT`), so by
            //    transitivity the sweeper's `CLEAN_REQUESTED` store precedes
            //    `take_clean_requested(Ordering::SeqCst)` and we clean before blocking (unless
            //    already cleaned earlier in this wait).
            assert_eq!(self.futex.load(Ordering::SeqCst), FUTEX_USE_PORT);
            if guard.take_clean_requested(Ordering::SeqCst) {
                starnix_stack::clean_stack();
            }
        }
        loop {
            match self.port.wait(deadline) {
                Ok(packet) => match packet.status() {
                    zx::sys::ZX_OK => match packet.contents() {
                        zx::PacketContents::SignalOne(sigpkt) => {
                            return PortWaitResult::Signal {
                                key: packet.key(),
                                observed: sigpkt.observed(),
                            };
                        }
                        zx::PacketContents::User(_) => {
                            // User packet w/ OK status is only used to wake up
                            // the waiter after handling process-internal events.
                            //
                            // Note that we can be woken up even when we will
                            // not handle any user events. This is because right
                            // after we set `has_pending_user_packet` to `false`,
                            // another thread can immediately queue a new user
                            // event and set `has_pending_user_packet` to `true`.
                            // However, that event will be handled by us (by the
                            // caller when this method returns) as if the event
                            // was enqueued before we received this user packet.
                            // Once the caller handles all the current user events,
                            // we end up with no remaining user events but a user
                            // packet sitting in the `zx::Port`.
                            assert!(
                                self.has_pending_user_packet
                                    .swap(false, ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE)
                            );

                            return PortWaitResult::NOTIFY_REGULAR;
                        }
                        _contents => panic!("unexpected packet = {:?}", packet),
                    },
                    zx::sys::ZX_ERR_CANCELED => return PortWaitResult::NOTIFY_INTERRUPT,
                    STACK_CLEAN_PACKET_STATUS
                        if matches!(packet.contents(), zx::PacketContents::User(_)) =>
                    {
                        // Order `PortEvent::has_pending_stack_clean_packet` against
                        // `ThreadSlot::state` across the sweeper's `SeqCst` CAS setting
                        // `CLEAN_REQUESTED`, `queue_stack_clean_packet`'s `SeqCst` `swap(true)`,
                        // this `SeqCst` `store(false)`, and
                        // `take_clean_requested(Ordering::SeqCst)`. `AcqRel` is not strong enough:
                        // no synchronizes-with edge connects the sweeper's `ThreadSlot::state`
                        // write to this waiter or this `store(false)` to the sweeper's
                        // `swap(true)` (which may read `true` from the earlier packet being
                        // drained), so store-load reordering could let the sweeper observe `true`
                        // and skip `port.queue` while we observe `CLEAN_REQUESTED == 0` and miss
                        // the current epoch's clean request. With `SeqCst`, we are guaranteed one
                        // of:
                        // a) This `store(false)` precedes `swap(true)` in the `SeqCst` total
                        //    order, so `swap(true)` sees `false` and queues a fresh packet (or a
                        //    concurrent `swap(true)` after this store does; if the port is full,
                        //    existing queued packets already wake the waiter).
                        // b) `swap(true)` precedes this `store(false)` in the `SeqCst` total
                        //    order, so by transitivity the sweeper's `CLEAN_REQUESTED` store
                        //    precedes `take_clean_requested(Ordering::SeqCst)` and we clean before
                        //    blocking again (unless already cleaned earlier in this wait).
                        self.has_pending_stack_clean_packet.store(false, Ordering::SeqCst);
                        if let Some(guard) = clean_guard
                            && guard.take_clean_requested(Ordering::SeqCst)
                        {
                            starnix_stack::clean_stack();
                        }
                    }
                    status => {
                        panic!("Unexpected status in port wait {}", status);
                    }
                },
                Err(zx::Status::TIMED_OUT) => return PortWaitResult::TimedOut,
                Err(e) => panic!("Unexpected error from port_wait: {e}"),
            }
        }
    }

    /// Wakes a thread blocked in [`Self::wait`] so it can call `starnix_stack::clean_stack()`
    /// without altering notification state or lazily creating the port for futex-only waits.
    pub(crate) fn wake_for_stack_clean(&self) {
        // Order `ThreadSlot::state` (where the caller already set `CLEAN_REQUESTED` with `SeqCst`)
        // against `PortEvent::futex`. `Acquire` is not strong enough: without `SeqCst`, this load
        // would sit outside the `SeqCst` total order with `object_wait_async`'s `SeqCst` swap to
        // `FUTEX_USE_PORT` and `wait_port_loop`'s `SeqCst` entry check, permitting this load to
        // read a pre-`FUTEX_USE_PORT` state while the waiter reads `CLEAN_REQUESTED == 0` and
        // blocks on `self.port`. With `SeqCst`, we are guaranteed one of:
        // a) The first `swap(FUTEX_USE_PORT)` precedes this load, so we read `FUTEX_USE_PORT` (it
        //    is never overwritten) and call `queue_stack_clean_packet()`.
        // b) This load precedes the first `swap(FUTEX_USE_PORT)`, so `wait_port_loop`'s `SeqCst`
        //    load of `FUTEX_USE_PORT` and `take_clean_requested(Ordering::SeqCst)` follow our
        //    `CLEAN_REQUESTED` store in the total order and observe it before blocking.
        match self.futex.load(Ordering::SeqCst) {
            FUTEX_WAITING => {
                // No post-`wake_all` `FUTEX_USE_PORT` re-check is needed: `FUTEX_USE_PORT` is never
                // overwritten, so case (b) above guarantees `wait_port_loop` observes
                // `CLEAN_REQUESTED` before blocking if `object_wait_async` swapped after this load.
                self.futex.wake_all();
            }
            FUTEX_USE_PORT => {
                self.queue_stack_clean_packet();
            }
            FUTEX_NOTIFIED | FUTEX_INTERRUPTED => {}
            other => unreachable!("unexpected value = {other}"),
        }
    }

    fn queue_stack_clean_packet(&self) {
        // Order `ThreadSlot::state` (where the caller already set `CLEAN_REQUESTED` with `SeqCst`)
        // against `PortEvent::has_pending_stack_clean_packet`. `AcqRel` is not strong enough:
        // `swap(true)` reading `true` from an older packet does not synchronize with the waiter's
        // `store(false)` when draining that packet, so `AcqRel` could let us skip `port.queue`
        // while the waiter reads `CLEAN_REQUESTED == 0` and sleeps. With `SeqCst`, we are
        // guaranteed one of:
        // a) The waiter's `store(false)` precedes this `swap(true)`, so we observe `false` and
        //    queue a fresh packet (or a concurrent `swap(true)` after `store(false)` does; if the
        //    port is full, pending packets already wake the waiter).
        // b) This `swap(true)` precedes the waiter's `store(false)`, so our `CLEAN_REQUESTED`
        //    store precedes the waiter's subsequent `take_clean_requested(Ordering::SeqCst)` in
        //    the total order and the waiter cleans before blocking again.
        if !self.has_pending_stack_clean_packet.swap(true, Ordering::SeqCst) {
            let packet = zx::Packet::from_user_packet(
                0,
                STACK_CLEAN_PACKET_STATUS,
                zx::UserPacket::default(),
            );
            // If the port queue is full, pending packets will already wake the waiter. `Release`
            // (not `SeqCst`) suffices here: no packet was enqueued, so this only releases our own
            // `swap(true)` on this single atomic with no subsequent load of `ThreadSlot::state`.
            if self.port.queue(&packet).is_err() {
                self.has_pending_stack_clean_packet.store(false, Ordering::Release);
            }
        }
    }

    /// Subscribe for signals on an object.
    ///
    /// Key `0` is reserved for internal notification and stack-clean packets; callers must pass a
    /// non-zero `key` so [`Self::cancel`] does not discard internal queued packets.
    pub fn object_wait_async(
        &self,
        handle: &dyn zx::AsHandleRef,
        key: u64,
        signals: zx::Signals,
        opts: zx::WaitAsyncOpts,
    ) -> Result<(), zx::Status> {
        // Initialize `self.port` before exposing `FUTEX_USE_PORT` so the sweeper never runs
        // `zx::Port::create()` or blocks on `LazyLock` initialization while holding `SWEEPER_BUSY`.
        let port = LazyLock::force(&self.port);

        // Order `PortEvent::futex` against `ThreadSlot::state` in the `SeqCst` total order (the
        // `Release` half also orders `LazyLock::force(&self.port)` above). `AcqRel` is not strong
        // enough: omitting the first `FUTEX_USE_PORT` write from the `SeqCst` total order breaks
        // the bridge between `wake_for_stack_clean`'s `futex.load(SeqCst)` and `wait_port_loop`'s
        // `futex.load(SeqCst)` + `take_clean_requested(Ordering::SeqCst)` (even when this call
        // runs on a third thread), letting the sweeper read a pre-`FUTEX_USE_PORT` value while the
        // waiter reads `CLEAN_REQUESTED == 0`. With `SeqCst`, we are guaranteed one of:
        // a) The first `swap(FUTEX_USE_PORT)` precedes `wake_for_stack_clean`'s `futex` load, so
        //    the sweeper sees `FUTEX_USE_PORT` and calls `queue_stack_clean_packet()`.
        // b) `wake_for_stack_clean`'s `futex` load precedes the first `swap(FUTEX_USE_PORT)`, so
        //    by transitivity the sweeper's `CLEAN_REQUESTED` store precedes `wait_port_loop`'s
        //    `futex` load (reading `FUTEX_USE_PORT`) and `take_clean_requested(Ordering::SeqCst)`.
        match self.futex.swap(FUTEX_USE_PORT, Ordering::SeqCst) {
            FUTEX_WAITING => {
                self.futex.wake_all();
            }
            state @ (FUTEX_NOTIFIED | FUTEX_INTERRUPTED) => {
                self.queue_user_packet_data(if state == FUTEX_INTERRUPTED {
                    NotifyKind::Interrupt
                } else {
                    NotifyKind::Regular
                })
            }
            FUTEX_USE_PORT => {}
            v => unreachable!("unexpected value = {v}"),
        }

        handle.as_handle_ref().wait_async(port, key, signals, opts)
    }

    /// Cancels async port notifications on an object.
    ///
    /// Key `0` is reserved for internal notification and stack-clean packets. Calling `cancel(0)`
    /// drops all queued packets with key `0`, including pending internal packets, which leaves
    /// internal pending flags stuck `true` and suppresses future wakes or stack cleans.
    pub fn cancel(&self, key: u64) {
        let _: Result<(), zx::Status> = self.port.cancel(key);
    }

    /// Queue a packet to the underlying Zircon port, which will cause the
    /// waiter to wake up.
    ///
    /// This method should only be called when the waiter is interested in
    /// events that may originate from outside of the process.
    fn queue_user_packet_data(&self, kind: NotifyKind) {
        let status = match kind {
            NotifyKind::Interrupt => zx::sys::ZX_ERR_CANCELED,
            NotifyKind::Regular => {
                if self
                    .has_pending_user_packet
                    .swap(true, ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE)
                {
                    return;
                }

                zx::sys::ZX_OK
            }
        };

        let packet = zx::Packet::from_user_packet(0, status, zx::UserPacket::default());
        self.port.queue(&packet).unwrap()
    }

    /// Marks the port as ready to handle a notification (or an interrupt) and
    /// wakes up any blocked waiters.
    pub fn notify(&self, kind: NotifyKind) {
        let futex_val = match kind {
            NotifyKind::Interrupt => FUTEX_INTERRUPTED,
            NotifyKind::Regular => FUTEX_NOTIFIED,
        };

        match self.futex.compare_exchange(
            FUTEX_WAITING,
            futex_val,
            ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE,
            ORDERING_FOR_ATOMICS_BETWEEN_NOTIFIER_AND_NOTIFEE,
        ) {
            Ok(observed) => {
                debug_assert_eq!(observed, FUTEX_WAITING);
                self.futex.wake_all();
            }
            Err(observed) => match observed {
                FUTEX_WAITING => unreachable!("this should have passed"),
                FUTEX_NOTIFIED | FUTEX_INTERRUPTED => {}
                FUTEX_USE_PORT => {
                    self.queue_user_packet_data(kind);
                }
                observed => unreachable!("unexpected value = {observed}"),
            },
        }
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use test_case::test_case;

    use super::*;
    use crate::stack_cleaner::TestStackCleaner;

    #[test]
    fn test_signal_and_wait_block() {
        const KEY: u64 = 1;
        const ASSERTED_SIGNAL: zx::Signals = zx::Signals::USER_0;

        let event = Arc::new(PortEvent::new());
        let object = zx::Event::create();
        assert_eq!(
            event.object_wait_async(&object, KEY, ASSERTED_SIGNAL, zx::WaitAsyncOpts::empty()),
            Ok(())
        );

        let event_clone = event.clone();
        let thread = std::thread::spawn(move || {
            assert_eq!(
                event_clone.wait(zx::MonotonicInstant::INFINITE),
                PortWaitResult::Signal { key: KEY, observed: ASSERTED_SIGNAL }
            );
        });

        object.signal(/*clear_mask=*/ zx::Signals::NONE, /*set_mask=*/ ASSERTED_SIGNAL).unwrap();
        thread.join().expect("join thread");
    }

    #[test]
    fn test_signal_then_wait_nonblock() {
        const KEY: u64 = 2;
        const ASSERTED_SIGNAL: zx::Signals = zx::Signals::USER_1;

        let event = PortEvent::new();
        let object = zx::Event::create();
        assert_eq!(
            event.object_wait_async(&object, KEY, ASSERTED_SIGNAL, zx::WaitAsyncOpts::empty()),
            Ok(())
        );
        object.signal(/*clear_mask=*/ zx::Signals::NONE, /*set_mask=*/ ASSERTED_SIGNAL).unwrap();

        assert_eq!(
            event.wait(zx::MonotonicInstant::INFINITE_PAST),
            PortWaitResult::Signal { key: KEY, observed: ASSERTED_SIGNAL }
        );
    }

    #[test]
    fn test_signal_then_cancel_then_wait() {
        const KEY: u64 = 3;
        const ASSERTED_SIGNAL: zx::Signals = zx::Signals::USER_2;

        let event = PortEvent::new();
        let object = zx::Event::create();

        assert_eq!(
            event.object_wait_async(&object, KEY, ASSERTED_SIGNAL, zx::WaitAsyncOpts::empty()),
            Ok(())
        );
        object.signal(/*clear_mask=*/ zx::Signals::NONE, /*set_mask=*/ ASSERTED_SIGNAL).unwrap();

        event.cancel(KEY);
        assert_eq!(event.wait(zx::MonotonicInstant::INFINITE_PAST), PortWaitResult::TimedOut);
    }

    #[test_case(NotifyKind::Interrupt, true; "interrupt with object")]
    #[test_case(NotifyKind::Regular, true; "not interrupt with object")]
    #[test_case(NotifyKind::Interrupt, false; "interrupt without object")]
    #[test_case(NotifyKind::Regular, false; "not interrupt without object")]
    fn test_notify_and_wait_block(kind: NotifyKind, with_object: bool) {
        const KEY: u64 = 4;

        let event = Arc::new(PortEvent::new());
        let object = zx::Event::create();
        if with_object {
            assert_eq!(
                event.object_wait_async(
                    &object,
                    KEY,
                    zx::Signals::USER_3,
                    zx::WaitAsyncOpts::empty()
                ),
                Ok(())
            );
        }

        let event_clone = event.clone();
        let thread = std::thread::spawn(move || {
            assert_eq!(
                event_clone.wait(zx::MonotonicInstant::INFINITE),
                PortWaitResult::Notification { kind }
            );
        });

        event.notify(kind);
        thread.join().expect("join thread");
    }

    #[test_case(NotifyKind::Interrupt, true; "interrupt with object")]
    #[test_case(NotifyKind::Regular, true; "not interrupt with object")]
    #[test_case(NotifyKind::Interrupt, false; "interrupt without object")]
    #[test_case(NotifyKind::Regular, false; "not interrupt without object")]
    fn test_notify_then_wait_nonblock(kind: NotifyKind, with_object: bool) {
        const KEY: u64 = 5;

        let event = PortEvent::new();
        let object = zx::Event::create();
        if with_object {
            assert_eq!(
                event.object_wait_async(
                    &object,
                    KEY,
                    zx::Signals::USER_4,
                    zx::WaitAsyncOpts::empty()
                ),
                Ok(())
            );
        }

        event.notify(kind);
        assert_eq!(
            event.wait(zx::MonotonicInstant::INFINITE_PAST),
            PortWaitResult::Notification { kind }
        );
    }

    #[test_case(true, zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(100)); "blocking with object")]
    #[test_case(false, zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(100)); "blocking without object")]
    #[test_case(true, zx::MonotonicInstant::INFINITE_PAST; "non blocking with object")]
    #[test_case(false, zx::MonotonicInstant::INFINITE_PAST; "non blocking without object")]
    #[test_case(true, zx::MonotonicInstant::ZERO; "zero deadline with object")]
    #[test_case(false, zx::MonotonicInstant::ZERO; "zero deadline without object")]
    fn test_wait_timeout(with_object: bool, deadline: zx::MonotonicInstant) {
        const KEY: u64 = 6;
        const ASSERTED_SIGNAL: zx::Signals = zx::Signals::USER_5;

        let event = PortEvent::new();
        let object = zx::Event::create();

        if with_object {
            assert_eq!(
                event.object_wait_async(&object, KEY, ASSERTED_SIGNAL, zx::WaitAsyncOpts::empty()),
                Ok(())
            );
        }
        assert_eq!(event.wait(deadline), PortWaitResult::TimedOut);
    }

    #[test_case(NotifyKind::Interrupt, true; "interrupt with object")]
    #[test_case(NotifyKind::Regular, true; "not interrupt with object")]
    #[test_case(NotifyKind::Interrupt, false; "interrupt without object")]
    #[test_case(NotifyKind::Regular, false; "not interrupt without object")]
    fn test_zero_deadline_timeout_then_notify(kind: NotifyKind, with_object: bool) {
        const KEY: u64 = 9;

        let event = PortEvent::new();
        let object = zx::Event::create();
        if with_object {
            assert_eq!(
                event.object_wait_async(
                    &object,
                    KEY,
                    zx::Signals::USER_4,
                    zx::WaitAsyncOpts::empty()
                ),
                Ok(())
            );
        }

        assert_eq!(event.wait(zx::MonotonicInstant::ZERO), PortWaitResult::TimedOut);
        event.notify(kind);
        assert_eq!(event.wait(zx::MonotonicInstant::ZERO), PortWaitResult::Notification { kind });
        assert_eq!(event.wait(zx::MonotonicInstant::ZERO), PortWaitResult::TimedOut);
    }

    #[test_case(NotifyKind::Regular, true; "regular with object")]
    #[test_case(NotifyKind::Interrupt, true; "interrupt with object")]
    #[test_case(NotifyKind::Regular, false; "regular without object")]
    #[test_case(NotifyKind::Interrupt, false; "interrupt without object")]
    fn test_wait_clean_stack_then_notify(kind: NotifyKind, with_object: bool) {
        const KEY: u64 = 7;

        let cleaner = TestStackCleaner::new_manual();
        let event = PortEvent::new();
        let object = zx::Event::create();
        if with_object {
            assert_eq!(
                event.object_wait_async(
                    &object,
                    KEY,
                    zx::Signals::USER_6,
                    zx::WaitAsyncOpts::empty()
                ),
                Ok(())
            );
        }

        let (thread_tx, thread_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scopeguard::defer! {
                event.notify(kind);
            }
            scope.spawn(|| {
                thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                assert_eq!(
                    event.wait_with_cleaner(zx::MonotonicInstant::INFINITE, cleaner.cleaner()),
                    PortWaitResult::Notification { kind }
                );
            });

            let waiter_thread = thread_rx.recv().unwrap();
            let block_type =
                if with_object { zx::ThreadBlockType::Port } else { zx::ThreadBlockType::Futex };
            cleaner.wait_for_blocked_threads(1);
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, block_type);
            // First tick does not wake a newly-blocked waiter; second tick wakes it once.
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 0);
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 1);
            cleaner.wait_for_clean_count(1);

            // Further ticks leave the already-clean waiter alone.
            assert!(!cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 1);
            if !with_object {
                // Futex-only waits stay in futex mode without lazily creating the port.
                assert_eq!(event.futex.load(Ordering::Acquire), FUTEX_WAITING);
                assert!(LazyLock::get(&event.port).is_none());
            }
        });
    }

    #[fuchsia::test]
    fn test_wait_clean_stack_then_signal() {
        const KEY: u64 = 10;
        const ASSERTED_SIGNAL: zx::Signals = zx::Signals::USER_6;

        let cleaner = TestStackCleaner::new_manual();
        let event = PortEvent::new();
        let object = zx::Event::create();
        assert_eq!(
            event.object_wait_async(&object, KEY, ASSERTED_SIGNAL, zx::WaitAsyncOpts::empty()),
            Ok(())
        );

        let (thread_tx, thread_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let cleanup_signal = scopeguard::guard(&object, |object| {
                let _ = object.signal(zx::Signals::NONE, ASSERTED_SIGNAL);
            });
            scope.spawn(|| {
                thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                assert_eq!(
                    event.wait_with_cleaner(zx::MonotonicInstant::INFINITE, cleaner.cleaner()),
                    PortWaitResult::Signal { key: KEY, observed: ASSERTED_SIGNAL }
                );
            });

            let waiter_thread = thread_rx.recv().unwrap();
            cleaner.wait_for_blocked_threads(1);
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Port);
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 0);
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 1);
            cleaner.wait_for_clean_count(1);
            assert!(!cleaner.advance_epoch_and_sweep());

            object.signal(zx::Signals::NONE, ASSERTED_SIGNAL).unwrap();
            scopeguard::ScopeGuard::into_inner(cleanup_signal);
        });
    }

    #[test_case(true; "with object")]
    #[test_case(false; "without object")]
    fn test_wait_clean_stack_then_timeout(with_object: bool) {
        const KEY: u64 = 8;

        let block_type =
            if with_object { zx::ThreadBlockType::Port } else { zx::ThreadBlockType::Futex };
        TestStackCleaner::assert_clean_stack_then_timeout(block_type, |deadline, cleaner| {
            let event = PortEvent::new();
            let object = zx::Event::create();
            if with_object {
                assert_eq!(
                    event.object_wait_async(
                        &object,
                        KEY,
                        zx::Signals::USER_7,
                        zx::WaitAsyncOpts::empty()
                    ),
                    Ok(())
                );
            }
            assert_eq!(event.wait_with_cleaner(deadline, cleaner), PortWaitResult::TimedOut);
        });
    }

    fn new_port_mode_event(key: u64) -> (PortEvent, zx::Event) {
        let event = PortEvent::new();
        let object = zx::Event::create();
        assert_eq!(
            event.object_wait_async(&object, key, zx::Signals::USER_0, zx::WaitAsyncOpts::empty()),
            Ok(())
        );
        (event, object)
    }

    #[fuchsia::test]
    fn test_stack_clean_packets_coalesce() {
        let (event, _object) = new_port_mode_event(11);

        // Repeated `wake_for_stack_clean()` calls coalesce to a single packet in `event.port`.
        event.wake_for_stack_clean();
        event.wake_for_stack_clean();
        assert!(event.has_pending_stack_clean_packet.load(Ordering::Acquire));
        let packet = event.port.wait(zx::MonotonicInstant::INFINITE_PAST).unwrap();
        assert_eq!(packet.status(), STACK_CLEAN_PACKET_STATUS);
        assert!(matches!(packet.contents(), zx::PacketContents::User(_)));
        assert_eq!(
            event.port.wait(zx::MonotonicInstant::INFINITE_PAST),
            Err(zx::Status::TIMED_OUT)
        );
    }

    #[test_case(
        zx::MonotonicInstant::INFINITE_PAST,
        false,
        PortWaitResult::TimedOut;
        "nonblocking timeout"
    )]
    #[test_case(
        zx::MonotonicInstant::INFINITE_PAST,
        true,
        PortWaitResult::NOTIFY_REGULAR;
        "nonblocking notify"
    )]
    #[test_case(
        zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20)),
        false,
        PortWaitResult::TimedOut;
        "blocking timeout"
    )]
    #[test_case(
        zx::MonotonicInstant::INFINITE,
        true,
        PortWaitResult::NOTIFY_REGULAR;
        "blocking notify"
    )]
    fn test_stale_stack_clean_packet_drained(
        deadline: zx::MonotonicInstant,
        notify: bool,
        expected: PortWaitResult,
    ) {
        let cleaner = TestStackCleaner::new_manual();
        let (event, _object) = new_port_mode_event(14);

        // Simulate a stale stack-clean packet left in the port queue without an active clean
        // request. Both non-blocking and blocking waits discard it without running stack cleaning
        // and still deliver any queued notification or time out as expected.
        event.wake_for_stack_clean();
        assert!(event.has_pending_stack_clean_packet.load(Ordering::Acquire));
        if notify {
            event.notify(NotifyKind::Regular);
        }
        assert_eq!(event.wait_with_cleaner(deadline, cleaner.cleaner()), expected);
        assert!(!event.has_pending_stack_clean_packet.load(Ordering::Acquire));
        assert_eq!(cleaner.clean_count(), 0);
    }

    #[fuchsia::test]
    fn test_draining_stale_stack_clean_packet_rearms_cleaning() {
        let cleaner = TestStackCleaner::new_manual();
        let (event, _object) = new_port_mode_event(15);

        event.wake_for_stack_clean();
        assert!(event.has_pending_stack_clean_packet.load(Ordering::Acquire));
        assert_eq!(
            event.wait_with_cleaner(zx::MonotonicInstant::INFINITE_PAST, cleaner.cleaner()),
            PortWaitResult::TimedOut
        );
        assert!(!event.has_pending_stack_clean_packet.load(Ordering::Acquire));

        // Clearing `has_pending_stack_clean_packet` re-arms cleaning: a subsequent sweep on a long
        // wait queues a fresh stack-clean packet and cleans once.
        let (thread_tx, thread_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scopeguard::defer! {
                event.notify(NotifyKind::Regular);
            }
            scope.spawn(|| {
                thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                assert_eq!(
                    event.wait_with_cleaner(zx::MonotonicInstant::INFINITE, cleaner.cleaner()),
                    PortWaitResult::NOTIFY_REGULAR
                );
            });

            let waiter_thread = thread_rx.recv().unwrap();
            cleaner.wait_for_blocked_threads(1);
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Port);
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 0);
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 1);
            cleaner.wait_for_clean_count(1);
            assert!(!cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.clean_count(), 1);
        });
        assert!(!event.has_pending_stack_clean_packet.load(Ordering::Acquire));
    }

    #[fuchsia::test]
    fn test_wait_clean_stack_across_futex_to_port_transition() {
        const KEY: u64 = 12;
        const ASSERTED_SIGNAL: zx::Signals = zx::Signals::USER_0;

        let cleaner = TestStackCleaner::new_manual();
        let event = PortEvent::new();
        let object = zx::Event::create();

        let (thread_tx, thread_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let cleanup_wake = scopeguard::guard(&event, |event| {
                event.notify(NotifyKind::Regular);
            });
            scope.spawn(|| {
                thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                assert_eq!(
                    event.wait_with_cleaner(zx::MonotonicInstant::INFINITE, cleaner.cleaner()),
                    PortWaitResult::Signal { key: KEY, observed: ASSERTED_SIGNAL }
                );
            });

            let waiter_thread = thread_rx.recv().unwrap();
            // Wait until blocked in futex mode, advance one epoch, then switch to port mode
            // mid-wait.
            cleaner.wait_for_blocked_threads(1);
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Futex);
            assert_eq!(event.futex.load(Ordering::Acquire), FUTEX_WAITING);
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 0);

            event
                .object_wait_async(&object, KEY, ASSERTED_SIGNAL, zx::WaitAsyncOpts::empty())
                .unwrap();
            assert_eq!(event.futex.load(Ordering::Acquire), FUTEX_USE_PORT);
            TestStackCleaner::wait_for_thread_blocked(&waiter_thread, zx::ThreadBlockType::Port);

            // Next sweep wakes the waiter via the port path (keeping the same StackCleanGuard) and
            // cleans the stack once.
            assert!(cleaner.advance_epoch_and_sweep());
            assert_eq!(cleaner.wake_count(), 1);
            cleaner.wait_for_clean_count(1);
            assert!(!cleaner.advance_epoch_and_sweep());

            object.signal(zx::Signals::NONE, ASSERTED_SIGNAL).unwrap();
            scopeguard::ScopeGuard::into_inner(cleanup_wake);
        });
    }

    #[fuchsia::test]
    fn test_wait_clean_stack_races_with_futex_to_port_transition() {
        const KEY: u64 = 13;
        const ASSERTED_SIGNAL: zx::Signals = zx::Signals::USER_0;
        const ITERATIONS: usize = 32;

        let cleaner = TestStackCleaner::new_manual();
        for iteration in 0..ITERATIONS {
            let event = PortEvent::new();
            let object = zx::Event::create();
            let race_barrier = std::sync::Barrier::new(2);
            let (thread_tx, thread_rx) = std::sync::mpsc::channel();

            std::thread::scope(|scope| {
                let cleanup_wake = scopeguard::guard(&event, |event| {
                    event.notify(NotifyKind::Regular);
                });
                let cleaner_ref = &cleaner;
                let event_ref = &event;
                let object_ref = &object;
                let barrier_ref = &race_barrier;

                scope.spawn(move || {
                    thread_tx.send(TestStackCleaner::current_thread_handle()).unwrap();
                    assert_eq!(
                        event_ref.wait_with_cleaner(
                            zx::MonotonicInstant::INFINITE,
                            cleaner_ref.cleaner(),
                        ),
                        PortWaitResult::Signal { key: KEY, observed: ASSERTED_SIGNAL }
                    );
                });

                let waiter_thread = thread_rx.recv().unwrap();
                cleaner.wait_for_blocked_threads(1);
                TestStackCleaner::wait_for_thread_blocked(
                    &waiter_thread,
                    zx::ThreadBlockType::Futex,
                );

                // Advance once so the next sweep wakes the waiter concurrently with
                // `object_wait_async` transitioning `event` from futex mode to port mode.
                assert!(cleaner.advance_epoch_and_sweep());

                let transition = scope.spawn(move || {
                    barrier_ref.wait();
                    event_ref
                        .object_wait_async(
                            object_ref,
                            KEY,
                            ASSERTED_SIGNAL,
                            zx::WaitAsyncOpts::empty(),
                        )
                        .unwrap();
                });

                race_barrier.wait();
                assert!(cleaner.advance_epoch_and_sweep());
                transition.join().unwrap();
                cleaner.wait_for_clean_count(iteration + 1);
                assert!(!cleaner.advance_epoch_and_sweep());

                object.signal(zx::Signals::NONE, ASSERTED_SIGNAL).unwrap();
                scopeguard::ScopeGuard::into_inner(cleanup_wake);
            });
            assert!(!event.has_pending_stack_clean_packet.load(Ordering::Acquire));
        }
        assert_eq!(cleaner.clean_count(), ITERATIONS);
    }
}
