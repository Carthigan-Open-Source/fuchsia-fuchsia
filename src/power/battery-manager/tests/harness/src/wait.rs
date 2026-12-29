// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Helpers that wait for battery-manager's `BatteryInfo` updates, Inspect data and wake lease
//! events.

use crate::fake_sag::LeaseEvent;
use anyhow::{Result, anyhow};
use diagnostics_assertions::TreeAssertion;
use diagnostics_reader::ArchiveReader;
use fidl_fuchsia_power_battery as fpower;
use fuchsia_async as fasync;
use futures::future::Either;
use futures::{Stream, StreamExt as _};

const INSPECT_POLL_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(100);
/// How long [`expect_no_lease_event`] waits for a wake lease event that should not come.
const NO_LEASE_EVENT_WAIT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(500);
/// Polls between logs of the latest Inspect mismatch, so that a hung test shows why.
const INSPECT_POLLS_PER_LOG: usize = 50;

/// Waits for the first valid (non-`NotAvailable`) `BatteryInfo` update on `watcher_stream`.
pub async fn wait_for_battery_info(
    mut watcher_stream: fpower::BatteryInfoWatcherRequestStream,
) -> Result<(fpower::BatteryInfo, fpower::BatteryInfoWatcherRequestStream)> {
    let (info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.level_percent.is_some() && info.status != Some(fpower::BatteryStatus::NotAvailable)
    })
    .await?;
    Ok((info, watcher_stream))
}

/// Waits on `watcher_stream` until `predicate` matches an incoming `BatteryInfo` update, and
/// returns it with its wake lease.
pub async fn wait_for_matching_battery_info(
    watcher_stream: &mut fpower::BatteryInfoWatcherRequestStream,
    mut predicate: impl FnMut(&fpower::BatteryInfo) -> bool,
) -> Result<(fpower::BatteryInfo, Option<zx::EventPair>)> {
    while let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
        info,
        wake_lease,
        responder,
    })) = watcher_stream.next().await
    {
        responder.send()?;
        if predicate(&info) {
            return Ok((info, wake_lease));
        }
    }
    Err(anyhow!("Watcher stream ended before predicate matched"))
}

/// Polls the Inspect hierarchy of the component at `moniker` until it matches `assertion`.
///
/// There is no timeout: if it never matches, the test hangs until the test runner times it out,
/// with the latest mismatch in the logs.
pub async fn wait_for_inspect_match(moniker: &str, assertion: &TreeAssertion) -> Result<()> {
    let mut reader = ArchiveReader::inspect();
    reader.select_all_for_component(moniker.to_string()).with_minimum_schema_count(1);
    let mut polls = 0;
    loop {
        let payload = reader.snapshot().await?.into_iter().next().and_then(|data| data.payload);
        let mismatch = match payload {
            Some(payload) => match assertion.run(&payload) {
                Ok(()) => return Ok(()),
                Err(e) => format!("{e:?}; last observed: {payload:#?}"),
            },
            None => "no Inspect data".to_string(),
        };
        polls += 1;
        if polls % INSPECT_POLLS_PER_LOG == 0 {
            log::info!("Inspect for {moniker} does not match yet: {mismatch}");
        }
        // Inspect has no change notification, so poll.
        let next_poll = fasync::MonotonicInstant::after(INSPECT_POLL_INTERVAL);
        fasync::Timer::new(next_poll).await; // allow-test-timer
    }
}

/// Asserts that `lease_events` yields no wake lease event for `NO_LEASE_EVENT_WAIT` of real
/// time, and panics with the event if it yields one.
///
/// Use it where battery-manager must not act on something, such as on a timer that is paused: an
/// action that is not taken leaves nothing to wait for, so the test has to give battery-manager
/// time to take it. The assertion cannot fail while no wake lease is taken or dropped. It misses
/// an event that comes later than the wait.
///
/// Also panics if `lease_events` has ended. The fake System Activity Governor that reports the
/// events is then gone, so a wait without events would show nothing.
pub async fn expect_no_lease_event(lease_events: &mut (impl Stream<Item = LeaseEvent> + Unpin)) {
    let deadline = fasync::MonotonicInstant::after(NO_LEASE_EVENT_WAIT);
    let wait = std::pin::pin!(fasync::Timer::new(deadline)); // allow-test-timer
    match futures::future::select(lease_events.next(), wait).await {
        Either::Left((Some(event), _)) => panic!("Unexpected wake lease event: {event:?}"),
        Either::Left((None, _)) => panic!("Wake lease event stream ended unexpectedly"),
        Either::Right(_) => {}
    }
}
