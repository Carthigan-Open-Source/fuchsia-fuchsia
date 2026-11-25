// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::{
    ClientEnd, ControlHandle as _, Responder as _, create_proxy_and_stream, create_request_stream,
};
use fidl_fuchsia_power_broker as fpb;
use fuchsia_async as fasync;
use futures::StreamExt;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Weak};
use std::task::Poll;

struct ParkedStatusResponder {
    connection_id: u64,
    responder: fpb::StatusWatchPowerLevelResponder,
}

#[derive(Default)]
struct StatusState {
    /// Scope owning all server tasks for this `FakeStatus`.
    scope: fasync::Scope,
    /// Most recently published power level, or `None` if uninitialized.
    current_level: Option<fpb::PowerLevel>,
    /// Monotonic counter incremented each time `current_level` changes.
    version: u64,
    /// Next per-connection identifier assigned in `serve_stream`.
    next_connection_id: u64,
    /// Highest `version` delivered to each active connection.
    seen_versions: HashMap<u64, u64>,
    /// FIFO queue of pre-programmed `WatchPowerLevel` responses.
    queued_results: VecDeque<Result<fpb::PowerLevel, fpb::StatusError>>,
    /// Pending `WatchPowerLevel` responders waiting for a level update or `push_result` call.
    parked_responders: Vec<ParkedStatusResponder>,
    /// Total number of `WatchPowerLevel` requests received across all connections.
    watch_count: usize,
}

impl StatusState {
    fn with_scope(scope: fasync::Scope) -> Self {
        Self {
            scope,
            current_level: None,
            version: 0,
            next_connection_id: 0,
            seen_versions: HashMap::new(),
            queued_results: VecDeque::new(),
            parked_responders: Vec::new(),
            watch_count: 0,
        }
    }

    /// Updates the state's level to the given `level` and returns the current version; if the new
    /// level is different, the version is incremented before returning it.
    fn update_level_and_version(&mut self, level: fpb::PowerLevel) -> u64 {
        if self.current_level != Some(level) {
            self.current_level = Some(level);
            self.version += 1;
        }
        self.version
    }

    /// Updates the state's level to the given `level` and stores the version.
    fn record_delivered_level(&mut self, level: fpb::PowerLevel, connection_id: u64) {
        let version = self.update_level_and_version(level);
        self.seen_versions.insert(connection_id, version);
    }

    /// Handles a `WatchPowerLevel` call, returning an immediate reply if a queued result or unseen
    /// `current_level` is available, or parking `responder` until the next update.
    fn on_watch(
        &mut self,
        responder: fpb::StatusWatchPowerLevelResponder,
        connection_id: u64,
    ) -> Option<(fpb::StatusWatchPowerLevelResponder, Result<fpb::PowerLevel, fpb::StatusError>)>
    {
        self.watch_count += 1;

        // Power Broker's `Subscriber::register` closes the `Status` channel on `MultipleObservers`
        // if a prior `WatchPowerLevel` responder is still parked on the same connection.
        if let Some(pos) =
            self.parked_responders.iter().position(|item| item.connection_id == connection_id)
        {
            let stale = self.parked_responders.remove(pos);
            drop(stale.responder);
            drop(responder);
            return None;
        }

        if let Some(queued) = self.queued_results.pop_front() {
            if let Ok(level) = queued {
                self.record_delivered_level(level, connection_id);
            }
            return Some((responder, queued));
        }

        let seen = self.seen_versions.get(&connection_id).copied().unwrap_or(0);
        if seen < self.version
            && let Some(level) = self.current_level
        {
            self.seen_versions.insert(connection_id, self.version);
            return Some((responder, Ok(level)));
        }

        self.parked_responders.push(ParkedStatusResponder { connection_id, responder });
        None
    }
}

// Ensures the server channel and any parked responders for a `Status` stream are cleaned up on
// both normal exit and task cancellation. If an enclosing `fasync::Scope` cancels the stream task
// at `stream.next().await` while a `FakeStatus` clone is still alive, post-loop code never runs;
// without this `Drop` guard, any `StatusWatchPowerLevelResponder` left in `parked_responders`
// would retain its `StatusControlHandle` (`Arc<ServeInner>`), keeping the server `zx::Channel`
// open and leaving client `WatchPowerLevel` calls hung instead of observing `PEER_CLOSED`.
struct StatusStreamGuard {
    stream: Option<fpb::StatusRequestStream>,
    weak: Weak<fasync::condition::Condition<StatusState>>,
    connection_id: u64,
}

impl Drop for StatusStreamGuard {
    fn drop(&mut self) {
        // Drop the request stream before evicting parked responders so the server channel closes
        // cleanly even when the stream task is aborted at an `.await` point.
        drop(self.stream.take());
        if let Some(state) = self.weak.upgrade() {
            let mut state = state.lock();
            state.seen_versions.remove(&self.connection_id);
            state.parked_responders.retain(|item| item.connection_id != self.connection_id);
        }
    }
}

/// Fake server for `fuchsia.power.broker/Status` supporting both hanging-get power level
/// broadcasts and FIFO pre-queued `WatchPowerLevel` results.
///
/// Dropping all clones of a `FakeStatus` aborts its server tasks and closes its `Status`
/// channels.
#[must_use = "dropping FakeStatus aborts its server tasks and closes Status channels"]
#[derive(Clone)]
pub struct FakeStatus {
    state: Arc<fasync::condition::Condition<StatusState>>,
}

impl fmt::Debug for FakeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        f.debug_struct("FakeStatus")
            .field("current_level", &state.current_level)
            .field("queued_len", &state.queued_results.len())
            .field("watch_count", &state.watch_count)
            .finish()
    }
}

impl FakeStatus {
    fn from_state(state: StatusState) -> Self {
        Self { state: Arc::new(fasync::condition::Condition::new(state)) }
    }

    pub(crate) fn new_in_scope(
        scope: fasync::Scope,
        initial_level: Option<fpb::PowerLevel>,
    ) -> Self {
        let version = u64::from(initial_level.is_some());
        Self::from_state(StatusState {
            current_level: initial_level,
            version,
            ..StatusState::with_scope(scope)
        })
    }

    /// Creates a `FakeStatus` with the given `initial_level`.
    ///
    /// Server tasks run on a child of [`fuchsia_async::Scope::current`] captured at construction
    /// time; dropping all clones of this `FakeStatus` or cancelling that enclosing scope aborts its
    /// server tasks and closes its `Status` channels.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn new(initial_level: fpb::PowerLevel) -> Self {
        Self::new_in_scope(fasync::Scope::new(), Some(initial_level))
    }

    /// Creates an uninitialized `FakeStatus`; the first `WatchPowerLevel` call will park until
    /// `set_level` or `push_result` is called.
    ///
    /// Server tasks run on a child of [`fuchsia_async::Scope::current`] captured at construction
    /// time.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn new_uninitialized() -> Self {
        Self::new_in_scope(fasync::Scope::new(), None)
    }

    /// Creates a `FakeStatus` initialized with a queue of `WatchPowerLevel` responses.
    ///
    /// Server tasks run on a child of [`fuchsia_async::Scope::current`] captured at construction
    /// time.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn from_queued_results(
        results: impl IntoIterator<Item = Result<fpb::PowerLevel, fpb::StatusError>>,
    ) -> Self {
        Self::from_state(StatusState {
            queued_results: results.into_iter().collect(),
            ..Default::default()
        })
    }

    /// Spawns a `FakeStatus` with the given `initial_level` and also returns a `StatusProxy`.
    ///
    /// # Panics
    ///
    /// Panics if called outside the context of an active `fuchsia_async` executor.
    pub fn spawn(initial_level: fpb::PowerLevel) -> (Self, fpb::StatusProxy) {
        let status = Self::new(initial_level);
        let proxy = status.create_proxy();
        (status, proxy)
    }

    /// Creates a new `StatusProxy` connected to this `FakeStatus`.
    pub fn create_proxy(&self) -> fpb::StatusProxy {
        let (proxy, stream) = create_proxy_and_stream::<fpb::StatusMarker>();
        self.serve_stream(stream);
        proxy
    }

    /// Creates a new `ClientEnd<StatusMarker>` connected to this `FakeStatus`.
    pub fn create_client_end(&self) -> ClientEnd<fpb::StatusMarker> {
        let (client_end, stream) = create_request_stream::<fpb::StatusMarker>();
        self.serve_stream(stream);
        client_end
    }

    /// Serves a `StatusRequestStream` on this `FakeStatus`'s internal `Scope`.
    pub fn serve_stream(&self, stream: fpb::StatusRequestStream) {
        let (scope, connection_id) = {
            let mut state = self.state.lock();
            let id = state.next_connection_id;
            state.next_connection_id += 1;
            (state.scope.to_handle(), id)
        };
        // Construct the guard before `Scope::spawn` so cleanup still runs if the scope is already
        // closed or cancelled before the task is first polled.
        let mut guard = StatusStreamGuard {
            stream: Some(stream),
            weak: Arc::downgrade(&self.state),
            connection_id,
        };
        scope.spawn(async move {
            loop {
                let next_req = guard
                    .stream
                    .as_mut()
                    .expect("stream stays Some until guard drops")
                    .next()
                    .await;
                let Some(Ok(request)) = next_req else {
                    break;
                };
                match request {
                    fpb::StatusRequest::WatchPowerLevel { responder } => {
                        let Some(state) = guard.weak.upgrade() else {
                            break;
                        };
                        let immediate_reply = {
                            let mut state = state.lock();
                            let reply = state.on_watch(responder, guard.connection_id);
                            for waker in state.drain_wakers() {
                                waker.wake();
                            }
                            reply
                        };
                        if let Some((responder, reply)) = immediate_reply {
                            let _ = responder.send(reply);
                        }
                    }
                    fpb::StatusRequest::_UnknownMethod { ordinal, .. } => {
                        log::warn!("FakeStatus ignoring unknown method ordinal: {ordinal}");
                    }
                }
            }
        });
    }

    /// Sets the current `PowerLevel` to a given value, and notifies any parked `WatchPowerLevel`
    /// responders that haven't observed the latest published version.
    ///
    /// Takes precedence over any unconsumed responses previously queued via [`Self::push_result`]
    /// or [`Self::from_queued_results`], discarding them.
    pub fn set_level(&self, level: fpb::PowerLevel) {
        let parked: Vec<_> = {
            let mut state = self.state.lock();
            state.queued_results.clear();
            let target_version = state.update_level_and_version(level);
            let StatusState { seen_versions, parked_responders, .. } = &mut *state;
            parked_responders.retain(|item| !item.responder.control_handle().is_closed());
            parked_responders
                .extract_if(.., |item| {
                    if seen_versions.get(&item.connection_id).copied().unwrap_or(0) < target_version
                    {
                        seen_versions.insert(item.connection_id, target_version);
                        true
                    } else {
                        false
                    }
                })
                .collect()
        };

        for item in parked {
            let _ = item.responder.send(Ok(level));
        }
    }

    /// Pushes a single `WatchPowerLevel` result, which is immediately delivered to a single parked
    /// responder (in order) or queued if none are waiting.
    ///
    /// Unconsumed queued responses are cleared if [`Self::set_level`] is called before a watch.
    pub fn push_result(&self, result: Result<fpb::PowerLevel, fpb::StatusError>) {
        let responder = {
            let mut state = self.state.lock();
            state.parked_responders.retain(|item| !item.responder.control_handle().is_closed());
            let target =
                (!state.parked_responders.is_empty()).then(|| state.parked_responders.remove(0));
            if let Some(item) = target {
                if let Ok(level) = result {
                    state.record_delivered_level(level, item.connection_id);
                }
                Some(item.responder)
            } else {
                state.queued_results.push_back(result);
                None
            }
        };
        if let Some(responder) = responder {
            let _ = responder.send(result);
        }
    }

    /// Returns the most recently published power level, if any.
    ///
    /// Updated by [`Self::set_level`] and whenever an un-cleared `Ok(level)` response from
    /// [`Self::push_result`] or [`Self::from_queued_results`] is delivered.
    pub fn current_level(&self) -> Option<fpb::PowerLevel> {
        self.state.lock().current_level
    }

    /// Returns the total number of `WatchPowerLevel` calls received across connected channels.
    pub fn watch_count(&self) -> usize {
        self.state.lock().watch_count
    }

    /// Resolves once `watch_count() >= expected`.
    pub async fn wait_for_watches(&self, expected: usize) {
        self.state
            .when(
                |state| {
                    if state.watch_count >= expected { Poll::Ready(()) } else { Poll::Pending }
                },
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Verify FakeStatus hanging-get level watching and queued result delivery.
    #[fuchsia::test]
    async fn status_hanging_get_and_queued_results() {
        // Verify initial watch_power_level returns the spawned initial level.
        let (status, proxy) = FakeStatus::spawn(1);
        assert_eq!(status.current_level(), Some(1));
        assert_eq!(status.watch_count(), 0);
        assert_eq!(proxy.watch_power_level().await.unwrap(), Ok(1));
        assert_eq!(status.watch_count(), 1);

        // Verify subsequent watch_power_level parks and advances wait_for_watches.
        let mut next_watch = proxy.watch_power_level();
        assert!(futures::poll!(&mut next_watch).is_pending());
        status.wait_for_watches(2).await;
        assert_eq!(status.watch_count(), 2);

        // Verify set_level wakes parked watch_power_level calls with the new level.
        status.set_level(3);
        assert_eq!(status.current_level(), Some(3));
        assert_eq!(next_watch.await.unwrap(), Ok(3));

        // Verify from_queued_results serves scripted Ok and Err responses in order.
        let queued =
            FakeStatus::from_queued_results([Ok(0), Err(fpb::StatusError::Unknown), Ok(2)]);
        assert_eq!(queued.current_level(), None);
        let queued_proxy = queued.create_proxy();
        assert_eq!(queued_proxy.watch_power_level().await.unwrap(), Ok(0));
        assert_eq!(queued.current_level(), Some(0));
        assert_eq!(queued_proxy.watch_power_level().await.unwrap(), Err(fpb::StatusError::Unknown));
        assert_eq!(queued.current_level(), Some(0));
        assert_eq!(queued_proxy.watch_power_level().await.unwrap(), Ok(2));
        assert_eq!(queued.current_level(), Some(2));
        assert_eq!(queued.watch_count(), 3);

        // Verify push_result queues responses in FIFO order when no responder is parked.
        queued.push_result(Err(fpb::StatusError::Unknown));
        queued.push_result(Ok(5));
        assert_eq!(queued_proxy.watch_power_level().await.unwrap(), Err(fpb::StatusError::Unknown));
        assert_eq!(queued_proxy.watch_power_level().await.unwrap(), Ok(5));
        assert_eq!(queued.current_level(), Some(5));
    }

    // Verify set_level with an unchanged level is a no-op and queued Ok results update
    // current_level for subsequent subscribers.
    #[fuchsia::test]
    async fn status_unchanged_level_and_queued_initial_level() {
        // Verify set_level only wakes parked WatchPowerLevel callers when the level changes.
        let (status, proxy) = FakeStatus::spawn(1);
        assert_eq!(proxy.watch_power_level().await.unwrap(), Ok(1));

        let mut watch_fut = proxy.watch_power_level();
        assert!(futures::poll!(&mut watch_fut).is_pending());
        status.wait_for_watches(2).await;

        status.set_level(1);
        assert!(futures::poll!(&mut watch_fut).is_pending());

        status.set_level(2);
        assert_eq!(watch_fut.await.unwrap(), Ok(2));

        // Verify consuming a queued Ok response updates current_level for new proxies.
        let queued = FakeStatus::from_queued_results([Ok(5)]);
        assert_eq!(queued.create_proxy().watch_power_level().await.unwrap(), Ok(5));
        assert_eq!(queued.create_proxy().watch_power_level().await.unwrap(), Ok(5));
    }

    // Verify FakeStatus skips closed subscribers when delivering push_result and updates
    // current_level for late proxies.
    #[fuchsia::test]
    async fn status_closed_subscriber_cleanup() {
        let uninit = FakeStatus::new_uninitialized();
        let dead_proxy = uninit.create_proxy();
        let live_proxy = uninit.create_proxy();

        // Park dead_proxy first, then spawn live_proxy so dead_proxy sits ahead of it.
        let mut dead_watch = dead_proxy.watch_power_level();
        assert!(futures::poll!(&mut dead_watch).is_pending());
        uninit.wait_for_watches(1).await;

        let live_watch = fasync::Task::spawn(async move { live_proxy.watch_power_level().await });
        uninit.wait_for_watches(2).await;

        // Closing dead_proxy must allow push_result to skip it and wake live_proxy.
        drop(dead_watch);
        drop(dead_proxy);
        uninit.push_result(Ok(4));
        assert_eq!(live_watch.await.unwrap(), Ok(4));

        // New proxies observe the delivered level immediately.
        let late_proxy = uninit.create_proxy();
        assert_eq!(late_proxy.watch_power_level().await.unwrap(), Ok(4));
    }

    // Verify push_result wakes one subscriber in registration order while set_level catches up
    // remaining subscribers without double-waking already caught-up peers.
    #[fuchsia::test]
    async fn status_multi_subscriber_push_and_catch_up() {
        let multi = FakeStatus::new_uninitialized();
        let sub_a = multi.create_proxy();
        let sub_b = multi.create_proxy();

        // Register sub_a before sub_b deterministically via wait_for_watches.
        let mut watch_a = sub_a.watch_power_level();
        assert!(futures::poll!(&mut watch_a).is_pending());
        multi.wait_for_watches(1).await;

        let mut watch_b = sub_b.watch_power_level();
        assert!(futures::poll!(&mut watch_b).is_pending());
        multi.wait_for_watches(2).await;

        // push_result wakes only the first parked subscriber (sub_a).
        multi.push_result(Ok(7));
        assert_eq!(watch_a.await.unwrap(), Ok(7));
        assert!(futures::poll!(&mut watch_b).is_pending());

        // Re-park sub_a on version 1, then set_level(7) catches up sub_b without waking sub_a.
        let mut next_watch_a = sub_a.watch_power_level();
        assert!(futures::poll!(&mut next_watch_a).is_pending());
        multi.wait_for_watches(3).await;

        multi.set_level(7);
        assert_eq!(watch_b.await.unwrap(), Ok(7));
        assert!(futures::poll!(&mut next_watch_a).is_pending());

        // Advancing to a new level wakes sub_a.
        multi.set_level(8);
        assert_eq!(next_watch_a.await.unwrap(), Ok(8));
    }

    // Verify issuing a second concurrent WatchPowerLevel on a channel with a parked responder
    // closes the Status channel (matching Power Broker's single-observer hanging-get contract).
    #[fuchsia::test(allow_stalls = false)]
    async fn status_concurrent_watch_closes_channel() {
        let (status, proxy) = FakeStatus::spawn(8);
        assert_eq!(proxy.watch_power_level().await.unwrap(), Ok(8));

        let mut parked = proxy.watch_power_level();
        assert!(futures::poll!(&mut parked).is_pending());
        status.wait_for_watches(2).await;

        assert!(proxy.watch_power_level().await.unwrap_err().is_closed());
        assert!(parked.await.unwrap_err().is_closed());
    }

    // Verify dropping all FakeStatus clones or cancelling an enclosing Scope closes Status
    // channels.
    #[fuchsia::test]
    async fn status_drop_and_scope_cancellation() {
        // Verify cancelling an enclosing Scope drops parked responders and closes the channel.
        let parent_scope = fasync::Scope::new();
        let scoped_status = parent_scope.compute(async { FakeStatus::new_uninitialized() }).await;
        let scoped_proxy = scoped_status.create_proxy();
        let mut parked_watch = scoped_proxy.watch_power_level();
        assert!(futures::poll!(&mut parked_watch).is_pending());
        scoped_status.wait_for_watches(1).await;
        parent_scope.cancel().await;
        assert!(parked_watch.await.is_err());
        drop(scoped_status);

        // Verify dropping all FakeStatus clones aborts server tasks and closes Status channels.
        let (drop_status, drop_proxy) = FakeStatus::spawn(1);
        drop(drop_status);
        assert!(drop_proxy.watch_power_level().await.is_err());
    }
}
