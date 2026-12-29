// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use async_utils::hanging_get::server::{HangingGet, Publisher, Subscriber};
use fidl::endpoints::Responder;
use fidl_fuchsia_time as ftime;
use futures::TryStreamExt;
use log::warn;

/// Maximum accepted timezone offset magnitude (15 hours), matching Linux
/// `MAX_TZ_MINUTESWEST` validation in `sys_settimeofday`.
const MAX_TZ_OFFSET_NANOS: i64 = 15 * 3600 * 1_000_000_000;

type NotifyFn = fn(&i64, ftime::TimezoneOffsetWatcherWatchOffsetResponder) -> bool;

/// Hanging-get broker for `fuchsia.time.TimezoneOffsetWatcher` clients.
pub type TimezoneOffsetBroker =
    HangingGet<i64, ftime::TimezoneOffsetWatcherWatchOffsetResponder, NotifyFn>;

/// Publisher handle used to broadcast updated local UTC offsets.
pub type TimezoneOffsetPublisher =
    Publisher<i64, ftime::TimezoneOffsetWatcherWatchOffsetResponder, NotifyFn>;

/// Per-connection subscriber handle passed to [`serve_timezone_offset_watcher`].
pub type TimezoneOffsetSubscriber =
    Subscriber<i64, ftime::TimezoneOffsetWatcherWatchOffsetResponder, NotifyFn>;

fn notify_offset(
    offset: &i64,
    responder: ftime::TimezoneOffsetWatcherWatchOffsetResponder,
) -> bool {
    let response = ftime::TimezoneOffsetWatcherWatchOffsetResponse {
        utc_offset: Some(*offset),
        ..Default::default()
    };
    responder.send(&response).is_ok()
}

/// Creates a new broker whose initial timezone offset is unknown; subscribers
/// wait until the first valid offset is reported via [`report_timezone_offset`].
pub fn new_timezone_offset_broker() -> TimezoneOffsetBroker {
    HangingGet::new_unknown_state(notify_offset)
}

/// Updates the stored UTC offset and notifies watchers if it changed.
///
/// Out-of-range offsets (outside `[-15h, +15h]`) are ignored with a warning.
pub fn report_timezone_offset(publisher: &TimezoneOffsetPublisher, utc_offset_nanos: i64) {
    if !(-MAX_TZ_OFFSET_NANOS..=MAX_TZ_OFFSET_NANOS).contains(&utc_offset_nanos) {
        warn!(utc_offset_nanos; "ignoring out-of-range timezone offset");
        return;
    }
    publisher.update(|current| {
        if *current == Some(utc_offset_nanos) {
            return false;
        }
        *current = Some(utc_offset_nanos);
        true
    });
}

/// Serves a single `fuchsia.time.TimezoneOffsetWatcher` client connection.
pub async fn serve_timezone_offset_watcher(
    mut stream: ftime::TimezoneOffsetWatcherRequestStream,
    subscriber: TimezoneOffsetSubscriber,
) -> Result<(), Error> {
    while let Some(request) = stream.try_next().await? {
        match request {
            ftime::TimezoneOffsetWatcherRequest::WatchOffset { responder } => {
                if let Err(responder) = subscriber.register2(responder) {
                    warn!("closing TimezoneOffsetWatcher after concurrent WatchOffset");
                    responder.control_handle().shutdown_with_epitaph(zx::Status::BAD_STATE);
                    break;
                }
            }
            ftime::TimezoneOffsetWatcherRequest::_UnknownMethod { ordinal, .. } => {
                warn!(ordinal; "Unknown TimezoneOffsetWatcher request");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_async as fasync;
    use std::task::Poll;

    const HOUR_NANOS: i64 = 3600 * 1_000_000_000;

    fn connect_watcher(
        broker: &mut TimezoneOffsetBroker,
    ) -> (ftime::TimezoneOffsetWatcherProxy, fasync::Task<Result<(), Error>>) {
        let (proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<ftime::TimezoneOffsetWatcherMarker>();
        let subscriber = broker.new_subscriber();
        let task = fasync::Task::local(serve_timezone_offset_watcher(stream, subscriber));
        (proxy, task)
    }

    #[fuchsia::test]
    fn waits_for_initial_offset_and_deduplicates_updates() {
        let mut exec = fasync::TestExecutor::new();
        let mut broker = new_timezone_offset_broker();
        let publisher = broker.new_publisher();
        let (proxy, _server) = connect_watcher(&mut broker);

        let mut watch = proxy.watch_offset();
        assert!(exec.run_until_stalled(&mut watch).is_pending());

        report_timezone_offset(&publisher, -8 * HOUR_NANOS);
        match exec.run_until_stalled(&mut watch) {
            Poll::Ready(Ok(resp)) => assert_eq!(resp.utc_offset, Some(-8 * HOUR_NANOS)),
            other => panic!("expected -8h offset, got {other:?}"),
        }

        let mut next_watch = proxy.watch_offset();
        assert!(exec.run_until_stalled(&mut next_watch).is_pending());

        // Duplicate value must not wake the watcher.
        report_timezone_offset(&publisher, -8 * HOUR_NANOS);
        assert!(exec.run_until_stalled(&mut next_watch).is_pending());

        // DST transition wakes the watcher with the new offset.
        report_timezone_offset(&publisher, -7 * HOUR_NANOS);
        match exec.run_until_stalled(&mut next_watch) {
            Poll::Ready(Ok(resp)) => assert_eq!(resp.utc_offset, Some(-7 * HOUR_NANOS)),
            other => panic!("expected -7h offset, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn late_subscribers_receive_current_offset_and_broadcasts() {
        let mut exec = fasync::TestExecutor::new();
        let mut broker = new_timezone_offset_broker();
        let publisher = broker.new_publisher();

        let india_offset_nanos = 5 * HOUR_NANOS + HOUR_NANOS / 2;
        report_timezone_offset(&publisher, india_offset_nanos);

        let (first_proxy, _first_server) = connect_watcher(&mut broker);
        let (second_proxy, _second_server) = connect_watcher(&mut broker);

        let mut first_watch = first_proxy.watch_offset();
        let mut second_watch = second_proxy.watch_offset();
        assert_eq!(
            exec.run_until_stalled(&mut first_watch).map(|r| r.unwrap().utc_offset),
            Poll::Ready(Some(india_offset_nanos))
        );
        assert_eq!(
            exec.run_until_stalled(&mut second_watch).map(|r| r.unwrap().utc_offset),
            Poll::Ready(Some(india_offset_nanos))
        );

        let mut first_watch = first_proxy.watch_offset();
        let mut second_watch = second_proxy.watch_offset();
        assert!(exec.run_until_stalled(&mut first_watch).is_pending());
        assert!(exec.run_until_stalled(&mut second_watch).is_pending());

        report_timezone_offset(&publisher, 0);
        assert_eq!(
            exec.run_until_stalled(&mut first_watch).map(|r| r.unwrap().utc_offset),
            Poll::Ready(Some(0))
        );
        assert_eq!(
            exec.run_until_stalled(&mut second_watch).map(|r| r.unwrap().utc_offset),
            Poll::Ready(Some(0))
        );
    }

    #[fuchsia::test]
    fn ignores_out_of_range_offsets() {
        let mut exec = fasync::TestExecutor::new();
        let mut broker = new_timezone_offset_broker();
        let publisher = broker.new_publisher();
        let (proxy, _server) = connect_watcher(&mut broker);

        let mut watch = proxy.watch_offset();
        assert!(exec.run_until_stalled(&mut watch).is_pending());

        report_timezone_offset(&publisher, MAX_TZ_OFFSET_NANOS + 1);
        report_timezone_offset(&publisher, -MAX_TZ_OFFSET_NANOS - 1);
        assert!(exec.run_until_stalled(&mut watch).is_pending());

        report_timezone_offset(&publisher, MAX_TZ_OFFSET_NANOS);
        assert_eq!(
            exec.run_until_stalled(&mut watch).map(|r| r.unwrap().utc_offset),
            Poll::Ready(Some(MAX_TZ_OFFSET_NANOS))
        );
    }

    #[fuchsia::test]
    fn concurrent_watch_closes_with_bad_state() {
        let mut exec = fasync::TestExecutor::new();
        let mut broker = new_timezone_offset_broker();
        let (proxy, mut server) = connect_watcher(&mut broker);

        let mut first_watch = proxy.watch_offset();
        assert!(exec.run_until_stalled(&mut first_watch).is_pending());

        let mut second_watch = proxy.watch_offset();
        assert!(matches!(exec.run_until_stalled(&mut server), Poll::Ready(Ok(()))));
        assert!(matches!(
            exec.run_until_stalled(&mut first_watch),
            Poll::Ready(Err(fidl::Error::ClientChannelClosed { epitaph, .. }))
                if epitaph == zx::Status::BAD_STATE
        ));
        assert!(matches!(
            exec.run_until_stalled(&mut second_watch),
            Poll::Ready(Err(fidl::Error::ClientChannelClosed { epitaph, .. }))
                if epitaph == zx::Status::BAD_STATE
        ));
    }
}
