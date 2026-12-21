// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod fake_governor_votes;
mod fake_telemetry_governor_votes;

use anyhow::Result;
use battery_manager_test_harness::{
    DEFAULT_CHARGER_MAX_CURRENT_UA, DEFAULT_CHARGER_MAX_VOLTAGE_UV, FakeCharger, FidlRouteMode,
    LeaseEvent, battery_manager_moniker, expect_no_lease_event, setup_realm,
    setup_realm_with_charger, setup_realm_with_charger_and_wake_alarms, setup_realm_with_config,
    setup_realm_with_wake_alarms, wait_for_battery_info, wait_for_inspect_match,
    wait_for_matching_battery_info,
};
use diagnostics_assertions::{AnyProperty, tree_assertion};
use fake_governor_votes::{FAKE_GOVERNOR_CHARGE_CURRENT_LIMIT_UA, FAKE_GOVERNOR_OPERATING_MODE};
use fake_telemetry_governor_votes::{
    MAX_INTERVAL_MILLIS, SAMPLED_RESPONSES, charge_current_limit_ua_for_level,
    charge_term_current_ua_for_phase, input_current_limit_ua_for_responses,
};
use fidl::endpoints::Proxy as _;
use fidl_fuchsia_hardware_power_battery as fbattery;
use fidl_fuchsia_hardware_power_charger as fcharger;
use fidl_fuchsia_power_battery as fpower;
use fidl_fuchsia_power_battery_test as spower;
use fidl_fuchsia_testing as ftesting;
use fidl_test_hardwarepowercontrol as ftest_battery;
use fuchsia_component_test::RealmInstance;
use futures::channel::mpsc;
use futures::{Stream, StreamExt as _};
use test_case::test_case;
use test_util::assert_gt;

const REFRESHED_CHARGING_CURRENT_UA: i32 = 1_500_000;
const REFRESHED_DISCHARGING_CURRENT_UA: i32 = -400_000;
const STARTUP_WITH_CHARGER_LEASE_EVENT_COUNT: usize = 4;
/// Fake-clock advance exceeding the default rate-limiter step window (1% requires 7.5s at 2%/15s).
const RATE_LIMIT_STEP_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);

/// Config bundled in the test package, used by battery-manager when `/config` is not routed.
const PKG_TEST_CONFIG_PATH: &str = "/pkg/config/test_config.json";
const CONFIG_KEY_GOVERNOR_URLS: &str = "governor_urls";

const FAKE_GOVERNOR_URL: &str = "#meta/fake_governor.cm";
/// Child (and arbiter voter) name battery-manager derives from `FAKE_GOVERNOR_URL`.
const FAKE_GOVERNOR_NAME: &str = "fake_governor";
const FAKE_TELEMETRY_GOVERNOR_URL: &str = "#meta/fake_telemetry_governor.cm";
/// Child (and arbiter voter) name battery-manager derives from `FAKE_TELEMETRY_GOVERNOR_URL`.
const FAKE_TELEMETRY_GOVERNOR_NAME: &str = "fake_telemetry_governor";
/// Battery level the fake battery reports after the governor received the default status.
const TELEMETRY_UPDATED_LEVEL_PERCENT: f32 = 42.0;
/// Per-governor override of the fake governor's charge current limit, above its vote so that
/// only the override explains the result.
const GOVERNOR_OVERRIDE_CHARGE_CURRENT_LIMIT_UA: u32 = 2 * FAKE_GOVERNOR_CHARGE_CURRENT_LIMIT_UA;
/// Aggregate override of the charge current limit, distinct from the per-governor override.
const DEBUG_OVERRIDE_CHARGE_CURRENT_LIMIT_UA: u32 = 3 * FAKE_GOVERNOR_CHARGE_CURRENT_LIMIT_UA;

fn assert_default_battery_info(info: &fpower::BatteryInfo) {
    assert_eq!(info.level_percent, Some(ftest_battery::DEFAULT_ROUNDED_LEVEL_PERCENT as f32));
    assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Charging));
    assert_eq!(info.charge_source, Some(fpower::ChargeSource::AcAdapter));
    assert_eq!(info.present_voltage_mv, Some(ftest_battery::DEFAULT_PRESENT_VOLTAGE_MV));
    assert_eq!(info.remaining_charge_uah, Some(ftest_battery::DEFAULT_REMAINING_CHARGE_UAH));
    assert!(info.timestamp.is_some());
}

async fn update_and_check(
    control: &ftest_battery::ControlProxy,
    fake_clock_control: &ftesting::FakeClockControlProxy,
    watcher_stream: &mut fpower::BatteryInfoWatcherRequestStream,
    advance_time: zx::MonotonicDuration,
    raw_level: f32,
    expected_scaled: f32,
) -> Result<()> {
    fake_clock_control
        .advance(&ftesting::Increment::Determined(advance_time.into_nanos()))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;

    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(raw_level),
            current_ua: Some(250_000),
            ..Default::default()
        })
        .await?;

    let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
        info, responder, ..
    })) = watcher_stream.next().await
    else {
        return Err(anyhow::anyhow!("Watcher stream ended prematurely"));
    };
    responder.send()?;
    let level = info.level_percent.expect("level_percent missing");
    assert!(
        (level - expected_scaled).abs() < f32::EPSILON,
        "expected level_percent {expected_scaled}, got {level}"
    );
    Ok(())
}

/// Verifies that `Watch` and `GetBatteryInfo` report the fake battery's default info for each
/// FIDL route mode.
#[test_case(FidlRouteMode::NewOnly; "new_only")]
#[test_case(FidlRouteMode::OldOnly; "old_only")]
#[test_case(FidlRouteMode::Both; "both")]
#[fuchsia::test]
async fn test_get_battery_info(mode: FidlRouteMode) -> Result<()> {
    let (realm, _lease_events) = setup_realm(mode, false).await?;
    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (info, _stream) = wait_for_battery_info(watcher_stream).await?;
    assert_default_battery_info(&info);

    let get_info = battery_mgr.get_battery_info().await?;
    assert_default_battery_info(&get_info);
    Ok(())
}

/// Verifies that a `BatteryInfoWatcher` receives the fake battery's default info.
#[fuchsia::test]
async fn test_watcher() -> Result<()> {
    let (realm, _lease_events) = setup_realm(FidlRouteMode::Both, false).await?;
    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (info, _stream) = wait_for_battery_info(watcher_stream).await?;
    assert_default_battery_info(&info);
    Ok(())
}

/// Verifies that after `DisconnectRealBattery`, watchers receive the level and charge status
/// set through `BatterySimulator`.
#[fuchsia::test]
async fn test_simulator() -> Result<()> {
    let (realm, _lease_events) = setup_realm(FidlRouteMode::Both, false).await?;
    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let simulator: spower::BatterySimulatorProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait for the initial update from DTR driver first
    let (initial_info, mut watcher_stream) = wait_for_battery_info(watcher_stream).await?;
    assert_default_battery_info(&initial_info);

    // Now disconnect real battery to trigger simulation mode
    simulator.disconnect_real_battery()?;

    // Wait for the simulation mode update to be propagated
    if let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo { responder, .. })) =
        watcher_stream.next().await
    {
        responder.send()?;
    }

    // Setting only the simulated battery percentage should preserve existing real driver fields
    // while updating level_percent and level_status.
    simulator.set_battery_percentage(77.0)?;
    loop {
        if let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
            info,
            responder,
            ..
        })) = watcher_stream.next().await
        {
            responder.send()?;
            if info.level_percent == Some(77.0) {
                assert_eq!(info.level_status, Some(fpower::LevelStatus::Warning));
                assert_eq!(info.charge_status, initial_info.charge_status);
                assert_eq!(info.charge_source, initial_info.charge_source);
                assert_eq!(info.present_voltage_mv, initial_info.present_voltage_mv);
                assert_eq!(info.remaining_charge_uah, initial_info.remaining_charge_uah);
                break;
            }
        } else {
            panic!("Watcher stream ended before receiving simulated 77% update");
        }
    }

    // Now push simulated updates
    simulator.set_battery_percentage(50.0)?;
    simulator.set_charge_status(fpower::ChargeStatus::Discharging)?;

    // We should receive the updated battery info callback
    loop {
        if let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
            info,
            responder,
            ..
        })) = watcher_stream.next().await
        {
            responder.send()?;
            if info.level_percent == Some(50.0)
                && info.charge_status == Some(fpower::ChargeStatus::Discharging)
            {
                break;
            }
        } else {
            panic!("Watcher stream ended before receiving expected simulated updates");
        }
    }

    // Reconnecting the real battery should restore the real driver's BatteryInfo.
    simulator.reconnect_real_battery()?;
    loop {
        if let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
            info,
            responder,
            ..
        })) = watcher_stream.next().await
        {
            responder.send()?;
            if info.level_percent == initial_info.level_percent
                && info.charge_status == initial_info.charge_status
            {
                assert_default_battery_info(&info);
                break;
            }
        } else {
            panic!("Watcher stream ended before receiving reconnected real battery info");
        }
    }
    Ok(())
}

/// Verifies that a driver status update reaches watchers scaled, with a later timestamp.
#[fuchsia::test]
async fn test_watch_dynamic_updates() -> Result<()> {
    let (realm, _lease_events) = setup_realm(FidlRouteMode::NewOnly, false).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait for the initial update from driver
    let (info, mut watcher_stream) = wait_for_battery_info(watcher_stream).await?;
    assert_default_battery_info(&info);
    let t0 = info.timestamp.expect("timestamp missing from default info");

    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;

    fake_clock_control.pause().await?;

    // Advance fake time by 10 seconds.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(10).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;

    // Now update fake battery using driver Control.
    // Raw level 99.1% maps to 100.0% scaled level after processing.
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(99.1),
            current_ua: Some(250_000),
            ..Default::default()
        })
        .await?;

    // Wait for the update on watcher stream
    let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
        info, responder, ..
    })) = watcher_stream.next().await
    else {
        panic!("Watcher stream ended before receiving expected driver updates");
    };
    responder.send()?;
    let level = info.level_percent.expect("level_percent missing");
    assert!((level - 100.0).abs() < f32::EPSILON, "expected 100.0, got {level}");
    assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Charging));
    let t1 = info.timestamp.expect("timestamp missing from first update");
    assert_gt!(t1, t0);

    Ok(())
}

/// Verifies that raw levels are scaled above the shutdown offset and capped at 100%.
#[fuchsia::test]
async fn test_shutdown_offset_scaling() -> Result<()> {
    let (realm, _lease_events) = setup_realm(FidlRouteMode::NewOnly, false).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait for the initial update from driver
    let (info, mut watcher_stream) = wait_for_battery_info(watcher_stream).await?;
    assert_default_battery_info(&info);

    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    let advance_1000s = zx::MonotonicDuration::from_seconds(1000);

    // Test cases:
    // 1. Raw level at or below offset (3.0%) -> Scaled level 0.0%
    update_and_check(&control, &fake_clock_control, &mut watcher_stream, advance_1000s, 4.0, 2.0)
        .await?;
    update_and_check(&control, &fake_clock_control, &mut watcher_stream, advance_1000s, 3.1, 1.0)
        .await?;
    update_and_check(&control, &fake_clock_control, &mut watcher_stream, advance_1000s, 3.0, 0.0)
        .await?;
    update_and_check(&control, &fake_clock_control, &mut watcher_stream, advance_1000s, 2.0, 0.0)
        .await?;

    // 2. Raw level in middle (51.5%) -> Scaled level 50.0%
    update_and_check(&control, &fake_clock_control, &mut watcher_stream, advance_1000s, 51.5, 50.0)
        .await?;

    // 3. Raw level 99.0% -> Scaled level 99.0%
    update_and_check(&control, &fake_clock_control, &mut watcher_stream, advance_1000s, 99.0, 99.0)
        .await?;

    // 4. Raw level 100% -> Scaled level 100.0%
    update_and_check(
        &control,
        &fake_clock_control,
        &mut watcher_stream,
        advance_1000s,
        100.0,
        100.0,
    )
    .await?;

    // 5. Raw level above 100% (101.0%) -> Scaled level capped at 100.0%
    update_and_check(
        &control,
        &fake_clock_control,
        &mut watcher_stream,
        advance_1000s,
        101.0,
        100.0,
    )
    .await?;

    Ok(())
}

/// Verifies that the startup wake lease is released after the first update, and that charging
/// does not hold a persistent suspend-blocking wake lease.
#[fuchsia::test]
async fn test_charging_wake_lease() -> Result<()> {
    // 1. Setup realm with suspend_enabled = true
    let (realm, lease_events) = setup_realm(FidlRouteMode::NewOnly, true).await?;
    let mut lease_events = without_sample_lease_events(lease_events);

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    // 2. The battery-manager starts watching driver updates.
    // It should immediately connect to fake_sag and acquire the startup lease "battery_manager".
    // Wait for the first LeaseEvent::Acquired("battery_manager")
    let event1 = lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?;
    assert_eq!(event1, LeaseEvent::Acquired("battery_manager".to_string()));

    // 3. Connect a watcher client to battery_manager
    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait for the initial update from driver first
    let (_info, mut watcher_stream) = wait_for_battery_info(watcher_stream).await?;

    // The startup lease should be dropped now
    let event_drop =
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?;
    assert_eq!(event_drop, LeaseEvent::Dropped("battery_manager".to_string()));

    // 4. Inject a charging status update via Driver Control (AcAdapter plugged in)
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(50.0),
            current_ua: Some(250_000),
            ..Default::default()
        })
        .await?;

    // Wait for the watcher stream to propagate the Charging status
    loop {
        if let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
            info,
            responder,
            ..
        })) = watcher_stream.next().await
        {
            responder.send()?;
            if info.charge_status == Some(fpower::ChargeStatus::Charging)
                && info.charge_source == Some(fpower::ChargeSource::AcAdapter)
            {
                break;
            }
        } else {
            return Err(anyhow::anyhow!("Watcher stream ended prematurely"));
        }
    }

    // 5. Unplug the charger (Discharging, no source)
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(50.0),
            current_ua: Some(-250_000),
            ..Default::default()
        })
        .await?;

    // Wait for the watcher stream to propagate the Discharging status
    loop {
        if let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
            info,
            responder,
            ..
        })) = watcher_stream.next().await
        {
            responder.send()?;
            if info.charge_status == Some(fpower::ChargeStatus::Discharging) {
                break;
            }
        } else {
            return Err(anyhow::anyhow!("Watcher stream ended prematurely"));
        }
    }

    // 6. Verify that no persistent charging wake lease was acquired or dropped.
    assert!(futures::poll!(lease_events.next()).is_pending());

    Ok(())
}

/// Verifies that the rate limiter moves the reported level toward a jump by at most 2% per 15s.
#[fuchsia::test]
async fn test_rate_limiter() -> Result<()> {
    // 1. Setup realm with suspend_enabled = false
    let (realm, _lease_events) = setup_realm(FidlRouteMode::NewOnly, false).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    // Wait for the initial update from driver (which is scaled 98.7% -> 99.0%)
    let (info, mut watcher_stream) = wait_for_battery_info(watcher_stream).await?;
    assert_eq!(info.level_percent, Some(99.0));

    // 2. Set raw level to 51.5% -> maps to 50.0% scaled level.
    // Advance time by 1000s to let it settle immediately (bypass the rate limiter for the setup).
    update_and_check(
        &control,
        &fake_clock_control,
        &mut watcher_stream,
        zx::MonotonicDuration::from_seconds(1000),
        51.5,
        50.0,
    )
    .await?;

    // 3. Suddenly update the raw level to 61.2% -> maps to 60.0% scaled level.
    // Step 1: Advance clock by 15 seconds. Max delta is 2.0%.
    // So the level should increase to 52.0%.
    update_and_check(
        &control,
        &fake_clock_control,
        &mut watcher_stream,
        zx::MonotonicDuration::from_seconds(15),
        61.2,
        52.0,
    )
    .await?;

    // Step 2: Advance clock by another 15 seconds.
    // The level should increase to 54.0%.
    update_and_check(
        &control,
        &fake_clock_control,
        &mut watcher_stream,
        zx::MonotonicDuration::from_seconds(15),
        61.2,
        54.0,
    )
    .await?;

    // Step 3: Advance clock by 100 seconds without a driver update. The raw status does not
    // change, but the level is still rate limited, so the periodic 47s sample alone lets it reach
    // 60.0%.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(100).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {e:?}"))?;
    wait_for_matching_battery_info(&mut watcher_stream, |info| info.level_percent == Some(60.0))
        .await?;

    Ok(())
}

/// Name of the wake lease battery-manager holds while it takes a timer sample.
const SAMPLE_LEASE_NAME: &str = "battery_manager_sample";

/// Name of the wake lease battery-manager holds while it polls the battery on resume.
const RESUME_LEASE_NAME: &str = "battery_manager_resume";

/// Whether `event` is for the wake lease of a timer sample.
fn is_sample_lease_event(event: &LeaseEvent) -> bool {
    match event {
        LeaseEvent::Acquired(name) | LeaseEvent::Dropped(name) => name == SAMPLE_LEASE_NAME,
    }
}

/// Returns `lease_events` without the events of timer sample wake leases.
///
/// battery-manager takes a sample, and with it a wake lease, whenever 47s pass on the fake clock
/// without a battery update. The fake clock runs at the speed of real time until a test pauses
/// it, so a test that reads lease events with the clock running would otherwise depend on how
/// long it takes to run.
fn without_sample_lease_events(
    lease_events: mpsc::UnboundedReceiver<LeaseEvent>,
) -> impl Stream<Item = LeaseEvent> + Unpin {
    lease_events.filter(|event| futures::future::ready(!is_sample_lease_event(event)))
}

async fn collect_lease_events(
    lease_events: &mut (impl Stream<Item = LeaseEvent> + Unpin),
    count: usize,
) -> Result<Vec<LeaseEvent>> {
    let mut events = Vec::with_capacity(count);
    for _ in 0..count {
        let event =
            lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?;
        events.push(event);
    }
    Ok(events)
}

/// Verifies that charger telemetry and spec are merged into battery info, and that source type
/// changes are reflected.
#[fuchsia::test]
async fn test_charger_discovery_and_merged_telemetry() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (realm, _lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, false, Some(fake_charger.clone())).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait until both battery and charger services have been discovered and merged.
    let (info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.battery_spec.as_ref().is_some_and(|spec| {
                spec.design_capacity_uah.is_some() && spec.max_charging_current_ua.is_some()
            })
    })
    .await?;

    assert_eq!(info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Charging));
    assert_eq!(info.level_percent, Some(ftest_battery::DEFAULT_ROUNDED_LEVEL_PERCENT));
    assert_eq!(info.present_voltage_mv, Some(ftest_battery::DEFAULT_PRESENT_VOLTAGE_MV));
    assert_eq!(info.remaining_charge_uah, Some(ftest_battery::DEFAULT_REMAINING_CHARGE_UAH));

    let expected_spec = fpower::BatterySpec {
        design_capacity_uah: Some(ftest_battery::DEFAULT_FULL_CAPACITY_UAH as i32),
        max_charging_current_ua: Some(DEFAULT_CHARGER_MAX_CURRENT_UA as i32),
        max_charging_voltage_uv: Some(DEFAULT_CHARGER_MAX_VOLTAGE_UV as i32),
        ..Default::default()
    };
    assert_eq!(info.battery_spec, Some(expected_spec.clone()));

    let polled_info = battery_mgr.get_battery_info().await?;
    assert_eq!(polled_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(polled_info.battery_spec, Some(expected_spec.clone()));

    // Switch charger source type to Wireless and verify override updates dynamically.
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Wireless),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });

    let (wireless_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::Wireless)
    })
    .await?;
    assert_eq!(wireless_info.charge_status, Some(fpower::ChargeStatus::Charging));
    assert_eq!(wireless_info.battery_spec, Some(expected_spec));

    Ok(())
}

/// Verifies that charger operating modes (Charging, Passthrough, OTG) update `charge_status` and
/// `charge_source`, and that only startup wake leases are acquired and released.
#[fuchsia::test]
async fn test_charger_operating_modes_and_wake_leases() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (realm, lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, true, Some(fake_charger.clone())).await?;
    let mut lease_events = without_sample_lease_events(lease_events);

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (_initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;

    // Both battery and charger watch loops acquire and release their startup wake leases.
    let startup_events =
        collect_lease_events(&mut lease_events, STARTUP_WITH_CHARGER_LEASE_EVENT_COUNT).await?;
    assert!(startup_events.contains(&LeaseEvent::Acquired("battery_manager".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Dropped("battery_manager".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Acquired("battery_manager_charger".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Dropped("battery_manager_charger".to_string())));

    // Transition charger to Passthrough (NotCharging).
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Passthrough),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });

    let (passthrough_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::NotCharging)
    })
    .await?;
    assert_eq!(passthrough_info.charge_source, Some(fpower::ChargeSource::Usb));

    // Transition charger back to Charging.
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });

    let (resumed_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;
    assert_eq!(resumed_info.charge_source, Some(fpower::ChargeSource::Usb));

    // Transition charger to OTG (Discharging).
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Otg),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });

    let (otg_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;
    assert_eq!(otg_info.charge_source, Some(fpower::ChargeSource::None));
    assert!(futures::poll!(lease_events.next()).is_pending());

    Ok(())
}

/// Verifies that when the charger disconnects, battery-manager falls back to battery-only
/// telemetry.
#[fuchsia::test]
async fn test_charger_disconnect_fallback() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (realm, _lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, false, Some(fake_charger.clone())).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait for initial merged state where charger overrides battery telemetry.
    let (_initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
            && info.battery_spec.as_ref().is_some_and(|spec| {
                spec.design_capacity_uah.is_some() && spec.max_charging_current_ua.is_some()
            })
    })
    .await?;

    // Put the underlying battery driver into a discharging state while the charger remains active.
    // While the charger channel is open, charger telemetry continues to override charge_source
    // and charge_status.
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(51.5),
            current_ua: Some(REFRESHED_DISCHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;

    let (overridden_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.present_charging_current_ua == Some(REFRESHED_DISCHARGING_CURRENT_UA)
    })
    .await?;
    assert_eq!(overridden_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(overridden_info.charge_status, Some(fpower::ChargeStatus::Charging));

    // Close the charger FIDL channel (ChargerGone).
    fake_charger.disconnect();

    // Verify battery_manager clears cached charger state/spec and falls back to battery-only
    // telemetry.
    let (fallback_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;
    assert_eq!(fallback_info.charge_source, Some(fpower::ChargeSource::None));
    assert_eq!(
        fallback_info.battery_spec,
        Some(fpower::BatterySpec {
            design_capacity_uah: Some(ftest_battery::DEFAULT_FULL_CAPACITY_UAH as i32),
            max_charging_current_ua: None,
            max_charging_voltage_uv: None,
            ..Default::default()
        })
    );

    Ok(())
}

/// Verifies that `GetBatteryInfo` reads the battery current from `Battery.GetStatus`, and that
/// plugging in or unplugging the charger refreshes it for watchers.
#[fuchsia::test]
async fn test_charger_update_refreshes_battery_status() -> Result<()> {
    // Start with the charger offline.
    let fake_charger = FakeCharger::new(
        fcharger::Spec {
            max_charge_current_ua: Some(DEFAULT_CHARGER_MAX_CURRENT_UA),
            max_charge_voltage_uv: Some(DEFAULT_CHARGER_MAX_VOLTAGE_UV),
            ..Default::default()
        },
        fcharger::Status {
            online: Some(false),
            operating_mode: Some(fcharger::OperatingMode::Discharging),
            charge_phase: Some(fcharger::ChargePhase::None),
            ..Default::default()
        },
    );
    let (realm, _lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, false, Some(fake_charger.clone())).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait for the initial merged state so the initial `ChargerStatus` (and its on-demand
    // `Battery::GetStatus` refresh) has already been processed before we synchronize the
    // `Battery::Watch` pipeline.
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.remaining_charge_uah == Some(ftest_battery::DEFAULT_REMAINING_CHARGE_UAH)
            && info.charge_source == Some(fpower::ChargeSource::None)
            && info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;

    // Synchronize the battery watch pipeline with an explicit `remaining_capacity_uah` update
    // (alongside `level_percent`, which is in `supported_options.interest`) so the initial
    // `Battery::Watch` response is guaranteed drained before testing passive `current_ua` reads.
    const SYNC_REMAINING_CAPACITY_UAH: u32 = 2_800_000;
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(ftest_battery::DEFAULT_LEVEL_PERCENT),
            remaining_capacity_uah: Some(SYNC_REMAINING_CAPACITY_UAH),
            ..Default::default()
        })
        .await?;

    let (initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.remaining_charge_uah == Some(SYNC_REMAINING_CAPACITY_UAH)
            && info.charge_source == Some(fpower::ChargeSource::None)
            && info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;
    assert_eq!(
        initial_info.present_charging_current_ua,
        Some(ftest_battery::DEFAULT_CHARGING_CURRENT_UA)
    );

    // Update only `current_ua` on the battery driver. Because `current_ua` is not in the fake
    // battery driver's `supported_options.interest`, this updates `Battery::GetStatus` without
    // triggering a `Battery::Watch` notification.
    control
        .set_battery_status(&fbattery::Status {
            current_ua: Some(REFRESHED_CHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;

    // `GetBatteryInfo` reads the battery driver for the telemetry it returns, so it reports the
    // new current. The read is not stored: watchers are sent the new current once the charger
    // update below refreshes it.
    let read_before_plug = battery_mgr.get_battery_info().await?;
    assert_eq!(read_before_plug.present_charging_current_ua, Some(REFRESHED_CHARGING_CURRENT_UA));

    // Trigger a charger online transition; battery_manager should proactively poll
    // `Battery::GetStatus` and publish the refreshed battery current alongside the charger state.
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });

    let (plugged_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;
    assert_eq!(plugged_info.present_charging_current_ua, Some(REFRESHED_CHARGING_CURRENT_UA));

    // Update `current_ua` again without a battery Watch notification, then unplug the charger.
    control
        .set_battery_status(&fbattery::Status {
            current_ua: Some(REFRESHED_DISCHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;

    fake_charger.set_status(fcharger::Status {
        online: Some(false),
        operating_mode: Some(fcharger::OperatingMode::Discharging),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });

    let (unplugged_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::None)
            && info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;
    assert_eq!(unplugged_info.present_charging_current_ua, Some(REFRESHED_DISCHARGING_CURRENT_UA));

    Ok(())
}

/// Verifies that the charger's phase resolves to Charging, NotCharging, or Full with the matching
/// time remaining.
#[fuchsia::test]
async fn test_charger_phase_and_full_resolution() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (realm, _lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, false, Some(fake_charger.clone())).await?;
    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Wait for initial merged state: default battery is at 99.0% scaled (< 100%) with positive
    // current (+250 mA), and charger is in `ChargePhase::Fast`, producing a positive `FullCharge`.
    let (charging_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;
    match charging_info.time_remaining {
        Some(fpower::TimeRemaining::FullCharge(nanos)) => assert_gt!(nanos, 0),
        other => panic!("Expected positive FullCharge time_remaining, got {:?}", other),
    }

    sync_battery_watch(&control, &mut watcher_stream).await?;

    // Charger reports ChargePhase::None while online in Charging mode (e.g. fault/inhibit) ->
    // resolves to ChargeStatus::NotCharging and Indeterminate(0).
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });

    let (inhibited_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::NotCharging)
    })
    .await?;
    assert_eq!(inhibited_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(inhibited_info.time_remaining, Some(fpower::TimeRemaining::Indeterminate(0)));

    // Advance fake time past the rate-limiter step window (99% -> 100%) before Done so `Full`
    // resolves immediately without waiting for the 47s periodic sample.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(RATE_LIMIT_STEP_DURATION.into_nanos()))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;

    // Charger reports ChargePhase::Done at the default (full) level -> resolves to
    // ChargeStatus::Full and FullCharge(0).
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Done),
        ..Default::default()
    });

    let (done_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Full)
    })
    .await?;
    assert_eq!(done_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(done_info.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));

    // Advance fake time past the rate-limiter step window so 88.5% drops rounded UI below 100%
    // immediately and releases the Full latch.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(RATE_LIMIT_STEP_DURATION.into_nanos()))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;

    // Termination well below a full pack (e.g. a float voltage below the pack's full-charge
    // voltage) -> resolves to ChargeStatus::NotCharging rather than Full.
    control
        .set_battery_status(&fbattery::Status { level_percent: Some(88.5), ..Default::default() })
        .await?;

    let (early_done_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::NotCharging)
    })
    .await?;
    assert_eq!(early_done_info.charge_source, Some(fpower::ChargeSource::Usb));

    Ok(())
}

/// Verifies that a charger wake lease is forwarded to watchers and handed back to the charger on
/// its next `Watch`.
#[fuchsia::test]
async fn test_charger_wake_lease_handoff() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (realm, _lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, false, Some(fake_charger.clone())).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (_initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
    })
    .await?;

    // Inject a charger update carrying a wake_lease token.
    let (local_lease, remote_lease) = zx::EventPair::create();
    let expected_koid = local_lease.basic_info()?.koid;

    fake_charger.set_status_with_wake_lease(
        fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Ac),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        },
        Some(remote_lease),
    );

    let (_ac_info, watcher_wake_lease) =
        wait_for_matching_battery_info(&mut watcher_stream, |info| {
            info.charge_source == Some(fpower::ChargeSource::AcAdapter)
        })
        .await?;

    // Verify the duplicated wake lease was forwarded to the BatteryInfoWatcher client.
    let watcher_wake_lease =
        watcher_wake_lease.expect("Expected wake_lease forwarded to BatteryInfoWatcher");
    assert_eq!(watcher_wake_lease.basic_info()?.related_koid, expected_koid);

    // Trigger one more charger update so we know battery_manager has issued the subsequent
    // `Charger::Watch(lease)` call handing back the previous wake lease.
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Wireless),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });

    let (_wireless_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::Wireless)
    })
    .await?;

    assert_eq!(fake_charger.last_received_watch_lease_related_koid(), Some(expected_koid));

    Ok(())
}

/// Verifies that battery-manager discovers a charger instance published after startup, falls back
/// when it disconnects, and reconnects to a newly published instance.
#[fuchsia::test]
async fn test_charger_late_discovery_and_reconnection() -> Result<()> {
    // Start with the charger service directory routed, but with no published service instances yet.
    let fake_charger = FakeCharger::default_usb_charging_unpublished();
    let (realm, _lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, false, Some(fake_charger.clone())).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    // Initially, only the battery driver is active, so `charge_source` is inferred as `AcAdapter`
    // and charger spec fields are `None`.
    let (battery_only_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::AcAdapter)
    })
    .await?;
    assert_eq!(
        battery_only_info.battery_spec,
        Some(fpower::BatterySpec {
            design_capacity_uah: Some(ftest_battery::DEFAULT_FULL_CAPACITY_UAH as i32),
            max_charging_current_ua: None,
            max_charging_voltage_uv: None,
            ..Default::default()
        })
    );

    // Dynamically publish the "default" charger service instance; `main.rs`'s `Service::watch()`
    // loop should discover it and merge charger telemetry and spec.
    fake_charger.publish_instance("default");

    let (discovered_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::Usb)
    })
    .await?;
    assert_eq!(discovered_info.charge_status, Some(fpower::ChargeStatus::Charging));
    assert_eq!(
        discovered_info.battery_spec,
        Some(fpower::BatterySpec {
            design_capacity_uah: Some(ftest_battery::DEFAULT_FULL_CAPACITY_UAH as i32),
            max_charging_current_ua: Some(DEFAULT_CHARGER_MAX_CURRENT_UA as i32),
            max_charging_voltage_uv: Some(DEFAULT_CHARGER_MAX_VOLTAGE_UV as i32),
            ..Default::default()
        })
    );

    // Disconnect the charger instance (`ChargerGone`) and verify fallback to battery-only state.
    fake_charger.disconnect();

    let (fallback_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::AcAdapter)
    })
    .await?;
    assert_eq!(fallback_info.battery_spec.and_then(|s| s.max_charging_current_ua), None);

    // Publish a new charger service instance ("reconnected") reporting Wireless charging and
    // verify `battery_manager` reconnects and resumes charger-merged telemetry.
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Wireless),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });
    fake_charger.publish_instance("reconnected");

    let (reconnected_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::Wireless)
    })
    .await?;
    assert_eq!(reconnected_info.charge_status, Some(fpower::ChargeStatus::Charging));
    assert_eq!(
        reconnected_info.battery_spec.and_then(|s| s.max_charging_current_ua),
        Some(DEFAULT_CHARGER_MAX_CURRENT_UA as i32)
    );

    Ok(())
}

/// Verifies that plugging in the charger resets the average current behind time-to-full.
#[fuchsia::test]
async fn test_charger_plug_resets_average_current() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (realm, _lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, false, Some(fake_charger.clone())).await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (_initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.remaining_charge_uah == Some(ftest_battery::DEFAULT_REMAINING_CHARGE_UAH)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;

    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    // Accumulate > 60s of negative battery current while `ChargeStatus::Charging` so
    // `Polisher`'s internal `ChargeTimeEstimator` computes a negative average current and
    // reports `TimeRemaining::Indeterminate(0)`.
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(ftest_battery::DEFAULT_LEVEL_PERCENT),
            remaining_capacity_uah: Some(2_800_000),
            current_ua: Some(REFRESHED_DISCHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.remaining_charge_uah == Some(2_800_000)
    })
    .await?;

    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(100).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;

    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(ftest_battery::DEFAULT_LEVEL_PERCENT),
            remaining_capacity_uah: Some(2_750_000),
            current_ua: Some(REFRESHED_DISCHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;
    let (neg_avg_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.remaining_charge_uah == Some(2_750_000)
    })
    .await?;
    assert_eq!(neg_avg_info.time_remaining, Some(fpower::TimeRemaining::Indeterminate(0)));

    // Without unplugging, a 1s positive current sample is outweighed by the 100s of negative
    // current in the estimator's accumulator, so `time_remaining` remains `Indeterminate(0)`.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(1).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;

    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(ftest_battery::DEFAULT_LEVEL_PERCENT),
            remaining_capacity_uah: Some(2_760_000),
            current_ua: Some(REFRESHED_CHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;
    let (still_indeterminate_info, _) =
        wait_for_matching_battery_info(&mut watcher_stream, |info| {
            info.remaining_charge_uah == Some(2_760_000)
        })
        .await?;
    assert_eq!(
        still_indeterminate_info.time_remaining,
        Some(fpower::TimeRemaining::Indeterminate(0))
    );

    // Unplug the charger (`is_plugged_in: true -> false`), then plug it back in
    // (`!old_is_plugged_in && new_is_plugged_in`).
    fake_charger.set_status(fcharger::Status {
        online: Some(false),
        operating_mode: Some(fcharger::OperatingMode::Discharging),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;

    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Ac),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });

    // The plug-in edge resets `Polisher`'s average current accumulator, so `time_remaining`
    // immediately computes a positive `FullCharge` from the current positive `current_ua`.
    let (replugged_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::AcAdapter)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;
    assert_eq!(replugged_info.present_charging_current_ua, Some(REFRESHED_CHARGING_CURRENT_UA));
    match replugged_info.time_remaining {
        Some(fpower::TimeRemaining::FullCharge(nanos)) => assert_gt!(nanos, 0),
        other => {
            panic!("Expected positive FullCharge after plug-in accumulator reset, got {:?}", other)
        }
    }

    Ok(())
}

/// Drains any in-flight startup `Battery::Watch` push before a fake-clock advance so a delayed
/// push cannot land at the advanced timestamp and reset the rate limiter's `delta_t` to zero.
async fn sync_battery_watch(
    control: &ftest_battery::ControlProxy,
    watcher_stream: &mut fpower::BatteryInfoWatcherRequestStream,
) -> Result<()> {
    const SYNC_REMAINING_CAPACITY_UAH: u32 = ftest_battery::DEFAULT_REMAINING_CHARGE_UAH - 1;
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(ftest_battery::DEFAULT_LEVEL_PERCENT),
            remaining_capacity_uah: Some(SYNC_REMAINING_CAPACITY_UAH),
            ..Default::default()
        })
        .await?;
    let _ = wait_for_matching_battery_info(watcher_stream, |info| {
        info.remaining_charge_uah == Some(SYNC_REMAINING_CAPACITY_UAH)
    })
    .await?;
    Ok(())
}

/// Updates fake charger status with a koid-tagged wake lease and waits until the matching watcher
/// event arrives.
async fn set_charger_and_wait_for_watcher(
    fake_charger: &FakeCharger,
    watcher_stream: &mut fpower::BatteryInfoWatcherRequestStream,
    status: fcharger::Status,
) -> Result<fpower::BatteryInfo> {
    let (local_lease, remote_lease) = zx::EventPair::create();
    let expected_koid = local_lease.basic_info()?.koid;
    fake_charger.set_status_with_wake_lease(status, Some(remote_lease));
    while let Some(Ok(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
        info,
        wake_lease,
        responder,
    })) = watcher_stream.next().await
    {
        responder.send()?;
        if wake_lease
            .as_ref()
            .and_then(|lease| lease.basic_info().ok())
            .is_some_and(|basic| basic.related_koid == expected_koid)
        {
            return Ok(info);
        }
    }
    Err(anyhow::anyhow!("Watcher stream ended before tagged charger update arrived"))
}

/// Verifies that after a full charge, `Full` stays latched for watchers across top-up (`Charging`)
/// and passthrough rest (`NotCharging`) until unplugged, and that only startup wake leases are
/// acquired and released.
#[fuchsia::test]
async fn test_full_latch_across_rest_and_recharge() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (realm, lease_events) =
        setup_realm_with_charger(FidlRouteMode::NewOnly, true, Some(fake_charger.clone())).await?;
    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;
    let mut lease_events = without_sample_lease_events(lease_events);

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let control = service.watch_for_any().await?.connect_to_control()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (_initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;

    // Both battery and charger watch loops acquire and release their startup wake leases.
    let startup_events =
        collect_lease_events(&mut lease_events, STARTUP_WITH_CHARGER_LEASE_EVENT_COUNT).await?;
    assert!(startup_events.contains(&LeaseEvent::Acquired("battery_manager".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Dropped("battery_manager".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Acquired("battery_manager_charger".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Dropped("battery_manager_charger".to_string())));

    sync_battery_watch(&control, &mut watcher_stream).await?;

    // Advance fake time past the rate-limiter step window (99% -> 100% requires > 3.75s with
    // rl_max_delta_soc = 2.0 and rl_max_time_s = 15.0) before entering Full.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(RATE_LIMIT_STEP_DURATION.into_nanos()))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;

    // Step A: Charging/Fast -> Charging/Done latches Full at 100% UI.
    let full_info = set_charger_and_wait_for_watcher(
        &fake_charger,
        &mut watcher_stream,
        fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Done),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(full_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(full_info.charge_status, Some(fpower::ChargeStatus::Full));
    assert_eq!(full_info.level_percent, Some(100.0));

    // Step B: Charging/Done -> Charging/Fast top-up while plugged in keeps Full and 100% UI latched.
    let topup_info = set_charger_and_wait_for_watcher(
        &fake_charger,
        &mut watcher_stream,
        fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(topup_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(topup_info.charge_status, Some(fpower::ChargeStatus::Full));
    assert_eq!(topup_info.level_percent, Some(100.0));

    // Step C: Charging/Fast -> Passthrough/None rest keeps Full and 100% UI latched for watchers.
    let rest_info = set_charger_and_wait_for_watcher(
        &fake_charger,
        &mut watcher_stream,
        fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Passthrough),
            charge_phase: Some(fcharger::ChargePhase::None),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(rest_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(rest_info.charge_status, Some(fpower::ChargeStatus::Full));
    assert_eq!(rest_info.level_percent, Some(100.0));

    // Step D: Passthrough/None -> Charging/Fast recharge while plugged in keeps Full and 100% UI
    // latched.
    let recharge_info = set_charger_and_wait_for_watcher(
        &fake_charger,
        &mut watcher_stream,
        fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(recharge_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(recharge_info.charge_status, Some(fpower::ChargeStatus::Full));
    assert_eq!(recharge_info.level_percent, Some(100.0));

    // Step E: Unplugging (Discharging) releases the Full latch.
    let unplugged_info = set_charger_and_wait_for_watcher(
        &fake_charger,
        &mut watcher_stream,
        fcharger::Status {
            online: Some(false),
            operating_mode: Some(fcharger::OperatingMode::Discharging),
            charge_phase: Some(fcharger::ChargePhase::None),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(unplugged_info.charge_source, Some(fpower::ChargeSource::None));
    assert_eq!(unplugged_info.charge_status, Some(fpower::ChargeStatus::Discharging));

    // Step F: Replugging starts with the Full latch cleared (Charging).
    let replugged_info = set_charger_and_wait_for_watcher(
        &fake_charger,
        &mut watcher_stream,
        fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(replugged_info.charge_source, Some(fpower::ChargeSource::Usb));
    assert_eq!(replugged_info.charge_status, Some(fpower::ChargeStatus::Charging));
    assert!(futures::poll!(lease_events.next()).is_pending());

    Ok(())
}
/// Verifies that unplugging while the reported level rounds to 100% holds 100% until the battery
/// drops `ssoc_delta` below the unplug level.
#[fuchsia::test]
async fn test_unplug_when_rounded_to_100_holds_full_for_ssoc_delta() -> Result<()> {
    let (realm, _lease_events) = setup_realm(FidlRouteMode::NewOnly, false).await?;
    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let service_instance = service.watch_for_any().await?;
    let control = service_instance.connect_to_control()?;
    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;
    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    // 1. Initial driver state is 98.7% raw -> 99.0% scaled/rate-limited while Charging.
    let (info, mut watcher_stream) = wait_for_battery_info(watcher_stream).await?;
    assert_eq!(info.level_percent, Some(99.0));
    assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Charging));

    // 2. Advance clock by 6s. With `rl_max_delta_soc = 2.0` and `rl_max_time_s = 15.0`,
    // the rate limiter allows a +0.8% step (99.0% -> 99.8% internal `rate_limited_soc`) when
    // the raw level reaches 99.1% (100.0% scaled).
    // `Polisher::round_reported_level(99.8)` rounds the published `level_percent` to 100.0%
    // and `calculate_time_to_full` reports `FullCharge(0)`.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(6).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(99.1),
            current_ua: Some(250_000),
            ..Default::default()
        })
        .await?;
    let (full_ui_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.level_percent == Some(100.0)
    })
    .await?;
    assert_eq!(full_ui_info.charge_status, Some(fpower::ChargeStatus::Charging));
    assert_eq!(full_ui_info.time_remaining, Some(fpower::TimeRemaining::FullCharge(0)));

    // 3. Unplug the charger (negative current -> Discharging) at 98.0% raw (98.0% scaled).
    // Because the UI was displaying 100% (`FullCharge(0)`), disconnecting should splice the
    // discharge curve midpoint at `scaled_real_soc - ssoc_delta = 98.0 - 2.0 = 96.0` with
    // `ui = 100.0`, holding the reported UI level at 100% down to 96.0% scaled.
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(1000).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {:?}", e))?;
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(98.0),
            current_ua: Some(-250_000),
            ..Default::default()
        })
        .await?;
    let (unplugged_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;
    assert_eq!(unplugged_info.level_percent, Some(100.0));

    // 4. Discharge to 96.1% raw -> `((96.1 - 3.0) * 100.0 / 97.0).ceil() = 96.0%` scaled,
    // which is still within the 2.0% `ssoc_delta` hold window `[96.0%, 98.0%]`.
    // The reported UI level should remain at 100.0% (whereas if `update_curve_state` checks
    // unrounded `99.8 >= 100.0`, it skips the `ssoc_delta` hold and drops to 98.0%).
    update_and_check(
        &control,
        &fake_clock_control,
        &mut watcher_stream,
        zx::MonotonicDuration::from_seconds(1000),
        96.1,
        100.0,
    )
    .await?;
    Ok(())
}

/// Returns the config to route to battery-manager as `/config/config.json`: the package's
/// `test_config.json` (what battery-manager reads when `/config` is not routed) with
/// `governor_urls` replaced by `governor_url`.
fn governor_config_json(governor_url: &str) -> Result<String> {
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(PKG_TEST_CONFIG_PATH)?)?;
    config
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{PKG_TEST_CONFIG_PATH} is not a JSON object"))?
        .insert(CONFIG_KEY_GOVERNOR_URLS.to_string(), serde_json::json!([governor_url]));
    Ok(serde_json::to_string(&config)?)
}

/// Verifies that battery-manager launches a configured governor into `#governors`, hands it a
/// charger `Controller` through `CreateChildArgs.additional_inputs`, and that the arbiter
/// attributes the governor's votes to its child name. No charger driver is routed, so the arbiter
/// only caches the votes.
#[fuchsia::test]
async fn test_governor_votes_attributed_by_name() -> Result<()> {
    let (realm, _lease_events) = setup_realm_with_config(
        FidlRouteMode::NewOnly,
        false,
        None,
        Some(governor_config_json(FAKE_GOVERNOR_URL)?),
    )
    .await?;

    // Connecting starts battery-manager, which then launches its configured governors.
    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let _ = battery_mgr.get_battery_info().await?;

    let moniker = battery_manager_moniker(&realm);
    let expected_limit = u64::from(FAKE_GOVERNOR_CHARGE_CURRENT_LIMIT_UA);
    let expected_mode = format!("{FAKE_GOVERNOR_OPERATING_MODE:?}");
    let assertion = tree_assertion!(root: contains {
        governors: {
            var FAKE_GOVERNOR_NAME: {
                url: FAKE_GOVERNOR_URL,
                state: "running",
                restarts: 0u64,
            },
        },
        charge_limit_arbiter: {
            elections: contains {
                charge_current_limit_ua: {
                    result: expected_limit,
                    overridden: false,
                    votes: {
                        var FAKE_GOVERNOR_NAME: expected_limit,
                    },
                },
                operating_mode: {
                    result: expected_mode.clone(),
                    overridden: false,
                    votes: {
                        var FAKE_GOVERNOR_NAME: expected_mode,
                    },
                },
            },
        },
    });
    wait_for_inspect_match(&moniker, &assertion).await
}

/// Returns the charger controls that the fake governor votes for.
fn fake_governor_controls() -> fcharger::ControlOptions {
    fcharger::ControlOptions {
        operating_mode: Some(FAKE_GOVERNOR_OPERATING_MODE),
        charge_current_limit_ua: Some(FAKE_GOVERNOR_CHARGE_CURRENT_LIMIT_UA),
        ..Default::default()
    }
}

/// Test fixture running `battery-manager` with a configured governor and a charging `FakeCharger`.
struct GovernorTestRealm {
    realm: RealmInstance,
    fake_charger: FakeCharger,
    governor_debug: spower::GovernorDebugProxy,
}

impl GovernorTestRealm {
    /// Starts the realm with `governor_url` and connects to `GovernorDebug`.
    async fn start_with_url(governor_url: &str) -> Result<Self> {
        let fake_charger = FakeCharger::default_usb_charging();
        let (realm, _lease_events) = setup_realm_with_config(
            FidlRouteMode::NewOnly,
            false,
            Some(fake_charger.clone()),
            Some(governor_config_json(governor_url)?),
        )
        .await?;
        // Connecting starts battery-manager, which then launches its configured governors.
        let governor_debug: spower::GovernorDebugProxy =
            realm.root.connect_to_protocol_at_exposed_dir()?;
        Ok(Self { realm, fake_charger, governor_debug })
    }

    /// Starts the realm with `FAKE_GOVERNOR_URL` and waits until its votes reach the charger.
    async fn start() -> Result<Self> {
        let env = Self::start_with_url(FAKE_GOVERNOR_URL).await?;
        env.fake_charger.wait_for_controls(&fake_governor_controls()).await;
        Ok(env)
    }

    /// Opens `name` through `self.governor_debug`.
    async fn open_governor_named(&self, name: &str) -> Result<spower::GovernorProxy> {
        let (governor, server) = fidl::endpoints::create_proxy::<spower::GovernorMarker>();
        self.governor_debug.open_governor(name, server).await?.map_err(zx::Status::err_from_raw)?;
        Ok(governor)
    }

    /// Opens `FAKE_GOVERNOR_NAME` through `self.governor_debug`.
    async fn open_governor(&self) -> Result<spower::GovernorProxy> {
        self.open_governor_named(FAKE_GOVERNOR_NAME).await
    }

    /// Waits until `battery-manager` records `name` as `"running"` in Inspect, which
    /// `SupervisedGovernor::set_lifecycle` updates synchronously with
    /// `GovernorLifecycle::Running` once `GovernorRunner::run_once` finishes `start()`.
    async fn wait_for_governor_running(&self, name: &str) -> Result<()> {
        wait_for_inspect_match(
            &battery_manager_moniker(&self.realm),
            &tree_assertion!(root: contains {
                governors: contains {
                    var name: contains {
                        state: "running",
                    },
                },
            }),
        )
        .await
    }

    /// Connects to the fake battery driver's `Control` protocol in the test realm.
    async fn battery_control(&self) -> Result<ftest_battery::ControlProxy> {
        let service = fuchsia_component::client::Service::open_from_dir(
            self.realm.root.get_exposed_dir(),
            ftest_battery::ServiceMarker,
        )?;
        Ok(service.watch_for_any().await?.connect_to_control()?)
    }
}

/// Verifies that battery-manager applies a governor's votes to the charger driver's `Controller`
/// and replays them when a new `Controller` instance appears.
#[fuchsia::test]
async fn test_governor_votes_reach_charger_driver() -> Result<()> {
    let env = GovernorTestRealm::start().await?;
    let battery_mgr: fpower::BatteryManagerProxy =
        env.realm.root.connect_to_protocol_at_exposed_dir()?;
    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;
    let _ = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::Usb)
    })
    .await?;

    // Disconnecting resets FakeCharger's recorded controls; once battery-manager observes the
    // disconnection, publishing a new instance verifies that it rebinds `Controller` and replays
    // the active governor votes.
    env.fake_charger.disconnect();
    let _ = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_source == Some(fpower::ChargeSource::AcAdapter)
    })
    .await?;
    env.fake_charger.publish_instance("reconnected");
    env.fake_charger.wait_for_controls(&fake_governor_controls()).await;
    Ok(())
}

/// Verifies that `GovernorDebug` and `Governor` report the running governor and its votes, and that
/// pausing stops the governor and withdraws its votes from the charger until resumed.
#[fuchsia::test]
async fn test_governor_debug_lifecycle_and_state() -> Result<()> {
    let env = GovernorTestRealm::start().await?;
    let governor = env.open_governor().await?;

    env.wait_for_governor_running(FAKE_GOVERNOR_NAME).await?;
    let state = governor.get_state().await?;
    assert_eq!(state.lifecycle, Some(spower::GovernorLifecycle::Running));
    assert_eq!(state.name.as_deref(), Some(FAKE_GOVERNOR_NAME));
    assert_eq!(state.url.as_deref(), Some(FAKE_GOVERNOR_URL));
    assert_eq!(state.restarts, Some(0));
    assert_eq!(state.votes, Some(fake_governor_controls()));
    assert_eq!(state.overrides, Some(fcharger::ControlOptions::default()));

    let charge_control = env.governor_debug.get_state().await?;
    assert_eq!(charge_control.governors, Some(vec![state]));
    assert_eq!(charge_control.overrides, Some(fcharger::ControlOptions::default()));
    assert_eq!(charge_control.effective, Some(fake_governor_controls()));

    governor.pause().await?;
    let paused = governor.get_state().await?;
    assert_eq!(paused.lifecycle, Some(spower::GovernorLifecycle::Paused));
    assert_eq!(paused.votes, Some(fcharger::ControlOptions::default()));
    env.fake_charger.wait_for_controls(&fcharger::ControlOptions::default()).await;

    governor.resume().await?;
    env.fake_charger.wait_for_controls(&fake_governor_controls()).await;
    env.wait_for_governor_running(FAKE_GOVERNOR_NAME).await?;
    assert_eq!(governor.get_state().await?.lifecycle, Some(spower::GovernorLifecycle::Running));
    Ok(())
}

/// Verifies that per-governor (`Governor`) and aggregate (`GovernorDebug`) overrides reach the
/// charger in precedence order, outlive the connections that set them, and restore the underlying
/// votes when cleared.
#[fuchsia::test]
async fn test_governor_debug_and_per_governor_overrides() -> Result<()> {
    let mut env = GovernorTestRealm::start().await?;

    // Per-governor override above the governor's vote so only the override explains it.
    let gov_overrides = fcharger::ControlOptions {
        charge_current_limit_ua: Some(GOVERNOR_OVERRIDE_CHARGE_CURRENT_LIMIT_UA),
        ..Default::default()
    };
    let gov_effective = fcharger::ControlOptions {
        charge_current_limit_ua: gov_overrides.charge_current_limit_ua,
        ..fake_governor_controls()
    };
    assert_eq!(env.open_governor().await?.set_control(&gov_overrides).await?, Ok(()));
    env.fake_charger.wait_for_controls(&gov_effective).await;

    let gov_state = env.open_governor().await?.get_state().await?;
    assert_eq!(gov_state.votes, Some(fake_governor_controls()));
    assert_eq!(gov_state.overrides, Some(gov_overrides.clone()));

    // Aggregate override takes precedence over the per-governor override and outlives its proxy.
    let debug_overrides = fcharger::ControlOptions {
        charge_current_limit_ua: Some(DEBUG_OVERRIDE_CHARGE_CURRENT_LIMIT_UA),
        ..Default::default()
    };
    let debug_effective = fcharger::ControlOptions {
        charge_current_limit_ua: debug_overrides.charge_current_limit_ua,
        ..fake_governor_controls()
    };
    assert_eq!(env.governor_debug.set_control(&debug_overrides).await?, Ok(()));
    env.fake_charger.wait_for_controls(&debug_effective).await;

    // Hold a `Governor` opened on the first `GovernorDebug` connection and wait for it to close
    // so we know `serve_debug` tore down before checking the override survived on a new proxy.
    let old_governor = env.open_governor().await?;
    env.governor_debug = env.realm.root.connect_to_protocol_at_exposed_dir()?;
    let _ = old_governor.on_closed().await?;
    let state = env.governor_debug.get_state().await?;
    assert_eq!(state.overrides, Some(debug_overrides));
    assert_eq!(state.effective, Some(debug_effective));

    // Clearing the aggregate override reveals the still-active per-governor override.
    assert_eq!(
        env.governor_debug.clear_control(&fcharger::ControlOptions::default()).await?,
        Ok(())
    );
    env.fake_charger.wait_for_controls(&gov_effective).await;

    // Clearing the per-governor override restores the governor's own votes.
    assert_eq!(
        env.open_governor().await?.clear_control(&fcharger::ControlOptions::default()).await?,
        Ok(())
    );
    env.fake_charger.wait_for_controls(&fake_governor_controls()).await;
    Ok(())
}

/// Verifies that a governor watching `fuchsia.hardware.power.battery.Battery` through
/// battery-manager receives the fake battery's telemetry: first the current status, then a pushed
/// update, reflected in the votes reaching the charger.
#[fuchsia::test]
async fn test_governor_receives_battery_telemetry() -> Result<()> {
    let env = GovernorTestRealm::start_with_url(FAKE_TELEMETRY_GOVERNOR_URL).await?;
    let control = env.battery_control().await?;

    let initial_fcc = Some(charge_current_limit_ua_for_level(ftest_battery::DEFAULT_LEVEL_PERCENT));
    env.fake_charger.wait_for_controls_matching(|c| c.charge_current_limit_ua == initial_fcc).await;

    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(TELEMETRY_UPDATED_LEVEL_PERCENT),
            ..Default::default()
        })
        .await?;
    let updated_fcc = Some(charge_current_limit_ua_for_level(TELEMETRY_UPDATED_LEVEL_PERCENT));
    env.fake_charger.wait_for_controls_matching(|c| c.charge_current_limit_ua == updated_fcc).await;
    Ok(())
}

/// Verifies that a governor watching `fuchsia.hardware.power.charger.Charger` through
/// battery-manager receives the fake charger's status: first the current status, then a pushed
/// charge phase change, reflected in the votes reaching the charger.
#[fuchsia::test]
async fn test_governor_receives_charger_status() -> Result<()> {
    let env = GovernorTestRealm::start_with_url(FAKE_TELEMETRY_GOVERNOR_URL).await?;

    let fast_iterm = Some(charge_term_current_ua_for_phase(fcharger::ChargePhase::Fast));
    env.fake_charger.wait_for_controls_matching(|c| c.charge_term_current_ua == fast_iterm).await;

    env.fake_charger.set_status(fcharger::Status {
        charge_phase: Some(fcharger::ChargePhase::Taper),
        ..FakeCharger::default_usb_charging_status()
    });
    let taper_iterm = Some(charge_term_current_ua_for_phase(fcharger::ChargePhase::Taper));
    env.fake_charger.wait_for_controls_matching(|c| c.charge_term_current_ua == taper_iterm).await;
    Ok(())
}

/// Verifies that a governor that configures `max_interval` on its `Battery` connection votes for
/// that sample interval, and that its `Watch` keeps completing with periodic samples while the
/// battery status does not change.
#[fuchsia::test]
async fn test_governor_receives_periodic_samples() -> Result<()> {
    let env = GovernorTestRealm::start_with_url(FAKE_TELEMETRY_GOVERNOR_URL).await?;

    // Battery-manager wakes with timers on the fake clock here, as wake alarms are not routed to
    // it; once the governor has received `SAMPLED_RESPONSES` responses (which only periodic
    // samples provide while the battery status does not change), its `input_current_limit_ua` vote
    // saturates at `SAMPLED_RESPONSES`.
    let saturated_icl = Some(input_current_limit_ua_for_responses(SAMPLED_RESPONSES));
    env.fake_charger
        .wait_for_controls_matching(|c| c.input_current_limit_ua == saturated_icl)
        .await;

    let state = env.open_governor_named(FAKE_TELEMETRY_GOVERNOR_NAME).await?.get_state().await?;
    let expected_interval_ns =
        zx::BootDuration::from_millis(i64::try_from(MAX_INTERVAL_MILLIS)?).into_nanos();
    assert_eq!(state.sample_interval, Some(expected_interval_ns));
    Ok(())
}

/// Verifies that with suspend enabled, battery-manager takes a governor's periodic sample, which
/// waits with a timer here, under a `battery_manager_sample` wake lease, and releases the lease
/// once the sample has been handled.
#[fuchsia::test]
async fn test_periodic_sample_holds_wake_lease() -> Result<()> {
    let (realm, lease_events) = setup_realm_with_config(
        FidlRouteMode::NewOnly,
        true,
        None,
        Some(governor_config_json(FAKE_TELEMETRY_GOVERNOR_URL)?),
    )
    .await?;
    let mut sample_lease_events =
        lease_events.filter(|event| futures::future::ready(is_sample_lease_event(event)));

    // Connecting starts battery-manager, which then launches its configured governors.
    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let _ = battery_mgr.get_battery_info().await?;

    // The lease of a later sample may be taken before the fake reports this one as dropped, so
    // only the first event is certain to be this lease's.
    let acquired = LeaseEvent::Acquired(SAMPLE_LEASE_NAME.to_string());
    let dropped = LeaseEvent::Dropped(SAMPLE_LEASE_NAME.to_string());
    assert_eq!(sample_lease_events.next().await, Some(acquired));
    assert!(sample_lease_events.any(|event| futures::future::ready(event == dropped)).await);
    Ok(())
}

/// Expects the next two lease events to be a `"battery_manager_sample"` wake lease that
/// battery-manager acquired for a software timer sample and released without handing it on.
async fn expect_sample_lease_released(lease_events: &mut mpsc::UnboundedReceiver<LeaseEvent>) {
    assert_eq!(
        lease_events.next().await,
        Some(LeaseEvent::Acquired(SAMPLE_LEASE_NAME.to_string()))
    );
    assert_eq!(lease_events.next().await, Some(LeaseEvent::Dropped(SAMPLE_LEASE_NAME.to_string())));
}

/// Returns the battery info that battery-manager holds, which is the one it sends to a new
/// watcher. `GetBatteryInfo` does not show it, as it reads the battery driver for the telemetry
/// it returns.
async fn cached_battery_info(
    battery_mgr: &fpower::BatteryManagerProxy,
) -> Result<fpower::BatteryInfo> {
    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;
    let (info, _) = wait_for_matching_battery_info(&mut watcher_stream, |_| true).await?;
    Ok(info)
}

/// Verifies that battery-manager polls `Battery::GetStatus` with a 47-second non-waking software
/// timer while awake, holding a `"battery_manager_sample"` wake lease for each poll. A poll that
/// changes nothing user-visible updates cached telemetry and releases the lease, and one that
/// does forwards it to `BatteryInfoWatcher`. Also verifies that battery-manager
/// pauses the software timer across `SuspendBlocker::BeforeSuspend`, and immediately polls the
/// battery on `SuspendBlocker::AfterResume` while holding a `"battery_manager_resume"` wake lease
/// (dropping it when nothing user-visible changed and forwarding it to `BatteryInfoWatcher` when
/// a user-visible field changed).
///
/// The pause is tested because the timer comes due during a suspend that lasts longer than its
/// interval. Without the pause it would fire on resume next to the resume poll, and the battery
/// would be read twice at the same moment.
#[fuchsia::test]
async fn test_periodic_software_timer_and_resume_poll() -> Result<()> {
    let (alarm_tx, mut alarm_rx) = mpsc::unbounded();
    let (suspend_blocker_tx, mut suspend_blocker_rx) = mpsc::unbounded();
    let (realm, mut lease_events) = setup_realm_with_wake_alarms(
        FidlRouteMode::NewOnly,
        true,
        alarm_tx,
        Some(suspend_blocker_tx),
    )
    .await?;

    // The fake clock runs at the speed of real time until it is paused, and battery-manager's
    // 47s timer starts with the first battery status. The clock is paused before
    // battery-manager starts, so that a slow start cannot let the timer take a sample, which
    // would add the events of its wake lease to the ones expected below.
    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let service = fuchsia_component::client::Service::open_from_dir(
        realm.root.get_exposed_dir(),
        ftest_battery::ServiceMarker,
    )?;
    let control = service.watch_for_any().await?.connect_to_control()?;

    let (watcher_client, watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (info, mut watcher_stream) = wait_for_battery_info(watcher_stream).await?;
    assert_default_battery_info(&info);

    let suspend_blocker = suspend_blocker_rx
        .next()
        .await
        .ok_or_else(|| anyhow::anyhow!("suspend_blocker_rx ended without registration"))?;

    // Drain the initial startup lease events ("battery_manager" acquire/drop).
    let startup_events = collect_lease_events(&mut lease_events, 2).await?;
    assert!(startup_events.contains(&LeaseEvent::Acquired("battery_manager".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Dropped("battery_manager".to_string())));

    // 1. Advance 1000s. The software timer is due and polls `Battery::GetStatus` under a
    //    `"battery_manager_sample"` wake lease, which it releases since nothing changed. Then
    //    transition to discharging at 2% (raw 4.0% -> scaled 2.0%).
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(1000).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {e:?}"))?;
    expect_sample_lease_released(&mut lease_events).await;
    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(4.0),
            current_ua: Some(REFRESHED_DISCHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;
    let (info_2pct, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.level_percent == Some(2.0)
            && info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;
    assert_eq!(info_2pct.level_percent, Some(2.0));
    assert!(alarm_rx.try_recv().is_err(), "Internal sampler must not arm WakeAlarms");

    // 2. Update `voltage_uv` on the battery driver (which is not in `supported_options.interest`,
    //    so `Battery::Watch` does not fire) and advance 47s. The non-waking software timer polls
    //    `Battery::GetStatus` under a `"battery_manager_sample"` wake lease, updates
    //    `cached_battery_info` without notifying watchers, and releases the lease.
    const SAMPLED_VOLTAGE_MV: u32 = 3500;
    control
        .set_battery_status(&fbattery::Status {
            voltage_uv: Some(SAMPLED_VOLTAGE_MV * 1000),
            ..Default::default()
        })
        .await?;
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(47).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {e:?}"))?;
    expect_sample_lease_released(&mut lease_events).await;
    assert_eq!(
        cached_battery_info(&battery_mgr).await?.present_voltage_mv,
        Some(SAMPLED_VOLTAGE_MV)
    );

    // Update `current_ua` to 0 (also not in `supported_options.interest`, while changing inferred
    // `charge_status` to `NotCharging`) and advance another 47s so the software timer notifies
    // `BatteryInfoWatcher` with both the previously sampled voltage, the new charge status, and
    // the sample's `"battery_manager_sample"` wake lease.
    control
        .set_battery_status(&fbattery::Status { current_ua: Some(0), ..Default::default() })
        .await?;
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(47).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {e:?}"))?;

    assert_eq!(
        lease_events.next().await,
        Some(LeaseEvent::Acquired(SAMPLE_LEASE_NAME.to_string()))
    );
    let (sampled_info, sampled_wake_lease) =
        wait_for_matching_battery_info(&mut watcher_stream, |info| {
            info.charge_status == Some(fpower::ChargeStatus::NotCharging)
        })
        .await?;
    assert_eq!(sampled_info.level_percent, Some(2.0));
    assert_eq!(sampled_info.present_voltage_mv, Some(SAMPLED_VOLTAGE_MV));
    let sampled_wake_lease = sampled_wake_lease
        .expect("Software timer sample with user-visible change must carry a wake lease");
    drop(sampled_wake_lease);
    assert_eq!(lease_events.next().await, Some(LeaseEvent::Dropped(SAMPLE_LEASE_NAME.to_string())));

    // 3. Suspend the system (`BeforeSuspend`). Advancing the clock by 100s (> 47s) while
    //    suspended must NOT trigger a software timer poll. A poll would take a
    //    `"battery_manager_sample"` wake lease and then store the new voltage, so no wake lease
    //    event may follow the advance, and the stored voltage must be the old one. The wake
    //    lease is checked first: a poll that has started has not stored the voltage yet, so the
    //    voltage check alone passes even if the timer wrongly runs.
    suspend_blocker.before_suspend().await?;
    const RESUMED_VOLTAGE_MV: u32 = 3400;
    control
        .set_battery_status(&fbattery::Status {
            voltage_uv: Some(RESUMED_VOLTAGE_MV * 1000),
            ..Default::default()
        })
        .await?;
    fake_clock_control
        .advance(&ftesting::Increment::Determined(
            zx::MonotonicDuration::from_seconds(100).into_nanos(),
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {e:?}"))?;
    expect_no_lease_event(&mut lease_events).await;
    assert_eq!(
        cached_battery_info(&battery_mgr).await?.present_voltage_mv,
        Some(SAMPLED_VOLTAGE_MV),
        "Software timer must remain paused while suspended"
    );

    // 4. Resume the system (`AfterResume`) when only `voltage_uv` changed: battery-manager
    //    acquires `"battery_manager_resume"`, polls `Battery::GetStatus`, updates cached
    //    telemetry, and immediately drops the wake lease without notifying watchers.
    suspend_blocker.after_resume().await?;
    assert_eq!(
        lease_events.next().await,
        Some(LeaseEvent::Acquired(RESUME_LEASE_NAME.to_string()))
    );
    assert_eq!(lease_events.next().await, Some(LeaseEvent::Dropped(RESUME_LEASE_NAME.to_string())));
    assert_eq!(
        cached_battery_info(&battery_mgr).await?.present_voltage_mv,
        Some(RESUMED_VOLTAGE_MV)
    );

    // 5. Suspend and resume again after a user-visible change (`current_ua` negative ->
    //    `ChargeStatus::Discharging`): battery-manager polls on resume and forwards the
    //    `"battery_manager_resume"` wake lease to `BatteryInfoWatcher`.
    suspend_blocker.before_suspend().await?;
    control
        .set_battery_status(&fbattery::Status {
            current_ua: Some(REFRESHED_DISCHARGING_CURRENT_UA),
            ..Default::default()
        })
        .await?;
    suspend_blocker.after_resume().await?;
    assert_eq!(
        lease_events.next().await,
        Some(LeaseEvent::Acquired(RESUME_LEASE_NAME.to_string()))
    );

    let (resumed_info, resumed_wake_lease) =
        wait_for_matching_battery_info(&mut watcher_stream, |info| {
            info.charge_status == Some(fpower::ChargeStatus::Discharging)
        })
        .await?;
    assert_eq!(resumed_info.present_voltage_mv, Some(RESUMED_VOLTAGE_MV));
    let resumed_wake_lease =
        resumed_wake_lease.expect("Resume poll with user-visible change must forward wake lease");
    drop(resumed_wake_lease);
    assert_eq!(lease_events.next().await, Some(LeaseEvent::Dropped(RESUME_LEASE_NAME.to_string())));
    assert!(alarm_rx.try_recv().is_err(), "Internal sampler must never arm WakeAlarms");

    Ok(())
}

fn wait_request(
    name: &str,
    condition: fpower::PowerSourceCondition,
    deadline: Option<zx::BootInstant>,
) -> fpower::PowerSourceWaiterWaitForPowerSourceRequest {
    fpower::PowerSourceWaiterWaitForPowerSourceRequest {
        name: Some(name.to_string()),
        condition: Some(condition),
        deadline,
        ..Default::default()
    }
}

async fn advance_fake_clock(
    fake_clock_control: &ftesting::FakeClockControlProxy,
    duration: zx::MonotonicDuration,
) -> Result<()> {
    fake_clock_control
        .advance(&ftesting::Increment::Determined(duration.into_nanos()))
        .await?
        .map_err(|e| anyhow::anyhow!("failed to advance fake clock: {e:?}"))
}

/// Verifies the full Fxfs maintenance client lifecycle using
/// `PowerSourceWaiter.WaitForPowerSource` with non-waking boot-clock timers:
/// 1. Call `WaitForPowerSource("fxfs-trim", EXTERNAL_POWER, Some(deadline))` while off charger:
///    plug/unplug before `deadline` cancels the timer and stays pending, passing `deadline` while
///    off charger stays pending without arming `WakeAlarms`, and plugging in after `deadline`
///    resolves immediately with a present `"fxfs-trim"` wake lease.
/// 2. Call `WaitForPowerSource("fxfs-trim", BATTERY, None)` while holding `wake_lease` on charger:
///    remains pending while on charger, and resolves with an absent `wake_lease` on unplug so the
///    client can pause work and drop `wake_lease`.
/// 3. Call `WaitForPowerSource("fxfs-trim", EXTERNAL_POWER, None)` while paused off charger:
///    resolves with a present `wake_lease` as soon as external power is reconnected.
/// 4. Re-register `WaitForPowerSource("fxfs-trim", EXTERNAL_POWER, Some(deadline_24h))` while on
///    charger for the next cycle: advancing the boot clock by 24h resolves with a present
///    `"fxfs-trim"` wake lease without arming `WakeAlarms`.
#[fuchsia::test]
async fn test_wait_for_power_source_lifecycle() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (alarm_tx, mut alarm_rx) = mpsc::unbounded();
    let (realm, lease_events) = setup_realm_with_charger_and_wake_alarms(
        FidlRouteMode::NewOnly,
        true,
        Some(fake_charger.clone()),
        alarm_tx,
    )
    .await?;
    let mut lease_events = without_sample_lease_events(lease_events);

    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let waiter: fpower::PowerSourceWaiterProxy = realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;

    let startup_events =
        collect_lease_events(&mut lease_events, STARTUP_WITH_CHARGER_LEASE_EVENT_COUNT).await?;
    assert!(startup_events.contains(&LeaseEvent::Acquired("battery_manager".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Dropped("battery_manager".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Acquired("battery_manager_charger".to_string())));
    assert!(startup_events.contains(&LeaseEvent::Dropped("battery_manager_charger".to_string())));

    // Transition to off-charger before calling `WaitForPowerSource`.
    fake_charger.set_status(fcharger::Status {
        online: Some(false),
        operating_mode: Some(fcharger::OperatingMode::Discharging),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;

    let t0 = initial_info.timestamp.expect("timestamp missing from initial info");
    let deadline = zx::BootInstant::from_nanos(t0) + zx::BootDuration::from_hours(1);

    // Step 1: Call `WaitForPowerSource("fxfs-trim", EXTERNAL_POWER, Some(deadline))` while off
    // charger.
    let mut wait_on_charger = waiter.wait_for_power_source(&wait_request(
        "fxfs-trim",
        fpower::PowerSourceCondition::ExternalPower,
        Some(deadline),
    ));
    assert!(futures::poll!(&mut wait_on_charger).is_pending());

    // Plug in for 30 minutes and unplug before `deadline`; `wait_on_charger` must remain pending
    // and cancel its timer on unplug.
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;
    advance_fake_clock(&fake_clock_control, zx::MonotonicDuration::from_minutes(30)).await?;
    assert!(futures::poll!(&mut wait_on_charger).is_pending());

    fake_charger.set_status(fcharger::Status {
        online: Some(false),
        operating_mode: Some(fcharger::OperatingMode::Discharging),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;
    assert!(futures::poll!(&mut wait_on_charger).is_pending());

    // Advance past `deadline` while off charger: `wait_on_charger` must remain pending until
    // external power is connected.
    advance_fake_clock(&fake_clock_control, zx::MonotonicDuration::from_hours(1)).await?;
    assert!(futures::poll!(&mut wait_on_charger).is_pending());

    // Plug in the charger after the deadline has elapsed -> Call 1 resolves immediately with a
    // present wake lease.
    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Usb),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;

    let wake_lease = wait_on_charger
        .await?
        .map_err(|e| anyhow::anyhow!("WaitForPowerSource failed: {e:?}"))?
        .wake_lease
        .expect("expected attributed wake lease when on external power");

    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Acquired("fxfs-trim".to_string())
    );

    // Step 2: While holding `wake_lease` and running trim, call
    // `WaitForPowerSource("fxfs-trim", BATTERY, None)` to wait for charger unplug.
    let mut wait_off_charger = waiter.wait_for_power_source(&wait_request(
        "fxfs-trim",
        fpower::PowerSourceCondition::Battery,
        None,
    ));
    assert!(futures::poll!(&mut wait_off_charger).is_pending());

    // Unplugging the charger resolves `wait_off_charger` with an absent wake lease so the client
    // can pause its background work and drop its wake lease before suspend.
    fake_charger.set_status(fcharger::Status {
        online: Some(false),
        operating_mode: Some(fcharger::OperatingMode::Discharging),
        charge_phase: Some(fcharger::ChargePhase::None),
        ..Default::default()
    });
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Discharging)
    })
    .await?;

    let unplug_resp = wait_off_charger
        .await?
        .map_err(|e| anyhow::anyhow!("WaitForPowerSource(BATTERY) failed: {e:?}"))?;
    assert!(unplug_resp.wake_lease.is_none());

    // Client pauses work and drops its `"fxfs-trim"` wake lease token.
    drop(wake_lease);
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Dropped("fxfs-trim".to_string())
    );

    // Step 3: While paused off charger, client calls
    // `WaitForPowerSource("fxfs-trim", EXTERNAL_POWER, None)` to resume as soon as external power
    // is reconnected.
    let mut wait_reconnect = waiter.wait_for_power_source(&wait_request(
        "fxfs-trim",
        fpower::PowerSourceCondition::ExternalPower,
        None,
    ));
    assert!(futures::poll!(&mut wait_reconnect).is_pending());

    fake_charger.set_status(fcharger::Status {
        online: Some(true),
        source_type: Some(fcharger::SourceType::Ac),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        charge_phase: Some(fcharger::ChargePhase::Fast),
        ..Default::default()
    });
    wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;

    let wake_lease2 = wait_reconnect
        .await?
        .map_err(|e| anyhow::anyhow!("WaitForPowerSource reconnect failed: {e:?}"))?
        .wake_lease
        .expect("expected attributed wake lease on charger reconnect");
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Acquired("fxfs-trim".to_string())
    );

    drop(wake_lease2);
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Dropped("fxfs-trim".to_string())
    );
    assert!(futures::poll!(lease_events.next()).is_pending());

    // Step 4: Trim finishes while still on charger -> client schedules the next 24h cycle.
    drop(watcher_stream);
    let now_before_cycle =
        battery_mgr.get_battery_info().await?.timestamp.expect("timestamp missing");
    let deadline_24h =
        zx::BootInstant::from_nanos(now_before_cycle) + zx::BootDuration::from_hours(24);
    let mut wait_next_cycle = waiter.wait_for_power_source(&wait_request(
        "fxfs-trim",
        fpower::PowerSourceCondition::ExternalPower,
        Some(deadline_24h),
    ));
    assert!(futures::poll!(&mut wait_next_cycle).is_pending());

    advance_fake_clock(&fake_clock_control, zx::MonotonicDuration::from_hours(24)).await?;
    let wake_lease3 = wait_next_cycle
        .await?
        .map_err(|e| anyhow::anyhow!("WaitForPowerSource 24h cycle failed: {e:?}"))?
        .wake_lease
        .expect("expected attributed wake lease at 24h deadline");
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Acquired("fxfs-trim".to_string())
    );

    drop(wake_lease3);
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Dropped("fxfs-trim".to_string())
    );
    assert!(alarm_rx.try_recv().is_err(), "PowerSourceWaiter must never arm WakeAlarms");

    Ok(())
}

/// Verifies `PowerSourceWaiter.WaitForPowerSource` immediate completion, per-connection isolation
/// (even when two connections reuse the same attribution name), disconnect timer cancellation,
/// concurrent-call rejection (`WaitError.ALREADY_WAITING`), and argument validation
/// (`WaitError.INVALID_ARGS`) over the real component boundary.
#[fuchsia::test]
async fn test_wait_for_power_source_multi_client_and_validation() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (alarm_tx, mut alarm_rx) = mpsc::unbounded();
    let (realm, lease_events) = setup_realm_with_charger_and_wake_alarms(
        FidlRouteMode::NewOnly,
        true,
        Some(fake_charger.clone()),
        alarm_tx,
    )
    .await?;
    let mut lease_events = without_sample_lease_events(lease_events);

    let fake_clock_control =
        realm.root.connect_to_protocol_at_exposed_dir::<ftesting::FakeClockControlProxy>()?;
    fake_clock_control.pause().await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let waiter1: fpower::PowerSourceWaiterProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let waiter2: fpower::PowerSourceWaiterProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;

    let (initial_info, _) = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
            && info.charge_status == Some(fpower::ChargeStatus::Charging)
    })
    .await?;
    drop(watcher_stream);
    let _startup_events =
        collect_lease_events(&mut lease_events, STARTUP_WITH_CHARGER_LEASE_EVENT_COUNT).await?;

    let t0 = initial_info.timestamp.expect("timestamp missing from initial info");
    let deadline_1h = zx::BootInstant::from_nanos(t0) + zx::BootDuration::from_hours(1);
    let deadline_2h = zx::BootInstant::from_nanos(t0) + zx::BootDuration::from_hours(2);
    let deadline_3h = zx::BootInstant::from_nanos(t0) + zx::BootDuration::from_hours(3);

    // 1. Immediate completion: already on external power with omitted `deadline` resolves
    //    immediately.
    let immediate_lease = waiter1
        .wait_for_power_source(&wait_request(
            "fxfs-trim",
            fpower::PowerSourceCondition::ExternalPower,
            None,
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("immediate WaitForPowerSource failed: {e:?}"))?
        .wake_lease
        .expect("immediate WaitForPowerSource should return wake lease");
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Acquired("fxfs-trim".to_string())
    );
    drop(immediate_lease);
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Dropped("fxfs-trim".to_string())
    );

    // 2. Per-connection isolation + disconnect cancellation: two independent connections using the
    //    same attribution name (`"fxfs-trim"`) wait on distinct deadlines without interfering.
    let mut wait2 = waiter2.wait_for_power_source(&wait_request(
        "fxfs-trim",
        fpower::PowerSourceCondition::ExternalPower,
        Some(deadline_2h),
    ));
    // Synchronize on `waiter2` before sending `wait1` so `wait2`'s `EvaluateWaiter` is queued
    // ahead of `wait1`'s in the FIFO worker; once `wait1` completes below, `wait2`'s timer is
    // guaranteed to have been armed before `waiter2` is dropped.
    assert_eq!(
        waiter2
            .wait_for_power_source(&wait_request(
                "fxfs-trim",
                fpower::PowerSourceCondition::ExternalPower,
                None,
            ))
            .await?,
        Err(fpower::WaitError::AlreadyWaiting)
    );
    let mut wait1 = waiter1.wait_for_power_source(&wait_request(
        "fxfs-trim",
        fpower::PowerSourceCondition::ExternalPower,
        Some(deadline_1h),
    ));
    assert!(futures::poll!(&mut wait1).is_pending());
    assert!(futures::poll!(&mut wait2).is_pending());

    advance_fake_clock(&fake_clock_control, zx::MonotonicDuration::from_hours(1)).await?;
    let lease1 = wait1
        .await?
        .map_err(|e| anyhow::anyhow!("wait1 failed: {e:?}"))?
        .wake_lease
        .expect("wait1 should resolve with wake lease");
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Acquired("fxfs-trim".to_string())
    );
    assert!(futures::poll!(&mut wait2).is_pending());

    drop(lease1);
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Dropped("fxfs-trim".to_string())
    );

    // Closing connection 2 before its deadline cancels its software timer so no wake lease is
    // acquired when the clock passes `deadline_2h`. This is verified causally in step 3 below:
    // `active_wait` uses a distinct attribution name, so observing `"fxfs-trim-active"` as the
    // next `fake_sag` lease event proves canceled `wait2` never acquired `"fxfs-trim"`.
    drop(wait2);
    drop(waiter2);
    advance_fake_clock(&fake_clock_control, zx::MonotonicDuration::from_hours(1)).await?;

    // 3. Concurrent call on the same connection returns `WaitError.ALREADY_WAITING` without
    //    disturbing or canceling the active wait.
    let mut active_wait = waiter1.wait_for_power_source(&wait_request(
        "fxfs-trim-active",
        fpower::PowerSourceCondition::ExternalPower,
        Some(deadline_3h),
    ));
    assert!(futures::poll!(&mut active_wait).is_pending());

    let duplicate_res = waiter1
        .wait_for_power_source(&wait_request(
            "fxfs-trim-active",
            fpower::PowerSourceCondition::ExternalPower,
            None,
        ))
        .await?;
    assert_eq!(duplicate_res, Err(fpower::WaitError::AlreadyWaiting));
    assert!(futures::poll!(&mut active_wait).is_pending());

    advance_fake_clock(&fake_clock_control, zx::MonotonicDuration::from_hours(1)).await?;
    let active_lease = active_wait
        .await?
        .map_err(|e| anyhow::anyhow!("active_wait failed: {e:?}"))?
        .wake_lease
        .expect("active_wait should still resolve after duplicate rejection");
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Acquired("fxfs-trim-active".to_string())
    );
    drop(active_lease);
    assert_eq!(
        lease_events.next().await.ok_or_else(|| anyhow::anyhow!("lease_events ended"))?,
        LeaseEvent::Dropped("fxfs-trim-active".to_string())
    );

    // 4. Argument validation returns `WaitError.INVALID_ARGS` without closing the channel.
    let empty_name_res = waiter1
        .wait_for_power_source(&wait_request(
            "",
            fpower::PowerSourceCondition::ExternalPower,
            Some(deadline_3h),
        ))
        .await?;
    assert_eq!(empty_name_res, Err(fpower::WaitError::InvalidArgs));

    let missing_name_res = waiter1
        .wait_for_power_source(&fpower::PowerSourceWaiterWaitForPowerSourceRequest {
            condition: Some(fpower::PowerSourceCondition::ExternalPower),
            deadline: Some(deadline_3h),
            ..Default::default()
        })
        .await?;
    assert_eq!(missing_name_res, Err(fpower::WaitError::InvalidArgs));

    let missing_condition_res = waiter1
        .wait_for_power_source(&fpower::PowerSourceWaiterWaitForPowerSourceRequest {
            name: Some("fxfs-trim".to_string()),
            deadline: Some(deadline_3h),
            ..Default::default()
        })
        .await?;
    assert_eq!(missing_condition_res, Err(fpower::WaitError::InvalidArgs));

    let unknown_condition_res = waiter1
        .wait_for_power_source(&fpower::PowerSourceWaiterWaitForPowerSourceRequest {
            name: Some("fxfs-trim".to_string()),
            condition: Some(fpower::PowerSourceCondition::unknown()),
            deadline: Some(deadline_3h),
            ..Default::default()
        })
        .await?;
    assert_eq!(unknown_condition_res, Err(fpower::WaitError::InvalidArgs));

    assert!(alarm_rx.try_recv().is_err(), "PowerSourceWaiter must never arm WakeAlarms");

    Ok(())
}

/// Verifies that when system suspension is disabled (`suspend_enabled = false`),
/// `PowerSourceWaiter.WaitForPowerSource(EXTERNAL_POWER)` succeeds with an absent `wake_lease`
/// rather than failing with `WaitError.WAKE_LEASE_UNAVAILABLE`.
#[fuchsia::test]
async fn test_wait_for_power_source_suspend_disabled_returns_absent_lease() -> Result<()> {
    let fake_charger = FakeCharger::default_usb_charging();
    let (alarm_tx, mut alarm_rx) = mpsc::unbounded();
    let (realm, _lease_events) = setup_realm_with_charger_and_wake_alarms(
        FidlRouteMode::NewOnly,
        false,
        Some(fake_charger),
        alarm_tx,
    )
    .await?;

    let battery_mgr: fpower::BatteryManagerProxy =
        realm.root.connect_to_protocol_at_exposed_dir()?;
    let waiter: fpower::PowerSourceWaiterProxy = realm.root.connect_to_protocol_at_exposed_dir()?;

    let (watcher_client, mut watcher_stream) =
        fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
    battery_mgr.watch(watcher_client)?;
    let _ = wait_for_matching_battery_info(&mut watcher_stream, |info| {
        info.status == Some(fpower::BatteryStatus::Ok)
            && info.charge_source == Some(fpower::ChargeSource::Usb)
    })
    .await?;
    drop(watcher_stream);

    let resp = waiter
        .wait_for_power_source(&wait_request(
            "fxfs-trim",
            fpower::PowerSourceCondition::ExternalPower,
            None,
        ))
        .await?
        .map_err(|e| anyhow::anyhow!("WaitForPowerSource failed when suspend disabled: {e:?}"))?;
    assert!(resp.wake_lease.is_none());
    assert!(alarm_rx.try_recv().is_err(), "PowerSourceWaiter must never arm WakeAlarms");

    Ok(())
}

/// Verifies that `battery_manager` publishes `power_observability_state_recorders` histories for
/// both per-governor (`arbiter_vote_<voter>_<field>`) and effective (`arbiter_effective_<field>`)
/// charge limits across governor vote transitions.
#[fuchsia::test]
async fn test_arbiter_state_recorders_track_governor_votes() -> Result<()> {
    let env = GovernorTestRealm::start_with_url(FAKE_TELEMETRY_GOVERNOR_URL).await?;
    let control = env.battery_control().await?;

    let initial_fcc = charge_current_limit_ua_for_level(ftest_battery::DEFAULT_LEVEL_PERCENT);
    env.fake_charger
        .wait_for_controls_matching(|c| c.charge_current_limit_ua == Some(initial_fcc))
        .await;

    control
        .set_battery_status(&fbattery::Status {
            level_percent: Some(TELEMETRY_UPDATED_LEVEL_PERCENT),
            ..Default::default()
        })
        .await?;

    let initial_limit = i64::from(initial_fcc);
    let updated_limit =
        i64::from(charge_current_limit_ua_for_level(TELEMETRY_UPDATED_LEVEL_PERCENT));
    let voter_recorder_name =
        format!("arbiter_vote_{FAKE_TELEMETRY_GOVERNOR_NAME}_charge_current_limit_ua");
    let recorder = |name: &str| {
        tree_assertion!(var name: contains {
            metadata: contains {
                name: name.to_owned(),
                type: "numeric",
                units: "uA",
            },
            history: contains {
                current_size: 2u64,
                shards: contains {
                    "0": {
                        times: AnyProperty,
                        values: vec![initial_limit, updated_limit],
                    },
                },
            },
        })
    };
    let assertion = tree_assertion!(root: contains {
        power_observability_state_recorders: contains {
            recorder(&voter_recorder_name),
            recorder("arbiter_effective_charge_current_limit_ua"),
        },
    });
    wait_for_inspect_match(&battery_manager_moniker(&env.realm), &assertion).await
}
