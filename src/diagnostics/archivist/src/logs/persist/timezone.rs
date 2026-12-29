// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Cancel-safe hanging-get client for `fuchsia.time.TimezoneOffsetWatcher`.

use super::format::{NANOS_PER_SECOND, SECONDS_PER_DAY};
use fidl::client::QueryResponseFut;
use fidl_fuchsia_time as ftime;
use fuchsia_async::{TimeoutExt, Timer};
use fuchsia_component::client::connect_to_protocol;
#[cfg(test)]
use futures::StreamExt;
use futures::future::FusedFuture;
use futures::{FutureExt, select_biased};
use log::{debug, warn};
use std::future::pending;
use std::pin::{Pin, pin};
use std::time::Duration;

fn parse_utc_offset_secs(response: ftime::TimezoneOffsetWatcherWatchOffsetResponse) -> Option<i64> {
    let nanos = response.utc_offset?;
    let secs = nanos / NANOS_PER_SECOND;
    if !(-SECONDS_PER_DAY..=SECONDS_PER_DAY).contains(&secs) {
        warn!("Ignoring out-of-range timezone UTC offset: {secs}s");
        return None;
    }
    Some(secs)
}

enum WatchState {
    Watching {
        proxy: ftime::TimezoneOffsetWatcherProxy,
        in_flight: QueryResponseFut<ftime::TimezoneOffsetWatcherWatchOffsetResponse>,
    },
    Reconnecting(Pin<Box<Timer>>),
    Stopped,
}

/// Cancel-safe hanging-get client for the optional `fuchsia.time.TimezoneOffsetWatcher` protocol.
///
/// If the very first `WatchOffset` fails (e.g. `PEER_CLOSED` when unrouted), watching stops
/// immediately and timestamps stay in UTC. Once at least one response has been received, later
/// disconnects retain the last known offset and reconnect after `reconnect_backoff`.
pub(super) struct TimezoneWatcher<F> {
    connect: F,
    state: WatchState,
    offset_secs: i64,
    ever_received: bool,
    /// Suppresses repeated disconnect warnings while reconnecting so a permanently stopped
    /// provider cannot trigger a self-feeding 5-second warning and disk-write loop.
    disconnect_warned: bool,
    reconnect_backoff: Duration,
}

impl<F: FnMut() -> Option<ftime::TimezoneOffsetWatcherProxy>> TimezoneWatcher<F> {
    pub(super) fn new(mut connect: F, reconnect_backoff: Duration) -> Self {
        let state = match connect() {
            Some(proxy) => {
                let in_flight = proxy.watch_offset();
                WatchState::Watching { proxy, in_flight }
            }
            None => WatchState::Stopped,
        };
        Self {
            connect,
            state,
            offset_secs: 0,
            ever_received: false,
            disconnect_warned: false,
            reconnect_backoff,
        }
    }

    pub(super) fn offset_secs(&self) -> i64 {
        self.offset_secs
    }

    fn handle_result(
        &mut self,
        result: Result<ftime::TimezoneOffsetWatcherWatchOffsetResponse, fidl::Error>,
    ) -> bool {
        match result {
            Ok(response) => {
                self.ever_received = true;
                self.disconnect_warned = false;
                if let WatchState::Watching { proxy, in_flight } = &mut self.state {
                    *in_flight = proxy.watch_offset();
                }
                if let Some(secs) = parse_utc_offset_secs(response)
                    && secs != self.offset_secs
                {
                    self.offset_secs = secs;
                    debug!("Updated persistent log timezone offset to UTC{secs:+}s");
                    return true;
                }
                false
            }
            Err(err) => {
                if self.ever_received {
                    let backoff = self.reconnect_backoff;
                    if !self.disconnect_warned {
                        warn!(
                            "TimezoneOffsetWatcher disconnected ({err:?}); \
                             reconnecting in {backoff:?}"
                        );
                        self.disconnect_warned = true;
                    }
                    self.state = WatchState::Reconnecting(Box::pin(Timer::new(backoff)));
                } else {
                    debug!(
                        "TimezoneOffsetWatcher unavailable ({err:?}); formatting persisted logs in UTC"
                    );
                    self.state = WatchState::Stopped;
                }
                false
            }
        }
    }

    /// Waits for either the first watcher response, an immediate disconnect (unrouted protocol),
    /// `stop`, or `timeout`. On timeout, the in-flight `WatchOffset` stays armed for later
    /// updates; on `stop`, returns immediately so buffered early-boot logs flush in UTC before
    /// shutdown.
    pub(super) async fn wait_for_initial(
        &mut self,
        timeout: Duration,
        mut stop: Pin<&mut impl FusedFuture<Output = ()>>,
    ) {
        let WatchState::Watching { in_flight, .. } = &mut self.state else {
            return;
        };
        if stop.is_terminated() {
            return;
        }
        let mut wait_fut = pin!((&mut *in_flight).map(Some).on_timeout(timeout, || None).fuse());
        let initial = select_biased! {
            _ = stop => {
                debug!("Archivist stopping during initial timezone wait; flushing logs in UTC");
                return;
            }
            result = wait_fut => result,
        };
        match initial {
            Some(result) => {
                let _ = self.handle_result(result);
            }
            None => {
                debug!(
                    "Timed out after {timeout:?} waiting for initial timezone offset; \
                     starting persistence in UTC"
                );
            }
        }
    }

    /// Resolves whenever `offset_secs` changes. Cancel-safe: dropping the returned future
    /// preserves any in-flight `WatchOffset` call or reconnect timer.
    pub(super) async fn wait_for_update(&mut self) {
        loop {
            match &mut self.state {
                WatchState::Watching { in_flight, .. } => {
                    let result = in_flight.await;
                    if self.handle_result(result) {
                        return;
                    }
                }
                WatchState::Reconnecting(timer) => {
                    timer.as_mut().await;
                    self.state = match (self.connect)() {
                        Some(proxy) => {
                            let in_flight = proxy.watch_offset();
                            WatchState::Watching { proxy, in_flight }
                        }
                        None => {
                            WatchState::Reconnecting(Box::pin(Timer::new(self.reconnect_backoff)))
                        }
                    };
                }
                WatchState::Stopped => pending::<()>().await,
            }
        }
    }
}

pub(super) fn connect_timezone_watcher() -> Option<ftime::TimezoneOffsetWatcherProxy> {
    match connect_to_protocol::<ftime::TimezoneOffsetWatcherMarker>() {
        Ok(proxy) => Some(proxy),
        Err(err) => {
            debug!("Failed to connect to TimezoneOffsetWatcher: {err:?}");
            None
        }
    }
}

#[cfg(test)]
pub(super) async fn next_watch_responder(
    stream: &mut ftime::TimezoneOffsetWatcherRequestStream,
) -> ftime::TimezoneOffsetWatcherWatchOffsetResponder {
    match stream.next().await.expect("watcher stream ended").expect("watcher FIDL error") {
        ftime::TimezoneOffsetWatcherRequest::WatchOffset { responder } => responder,
        other => panic!("unexpected watcher request: {other:?}"),
    }
}

#[cfg(test)]
pub(super) fn send_offset_secs(
    responder: ftime::TimezoneOffsetWatcherWatchOffsetResponder,
    offset_secs: i64,
) {
    responder
        .send(&ftime::TimezoneOffsetWatcherWatchOffsetResponse {
            utc_offset: Some(offset_secs * NANOS_PER_SECOND),
            ..Default::default()
        })
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::{create_proxy, create_proxy_and_stream};

    #[fuchsia::test]
    fn test_parse_utc_offset_secs() {
        let resp = |utc_offset| ftime::TimezoneOffsetWatcherWatchOffsetResponse {
            utc_offset,
            ..Default::default()
        };
        assert_eq!(parse_utc_offset_secs(resp(None)), None);
        assert_eq!(parse_utc_offset_secs(resp(Some(-8 * 3600 * NANOS_PER_SECOND))), Some(-28_800));
        assert_eq!(
            parse_utc_offset_secs(resp(Some(SECONDS_PER_DAY * NANOS_PER_SECOND))),
            Some(SECONDS_PER_DAY)
        );
        assert_eq!(
            parse_utc_offset_secs(resp(Some(-SECONDS_PER_DAY * NANOS_PER_SECOND))),
            Some(-SECONDS_PER_DAY)
        );
        assert_eq!(
            parse_utc_offset_secs(resp(Some((SECONDS_PER_DAY + 1) * NANOS_PER_SECOND))),
            None
        );
        assert_eq!(
            parse_utc_offset_secs(resp(Some(-(SECONDS_PER_DAY + 1) * NANOS_PER_SECOND))),
            None
        );
    }

    #[fuchsia::test]
    async fn test_timezone_watcher_unrouted_stops_immediately() {
        let (proxy, server_end) = create_proxy::<ftime::TimezoneOffsetWatcherMarker>();
        drop(server_end);
        let mut initial_proxy = Some(proxy);
        let mut watcher = TimezoneWatcher::new(|| initial_proxy.take(), Duration::from_secs(1));
        let mut never_stop = pin!(pending::<()>().fuse());
        watcher.wait_for_initial(Duration::from_secs(300), never_stop.as_mut()).await;
        assert_eq!(watcher.offset_secs(), 0);
        assert!(matches!(watcher.state, WatchState::Stopped));
    }

    #[fuchsia::test]
    async fn test_timezone_watcher_timeout_preserves_in_flight_request() {
        let (proxy, mut stream) = create_proxy_and_stream::<ftime::TimezoneOffsetWatcherMarker>();
        let mut initial_proxy = Some(proxy);
        let mut watcher = TimezoneWatcher::new(|| initial_proxy.take(), Duration::from_secs(1));
        let mut never_stop = pin!(pending::<()>().fuse());

        let responder = next_watch_responder(&mut stream).await;
        watcher.wait_for_initial(Duration::from_millis(10), never_stop.as_mut()).await;
        assert_eq!(watcher.offset_secs(), 0);

        // Answering the still-in-flight request updates `offset_secs` via `wait_for_update`.
        send_offset_secs(responder, -5 * 3600);
        watcher.wait_for_update().await;
        assert_eq!(watcher.offset_secs(), -5 * 3600);
    }
}
