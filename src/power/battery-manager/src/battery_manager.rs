// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::BatteryInfoSource;
use crate::battery_info_recorders::{
    BatteryInfoRecorders, ChargerInspectSnapshot, FaultRecoveryEvent, RecorderConfig,
};
use crate::cache::{
    Cache, CachedStatus, Overtaken, Sample, SampleChange, SampleOutcome, StatusFields,
    Subscription, duplicate_lease,
};
use crate::polisher::{LevelChecker, Polisher};
use anyhow::{Context as _, Error, anyhow};
use fidl::endpoints::{ControlHandle as _, Proxy, Responder as _};
use fidl_fuchsia_hardware_power_battery as fbattery;
use fidl_fuchsia_hardware_power_charger as fcharger;
use fidl_fuchsia_power_battery as fpower;
use fidl_fuchsia_power_system as fsystem;
use fuchsia_async as fasync;
use futures::channel::mpsc;
use futures::{StreamExt, TryStreamExt, stream};
use log::{debug, error, info, warn};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use zx;

/// Watch options battery-manager configures on the battery driver.
fn battery_watch_options() -> fbattery::WatchOptions {
    fbattery::WatchOptions {
        // Omitting `interest` defaults to receiving change notifications on any field change.
        wake_on: Some(fbattery::Status {
            present: Some(true),
            level_percent: Some(0.0),
            remaining_capacity_uah: Some(0),
            full_charge_capacity_uah: Some(0),
            health: Some(fbattery::HealthStatus::Good),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Charger status fields that describe how the device is supplied. Changes to them move the
/// battery current, so the battery is re-read before they are published.
fn charger_supply_fields() -> fcharger::Status {
    fcharger::Status {
        online: Some(true),
        operating_mode: Some(fcharger::OperatingMode::Charging),
        source_type: Some(fcharger::SourceType::Usb),
        ..Default::default()
    }
}

/// Watch options battery-manager configures on the charger driver: changes in the charger status
/// fields relevant to battery and power management.
fn charger_watch_options() -> fcharger::WatchOptions {
    let interest = fcharger::Status {
        charge_phase: Some(fcharger::ChargePhase::None),
        ..charger_supply_fields()
    };
    fcharger::WatchOptions {
        interest: Some(interest.clone()),
        wake_on: Some(interest),
        ..Default::default()
    }
}

fn cached_to_battery_info(
    cached: CachedStatus<'_>,
    full_soc_threshold_percent: u8,
) -> fpower::BatteryInfo {
    let mut info = match cached.battery {
        Some(battery) => battery_status_to_battery_info(battery),
        None => fpower::BatteryInfo {
            status: Some(fpower::BatteryStatus::NotAvailable),
            charge_status: Some(fpower::ChargeStatus::Unknown),
            charge_source: Some(fpower::ChargeSource::Unknown),
            timestamp: Some(zx::BootInstant::get().into_nanos()),
            ..Default::default()
        },
    };

    if let Some(charger) = cached.charger {
        let (charge_source, charge_status) =
            resolve_charger_state(charger, info.level_percent, full_soc_threshold_percent);
        info.charge_source = Some(charge_source);
        info.charge_status = Some(charge_status);
    }

    if cached.battery_spec.is_some() || cached.charger_spec.is_some() {
        info.battery_spec = Some(fpower::BatterySpec {
            design_capacity_uah: cached
                .battery_spec
                .and_then(|s| s.design_capacity_uah)
                .map(|v| v.try_into().unwrap_or(i32::MAX)),
            max_charging_current_ua: cached
                .charger_spec
                .and_then(|s| s.max_charge_current_ua)
                .map(|v| v.try_into().unwrap_or(i32::MAX)),
            max_charging_voltage_uv: cached
                .charger_spec
                .and_then(|s| s.max_charge_voltage_uv)
                .map(|v| v.try_into().unwrap_or(i32::MAX)),
            ..Default::default()
        });
    }

    info
}

/// An event from one of the driver watch loops, destined for `BatteryManager::apply_update`.
///
/// The watch loops are independent tasks, so they never touch cached state themselves; they
/// describe what happened and let a single consumer serialize the state change and the
/// resulting publish.
pub(crate) enum DriverUpdate {
    /// The battery driver became available. Carries its static spec, what battery-manager's watch
    /// on it delivers, and a proxy the consumer uses for on-demand reads.
    BatteryConnected {
        spec: Option<fbattery::Spec>,
        subscription: Subscription<fbattery::Status>,
        proxy: fbattery::BatteryProxy,
    },
    /// New telemetry from the battery driver. `sequence` is from
    /// [`Cache::battery_push_arrived`], called when it arrived.
    BatteryStatus { status: fbattery::Status, sequence: u64, wake_lease: Option<zx::EventPair> },
    /// The battery driver went away.
    BatteryGone,
    /// A pre-assembled snapshot from the legacy `fuchsia.power.battery` provider, which reports
    /// `BatteryInfo` directly rather than raw driver telemetry.
    LegacyBatteryInfo { info: fpower::BatteryInfo, wake_lease: Option<zx::EventPair> },
    /// The charger driver became available. Carries its static spec, what battery-manager's
    /// watch on it delivers, and a proxy the consumer uses for on-demand reads and samples.
    ChargerConnected {
        spec: Option<fcharger::Spec>,
        subscription: Subscription<fcharger::Status>,
        proxy: fcharger::ChargerProxy,
    },
    /// New status from the charger driver.
    ChargerStatus { status: fcharger::Status, wake_lease: Option<zx::EventPair> },
    /// The charger driver went away.
    ChargerGone,
    /// Statuses were read from the drivers for a sample: for governors that configured a
    /// `max_interval`, or for battery-manager's own sample interval. They are stored in `Cache`
    /// when the update is applied, in order with the drivers' pushes.
    Sampled(Sample),
    /// The system resumed from suspend (`SuspendBlocker::AfterResume`), so the battery driver
    /// should be sampled immediately before `wake_lease` is released.
    Resumed { wake_lease: Option<zx::EventPair> },
}

struct OnDropUpdate(mpsc::UnboundedSender<DriverUpdate>, Option<DriverUpdate>);
impl Drop for OnDropUpdate {
    fn drop(&mut self) {
        if let Some(update) = self.1.take() {
            let _ = self.0.unbounded_send(update);
        }
    }
}

fn battery_status_to_battery_info(battery: &fbattery::Status) -> fpower::BatteryInfo {
    let is_present = battery.present.unwrap_or_else(|| {
        battery.voltage_uv.is_some()
            || battery.level_percent.is_some()
            || battery.remaining_capacity_uah.is_some()
            || battery.health.is_some()
    });
    let status = Some(match (is_present, battery.health) {
        (false, _) => fpower::BatteryStatus::NotPresent,
        (true, Some(fbattery::HealthStatus::Dead)) => fpower::BatteryStatus::NotAvailable,
        (true, _) => fpower::BatteryStatus::Ok,
    });

    let present_voltage_mv = battery.voltage_uv.map(|v| v / 1000);
    let present_charging_current_ua = battery.current_ua;

    // `fuchsia.hardware.power.battery` deliberately describes only the pack, not the external
    // supply, so when no charger driver telemetry is present, the fallback `charge_source` and
    // `charge_status` are inferred from the pack's net current direction.
    let (charge_source, charge_status) = match battery.current_ua {
        Some(current_ua) if current_ua > 0 => {
            (Some(fpower::ChargeSource::AcAdapter), Some(fpower::ChargeStatus::Charging))
        }
        Some(current_ua) if current_ua < 0 => {
            (Some(fpower::ChargeSource::None), Some(fpower::ChargeStatus::Discharging))
        }
        Some(_) => (Some(fpower::ChargeSource::AcAdapter), Some(fpower::ChargeStatus::NotCharging)),
        None => (None, None),
    };

    const MILLIDEGREES_PER_DEGREE: f32 = 1000.0;
    let temperature_mc = battery
        .temp_celsius
        .filter(|t| t.is_finite())
        .map(|t| (t * MILLIDEGREES_PER_DEGREE).round() as i32);

    // Prefer the hardware-reported `health` when provided (e.g. Sorrel / SW5100), and otherwise
    // synthesize thermal/overvoltage health from pack telemetry (`temp_celsius` / `voltage_uv`)
    // for fuel gauges that do not expose a dedicated health register (e.g. MAX77779 FG).
    let health = battery
        .health
        .map(|health| match health {
            fbattery::HealthStatus::Good => fpower::HealthStatus::Good,
            fbattery::HealthStatus::Cold => fpower::HealthStatus::Cold,
            fbattery::HealthStatus::Cool => fpower::HealthStatus::Cool,
            fbattery::HealthStatus::Warm => fpower::HealthStatus::Warm,
            fbattery::HealthStatus::Hot => fpower::HealthStatus::Hot,
            fbattery::HealthStatus::Dead => fpower::HealthStatus::Dead,
            fbattery::HealthStatus::OverVoltage => fpower::HealthStatus::OverVoltage,
            fbattery::HealthStatus::UnspecifiedFailure => fpower::HealthStatus::UnspecifiedFailure,
            _ => fpower::HealthStatus::Unknown,
        })
        .or_else(|| {
            if present_voltage_mv.is_some_and(|v| v > 4600) {
                Some(fpower::HealthStatus::OverVoltage)
            } else {
                temperature_mc.map(|temp_mc| {
                    if temp_mc < 0 {
                        fpower::HealthStatus::Cold
                    } else if temp_mc < 10_000 {
                        fpower::HealthStatus::Cool
                    } else if temp_mc <= 45_000 {
                        fpower::HealthStatus::Good
                    } else if temp_mc <= 55_000 {
                        fpower::HealthStatus::Warm
                    } else {
                        fpower::HealthStatus::Hot
                    }
                })
            }
        });

    // `time_remaining` is deliberately left unset: `Polisher::calculate_time_to_full` recomputes
    // it on every path from the polished level and the averaged current.
    fpower::BatteryInfo {
        status,
        charge_status,
        charge_source,
        level_percent: battery.level_percent,
        remaining_charge_uah: battery.remaining_capacity_uah,
        full_capacity_uah: battery
            .full_charge_capacity_uah
            .map(|v| v.try_into().unwrap_or(i32::MAX)),
        health,
        temperature_mc,
        present_voltage_mv,
        present_charging_current_ua,
        timestamp: Some(zx::BootInstant::get().into_nanos()),
        ..Default::default()
    }
}

/// Interval at which the battery is sampled while the system is awake. The samples find changes
/// that the battery driver does not push, such as a level that drifts down below 1%.
pub(crate) const BATTERY_SAMPLE_INTERVAL: zx::BootDuration = zx::BootDuration::from_seconds(47);

/// Whether battery-manager should poll the battery driver at [`BATTERY_SAMPLE_INTERVAL`] while
/// awake.
///
/// Polling stays armed across `100% -> 0%` while the battery is present and either charging or
/// above `0%` polished SOC, and disarms once discharging reaches `0%` SOC.
fn needs_battery_sampling(info: &fpower::BatteryInfo) -> bool {
    if info.status != Some(fpower::BatteryStatus::Ok) {
        return false;
    }
    let is_charging = matches!(
        info.charge_status,
        Some(fpower::ChargeStatus::Charging | fpower::ChargeStatus::Full)
    );
    let polished_above_zero = info.level_percent.is_some_and(|level| level > 0.0);
    is_charging || polished_above_zero
}

/// Whether `info` differs from `previous` in a field that `BatteryInfo` watchers act on, as opposed
/// to telemetry such as voltage and current that changes with every sample.
fn has_user_visible_change(previous: &fpower::BatteryInfo, info: &fpower::BatteryInfo) -> bool {
    previous.status != info.status
        || previous.charge_status != info.charge_status
        || previous.charge_source != info.charge_source
        || previous.level_percent != info.level_percent
        || previous.level_status != info.level_status
        || previous.health != info.health
        || previous.battery_spec != info.battery_spec
}

/// Resolves `(ChargeSource, ChargeStatus)` from charger telemetry and the raw battery level.
///
/// The charger is the authority on whether external power is attached and whether charging has
/// terminated, so `Full` is only reported while the charger is online and reports
/// `ChargePhase::Done` at or above `full_soc_threshold_percent`. Termination only means the charger
/// reached its programmed float voltage and termination current, which can happen well below a full
/// pack (e.g. an intermediate step-charging tier or a charge limit); reporting `Full` there would
/// splice the UI level to 100%, so termination below `full_soc_threshold_percent` resolves to
/// `NotCharging` instead. Losing input power always resolves to `Discharging`.
fn resolve_charger_state(
    charger: &fcharger::Status,
    level_percent: Option<f32>,
    full_soc_threshold_percent: u8,
) -> (fpower::ChargeSource, fpower::ChargeStatus) {
    if !charger.online.unwrap_or(false)
        || matches!(
            charger.operating_mode,
            Some(fcharger::OperatingMode::Discharging | fcharger::OperatingMode::Otg)
        )
    {
        return (fpower::ChargeSource::None, fpower::ChargeStatus::Discharging);
    }

    let source = match charger.source_type {
        Some(fcharger::SourceType::Ac) => fpower::ChargeSource::AcAdapter,
        Some(fcharger::SourceType::Usb) => fpower::ChargeSource::Usb,
        Some(fcharger::SourceType::Wireless) => fpower::ChargeSource::Wireless,
        _ => fpower::ChargeSource::Unknown,
    };

    let status = if charger.operating_mode == Some(fcharger::OperatingMode::Passthrough) {
        fpower::ChargeStatus::NotCharging
    } else {
        match charger.charge_phase {
            // Without a level to compare against, trust the charger's termination.
            Some(fcharger::ChargePhase::Done)
                if level_percent
                    .is_none_or(|level| level >= f32::from(full_soc_threshold_percent)) =>
            {
                fpower::ChargeStatus::Full
            }
            Some(fcharger::ChargePhase::Done | fcharger::ChargePhase::None) => {
                fpower::ChargeStatus::NotCharging
            }
            _ => fpower::ChargeStatus::Charging,
        }
    };

    (source, status)
}

/// Overlays simulated field overrides onto a real `BatteryInfo` snapshot.
///
/// Fields that are explicitly set (`Some(...)`) in `overrides` replace the corresponding fields in
/// `info`, while `None` fields in `overrides` leave the existing values in `info` untouched so
/// live hardware updates (such as charger plug/unplug events) continue to flow through for
/// non-overridden fields - except that when `overrides.level_percent` is `Some` and
/// `overrides.level_status` is `None`, `info.level_status` is recomputed from the overridden
/// `level_percent` and `info.charge_status`. When the underlying hardware reports no available
/// battery or unknown health, `status` defaults to `Ok` and `health` defaults to `Good` before
/// applying `overrides`.
fn apply_simulated_overrides(info: &mut fpower::BatteryInfo, overrides: &fpower::BatteryInfo) {
    if info.status != Some(fpower::BatteryStatus::Ok) {
        info.status = Some(fpower::BatteryStatus::Ok);
    }
    if matches!(info.health, None | Some(fpower::HealthStatus::Unknown)) {
        info.health = Some(fpower::HealthStatus::Good);
    }

    macro_rules! overlay_fields {
        ($dst:expr, $src:expr, [$($field:ident),+ $(,)?]) => {
            $(
                if let Some(v) = &$src.$field {
                    $dst.$field = Some(v.clone());
                }
            )+
        };
    }

    overlay_fields!(
        info,
        overrides,
        [
            status,
            charge_status,
            charge_source,
            level_percent,
            level_status,
            health,
            time_remaining,
            timestamp,
            present_voltage_mv,
            remaining_charge_uah,
            battery_spec,
            full_capacity_uah,
            temperature_mc,
            present_charging_current_ua,
            average_charging_current_ua,
        ]
    );

    if let (Some(level_percent), None) = (overrides.level_percent, overrides.level_status) {
        info.level_status =
            Some(LevelChecker::determine_level_status(level_percent, info.charge_status));
    }
}

/// Replaces the battery telemetry in `info` with that of `read`, a battery driver status read
/// after the one `info` was built from. The telemetry is the measurements that `info` passes on
/// as the driver reports them, and that change with every read.
///
/// A field is replaced only if `info` holds it and `read` reports it, so that `info` keeps the
/// fields of the status it was built from: a battery that `info` reports as not available gains
/// no telemetry.
fn refresh_battery_telemetry(info: &mut fpower::BatteryInfo, read: &fbattery::Status) {
    let read = battery_status_to_battery_info(read);

    macro_rules! refresh_fields {
        ($($field:ident),+ $(,)?) => {
            $(
                if info.$field.is_some() && read.$field.is_some() {
                    info.$field = read.$field;
                }
            )+
        };
    }

    refresh_fields!(
        present_voltage_mv,
        remaining_charge_uah,
        full_capacity_uah,
        temperature_mc,
        present_charging_current_ua,
    );
}

/// Whether `info` holds any of the telemetry that [`refresh_battery_telemetry`] replaces. If it
/// holds none, a battery driver read changes nothing in it.
fn has_battery_telemetry(info: &fpower::BatteryInfo) -> bool {
    info.present_voltage_mv.is_some()
        || info.remaining_charge_uah.is_some()
        || info.full_capacity_uah.is_some()
        || info.temperature_mc.is_some()
        || info.present_charging_current_ua.is_some()
}

/// How a driver's `Watch` push relates to the status last applied from a sample of that driver.
#[derive(Debug, PartialEq)]
enum PushRepeat {
    /// The push does not repeat a sampled status.
    No,
    /// The push repeats a sampled status and brings watchers nothing new: it is dropped.
    Drop,
    /// The push repeats a sampled status whose notification carried no wake lease, and carries
    /// one itself: it is applied, so that watchers are not left without a lease for the change.
    ForwardLease,
}

/// Raw status of one driver last applied to watchers. A driver's `GetStatus` sample and its
/// `Watch` push can report the same change, and this is used to apply only the first of the two.
#[derive(Default)]
enum AppliedDriver<S> {
    /// No status has been applied: no driver is connected, or it has yet to report one.
    #[default]
    None,
    /// The status was applied, and no `Watch` push that repeats it is expected.
    Applied(S),
    /// `status` was applied from a sample, and the driver's `Watch` push of the same status is
    /// still expected. `leased` is whether the sample's notification carried a wake lease.
    Sampled { status: S, leased: bool },
}

impl<S: Clone + PartialEq> AppliedDriver<S> {
    /// Forgets the applied status. A newly connected driver's pushes repeat no earlier sample.
    fn reset(&mut self) {
        *self = Self::None;
    }

    /// Returns how the driver's `Watch` push of `push_status` relates to the status applied from
    /// a sample, and ends the wait for the sample's repeat. Only the driver's first push after
    /// the sample can be the repeat: a later push of the sampled status is a new report.
    fn take_sampled(&mut self, push_status: &S, push_leased: bool) -> PushRepeat {
        match std::mem::take(self) {
            Self::Sampled { status, leased } => {
                let repeat = if status != *push_status {
                    PushRepeat::No
                } else if leased || !push_leased {
                    PushRepeat::Drop
                } else {
                    PushRepeat::ForwardLease
                };
                *self = Self::Applied(status);
                repeat
            }
            other => {
                *self = other;
                PushRepeat::No
            }
        }
    }

    /// Records `status` as applied to watchers. `sample_leased` is `Some` if a sample applied it:
    /// whether the sample's notification carried a wake lease.
    ///
    /// A sample marks the status it changed. Any update that replaces the marked status clears
    /// the mark: the mark was for the status the sample applied, and a push of the new one is
    /// not a repeat of that sample. An update that leaves the status alone, such as one from
    /// the other driver, keeps the mark, so that the push stays recognizable as a repeat. The
    /// driver's own push has ended the wait in [`Self::take_sampled`].
    fn record(&mut self, status: Option<&S>, sample_leased: Option<bool>) {
        let Some(status) = status else {
            *self = Self::None;
            return;
        };
        let unchanged = match self {
            Self::Applied(applied) | Self::Sampled { status: applied, .. } => applied == status,
            Self::None => false,
        };
        if unchanged {
            return;
        }
        *self = match sample_leased {
            Some(leased) => Self::Sampled { status: status.clone(), leased },
            None => Self::Applied(status.clone()),
        };
    }
}

/// Raw driver statuses last applied to watchers, tracked per driver.
#[derive(Default)]
struct AppliedDriverState {
    battery: AppliedDriver<fbattery::Status>,
    charger: AppliedDriver<fcharger::Status>,
}

/// Whether `info` indicates that the device is connected to an external power source.
fn is_on_charger(info: &fpower::BatteryInfo) -> bool {
    matches!(
        info.charge_source,
        Some(
            fpower::ChargeSource::AcAdapter
                | fpower::ChargeSource::Usb
                | fpower::ChargeSource::Wireless
        )
    )
}

async fn acquire_unmonitored_wake_lease(
    sag: Option<&fsystem::ActivityGovernorProxy>,
    name: &str,
) -> Result<Option<fsystem::LeaseToken>, fpower::WaitError> {
    let Some(sag) = sag else {
        return Ok(None);
    };
    match sag.acquire_unmonitored_wake_lease(name).await {
        Ok(Ok(token)) => Ok(Some(token)),
        Ok(Err(e)) => {
            error!("Failed to acquire unmonitored wake lease for {name}: {e:?}");
            Err(fpower::WaitError::WakeLeaseUnavailable)
        }
        Err(e) => {
            error!("FIDL error acquiring unmonitored wake lease for {name}: {e:?}");
            Err(fpower::WaitError::WakeLeaseUnavailable)
        }
    }
}

/// Prepares the `WaitForPowerSource` response (acquiring an unmonitored SAG wake lease when on
/// charger), clears the connection's `Completing` slot (`conn_id`) from `power_source_watchers`
/// so the client can immediately issue its next wait, and sends the FIDL reply.
async fn complete_power_source_waiter(
    power_source_watchers: &RefCell<BTreeMap<u64, PowerSourceEntry>>,
    sag: Option<&fsystem::ActivityGovernorProxy>,
    conn_id: u64,
    waiter: PowerSourceWaiter,
) {
    let response = if waiter.target_on_charger {
        match acquire_unmonitored_wake_lease(sag, &waiter.name).await {
            Ok(wake_lease) => Ok(fpower::PowerSourceWaiterWaitForPowerSourceResponse {
                wake_lease,
                ..Default::default()
            }),
            Err(e) => Err(e),
        }
    } else {
        Ok(fpower::PowerSourceWaiterWaitForPowerSourceResponse::default())
    };
    power_source_watchers.borrow_mut().remove(&conn_id);
    if let Err(e) = waiter.responder.send(response) {
        warn!("failed to send power source response to {}: {e:?}", waiter.name);
    }
}

fn spawn_deadline_timer(
    sender: &mpsc::UnboundedSender<PowerSourceEvent>,
    conn_id: u64,
    request_id: u64,
    deadline: fasync::BootInstant,
) -> fasync::Task<()> {
    let sender = sender.clone();
    fasync::Task::local(async move {
        fasync::Timer::new(deadline).await;
        let _ = sender.unbounded_send(PowerSourceEvent::EvaluateWaiter { conn_id, request_id });
    })
}

enum EntryEvaluation {
    Keep,
    Remove,
    Ready(PowerSourceWaiter),
}

/// Evaluates one `PowerSourceEntry` against `(on_charger, now)`:
/// - Returns `Remove` for closed connections.
/// - Cancels the timer while the current power source does not match.
/// - Arms a non-waking boot timer when the condition matches and `deadline > now` (reusing any
///   already-armed timer).
/// - Transitions matching waiters whose deadline has elapsed (or was omitted) to `Completing` and
///   returns `Ready(waiter)`.
fn evaluate_power_source_entry(
    conn_id: u64,
    entry: &mut PowerSourceEntry,
    sender: &mpsc::UnboundedSender<PowerSourceEvent>,
    on_charger: bool,
    now: fasync::BootInstant,
) -> EntryEvaluation {
    let PowerSourceEntry::Waiting(client) = entry else {
        return EntryEvaluation::Keep;
    };
    if client.responder.control_handle().is_closed() {
        return EntryEvaluation::Remove;
    }
    if client.target_on_charger != on_charger {
        client.timer_task = None;
        return EntryEvaluation::Keep;
    }
    match client.deadline {
        Some(deadline) if deadline > now => {
            if client.timer_task.is_none() {
                client.timer_task =
                    Some(spawn_deadline_timer(sender, conn_id, client.request_id, deadline));
            }
            EntryEvaluation::Keep
        }
        _ => {
            client.timer_task = None;
            match entry.take_ready() {
                Some(waiter) => EntryEvaluation::Ready(waiter),
                None => EntryEvaluation::Keep,
            }
        }
    }
}

/// Evaluates all pending `PowerSourceWaiter` entries against `(on_charger, now)`.
fn evaluate_power_source_watchers(
    power_source_watchers: &RefCell<BTreeMap<u64, PowerSourceEntry>>,
    sender: &mpsc::UnboundedSender<PowerSourceEvent>,
    on_charger: bool,
) -> Vec<(u64, PowerSourceWaiter)> {
    let now = fasync::BootInstant::now();
    let mut guard = power_source_watchers.borrow_mut();
    let mut to_send = Vec::new();
    guard.retain(|&conn_id, entry| {
        match evaluate_power_source_entry(conn_id, entry, sender, on_charger, now) {
            EntryEvaluation::Keep => true,
            EntryEvaluation::Remove => false,
            EntryEvaluation::Ready(waiter) => {
                to_send.push((conn_id, waiter));
                true
            }
        }
    });
    to_send
}

/// Per-connection pending request state for `PowerSourceWaiter.WaitForPowerSource`.
struct PowerSourceWaiter {
    request_id: u64,
    name: String,
    /// Target external power source state (`true` = `EXTERNAL_POWER`, `false` = `BATTERY`).
    target_on_charger: bool,
    /// Optional boot-timeline instant before which the call will not complete.
    deadline: Option<fasync::BootInstant>,
    responder: fpower::PowerSourceWaiterWaitForPowerSourceResponder,
    /// Active non-waking boot timer armed only while `on_charger == target_on_charger` with
    /// `deadline > now`.
    timer_task: Option<fasync::Task<()>>,
}

enum PowerSourceEntry {
    Waiting(PowerSourceWaiter),
    /// A reply is being finalized (for example, acquiring a wake lease) before sending.
    Completing,
}

impl PowerSourceEntry {
    /// Moves the ready waiter out and leaves `Completing` in its slot so concurrent calls still
    /// see `ALREADY_WAITING` and later events cannot complete the same waiter twice while awaiting.
    fn take_ready(&mut self) -> Option<PowerSourceWaiter> {
        match std::mem::replace(self, PowerSourceEntry::Completing) {
            PowerSourceEntry::Waiting(waiter) => Some(waiter),
            PowerSourceEntry::Completing => None,
        }
    }
}

struct PowerSourceConnGuard {
    watchers: Rc<RefCell<BTreeMap<u64, PowerSourceEntry>>>,
    conn_id: u64,
}

impl Drop for PowerSourceConnGuard {
    fn drop(&mut self) {
        self.watchers.borrow_mut().remove(&self.conn_id);
    }
}

enum PowerSourceEvent {
    ChargerState { on_charger: bool, wake_lease: Option<zx::EventPair> },
    EvaluateWaiter { conn_id: u64, request_id: u64 },
}

/// Core component for the battery manager system.
///
/// BatteryManager maintains the current state info for the battery system
/// as well as the watchers that share this information with subscribed clients.
pub struct BatteryManager {
    /// Cached battery info representing the last committed state.
    ///
    /// Used to:
    /// - Send an initial snapshot to newly registered `Watch()` clients.
    /// - Check previous state transitions (e.g. plug/unplug events) when processing new updates.
    /// - Maintain state across simulation mode toggles.
    cached_battery_info: RefCell<fpower::BatteryInfo>,
    watchers: Rc<RefCell<Vec<fpower::BatteryInfoWatcherProxy>>>,
    power_source_watchers: Rc<RefCell<BTreeMap<u64, PowerSourceEntry>>>,
    next_power_source_conn_id: Cell<u64>,
    next_power_source_request_id: Cell<u64>,
    /// Per-field overrides set via `fuchsia.power.battery.test.BatterySimulator` while
    /// simulating (`Some`), or `None` when connected to the real battery.
    ///
    /// When `Some(overrides)`, any `Some(...)` field in `overrides` replaces the corresponding
    /// field in `cached_battery_info`, while `None` fields leave the live `cached_battery_info`
    /// values untouched.
    simulated_overrides: RefCell<Option<fpower::BatteryInfo>>,
    data_polisher: RefCell<Polisher>,
    full_soc_threshold_percent: u8,
    info_recorders: BatteryInfoRecorders,
    /// Caches raw battery and charger status and spec and serves them to governors.
    cache: Rc<Cache>,
    /// Raw driver statuses last applied to watchers, so that a `GetStatus` sample and a `Watch`
    /// push that report the same battery or charger status are not both applied.
    last_applied_driver_state: RefCell<AppliedDriverState>,

    update_sender: mpsc::Sender<(fpower::BatteryInfo, Option<zx::EventPair>)>,
    power_source_sender: mpsc::UnboundedSender<PowerSourceEvent>,
    _worker_task: fasync::Task<()>,
    _power_source_worker_task: fasync::Task<()>,
}

#[inline]
fn get_current_time() -> i64 {
    zx::BootInstant::get().into_nanos()
}

impl BatteryManager {
    #[cfg(test)]
    pub fn new(recorder_config: RecorderConfig) -> BatteryManager {
        Self::new_with_battery_manager_config(
            recorder_config,
            crate::BatteryManagerConfig::default(),
        )
    }

    #[cfg(test)]
    pub fn new_with_battery_manager_config(
        recorder_config: RecorderConfig,
        battery_manager_config: crate::BatteryManagerConfig,
    ) -> BatteryManager {
        Self::new_with_sag(recorder_config, battery_manager_config, None)
    }

    pub(crate) fn new_with_sag(
        recorder_config: RecorderConfig,
        battery_manager_config: crate::BatteryManagerConfig,
        sag: Option<fsystem::ActivityGovernorProxy>,
    ) -> BatteryManager {
        let cached_battery_info = RefCell::new(fpower::BatteryInfo {
            status: Some(fpower::BatteryStatus::NotAvailable),
            charge_status: Some(fpower::ChargeStatus::Unknown),
            charge_source: Some(fpower::ChargeSource::Unknown),
            level_percent: None,
            level_status: Some(fpower::LevelStatus::Unknown),
            health: Some(fpower::HealthStatus::Unknown),
            time_remaining: Some(fpower::TimeRemaining::Indeterminate(0)),
            timestamp: Some(get_current_time()),
            ..Default::default()
        });
        let simulated_overrides = RefCell::new(None);
        let watchers_rc = Rc::new(RefCell::new(Vec::new()));
        // For now the size is arbitrary chosen. Will log error and catch in CQ.
        let (sender, receiver) = futures::channel::mpsc::channel(10);
        let worker_task = Self::start_watcher_worker(watchers_rc.clone(), receiver);
        let power_source_watchers_rc = Rc::new(RefCell::new(BTreeMap::new()));
        let (power_source_sender, power_source_receiver) = futures::channel::mpsc::unbounded();
        let power_source_worker_task = Self::start_power_source_worker(
            power_source_watchers_rc.clone(),
            sag,
            power_source_sender.clone(),
            power_source_receiver,
        );
        let cache = Rc::new(Cache::new(
            Subscription::from_battery_driver(None, Some(battery_watch_options())),
            Subscription::from_charger_driver(None, Some(charger_watch_options())),
        ));

        let full_soc_threshold_percent = battery_manager_config.full_soc_threshold_percent();

        BatteryManager {
            cached_battery_info,
            watchers: watchers_rc,
            power_source_watchers: power_source_watchers_rc,
            next_power_source_conn_id: Cell::new(0),
            next_power_source_request_id: Cell::new(0),
            simulated_overrides,
            data_polisher: RefCell::new(Polisher::new_with_battery_manager_config(
                battery_manager_config,
            )),
            full_soc_threshold_percent,
            info_recorders: BatteryInfoRecorders::new(recorder_config, full_soc_threshold_percent),
            cache,
            last_applied_driver_state: RefCell::new(AppliedDriverState::default()),
            update_sender: sender,
            power_source_sender,
            _worker_task: worker_task,
            _power_source_worker_task: power_source_worker_task,
        }
    }

    // Global Worker Task (This runs only once)
    fn start_watcher_worker(
        watchers_rc: Rc<RefCell<Vec<fpower::BatteryInfoWatcherProxy>>>,
        mut receiver: mpsc::Receiver<(fpower::BatteryInfo, Option<zx::EventPair>)>,
    ) -> fasync::Task<()> {
        fasync::Task::local(async move {
            // Processes updates sequentially, guaranteeing order.
            while let Some((info, wake_lease)) = receiver.next().await {
                let watchers_to_send = {
                    let mut watchers_guard = watchers_rc.borrow_mut();
                    watchers_guard.retain(|w| !w.is_closed()); // Cleanup of closed channels
                    watchers_guard.clone() // Clone the cleaned list for concurrent sending
                };

                stream::iter(watchers_to_send)
                    .for_each_concurrent(None, |w| {
                        let info_clone = info.clone();
                        let wake_lease_dup = duplicate_lease(wake_lease.as_ref());

                        async move {
                            if let Err(e) =
                                w.on_change_battery_info(&info_clone.into(), wake_lease_dup).await
                            {
                                warn!("failed to send battery info to watcher {:?}", e);
                            }
                        }
                    })
                    .await;
            }
        })
    }

    /// Dedicated worker task for `PowerSourceWaiter`, isolated from `BatteryInfoWatcher` acks so a
    /// slow telemetry watcher cannot delay `PowerSourceWaiter` notifications.
    fn start_power_source_worker(
        power_source_watchers_rc: Rc<RefCell<BTreeMap<u64, PowerSourceEntry>>>,
        sag: Option<fsystem::ActivityGovernorProxy>,
        sender: mpsc::UnboundedSender<PowerSourceEvent>,
        mut receiver: mpsc::UnboundedReceiver<PowerSourceEvent>,
    ) -> fasync::Task<()> {
        fasync::Task::local(async move {
            let mut on_charger = false;
            while let Some(event) = receiver.next().await {
                match event {
                    PowerSourceEvent::ChargerState { on_charger: new_on_charger, wake_lease } => {
                        on_charger = new_on_charger;
                        let power_watchers_to_send = evaluate_power_source_watchers(
                            power_source_watchers_rc.as_ref(),
                            &sender,
                            on_charger,
                        );
                        let sag_ref = sag.as_ref();
                        let power_watchers_ref = power_source_watchers_rc.as_ref();
                        stream::iter(power_watchers_to_send)
                            .for_each_concurrent(None, |(conn_id, waiter)| {
                                complete_power_source_waiter(
                                    power_watchers_ref,
                                    sag_ref,
                                    conn_id,
                                    waiter,
                                )
                            })
                            .await;
                        drop(wake_lease);
                    }
                    PowerSourceEvent::EvaluateWaiter { conn_id, request_id } => {
                        // Interim-API trade-off: `EvaluateWaiter` runs against the last
                        // `ChargerState` delivered by `Charger.Watch` and without holding a
                        // wake-lease baton across the SAG call. If a boot timer expires during
                        // suspend and the wakeup is an unplug, a waiter may briefly receive
                        // `EXTERNAL_POWER` with a wake lease before the unplug update resolves
                        // its follow-up `BATTERY` wait; conversely, a rapid re-suspend on a brief
                        // wakeup can defer the queued SAG request until a later wakeup. Both are
                        // acceptable for periodic background maintenance and avoid coupling
                        // `PowerSourceWaiter` to `SuspendBlocker` and `Charger.GetStatus`.
                        let waiter_to_notify = {
                            let now = fasync::BootInstant::now();
                            let mut guard = power_source_watchers_rc.borrow_mut();
                            let Some(entry) = guard.get_mut(&conn_id) else {
                                continue;
                            };
                            if !matches!(
                                entry,
                                PowerSourceEntry::Waiting(client) if client.request_id == request_id
                            ) {
                                continue;
                            }
                            match evaluate_power_source_entry(
                                conn_id, entry, &sender, on_charger, now,
                            ) {
                                EntryEvaluation::Keep => None,
                                EntryEvaluation::Remove => {
                                    guard.remove(&conn_id);
                                    None
                                }
                                EntryEvaluation::Ready(waiter) => Some(waiter),
                            }
                        };

                        if let Some(waiter) = waiter_to_notify {
                            complete_power_source_waiter(
                                power_source_watchers_rc.as_ref(),
                                sag.as_ref(),
                                conn_id,
                                waiter,
                            )
                            .await;
                        }
                    }
                }
            }
        })
    }

    /// Returns the cache that holds raw battery and charger status and serves governors.
    pub(crate) fn cache(&self) -> Rc<Cache> {
        self.cache.clone()
    }

    // Adds watcher
    pub fn add_watcher(&self, watcher: fpower::BatteryInfoWatcherProxy) {
        let mut watchers = self.watchers.borrow_mut();
        debug!("::manager:: adding watcher: {:?} [{:?}]", watcher, watchers.len());
        watchers.push(watcher)
    }

    /// Registers a connection-scoped `PowerSourceWaiter.WaitForPowerSource` request that waits
    /// until `payload.deadline` (if provided) has elapsed and the external power source state
    /// matches `payload.condition`.
    fn wait_for_power_source(
        &self,
        conn_id: u64,
        payload: fpower::PowerSourceWaiterWaitForPowerSourceRequest,
        responder: fpower::PowerSourceWaiterWaitForPowerSourceResponder,
    ) {
        let Some(name) = payload.name.filter(|n| !n.is_empty()) else {
            warn!("::manager:: WaitForPowerSource called with missing or empty name");
            let _ = responder.send(Err(fpower::WaitError::InvalidArgs));
            return;
        };
        let target_on_charger = match payload.condition {
            Some(fpower::PowerSourceCondition::ExternalPower) => true,
            Some(fpower::PowerSourceCondition::Battery) => false,
            other => {
                warn!("::manager:: WaitForPowerSource called with invalid condition: {other:?}");
                let _ = responder.send(Err(fpower::WaitError::InvalidArgs));
                return;
            }
        };

        if self.power_source_watchers.borrow().contains_key(&conn_id) {
            warn!(
                conn_id,
                name:?;
                "::manager:: WaitForPowerSource called while another wait is already pending"
            );
            let _ = responder.send(Err(fpower::WaitError::AlreadyWaiting));
            return;
        }

        let request_id = self.next_power_source_request_id.get();
        self.next_power_source_request_id.set(request_id + 1);
        let deadline = payload.deadline.map(fasync::BootInstant::from_zx);

        debug!(
            conn_id,
            name:?,
            target_on_charger,
            deadline:?;
            "::manager:: wait_for_power_source"
        );
        self.power_source_watchers.borrow_mut().insert(
            conn_id,
            PowerSourceEntry::Waiting(PowerSourceWaiter {
                request_id,
                name,
                target_on_charger,
                deadline,
                responder,
                timer_task: None,
            }),
        );

        let _ = self
            .power_source_sender
            .unbounded_send(PowerSourceEvent::EvaluateWaiter { conn_id, request_id });
    }

    // Updates the real cached battery info and notifies watchers.
    // When simulating, real hardware updates still notify watchers with simulated field
    // overrides layered on top of the updated real state.
    pub(crate) fn update_cached_battery_info(
        &self,
        info: fpower::BatteryInfo,
        wake_lease: Option<zx::EventPair>,
    ) {
        *self.cached_battery_info.borrow_mut() = info;
        self.common_update_watchers(self.get_battery_info_copy(), wake_lease);
    }

    pub fn common_update_watchers(
        &self,
        info: fpower::BatteryInfo,
        wake_lease: Option<zx::EventPair>,
    ) {
        debug!("::manager:: update watchers...");
        if let Err(e) = self.power_source_sender.unbounded_send(PowerSourceEvent::ChargerState {
            on_charger: is_on_charger(&info),
            wake_lease: duplicate_lease(wake_lease.as_ref()),
        }) {
            log::error!("Failed to send power source update: {:?}", e);
        }
        if let Err(e) = self.update_sender.clone().try_send((info, wake_lease)) {
            self.info_recorders.record_watcher_send_error();
            log::error!("Failed to send watcher update: {:?}", e);
        }
    }

    /// Updates recorders and polishes raw battery data.
    /// `charger_updated` is true only when this update carried a new charger push or a changed
    /// charger sample, gating `input_current` recording.
    fn process_battery_info(
        &self,
        info: fpower::BatteryInfo,
        inspect_charge_source: Option<fpower::ChargeSource>,
        charger_updated: bool,
    ) -> fpower::BatteryInfo {
        let start_time_ns = get_current_time();
        let raw_level = info.level_percent;
        let new_charge_status = info.charge_status;
        let recovery_event = self.info_recorders.update(raw_level, new_charge_status);
        self.info_recorders.record_raw_level_on_change(&info);
        self.info_recorders.record_raw_charge_status_on_change(new_charge_status);

        let old_is_plugged_in = Polisher::is_plugged_in(&self.cached_battery_info.borrow());
        let new_is_plugged_in = Polisher::is_plugged_in(&info);

        let (mut info, flap_event, full_latched) = {
            let mut data_polisher = self.data_polisher.borrow_mut();
            if !old_is_plugged_in && new_is_plugged_in {
                data_polisher.reset_average_current();
            }
            if recovery_event == FaultRecoveryEvent::Recovered {
                data_polisher.reset_rate_limiter();
            }
            let info = data_polisher.polish_info(info);
            (info, data_polisher.charger_flap_event(), data_polisher.is_full_latched())
        };

        let charger_inspect = self.cache.with_cached(|cached| {
            // `ChargePhase::Done` below `full_soc_threshold_percent` raw SOC is premature unless
            // `Full` is already latched.
            let premature_charge_done = !full_latched
                && cached.charger.is_some_and(|charger| {
                    charger.online.unwrap_or(false)
                        && !matches!(
                            charger.operating_mode,
                            Some(
                                fcharger::OperatingMode::Discharging
                                    | fcharger::OperatingMode::Otg
                                    | fcharger::OperatingMode::Passthrough
                            )
                        )
                        && charger.charge_phase == Some(fcharger::ChargePhase::Done)
                        && raw_level
                            .is_some_and(|level| level < f32::from(self.full_soc_threshold_percent))
                });
            ChargerInspectSnapshot {
                charge_phase: cached.charger.and_then(|c| c.charge_phase),
                // Only record `input_current_ua` when the charger status itself was updated;
                // battery-only pushes leave `cached.charger` stale.
                input_current_ua: charger_updated
                    .then(|| cached.charger.and_then(|c| c.input_current_ua))
                    .flatten(),
                premature_charge_done,
                charge_source: inspect_charge_source,
                raw_charge_status: new_charge_status,
            }
        });

        let timestamp_ns = *info.timestamp.get_or_insert_with(get_current_time);

        self.info_recorders.record_battery_update(&info, charger_inspect);
        // Recorded after the update's own anomalies, so that the start of flapping is not
        // replaced by the non-positive current that usually follows a reconnect.
        self.info_recorders.record_charger_flap_event(flap_event, timestamp_ns);

        let elapsed_ns = (get_current_time() - start_time_ns).max(0) as u64;
        self.info_recorders.record_update_latency_us(elapsed_ns / 1_000);

        info
    }

    /// Serializes driver updates onto a single task.
    ///
    /// The battery and charger watch loops both derive `BatteryInfo` from the same cached
    /// state, and deriving it awaits a battery re-read on some charger events. Funnelling
    /// every update through one consumer keeps read-modify-publish atomic, so the loops can
    /// no longer interleave and publish stale state.
    pub(crate) async fn run_update_consumer(
        &self,
        mut receiver: mpsc::UnboundedReceiver<DriverUpdate>,
    ) {
        while let Some(update) = receiver.next().await {
            self.apply_update(update).await;
        }
    }

    /// Registers a `SuspendBlocker` with the System Activity Governor to pause internal battery
    /// polling during suspend and immediately sample the battery on resume.
    pub(crate) async fn run_suspend_blocker(
        &self,
        sag: fsystem::ActivityGovernorProxy,
        updates: mpsc::UnboundedSender<DriverUpdate>,
    ) {
        let (client, mut stream) =
            fidl::endpoints::create_request_stream::<fsystem::SuspendBlockerMarker>();
        match sag
            .register_suspend_blocker(fsystem::ActivityGovernorRegisterSuspendBlockerRequest {
                suspend_blocker: Some(client),
                name: Some("battery_manager".to_string()),
                ..Default::default()
            })
            .await
        {
            Ok(Ok(lease_token)) => drop(lease_token),
            Ok(Err(e)) => {
                warn!("Failed to register suspend blocker with SAG: {e:?}");
                return;
            }
            Err(e) => {
                warn!("FIDL error registering suspend blocker with SAG: {e:?}");
                return;
            }
        }

        while let Some(request) = stream.next().await {
            match request {
                Ok(fsystem::SuspendBlockerRequest::BeforeSuspend { responder }) => {
                    self.cache.before_suspend();
                    let _ = responder.send();
                }
                Ok(fsystem::SuspendBlockerRequest::AfterResume { responder }) => {
                    // With no battery driver there is nothing to poll, and no wake lease is
                    // taken.
                    if self.cache.battery_proxy().is_none() {
                        self.cache.after_resume();
                        let _ = responder.send();
                        continue;
                    }
                    // Poll on every resume while holding a wake lease, so that a change made
                    // while suspended reaches watchers before the system suspends again.
                    // TODO(https://fxbug.dev/570774502): Consider skipping the poll when the
                    // cached status is recent.
                    let wake_lease = match sag.acquire_wake_lease("battery_manager_resume").await {
                        Ok(Ok(token)) => Some(token),
                        Ok(Err(e)) => {
                            self.info_recorders.record_sag_lease_error();
                            warn!("Failed to acquire wake lease on resume: {e:?}");
                            None
                        }
                        Err(e) => {
                            self.info_recorders.record_sag_lease_error();
                            warn!("FIDL error acquiring wake lease on resume: {e:?}");
                            None
                        }
                    };
                    // The timer is un-paused here, where `BeforeSuspend` pauses it, rather than
                    // when `Resumed` is applied. Without a wake lease the system can suspend
                    // again first, and applying `Resumed` after that `BeforeSuspend` would
                    // un-pause the timer while suspended.
                    self.cache.after_resume();
                    let _ = responder.send();
                    let _ = updates.unbounded_send(DriverUpdate::Resumed { wake_lease });
                }
                Ok(fsystem::SuspendBlockerRequest::_UnknownMethod { ordinal, .. }) => {
                    warn!("Unknown SuspendBlocker method: ordinal {ordinal}");
                }
                Err(e) => {
                    warn!("SuspendBlocker stream error: {e:?}");
                    break;
                }
            }
        }
        // No `AfterResume` can follow once the stream has ended. If it ended after a
        // `BeforeSuspend`, un-pause the timer, or sampling would stay paused for good.
        self.cache.after_resume();
    }

    /// Applies one driver update. This is the only writer of the cached driver state and the only
    /// caller of `process_battery_info`.
    ///
    /// Returns whether watchers were updated.
    async fn apply_update(&self, update: DriverUpdate) -> bool {
        let mut sampled = matches!(update, DriverUpdate::Sampled(_) | DriverUpdate::Resumed { .. });
        let (wake_lease, charger_updated) = match update {
            DriverUpdate::BatteryConnected { spec, subscription, proxy } => {
                self.cache.battery_connected(spec, subscription, proxy);
                self.last_applied_driver_state.borrow_mut().battery.reset();
                return false;
            }
            DriverUpdate::BatteryStatus { status, sequence, wake_lease } => {
                // The battery re-read for a charger update or a resume is applied ahead of the
                // pushes that wait on the queue. One that arrived before the re-read was sent
                // holds an older status, and watchers have been notified of the re-read in its
                // place, under the push's wake lease if the re-read had none.
                let overtaken = self.cache.take_battery_push(sequence);
                // An overtaken push ends the wait for a sample's repeat too: it is the driver's
                // first push after the sample, and a later push of the sampled status is a new
                // report.
                let repeat = self
                    .last_applied_driver_state
                    .borrow_mut()
                    .battery
                    .take_sampled(&status, wake_lease.is_some());
                // A push that repeats a sampled status is not applied again: watchers were
                // notified of the change under the sample's wake lease.
                if overtaken || repeat == PushRepeat::Drop {
                    return false;
                }
                // A repeat that is applied for its wake lease is not published if a later sample
                // has replaced the status in the cache, which then holds the newer one.
                let superseded = repeat == PushRepeat::ForwardLease
                    && self.cache.with_cached(|cached| cached.battery != Some(&status));
                if !superseded {
                    self.cache.publish_battery(&status, wake_lease.as_ref());
                }
                (wake_lease, false)
            }
            // Republish so clients see the battery is gone rather than latching the last state the
            // battery reported.
            DriverUpdate::BatteryGone => {
                self.cache.battery_gone();
                self.info_recorders.record_disconnected();
                (None, false)
            }
            DriverUpdate::LegacyBatteryInfo { info, wake_lease } => {
                let inspect_charge_source = info.charge_source;
                let info = self.process_battery_info(info, inspect_charge_source, false);
                self.update_cached_battery_info(info, wake_lease);
                return true;
            }
            DriverUpdate::ChargerConnected { spec, subscription, proxy } => {
                self.cache.charger_connected(spec, subscription, proxy);
                self.last_applied_driver_state.borrow_mut().charger.reset();
                return false;
            }
            DriverUpdate::ChargerStatus { status, wake_lease } => {
                // As for the battery, a push that repeats a sampled status is dropped, or applied
                // for its wake lease without being published over a later sample.
                let repeat = self
                    .last_applied_driver_state
                    .borrow_mut()
                    .charger
                    .take_sampled(&status, wake_lease.is_some());
                if repeat == PushRepeat::Drop {
                    return false;
                }
                let superseded = repeat == PushRepeat::ForwardLease
                    && self.cache.with_cached(|cached| cached.charger != Some(&status));
                // The re-read shares the charger update's wake lease, so that battery `wake_on`
                // changes it reveals carry it. If the update has none, and the re-read overtakes
                // a battery push that waits on the queue with one, the push's lease is used for
                // the re-read and for this update: the push is dropped when its turn comes.
                let mut overtaken_push_lease = None;
                if !superseded && self.charger_update_needs_battery(&status) {
                    match self.refresh_battery_status(wake_lease.as_ref()).await {
                        Ok(overtaken) => overtaken_push_lease = overtaken.into_lease(),
                        Err(e) => {
                            self.info_recorders.record_battery_refresh_error();
                            warn!("Failed to refresh battery status on charger update: {e:?}");
                        }
                    }
                }
                let charger_updated = repeat == PushRepeat::No
                    && self.cache.with_cached(|cached| cached.charger != Some(&status));
                if !superseded {
                    self.cache.publish_charger(&status, wake_lease.as_ref());
                }
                (wake_lease.or(overtaken_push_lease), charger_updated)
            }
            // Republish so clients see the battery-only view rather than latching the last state
            // the charger reported.
            DriverUpdate::ChargerGone => {
                self.cache.charger_gone();
                self.info_recorders.record_charger_disconnect();
                (None, false)
            }
            // A sample is stored here rather than when it is read, so that it is applied in order
            // with the drivers' pushes. The battery is not re-read as on a charger update.
            DriverUpdate::Sampled(sample) => {
                let SampleOutcome { change, charger_changed, wake_lease } =
                    self.cache.apply_sample(sample);
                match change {
                    SampleChange::Unchanged => return false,
                    // A sample taken for battery-manager's own sample interval is reported
                    // whether or not it changed a status. The cached statuses have then been
                    // polished already: every update that changes one is polished, bar a
                    // driver connection, which clears the status, so that the driver's next
                    // reading is a change. Polishing them again gives the same result, except
                    // while the rate limiter holds the level short of its target: the level
                    // then changes with time alone.
                    SampleChange::InternalDue
                        if !self.data_polisher.borrow().is_level_rate_limited() =>
                    {
                        return false;
                    }
                    SampleChange::InternalDue | SampleChange::StatusChanged => {
                        (wake_lease, charger_changed)
                    }
                }
            }
            DriverUpdate::Resumed { wake_lease } => {
                if self.cache.battery_proxy().is_none() {
                    return false;
                }
                let polished = self.cache.with_cached(|cached| cached.battery.cloned());
                // As on a charger update, the re-read overtakes the battery pushes that wait on
                // the queue. If the resume has no wake lease and such a push has one, the push's
                // lease is used: the push is dropped when its turn comes.
                match self.refresh_battery_status(wake_lease.as_ref()).await {
                    // The re-read stands in for the push it overtook, which is dropped when its
                    // turn comes. A push notifies watchers whatever it changes, so the re-read
                    // does too, as on a charger update.
                    Ok(Overtaken::Push { lease }) => {
                        sampled = false;
                        (wake_lease.or(lease), false)
                    }
                    Ok(Overtaken::Nothing) => {
                        // A re-read that repeats the cached status finds it polished already, as
                        // a sample taken for battery-manager's own sample interval does. It is
                        // polished again only while the rate limiter holds the level short of
                        // its target.
                        let repeated =
                            self.cache.with_cached(|cached| cached.battery == polished.as_ref());
                        if repeated && !self.data_polisher.borrow().is_level_rate_limited() {
                            return false;
                        }
                        (wake_lease, false)
                    }
                    Err(e) => {
                        self.info_recorders.record_battery_refresh_error();
                        warn!("Failed to refresh battery status on resume: {e:?}");
                        return false;
                    }
                }
            }
        };

        let (raw_info, inspect_charge_source) = self.cache.with_cached(|cached| {
            // Only charger telemetry is authoritative for Inspect charge source transitions; when
            // `cached.charger` is `None`, `battery_status_to_battery_info` infers `charge_source`
            // from `current_ua`, which would emit synthetic transitions during startup ordering or
            // charger FIDL disconnects.
            let has_charger = cached.charger.is_some();
            let info = cached_to_battery_info(cached, self.full_soc_threshold_percent);
            let inspect_charge_source =
                if has_charger { info.charge_source } else { Some(fpower::ChargeSource::Unknown) };
            (info, inspect_charge_source)
        });
        let info = self.process_battery_info(raw_info, inspect_charge_source, charger_updated);
        let sample_interval = needs_battery_sampling(&info).then_some(BATTERY_SAMPLE_INTERVAL);
        self.cache.set_battery_sample_interval(sample_interval);
        // Samples are taken for governors, periodic timer polling, or resume polling. Watchers
        // are only sent those that change a field they act on, so that they are updated on
        // driver events as without periodic sampling. A resume poll that overtook a battery push
        // is not such a sample: it is sent to watchers in place of the push.
        if sampled && !has_user_visible_change(&self.cached_battery_info.borrow(), &info) {
            *self.cached_battery_info.borrow_mut() = info;
            return false;
        }
        // The cached statuses are still the ones `info` was built from: this function is their
        // only writer.
        self.cache.with_cached(|cached| {
            let mut state = self.last_applied_driver_state.borrow_mut();
            let sample_leased = sampled.then_some(wake_lease.is_some());
            state.battery.record(cached.battery, sample_leased);
            state.charger.record(cached.charger, sample_leased);
        });
        // Forward any wake lease (from a driver push, wake alarm, or timer sample) so the system
        // stays awake until watchers handle the update.
        self.update_cached_battery_info(info, wake_lease);
        true
    }

    /// Whether the battery should be re-read with [`Self::refresh_battery_status`] before
    /// publishing charger `status`.
    ///
    /// The battery driver only pushes on its own change triggers, but charger events move
    /// quantities it reports (notably charge current). The battery is re-read when `status`
    /// changes one of [`charger_supply_fields`], or would complete a governor connection's
    /// `Watch`, since the governor then reads the battery with `GetStatus`, which is served from
    /// the cache. Other changes, such as the charge phase alone, are published with the cached
    /// battery status.
    fn charger_update_needs_battery(&self, status: &fcharger::Status) -> bool {
        let supply = charger_supply_fields();
        let supply_changed = self.cache.with_cached(|cached| {
            cached.charger.is_none_or(|cached| cached.masked(&supply) != status.masked(&supply))
        });
        supply_changed || self.cache.charger_update_is_news(status)
    }

    /// Re-reads battery status from the connected driver, if any, and publishes it to the cache.
    ///
    /// The re-read is applied here, ahead of the updates that wait on the queue, and is ordered
    /// against them by when it was sent. A battery sample whose read was sent before it holds an
    /// older status, and so does a battery push that arrived before it. Both are dropped when
    /// they are applied. A push that arrives or a sample that is sent while the re-read is in
    /// flight is applied after it.
    ///
    /// Returns what the re-read overtook: whether a battery push that waits on the queue is
    /// dropped in its favour, and the wake lease of such a push if `lease` is `None` and the
    /// re-read was published under that lease instead.
    async fn refresh_battery_status(
        &self,
        lease: Option<&zx::EventPair>,
    ) -> Result<Overtaken, Error> {
        let Some(proxy) = self.cache.battery_proxy() else {
            return Ok(Overtaken::Nothing);
        };
        let sequence = self.cache.battery_reread_sent();
        let status = proxy
            .get_status()
            .await
            .context("FIDL error querying battery status")?
            .map_err(|e| anyhow!("Failed to read battery status: {e:?}"))?;
        Ok(self.cache.publish_battery_reread(&status, sequence, lease))
    }

    pub fn get_battery_info_copy(&self) -> fpower::BatteryInfo {
        self.battery_info_copy(None)
    }

    /// Returns a copy of the cached info with the simulated overrides applied to it. If `read`
    /// is given, the battery telemetry of the copy is refreshed from it first.
    fn battery_info_copy(&self, read: Option<&fbattery::Status>) -> fpower::BatteryInfo {
        let mut info = self.cached_battery_info.borrow().clone();
        if let Some(read) = read {
            refresh_battery_telemetry(&mut info, read);
        }
        if let Some(overrides) = self.simulated_overrides.borrow().as_ref() {
            apply_simulated_overrides(&mut info, overrides);
        }
        info
    }

    /// Returns the battery info for a `GetBatteryInfo` request: the cached info, with the
    /// telemetry it holds read from the battery driver, so that a request returns present
    /// measurements rather than those of the last driver update.
    ///
    /// The read is neither stored nor sent to watchers. The level, the statuses and the health
    /// stay the cached ones, which watchers were last sent. If no battery driver is connected or
    /// the read fails, the cached telemetry is returned. The battery driver is not read if the
    /// cached info holds no telemetry, as a read would change nothing in it.
    async fn read_battery_info(&self) -> fpower::BatteryInfo {
        let mut read = None;
        let holds_telemetry = has_battery_telemetry(&self.cached_battery_info.borrow());
        if let Some(proxy) = self.cache.battery_proxy().filter(|_| holds_telemetry) {
            let result =
                proxy.get_status().await.context("FIDL error querying battery status").and_then(
                    |result| result.map_err(|e| anyhow!("Failed to read battery status: {e:?}")),
                );
            match result {
                Ok(status) => read = Some(status),
                Err(e) => {
                    self.info_recorders.record_battery_refresh_error();
                    warn!("Serving cached battery telemetry on GetBatteryInfo: {e:?}");
                }
            }
        }
        self.battery_info_copy(read.as_ref())
    }

    pub fn is_simulating(&self) -> bool {
        self.simulated_overrides.borrow().is_some()
    }

    /// Updates the simulation state (`Some(overrides)` when simulating, `None` when connected to
    /// the real battery) and notifies watchers.
    pub(crate) fn update_simulation(&self, simulated_overrides: Option<fpower::BatteryInfo>) {
        *self.simulated_overrides.borrow_mut() = simulated_overrides;
        self.common_update_watchers(self.get_battery_info_copy(), None);
    }

    pub(crate) fn update_override(&self, f: impl FnOnce(&mut fpower::BatteryInfo)) {
        {
            let mut simulated_overrides = self.simulated_overrides.borrow_mut();
            let Some(overrides) = simulated_overrides.as_mut() else {
                warn!("Ignoring BatterySimulator setter while not simulating");
                return;
            };
            f(overrides);
            overrides.timestamp = Some(get_current_time());
        }
        self.common_update_watchers(self.get_battery_info_copy(), None);
    }

    pub(crate) async fn serve(
        &self,
        stream: fpower::BatteryManagerRequestStream,
    ) -> Result<(), Error> {
        stream
            .try_for_each_concurrent(None, move |request| async move {
                match request {
                    fpower::BatteryManagerRequest::GetBatteryInfo { responder, .. } => {
                        let info = self.read_battery_info().await;
                        debug!(
                            info:?;
                            "::battery_manager_request:: handle GetBatteryInfo request"
                        );
                        responder.send(&info)?;
                    }
                    fpower::BatteryManagerRequest::Watch { watcher, .. } => {
                        let watcher = watcher.into_proxy();
                        debug!("::battery_manager_request:: handle Watch request");
                        self.add_watcher(watcher.clone());

                        // Make sure watcher has current battery info.
                        // But there is no copy of the wake lease.
                        let info = self.get_battery_info_copy();
                        debug!(info:?; "::battery_manager_request:: callback on new watcher");
                        watcher.on_change_battery_info(&info, None).await?;
                    }
                }
                Ok(())
            })
            .await?;

        Ok(())
    }

    pub(crate) async fn serve_power_source_waiter(
        &self,
        stream: fpower::PowerSourceWaiterRequestStream,
    ) -> Result<(), Error> {
        let conn_id = self.next_power_source_conn_id.get();
        self.next_power_source_conn_id.set(conn_id + 1);
        let _conn_guard =
            PowerSourceConnGuard { watchers: self.power_source_watchers.clone(), conn_id };

        stream
            .try_for_each_concurrent(None, move |request| async move {
                match request {
                    fpower::PowerSourceWaiterRequest::WaitForPowerSource { payload, responder } => {
                        debug!(
                            conn_id,
                            payload:?;
                            "::power_source_waiter_request:: handle WaitForPowerSource request"
                        );
                        self.wait_for_power_source(conn_id, payload, responder);
                    }
                    fpower::PowerSourceWaiterRequest::_UnknownMethod { ordinal, .. } => {
                        warn!(
                            conn_id,
                            ordinal;
                            "::power_source_waiter_request:: ignoring unknown method"
                        );
                    }
                }
                Ok(())
            })
            .await?;

        Ok(())
    }

    // Called by start_watching_battery_info to process the OnChangeBatteryInfo Call
    async fn wait_on_updates(
        &self,
        watcher: fidl::endpoints::ServerEnd<fpower::BatteryInfoWatcherMarker>,
        updates: mpsc::UnboundedSender<DriverUpdate>,
    ) -> Result<(), Error> {
        let mut stream = watcher.into_stream();
        while let Some(event) = stream.try_next().await? {
            match event {
                fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                    info,
                    wake_lease,
                    responder,
                } => {
                    let _ = updates
                        .unbounded_send(DriverUpdate::LegacyBatteryInfo { info, wake_lease });
                    responder.send()?;
                }
            }
        }
        Ok(())
    }

    // Main should explicitly call this, so Battery Manager starts to watch the battery info from
    // battery driver, and conditionally dispatches to clients according to simulating state.
    pub(crate) async fn start_watching_battery_info(
        &self,
        source: BatteryInfoSource,
        sag: Option<fsystem::ActivityGovernorProxy>,
        updates: mpsc::UnboundedSender<DriverUpdate>,
    ) -> Result<(), Error> {
        match source {
            BatteryInfoSource::New(proxy) => {
                self.wait_on_new_driver_updates(proxy, sag, updates).await
            }
            BatteryInfoSource::ModernService(proxy) => {
                self.wait_on_modern_service_updates(proxy, updates).await
            }
        }
    }

    pub(crate) async fn start_watching_charger_info(
        &self,
        proxy: fcharger::ChargerProxy,
        sag: Option<fsystem::ActivityGovernorProxy>,
        updates: mpsc::UnboundedSender<DriverUpdate>,
    ) -> Result<(), Error> {
        self.wait_on_charger_driver_updates(proxy, sag, updates).await
    }

    async fn wait_on_new_driver_updates(
        &self,
        proxy: fbattery::BatteryProxy,
        sag: Option<fsystem::ActivityGovernorProxy>,
        updates: mpsc::UnboundedSender<DriverUpdate>,
    ) -> Result<(), Error> {
        info!("Waiting on updates from new fuchsia.hardware.power.battery driver");

        let battery_spec = proxy.get_spec().await.ok().and_then(Result::ok);

        let effective_options = match proxy.configure_watch(&battery_watch_options()).await {
            Ok(Ok(effective_options)) => Some(effective_options),
            Ok(Err(status)) => {
                self.info_recorders.record_battery_watch_error();
                warn!("Battery driver returned error configuring watch triggers: {:?}", status);
                None
            }
            Err(e) => {
                self.info_recorders.record_battery_watch_error();
                warn!("Failed to configure watch triggers on battery driver: {:?}", e);
                None
            }
        };
        let subscription =
            Subscription::from_battery_driver(battery_spec.as_ref(), effective_options);
        let _ = updates.unbounded_send(DriverUpdate::BatteryConnected {
            spec: battery_spec,
            subscription,
            proxy: proxy.clone(),
        });

        let mut current_lease: Option<fsystem::LeaseToken> = if let Some(sag) = &sag {
            match sag.acquire_wake_lease("battery_manager").await {
                Ok(Ok(token)) => {
                    info!("Acquired wake lock for battery manager.");
                    Some(token)
                }
                Ok(Err(e)) => {
                    self.info_recorders.record_sag_lease_error();
                    warn!("Can't acquire wake lock due to error: {:?}", e);
                    None
                }
                Err(e) => {
                    self.info_recorders.record_sag_lease_error();
                    warn!("Can't acquire wake lock due to FIDL error {:?}", e);
                    None
                }
            }
        } else {
            warn!("No ActivityGovernor service available, can't acquire wake lock");
            None
        };
        let _cleanup = OnDropUpdate(updates.clone(), Some(DriverUpdate::BatteryGone));

        loop {
            match proxy.watch(current_lease.take()).await {
                Ok(Ok((status, wake_lease))) => {
                    let watcher_wake_lease = duplicate_lease(wake_lease.as_ref());
                    current_lease = wake_lease;

                    // A battery sample that is in flight now may hold an older status than this
                    // push, and is dropped when it is applied.
                    let sequence = self.cache.battery_push_arrived(watcher_wake_lease.as_ref());
                    let update = DriverUpdate::BatteryStatus {
                        status,
                        sequence,
                        wake_lease: watcher_wake_lease,
                    };
                    if updates.unbounded_send(update).is_err() {
                        // No consumer is left to take the push off the queue, which is what
                        // releases the cache's duplicate of its wake lease.
                        let _ = self.cache.take_battery_push(sequence);
                    }
                }
                Ok(Err(e)) => {
                    self.info_recorders.record_battery_watch_error();
                    return Err(anyhow::anyhow!("Battery driver error: {:?}", e));
                }
                Err(e) => {
                    self.info_recorders.record_battery_watch_error();
                    return Err(anyhow::Error::from(e).context("Error in Watch"));
                }
            }
        }
    }

    async fn wait_on_charger_driver_updates(
        &self,
        proxy: fcharger::ChargerProxy,
        sag: Option<fsystem::ActivityGovernorProxy>,
        updates: mpsc::UnboundedSender<DriverUpdate>,
    ) -> Result<(), Error> {
        info!("Waiting on updates from new fuchsia.hardware.power.charger driver");
        let _cleanup = OnDropUpdate(updates.clone(), Some(DriverUpdate::ChargerGone));

        let charger_spec = match proxy.get_spec().await {
            Ok(Ok(s)) => Some(s),
            Ok(Err(status)) => {
                self.info_recorders.record_charger_watch_error();
                warn!("Charger driver failed to return spec: {:?}", status);
                None
            }
            Err(e) => {
                self.info_recorders.record_charger_watch_error();
                warn!("FIDL error querying charger spec: {:?}", e);
                None
            }
        };

        let effective_options = match proxy.configure_watch(&charger_watch_options()).await {
            Ok(Ok(effective_options)) => {
                debug!("Configured charger watch options");
                Some(effective_options)
            }
            Ok(Err(status)) => {
                self.info_recorders.record_charger_watch_error();
                warn!("Charger driver rejected watch options: {:?}", status);
                None
            }
            Err(e) => {
                self.info_recorders.record_charger_watch_error();
                warn!("FIDL error configuring charger watch options: {:?}", e);
                None
            }
        };
        let subscription =
            Subscription::from_charger_driver(charger_spec.as_ref(), effective_options);
        let _ = updates.unbounded_send(DriverUpdate::ChargerConnected {
            spec: charger_spec,
            subscription,
            proxy: proxy.clone(),
        });

        let mut current_lease: Option<fsystem::LeaseToken> = if let Some(sag) = &sag {
            match sag.acquire_wake_lease("battery_manager_charger").await {
                Ok(Ok(token)) => {
                    info!("Acquired initial wake lock for charger watcher.");
                    Some(token)
                }
                Ok(Err(e)) => {
                    self.info_recorders.record_sag_lease_error();
                    warn!("Can't acquire charger wake lock due to error: {:?}", e);
                    None
                }
                Err(e) => {
                    self.info_recorders.record_sag_lease_error();
                    warn!("Can't acquire charger wake lock due to FIDL error {:?}", e);
                    None
                }
            }
        } else {
            None
        };
        loop {
            match proxy.watch(current_lease.take()).await {
                Ok(Ok((status, wake_lease))) => {
                    let downstream_lease = duplicate_lease(wake_lease.as_ref());
                    current_lease = wake_lease;

                    // As for the battery, a charger sample that is in flight now is dropped when
                    // it is applied.
                    self.cache.charger_push_arrived();
                    let _ = updates.unbounded_send(DriverUpdate::ChargerStatus {
                        status,
                        wake_lease: downstream_lease,
                    });
                }
                Ok(Err(e)) => {
                    self.info_recorders.record_charger_watch_error();
                    return Err(anyhow::anyhow!("Charger error: {:?}", e));
                }
                Err(e) => {
                    self.info_recorders.record_charger_watch_error();
                    return Err(anyhow::Error::from(e).context("Error in WatchCharger"));
                }
            }
        }
    }

    async fn wait_on_modern_service_updates(
        &self,
        proxy: fpower::BatteryInfoProviderProxy,
        updates: mpsc::UnboundedSender<DriverUpdate>,
    ) -> Result<(), Error> {
        info!("Waiting on updates from fuchsia.power.battery service");
        let (client_end, server_end) =
            fidl::endpoints::create_endpoints::<fpower::BatteryInfoWatcherMarker>();
        if let Err(e) = proxy.watch(client_end) {
            self.info_recorders.record_battery_watch_error();
            return Err(e.into());
        }

        info!("Waiting on updates from driver");
        let res = self.wait_on_updates(server_end, updates).await;
        if res.is_err() {
            self.info_recorders.record_battery_watch_error();
        }
        warn!("Driver disconnected");

        self.info_recorders.record_disconnected();

        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::battery_info_recorders::{BatteryChargePhase, BatteryChargeStatus, PersistenceDirs};
    use crate::cache::testing::{HeldReads, held_battery_driver, is_released};
    use assert_matches::assert_matches;
    use async_utils::hanging_get::server::HangingGet;
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_request_stream;
    use fuchsia_inspect::{self as inspect};
    use futures::channel::oneshot;
    use futures::future::{Either, join, join3, select};
    use log::info;
    use std::fs;
    use std::pin::pin;
    use std::sync::Arc;
    use tempfile::{TempDir, tempdir};

    pub fn create_manager() -> (TempDir, BatteryManager) {
        create_manager_with_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 3.0,
            ..Default::default()
        })
    }

    fn create_manager_with_config(
        config: crate::BatteryManagerConfig,
    ) -> (TempDir, BatteryManager) {
        let dir = tempdir().unwrap();
        let storage_path = dir.path().join("data");
        let volatile_path = dir.path().join("tmp");
        fs::create_dir(&storage_path).unwrap();
        fs::create_dir(&volatile_path).unwrap();

        let storage_dir = storage_path.to_str().unwrap().to_string();
        let volatile_dir = volatile_path.to_str().unwrap().to_string();

        let recorder_config = RecorderConfig {
            persistence_dirs: Some(PersistenceDirs { storage_dir, volatile_dir }),
        };
        let battery_manager =
            BatteryManager::new_with_battery_manager_config(recorder_config, config);
        (dir, battery_manager)
    }

    /// Runs the production consumer loop and reports every published update.
    ///
    /// Producers hand updates off asynchronously, so tests await on the returned receiver
    /// rather than on producer-side progress.
    fn spawn_test_consumer(
        manager: Arc<BatteryManager>,
        mut receiver: mpsc::UnboundedReceiver<DriverUpdate>,
    ) -> (fasync::Task<()>, mpsc::UnboundedReceiver<()>) {
        let (published_tx, published_rx) = mpsc::unbounded();
        let task = fasync::Task::local(async move {
            while let Some(update) = receiver.next().await {
                if manager.apply_update(update).await {
                    let _ = published_tx.unbounded_send(());
                }
            }
        });
        (task, published_rx)
    }

    #[fuchsia::test]
    async fn test_run_watcher() {
        info!("Starting");
        // To guarantee the code in the fake_watcher gets executed to the end.
        let (tx_signal, rx_signal) = oneshot::channel();

        let (_dir, mut battery_manager) = create_manager();
        let mut battery_info: fpower::BatteryInfo = battery_manager.get_battery_info_copy();
        battery_info.level_percent = Some(50.0);

        let (watcher_client_end, mut stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        let watcher = watcher_client_end.into_proxy();

        battery_manager.add_watcher(watcher.clone());

        // Create a zx::EventPair for the test
        let (tx, rx) = zx::EventPair::create();
        let token_info = tx.basic_info().unwrap();
        let tx_id = token_info.koid;
        let wake_lease = Some(rx); // The rx handle is what we'll pass to the server

        let serve_fut = async move {
            info!("Try_nest");
            let request = stream.try_next().await.unwrap();
            if let Some(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                info,
                wake_lease: Some(received_lease),
                responder,
            }) = request
            {
                let level = info.level_percent.unwrap().round() as u8;
                assert_eq!(level, 50);

                let token_info = received_lease.basic_info().unwrap();
                let related_id = token_info.related_koid;
                assert_eq!(related_id, tx_id);
                info!("fake watcher ends checking lease");

                responder.send().unwrap();
                let _ = tx_signal.send(());
            } else {
                panic!("Unexpected message received: {:?}", request);
            };
        };
        let request_fut = async {
            info!("Updating watchers");
            battery_manager.common_update_watchers(battery_info, wake_lease);
        };

        join(serve_fut, request_fut).await;
        rx_signal.await.unwrap();
        battery_manager.update_sender.close_channel();
        battery_manager._worker_task.await;
    }

    #[fuchsia::test]
    async fn test_run_watchers_channel_closed() {
        let (_dir, battery_manager) = create_manager();
        let mut battery_info: fpower::BatteryInfo = battery_manager.get_battery_info_copy();
        battery_info.level_percent = Some(50.0);

        let (watcher1_client_end, mut stream1) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        let watcher1 = watcher1_client_end.into_proxy();

        let (watcher2_client_end, mut stream2) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        let watcher2 = watcher2_client_end.into_proxy();

        battery_manager.add_watcher(watcher1);
        battery_manager.add_watcher(watcher2);

        let serve1_fut = async move {
            // first request should match first change notification sent
            // at 50%
            let request = stream1.try_next().await.unwrap();
            if let Some(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                info,
                wake_lease: None,
                responder,
            }) = request
            {
                let level = info.level_percent.unwrap().round() as u8;
                assert_eq!(level, 50);
                responder.send().unwrap();
            } else {
                panic!("Unexpected message received: {:?}", request);
            };
            // second should match subsequent notification at 60%
            let request = stream1.try_next().await.unwrap();
            if let Some(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                info,
                wake_lease: None,
                responder,
            }) = request
            {
                let level = info.level_percent.unwrap().round() as u8;
                assert_eq!(level, 60);
                responder.send().unwrap();
            } else {
                panic!("Unexpected message received: {:?}", request);
            };
        };

        let serve2_fut = async move {
            // first request should match first change notification sent
            // at 50%
            let request = stream2.try_next().await.unwrap();
            if let Some(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                info,
                wake_lease: None,
                responder,
            }) = request
            {
                let level = info.level_percent.unwrap().round() as u8;
                assert_eq!(level, 50);
                // but then we drop the channel...
                std::mem::drop(responder);
                std::mem::drop(stream2);
            } else {
                panic!("Unexpected message received: {:?}", request);
            };
        };

        let request_fut = async {
            battery_manager.common_update_watchers(battery_info.clone(), None);
            battery_info.level_percent = Some(60.0);
            battery_manager.common_update_watchers(battery_info, None);
        };

        join3(serve1_fut, serve2_fut, request_fut).await;
    }

    // This function acts as a fake watcher, processing FIDL messages
    fn fake_watcher(
        info_checker: impl Fn(fpower::BatteryInfo) + 'static,
        lease_checker: impl FnOnce(Option<zx::EventPair>) + 'static,
    ) -> fpower::BatteryInfoWatcherProxy {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::BatteryInfoWatcherMarker>();
        fasync::Task::local(async move {
            if let Ok(req) = stream.try_next().await {
                match req {
                    Some(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                        info,
                        wake_lease,
                        responder,
                    }) => {
                        info_checker(info);
                        lease_checker(wake_lease);
                        let _ = responder.send();
                    }
                    e => panic!("Unexpected request: {:?}", e),
                }
            }
        })
        .detach();

        proxy
    }

    #[fuchsia::test]
    async fn test_wait_on_updates() {
        // To guarantee the code in the fake_watcher gets executed to the end.
        let (tx_signal, rx_signal) = oneshot::channel();

        // Prepare the wake_lease. For the tx, we need to obtain its koid.
        let (tx, rx) = zx::EventPair::create();
        let token_info = tx.basic_info().unwrap();
        let tx_id = token_info.koid;
        let wake_lease = Some(rx);

        let (_dir, battery_manager) = create_manager();
        let battery_manager = Arc::new(battery_manager);
        let (update_tx, update_rx) = mpsc::unbounded();
        let (_consumer, mut published) = spawn_test_consumer(battery_manager.clone(), update_rx);

        // Create a client and server pair for the FIDL call to be used by the pair of
        // wait_on_updates(business logic) and on_change_battery_info(test)
        let (proxy, server_end) =
            fidl::endpoints::create_proxy::<fpower::BatteryInfoWatcherMarker>();

        // Set some battery info, and add a fake watcher.
        let mut updated_info = battery_manager.get_battery_info_copy();
        updated_info.level_percent = Some(100.0);
        updated_info.status = Some(fpower::BatteryStatus::Ok);
        battery_manager.add_watcher(fake_watcher(
            move |info| {
                assert_eq!(info.level_percent, Some(100.0));
                assert_eq!(info.status, Some(fpower::BatteryStatus::Ok));
            },
            move |lease| {
                let lease = lease.expect("Should not be None");
                let token_info = lease.basic_info().unwrap();
                let related_id = token_info.related_koid;
                assert_eq!(related_id, tx_id);
                info!("fake watcher ends checking lease");
                let _ = tx_signal.send(());
            },
        ));

        // The 'server' task: run wait_on_updates in the background
        let battery_clone = battery_manager.clone();
        let server_task = fasync::Task::local(async move {
            battery_clone.wait_on_updates(server_end, update_tx).await
        });

        let client_fut = async move {
            proxy.on_change_battery_info(&updated_info, wake_lease).await.unwrap();
        };

        // Run both the server task and client future concurrently
        let _ = join(server_task, client_fut).await;
        published.next().await.expect("update should be published");

        // After the futures complete, check the state of the BatteryManager
        let final_info = battery_manager.get_battery_info_copy();

        // Assert that the state was updated
        assert_eq!(final_info.level_percent, Some(100.0));
        assert_eq!(final_info.status, Some(fpower::BatteryStatus::Ok));

        rx_signal.await.unwrap();
    }

    // This function acts as a fake driver, provide battery info and lease.
    fn fake_driver(
        info: fpower::BatteryInfo,
        lease: Option<zx::EventPair>,
    ) -> fpower::BatteryInfoProviderProxy {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::BatteryInfoProviderMarker>();
        fasync::Task::local(async move {
            while let Ok(Some(req)) = stream.try_next().await {
                match req {
                    fpower::BatteryInfoProviderRequest::Watch { watcher, .. } => {
                        let watcher = watcher.into_proxy();
                        let duplicated_lease = duplicate_lease(lease.as_ref());
                        assert!(
                            watcher.on_change_battery_info(&info, duplicated_lease).await.is_ok()
                        );
                    }
                    e => panic!("Unexpected request: {:?}", e),
                }
            }
        })
        .detach();

        proxy
    }

    #[fuchsia::test]
    async fn test_start_watching_battery_info() -> Result<(), Error> {
        // To guarantee the code in the fake_watcher gets executed to the end.
        let (tx_signal, rx_signal) = oneshot::channel();

        // Prepare the wake_lease. For the tx, we need to obtain its koid.
        let (tx, rx) = zx::EventPair::create();
        let token_info = tx.basic_info()?;
        let tx_id = token_info.koid;
        let wake_lease = Some(rx);

        // Set some battery info, and add a fake watcher.
        let (_dir, battery_manager) = create_manager();
        let battery_manager = Arc::new(battery_manager);
        let (update_tx, update_rx) = mpsc::unbounded();
        let (_consumer, mut published) = spawn_test_consumer(battery_manager.clone(), update_rx);
        let mut updated_info = battery_manager.get_battery_info_copy();
        updated_info.level_percent = Some(100.0);
        updated_info.status = Some(fpower::BatteryStatus::Ok);
        updated_info.charge_source = Some(fpower::ChargeSource::Usb);
        updated_info.timestamp = Some(20);

        battery_manager.add_watcher(fake_watcher(
            move |info| {
                assert_eq!(info.level_percent, Some(100.0));
                assert_eq!(info.status, Some(fpower::BatteryStatus::Ok));
                let timestamp = info.timestamp.unwrap();
                assert_eq!(timestamp, 20);
            },
            move |lease| {
                let lease = lease.expect("Should not be None");
                let token_info = lease.basic_info().unwrap();
                let related_id = token_info.related_koid;
                assert_eq!(related_id, tx_id);
                info!("fake watcher ends checking lease");
                let _ = tx_signal.send(());
            },
        ));

        // test start_watching_battery_info
        let _ = battery_manager
            .start_watching_battery_info(
                BatteryInfoSource::ModernService(fake_driver(updated_info, wake_lease)),
                None,
                update_tx,
            )
            .await;
        published.next().await.expect("update should be published");

        // After the futures complete, check the state of the BatteryManager
        let final_info = battery_manager.get_battery_info_copy();

        // Assert that the state was updated
        assert_eq!(final_info.level_percent, Some(100.0));
        assert_eq!(final_info.status, Some(fpower::BatteryStatus::Ok));

        rx_signal.await.unwrap();
        Ok(())
    }

    // This function acts as a fake driver for the new fuchsia.hardware.power.battery protocol.
    // It uses the HangingGet server crate to correctly mimic hanging get behavior and avoid
    // tight busy loops in the test.
    //
    // `get_status_override`, when set, is what `GetStatus` returns; `info` is still what `Watch`
    // reports. That lets a test distinguish a pushed snapshot from an on-demand re-read.
    fn fake_battery_driver_new(
        info: fbattery::Status,
        spec: fbattery::Spec,
        wake_lease: Option<zx::EventPair>,
        get_status_override: Option<fbattery::Status>,
    ) -> fbattery::BatteryProxy {
        struct State {
            status: fbattery::Status,
            wake_lease: std::sync::Mutex<Option<zx::EventPair>>,
        }

        let mut hanging_get = HangingGet::new(
            State { status: info.clone(), wake_lease: std::sync::Mutex::new(wake_lease) },
            |state: &State, responder: fbattery::BatteryWatchResponder| {
                let status = &state.status;
                let lease = state.wake_lease.lock().unwrap().take();
                responder.send(Ok((status, lease))).is_ok()
            },
        );

        let publisher = hanging_get.new_publisher();
        let subscriber = hanging_get.new_subscriber();

        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        fasync::Task::local(async move {
            let _publisher = publisher; // Keep alive
            let get_status_response = get_status_override.unwrap_or_else(|| info.clone());
            while let Ok(Some(req)) = stream.try_next().await {
                match req {
                    fbattery::BatteryRequest::GetSpec { responder } => {
                        let _ = responder.send(Ok(&spec));
                    }
                    fbattery::BatteryRequest::GetStatus { responder } => {
                        let _ = responder.send(Ok(&get_status_response));
                    }
                    fbattery::BatteryRequest::ConfigureWatch { options, responder } => {
                        let _ = responder.send(Ok(&options));
                    }
                    fbattery::BatteryRequest::Watch { lease, responder, .. } => {
                        let _ = lease;
                        if let Err(e) = subscriber.register(responder) {
                            error!("Failed to register watcher: {:?}", e);
                        }
                    }
                    _ => panic!("Unexpected request"),
                }
            }
        })
        .detach();
        proxy
    }

    #[fuchsia::test]
    async fn test_wait_on_new_driver_updates() {
        let (_dir, battery_manager) = create_manager();

        let (_tx, rx) = zx::EventPair::create();
        let info = fbattery::Status {
            level_percent: Some(100.0),
            current_ua: Some(1000000),
            voltage_uv: Some(4200000),
            ..Default::default()
        };

        let spec = fbattery::Spec { design_capacity_uah: Some(5000000), ..Default::default() };

        let proxy = fake_battery_driver_new(info, spec, Some(rx), None);

        let battery_manager = Arc::new(battery_manager);
        let (update_tx, update_rx) = mpsc::unbounded();
        let (_consumer, mut published) = spawn_test_consumer(battery_manager.clone(), update_rx);
        let bm_clone = battery_manager.clone();

        // We need to run wait_on_new_driver_updates and then check if the info was updated.
        // Since it's a loop, we'll run it in a task.
        let _server_task = fasync::Task::local(async move {
            let _ = bm_clone.wait_on_new_driver_updates(proxy, None, update_tx).await;
        });

        published.next().await.expect("update should be published");

        let battery_info = battery_manager.get_battery_info_copy();
        assert_eq!(battery_info.level_percent, Some(100.0));
        assert_eq!(battery_info.charge_status, Some(fpower::ChargeStatus::Charging));
        assert_eq!(battery_info.status, Some(fpower::BatteryStatus::Ok));
        assert_eq!(battery_info.present_voltage_mv, Some(4200));
        assert_eq!(battery_info.present_charging_current_ua, Some(1000000));

        // Check if battery spec was applied
        assert_eq!(battery_info.battery_spec.unwrap().design_capacity_uah, Some(5000000));
    }

    /// Serves a battery driver whose first `Watch` completes with `status` once the test uses the
    /// returned sender, and whose later `Watch` calls stay pending. The driver is served for as
    /// long as the returned task lives.
    fn battery_driver_pushing_on_request(
        status: fbattery::Status,
    ) -> (fbattery::BatteryProxy, oneshot::Sender<()>, fasync::Task<()>) {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        let (push, push_requested) = oneshot::channel();
        let driver = fasync::Task::local(async move {
            let mut push_requested = Some(push_requested);
            let mut pending_watches = Vec::new();
            while let Ok(Some(request)) = stream.try_next().await {
                match request {
                    fbattery::BatteryRequest::GetSpec { responder } => {
                        let _ = responder.send(Ok(&fbattery::Spec::default()));
                    }
                    fbattery::BatteryRequest::ConfigureWatch { options, responder } => {
                        let _ = responder.send(Ok(&options));
                    }
                    fbattery::BatteryRequest::Watch { responder, .. } => {
                        match push_requested.take() {
                            Some(push_requested) => {
                                let _ = push_requested.await;
                                let _ = responder.send(Ok((&status, None)));
                            }
                            None => pending_watches.push(responder),
                        }
                    }
                    request => panic!("Unexpected battery driver request: {request:?}"),
                }
            }
        });
        (proxy, push, driver)
    }

    /// Verifies that a battery `Watch` push and the samples taken around it are applied in the
    /// order that is known: a sample whose read was sent before the push arrived is dropped, and
    /// one whose read was sent after it arrived is applied after the push.
    #[fuchsia::test]
    async fn test_battery_push_and_samples_are_applied_in_order() {
        let (_dir, battery_manager) = create_manager();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        let pushed = fbattery::Status {
            present: Some(true),
            level_percent: Some(80.0),
            voltage_uv: Some(4_000_000),
            current_ua: Some(-500_000),
            ..Default::default()
        };
        let (proxy, request_push, _driver) = battery_driver_pushing_on_request(pushed.clone());

        // No consumer runs, so that updates stay on the queue until the test applies them.
        let battery_manager = Arc::new(battery_manager);
        let (update_tx, mut update_rx) = mpsc::unbounded();
        let battery_manager_for_watch = battery_manager.clone();
        let _watch_task = fasync::Task::local(async move {
            let _ =
                battery_manager_for_watch.wait_on_new_driver_updates(proxy, None, update_tx).await;
        });
        let connected = update_rx.next().await.expect("driver should connect");
        assert!(matches!(connected, DriverUpdate::BatteryConnected { .. }));
        assert!(!battery_manager.apply_update(connected).await);

        // One sample is read before the driver pushes, and another after the push has arrived.
        let older = fbattery::Status { level_percent: Some(90.0), ..pushed.clone() };
        let in_flight = battery_manager.cache.battery_sample(&older, None);
        request_push.send(()).unwrap();
        let push = update_rx.next().await.expect("driver should push its status");
        assert!(matches!(push, DriverUpdate::BatteryStatus { .. }));
        let newer = fbattery::Status { level_percent: Some(70.0), ..pushed.clone() };
        let after_push = battery_manager.cache.battery_sample(&newer, None);

        // The push is first on the queue and is applied first.
        assert!(battery_manager.apply_update(push).await);
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(80.0));

        // The sample that was in flight when the push arrived may be older, and is dropped.
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(in_flight)).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&pushed)));

        // The sample that was read after the push arrived is newer, and is applied after it.
        assert!(battery_manager.apply_update(DriverUpdate::Sampled(after_push)).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&newer)));
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(70.0));
    }

    #[fuchsia::test]
    async fn test_process_battery_info_records_polished_vs_raw() {
        let (_dir, battery_manager) = create_manager();

        // Raw level 3.0 should be polished to 0.0 (by InitialScaler)
        let raw_level = 3.0;
        let info = fpower::BatteryInfo {
            level_percent: Some(raw_level),
            charge_status: Some(fpower::ChargeStatus::Discharging),
            ..Default::default()
        };

        battery_manager
            .apply_update(DriverUpdate::LegacyBatteryInfo { info, wake_lease: None })
            .await;

        // Verify recordings in Inspect
        let global_inspector = inspect::component::inspector();
        assert_data_tree!(global_inspector, root: contains {
            power_observability_state_recorders: contains {
                raw_level_percent: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![3u64],
                            }
                        }
                    }
                },
                level_percent: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![0u64],
                            }
                        }
                    }
                },
                charge_status: contains {
                    metadata: contains {
                        name: "charge_status",
                        type: "enum",
                    },
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![2u64],
                            }
                        }
                    }
                },
            }
        });
    }

    #[fuchsia::test]
    async fn test_start_watching_battery_info_driver_disconnected() -> Result<(), Error> {
        let (_dir, battery_manager) = create_manager();

        let (proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::BatteryInfoProviderMarker>();

        // Drop the stream immediately to simulate driver disconnect
        drop(stream);

        let (update_tx, _update_rx) = mpsc::unbounded();
        let _ = battery_manager
            .start_watching_battery_info(BatteryInfoSource::ModernService(proxy), None, update_tx)
            .await;

        let global_inspector = inspect::component::inspector();
        assert_data_tree!(global_inspector, root: contains {
            power_observability_state_recorders: contains {
                battery_level_fault: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![0u64, 2u64],
                            }
                        }
                    }
                }
            }
        });
        Ok(())
    }

    // Note: Must be `async fn` because `create_manager()` spawns an `fasync::Task`,
    // which requires `#[fuchsia::test]` to initialize a Fuchsia async executor.
    #[fuchsia::test]
    async fn test_update_simulation_toggles_simulated_overrides() {
        let (_dir, battery_manager) = create_manager();

        // Ensure we are initially in real mode (not simulating)
        assert_eq!(battery_manager.is_simulating(), false);
        assert!(battery_manager.simulated_overrides.borrow().is_none());

        let mut simulated_info = fpower::BatteryInfo::default();
        simulated_info.level_percent = Some(42.0);
        battery_manager.update_simulation(Some(simulated_info));
        assert_eq!(battery_manager.is_simulating(), true);
        assert_eq!(
            battery_manager.simulated_overrides.borrow().as_ref().and_then(|o| o.level_percent),
            Some(42.0)
        );

        battery_manager.update_simulation(None);
        assert_eq!(battery_manager.is_simulating(), false);
        assert!(battery_manager.simulated_overrides.borrow().is_none());
    }

    // Note: Must be `async fn` because `create_manager()` spawns an `fasync::Task`,
    // which requires `#[fuchsia::test]` to initialize a Fuchsia async executor.
    #[fuchsia::test]
    async fn test_update_cached_battery_info_updates_real_cache() {
        let (_dir, battery_manager) = create_manager();

        // Switch to simulating mode
        battery_manager.update_simulation(Some(fpower::BatteryInfo::default()));
        assert_eq!(battery_manager.is_simulating(), true);

        // Even though is_simulating() is true, cached_battery_info should still be updated.
        let mut real_info = fpower::BatteryInfo::default();
        real_info.level_percent = Some(84.0);
        battery_manager.update_cached_battery_info(real_info, None);
        assert_eq!(battery_manager.cached_battery_info.borrow().level_percent, Some(84.0));
    }

    fn fake_charger_driver(
        status: fcharger::Status,
        spec: fcharger::Spec,
    ) -> fcharger::ChargerProxy {
        struct State {
            status: fcharger::Status,
        }

        let mut hanging_get = HangingGet::new(
            State { status: status.clone() },
            |state: &State, responder: fcharger::ChargerWatchResponder| {
                responder.send(Ok((&state.status, None))).is_ok()
            },
        );

        let publisher = hanging_get.new_publisher();
        let subscriber = hanging_get.new_subscriber();

        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fcharger::ChargerMarker>();
        fasync::Task::local(async move {
            let _publisher = publisher; // Keep alive
            while let Ok(Some(req)) = stream.try_next().await {
                match req {
                    fcharger::ChargerRequest::GetSpec { responder } => {
                        let _ = responder.send(Ok(&spec));
                    }
                    fcharger::ChargerRequest::GetStatus { responder } => {
                        let _ = responder.send(Ok(&status));
                    }
                    fcharger::ChargerRequest::ConfigureWatch { options, responder } => {
                        let _ = responder.send(Ok(&options));
                    }
                    fcharger::ChargerRequest::Watch { responder, .. } => {
                        if let Err(e) = subscriber.register(responder) {
                            error!("Failed to register charger watcher: {:?}", e);
                        }
                    }
                    _ => panic!("Unexpected charger request"),
                }
            }
        })
        .detach();
        proxy
    }

    #[fuchsia::test]
    async fn test_wait_on_charger_driver_updates() {
        let (_dir, battery_manager) = create_manager();

        let status = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            input_voltage_uv: Some(5000000),
            input_current_ua: Some(1500000),
            ..Default::default()
        };
        let spec = fcharger::Spec {
            max_charge_current_ua: Some(3000000),
            max_charge_voltage_uv: Some(4400000),
            model: Some("MAX77779".to_string()),
            ..Default::default()
        };

        let proxy = fake_charger_driver(status, spec);

        let battery_manager = Arc::new(battery_manager);
        let (update_tx, update_rx) = mpsc::unbounded();
        let (_consumer, mut published) = spawn_test_consumer(battery_manager.clone(), update_rx);
        let bm_clone = battery_manager.clone();

        let _server_task = fasync::Task::local(async move {
            let _ = bm_clone.wait_on_charger_driver_updates(proxy, None, update_tx).await;
        });

        published.next().await.expect("update should be published");

        let battery_info = battery_manager.get_battery_info_copy();
        assert_eq!(battery_info.charge_source, Some(fpower::ChargeSource::Usb));
        assert_eq!(battery_info.charge_status, Some(fpower::ChargeStatus::Charging));
    }

    #[fuchsia::test]
    async fn test_charger_change_refreshes_battery_status() {
        let (_dir, battery_manager) = create_manager();

        let initial_battery_info = fbattery::Status {
            level_percent: Some(50.0),
            present: Some(true),
            voltage_uv: Some(3800_000),
            current_ua: Some(-200_000),
            ..Default::default()
        };
        // `GetStatus` reports charging current, so a successful re-read is distinguishable from
        // the initial `Watch` snapshot.
        let refreshed_battery_info =
            fbattery::Status { current_ua: Some(1_000_000), ..initial_battery_info.clone() };
        let battery_spec =
            fbattery::Spec { design_capacity_uah: Some(5000000), ..Default::default() };
        let battery_proxy = fake_battery_driver_new(
            initial_battery_info,
            battery_spec,
            None,
            Some(refreshed_battery_info),
        );

        let battery_manager = Arc::new(battery_manager);
        let (update_tx, update_rx) = mpsc::unbounded();
        let (_consumer, mut published) = spawn_test_consumer(battery_manager.clone(), update_rx);

        let bm_for_battery = battery_manager.clone();
        let battery_update_tx = update_tx.clone();
        let _battery_task = fasync::Task::local(async move {
            let _ = bm_for_battery
                .wait_on_new_driver_updates(battery_proxy, None, battery_update_tx)
                .await;
        });

        published.next().await.expect("battery update should be published");

        let charger_status = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        };
        let charger_spec = fcharger::Spec::default();
        let charger_proxy = fake_charger_driver(charger_status, charger_spec);

        let bm_for_charger = battery_manager.clone();
        let _charger_task = fasync::Task::local(async move {
            let _ =
                bm_for_charger.wait_on_charger_driver_updates(charger_proxy, None, update_tx).await;
        });

        published.next().await.expect("charger update should be published");

        let battery_info = battery_manager.get_battery_info_copy();
        assert_eq!(battery_info.charge_source, Some(fpower::ChargeSource::Usb));
        assert_eq!(battery_info.charge_status, Some(fpower::ChargeStatus::Charging));
        assert_eq!(battery_info.level_percent, Some(49.0));
        assert_eq!(battery_info.present_charging_current_ua, Some(1_000_000));

        // Governors are served the re-read battery status too.
        let governor_battery = connect_governor_battery(&battery_manager);
        let status = governor_battery.get_status().await.unwrap().unwrap();
        assert_eq!(status.current_ua, Some(1_000_000));
    }

    /// Verifies that a charger update that leaves the supply unchanged but completes a governor's
    /// `Charger.Watch` re-reads the battery before it is published, so that the governor's
    /// `Battery.GetStatus` then returns the re-read status.
    #[fuchsia::test]
    async fn test_charger_update_for_governor_refreshes_battery_first() {
        let (_dir, battery_manager) = create_manager();
        let cache = battery_manager.cache();

        // A battery driver whose `GetStatus` reports a higher current on every read, so each read
        // is distinguishable.
        let (battery_proxy, mut battery_stream) =
            fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        let reads = Rc::new(std::cell::Cell::new(0));
        let read_current_ua = |read: i32| read * 100_000;
        let driver_reads = reads.clone();
        let _battery_driver = fasync::Task::local(async move {
            while let Ok(Some(request)) = battery_stream.try_next().await {
                if let fbattery::BatteryRequest::GetStatus { responder } = request {
                    driver_reads.set(driver_reads.get() + 1);
                    let status = fbattery::Status {
                        current_ua: Some(read_current_ua(driver_reads.get())),
                        ..Default::default()
                    };
                    let _ = responder.send(Ok(&status));
                }
            }
        });
        cache.battery_connected(None, Subscription::from_driver(None, None, None), battery_proxy);
        let charger_subscription = Subscription::from_driver(
            Some(fcharger::Status {
                online: Some(true),
                charge_phase: Some(fcharger::ChargePhase::None),
                ..Default::default()
            }),
            None,
            None,
        );
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        cache.charger_connected(None, charger_subscription, charger_proxy);

        let charger_status = |charge_phase| fcharger::Status {
            online: Some(true),
            charge_phase: Some(charge_phase),
            ..Default::default()
        };
        battery_manager
            .apply_update(DriverUpdate::ChargerStatus {
                status: charger_status(fcharger::ChargePhase::Fast),
                wake_lease: None,
            })
            .await;

        // A governor watching every charger field has seen the current charger status.
        let governor_charger = connect_governor_charger(&battery_manager);
        let _ = governor_charger.watch(None).await.unwrap().unwrap();
        let governor_battery = connect_governor_battery(&battery_manager);
        let reads_before = reads.get();

        // Only the charge phase changes, which completes the governor's `Watch`.
        let watch = governor_charger.watch(None);
        battery_manager
            .apply_update(DriverUpdate::ChargerStatus {
                status: charger_status(fcharger::ChargePhase::Taper),
                wake_lease: None,
            })
            .await;
        let (status, _) = watch.await.unwrap().unwrap();
        assert_eq!(status.charge_phase, Some(fcharger::ChargePhase::Taper));
        assert_eq!(reads.get(), reads_before + 1);
        assert_eq!(
            governor_battery.get_status().await.unwrap().unwrap().current_ua,
            Some(read_current_ua(reads.get()))
        );
    }

    /// Verifies that the battery is re-read before a charger update that changes the supply or
    /// would complete a governor's `Watch`, but not before a charge phase change no governor
    /// watches.
    #[fuchsia::test]
    async fn test_charger_update_needs_battery() {
        let (_dir, battery_manager) = create_manager();
        let subscription = Subscription::from_driver(
            Some(fcharger::Status {
                online: Some(true),
                charge_phase: Some(fcharger::ChargePhase::None),
                ..Default::default()
            }),
            None,
            None,
        );
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        battery_manager.cache.charger_connected(None, subscription, charger_proxy);
        let charger_status = |online, charge_phase| fcharger::Status {
            online: Some(online),
            charge_phase: Some(charge_phase),
            ..Default::default()
        };
        let fast = charger_status(true, fcharger::ChargePhase::Fast);
        let taper = charger_status(true, fcharger::ChargePhase::Taper);
        let offline = charger_status(false, fcharger::ChargePhase::None);

        assert!(battery_manager.charger_update_needs_battery(&fast));
        battery_manager.cache.publish_charger(&fast, None);
        assert!(!battery_manager.charger_update_needs_battery(&taper));
        assert!(battery_manager.charger_update_needs_battery(&offline));

        // The charge phase completes the `Watch` of a governor watching every field.
        let charger = connect_governor_charger(&battery_manager);
        let _ = charger.watch(None).await.unwrap().unwrap();
        assert!(battery_manager.charger_update_needs_battery(&taper));

        // A governor watching only `online` is not.
        let options = fcharger::WatchOptions {
            interest: Some(fcharger::Status { online: Some(true), ..Default::default() }),
            ..Default::default()
        };
        let _ = charger.configure_watch(&options).await.unwrap().unwrap();
        assert!(!battery_manager.charger_update_needs_battery(&taper));
        assert!(battery_manager.charger_update_needs_battery(&offline));
    }

    /// Serves a charger driver whose first `Watch` completes with `status` once the test uses the
    /// returned sender, and whose later `Watch` calls stay pending. The driver is served for as
    /// long as the returned task lives.
    fn charger_driver_pushing_on_request(
        status: fcharger::Status,
    ) -> (fcharger::ChargerProxy, oneshot::Sender<()>, fasync::Task<()>) {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fcharger::ChargerMarker>();
        let (push, push_requested) = oneshot::channel();
        let driver = fasync::Task::local(async move {
            let mut push_requested = Some(push_requested);
            let mut pending_watches = Vec::new();
            while let Ok(Some(request)) = stream.try_next().await {
                match request {
                    fcharger::ChargerRequest::GetSpec { responder } => {
                        let _ = responder.send(Ok(&fcharger::Spec::default()));
                    }
                    fcharger::ChargerRequest::ConfigureWatch { options, responder } => {
                        let _ = responder.send(Ok(&options));
                    }
                    fcharger::ChargerRequest::Watch { responder, .. } => {
                        match push_requested.take() {
                            Some(push_requested) => {
                                let _ = push_requested.await;
                                let _ = responder.send(Ok((&status, None)));
                            }
                            None => pending_watches.push(responder),
                        }
                    }
                    request => panic!("Unexpected charger driver request: {request:?}"),
                }
            }
        });
        (proxy, push, driver)
    }

    /// Verifies that a charger sample which was in flight when the charger's `Watch` push arrived
    /// is dropped, and that the push does not affect a battery sample taken at the same time.
    #[fuchsia::test]
    async fn test_charger_push_drops_charger_sample_in_flight() {
        let (_dir, battery_manager) = create_manager();
        connect_unread_battery_driver(&battery_manager);
        let battery = fbattery::Status {
            level_percent: Some(80.0),
            current_ua: Some(-200_000),
            ..Default::default()
        };
        battery_manager.cache.publish_battery(&battery, None);

        let pushed = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        };
        let (charger_proxy, request_push, _driver) =
            charger_driver_pushing_on_request(pushed.clone());

        // No consumer runs, so that updates stay on the queue until the test applies them.
        let battery_manager = Arc::new(battery_manager);
        let (update_tx, mut update_rx) = mpsc::unbounded();
        let battery_manager_for_watch = battery_manager.clone();
        let _watch_task = fasync::Task::local(async move {
            let _ = battery_manager_for_watch
                .wait_on_charger_driver_updates(charger_proxy, None, update_tx)
                .await;
        });
        let connected = update_rx.next().await.expect("driver should connect");
        assert!(matches!(connected, DriverUpdate::ChargerConnected { .. }));
        assert!(!battery_manager.apply_update(connected).await);

        // The cached charger status differs from the push in the charge phase alone, so that
        // the battery is not re-read for the push.
        let charger_older =
            fcharger::Status { charge_phase: Some(fcharger::ChargePhase::Taper), ..pushed.clone() };
        battery_manager.cache.publish_charger(&charger_older, None);

        // Both drivers are read for a sample before the charger pushes.
        let charger_in_flight = battery_manager.cache.charger_sample(&charger_older, None);
        let battery_sampled = fbattery::Status { level_percent: Some(79.0), ..battery };
        let battery_in_flight = battery_manager.cache.battery_sample(&battery_sampled, None);
        request_push.send(()).unwrap();
        let push = update_rx.next().await.expect("driver should push its status");
        assert!(matches!(push, DriverUpdate::ChargerStatus { .. }));

        // The push is applied first.
        assert!(battery_manager.apply_update(push).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.charger, Some(&pushed)));

        // The charger sample may be older than the push, and is dropped. The battery sample is
        // applied.
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(charger_in_flight)).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.charger, Some(&pushed)));
        let _ = battery_manager.apply_update(DriverUpdate::Sampled(battery_in_flight)).await;
        battery_manager
            .cache
            .with_cached(|cached| assert_eq!(cached.battery, Some(&battery_sampled)));
    }

    /// Returns a battery manager whose battery driver holds its `GetStatus` replies, with a
    /// charger driver that has yet to report a status, so that the next charger update needs the
    /// battery to be re-read, and the battery status that it has cached.
    fn manager_with_held_battery_driver() -> (TempDir, BatteryManager, HeldReads, fbattery::Status)
    {
        let (dir, battery_manager) = create_manager();
        let (battery_proxy, battery_reads) = held_battery_driver(Rc::default());
        battery_manager.cache.battery_connected(
            None,
            Subscription::from_driver(None, None, None),
            battery_proxy,
        );
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        battery_manager.cache.charger_connected(
            None,
            Subscription::from_driver(None, None, None),
            charger_proxy,
        );
        let cached_battery = fbattery::Status {
            level_percent: Some(80.0),
            current_ua: Some(-200_000),
            ..Default::default()
        };
        battery_manager.cache.publish_battery(&cached_battery, None);
        (dir, battery_manager, battery_reads, cached_battery)
    }

    /// A charger update that reports the charger online.
    fn charger_online_update() -> DriverUpdate {
        DriverUpdate::ChargerStatus {
            status: fcharger::Status { online: Some(true), ..Default::default() },
            wake_lease: None,
        }
    }

    /// Verifies that a battery sample whose read was sent before the battery was re-read for a
    /// charger update is dropped, so that it does not replace the re-read status.
    #[fuchsia::test]
    async fn test_battery_reread_drops_battery_sample_in_flight() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();

        let older = fbattery::Status { level_percent: Some(81.0), ..cached_battery.clone() };
        let in_flight = battery_manager.cache.battery_sample(&older, None);

        let reread = fbattery::Status { current_ua: Some(1_000_000), ..cached_battery };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&reread)).unwrap();
        };
        let (applied, ()) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&reread)));

        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(in_flight)).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&reread)));
    }

    /// A `status` push from the battery driver that arrives now with `wake_lease`.
    fn battery_push_with_lease(
        battery_manager: &BatteryManager,
        status: fbattery::Status,
        wake_lease: zx::EventPair,
    ) -> DriverUpdate {
        DriverUpdate::BatteryStatus {
            status,
            sequence: battery_manager.cache.battery_push_arrived(Some(&wake_lease)),
            wake_lease: Some(wake_lease),
        }
    }

    /// Verifies that a battery push which arrived before the battery was re-read for a charger
    /// update, and waits on the queue behind that update, is dropped when it is applied, so that
    /// it does not replace the re-read status. The charger update has no wake lease, so watchers
    /// are sent the re-read status under the wake lease of the push.
    #[fuchsia::test]
    async fn test_battery_push_queued_before_reread_is_dropped() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());

        let older = fbattery::Status { level_percent: Some(79.0), ..cached_battery.clone() };
        let (lease, lease_peer) = zx::EventPair::create();
        let lease_koid = lease.koid().unwrap();
        let queued_push = battery_push_with_lease(&battery_manager, older, lease);

        let reread = fbattery::Status {
            level_percent: Some(78.0),
            current_ua: Some(1_000_000),
            ..cached_battery
        };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&reread)).unwrap();
        };
        let (applied, ()) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&reread)));
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(78.0));
        let wake_lease = wake_lease.expect("the re-read carries the overtaken push's wake lease");
        assert_eq!(wake_lease.koid().unwrap(), lease_koid);

        // The push is dropped, and nothing but the watcher holds its lease any more.
        assert!(!battery_manager.apply_update(queued_push).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&reread)));
        assert!(!is_released(&lease_peer));
        drop(wake_lease);
        let _ =
            fasync::OnSignals::new(&lease_peer, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
    }

    /// Verifies that when the charger update that causes a battery re-read has a wake lease,
    /// watchers are sent the re-read status under it, and the wake lease of a battery push that
    /// the re-read overtakes is released when the push is dropped.
    #[fuchsia::test]
    async fn test_battery_push_dropped_after_reread_with_charger_lease() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());

        let older = fbattery::Status { level_percent: Some(79.0), ..cached_battery.clone() };
        let (push_lease, push_lease_peer) = zx::EventPair::create();
        let queued_push = battery_push_with_lease(&battery_manager, older, push_lease);

        let (charger_lease, _charger_lease_peer) = zx::EventPair::create();
        let charger_lease_koid = charger_lease.koid().unwrap();
        let charger_update = DriverUpdate::ChargerStatus {
            status: fcharger::Status { online: Some(true), ..Default::default() },
            wake_lease: Some(charger_lease),
        };
        let reread = fbattery::Status { level_percent: Some(78.0), ..cached_battery };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&reread)).unwrap();
        };
        let (applied, ()) = join(battery_manager.apply_update(charger_update), during_read).await;
        assert!(applied);
        let (_, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        let wake_lease = wake_lease.expect("the charger update carries its wake lease");
        assert_eq!(wake_lease.koid().unwrap(), charger_lease_koid);

        assert!(!battery_manager.apply_update(queued_push).await);
        assert!(is_released(&push_lease_peer));
    }

    /// Verifies that the battery re-read on resume overtakes a battery push that waits on the
    /// queue, and that when the resume has no wake lease, watchers are sent the re-read status
    /// under the wake lease of that push.
    #[fuchsia::test]
    async fn test_resume_poll_without_lease_uses_lease_of_overtaken_push() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());

        let older = fbattery::Status { level_percent: Some(79.0), ..cached_battery.clone() };
        let (lease, lease_peer) = zx::EventPair::create();
        let lease_koid = lease.koid().unwrap();
        let queued_push = battery_push_with_lease(&battery_manager, older, lease);

        let reread = fbattery::Status { level_percent: Some(78.0), ..cached_battery };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&reread)).unwrap();
        };
        let resumed = DriverUpdate::Resumed { wake_lease: None };
        let (applied, ()) = join(battery_manager.apply_update(resumed), during_read).await;
        assert!(applied);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&reread)));
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(78.0));
        let wake_lease = wake_lease.expect("the re-read carries the overtaken push's wake lease");
        assert_eq!(wake_lease.koid().unwrap(), lease_koid);

        // The push is dropped, and nothing but the watcher holds its lease any more.
        assert!(!battery_manager.apply_update(queued_push).await);
        assert!(!is_released(&lease_peer));
        drop(wake_lease);
        let _ =
            fasync::OnSignals::new(&lease_peer, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
    }

    /// Returns a battery manager with `config` whose battery driver holds its `GetStatus`
    /// replies and has pushed `pushes`, which have been polished, with a `BatteryInfo` watcher
    /// that has been notified of each push.
    async fn manager_with_polished_battery(
        config: crate::BatteryManagerConfig,
        pushes: &[fbattery::Status],
    ) -> (TempDir, BatteryManager, HeldReads, fpower::BatteryInfoWatcherRequestStream) {
        let (dir, battery_manager) = create_manager_with_config(config);
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        let (battery_proxy, battery_reads) = held_battery_driver(Rc::default());
        battery_manager.cache.battery_connected(
            None,
            Subscription::from_driver(None, None, None),
            battery_proxy,
        );
        for status in pushes {
            let push = battery_push(&battery_manager, status.clone());
            assert!(battery_manager.apply_update(push).await);
            let _ = next_watcher_push(&mut watcher_stream).await;
        }
        (dir, battery_manager, battery_reads, watcher_stream)
    }

    /// Configuration with which the reported level follows the raw level at once, so that the
    /// rate limiter never holds the level short of its target.
    fn unlimited_level_config() -> crate::BatteryManagerConfig {
        crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            rl_max_delta_soc: None,
            rl_max_time_s: None,
            ..Default::default()
        }
    }

    /// Applies a resume poll with `wake_lease` whose battery re-read returns `reread`, and
    /// returns whether watchers were updated.
    async fn apply_resume_poll(
        battery_manager: &BatteryManager,
        battery_reads: &mut HeldReads,
        reread: &fbattery::Status,
        wake_lease: Option<zx::EventPair>,
    ) -> bool {
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(reread)).unwrap();
        };
        let resumed = DriverUpdate::Resumed { wake_lease };
        let (applied, ()) = join(battery_manager.apply_update(resumed), during_read).await;
        applied
    }

    /// Verifies that a battery re-read on resume which repeats the status last polished is not
    /// polished again and releases the resume's wake lease, and that one which changes the
    /// status is polished.
    #[fuchsia::test]
    async fn test_resume_poll_of_polished_status_is_not_polished_again() {
        let status = discharging_battery(50.0);
        let (_dir, battery_manager, mut battery_reads, _watcher_stream) =
            manager_with_polished_battery(unlimited_level_config(), &[status.clone()]).await;
        assert!(!battery_manager.data_polisher.borrow().is_level_rate_limited());
        mark_cached_info(&battery_manager);

        let (lease, lease_peer) = zx::EventPair::create();
        assert!(
            !apply_resume_poll(&battery_manager, &mut battery_reads, &status, Some(lease)).await
        );
        assert!(is_released(&lease_peer));
        assert!(is_cached_info_marked(&battery_manager));

        // A re-read that changes the status is polished. Watchers act on no field that the
        // voltage changes, so they are not updated.
        let reread = fbattery::Status { voltage_uv: Some(3_800_000), ..status };
        assert!(!apply_resume_poll(&battery_manager, &mut battery_reads, &reread, None).await);
        assert!(!is_cached_info_marked(&battery_manager));
    }

    /// Verifies that a battery re-read on resume which repeats the status last polished is
    /// polished again while the rate limiter holds the level short of its target.
    #[fuchsia::test]
    async fn test_resume_poll_of_polished_status_is_polished_again_while_rate_limited() {
        // A drop from 5% to 1% is more than the rate limiter lets through at once.
        let status = discharging_battery(0.99);
        let (_dir, battery_manager, mut battery_reads, _watcher_stream) =
            manager_with_polished_battery(
                crate::BatteryManagerConfig {
                    shutdown_offset_percent: 0.0,
                    rl_max_delta_soc: Some(1.0),
                    rl_max_time_s: Some(100.0),
                    ..Default::default()
                },
                &[discharging_battery(5.0), status.clone()],
            )
            .await;
        assert!(battery_manager.data_polisher.borrow().is_level_rate_limited());
        mark_cached_info(&battery_manager);

        let _ = apply_resume_poll(&battery_manager, &mut battery_reads, &status, None).await;
        assert!(!is_cached_info_marked(&battery_manager));
    }

    /// Verifies that a resume poll which overtakes a battery push notifies watchers in its
    /// place, under the resume's wake lease, though the re-read changes no field they act on,
    /// and that the push is then dropped.
    #[fuchsia::test]
    async fn test_resume_poll_notifies_watchers_in_place_of_overtaken_push() {
        let status = discharging_battery(50.0);
        let (_dir, battery_manager, mut battery_reads, mut watcher_stream) =
            manager_with_polished_battery(unlimited_level_config(), &[status.clone()]).await;

        // A push that changes only the voltage waits on the queue, without a wake lease.
        let pushed = fbattery::Status { voltage_uv: Some(3_800_000), ..status };
        let queued_push = battery_push(&battery_manager, pushed.clone());

        let (lease, lease_peer) = zx::EventPair::create();
        assert!(
            apply_resume_poll(&battery_manager, &mut battery_reads, &pushed, Some(lease)).await
        );
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.present_voltage_mv, Some(3_800));
        assert_same_lease(
            &wake_lease.expect("the notification carries the resume's lease"),
            &lease_peer,
        );

        assert!(!battery_manager.apply_update(queued_push).await);
    }

    /// Verifies that a resume poll which repeats the cached status still notifies watchers if
    /// it overtakes a battery push: here the push that carries a wake lease for a status which
    /// a sample reported without one.
    #[fuchsia::test]
    async fn test_resume_poll_of_polished_status_notifies_watchers_in_place_of_overtaken_push() {
        let (_dir, battery_manager, mut battery_reads, mut watcher_stream) =
            manager_with_polished_battery(unlimited_level_config(), &[discharging_battery(50.0)])
                .await;

        // A sample without a wake lease reports a new level.
        let sampled = discharging_battery(49.0);
        let sample = battery_manager.cache.battery_sample(&sampled, None);
        assert!(battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(49.0));
        assert!(wake_lease.is_none());

        // The driver's push of that level waits on the queue with a wake lease.
        let (push_lease, push_lease_peer) = zx::EventPair::create();
        let queued_push = battery_push_with_lease(&battery_manager, sampled.clone(), push_lease);

        assert!(apply_resume_poll(&battery_manager, &mut battery_reads, &sampled, None).await);
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(49.0));
        assert_same_lease(
            &wake_lease.expect("the notification carries the overtaken push's lease"),
            &push_lease_peer,
        );

        assert!(!battery_manager.apply_update(queued_push).await);
    }

    /// Verifies that when a battery push with a wake lease arrives while the battery is being
    /// re-read for a charger update without one, watchers are still sent the re-read status
    /// under the wake lease of the push that the re-read overtakes, and that the later push is
    /// applied after the re-read.
    #[fuchsia::test]
    async fn test_reread_keeps_overtaken_push_lease_when_later_push_arrives() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());

        let older = fbattery::Status { level_percent: Some(79.0), ..cached_battery.clone() };
        let (overtaken_lease, _overtaken_lease_peer) = zx::EventPair::create();
        let overtaken_lease_koid = overtaken_lease.koid().unwrap();
        let overtaken_push = battery_push_with_lease(&battery_manager, older, overtaken_lease);

        let reread = fbattery::Status {
            level_percent: Some(78.0),
            current_ua: Some(1_000_000),
            ..cached_battery
        };
        let later = fbattery::Status { level_percent: Some(77.0), ..reread.clone() };
        let (later_lease, _later_lease_peer) = zx::EventPair::create();
        let during_read = async {
            let responder = battery_reads.next().await;
            let later_push = battery_push_with_lease(&battery_manager, later.clone(), later_lease);
            responder.send(Ok(&reread)).unwrap();
            later_push
        };
        let (applied, later_push) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(78.0));
        let wake_lease = wake_lease.expect("the re-read carries the overtaken push's wake lease");
        assert_eq!(wake_lease.koid().unwrap(), overtaken_lease_koid);

        assert!(!battery_manager.apply_update(overtaken_push).await);
        assert!(battery_manager.apply_update(later_push).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&later)));
    }

    /// Verifies that when two charger updates without a wake lease are applied ahead of a
    /// battery push with one, only the first battery re-read, which overtakes the push, is sent
    /// to watchers under the push's wake lease.
    #[fuchsia::test]
    async fn test_second_reread_does_not_reuse_overtaken_push_lease() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());

        let older = fbattery::Status { level_percent: Some(79.0), ..cached_battery.clone() };
        let (lease, _lease_peer) = zx::EventPair::create();
        let lease_koid = lease.koid().unwrap();
        let queued_push = battery_push_with_lease(&battery_manager, older, lease);

        let first_reread = fbattery::Status { level_percent: Some(78.0), ..cached_battery };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&first_reread)).unwrap();
        };
        let (applied, ()) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(78.0));
        let wake_lease = wake_lease.expect("the re-read carries the overtaken push's wake lease");
        assert_eq!(wake_lease.koid().unwrap(), lease_koid);

        let charger_offline = DriverUpdate::ChargerStatus {
            status: fcharger::Status { online: Some(false), ..Default::default() },
            wake_lease: None,
        };
        let second_reread = fbattery::Status { level_percent: Some(77.0), ..first_reread.clone() };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&second_reread)).unwrap();
        };
        let (applied, ()) = join(battery_manager.apply_update(charger_offline), during_read).await;
        assert!(applied);
        battery_manager
            .cache
            .with_cached(|cached| assert_eq!(cached.battery, Some(&second_reread)));
        let (_, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert!(wake_lease.is_none());

        assert!(!battery_manager.apply_update(queued_push).await);
        battery_manager
            .cache
            .with_cached(|cached| assert_eq!(cached.battery, Some(&second_reread)));
    }

    /// Verifies that a battery re-read does not make battery-manager drop the first push of a
    /// battery driver that connects after it, when that push already waits on the queue while
    /// the re-read is made with the driver before it.
    #[fuchsia::test]
    async fn test_battery_reread_does_not_drop_push_of_next_driver() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();

        // The driver change and the next driver's first push are queued behind a charger update.
        let first_push = fbattery::Status { level_percent: Some(60.0), ..cached_battery.clone() };
        let queued_push = battery_push(&battery_manager, first_push.clone());
        let (next_driver, _next_driver_stream) =
            fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        let next_driver_connected = DriverUpdate::BatteryConnected {
            spec: None,
            subscription: Subscription::from_driver(None, None, None),
            proxy: next_driver,
        };

        let reread = fbattery::Status { current_ua: Some(1_000_000), ..cached_battery };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&reread)).unwrap();
        };
        let (applied, ()) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        assert!(battery_manager.apply_update(DriverUpdate::BatteryGone).await);
        assert!(!battery_manager.apply_update(next_driver_connected).await);

        assert!(battery_manager.apply_update(queued_push).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&first_push)));
    }

    /// Verifies that a battery push which arrives while the battery is being re-read for a
    /// charger update is applied after the re-read.
    #[fuchsia::test]
    async fn test_battery_push_arriving_during_reread_is_applied() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();

        let reread = fbattery::Status { current_ua: Some(1_000_000), ..cached_battery.clone() };
        let pushed = fbattery::Status { level_percent: Some(81.0), ..reread.clone() };
        let during_read = async {
            let responder = battery_reads.next().await;
            let push = battery_push(&battery_manager, pushed.clone());
            responder.send(Ok(&reread)).unwrap();
            push
        };
        let (applied, push) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&reread)));

        assert!(battery_manager.apply_update(push).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&pushed)));
    }

    /// Verifies that a battery sample whose read is sent while the battery is being re-read for
    /// a charger update is applied after the re-read: the driver reads for it later.
    #[fuchsia::test]
    async fn test_battery_sample_sent_during_reread_is_applied() {
        let (_dir, battery_manager, mut battery_reads, cached_battery) =
            manager_with_held_battery_driver();

        let reread = fbattery::Status { current_ua: Some(1_000_000), ..cached_battery.clone() };
        let newer = fbattery::Status { level_percent: Some(81.0), ..reread.clone() };
        let during_read = async {
            let responder = battery_reads.next().await;
            let sample = battery_manager.cache.battery_sample(&newer, None);
            responder.send(Ok(&reread)).unwrap();
            sample
        };
        let (applied, sample) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&reread)));

        let _ = battery_manager.apply_update(DriverUpdate::Sampled(sample)).await;
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&newer)));
    }

    const GOVERNOR: &str = "governor";

    /// Connects to `battery_manager`'s cache as a governor's `Battery` client would.
    fn connect_governor_battery(battery_manager: &BatteryManager) -> fbattery::BatteryProxy {
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        let cache = battery_manager.cache();
        fasync::Task::local(async move {
            let _ = cache.serve_battery(GOVERNOR, stream).await;
        })
        .detach();
        proxy
    }

    /// Connects to `battery_manager`'s cache as a governor's `Charger` client would.
    fn connect_governor_charger(battery_manager: &BatteryManager) -> fcharger::ChargerProxy {
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<fcharger::ChargerMarker>();
        let cache = battery_manager.cache();
        fasync::Task::local(async move {
            let _ = cache.serve_charger(GOVERNOR, stream).await;
        })
        .detach();
        proxy
    }

    /// Connects a battery driver that is never read, so that `battery_manager` caches the battery
    /// statuses it is sent.
    fn connect_unread_battery_driver(battery_manager: &BatteryManager) {
        let (proxy, _) = fidl::endpoints::create_proxy::<fbattery::BatteryMarker>();
        battery_manager.cache.battery_connected(
            None,
            Subscription::from_driver(None, None, None),
            proxy,
        );
    }

    /// A `status` push from the battery driver that arrives now, without a wake lease.
    fn battery_push(battery_manager: &BatteryManager, status: fbattery::Status) -> DriverUpdate {
        DriverUpdate::BatteryStatus {
            status,
            sequence: battery_manager.cache.battery_push_arrived(None),
            wake_lease: None,
        }
    }

    /// Connects a battery driver that answers `GetStatus` with `read`, or fails it with `Io` if
    /// `read` is `None`. The driver is served for as long as the returned task lives.
    fn connect_read_battery_driver(
        battery_manager: &BatteryManager,
        read: Option<fbattery::Status>,
    ) -> fasync::Task<()> {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        battery_manager.cache.battery_connected(
            None,
            Subscription::from_driver(None, None, None),
            proxy,
        );
        fasync::Task::local(async move {
            while let Ok(Some(request)) = stream.try_next().await {
                if let fbattery::BatteryRequest::GetStatus { responder } = request {
                    let _ = responder.send(read.as_ref().ok_or(fbattery::Error::Io));
                }
            }
        })
    }

    /// Connects to `battery_manager` as a `BatteryManager` client would. The client is served for
    /// as long as the returned task lives.
    fn connect_client(
        battery_manager: &Arc<BatteryManager>,
    ) -> (fpower::BatteryManagerProxy, fasync::Task<()>) {
        let (proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::BatteryManagerMarker>();
        let battery_manager = battery_manager.clone();
        let server = fasync::Task::local(async move {
            let _ = battery_manager.serve(stream).await;
        });
        (proxy, server)
    }

    /// A battery status that a driver pushes, with every field `BatteryInfo` is built from.
    fn pushed_battery_status() -> fbattery::Status {
        fbattery::Status {
            present: Some(true),
            level_percent: Some(50.0),
            voltage_uv: Some(3_800_000),
            current_ua: Some(-200_000),
            temp_celsius: Some(25.0),
            remaining_capacity_uah: Some(2_500_000),
            full_charge_capacity_uah: Some(5_000_000),
            ..Default::default()
        }
    }

    /// A battery status that a driver returns on `GetStatus`. Every field differs from
    /// [`pushed_battery_status`], and the current and the temperature differ enough to change the
    /// charge status and the health built from them, so that each field of a `BatteryInfo` shows
    /// whether it is from the read or from the push.
    fn read_battery_status() -> fbattery::Status {
        fbattery::Status {
            present: Some(true),
            level_percent: Some(40.0),
            voltage_uv: Some(3_700_000),
            current_ua: Some(300_000),
            temp_celsius: Some(50.0),
            remaining_capacity_uah: Some(2_000_000),
            full_charge_capacity_uah: Some(4_900_000),
            ..Default::default()
        }
    }

    /// Verifies that `GetBatteryInfo` returns the telemetry it reads from the battery driver with
    /// the cached level, statuses and health, and that the read is neither stored nor sent to
    /// watchers.
    #[fuchsia::test]
    async fn test_get_battery_info_reads_battery_telemetry() {
        let (_dir, battery_manager) = create_manager();
        let battery_manager = Arc::new(battery_manager);
        let _driver = connect_read_battery_driver(&battery_manager, Some(read_battery_status()));
        let pushed = pushed_battery_status();
        assert!(battery_manager.apply_update(battery_push(&battery_manager, pushed.clone())).await);
        let cached = battery_manager.get_battery_info_copy();
        assert_eq!(cached.present_voltage_mv, Some(3_800));
        assert_eq!(cached.charge_status, Some(fpower::ChargeStatus::Discharging));
        assert_eq!(cached.health, Some(fpower::HealthStatus::Good));

        let (client, _server) = connect_client(&battery_manager);
        let (watcher_client, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        client.watch(watcher_client).unwrap();
        let (initial, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(initial, cached);

        let info = client.get_battery_info().await.unwrap();
        assert_eq!(
            info,
            fpower::BatteryInfo {
                present_voltage_mv: Some(3_700),
                present_charging_current_ua: Some(300_000),
                temperature_mc: Some(50_000),
                remaining_charge_uah: Some(2_000_000),
                full_capacity_uah: Some(4_900_000),
                ..cached.clone()
            }
        );

        // The read is not stored: governors and later copies of the info hold the pushed status.
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&pushed)));
        assert_eq!(battery_manager.get_battery_info_copy(), cached);

        // Watchers were not sent the read: the next info they are sent is that of the next push.
        let next_push = fbattery::Status { voltage_uv: Some(3_900_000), ..pushed };
        assert!(battery_manager.apply_update(battery_push(&battery_manager, next_push)).await);
        let (next, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(next.present_voltage_mv, Some(3_900));
    }

    /// Asserts that `errors` failed battery driver reads have been counted in Inspect.
    async fn assert_refresh_errors(errors: u64) {
        assert_data_tree!(inspect::component::inspector(), root: contains {
            diagnostics: contains {
                fidl_errors: contains {
                    battery_refresh_errors: errors,
                },
            },
        });
    }

    /// Verifies that `GetBatteryInfo` returns the cached telemetry and counts an error if the
    /// battery driver fails the read or goes away.
    #[fuchsia::test]
    async fn test_get_battery_info_returns_cached_telemetry_if_read_fails() {
        let (_dir, battery_manager) = create_manager();
        let driver = connect_read_battery_driver(&battery_manager, None);
        battery_manager.apply_update(battery_push(&battery_manager, pushed_battery_status())).await;
        let cached = battery_manager.get_battery_info_copy();
        assert_eq!(cached.present_voltage_mv, Some(3_800));

        assert_refresh_errors(0).await;

        // The driver answers the read with an error.
        assert_eq!(battery_manager.read_battery_info().await, cached);
        assert_refresh_errors(1).await;

        // The driver closes its channel, and no update has told battery-manager yet.
        drop(driver);
        assert_eq!(battery_manager.read_battery_info().await, cached);
        assert_refresh_errors(2).await;
    }

    /// Verifies that `GetBatteryInfo` returns the cached info without a read while no battery
    /// driver is connected, and while the cached info holds no telemetry that a read could
    /// replace: that of a battery that is not available, whose driver is connected and has yet
    /// to push a status.
    #[fuchsia::test]
    async fn test_get_battery_info_adds_no_telemetry_to_unavailable_battery() {
        let (_dir, battery_manager) = create_manager();
        let cached = battery_manager.get_battery_info_copy();
        assert_eq!(cached.status, Some(fpower::BatteryStatus::NotAvailable));
        assert_eq!(cached.present_voltage_mv, None);

        assert_eq!(battery_manager.read_battery_info().await, cached);

        // The driver fails a read, which is counted as an error. None is counted, so the driver
        // was not read.
        let _driver = connect_read_battery_driver(&battery_manager, None);
        assert_eq!(battery_manager.read_battery_info().await, cached);
        assert_refresh_errors(0).await;
    }

    /// Verifies that `refresh_battery_telemetry` leaves a field alone if the info lacks it or the
    /// read does not report it.
    #[fuchsia::test]
    fn test_refresh_battery_telemetry_needs_field_in_info_and_read() {
        let cached = fpower::BatteryInfo {
            present_voltage_mv: Some(3_800),
            temperature_mc: Some(25_000),
            ..Default::default()
        };
        let read = fbattery::Status {
            current_ua: Some(300_000),
            temp_celsius: Some(50.0),
            ..Default::default()
        };

        let mut info = cached.clone();
        refresh_battery_telemetry(&mut info, &read);

        assert_eq!(info, fpower::BatteryInfo { temperature_mc: Some(50_000), ..cached });
    }

    /// Verifies that simulated overrides apply over the telemetry `GetBatteryInfo` reads.
    #[fuchsia::test]
    async fn test_get_battery_info_applies_simulated_overrides_over_read() {
        let (_dir, battery_manager) = create_manager();
        let _driver = connect_read_battery_driver(&battery_manager, Some(read_battery_status()));
        battery_manager.apply_update(battery_push(&battery_manager, pushed_battery_status())).await;
        battery_manager.update_simulation(Some(fpower::BatteryInfo {
            present_voltage_mv: Some(4_000),
            ..Default::default()
        }));

        let info = battery_manager.read_battery_info().await;

        assert_eq!(info.present_voltage_mv, Some(4_000));
        assert_eq!(info.present_charging_current_ua, Some(300_000));
    }

    /// Verifies that `BatteryManager::apply_update` publishes battery driver statuses and
    /// disconnections to `Cache` so governors can read them.
    #[fuchsia::test]
    async fn test_driver_updates_feed_governor_telemetry() {
        const LEVEL_PERCENT: f32 = 50.0;
        let (_dir, battery_manager) = create_manager();
        let governor_battery = connect_governor_battery(&battery_manager);
        assert_matches!(governor_battery.get_status().await, Ok(Err(fbattery::Error::Io)));

        connect_unread_battery_driver(&battery_manager);
        let status = fbattery::Status { level_percent: Some(LEVEL_PERCENT), ..Default::default() };
        assert!(battery_manager.apply_update(battery_push(&battery_manager, status.clone())).await);
        assert_eq!(governor_battery.get_status().await.unwrap().unwrap(), status);

        assert!(battery_manager.apply_update(DriverUpdate::BatteryGone).await);
        assert_matches!(governor_battery.get_status().await, Ok(Err(fbattery::Error::Io)));
    }

    #[fuchsia::test]
    async fn test_battery_gone_publishes_not_available() {
        let (_dir, battery_manager) = create_manager();
        connect_unread_battery_driver(&battery_manager);
        let status = fbattery::Status {
            level_percent: Some(50.0),
            current_ua: Some(1_000_000),
            ..Default::default()
        };
        assert!(battery_manager.apply_update(battery_push(&battery_manager, status)).await);
        assert_eq!(battery_manager.get_battery_info_copy().status, Some(fpower::BatteryStatus::Ok));

        assert!(battery_manager.apply_update(DriverUpdate::BatteryGone).await);
        let info = battery_manager.get_battery_info_copy();
        assert_eq!(info.status, Some(fpower::BatteryStatus::NotAvailable));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Unknown));
        assert_eq!(info.level_percent, None);
    }

    /// Acknowledges the next `BatteryInfo` pushed to a watcher and returns it and its wake lease.
    async fn next_watcher_push(
        stream: &mut fpower::BatteryInfoWatcherRequestStream,
    ) -> (fpower::BatteryInfo, Option<zx::EventPair>) {
        match stream.try_next().await {
            Ok(Some(fpower::BatteryInfoWatcherRequest::OnChangeBatteryInfo {
                info,
                wake_lease,
                responder,
            })) => {
                responder.send().unwrap();
                (info, wake_lease)
            }
            other => panic!("Unexpected watcher request: {other:?}"),
        }
    }

    /// Verifies that a sample of the status that is already cached is not processed, and that
    /// `BatteryInfo` watchers are only notified of samples that change a field they act on.
    #[fuchsia::test]
    async fn test_sample_notifies_watchers_only_on_change() {
        const LEVEL_PERCENT: f32 = 50.0;
        const CHANGED_LEVEL_PERCENT: f32 = 40.0;
        const VOLTAGE_UV: u32 = 3_800_000;
        const VOLTAGE_MV: u32 = VOLTAGE_UV / 1000;
        const CHANGED_VOLTAGE_UV: u32 = 3_700_000;
        const CHANGED_VOLTAGE_MV: u32 = CHANGED_VOLTAGE_UV / 1000;

        let (_dir, battery_manager) = create_manager();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());

        // The cache publishes samples only for a connected driver.
        let (battery_proxy, _battery_server) =
            fidl::endpoints::create_proxy::<fbattery::BatteryMarker>();
        assert!(
            !battery_manager
                .apply_update(DriverUpdate::BatteryConnected {
                    spec: None,
                    subscription: Subscription::from_driver(None, None, None),
                    proxy: battery_proxy,
                })
                .await
        );

        let status = fbattery::Status {
            level_percent: Some(LEVEL_PERCENT),
            voltage_uv: Some(VOLTAGE_UV),
            ..Default::default()
        };
        assert!(battery_manager.apply_update(battery_push(&battery_manager, status.clone())).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // A sample of the status that is already cached is not processed.
        let unchanged = battery_manager.cache.battery_sample(&status, None);
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(unchanged)).await);

        // A sample that only changes telemetry updates the cached info without notifying and drops
        // its wake lease.
        let changed = fbattery::Status { voltage_uv: Some(CHANGED_VOLTAGE_UV), ..status.clone() };
        let (lease, lease_peer) = zx::EventPair::create();
        let sample = battery_manager.cache.battery_sample(&changed, Some(lease));
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        assert!(is_released(&lease_peer));
        assert_eq!(
            battery_manager.get_battery_info_copy().present_voltage_mv,
            Some(CHANGED_VOLTAGE_MV)
        );

        // A sample that returns to the status watchers were last notified of is still applied to
        // the cached info: it differs from the status that was last polished.
        let sample = battery_manager.cache.battery_sample(&status, None);
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        assert_eq!(battery_manager.get_battery_info_copy().present_voltage_mv, Some(VOLTAGE_MV));
        let sample = battery_manager.cache.battery_sample(&changed, None);
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);

        // A sample that changes the level notifies with the latest telemetry and wake lease.
        let level_changed =
            fbattery::Status { level_percent: Some(CHANGED_LEVEL_PERCENT), ..changed };
        let (lease, lease_peer) = zx::EventPair::create();
        let sample = battery_manager.cache.battery_sample(&level_changed, Some(lease));
        assert!(battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_ne!(info.level_percent, Some(LEVEL_PERCENT));
        assert_eq!(info.present_voltage_mv, Some(CHANGED_VOLTAGE_MV));
        drop(wake_lease.expect("notified sample should forward wake lease"));
        let _ =
            fasync::OnSignals::new(&lease_peer, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
    }

    /// Verifies that battery-manager arms `BATTERY_SAMPLE_INTERVAL` (47s) across `100% -> 0%`,
    /// suppresses intermediate `< 1%` samples that still round to 1% (dropping their wake lease),
    /// forwards the 0% update + wake lease before disarming once raw SOC drops below 0.5%, and
    /// re-arms when charging starts at 0%.
    #[fuchsia::test]
    async fn test_battery_sampling_and_watcher_suppression() {
        let (_dir, battery_manager) = create_manager_with_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            ..Default::default()
        });
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        connect_unread_battery_driver(&battery_manager);

        // 1. Discharging at 50%: arms 47s non-waking software timer.
        let discharging_50 = fbattery::Status {
            present: Some(true),
            level_percent: Some(50.0),
            current_ua: Some(-500_000),
            ..Default::default()
        };
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, discharging_50.clone()))
                .await
        );
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(50.0));
        assert_eq!(battery_manager.cache.battery_sample_interval(), Some(BATTERY_SAMPLE_INTERVAL));

        // 2. Last `dSOCi` interrupt at 0.99% (rounds to 1%): keeps 47s polling armed.
        let discharging_0_99 = fbattery::Status { level_percent: Some(0.99), ..discharging_50 };
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, discharging_0_99.clone()))
                .await
        );
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(1.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Low));
        assert_eq!(battery_manager.cache.battery_sample_interval(), Some(BATTERY_SAMPLE_INTERVAL));

        // 3. Intermediate sample at 0.80% (still rounds to 1%): watcher is NOT notified and wake
        //    lease is dropped immediately, while 47s polling stays armed.
        let discharging_0_80 = fbattery::Status { level_percent: Some(0.80), ..discharging_0_99 };
        let (lease, lease_peer) = zx::EventPair::create();
        let sample = battery_manager.cache.battery_sample(&discharging_0_80, Some(lease));
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        assert!(is_released(&lease_peer));
        assert_eq!(battery_manager.cache.battery_sample_interval(), Some(BATTERY_SAMPLE_INTERVAL));

        // 4. Sample at 0.49% (rounds to 0% / Critical): notifies watcher with wake lease and
        //    disarms polling while discharging at 0%.
        let discharging_0_49 = fbattery::Status { level_percent: Some(0.49), ..discharging_0_80 };
        let (lease, lease_peer) = zx::EventPair::create();
        let sample = battery_manager.cache.battery_sample(&discharging_0_49, Some(lease));
        assert!(battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        assert_eq!(battery_manager.cache.battery_sample_interval(), None);
        let (info, wake_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(0.0));
        assert_eq!(info.level_status, Some(fpower::LevelStatus::Critical));
        drop(wake_lease.expect("0% sample should forward wake lease"));
        let _ =
            fasync::OnSignals::new(&lease_peer, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();

        // 5. Plugging in charger at 0.49% re-arms 47s polling while charging.
        let charging_0_49 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_0_49.clone() };
        assert!(battery_manager.apply_update(battery_push(&battery_manager, charging_0_49)).await);
        let _ = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(battery_manager.cache.battery_sample_interval(), Some(BATTERY_SAMPLE_INTERVAL));
    }

    /// Advances the fake clock until battery-manager's own sample interval has elapsed.
    async fn advance_past_sample_interval() {
        let interval = zx::MonotonicDuration::from_nanos(BATTERY_SAMPLE_INTERVAL.into_nanos());
        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::now() + interval).await;
    }

    /// Timestamp of a cached info that [`mark_cached_info`] has marked. No polished info has it:
    /// polishing stamps the info with the boot clock.
    const MARKED_TIMESTAMP: i64 = 0;

    /// Marks the cached info, so that [`is_cached_info_marked`] tells whether an update has
    /// polished the statuses again and replaced it. Comparing the timestamps of the two infos
    /// instead would depend on the boot clock moving between them, which a test does not control.
    fn mark_cached_info(battery_manager: &BatteryManager) {
        battery_manager.cached_battery_info.borrow_mut().timestamp = Some(MARKED_TIMESTAMP);
    }

    /// Whether the cached info is still the one that [`mark_cached_info`] marked.
    fn is_cached_info_marked(battery_manager: &BatteryManager) -> bool {
        battery_manager.cached_battery_info.borrow().timestamp == Some(MARKED_TIMESTAMP)
    }

    /// Verifies that a sample taken for battery-manager's own sample interval, which repeats the
    /// statuses last polished, is not polished again and releases its wake lease, and that one
    /// which changes a status is polished.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_due_sample_of_polished_statuses_is_not_polished_again() {
        let (_dir, battery_manager) = create_manager_with_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            rl_max_delta_soc: None,
            rl_max_time_s: None,
            ..Default::default()
        });
        connect_unread_battery_driver(&battery_manager);

        // The driver's first status arms battery-manager's own sample interval.
        let status = discharging_battery(0.99);
        let push = battery_push(&battery_manager, status.clone());
        assert!(battery_manager.apply_update(push).await);
        assert_eq!(battery_manager.cache.battery_sample_interval(), Some(BATTERY_SAMPLE_INTERVAL));
        assert!(!battery_manager.data_polisher.borrow().is_level_rate_limited());
        mark_cached_info(&battery_manager);

        advance_past_sample_interval().await;
        let (lease, lease_peer) = zx::EventPair::create();
        let sample = battery_manager.cache.battery_sample(&status, Some(lease));
        assert!(!battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        assert!(is_released(&lease_peer));
        assert!(is_cached_info_marked(&battery_manager));

        // A sample for the interval that changes a status is polished.
        advance_past_sample_interval().await;
        let sample = battery_manager.cache.battery_sample(&discharging_battery(0.49), None);
        assert!(battery_manager.apply_update(DriverUpdate::Sampled(sample)).await);
        assert_eq!(battery_manager.get_battery_info_copy().level_percent, Some(0.0));
    }

    /// Verifies that a sample taken for battery-manager's own sample interval, which repeats the
    /// statuses last polished, is polished again while the rate limiter holds the level short of
    /// its target.
    #[fuchsia::test(allow_stalls = false)]
    async fn test_due_sample_of_polished_statuses_is_polished_again_while_rate_limited() {
        let (_dir, battery_manager) = create_manager_with_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            rl_max_delta_soc: Some(1.0),
            rl_max_time_s: Some(100.0),
            ..Default::default()
        });
        connect_unread_battery_driver(&battery_manager);

        // A drop from 5% to 1% is more than the rate limiter lets through at once.
        let push = battery_push(&battery_manager, discharging_battery(5.0));
        assert!(battery_manager.apply_update(push).await);
        let status = discharging_battery(0.99);
        let push = battery_push(&battery_manager, status.clone());
        assert!(battery_manager.apply_update(push).await);
        assert_eq!(battery_manager.cache.battery_sample_interval(), Some(BATTERY_SAMPLE_INTERVAL));
        assert!(battery_manager.data_polisher.borrow().is_level_rate_limited());
        mark_cached_info(&battery_manager);

        advance_past_sample_interval().await;
        let sample = battery_manager.cache.battery_sample(&status, None);
        let _ = battery_manager.apply_update(DriverUpdate::Sampled(sample)).await;
        assert!(!is_cached_info_marked(&battery_manager));
    }

    /// A battery status that discharges at `level_percent`.
    fn discharging_battery(level_percent: f32) -> fbattery::Status {
        fbattery::Status {
            present: Some(true),
            level_percent: Some(level_percent),
            voltage_uv: Some(3_900_000),
            current_ua: Some(-500_000),
            ..Default::default()
        }
    }

    /// A charger status that charges from USB in `charge_phase`.
    fn usb_charger(charge_phase: fcharger::ChargePhase) -> fcharger::Status {
        fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(charge_phase),
            ..Default::default()
        }
    }

    /// A charger status with the charger unplugged.
    fn unplugged_charger() -> fcharger::Status {
        fcharger::Status {
            online: Some(false),
            operating_mode: Some(fcharger::OperatingMode::Discharging),
            charge_phase: Some(fcharger::ChargePhase::None),
            ..Default::default()
        }
    }

    fn charger_push(status: &fcharger::Status, wake_lease: Option<zx::EventPair>) -> DriverUpdate {
        DriverUpdate::ChargerStatus { status: status.clone(), wake_lease }
    }

    /// Asserts that `lease` is a handle to the lease whose peer is `lease_peer`.
    fn assert_same_lease(lease: &zx::EventPair, lease_peer: &zx::EventPair) {
        assert_eq!(lease.basic_info().unwrap().related_koid, lease_peer.basic_info().unwrap().koid);
    }

    /// Returns a battery manager with a `BatteryInfo` watcher, whose battery driver is never read
    /// and has pushed `battery`.
    async fn manager_with_pushed_battery(
        battery: &fbattery::Status,
    ) -> (TempDir, BatteryManager, fpower::BatteryInfoWatcherRequestStream) {
        let (dir, battery_manager) = create_manager();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        connect_unread_battery_driver(&battery_manager);
        let push = battery_push(&battery_manager, battery.clone());
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;
        (dir, battery_manager, watcher_stream)
    }

    /// As [`manager_with_pushed_battery`], with a charger driver that reported `charger` before
    /// the battery pushed, so that both statuses have been applied to watchers.
    async fn manager_with_pushed_battery_and_charger(
        battery: &fbattery::Status,
        charger: &fcharger::Status,
    ) -> (TempDir, BatteryManager, fpower::BatteryInfoWatcherRequestStream) {
        let (dir, battery_manager) = create_manager();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        connect_unread_battery_driver(&battery_manager);
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        battery_manager.cache.charger_connected(
            None,
            Subscription::from_driver(None, None, None),
            charger_proxy,
        );
        battery_manager.cache.publish_charger(charger, None);
        let push = battery_push(&battery_manager, battery.clone());
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;
        (dir, battery_manager, watcher_stream)
    }

    /// Applies a battery sample of `status` that is read now, under `wake_lease`. Returns whether
    /// watchers were notified.
    async fn apply_battery_sample(
        battery_manager: &BatteryManager,
        status: &fbattery::Status,
        wake_lease: Option<zx::EventPair>,
    ) -> bool {
        let sample = battery_manager.cache.battery_sample(status, wake_lease);
        battery_manager.apply_update(DriverUpdate::Sampled(sample)).await
    }

    /// As [`apply_battery_sample`], for a charger sample.
    async fn apply_charger_sample(
        battery_manager: &BatteryManager,
        status: &fcharger::Status,
        wake_lease: Option<zx::EventPair>,
    ) -> bool {
        let sample = battery_manager.cache.charger_sample(status, wake_lease);
        battery_manager.apply_update(DriverUpdate::Sampled(sample)).await
    }

    /// Verifies that the battery driver's `Watch` push of a status that a sample already applied
    /// does not notify watchers again, and that a second push of that status does.
    #[fuchsia::test]
    async fn test_push_repeating_sample_is_dropped_once() {
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery(&discharging_battery(90.0)).await;

        let sampled = discharging_battery(80.0);
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(80.0));

        let push = battery_push(&battery_manager, sampled.clone());
        assert!(!battery_manager.apply_update(push).await);

        let push = battery_push(&battery_manager, sampled);
        assert!(battery_manager.apply_update(push).await);
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(80.0));
    }

    /// Verifies that a leased push which repeats a sample that notified watchers under a wake
    /// lease is dropped, and that its own lease is released.
    #[fuchsia::test]
    async fn test_leased_push_repeating_leased_sample_is_dropped() {
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery(&discharging_battery(90.0)).await;

        let sampled = discharging_battery(80.0);
        let (sample_lease, sample_lease_peer) = zx::EventPair::create();
        assert!(apply_battery_sample(&battery_manager, &sampled, Some(sample_lease)).await);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the sample should forward its wake lease");
        assert_same_lease(&watcher_lease, &sample_lease_peer);

        let (push_lease, push_lease_peer) = zx::EventPair::create();
        let push = battery_push_with_lease(&battery_manager, sampled, push_lease);
        assert!(!battery_manager.apply_update(push).await);
        assert!(is_released(&push_lease_peer));
    }

    /// Verifies that an unleased push which repeats a sample that notified watchers under a wake
    /// lease is dropped.
    #[fuchsia::test]
    async fn test_unleased_push_repeating_leased_sample_is_dropped() {
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery(&discharging_battery(90.0)).await;

        let sampled = discharging_battery(80.0);
        let (sample_lease, sample_lease_peer) = zx::EventPair::create();
        assert!(apply_battery_sample(&battery_manager, &sampled, Some(sample_lease)).await);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the sample should forward its wake lease");
        assert_same_lease(&watcher_lease, &sample_lease_peer);

        let push = battery_push(&battery_manager, sampled);
        assert!(!battery_manager.apply_update(push).await);
    }

    /// Verifies that a leased push which repeats a sample that notified watchers without a wake
    /// lease is applied, and hands its lease to watchers.
    #[fuchsia::test]
    async fn test_leased_push_repeating_unleased_sample_forwards_lease() {
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery(&discharging_battery(90.0)).await;

        let sampled = discharging_battery(80.0);
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        assert!(watcher_lease.is_none());

        let (push_lease, push_lease_peer) = zx::EventPair::create();
        let push = battery_push_with_lease(&battery_manager, sampled, push_lease);
        assert!(battery_manager.apply_update(push).await);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the push should forward its wake lease");
        assert_same_lease(&watcher_lease, &push_lease_peer);
    }

    /// Verifies that a leased push which is applied for its wake lease does not replace a sample
    /// taken after the one it repeats: watchers get the lease with the newer telemetry.
    #[fuchsia::test]
    async fn test_leased_repeat_push_does_not_replace_newer_sample() {
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery(&discharging_battery(90.0)).await;

        let sampled = discharging_battery(80.0);
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // A later sample changes only telemetry, which does not notify watchers.
        let sagged = fbattery::Status { voltage_uv: Some(3_800_000), ..sampled.clone() };
        assert!(!apply_battery_sample(&battery_manager, &sagged, None).await);

        let (push_lease, push_lease_peer) = zx::EventPair::create();
        let push = battery_push_with_lease(&battery_manager, sampled, push_lease);
        assert!(battery_manager.apply_update(push).await);
        let (info, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the push should forward its wake lease");
        assert_same_lease(&watcher_lease, &push_lease_peer);
        assert_eq!(info.present_voltage_mv, Some(3800));
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&sagged)));
    }

    /// Verifies that a push which is dropped as a repeat does not replace a sample taken after
    /// the one it repeats.
    #[fuchsia::test]
    async fn test_dropped_repeat_push_does_not_replace_newer_sample() {
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery(&discharging_battery(90.0)).await;

        let sampled = discharging_battery(80.0);
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // A later sample changes only telemetry, which does not notify watchers.
        let sagged = fbattery::Status { voltage_uv: Some(3_800_000), ..sampled.clone() };
        assert!(!apply_battery_sample(&battery_manager, &sagged, None).await);

        let push = battery_push(&battery_manager, sampled);
        assert!(!battery_manager.apply_update(push).await);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&sagged)));
        assert_eq!(battery_manager.get_battery_info_copy().present_voltage_mv, Some(3800));
    }

    /// Verifies that the sample-then-`Watch` dedup is tracked per driver: a charger update between
    /// a battery sample and the battery driver's `Watch` push of the same status does not make the
    /// push notify watchers again.
    #[fuchsia::test]
    async fn test_sampled_dedup_is_tracked_per_driver() {
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let trickle = usb_charger(fcharger::ChargePhase::Trickle);
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery_and_charger(&charging_90, &trickle).await;

        let sampled = fbattery::Status { level_percent: Some(80.0), ..charging_90 };
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.level_percent, Some(80.0));

        // A charger update arrives before the battery driver's `Watch` push. It changes only the
        // charge phase, so the battery is not re-read.
        let done = usb_charger(fcharger::ChargePhase::Done);
        assert!(battery_manager.apply_update(charger_push(&done, None)).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // The battery push of the sampled status is still recognized as a repeat.
        let push = battery_push(&battery_manager, sampled);
        assert!(!battery_manager.apply_update(push).await);
    }

    /// Verifies that the charger driver's `Watch` push of a status that a sample already applied
    /// does not notify watchers again.
    #[fuchsia::test]
    async fn test_charger_push_repeating_sample_is_dropped() {
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let trickle = usb_charger(fcharger::ChargePhase::Trickle);
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery_and_charger(&charging_90, &trickle).await;

        let sampled = unplugged_charger();
        assert!(apply_charger_sample(&battery_manager, &sampled, None).await);
        let (info, _) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Discharging));

        assert!(!battery_manager.apply_update(charger_push(&sampled, None)).await);
    }

    /// Verifies that a leased charger push which repeats a sample that notified watchers under a
    /// wake lease is dropped, and that its own lease is released.
    #[fuchsia::test]
    async fn test_leased_charger_push_repeating_leased_sample_is_dropped() {
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let trickle = usb_charger(fcharger::ChargePhase::Trickle);
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery_and_charger(&charging_90, &trickle).await;

        let sampled = unplugged_charger();
        let (sample_lease, sample_lease_peer) = zx::EventPair::create();
        assert!(apply_charger_sample(&battery_manager, &sampled, Some(sample_lease)).await);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the sample should forward its wake lease");
        assert_same_lease(&watcher_lease, &sample_lease_peer);

        let (push_lease, push_lease_peer) = zx::EventPair::create();
        assert!(!battery_manager.apply_update(charger_push(&sampled, Some(push_lease))).await);
        assert!(is_released(&push_lease_peer));
    }

    /// Verifies that a leased charger push which is applied for its wake lease does not replace
    /// a charger sample taken after the one it repeats, and that the battery is not re-read for
    /// it.
    #[fuchsia::test]
    async fn test_leased_charger_repeat_push_does_not_replace_newer_sample() {
        let (_dir, battery_manager, mut battery_reads, _) = manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        let usb_trickle = usb_charger(fcharger::ChargePhase::Trickle);
        battery_manager.cache.publish_charger(&usb_trickle, None);
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let push = battery_push(&battery_manager, charging_90);
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // A sample finds the charge source changed and notifies watchers without a wake lease.
        let ac_trickle =
            fcharger::Status { source_type: Some(fcharger::SourceType::Ac), ..usb_trickle };
        assert!(apply_charger_sample(&battery_manager, &ac_trickle, None).await);
        let (info, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.charge_source, Some(fpower::ChargeSource::AcAdapter));
        assert!(watcher_lease.is_none());

        // A later sample changes only the charge phase, which does not notify watchers.
        let ac_fast = fcharger::Status {
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..ac_trickle.clone()
        };
        assert!(!apply_charger_sample(&battery_manager, &ac_fast, None).await);

        // A governor has read the later sample. The earlier status would complete its next
        // `Watch`, which calls for the battery to be re-read if that status is published.
        let governor_charger = connect_governor_charger(&battery_manager);
        let (status, _) = governor_charger.watch(None).await.unwrap().unwrap();
        assert_eq!(status, ac_fast);
        assert!(battery_manager.charger_update_needs_battery(&ac_trickle));

        // The push is applied for its lease only: the battery driver is not read.
        let (push_lease, push_lease_peer) = zx::EventPair::create();
        {
            let apply =
                pin!(battery_manager.apply_update(charger_push(&ac_trickle, Some(push_lease))));
            let read = pin!(battery_reads.next());
            match select(apply, read).await {
                Either::Left((applied, _)) => assert!(applied),
                Either::Right(_) => panic!("The battery was re-read for a superseded push"),
            }
        }
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the push should forward its wake lease");
        assert_same_lease(&watcher_lease, &push_lease_peer);
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.charger, Some(&ac_fast)));
    }

    /// Verifies that the mark a sample leaves for the battery driver's `Watch` push is cleared
    /// when the battery re-read on a charger update replaces the sampled status, so that the
    /// driver's leased push of the newer status is applied and forwards its wake lease.
    #[fuchsia::test]
    async fn test_sampled_mark_cleared_when_status_replaced() {
        let (_dir, battery_manager, mut battery_reads, _) = manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let push = battery_push(&battery_manager, charging_90.clone());
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // A leased sample changes the battery level and notifies watchers. The driver does not
        // push this status, so the sample's mark stays set.
        let sampled = fbattery::Status { level_percent: Some(80.0), ..charging_90 };
        let (sample_lease, sample_lease_peer) = zx::EventPair::create();
        assert!(apply_battery_sample(&battery_manager, &sampled, Some(sample_lease)).await);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the sample should forward its wake lease");
        assert_same_lease(&watcher_lease, &sample_lease_peer);

        // An unleased charger update re-reads the battery, which is now at a new level. Watchers
        // are notified without a lease.
        let reread = fbattery::Status { level_percent: Some(70.0), ..sampled };
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&reread)).unwrap();
        };
        let (applied, ()) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        assert!(watcher_lease.is_none());

        // The driver's leased push of the new level is not a repeat of the sample: it is applied
        // and forwards its wake lease.
        let (push_lease, push_lease_peer) = zx::EventPair::create();
        let push = battery_push_with_lease(&battery_manager, reread, push_lease);
        assert!(battery_manager.apply_update(push).await);
        let (_, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        let watcher_lease = watcher_lease.expect("the push should forward its wake lease");
        assert_same_lease(&watcher_lease, &push_lease_peer);
    }

    /// Verifies that a push which repeats a sample ends the wait for that repeat when it is
    /// dropped because a battery re-read overtook it: the next push of that status is applied.
    #[fuchsia::test]
    async fn test_overtaken_repeat_push_ends_wait_for_repeat() {
        let (_dir, battery_manager, mut battery_reads, _) = manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let push = battery_push(&battery_manager, charging_90.clone());
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        let sampled = fbattery::Status { level_percent: Some(80.0), ..charging_90 };
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // The driver's push of the sampled status waits behind a charger update, whose battery
        // re-read finds the same status and overtakes the push.
        let repeat_push = battery_push(&battery_manager, sampled.clone());
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&sampled)).unwrap();
        };
        let (applied, ()) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        let _ = next_watcher_push(&mut watcher_stream).await;
        assert!(!battery_manager.apply_update(repeat_push).await);

        // A later push of that status is not taken for the repeat.
        let push = battery_push(&battery_manager, sampled);
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;
    }

    /// Verifies that a push of another status than the sampled one ends the wait for the
    /// sample's repeat when it is dropped because a battery re-read overtook it: a later push
    /// of the sampled status is a new report from the driver, and is applied.
    #[fuchsia::test]
    async fn test_overtaken_push_of_other_status_ends_wait_for_repeat() {
        let (_dir, battery_manager, mut battery_reads, _) = manager_with_held_battery_driver();
        let (watcher, mut watcher_stream) =
            create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(watcher.into_proxy());
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let push = battery_push(&battery_manager, charging_90.clone());
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        let sampled = fbattery::Status { level_percent: Some(80.0), ..charging_90 };
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        // The driver pushes another status, which waits behind a charger update. The battery
        // re-read for that update finds the sampled status again, and overtakes the push.
        let other = fbattery::Status { level_percent: Some(79.0), ..sampled.clone() };
        let other_push = battery_push(&battery_manager, other);
        let during_read = async {
            let responder = battery_reads.next().await;
            responder.send(Ok(&sampled)).unwrap();
        };
        let (applied, ()) =
            join(battery_manager.apply_update(charger_online_update()), during_read).await;
        assert!(applied);
        let _ = next_watcher_push(&mut watcher_stream).await;
        assert!(!battery_manager.apply_update(other_push).await);

        // The driver's later push of the sampled status is not taken for the sample's repeat.
        let push = battery_push(&battery_manager, sampled);
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;
    }

    /// Verifies that a battery driver that connects after a sample was applied is not taken to
    /// repeat that sample: its first push notifies watchers.
    #[fuchsia::test]
    async fn test_battery_reconnect_clears_sampled_mark() {
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery(&discharging_battery(90.0)).await;

        let sampled = discharging_battery(80.0);
        assert!(apply_battery_sample(&battery_manager, &sampled, None).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        let (proxy, _) = fidl::endpoints::create_proxy::<fbattery::BatteryMarker>();
        let connected = DriverUpdate::BatteryConnected {
            spec: None,
            subscription: Subscription::from_driver(None, None, None),
            proxy,
        };
        assert!(!battery_manager.apply_update(connected).await);

        let push = battery_push(&battery_manager, sampled.clone());
        assert!(battery_manager.apply_update(push).await);
        let _ = next_watcher_push(&mut watcher_stream).await;
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.battery, Some(&sampled)));
    }

    /// Verifies that a charger driver that connects after a sample was applied is not taken to
    /// repeat that sample: its first push notifies watchers.
    #[fuchsia::test]
    async fn test_charger_reconnect_clears_sampled_mark() {
        let charging_90 =
            fbattery::Status { current_ua: Some(500_000), ..discharging_battery(90.0) };
        let trickle = usb_charger(fcharger::ChargePhase::Trickle);
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery_and_charger(&charging_90, &trickle).await;

        let sampled = unplugged_charger();
        assert!(apply_charger_sample(&battery_manager, &sampled, None).await);
        let _ = next_watcher_push(&mut watcher_stream).await;

        let (proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        let connected = DriverUpdate::ChargerConnected {
            spec: None,
            subscription: Subscription::from_driver(None, None, None),
            proxy,
        };
        assert!(!battery_manager.apply_update(connected).await);

        assert!(battery_manager.apply_update(charger_push(&sampled, None)).await);
        let _ = next_watcher_push(&mut watcher_stream).await;
        battery_manager.cache.with_cached(|cached| assert_eq!(cached.charger, Some(&sampled)));
    }

    /// Verifies that the internal sample timer is un-paused when the `SuspendBlocker` channel
    /// closes after `BeforeSuspend`, since no `AfterResume` can follow.
    #[fuchsia::test]
    async fn test_suspend_blocker_close_unpauses_sampling() {
        let (_dir, battery_manager) = create_manager();
        let (sag, mut sag_stream) =
            fidl::endpoints::create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let (updates, _updates_receiver) = mpsc::unbounded();

        let system = async {
            let Some(Ok(fsystem::ActivityGovernorRequest::RegisterSuspendBlocker {
                payload,
                responder,
            })) = sag_stream.next().await
            else {
                panic!("Expected RegisterSuspendBlocker");
            };
            let (_token, token_for_blocker) = zx::EventPair::create();
            responder.send(Ok(token_for_blocker)).unwrap();
            let blocker = payload.suspend_blocker.expect("suspend blocker").into_proxy();

            blocker.before_suspend().await.unwrap();
            assert!(battery_manager.cache.is_battery_sampling_paused());
            // The channel closes without an `AfterResume`.
        };
        let _ = join(battery_manager.run_suspend_blocker(sag, updates), system).await;

        assert!(!battery_manager.cache.is_battery_sampling_paused());
    }

    /// Verifies that `AfterResume` takes a wake lease and has the battery polled only if a
    /// battery driver is connected.
    #[fuchsia::test]
    async fn test_after_resume_polls_only_with_battery_driver() {
        let (_dir, battery_manager) = create_manager();
        let (sag, mut sag_stream) =
            fidl::endpoints::create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let (updates, mut updates_receiver) = mpsc::unbounded();

        let system = async {
            let Some(Ok(fsystem::ActivityGovernorRequest::RegisterSuspendBlocker {
                payload,
                responder,
            })) = sag_stream.next().await
            else {
                panic!("Expected RegisterSuspendBlocker");
            };
            let (_token, token_for_blocker) = zx::EventPair::create();
            responder.send(Ok(token_for_blocker)).unwrap();
            let blocker = payload.suspend_blocker.expect("suspend blocker").into_proxy();

            // Without a battery driver the resume is acknowledged, with no wake lease and no
            // poll.
            match select(pin!(blocker.after_resume()), sag_stream.next()).await {
                Either::Left((resumed, _)) => resumed.unwrap(),
                Either::Right(_) => panic!("Unexpected SAG request without a battery driver"),
            }
            assert!(updates_receiver.try_recv().is_err());

            // With a battery driver a wake lease is taken, and the poll is sent with it.
            connect_unread_battery_driver(&battery_manager);
            let serve_lease = async {
                let Some(Ok(fsystem::ActivityGovernorRequest::AcquireWakeLease {
                    name,
                    responder,
                })) = sag_stream.next().await
                else {
                    panic!("Expected AcquireWakeLease");
                };
                assert_eq!(name, "battery_manager_resume");
                let (lease, lease_peer) = zx::EventPair::create();
                responder.send(Ok(lease)).unwrap();
                lease_peer
            };
            let (resumed, lease_peer) = join(blocker.after_resume(), serve_lease).await;
            resumed.unwrap();
            let Some(DriverUpdate::Resumed { wake_lease }) = updates_receiver.next().await else {
                panic!("Expected a resume poll");
            };
            assert_same_lease(&wake_lease.expect("the poll carries the wake lease"), &lease_peer);
        };
        let _ = join(battery_manager.run_suspend_blocker(sag, updates), system).await;
    }

    #[fuchsia::test]
    fn test_driver_telemetry_conversion_empty() {
        let telemetry =
            CachedStatus { battery: None, battery_spec: None, charger: None, charger_spec: None };
        let info =
            cached_to_battery_info(telemetry, crate::config::DEFAULT_FULL_SOC_THRESHOLD_PERCENT);
        assert_eq!(info.status, Some(fpower::BatteryStatus::NotAvailable));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Unknown));
        assert_eq!(info.charge_source, Some(fpower::ChargeSource::Unknown));
    }

    #[fuchsia::test]
    fn test_driver_telemetry_conversion_battery_and_charger_full() {
        let battery = fbattery::Status {
            level_percent: Some(100.0),
            present: Some(true),
            voltage_uv: Some(4200000),
            current_ua: Some(100000),
            ..Default::default()
        };
        let charger = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Done),
            ..Default::default()
        };
        let telemetry = CachedStatus {
            battery: Some(&battery),
            battery_spec: None,
            charger: Some(&charger),
            charger_spec: None,
        };
        let info =
            cached_to_battery_info(telemetry, crate::config::DEFAULT_FULL_SOC_THRESHOLD_PERCENT);
        assert_eq!(info.status, Some(fpower::BatteryStatus::Ok));
        assert_eq!(info.charge_source, Some(fpower::ChargeSource::Usb));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Full));
    }

    #[fuchsia::test]
    fn test_driver_telemetry_conversion_charger_done_below_full_level() {
        // The charger terminated before the pack was full (e.g. its float voltage is below the
        // pack's full-charge voltage), so this must not be reported as `Full`.
        let battery = fbattery::Status {
            level_percent: Some(88.5),
            present: Some(true),
            voltage_uv: Some(4318000),
            current_ua: Some(781),
            ..Default::default()
        };
        let charger = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Done),
            ..Default::default()
        };
        let telemetry = CachedStatus {
            battery: Some(&battery),
            battery_spec: None,
            charger: Some(&charger),
            charger_spec: None,
        };
        let info =
            cached_to_battery_info(telemetry, crate::config::DEFAULT_FULL_SOC_THRESHOLD_PERCENT);
        assert_eq!(info.charge_source, Some(fpower::ChargeSource::Usb));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::NotCharging));
    }

    #[fuchsia::test]
    fn test_driver_telemetry_conversion_charger_offline() {
        let battery = fbattery::Status {
            level_percent: Some(80.0),
            present: Some(true),
            voltage_uv: Some(3800000),
            current_ua: Some(-500000),
            ..Default::default()
        };
        let charger = fcharger::Status {
            online: Some(false),
            operating_mode: Some(fcharger::OperatingMode::Discharging),
            charge_phase: Some(fcharger::ChargePhase::None),
            source_type: None,
            ..Default::default()
        };
        let telemetry = CachedStatus {
            battery: Some(&battery),
            battery_spec: None,
            charger: Some(&charger),
            charger_spec: None,
        };
        let info =
            cached_to_battery_info(telemetry, crate::config::DEFAULT_FULL_SOC_THRESHOLD_PERCENT);
        assert_eq!(info.status, Some(fpower::BatteryStatus::Ok));
        assert_eq!(info.charge_source, Some(fpower::ChargeSource::None));
        assert_eq!(info.charge_status, Some(fpower::ChargeStatus::Discharging));
    }

    /// Verifies that `BatteryManager` keeps reporting `Full` while the charger rests or tops the
    /// battery back up after a full charge, and releases `Full` once the charger goes offline.
    #[fuchsia::test]
    async fn test_full_charge_latched_until_unplugged() {
        const DEFAULT_THRESHOLD: f32 = crate::config::DEFAULT_FULL_SOC_THRESHOLD_PERCENT as f32;
        const TAPER_LEVEL: f32 = 99.0;
        const FULL_LEVEL: f32 = 100.0;
        const DONE_DRIFT_LEVEL: f32 = DEFAULT_THRESHOLD - 0.4;
        const RESTING_LEVEL: f32 = 96.0;
        const RECHARGE_LEVEL: f32 = DEFAULT_THRESHOLD;

        let (_dir, battery_manager) = create_manager();
        let battery_status = |level_percent: f32| fbattery::Status {
            present: Some(true),
            level_percent: Some(level_percent),
            ..Default::default()
        };
        let charger_status =
            |mode: fcharger::OperatingMode, phase: fcharger::ChargePhase| fcharger::Status {
                online: Some(true),
                source_type: Some(fcharger::SourceType::Usb),
                operating_mode: Some(mode),
                charge_phase: Some(phase),
                ..Default::default()
            };

        struct Step {
            charger: fcharger::Status,
            level: f32,
            expected_status: fpower::ChargeStatus,
            expected_ui_level: f32,
        }

        let steps = [
            // Charging until the charger terminates a full charge.
            Step {
                charger: charger_status(
                    fcharger::OperatingMode::Charging,
                    fcharger::ChargePhase::Taper,
                ),
                level: TAPER_LEVEL,
                expected_status: fpower::ChargeStatus::Charging,
                expected_ui_level: TAPER_LEVEL,
            },
            Step {
                charger: charger_status(
                    fcharger::OperatingMode::Charging,
                    fcharger::ChargePhase::Done,
                ),
                level: FULL_LEVEL,
                expected_status: fpower::ChargeStatus::Full,
                expected_ui_level: FULL_LEVEL,
            },
            // Drifting below 95% in `Done` before hardware recharge triggers keeps `Full` and
            // 100% UI level without counting `premature_charge_done`, while raw status resolves
            // to `NotCharging`.
            Step {
                charger: charger_status(
                    fcharger::OperatingMode::Charging,
                    fcharger::ChargePhase::Done,
                ),
                level: DONE_DRIFT_LEVEL,
                expected_status: fpower::ChargeStatus::Full,
                expected_ui_level: FULL_LEVEL,
            },
            // Resting in `Passthrough` and topping back up keep `Full` and 100% UI level.
            Step {
                charger: charger_status(
                    fcharger::OperatingMode::Passthrough,
                    fcharger::ChargePhase::None,
                ),
                level: RESTING_LEVEL,
                expected_status: fpower::ChargeStatus::Full,
                expected_ui_level: FULL_LEVEL,
            },
            Step {
                charger: charger_status(
                    fcharger::OperatingMode::Charging,
                    fcharger::ChargePhase::Fast,
                ),
                level: RECHARGE_LEVEL,
                expected_status: fpower::ChargeStatus::Full,
                expected_ui_level: FULL_LEVEL,
            },
            // Unplugging releases the latch (the UI holds 100% across `ssoc_delta` on the
            // discharge curve), so replugging reports `Charging`.
            Step {
                charger: fcharger::Status { online: Some(false), ..Default::default() },
                level: RECHARGE_LEVEL,
                expected_status: fpower::ChargeStatus::Discharging,
                expected_ui_level: FULL_LEVEL,
            },
            Step {
                charger: charger_status(
                    fcharger::OperatingMode::Charging,
                    fcharger::ChargePhase::Fast,
                ),
                level: RECHARGE_LEVEL,
                expected_status: fpower::ChargeStatus::Charging,
                expected_ui_level: FULL_LEVEL,
            },
        ];
        connect_unread_battery_driver(&battery_manager);
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        battery_manager.cache.charger_connected(
            None,
            Subscription::from_driver(None, None, None),
            charger_proxy,
        );
        for Step { charger, level, expected_status, expected_ui_level } in steps {
            battery_manager.cache.publish_battery(&battery_status(level), None);
            assert!(
                battery_manager
                    .apply_update(DriverUpdate::ChargerStatus { status: charger, wake_lease: None })
                    .await
            );
            let info = battery_manager.get_battery_info_copy();
            assert_eq!(info.charge_status, Some(expected_status), "at {level}%");
            assert_eq!(info.level_percent, Some(expected_ui_level), "at {level}%");
        }
        assert_data_tree!(inspect::component::inspector(), root: contains {
            diagnostics: contains {
                anomalies: contains {
                    premature_charge_done_count: 0u64,
                },
            },
            power_observability_state_recorders: contains {
                raw_charge_status: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![
                                    BatteryChargeStatus::Charging as u64,
                                    BatteryChargeStatus::Full as u64,
                                    BatteryChargeStatus::NotCharging as u64,
                                    BatteryChargeStatus::Charging as u64,
                                    BatteryChargeStatus::Discharging as u64,
                                    BatteryChargeStatus::Charging as u64,
                                ],
                            }
                        }
                    }
                },
                charge_status: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![
                                    BatteryChargeStatus::Charging as u64,
                                    BatteryChargeStatus::Full as u64,
                                    BatteryChargeStatus::Discharging as u64,
                                    BatteryChargeStatus::Charging as u64,
                                ],
                            }
                        }
                    }
                },
            },
        });
    }

    #[fuchsia::test]
    fn test_resolve_charger_state_modes() {
        const THRESHOLD: u8 = crate::config::DEFAULT_FULL_SOC_THRESHOLD_PERCENT;

        // Offline -> Discharging, None
        let offline = fcharger::Status { online: Some(false), ..Default::default() };
        assert_eq!(
            resolve_charger_state(&offline, None, THRESHOLD),
            (fpower::ChargeSource::None, fpower::ChargeStatus::Discharging)
        );

        // Discharging mode while online -> Discharging, None
        let discharging = fcharger::Status {
            online: Some(true),
            operating_mode: Some(fcharger::OperatingMode::Discharging),
            source_type: Some(fcharger::SourceType::Usb),
            ..Default::default()
        };
        assert_eq!(
            resolve_charger_state(&discharging, None, THRESHOLD),
            (fpower::ChargeSource::None, fpower::ChargeStatus::Discharging)
        );

        // OTG while online -> Discharging, None
        let otg = fcharger::Status {
            online: Some(true),
            operating_mode: Some(fcharger::OperatingMode::Otg),
            source_type: Some(fcharger::SourceType::Usb),
            ..Default::default()
        };
        assert_eq!(
            resolve_charger_state(&otg, None, THRESHOLD),
            (fpower::ChargeSource::None, fpower::ChargeStatus::Discharging)
        );

        // Passthrough while online with AC adapter -> NotCharging, AcAdapter
        let passthrough_ac = fcharger::Status {
            online: Some(true),
            operating_mode: Some(fcharger::OperatingMode::Passthrough),
            source_type: Some(fcharger::SourceType::Ac),
            ..Default::default()
        };
        assert_eq!(
            resolve_charger_state(&passthrough_ac, None, THRESHOLD),
            (fpower::ChargeSource::AcAdapter, fpower::ChargeStatus::NotCharging)
        );

        // Charging with USB -> Charging, Usb
        let charging_usb = fcharger::Status {
            online: Some(true),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            source_type: Some(fcharger::SourceType::Usb),
            ..Default::default()
        };
        assert_eq!(
            resolve_charger_state(&charging_usb, None, THRESHOLD),
            (fpower::ChargeSource::Usb, fpower::ChargeStatus::Charging)
        );

        // Still charging at a full level -> Charging, Usb (only termination reports Full)
        assert_eq!(
            resolve_charger_state(&charging_usb, Some(100.0), THRESHOLD),
            (fpower::ChargeSource::Usb, fpower::ChargeStatus::Charging)
        );

        // Terminated at the full level -> Full, Usb
        let done_usb = fcharger::Status {
            online: Some(true),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Done),
            source_type: Some(fcharger::SourceType::Usb),
            ..Default::default()
        };
        assert_eq!(
            resolve_charger_state(&done_usb, Some(f32::from(THRESHOLD)), THRESHOLD),
            (fpower::ChargeSource::Usb, fpower::ChargeStatus::Full)
        );

        // Terminated with no level to compare against -> Full, Usb
        assert_eq!(
            resolve_charger_state(&done_usb, None, THRESHOLD),
            (fpower::ChargeSource::Usb, fpower::ChargeStatus::Full)
        );

        // Terminated below the full level -> NotCharging, Usb
        assert_eq!(
            resolve_charger_state(&done_usb, Some(88.5), THRESHOLD),
            (fpower::ChargeSource::Usb, fpower::ChargeStatus::NotCharging)
        );

        // Terminated but unplugged -> Discharging, None (Full requires external power)
        let done_offline = fcharger::Status { online: Some(false), ..done_usb.clone() };
        assert_eq!(
            resolve_charger_state(&done_offline, Some(100.0), THRESHOLD),
            (fpower::ChargeSource::None, fpower::ChargeStatus::Discharging)
        );

        // Charging with unknown/None source -> Charging, Unknown
        let charging_unknown = fcharger::Status {
            online: Some(true),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            source_type: None,
            ..Default::default()
        };
        assert_eq!(
            resolve_charger_state(&charging_unknown, None, THRESHOLD),
            (fpower::ChargeSource::Unknown, fpower::ChargeStatus::Charging)
        );

        // Online with ChargePhase::None (e.g. charger fault or suspended) -> NotCharging, Usb
        let online_phase_none = fcharger::Status {
            online: Some(true),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::None),
            source_type: Some(fcharger::SourceType::Usb),
            ..Default::default()
        };
        assert_eq!(
            resolve_charger_state(&online_phase_none, None, THRESHOLD),
            (fpower::ChargeSource::Usb, fpower::ChargeStatus::NotCharging)
        );
    }

    #[fuchsia::test]
    async fn test_battery_manager_inspect_diagnostics_end_to_end() {
        let (_dir, battery_manager) = create_manager();

        let battery_spec =
            fbattery::Spec { design_capacity_uah: Some(5_000_000), ..Default::default() };
        let (battery_proxy, _battery_stream) =
            fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        assert!(
            !battery_manager
                .apply_update(DriverUpdate::BatteryConnected {
                    spec: Some(battery_spec),
                    subscription: Subscription::from_driver(None, None, None),
                    proxy: battery_proxy,
                })
                .await
        );

        // Charger reports Done while battery is at 88% (< 95% threshold) -> premature charge done
        let charger_status = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Done),
            ..Default::default()
        };
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        battery_manager.cache.charger_connected(
            None,
            Subscription::from_driver(None, None, None),
            charger_proxy,
        );
        battery_manager.cache.publish_charger(&charger_status, None);

        let battery_status = fbattery::Status {
            present: Some(true),
            level_percent: Some(88.0),
            voltage_uv: Some(4_300_000),
            current_ua: Some(500),
            full_charge_capacity_uah: Some(4_500_000),
            temp_celsius: Some(30.0),
            health: Some(fbattery::HealthStatus::Good),
            ..Default::default()
        };
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, battery_status.clone()))
                .await
        );
        // Repeated updates while remaining in premature Done do not increment again (edge-triggered).
        assert!(battery_manager.apply_update(battery_push(&battery_manager, battery_status)).await);

        assert!(battery_manager.apply_update(DriverUpdate::ChargerGone).await);
        assert!(battery_manager.apply_update(DriverUpdate::BatteryGone).await);

        let global_inspector = inspect::component::inspector();
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                disconnects: {
                    battery_disconnect_count: 1u64,
                    charger_disconnect_count: 1u64,
                },
                state: contains {
                    temperature_mc: 30_000i64,
                    full_capacity_uah: 4_500_000i64,
                    design_capacity_uah: 5_000_000i64,
                    state_of_health_percent: 90.0f64,
                },
                anomalies: contains {
                    premature_charge_done_count: 1u64,
                    last_anomaly_reason: "premature_charge_done_below_95_percent",
                },
            },
            power_observability_state_recorders: contains {
                temperature_mc: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![30_000i64],
                            }
                        }
                    }
                },
                full_capacity: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![4_500_000i64],
                            }
                        }
                    }
                },
                state_of_health_percent: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![90.0f64],
                            }
                        }
                    }
                },
            }
        });
    }

    #[fuchsia::test]
    async fn test_battery_manager_inspect_charge_source_transitions_end_to_end() {
        let (_dir, battery_manager) = create_manager();
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        assert!(
            !battery_manager
                .apply_update(DriverUpdate::ChargerConnected {
                    spec: None,
                    subscription: Subscription::from_driver(None, None, None),
                    proxy: charger_proxy,
                })
                .await
        );

        let online_usb = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        };
        let offline = fcharger::Status {
            online: Some(false),
            operating_mode: Some(fcharger::OperatingMode::Discharging),
            charge_phase: Some(fcharger::ChargePhase::None),
            ..Default::default()
        };
        let online_unclassified = fcharger::Status {
            online: Some(true),
            source_type: None,
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        };
        let online_ac = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Ac),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Fast),
            ..Default::default()
        };

        assert!(
            battery_manager
                .apply_update(DriverUpdate::ChargerStatus {
                    status: online_usb.clone(),
                    wake_lease: None,
                })
                .await
        );
        assert!(
            battery_manager
                .apply_update(DriverUpdate::ChargerStatus { status: offline, wake_lease: None })
                .await
        );
        // Charger coming online before source classification completes resolves to Unknown, then
        // Usb -> counts as exactly 1 connect transition.
        assert!(
            battery_manager
                .apply_update(DriverUpdate::ChargerStatus {
                    status: online_unclassified,
                    wake_lease: None,
                })
                .await
        );
        assert!(
            battery_manager
                .apply_update(DriverUpdate::ChargerStatus { status: online_usb, wake_lease: None })
                .await
        );
        // Source-type refinement while staying online should not increment transition counters.
        assert!(
            battery_manager
                .apply_update(DriverUpdate::ChargerStatus { status: online_ac, wake_lease: None })
                .await
        );

        let global_inspector = inspect::component::inspector();
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                state: contains {
                    charge_source: "AcAdapter",
                    charge_status: "Charging",
                    charge_source_connected_count: 1u64,
                    charge_source_disconnected_count: 1u64,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn test_battery_manager_inspect_ignores_current_fallback_without_charger() {
        let (_dir, battery_manager) = create_manager();
        let global_inspector = inspect::component::inspector();
        connect_unread_battery_driver(&battery_manager);

        // Startup ordering: a BatteryStatus with negative current arrives before ChargerStatus.
        // Watchers still see the current-based fallback, but Inspect must not seed
        // `previous_charge_source_connected` from it.
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, discharging_battery(80.0)))
                .await
        );
        assert_eq!(
            battery_manager.get_battery_info_copy().charge_source,
            Some(fpower::ChargeSource::None)
        );
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                state: contains {
                    charge_source: "Unknown",
                    charge_source_connected_count: 0u64,
                    charge_source_disconnected_count: 0u64,
                },
            },
        });

        let connect_charger = || {
            let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
            DriverUpdate::ChargerConnected {
                spec: None,
                subscription: Subscription::from_driver(None, None, None),
                proxy: charger_proxy,
            }
        };

        assert!(!battery_manager.apply_update(connect_charger()).await);
        assert!(
            battery_manager
                .apply_update(charger_push(&usb_charger(fcharger::ChargePhase::Fast), None))
                .await
        );
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                state: contains {
                    charge_source: "Usb",
                    charge_source_connected_count: 0u64,
                    charge_source_disconnected_count: 0u64,
                },
            },
        });

        // Charger FIDL disconnect followed by battery telemetry must not emit synthetic edges.
        assert!(battery_manager.apply_update(DriverUpdate::ChargerGone).await);
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, discharging_battery(79.0)))
                .await
        );
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                state: contains {
                    charge_source: "Unknown",
                    charge_source_connected_count: 0u64,
                    charge_source_disconnected_count: 0u64,
                },
            },
        });

        // Reconnecting while still on USB preserves the baseline with zero transitions.
        assert!(!battery_manager.apply_update(connect_charger()).await);
        assert!(
            battery_manager
                .apply_update(charger_push(&usb_charger(fcharger::ChargePhase::Fast), None))
                .await
        );
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                state: contains {
                    charge_source: "Usb",
                    charge_source_connected_count: 0u64,
                    charge_source_disconnected_count: 0u64,
                },
            },
        });

        // Dropping and reconnecting unplugged counts the real disconnect once.
        assert!(battery_manager.apply_update(DriverUpdate::ChargerGone).await);
        assert!(!battery_manager.apply_update(connect_charger()).await);
        assert!(battery_manager.apply_update(charger_push(&unplugged_charger(), None)).await);
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                state: contains {
                    charge_source: "None",
                    charge_source_connected_count: 0u64,
                    charge_source_disconnected_count: 1u64,
                },
            },
        });
    }

    /// Verifies that charger flaps are counted in Inspect, and that the start of flapping is the
    /// last anomaly of its update, although that update also charges with a non-positive current.
    #[fuchsia::test]
    async fn test_charger_flapping_recorded_in_inspect() {
        use diagnostics_assertions::assert_data_tree;

        let (_dir, battery_manager) = create_manager();

        // The battery still drains on each update with the charger connected, as it does right
        // after a reconnect. That is an anomaly of its own.
        let plugged = fpower::BatteryInfo {
            level_percent: Some(50.0),
            charge_status: Some(fpower::ChargeStatus::Charging),
            charge_source: Some(fpower::ChargeSource::AcAdapter),
            present_charging_current_ua: Some(-500_000),
            timestamp: Some(0),
            ..Default::default()
        };
        let unplugged = fpower::BatteryInfo {
            charge_status: Some(fpower::ChargeStatus::Discharging),
            charge_source: Some(fpower::ChargeSource::None),
            ..plugged.clone()
        };
        // Three disconnects, each followed by a connect 10 ms later.
        let mut updates = vec![(0, &plugged)];
        for second in 1..=3i64 {
            let disconnect_ns = second * 1_000_000_000;
            updates.extend([(disconnect_ns, &unplugged), (disconnect_ns + 10_000_000, &plugged)]);
        }
        for (timestamp_ns, info) in updates {
            let info = fpower::BatteryInfo { timestamp: Some(timestamp_ns), ..info.clone() };
            battery_manager
                .apply_update(DriverUpdate::LegacyBatteryInfo { info, wake_lease: None })
                .await;
        }

        let global_inspector = inspect::component::inspector();
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                anomalies: contains {
                    charger_flap_count: 3u64,
                    charging_zero_or_negative_current_count: 4u64,
                    last_anomaly_timestamp_ns: 3_010_000_000i64,
                    last_anomaly_reason: "charger_flapping",
                },
            },
        });

        // A later update with the same current is a newer anomaly, and is not a flap.
        let info = fpower::BatteryInfo { timestamp: Some(4_000_000_000), ..plugged };
        battery_manager
            .apply_update(DriverUpdate::LegacyBatteryInfo { info, wake_lease: None })
            .await;
        assert_data_tree!(global_inspector, root: contains {
            diagnostics: contains {
                anomalies: contains {
                    charger_flap_count: 3u64,
                    last_anomaly_timestamp_ns: 4_000_000_000i64,
                    last_anomaly_reason: "charging_with_non_positive_current",
                },
            },
        });
    }

    /// Verifies that battery-manager records charge_phase and input_current from charger pushes
    /// and samples without re-recording stale input current on battery-only pushes, and anchors
    /// level_percent across charge_status transitions.
    #[fuchsia::test]
    async fn test_battery_manager_records_charge_phase_input_current_and_level_anchors() {
        const LEVEL_FULL: f32 = 100.0;
        const VOLTAGE_CHARGING_UV: u32 = 4_350_000;
        const VOLTAGE_PUSH_ONLY_UV: u32 = 4_360_000;
        const VOLTAGE_SAMPLE_ONLY_UV: u32 = 4_370_000;
        const BATTERY_CHARGING_CURRENT_UA: i32 = 500_000;
        const BATTERY_DISCHARGING_CURRENT_UA: i32 = -100_000;
        const INPUT_CURRENT_FAST_UA: i32 = 1_500_000;
        const INPUT_CURRENT_SAMPLED_UA: i32 = 1_200_000;
        const INPUT_CURRENT_TAPER_UA: i32 = 800_000;
        const INPUT_CURRENT_ZERO_UA: i32 = 0;

        let (_dir, battery_manager) = create_manager();

        let initial_battery = fbattery::Status {
            present: Some(true),
            level_percent: Some(LEVEL_FULL),
            voltage_uv: Some(VOLTAGE_CHARGING_UV),
            current_ua: Some(BATTERY_CHARGING_CURRENT_UA),
            ..Default::default()
        };
        let battery_get_status = Rc::new(RefCell::new(initial_battery.clone()));
        let battery_get_status_server = battery_get_status.clone();
        let (battery_proxy, mut battery_stream) =
            fidl::endpoints::create_proxy_and_stream::<fbattery::BatteryMarker>();
        let _battery_driver_task = fasync::Task::local(async move {
            while let Ok(Some(req)) = battery_stream.try_next().await {
                match req {
                    fbattery::BatteryRequest::GetStatus { responder } => {
                        let status = battery_get_status_server.borrow().clone();
                        let _ = responder.send(Ok(&status));
                    }
                    other => panic!("Unexpected battery request: {other:?}"),
                }
            }
        });
        assert!(
            !battery_manager
                .apply_update(DriverUpdate::BatteryConnected {
                    spec: None,
                    subscription: Subscription::from_driver(None, None, None),
                    proxy: battery_proxy,
                })
                .await
        );
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, initial_battery.clone()))
                .await
        );

        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        assert!(
            !battery_manager
                .apply_update(DriverUpdate::ChargerConnected {
                    spec: None,
                    subscription: Subscription::from_driver(None, None, None),
                    proxy: charger_proxy,
                })
                .await
        );

        // 1. Initial charger push: Fast charge with 1.5A input current.
        let fast_charger = fcharger::Status {
            input_current_ua: Some(INPUT_CURRENT_FAST_UA),
            ..usb_charger(fcharger::ChargePhase::Fast)
        };
        assert!(battery_manager.apply_update(charger_push(&fast_charger, None)).await);

        // 2. Battery-only push changing voltage must NOT re-record cached input_current.
        let voltage_only_battery =
            fbattery::Status { voltage_uv: Some(VOLTAGE_PUSH_ONLY_UV), ..initial_battery };
        *battery_get_status.borrow_mut() = voltage_only_battery.clone();
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, voltage_only_battery.clone()))
                .await
        );

        // 3. Battery-only periodic sample changing voltage must NOT record cached input_current.
        let sampled_battery = fbattery::Status {
            voltage_uv: Some(VOLTAGE_SAMPLE_ONLY_UV),
            ..voltage_only_battery.clone()
        };
        assert!(!apply_battery_sample(&battery_manager, &sampled_battery, None).await);

        // 4. Periodic charger sample changing only input_current records input_current without
        //    duplicating charge_phase, even when user-visible fields do not change. A subsequent
        //    push repeating that sampled status must not duplicate input_current either.
        let sampled_fast = fcharger::Status {
            input_current_ua: Some(INPUT_CURRENT_SAMPLED_UA),
            ..fast_charger.clone()
        };
        assert!(!apply_charger_sample(&battery_manager, &sampled_fast, None).await);
        assert!(battery_manager.apply_update(charger_push(&sampled_fast, None)).await);

        // 5. Charger progresses to Taper -> Done (Charging -> Full at 100%) -> Unplugged
        //    (Full -> Discharging at 100%).
        let taper_charger = fcharger::Status {
            input_current_ua: Some(INPUT_CURRENT_TAPER_UA),
            ..usb_charger(fcharger::ChargePhase::Taper)
        };
        assert!(battery_manager.apply_update(charger_push(&taper_charger, None)).await);

        let done_charger = fcharger::Status {
            input_current_ua: Some(INPUT_CURRENT_ZERO_UA),
            ..usb_charger(fcharger::ChargePhase::Done)
        };
        assert!(battery_manager.apply_update(charger_push(&done_charger, None)).await);

        *battery_get_status.borrow_mut() = fbattery::Status {
            current_ua: Some(BATTERY_DISCHARGING_CURRENT_UA),
            ..voltage_only_battery.clone()
        };
        let unplugged = fcharger::Status {
            input_current_ua: Some(INPUT_CURRENT_ZERO_UA),
            ..unplugged_charger()
        };
        assert!(battery_manager.apply_update(charger_push(&unplugged, None)).await);

        // 6. Charger reconnects in Fast (Discharging -> Charging) and then disappears while Fast
        //    is active, transitioning charge_phase to Unknown without re-recording input_current.
        *battery_get_status.borrow_mut() = voltage_only_battery;
        assert!(battery_manager.apply_update(charger_push(&fast_charger, None)).await);
        assert!(battery_manager.apply_update(DriverUpdate::ChargerGone).await);

        let global_inspector = inspect::component::inspector();
        assert_data_tree!(global_inspector, root: contains {
            power_observability_state_recorders: contains {
                level_percent: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![
                                    LEVEL_FULL as u64,
                                    LEVEL_FULL as u64,
                                    LEVEL_FULL as u64,
                                    LEVEL_FULL as u64,
                                ],
                            }
                        }
                    }
                },
                charge_status: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![
                                    BatteryChargeStatus::Charging as u64,
                                    BatteryChargeStatus::Full as u64,
                                    BatteryChargeStatus::Discharging as u64,
                                    BatteryChargeStatus::Charging as u64,
                                ],
                            }
                        }
                    }
                },
                charge_phase: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![
                                    BatteryChargePhase::Fast as u64,
                                    BatteryChargePhase::Taper as u64,
                                    BatteryChargePhase::Done as u64,
                                    BatteryChargePhase::None as u64,
                                    BatteryChargePhase::Fast as u64,
                                    BatteryChargePhase::Unknown as u64,
                                ],
                            }
                        }
                    }
                },
                input_current: contains {
                    metadata: contains {
                        name: "input_current",
                        type: "numeric",
                        units: "uA",
                    },
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![
                                    i64::from(INPUT_CURRENT_FAST_UA),
                                    i64::from(INPUT_CURRENT_SAMPLED_UA),
                                    i64::from(INPUT_CURRENT_TAPER_UA),
                                    i64::from(INPUT_CURRENT_ZERO_UA),
                                    i64::from(INPUT_CURRENT_ZERO_UA),
                                    i64::from(INPUT_CURRENT_FAST_UA),
                                ],
                            }
                        }
                    }
                },
            }
        });
    }

    /// Verifies that a leased charger push repeating a non-waking sample forwards its wake lease
    /// without recording a duplicate `input_current` sample.
    #[fuchsia::test]
    async fn test_leased_charger_repeat_push_does_not_duplicate_input_current() {
        const BATTERY_LEVEL: f32 = 90.0;
        const CHARGING_CURRENT_UA: i32 = 500_000;
        const INPUT_CURRENT_TRICKLE_UA: i32 = 500_000;
        const INPUT_CURRENT_SAMPLED_UA: i32 = 1_200_000;

        let charging_90 = fbattery::Status {
            current_ua: Some(CHARGING_CURRENT_UA),
            ..discharging_battery(BATTERY_LEVEL)
        };
        let trickle = fcharger::Status {
            input_current_ua: Some(INPUT_CURRENT_TRICKLE_UA),
            ..usb_charger(fcharger::ChargePhase::Trickle)
        };
        let (_dir, battery_manager, mut watcher_stream) =
            manager_with_pushed_battery_and_charger(&charging_90, &trickle).await;

        let sampled = fcharger::Status {
            source_type: Some(fcharger::SourceType::Ac),
            input_current_ua: Some(INPUT_CURRENT_SAMPLED_UA),
            ..trickle
        };
        assert!(apply_charger_sample(&battery_manager, &sampled, None).await);
        let (info, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.charge_source, Some(fpower::ChargeSource::AcAdapter));
        assert!(watcher_lease.is_none());

        let (push_lease, push_lease_peer) = zx::EventPair::create();
        assert!(battery_manager.apply_update(charger_push(&sampled, Some(push_lease))).await);
        let (info, watcher_lease) = next_watcher_push(&mut watcher_stream).await;
        assert_eq!(info.charge_source, Some(fpower::ChargeSource::AcAdapter));
        let watcher_lease = watcher_lease.expect("the repeat push should forward its wake lease");
        assert_same_lease(&watcher_lease, &push_lease_peer);

        let global_inspector = inspect::component::inspector();
        assert_data_tree!(global_inspector, root: contains {
            power_observability_state_recorders: contains {
                input_current: contains {
                    history: contains {
                        shards: contains {
                            "0": contains {
                                values: vec![i64::from(INPUT_CURRENT_SAMPLED_UA)],
                            }
                        }
                    }
                },
            }
        });
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_wait_for_power_source_arms_timer_only_while_matching_and_cancels_on_mismatch() {
        let recorder_config = RecorderConfig { persistence_dirs: None };
        let scope = fasync::Scope::new();
        let battery_manager = Rc::new(BatteryManager::new_with_sag(
            recorder_config,
            crate::BatteryManagerConfig::default(),
            None,
        ));
        let (waiter_proxy, waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::PowerSourceWaiterMarker>();
        let bm_for_serve = battery_manager.clone();
        scope.spawn_local(async move {
            let _ = bm_for_serve.serve_power_source_waiter(waiter_stream).await;
        });

        let has_active_timer = || {
            battery_manager.power_source_watchers.borrow().values().any(|entry| {
                matches!(entry, PowerSourceEntry::Waiting(client) if client.timer_task.is_some())
            })
        };

        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let deadline_1h = fasync::BootInstant::now().into_zx() + zx::BootDuration::from_hours(1);

        // 1. Starts off charger: no software timer should be armed.
        let mut wait_fut = waiter_proxy.wait_for_power_source(
            &fpower::PowerSourceWaiterWaitForPowerSourceRequest {
                name: Some("fxfs-trim".to_string()),
                condition: Some(fpower::PowerSourceCondition::ExternalPower),
                deadline: Some(deadline_1h),
                ..Default::default()
            },
        );
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await.is_pending());
        assert!(!has_active_timer(), "timer must not run while off charger");

        // 2. Plugging in before the deadline arms the software timer for the remaining time.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_minutes(30),
        )
        .await;
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::Usb),
                level_percent: Some(50.0),
                ..Default::default()
            },
            None,
        );
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await.is_pending());
        assert!(has_active_timer(), "timer must be armed once on charger before deadline");

        // 3. Unplugging before the deadline cancels the software timer.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_minutes(10),
        )
        .await;
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Discharging),
                charge_source: Some(fpower::ChargeSource::None),
                level_percent: Some(50.0),
                ..Default::default()
            },
            None,
        );
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await.is_pending());
        assert!(!has_active_timer(), "timer must be canceled upon unplug");

        // 4. Passing the deadline while off charger keeps the request pending with no timer;
        //    replugging afterward resolves immediately.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_hours(1),
        )
        .await;
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await.is_pending());
        assert!(!has_active_timer());

        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::AcAdapter),
                level_percent: Some(50.0),
                ..Default::default()
            },
            None,
        );
        let resp = wait_fut
            .await
            .expect("FIDL call should succeed")
            .expect("overdue request must resolve immediately on charger reconnect");
        assert!(resp.wake_lease.is_none());
        assert!(battery_manager.power_source_watchers.borrow().is_empty());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_wait_for_power_source_on_charger_timer_fires_and_acquires_lease() {
        let recorder_config = RecorderConfig { persistence_dirs: None };
        let scope = fasync::Scope::new();
        let (sag_proxy, mut sag_stream) =
            fidl::endpoints::create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        let acquired_names = Rc::new(RefCell::new(Vec::new()));
        let acquired_names_for_sag = acquired_names.clone();
        scope.spawn_local(async move {
            while let Some(Ok(request)) = sag_stream.next().await {
                match request {
                    fsystem::ActivityGovernorRequest::AcquireUnmonitoredWakeLease {
                        name,
                        responder,
                    } => {
                        acquired_names_for_sag.borrow_mut().push(name);
                        let (_local, remote) = zx::EventPair::create();
                        let _ = responder.send(Ok(remote));
                    }
                    other => panic!("Unexpected SAG request: {other:?}"),
                }
            }
        });

        let battery_manager = Rc::new(BatteryManager::new_with_sag(
            recorder_config,
            crate::BatteryManagerConfig::default(),
            Some(sag_proxy),
        ));
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::Usb),
                level_percent: Some(80.0),
                ..Default::default()
            },
            None,
        );

        let (waiter_proxy, waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::PowerSourceWaiterMarker>();
        let bm_for_serve = battery_manager.clone();
        scope.spawn_local(async move {
            let _ = bm_for_serve.serve_power_source_waiter(waiter_stream).await;
        });

        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let deadline_1h = fasync::BootInstant::now().into_zx() + zx::BootDuration::from_hours(1);

        let mut wait_fut = waiter_proxy.wait_for_power_source(
            &fpower::PowerSourceWaiterWaitForPowerSourceRequest {
                name: Some("fxfs-trim".to_string()),
                condition: Some(fpower::PowerSourceCondition::ExternalPower),
                deadline: Some(deadline_1h),
                ..Default::default()
            },
        );
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await.is_pending());
        assert!(acquired_names.borrow().is_empty());

        // Advance to the deadline: the non-waking boot timer fires and acquires `"fxfs-trim"`.
        fasync::TestExecutor::advance_to(
            fasync::MonotonicInstant::now() + zx::MonotonicDuration::from_hours(1),
        )
        .await;
        let resp = wait_fut
            .await
            .expect("FIDL call should succeed")
            .expect("on-charger timer should resolve with attributed wake lease");
        assert!(resp.wake_lease.is_some());
        assert_eq!(*acquired_names.borrow(), vec!["fxfs-trim".to_string()]);
        assert!(battery_manager.power_source_watchers.borrow().is_empty());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_wait_for_power_source_pruning_closed_waiter_drops_timer() {
        let recorder_config = RecorderConfig { persistence_dirs: None };
        let battery_manager = Rc::new(BatteryManager::new_with_sag(
            recorder_config,
            crate::BatteryManagerConfig::default(),
            None,
        ));
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::Usb),
                level_percent: Some(50.0),
                ..Default::default()
            },
            None,
        );

        let (waiter_proxy, mut waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::PowerSourceWaiterMarker>();

        fasync::TestExecutor::advance_to(fasync::MonotonicInstant::from_nanos(1_000_000_000)).await;
        let deadline_1h = fasync::BootInstant::now().into_zx() + zx::BootDuration::from_hours(1);

        let wait_fut = waiter_proxy.wait_for_power_source(
            &fpower::PowerSourceWaiterWaitForPowerSourceRequest {
                name: Some("fxfs-trim".to_string()),
                condition: Some(fpower::PowerSourceCondition::ExternalPower),
                deadline: Some(deadline_1h),
                ..Default::default()
            },
        );

        // Calling `wait_for_power_source` directly (without `serve_power_source_waiter`'s
        // `PowerSourceConnGuard`) reproduces the race where a charger-state update prunes a closed
        // waiter before `serve_power_source_waiter` notices channel closure.
        match waiter_stream.next().await {
            Some(Ok(fpower::PowerSourceWaiterRequest::WaitForPowerSource {
                payload,
                responder,
            })) => {
                battery_manager.wait_for_power_source(0, payload, responder);
            }
            other => panic!("Unexpected request: {other:?}"),
        }

        let _ =
            fasync::TestExecutor::poll_until_stalled(&mut futures::future::pending::<()>()).await;
        assert!(battery_manager.power_source_watchers.borrow().values().any(|entry| {
            matches!(entry, PowerSourceEntry::Waiting(client) if client.timer_task.is_some())
        }));

        // Drop the client proxy so `control_handle().is_closed()` becomes true immediately, then
        // push a battery update to prune the closed waiter and drop its timer task.
        drop(wait_fut);
        drop(waiter_proxy);
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::Usb),
                level_percent: Some(51.0),
                ..Default::default()
            },
            None,
        );

        let _ =
            fasync::TestExecutor::poll_until_stalled(&mut futures::future::pending::<()>()).await;
        assert!(battery_manager.power_source_watchers.borrow().is_empty());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_wait_for_power_source_not_blocked_by_slow_battery_info_watcher() {
        let recorder_config = RecorderConfig { persistence_dirs: None };
        let scope = fasync::Scope::new();
        let battery_manager = Rc::new(BatteryManager::new_with_sag(
            recorder_config,
            crate::BatteryManagerConfig::default(),
            None,
        ));

        // Register a `BatteryInfoWatcher` whose request stream is never polled, stalling
        // `start_watcher_worker` on the first two-way `OnChangeBatteryInfo` push.
        let (slow_watcher_client, _slow_watcher_stream) =
            fidl::endpoints::create_request_stream::<fpower::BatteryInfoWatcherMarker>();
        battery_manager.add_watcher(slow_watcher_client.into_proxy());

        let (waiter_proxy, waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::PowerSourceWaiterMarker>();
        let bm_for_serve = battery_manager.clone();
        scope.spawn_local(async move {
            let _ = bm_for_serve.serve_power_source_waiter(waiter_stream).await;
        });

        // Push on-charger state (which blocks `start_watcher_worker` awaiting `_slow_watcher_stream`),
        // then wait for `BATTERY` and push off-charger state.
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::Usb),
                level_percent: Some(50.0),
                ..Default::default()
            },
            None,
        );
        let mut wait_battery = waiter_proxy.wait_for_power_source(
            &fpower::PowerSourceWaiterWaitForPowerSourceRequest {
                name: Some("fxfs-trim".to_string()),
                condition: Some(fpower::PowerSourceCondition::Battery),
                ..Default::default()
            },
        );
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_battery).await.is_pending());

        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Discharging),
                charge_source: Some(fpower::ChargeSource::None),
                level_percent: Some(50.0),
                ..Default::default()
            },
            None,
        );
        let resp = wait_battery
            .await
            .expect("FIDL call should succeed")
            .expect("BATTERY wait must not stall behind a slow BatteryInfoWatcher");
        assert!(resp.wake_lease.is_none());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_wait_for_power_source_sag_failure_returns_wake_lease_unavailable() {
        let recorder_config = RecorderConfig { persistence_dirs: None };
        let scope = fasync::Scope::new();
        let (sag_proxy, mut sag_stream) =
            fidl::endpoints::create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();
        scope.spawn_local(async move {
            while let Some(Ok(request)) = sag_stream.next().await {
                match request {
                    fsystem::ActivityGovernorRequest::AcquireUnmonitoredWakeLease {
                        responder,
                        ..
                    } => {
                        let _ = responder.send(Err(fsystem::AcquireWakeLeaseError::Internal));
                    }
                    other => panic!("Unexpected SAG request: {other:?}"),
                }
            }
        });

        let battery_manager = Rc::new(BatteryManager::new_with_sag(
            recorder_config,
            crate::BatteryManagerConfig::default(),
            Some(sag_proxy),
        ));
        let (waiter_proxy, waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::PowerSourceWaiterMarker>();
        let bm_for_serve = battery_manager.clone();
        scope.spawn_local(async move {
            let _ = bm_for_serve.serve_power_source_waiter(waiter_stream).await;
        });

        // 1. Transition path (`ChargerState`): starts unplugged, waits for `ExternalPower`, then
        //    plugs in while SAG rejects `AcquireUnmonitoredWakeLease`.
        let mut wait_fut = waiter_proxy.wait_for_power_source(
            &fpower::PowerSourceWaiterWaitForPowerSourceRequest {
                name: Some("fxfs-trim".to_string()),
                condition: Some(fpower::PowerSourceCondition::ExternalPower),
                ..Default::default()
            },
        );
        let _ = fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await;
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::Usb),
                level_percent: Some(50.0),
                ..Default::default()
            },
            None,
        );
        assert_eq!(
            wait_fut.await.expect("FIDL call should succeed"),
            Err(fpower::WaitError::WakeLeaseUnavailable)
        );
        assert!(battery_manager.power_source_watchers.borrow().is_empty());

        // 2. Immediate path (`EvaluateWaiter`): already on external power, SAG fails.
        let immediate_res = waiter_proxy
            .wait_for_power_source(&fpower::PowerSourceWaiterWaitForPowerSourceRequest {
                name: Some("fxfs-trim".to_string()),
                condition: Some(fpower::PowerSourceCondition::ExternalPower),
                ..Default::default()
            })
            .await
            .expect("FIDL call should succeed");
        assert_eq!(immediate_res, Err(fpower::WaitError::WakeLeaseUnavailable));
        assert!(battery_manager.power_source_watchers.borrow().is_empty());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_wait_for_power_source_holds_charger_wake_lease_baton_until_reply() {
        let recorder_config = RecorderConfig { persistence_dirs: None };
        let scope = fasync::Scope::new();
        let (sag_proxy, mut sag_stream) =
            fidl::endpoints::create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();

        // No `BatteryInfoWatcher` is registered, so `start_watcher_worker` drops its `wake_lease`
        // handle immediately upon draining `update_sender`.
        let battery_manager = Rc::new(BatteryManager::new_with_sag(
            recorder_config,
            crate::BatteryManagerConfig::default(),
            Some(sag_proxy),
        ));
        let (waiter_proxy, waiter_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpower::PowerSourceWaiterMarker>();
        let bm_for_serve = battery_manager.clone();
        scope.spawn_local(async move {
            let _ = bm_for_serve.serve_power_source_waiter(waiter_stream).await;
        });

        let mut wait_fut = waiter_proxy.wait_for_power_source(
            &fpower::PowerSourceWaiterWaitForPowerSourceRequest {
                name: Some("fxfs-trim".to_string()),
                condition: Some(fpower::PowerSourceCondition::ExternalPower),
                ..Default::default()
            },
        );
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await.is_pending());

        let (baton_peer, baton_lease) = zx::EventPair::create();
        battery_manager.update_cached_battery_info(
            fpower::BatteryInfo {
                status: Some(fpower::BatteryStatus::Ok),
                charge_status: Some(fpower::ChargeStatus::Charging),
                charge_source: Some(fpower::ChargeSource::Usb),
                level_percent: Some(50.0),
                ..Default::default()
            },
            Some(baton_lease),
        );

        let (lease_name, sag_responder) = match sag_stream.next().await {
            Some(Ok(fsystem::ActivityGovernorRequest::AcquireUnmonitoredWakeLease {
                name,
                responder,
            })) => (name, responder),
            other => panic!("Expected AcquireUnmonitoredWakeLease, got {other:?}"),
        };
        assert_eq!(lease_name, "fxfs-trim");

        // Drain all ready tasks (including `start_watcher_worker`) while SAG lease acquisition is
        // still in flight; the duplicated baton must remain held until the reply is sent.
        assert!(fasync::TestExecutor::poll_until_stalled(&mut wait_fut).await.is_pending());
        assert!(
            !is_released(&baton_peer),
            "Charger wake-lease baton must remain held while PowerSourceWaiter acquires SAG lease"
        );

        let (_sag_local, sag_remote) = zx::EventPair::create();
        sag_responder.send(Ok(sag_remote)).expect("SAG reply should succeed");

        let resp = wait_fut
            .await
            .expect("FIDL call should succeed")
            .expect("WaitForPowerSource should succeed");
        assert!(resp.wake_lease.is_some());

        let _ = fasync::TestExecutor::poll_until_stalled(std::future::pending::<()>()).await;
        assert!(
            is_released(&baton_peer),
            "Charger wake-lease baton should be dropped once PowerSourceWaiter reply completes"
        );
    }

    /// Verifies that a custom `full_soc_threshold_percent` controls both `ChargeStatus::Full`
    /// gating on `ChargePhase::Done` and the `premature_charge_done` Inspect anomaly reason.
    #[fuchsia::test]
    async fn test_custom_full_soc_threshold_gates_done_and_premature_anomaly() {
        const CUSTOM_THRESHOLD: u8 = 90;
        const BELOW_THRESHOLD_SOC: f32 = 89.0;
        const AT_THRESHOLD_SOC: f32 = 90.0;

        let (_dir, battery_manager) = create_manager_with_config(crate::BatteryManagerConfig {
            shutdown_offset_percent: 0.0,
            full_soc_threshold_percent: Some(CUSTOM_THRESHOLD),
            ..Default::default()
        });
        connect_unread_battery_driver(&battery_manager);
        let (charger_proxy, _) = fidl::endpoints::create_proxy::<fcharger::ChargerMarker>();
        battery_manager.cache.charger_connected(
            None,
            Subscription::from_driver(None, None, None),
            charger_proxy,
        );

        let charger_done = fcharger::Status {
            online: Some(true),
            source_type: Some(fcharger::SourceType::Usb),
            operating_mode: Some(fcharger::OperatingMode::Charging),
            charge_phase: Some(fcharger::ChargePhase::Done),
            ..Default::default()
        };
        battery_manager.cache.publish_charger(&charger_done, None);

        // Termination below the custom 90% threshold reports NotCharging and records the anomaly.
        let low_battery = fbattery::Status {
            present: Some(true),
            level_percent: Some(BELOW_THRESHOLD_SOC),
            current_ua: Some(100),
            health: Some(fbattery::HealthStatus::Good),
            ..Default::default()
        };
        assert!(battery_manager.apply_update(battery_push(&battery_manager, low_battery)).await);
        assert_eq!(
            battery_manager.get_battery_info_copy().charge_status,
            Some(fpower::ChargeStatus::NotCharging)
        );
        assert_data_tree!(inspect::component::inspector(), root: contains {
            diagnostics: contains {
                anomalies: contains {
                    premature_charge_done_count: 1u64,
                    last_anomaly_reason: "premature_charge_done_below_90_percent",
                },
            },
        });

        // Termination at 90% (>= custom threshold) resolves to Full with 100% UI and no new anomaly.
        let at_threshold_battery = fbattery::Status {
            present: Some(true),
            level_percent: Some(AT_THRESHOLD_SOC),
            current_ua: Some(100),
            health: Some(fbattery::HealthStatus::Good),
            ..Default::default()
        };
        assert!(
            battery_manager
                .apply_update(battery_push(&battery_manager, at_threshold_battery))
                .await
        );
        let full_info = battery_manager.get_battery_info_copy();
        assert_eq!(full_info.charge_status, Some(fpower::ChargeStatus::Full));
        assert_eq!(full_info.level_percent, Some(100.0));
        assert_data_tree!(inspect::component::inspector(), root: contains {
            diagnostics: contains {
                anomalies: contains {
                    premature_charge_done_count: 1u64,
                },
            },
        });
    }
}
