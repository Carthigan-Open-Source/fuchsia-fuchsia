// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Closed-loop thermal charge current limiter backed by `fuchsia.thermal.ClientStateConnector`.
//!
//! When `thermal_charge_limits` is configured in `BatteryManagerConfig`, watches the configured
//! `fuchsia.thermal/ClientType` (default `"charger"`) from `power-manager`'s `ThermalStateHandler`
//! and votes on `ChargeLimitArbiter` under voter name [`THERMAL_LIMITER_VOTER`].
//!
//! Votes participate in the same per-field [`ChargeLimitArbiter`] elections as `#governors`
//! components (e.g. `msc`), capping `charge_current_limit_ua` at moderate thermal states and
//! switching to `OperatingMode::Passthrough` at severe thermal states even if guest containers
//! are suspended or unavailable. Because `thermal_limiter` runs in-process rather than as a
//! dynamic `#governors` child component, its state and per-field votes are surfaced via Inspect
//! (`thermal_limiter` and `charge_limit_arbiter/elections/<field>`) rather than
//! `GovernorDebug.GetState`'s `governors` list, though `ChargeControlState.effective` reflects
//! its votes and `GovernorDebug` overrides win over it.

use crate::arbiter::ChargeLimitArbiter;
use crate::config::{ThermalChargeLimitsConfig, ThermalStateChargeLimit};
use crate::{Backoff, DRIVER_WATCH_RETRY_DELAY};
use anyhow::{Context as _, Result};
use fidl_fuchsia_hardware_power_charger as fcharger;
use fidl_fuchsia_thermal as fthermal;
use fuchsia_async as fasync;
use fuchsia_component::client as fclient;
use fuchsia_inspect::{self as inspect, NumericProperty as _, Property as _};
use futures::FutureExt as _;
use governor::{clear_vote_fields, diff_controls, merge_vote};
use log::{info, warn};
use std::sync::Arc;

pub(crate) const THERMAL_LIMITER_VOTER: &str = "thermal_limiter";
const INSPECT_NODE_NAME: &str = "thermal_limiter";

/// Computes the desired [`fcharger::ControlOptions`] vote for `thermal_state`.
///
/// Selects the highest configured entry with `entry.state <= thermal_state`, or returns
/// `ControlOptions::default()` (no active thermal constraint) when `thermal_state` sits below
/// every configured state (including state `0`).
pub(crate) fn vote_for_thermal_state(
    thermal_state: u64,
    states: &[ThermalStateChargeLimit],
) -> fcharger::ControlOptions {
    let Some(entry) = states.iter().rfind(|s| s.state <= thermal_state) else {
        return fcharger::ControlOptions::default();
    };
    if entry.passthrough {
        fcharger::ControlOptions {
            operating_mode: Some(fcharger::OperatingMode::Passthrough),
            ..Default::default()
        }
    } else {
        fcharger::ControlOptions {
            charge_current_limit_ua: entry.charge_current_limit_ua,
            ..Default::default()
        }
    }
}

/// Applies `desired` relative to `last_accepted` over `controller`, sending `SetControl` before
/// `ClearControl` so constraints tighten before any previous field relaxes.
///
/// Returns `Ok(true)` once `last_accepted == desired`, or `Ok(false)` if the charger driver
/// rejected `SetControl` or `ClearControl` so the caller can schedule a retry.
async fn sync_vote(
    controller: &fcharger::ControllerProxy,
    last_accepted: &mut fcharger::ControlOptions,
    desired: &fcharger::ControlOptions,
) -> Result<bool> {
    let (to_set, to_clear) = diff_controls(last_accepted, desired);

    if to_set != fcharger::ControlOptions::default() {
        match controller.set_control(&to_set).await.context("Controller.SetControl")? {
            Ok(()) => merge_vote(last_accepted, &to_set),
            Err(err) => {
                warn!("Thermal limiter SetControl ({to_set:?}) rejected by charger: {err:?}");
                return Ok(false);
            }
        }
    }

    if to_clear != fcharger::ControlOptions::default() {
        match controller.clear_control(&to_clear).await.context("Controller.ClearControl")? {
            Ok(()) => clear_vote_fields(last_accepted, &to_clear),
            Err(err) => {
                warn!("Thermal limiter ClearControl ({to_clear:?}) rejected by charger: {err:?}");
                return Ok(false);
            }
        }
    }

    Ok(*last_accepted == *desired)
}

/// Runs a single `ClientStateWatcher` session against `connector`, voting into `arbiter`.
pub(crate) async fn run_session(
    connector: &fthermal::ClientStateConnectorProxy,
    config: &ThermalChargeLimitsConfig,
    arbiter: &Arc<ChargeLimitArbiter>,
    inspect_thermal_state: &inspect::UintProperty,
    inspect_status: &inspect::StringProperty,
) -> Result<()> {
    let (watcher, watcher_server) =
        fidl::endpoints::create_proxy::<fthermal::ClientStateWatcherMarker>();
    connector
        .connect(&config.client_type, watcher_server)
        .context("ClientStateConnector.Connect")?;

    let (controller, controller_stream) =
        fidl::endpoints::create_proxy_and_stream::<fcharger::ControllerMarker>();
    let arbiter_for_session = arbiter.clone();
    let arbiter_fut = async move {
        let _ = arbiter_for_session
            .serve_controller(THERMAL_LIMITER_VOTER.to_string(), controller_stream)
            .await;
    };

    let watch_fut = async move {
        inspect_status.set("watching");
        let mut last_accepted = fcharger::ControlOptions::default();
        let mut desired = fcharger::ControlOptions::default();
        let mut retry_backoff: Option<Backoff> = None;
        let mut pending_watch = watcher.watch().fuse();
        loop {
            let observed_state = {
                let retry_fut = async {
                    match retry_backoff.as_mut() {
                        Some(backoff) => backoff.wait().await,
                        None => std::future::pending::<()>().await,
                    }
                }
                .fuse();
                futures::pin_mut!(retry_fut);
                futures::select! {
                    res = pending_watch => Some(res.context("ClientStateWatcher.Watch")?),
                    () = retry_fut => None,
                }
            };

            if let Some(state) = observed_state {
                inspect_thermal_state.set(state);
                desired = vote_for_thermal_state(state, &config.states);
                info!(
                    "Thermal limiter ('{}') observed state {state} -> vote {desired:?}",
                    config.client_type
                );
            }

            if sync_vote(&controller, &mut last_accepted, &desired).await? {
                retry_backoff = None;
            } else {
                retry_backoff.get_or_insert_with(|| Backoff::new(DRIVER_WATCH_RETRY_DELAY));
            }

            if observed_state.is_some() {
                pending_watch = watcher.watch().fuse();
            }
        }
    };

    // Keep `serve_controller` polled alongside `watch_fut`; once `watch_fut` exits, `controller`
    // drops and `arbiter_fut` runs `withdraw` before completing.
    let (watch_res, ()) = futures::future::join(watch_fut, arbiter_fut).await;
    watch_res
}

/// Spawns the background thermal charge limiter task if `config` is `Some`.
pub(crate) fn spawn(
    config: Option<ThermalChargeLimitsConfig>,
    arbiter: Arc<ChargeLimitArbiter>,
    root: &inspect::Node,
) -> Option<fasync::Task<()>> {
    let config = config?;
    let node = root.create_child(INSPECT_NODE_NAME);
    node.record_string("client_type", &config.client_type);
    let inspect_status = node.create_string("status", "connecting");
    let inspect_thermal_state = node.create_uint("thermal_state", 0);
    let inspect_restarts = node.create_uint("restarts", 0);

    Some(fasync::Task::local(async move {
        let _node = node;
        let mut backoff = Backoff::new(DRIVER_WATCH_RETRY_DELAY);
        loop {
            inspect_status.set("connecting");
            match fclient::connect_to_protocol::<fthermal::ClientStateConnectorMarker>() {
                Ok(connector) => {
                    if let Err(e) = run_session(
                        &connector,
                        &config,
                        &arbiter,
                        &inspect_thermal_state,
                        &inspect_status,
                    )
                    .await
                    {
                        warn!("Thermal limiter ('{}') session ended: {e:#}", config.client_type);
                    }
                }
                Err(e) => {
                    warn!("Failed to connect to fuchsia.thermal.ClientStateConnector: {e:#}");
                }
            }
            inspect_status.set("disconnected");
            inspect_restarts.add(1);
            backoff.wait().await;
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use futures::channel::mpsc;
    use std::collections::VecDeque;
    use std::pin::pin;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_config() -> ThermalChargeLimitsConfig {
        ThermalChargeLimitsConfig {
            client_type: "charger".to_string(),
            states: vec![
                ThermalStateChargeLimit {
                    state: 1,
                    charge_current_limit_ua: Some(2_500_000),
                    passthrough: false,
                },
                ThermalStateChargeLimit {
                    state: 2,
                    charge_current_limit_ua: Some(1_500_000),
                    passthrough: false,
                },
                ThermalStateChargeLimit {
                    state: 3,
                    charge_current_limit_ua: Some(500_000),
                    passthrough: false,
                },
                ThermalStateChargeLimit {
                    state: 4,
                    charge_current_limit_ua: None,
                    passthrough: true,
                },
            ],
        }
    }

    #[fuchsia::test]
    fn test_vote_for_thermal_state_mapping() {
        let cfg = sample_config();
        assert_eq!(vote_for_thermal_state(0, &cfg.states), fcharger::ControlOptions::default());
        assert_eq!(
            vote_for_thermal_state(1, &cfg.states),
            fcharger::ControlOptions {
                charge_current_limit_ua: Some(2_500_000),
                ..Default::default()
            }
        );
        assert_eq!(
            vote_for_thermal_state(3, &cfg.states),
            fcharger::ControlOptions {
                charge_current_limit_ua: Some(500_000),
                ..Default::default()
            }
        );
        assert_eq!(
            vote_for_thermal_state(4, &cfg.states),
            fcharger::ControlOptions {
                operating_mode: Some(fcharger::OperatingMode::Passthrough),
                ..Default::default()
            }
        );
        // States above the highest configured entry clamp to the highest configured state.
        assert_eq!(
            vote_for_thermal_state(7, &cfg.states),
            fcharger::ControlOptions {
                operating_mode: Some(fcharger::OperatingMode::Passthrough),
                ..Default::default()
            }
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_session_arbitrates_with_msc_and_withdraws_on_disconnect() {
        let inspector = inspect::Inspector::default();
        let arbiter = Arc::new(ChargeLimitArbiter::new());

        // Fake hardware charger recording SetControl / ClearControl calls.
        let driver_calls: Arc<StdMutex<Vec<(bool, fcharger::ControlOptions)>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let calls_clone = driver_calls.clone();
        let (driver_proxy, mut driver_stream) =
            fidl::endpoints::create_proxy_and_stream::<fcharger::ControllerMarker>();
        let _driver_task = fasync::Task::local(async move {
            while let Some(Ok(req)) = driver_stream.next().await {
                match req {
                    fcharger::ControllerRequest::SetControl { options, responder } => {
                        calls_clone.lock().unwrap().push((true, options));
                        let _ = responder.send(Ok(()));
                    }
                    fcharger::ControllerRequest::ClearControl { options, responder } => {
                        calls_clone.lock().unwrap().push((false, options));
                        let _ = responder.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });
        arbiter.set_driver_controller(Some(driver_proxy)).await;

        // Simulate MSC governor voting 5.65 A @ 4.4 V in Charging mode.
        let (msc_proxy, msc_stream) =
            fidl::endpoints::create_proxy_and_stream::<fcharger::ControllerMarker>();
        let arbiter_msc = arbiter.clone();
        let _msc_task = fasync::Task::local(async move {
            let _ = arbiter_msc.serve_controller("msc".to_string(), msc_stream).await;
        });
        assert_eq!(
            msc_proxy
                .set_control(&fcharger::ControlOptions {
                    operating_mode: Some(fcharger::OperatingMode::Charging),
                    charge_current_limit_ua: Some(5_648_400),
                    float_voltage_uv: Some(4_400_000),
                    ..Default::default()
                })
                .await
                .unwrap(),
            Ok(())
        );

        // Fake ClientStateConnector feeding scripted thermal states.
        let (state_tx, mut state_rx) = mpsc::unbounded::<u64>();
        let (connector_proxy, mut connector_stream) =
            fidl::endpoints::create_proxy_and_stream::<fthermal::ClientStateConnectorMarker>();
        let _connector_task = fasync::Task::local(async move {
            let Some(Ok(fthermal::ClientStateConnectorRequest::Connect {
                client_type,
                watcher,
                ..
            })) = connector_stream.next().await
            else {
                return;
            };
            assert_eq!(client_type, "charger");
            let mut watcher_stream = watcher.into_stream();
            while let Some(Ok(fthermal::ClientStateWatcherRequest::Watch { responder })) =
                watcher_stream.next().await
            {
                let Some(next_state) = state_rx.next().await else {
                    break;
                };
                let _ = responder.send(next_state);
            }
        });

        let cfg = sample_config();
        let prop_state = inspector.root().create_uint("thermal_state", 0);
        let prop_status = inspector.root().create_string("status", "init");
        let mut session_fut =
            pin!(run_session(&connector_proxy, &cfg, &arbiter, &prop_state, &prop_status));

        // Initial state 0 -> MSC remains unthrottled at 5.6484 A.
        state_tx.unbounded_send(0).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(arbiter.arbitration().await.effective.charge_current_limit_ua, Some(5_648_400));

        // State 2 -> effective FCC capped to 1.5 A while keeping MSC's 4.4 V float voltage.
        state_tx.unbounded_send(2).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        let snap = arbiter.arbitration().await;
        assert_eq!(snap.effective.charge_current_limit_ua, Some(1_500_000));
        assert_eq!(snap.effective.float_voltage_uv, Some(4_400_000));
        assert_eq!(snap.effective.operating_mode, Some(fcharger::OperatingMode::Charging));

        // State 4 -> Passthrough wins over MSC's Charging!
        state_tx.unbounded_send(4).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(
            arbiter.arbitration().await.effective.operating_mode,
            Some(fcharger::OperatingMode::Passthrough)
        );

        // Step down to State 3 -> 0.5 A FCC cap applied BEFORE Passthrough clears back to Charging.
        driver_calls.lock().unwrap().clear();
        state_tx.unbounded_send(3).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        let snap = arbiter.arbitration().await;
        assert_eq!(snap.effective.operating_mode, Some(fcharger::OperatingMode::Charging));
        assert_eq!(snap.effective.charge_current_limit_ua, Some(500_000));
        assert_eq!(
            *driver_calls.lock().unwrap(),
            vec![
                (
                    true,
                    fcharger::ControlOptions {
                        charge_current_limit_ua: Some(500_000),
                        ..Default::default()
                    },
                ),
                (
                    true,
                    fcharger::ControlOptions {
                        operating_mode: Some(fcharger::OperatingMode::Charging),
                        ..Default::default()
                    },
                ),
            ]
        );

        // Closing the thermal watcher channel withdraws thermal votes and restores MSC's 5.65 A.
        drop(state_tx);
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_ready());
        assert_eq!(arbiter.arbitration().await.effective.charge_current_limit_ua, Some(5_648_400));
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_session_retries_transient_driver_rejections() {
        let inspector = inspect::Inspector::default();
        let arbiter = Arc::new(ChargeLimitArbiter::new());

        // Fake hardware charger with scripted SetControl/ClearControl outcomes.
        let driver_calls: Arc<StdMutex<Vec<(bool, fcharger::ControlOptions)>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let scripted_results: Arc<StdMutex<VecDeque<Result<(), fcharger::Error>>>> =
            Arc::new(StdMutex::new(VecDeque::new()));
        let calls_clone = driver_calls.clone();
        let results_clone = scripted_results.clone();
        let (driver_proxy, mut driver_stream) =
            fidl::endpoints::create_proxy_and_stream::<fcharger::ControllerMarker>();
        let _driver_task = fasync::Task::local(async move {
            while let Some(Ok(req)) = driver_stream.next().await {
                let res = results_clone.lock().unwrap().pop_front().unwrap_or(Ok(()));
                match req {
                    fcharger::ControllerRequest::SetControl { options, responder } => {
                        calls_clone.lock().unwrap().push((true, options));
                        let _ = responder.send(res);
                    }
                    fcharger::ControllerRequest::ClearControl { options, responder } => {
                        calls_clone.lock().unwrap().push((false, options));
                        let _ = responder.send(res);
                    }
                    _ => {}
                }
            }
        });
        arbiter.set_driver_controller(Some(driver_proxy)).await;

        // MSC governor voting Charging @ 5.6484 A / 4.4 V.
        let (msc_proxy, msc_stream) =
            fidl::endpoints::create_proxy_and_stream::<fcharger::ControllerMarker>();
        let arbiter_msc = arbiter.clone();
        let _msc_task = fasync::Task::local(async move {
            let _ = arbiter_msc.serve_controller("msc".to_string(), msc_stream).await;
        });
        assert_eq!(
            msc_proxy
                .set_control(&fcharger::ControlOptions {
                    operating_mode: Some(fcharger::OperatingMode::Charging),
                    charge_current_limit_ua: Some(5_648_400),
                    float_voltage_uv: Some(4_400_000),
                    ..Default::default()
                })
                .await
                .unwrap(),
            Ok(())
        );

        let watch_count = Arc::new(AtomicUsize::new(0));
        let watch_count_clone = watch_count.clone();
        let (state_tx, mut state_rx) = mpsc::unbounded::<u64>();
        let (connector_proxy, mut connector_stream) =
            fidl::endpoints::create_proxy_and_stream::<fthermal::ClientStateConnectorMarker>();
        let _connector_task = fasync::Task::local(async move {
            let Some(Ok(fthermal::ClientStateConnectorRequest::Connect { watcher, .. })) =
                connector_stream.next().await
            else {
                return;
            };
            let mut watcher_stream = watcher.into_stream();
            while let Some(Ok(fthermal::ClientStateWatcherRequest::Watch { responder })) =
                watcher_stream.next().await
            {
                watch_count_clone.fetch_add(1, Ordering::SeqCst);
                let Some(next_state) = state_rx.next().await else {
                    break;
                };
                let _ = responder.send(next_state);
            }
        });

        let cfg = sample_config();
        let prop_state = inspector.root().create_uint("thermal_state", 0);
        let prop_status = inspector.root().create_string("status", "init");
        let mut session_fut =
            pin!(run_session(&connector_proxy, &cfg, &arbiter, &prop_state, &prop_status));

        // Initial state 0.
        state_tx.unbounded_send(0).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(watch_count.load(Ordering::SeqCst), 2);

        // 1. Tightening transition to state 4 (Passthrough) rejected twice (Internal, Io), then
        //    accepted on the 3rd attempt after 1 s and 2 s backoff delays.
        scripted_results
            .lock()
            .unwrap()
            .extend([Err(fcharger::Error::Internal), Err(fcharger::Error::Io)]);
        state_tx.unbounded_send(4).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(
            arbiter.arbitration().await.effective.operating_mode,
            Some(fcharger::OperatingMode::Charging)
        );
        assert_eq!(watch_count.load(Ordering::SeqCst), 3);

        // Not retried before 1 s.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_millis(999),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(scripted_results.lock().unwrap().len(), 1);

        // Retried at 1 s -> 2nd rejection (Io); backoff doubles to 2 s.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_millis(1),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert!(scripted_results.lock().unwrap().is_empty());
        assert_eq!(
            arbiter.arbitration().await.effective.operating_mode,
            Some(fcharger::OperatingMode::Charging)
        );
        // Existing hanging-get Watch was preserved (no duplicate Watch sent).
        assert_eq!(watch_count.load(Ordering::SeqCst), 3);

        // Not retried before 2 s.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_millis(1999),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(
            arbiter.arbitration().await.effective.operating_mode,
            Some(fcharger::OperatingMode::Charging)
        );

        // Retried at +2 s -> accepted!
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_millis(1),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(
            arbiter.arbitration().await.effective.operating_mode,
            Some(fcharger::OperatingMode::Passthrough)
        );
        assert_eq!(watch_count.load(Ordering::SeqCst), 3);

        // 2. Step down to state 3 (0.5 A): SetControl(0.5 A) succeeds, ClearControl(Passthrough)
        //    is transiently rejected once, then retried after reset 1 s backoff without re-sending
        //    the already-accepted 0.5 A vote.
        driver_calls.lock().unwrap().clear();
        scripted_results.lock().unwrap().extend([Ok(()), Err(fcharger::Error::Io)]);
        state_tx.unbounded_send(3).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        let snap = arbiter.arbitration().await;
        assert_eq!(snap.effective.charge_current_limit_ua, Some(500_000));
        assert_eq!(snap.effective.operating_mode, Some(fcharger::OperatingMode::Passthrough));

        driver_calls.lock().unwrap().clear();
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_millis(999),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert!(driver_calls.lock().unwrap().is_empty());

        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_millis(1),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        let snap = arbiter.arbitration().await;
        assert_eq!(snap.effective.charge_current_limit_ua, Some(500_000));
        assert_eq!(snap.effective.operating_mode, Some(fcharger::OperatingMode::Charging));
        assert_eq!(
            *driver_calls.lock().unwrap(),
            vec![(
                true,
                fcharger::ControlOptions {
                    operating_mode: Some(fcharger::OperatingMode::Charging),
                    ..Default::default()
                },
            )]
        );
        assert_eq!(watch_count.load(Ordering::SeqCst), 4);

        // 3. A newer thermal state immediately supersedes a pending retry before the timer fires.
        scripted_results.lock().unwrap().push_back(Err(fcharger::Error::Io));
        state_tx.unbounded_send(4).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert_eq!(
            arbiter.arbitration().await.effective.operating_mode,
            Some(fcharger::OperatingMode::Charging)
        );

        driver_calls.lock().unwrap().clear();
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_millis(500),
        )
        .await;
        state_tx.unbounded_send(2).unwrap();
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        let snap = arbiter.arbitration().await;
        assert_eq!(snap.effective.charge_current_limit_ua, Some(1_500_000));
        assert_eq!(snap.effective.operating_mode, Some(fcharger::OperatingMode::Charging));

        // Advancing past the old 1 s retry deadline produces no stale retry.
        driver_calls.lock().unwrap().clear();
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_seconds(2),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_pending());
        assert!(driver_calls.lock().unwrap().is_empty());
        assert_eq!(watch_count.load(Ordering::SeqCst), 6);

        // Closing the watcher still tears down cleanly.
        drop(state_tx);
        assert!(fasync::TestExecutor::poll_until_stalled(&mut session_fut).await.is_ready());
        assert_eq!(arbiter.arbitration().await.effective.charge_current_limit_ua, Some(5_648_400));
    }
}
