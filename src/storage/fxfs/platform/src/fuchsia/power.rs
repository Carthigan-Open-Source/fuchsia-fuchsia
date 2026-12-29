// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_power_battery::{
    PowerSourceCondition, PowerSourceWaiterMarker, PowerSourceWaiterProxy,
    PowerSourceWaiterWaitForPowerSourceRequest,
};
use fidl_fuchsia_power_system as _;
use fuchsia_async as fasync;
use fuchsia_component_client::connect_to_protocol;
use futures::stream::{BoxStream, StreamExt};
use fxfs::filesystem::{PowerManager, PowerSource, WakeLease};
use fxfs::log::*;
use std::sync::Arc;
use std::time::Duration;

const FXFS_TRIM_POWER_SOURCE_WATCHER_NAME: &str = "fxfs-trim";

pub struct FuchsiaPowerManager {}

impl FuchsiaPowerManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {})
    }

    fn watch_power_source_with_proxy(
        proxy: PowerSourceWaiterProxy,
        delay: Duration,
    ) -> BoxStream<'static, PowerSource> {
        let initial_deadline = fasync::BootInstant::after(delay.into());
        let initial_request_deadline = (!delay.is_zero()).then(|| initial_deadline.into_zx());

        futures::stream::unfold(
            (proxy, PowerSourceCondition::ExternalPower, initial_request_deadline),
            move |(proxy, condition, deadline)| async move {
                let request = PowerSourceWaiterWaitForPowerSourceRequest {
                    name: Some(FXFS_TRIM_POWER_SOURCE_WATCHER_NAME.to_string()),
                    condition: Some(condition),
                    deadline,
                    ..Default::default()
                };
                match proxy.wait_for_power_source(&request).await {
                    Ok(Ok(response)) => {
                        let (event, next_condition) = match condition {
                            PowerSourceCondition::ExternalPower => (
                                PowerSource::External(response.wake_lease.map(WakeLease::new)),
                                PowerSourceCondition::Battery,
                            ),
                            PowerSourceCondition::Battery => {
                                (PowerSource::Battery, PowerSourceCondition::ExternalPower)
                            }
                            other => unreachable!("Unexpected PowerSourceCondition: {other:?}"),
                        };
                        return Some((event, (proxy, next_condition, None)));
                    }
                    Ok(Err(error)) => {
                        error!(error:?; "PowerSourceWaiter failed; falling back to timer");
                    }
                    Err(error) if error.is_closed() => {
                        debug!(error:?; "PowerSourceWaiter unavailable; falling back to timer");
                    }
                    Err(error) => {
                        error!(error:?; "Failed to wait for power source");
                    }
                }
                drop(proxy);
                fasync::Timer::new(initial_deadline).await;
                None
            },
        )
        .boxed()
    }
}

impl PowerManager for FuchsiaPowerManager {
    fn watch_power_source(self: Arc<Self>, delay: Duration) -> BoxStream<'static, PowerSource> {
        match connect_to_protocol::<PowerSourceWaiterMarker>() {
            Ok(proxy) => Self::watch_power_source_with_proxy(proxy, delay),
            Err(error) => {
                warn!(error:?; "Failed to connect to PowerSourceWaiter");
                futures::stream::unfold((), move |()| async move {
                    fasync::Timer::new(fasync::BootInstant::after(delay.into())).await;
                    None
                })
                .boxed()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use fidl_fuchsia_power_battery::{
        PowerSourceWaiterRequest, PowerSourceWaiterRequestStream,
        PowerSourceWaiterWaitForPowerSourceResponse, WaitError,
    };
    use std::task::Poll;
    use test_case::test_case;

    async fn expect_wait_for_power_source(
        waiter_stream: &mut PowerSourceWaiterRequestStream,
        expected_condition: PowerSourceCondition,
        expected_deadline: Option<zx::BootInstant>,
        reply: Result<Option<zx::EventPair>, WaitError>,
    ) {
        match waiter_stream.next().await {
            Some(Ok(PowerSourceWaiterRequest::WaitForPowerSource { payload, responder })) => {
                assert_eq!(payload.name.as_deref(), Some(FXFS_TRIM_POWER_SOURCE_WATCHER_NAME));
                assert_eq!(payload.condition, Some(expected_condition));
                assert_eq!(payload.deadline, expected_deadline);
                let response = reply.map(|wake_lease| {
                    PowerSourceWaiterWaitForPowerSourceResponse { wake_lease, ..Default::default() }
                });
                responder.send(response).unwrap();
            }
            other => panic!("Unexpected request: {:?}", other),
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_watch_power_source_events_and_lease() {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let _manager = FuchsiaPowerManager::new();
        let (proxy, mut waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<PowerSourceWaiterMarker>();

        let delay = Duration::from_secs(60);
        let expected_initial_deadline = fasync::BootInstant::after(delay.into()).into_zx();
        let mut power_stream = FuchsiaPowerManager::watch_power_source_with_proxy(proxy, delay);

        let server_task = fasync::Task::spawn(async move {
            // 1st call: Wait until on external power after initial deadline -> present wake lease.
            let (lease_token, lease_peer) = zx::EventPair::create();
            expect_wait_for_power_source(
                &mut waiter_stream,
                PowerSourceCondition::ExternalPower,
                Some(expected_initial_deadline),
                Ok(Some(lease_token)),
            )
            .await;

            // 2nd call: Wait until on battery (`deadline` omitted) -> absent wake lease.
            expect_wait_for_power_source(
                &mut waiter_stream,
                PowerSourceCondition::Battery,
                None,
                Ok(None),
            )
            .await;

            // 3rd call: Wait until back on external power (`deadline` omitted) -> present lease.
            let (replug_lease_token, _replug_lease_peer) = zx::EventPair::create();
            expect_wait_for_power_source(
                &mut waiter_stream,
                PowerSourceCondition::ExternalPower,
                None,
                Ok(Some(replug_lease_token)),
            )
            .await;

            lease_peer
        });

        let lease = assert_matches!(
            power_stream.next().await,
            Some(PowerSource::External(Some(lease))) => lease
        );

        assert_matches!(power_stream.next().await, Some(PowerSource::Battery));
        drop(lease);

        assert_matches!(power_stream.next().await, Some(PowerSource::External(Some(_))));

        let lease_peer = server_task.await;
        assert!(
            lease_peer
                .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .is_ok()
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_watch_power_source_external_without_lease() {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let (proxy, mut waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<PowerSourceWaiterMarker>();

        let mut power_stream =
            FuchsiaPowerManager::watch_power_source_with_proxy(proxy, Duration::ZERO);

        let server_task = fasync::Task::spawn(async move {
            // On external power without a wake lease (suspend disabled) and zero delay (`None`).
            expect_wait_for_power_source(
                &mut waiter_stream,
                PowerSourceCondition::ExternalPower,
                None,
                Ok(None),
            )
            .await;

            // Watcher must still flip to waiting for `Battery`.
            expect_wait_for_power_source(
                &mut waiter_stream,
                PowerSourceCondition::Battery,
                None,
                Ok(None),
            )
            .await;
        });

        assert_matches!(power_stream.next().await, Some(PowerSource::External(None)));
        assert_matches!(power_stream.next().await, Some(PowerSource::Battery));
        server_task.await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_watch_power_source_wait_error_falls_back_to_timer() {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let (proxy, mut waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<PowerSourceWaiterMarker>();

        let delay = Duration::from_secs(60);
        let expected_initial_deadline = fasync::BootInstant::after(delay.into()).into_zx();
        let mut power_stream = FuchsiaPowerManager::watch_power_source_with_proxy(proxy, delay);

        let server_task = fasync::Task::spawn(async move {
            expect_wait_for_power_source(
                &mut waiter_stream,
                PowerSourceCondition::ExternalPower,
                Some(expected_initial_deadline),
                Err(WaitError::WakeLeaseUnavailable),
            )
            .await;
            // The client must drop `proxy` before awaiting the fallback timer.
            assert!(waiter_stream.next().await.is_none());
        });

        let mut next_fut = power_stream.next();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut next_fut).await.is_pending());
        server_task.await;

        // Error before `initial_deadline` must still wait until `initial_deadline` before ending.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_seconds(60),
        )
        .await;
        assert_matches!(
            fasync::TestExecutor::poll_until_stalled(&mut next_fut).await,
            Poll::Ready(None)
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_watch_power_source_disconnected_proxy_waits_for_delay() {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let (proxy, waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<PowerSourceWaiterMarker>();
        drop(waiter_stream);

        let delay = Duration::from_secs(60);
        let mut power_stream = FuchsiaPowerManager::watch_power_source_with_proxy(proxy, delay);
        let mut next_fut = power_stream.next();

        // Early disconnect must still wait until `initial_deadline` before terminating the stream.
        assert!(fasync::TestExecutor::poll_until_stalled(&mut next_fut).await.is_pending());

        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_seconds(30),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut next_fut).await.is_pending());

        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_seconds(30),
        )
        .await;
        assert_matches!(
            fasync::TestExecutor::poll_until_stalled(&mut next_fut).await,
            Poll::Ready(None)
        );
    }

    #[test_case(true; "wait_error")]
    #[test_case(false; "peer_closed")]
    #[fuchsia::test(allow_stalls = false)]
    async fn test_watch_power_source_battery_wait_failure_ends_immediately(
        return_wait_error: bool,
    ) {
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let (proxy, mut waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<PowerSourceWaiterMarker>();

        let delay = Duration::from_secs(60);
        let expected_initial_deadline = fasync::BootInstant::after(delay.into()).into_zx();
        let mut power_stream = FuchsiaPowerManager::watch_power_source_with_proxy(proxy, delay);

        let server_task = fasync::Task::spawn(async move {
            let (lease_token, _lease_peer) = zx::EventPair::create();
            expect_wait_for_power_source(
                &mut waiter_stream,
                PowerSourceCondition::ExternalPower,
                Some(expected_initial_deadline),
                Ok(Some(lease_token)),
            )
            .await;

            // Second call waits for `Battery` with no deadline.
            match waiter_stream.next().await {
                Some(Ok(PowerSourceWaiterRequest::WaitForPowerSource { payload, responder })) => {
                    assert_eq!(payload.name.as_deref(), Some(FXFS_TRIM_POWER_SOURCE_WATCHER_NAME));
                    assert_eq!(payload.condition, Some(PowerSourceCondition::Battery));
                    assert_eq!(payload.deadline, None);
                    if return_wait_error {
                        responder.send(Err(WaitError::WakeLeaseUnavailable)).unwrap();
                        // The client must drop `proxy` before ending the stream.
                        assert!(waiter_stream.next().await.is_none());
                    } else {
                        drop(responder);
                        drop(waiter_stream);
                    }
                }
                other => panic!("Unexpected request: {:?}", other),
            }
        });

        // Advance past `initial_deadline` before completing the first wait.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_seconds(60),
        )
        .await;
        assert_matches!(power_stream.next().await, Some(PowerSource::External(Some(_))));

        // Failure on the `Battery` wait after `initial_deadline` must end immediately without
        // re-waiting `delay`.
        let mut next_fut = power_stream.next();
        assert_matches!(
            fasync::TestExecutor::poll_until_stalled(&mut next_fut).await,
            Poll::Ready(None)
        );
        server_task.await;
    }
}
