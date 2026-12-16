// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use battery_client::{BatteryClient, BatteryInfo, BatteryLevel};
use fidl_fuchsia_bluetooth_avrcp as fidl_avrcp;
use fuchsia_inspect::{self as inspect, NumericProperty, Property};
use fuchsia_inspect_derive::{IValue, Inspect};
use futures::{Stream, StreamExt};
use log::{info, trace};
use std::fmt::Debug;
use std::sync::Arc;

use crate::media::media_sessions::MediaSessions;

/// Inspect state for the optional power integration (`BatteryClient`) listener.
#[derive(Debug, Default, Inspect)]
pub(crate) struct BatteryClientInspect {
    active: inspect::BoolProperty,
    last_status: IValue<Option<String>>,
    updates_received: inspect::UintProperty,
    errors: inspect::UintProperty,
    inspect_node: inspect::Node,
}

impl BatteryClientInspect {
    fn set_active(&self, active: bool) {
        self.active.set(active);
    }

    fn record_update(&mut self, status: fidl_avrcp::BatteryStatus) {
        self.last_status.iset(Some(format!("{status:?}")));
        let _ = self.updates_received.add(1);
    }

    fn record_error(&self) {
        let _ = self.errors.add(1);
    }
}

/// Returns an AVRCP-specific battery status from the provided BatteryClient `info`.
fn to_avrcp_battery_status(info: BatteryInfo) -> fidl_avrcp::BatteryStatus {
    // By default, if the local status is unavailable, we default to reporting it as external since
    // there is no equivalent AVRCP variant.
    match info {
        BatteryInfo::NotAvailable | BatteryInfo::External => fidl_avrcp::BatteryStatus::External,
        BatteryInfo::Battery(BatteryLevel::Normal(_)) => fidl_avrcp::BatteryStatus::Normal,
        BatteryInfo::Battery(BatteryLevel::Warning(_)) => fidl_avrcp::BatteryStatus::Warning,
        BatteryInfo::Battery(BatteryLevel::Critical(_)) => fidl_avrcp::BatteryStatus::Critical,
        BatteryInfo::Battery(BatteryLevel::FullCharge) => fidl_avrcp::BatteryStatus::FullCharge,
    }
}

async fn handle_battery_client_updates<S, E>(
    mut battery_client: S,
    media_sessions: Arc<MediaSessions>,
    inspect: &mut BatteryClientInspect,
) where
    S: Stream<Item = Result<BatteryInfo, E>> + Unpin,
    E: Debug,
{
    inspect.set_active(true);
    while let Some(update) = battery_client.next().await {
        match update.map(to_avrcp_battery_status) {
            Ok(status) => {
                inspect.record_update(status);
                media_sessions.update_battery_status(status);
            }
            Err(e) => {
                inspect.record_error();
                info!(e:?; "Ignoring battery update error");
            }
        }
    }
    inspect.set_active(false);
    trace!("BatteryClient stream terminated");
}

/// Connects to the power integration service and propagates battery updates to the provided
/// `media_sessions` shared state.
pub(crate) async fn process_battery_client_requests(
    media_sessions: Arc<MediaSessions>,
    inspect: &mut BatteryClientInspect,
) {
    let battery_client = match BatteryClient::create() {
        Err(e) => {
            info!(e:?; "Power integration unavailable");
            return;
        }
        Ok(batt) => batt,
    };

    handle_battery_client_updates(battery_client, media_sessions, inspect).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use diagnostics_assertions::assert_data_tree;
    use fuchsia_async as fasync;
    use fuchsia_inspect::Inspector;
    use fuchsia_inspect_derive::WithInspect;
    use futures::channel::mpsc;
    use futures::task::Poll;
    use std::pin::pin;

    #[fuchsia::test]
    fn inspect_battery_updates_errors_and_termination() {
        let mut exec = fasync::TestExecutor::new();
        let inspector = Inspector::default();
        let media_sessions = Arc::new(MediaSessions::create());
        let mut inspect = BatteryClientInspect::default()
            .with_inspect(inspector.root(), "battery_client")
            .expect("attach inspect");

        assert_data_tree!(@executor exec, inspector, root: {
            battery_client: {
                active: false,
                updates_received: 0u64,
                errors: 0u64,
            }
        });

        let (tx, rx) = mpsc::unbounded::<Result<BatteryInfo, &'static str>>();
        let mut task_fut = pin!(handle_battery_client_updates(rx, media_sessions, &mut inspect));
        assert_matches!(exec.run_until_stalled(&mut task_fut), Poll::Pending);

        assert_data_tree!(@executor exec, inspector, root: {
            battery_client: {
                active: true,
                updates_received: 0u64,
                errors: 0u64,
            }
        });

        tx.unbounded_send(Ok(BatteryInfo::Battery(BatteryLevel::Warning(15)))).unwrap();
        tx.unbounded_send(Err("transient error")).unwrap();
        assert_matches!(exec.run_until_stalled(&mut task_fut), Poll::Pending);

        assert_data_tree!(@executor exec, inspector, root: {
            battery_client: {
                active: true,
                last_status: "Warning",
                updates_received: 1u64,
                errors: 1u64,
            }
        });

        tx.unbounded_send(Ok(BatteryInfo::External)).unwrap();
        assert_matches!(exec.run_until_stalled(&mut task_fut), Poll::Pending);

        assert_data_tree!(@executor exec, inspector, root: {
            battery_client: {
                active: true,
                last_status: "External",
                updates_received: 2u64,
                errors: 1u64,
            }
        });

        drop(tx);
        assert_matches!(exec.run_until_stalled(&mut task_fut), Poll::Ready(()));

        assert_data_tree!(@executor exec, inspector, root: {
            battery_client: {
                active: false,
                last_status: "External",
                updates_received: 2u64,
                errors: 1u64,
            }
        });
    }
}
