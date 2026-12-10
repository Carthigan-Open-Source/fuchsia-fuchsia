// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl::endpoints::{ControlHandle as _, Responder as _};
use fidl_fuchsia_power_broker as fpb;
use fuchsia_async as fasync;
use futures::StreamExt;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Weak};
#[cfg(test)]
use std::task::Poll;

struct ParkedStatusResponder {
    connection_id: u64,
    responder: fpb::StatusWatchPowerLevelResponder,
}

struct StatusState {
    /// Scope owning all server tasks for this `FakeStatus`, or `None` once explicitly closed.
    scope: Option<fasync::Scope>,
    /// Most recently published power level, or `None` if uninitialized.
    current_level: Option<fpb::PowerLevel>,
    /// Monotonic counter incremented each time `current_level` changes.
    version: u64,
    /// Next per-connection identifier assigned in `serve_stream`.
    next_connection_id: u64,
    /// Highest `version` delivered to each active connection.
    seen_versions: HashMap<u64, u64>,
    /// Pending `WatchPowerLevel` responders waiting for a level update.
    parked_responders: Vec<ParkedStatusResponder>,
    /// Total number of `WatchPowerLevel` requests received across all connections.
    #[cfg(test)]
    watch_count: usize,
}

impl StatusState {
    fn with_scope(scope: fasync::Scope, initial_level: Option<fpb::PowerLevel>) -> Self {
        let version = u64::from(initial_level.is_some());
        Self {
            scope: Some(scope),
            current_level: initial_level,
            version,
            next_connection_id: 0,
            seen_versions: HashMap::new(),
            parked_responders: Vec::new(),
            #[cfg(test)]
            watch_count: 0,
        }
    }

    /// Handles a `WatchPowerLevel` call, returning an immediate reply if an unseen
    /// `current_level` is available, or parking `responder` until the next update.
    fn on_watch(
        &mut self,
        responder: fpb::StatusWatchPowerLevelResponder,
        connection_id: u64,
    ) -> Option<(fpb::StatusWatchPowerLevelResponder, fpb::PowerLevel)> {
        #[cfg(test)]
        {
            self.watch_count += 1;
        }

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

        let seen = self.seen_versions.get(&connection_id).copied().unwrap_or(0);
        if seen < self.version
            && let Some(level) = self.current_level
        {
            self.seen_versions.insert(connection_id, self.version);
            return Some((responder, level));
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

/// Internal hanging-get server backing `ElementControl::OpenStatusChannel`.
#[must_use = "dropping FakeStatus aborts its server tasks and closes Status channels"]
#[derive(Clone)]
pub(crate) struct FakeStatus {
    state: Arc<fasync::condition::Condition<StatusState>>,
}

impl fmt::Debug for FakeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        f.debug_struct("FakeStatus")
            .field("current_level", &state.current_level)
            .field("parked_responders", &state.parked_responders.len())
            .finish()
    }
}

impl FakeStatus {
    pub(crate) fn new_in_scope(
        scope: fasync::Scope,
        initial_level: Option<fpb::PowerLevel>,
    ) -> Self {
        Self {
            state: Arc::new(fasync::condition::Condition::new(StatusState::with_scope(
                scope,
                initial_level,
            ))),
        }
    }

    /// Aborts all active `Status` server tasks and drops any parked responders, closing all
    /// `Status` channels even if another clone of `FakeStatus` is temporarily alive.
    pub(crate) fn close(&self) {
        let (scope, parked) = {
            let mut state = self.state.lock();
            (state.scope.take(), std::mem::take(&mut state.parked_responders))
        };
        drop(parked);
        drop(scope);
    }

    /// Serves a `StatusRequestStream` on this `FakeStatus`'s internal `Scope`.
    pub(crate) fn serve_stream(&self, stream: fpb::StatusRequestStream) {
        let (scope, connection_id) = {
            let mut state = self.state.lock();
            let Some(scope) = state.scope.as_ref().map(|scope| scope.to_handle()) else {
                return;
            };
            let id = state.next_connection_id;
            state.next_connection_id += 1;
            (scope, id)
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
                        let (immediate_reply, dropped_responder, closed) = {
                            let mut state = state.lock();
                            if state.scope.is_none() {
                                (None, Some(responder), true)
                            } else {
                                let reply = state.on_watch(responder, guard.connection_id);
                                #[cfg(test)]
                                for waker in state.drain_wakers() {
                                    waker.wake();
                                }
                                (reply, None, false)
                            }
                        };
                        drop(dropped_responder);
                        if closed {
                            break;
                        }
                        if let Some((responder, level)) = immediate_reply {
                            let _ = responder.send(Ok(level));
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
    pub(crate) fn set_level(&self, level: fpb::PowerLevel) {
        let parked: Vec<_> = {
            let mut state = self.state.lock();
            if state.scope.is_none() {
                return;
            }
            let StatusState { current_level, version, seen_versions, parked_responders, .. } =
                &mut *state;
            parked_responders.retain(|item| !item.responder.control_handle().is_closed());
            if *current_level == Some(level) {
                return;
            }
            *current_level = Some(level);
            *version += 1;
            for item in parked_responders.iter() {
                seen_versions.insert(item.connection_id, *version);
            }
            parked_responders.drain(..).collect()
        };

        for item in parked {
            let _ = item.responder.send(Ok(level));
        }
    }

    /// Resolves once `watch_count >= expected`.
    #[cfg(test)]
    pub(crate) async fn wait_for_watches(&self, expected: usize) {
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
    use fidl::endpoints::create_proxy_and_stream;

    impl FakeStatus {
        fn new_uninitialized() -> Self {
            Self::new_in_scope(fasync::Scope::new(), None)
        }

        fn spawn(initial_level: fpb::PowerLevel) -> (Self, fpb::StatusProxy) {
            let status = Self::new_in_scope(fasync::Scope::new(), Some(initial_level));
            let proxy = status.create_proxy();
            (status, proxy)
        }

        fn create_proxy(&self) -> fpb::StatusProxy {
            let (proxy, stream) = create_proxy_and_stream::<fpb::StatusMarker>();
            self.serve_stream(stream);
            proxy
        }
    }

    // Verify FakeStatus hanging-get broadcasts, unchanged-level filtering, and late subscriber
    // catch-up.
    #[fuchsia::test]
    async fn status_hanging_get_and_multi_subscriber() {
        let (status, proxy) = FakeStatus::spawn(1);
        assert_eq!(proxy.watch_power_level().await.unwrap(), Ok(1));

        let mut next_watch = proxy.watch_power_level();
        assert!(futures::poll!(&mut next_watch).is_pending());
        status.wait_for_watches(2).await;

        // Setting the same level is a no-op for already-caught-up subscribers.
        status.set_level(1);
        assert!(futures::poll!(&mut next_watch).is_pending());

        status.set_level(3);
        assert_eq!(next_watch.await.unwrap(), Ok(3));

        // Verify multiple live subscribers receive broadcasts concurrently.
        let multi = FakeStatus::new_uninitialized();
        let sub_a = multi.create_proxy();
        let sub_b = multi.create_proxy();

        let mut watch_a = sub_a.watch_power_level();
        assert!(futures::poll!(&mut watch_a).is_pending());
        let mut watch_b = sub_b.watch_power_level();
        assert!(futures::poll!(&mut watch_b).is_pending());
        multi.wait_for_watches(2).await;

        multi.set_level(7);
        assert_eq!(watch_a.await.unwrap(), Ok(7));
        assert_eq!(watch_b.await.unwrap(), Ok(7));

        let mut watch_a = sub_a.watch_power_level();
        assert!(futures::poll!(&mut watch_a).is_pending());
        let mut watch_b = sub_b.watch_power_level();
        assert!(futures::poll!(&mut watch_b).is_pending());
        multi.wait_for_watches(4).await;

        // Closed parked responders are evicted by set_level even when the level is unchanged.
        drop(watch_b);
        drop(sub_b);
        multi.set_level(7);
        assert!(futures::poll!(&mut watch_a).is_pending());
        assert_eq!(multi.state.lock().parked_responders.len(), 1);

        multi.set_level(8);
        assert_eq!(watch_a.await.unwrap(), Ok(8));

        let late_sub = multi.create_proxy();
        assert_eq!(late_sub.watch_power_level().await.unwrap(), Ok(8));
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
