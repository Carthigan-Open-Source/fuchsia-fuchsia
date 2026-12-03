// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "1024"]
// Turn on additional lints that could lead to unexpected crashes in production code
#![warn(clippy::indexing_slicing)]
#![warn(clippy::unwrap_used)]
#![warn(clippy::expect_used)]
#![warn(clippy::unreachable)]
#![warn(clippy::unimplemented)]

use anyhow::{Error, format_err};
use fidl_fuchsia_hardware_power_charger as fcharger;
use fidl_fuchsia_hardware_power_usb as fusb_power;
use fidl_fuchsia_hardware_usb_peripheral as peripheral;
use fidl_fuchsia_hardware_usb_policy as fpolicy;
use fidl_fuchsia_hwinfo as hwinfo;
use fidl_fuchsia_power_system as fsystem;
use fidl_fuchsia_time_alarms as ftalarms;
use fidl_fuchsia_usb_policy as usb_policy;
use fuchsia_component::client::Service;

use fidl::endpoints::{ControlHandle as _, Proxy as _, RequestStream as _};
use fidl_fuchsia_hardware_usb_policy::DeviceState;
use fuchsia_async::TimeoutExt as _;

use futures::channel::mpsc as fmpsc;
use futures::future::{Fuse, FusedFuture};
use futures::{FutureExt, StreamExt};

use log::{info, warn};
use std::collections::VecDeque;
use std::sync::Arc;
mod controller;

use fuchsia_component::server::ServiceFs;

const DEFAULT_SERIAL_NUMBER: &str = "12345678";
const GET_CONFIG_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(500);

const USB_CLASS_COMMUNICATIONS: u8 = 2;
const USB_CLASS_CDC_DATA: u8 = 10;
const USB_CLASS_VENDOR_SPECIFIC: u8 = 255;
const USB_SUBCLASS_ADB: u8 = 0x42;
const USB_PROTOCOL_ADB: u8 = 0x01;
const USB_SUBCLASS_VSOCK: u8 = 0x43;
const USB_PROTOCOL_VSOCK: u8 = 0x00;

/// State shared between the background discovery task and the FIDL server instances.
///
/// It holds the active USB controller state (once discovered) and a list of waiters
/// that need to be notified as soon as the controller becomes available.
struct UsbPolicySharedStateInner {
    /// The active controller state, if discovered.
    controller: Option<Arc<controller::ControllerState>>,

    /// Senders to notify tasks waiting for the controller to become available.
    waiters: Vec<futures::channel::oneshot::Sender<()>>,

    /// Active background task waiting on a hardware wake alarm to reconnect USB.
    pending_reconnect_task: Option<fuchsia_async::Task<()>>,

    /// Active `WakeAlarmsProxy` connection for the pending reconnect alarm so it can be
    /// explicitly cancelled in `timekeeper` if a new `DisconnectCable` arrives before expiration.
    pending_reconnect_alarms: Option<ftalarms::WakeAlarmsProxy>,

    /// Optional injected `WakeAlarmsProxy` for testing.
    wake_alarms_override: Option<ftalarms::WakeAlarmsProxy>,

    /// Optional injected `ActivityGovernorProxy` for testing.
    sag_override: Option<fsystem::ActivityGovernorProxy>,

    /// Optional injected `fusb_power::DebugProxy` for testing.
    usb_power_debug_override: Option<fusb_power::DebugProxy>,

    /// Optional injected `fcharger::DebugProxy` for testing.
    charger_debug_override: Option<fcharger::DebugProxy>,

    #[cfg(test)]
    install_count: usize,
}

/// A thread-safe wrapper around `UsbPolicySharedStateInner` that encapsulates locking.
struct UsbPolicySharedState {
    inner: std::sync::Mutex<UsbPolicySharedStateInner>,
    /// Serializes ConnectCable, DisconnectCable, and the scheduled reconnect so their
    /// `set_connected` calls don't interleave.
    cable_op_lock: futures::lock::Mutex<()>,
    serial_number: String,
    policy_inspect: controller::PolicyInspect,
}

impl UsbPolicySharedState {
    #[cfg(test)]
    pub fn new() -> Self {
        Self::new_with_inspect(DEFAULT_SERIAL_NUMBER.to_string(), controller::PolicyInspect::noop())
    }

    pub fn new_with_inspect(
        serial_number: String,
        policy_inspect: controller::PolicyInspect,
    ) -> Self {
        Self {
            inner: std::sync::Mutex::new(UsbPolicySharedStateInner {
                controller: None,
                waiters: Vec::new(),
                pending_reconnect_task: None,
                pending_reconnect_alarms: None,
                wake_alarms_override: None,
                sag_override: None,
                usb_power_debug_override: None,
                charger_debug_override: None,
                #[cfg(test)]
                install_count: 0,
            }),
            cable_op_lock: futures::lock::Mutex::new(()),
            serial_number,
            policy_inspect,
        }
    }

    pub fn policy_inspect(&self) -> &controller::PolicyInspect {
        &self.policy_inspect
    }

    pub async fn lock_cable_ops(&self) -> futures::lock::MutexGuard<'_, ()> {
        self.cable_op_lock.lock().await
    }

    pub fn get_serial_number(&self) -> String {
        self.serial_number.clone()
    }

    /// Installs `state` as the current controller, closing any previously installed controller.
    ///
    /// Lock order: `UsbPolicySharedState::inner`, then the `ControllerState` lock, then the
    /// `PolicyInspect` history lock.
    pub fn set_controller(&self, state: Arc<controller::ControllerState>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        {
            inner.install_count += 1;
        }
        let old = inner.controller.replace(state.clone());
        if let Some(old) = old
            && !Arc::ptr_eq(&old, &state)
        {
            old.close();
        }
        state.record_current_state();
        for sender in inner.waiters.drain(..) {
            let _ = sender.send(());
        }
    }

    #[cfg(test)]
    pub fn clear_controller(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = inner.controller.take() {
            old.close();
        }
    }

    #[cfg(test)]
    pub fn install_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).install_count
    }

    #[cfg(test)]
    pub fn waiter_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).waiters.len()
    }

    pub fn clear_controller_if_current(&self, expected: &Arc<controller::ControllerState>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = inner.controller.take_if(|current| Arc::ptr_eq(current, expected)) {
            old.close();
        }
    }

    pub fn get_controller(&self) -> Option<Arc<controller::ControllerState>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.controller.clone()
    }

    pub fn set_pending_reconnect(
        &self,
        task: fuchsia_async::Task<()>,
        alarms_proxy: ftalarms::WakeAlarmsProxy,
        deadline_boot_ns: i64,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending_reconnect_task = Some(task);
        inner.pending_reconnect_alarms = Some(alarms_proxy);
        self.policy_inspect.set_pending_reconnect_alarm(deadline_boot_ns);
    }

    pub fn clear_pending_reconnect_alarms(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending_reconnect_alarms = None;
        self.policy_inspect.clear_pending_reconnect_alarm();
    }

    pub fn cancel_pending_reconnect(&self) {
        let (alarms_proxy, _cancelled_task) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let alarms_proxy = inner.pending_reconnect_alarms.take();
            if alarms_proxy.is_some() {
                self.policy_inspect.cancel_pending_reconnect_alarm();
            }
            (alarms_proxy, inner.pending_reconnect_task.take())
        };
        if let Some(alarms_proxy) = alarms_proxy {
            let _ = alarms_proxy.cancel("usb-policy-reconnect");
        }
    }

    pub fn get_wake_alarms(&self) -> Result<ftalarms::WakeAlarmsProxy, zx::Status> {
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(proxy) = &inner.wake_alarms_override {
                return Ok(proxy.clone());
            }
        }
        fuchsia_component::client::connect_to_protocol::<ftalarms::WakeAlarmsMarker>()
            .map_err(|_| zx::Status::UNAVAILABLE)
    }

    pub fn get_sag(&self) -> Option<fsystem::ActivityGovernorProxy> {
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(proxy) = &inner.sag_override {
                return Some(proxy.clone());
            }
        }
        fuchsia_component::client::connect_to_protocol::<fsystem::ActivityGovernorMarker>().ok()
    }

    pub fn get_usb_power_debug_override(&self) -> Option<fusb_power::DebugProxy> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.usb_power_debug_override.clone()
    }

    pub fn get_charger_debug_override(&self) -> Option<fcharger::DebugProxy> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.charger_debug_override.clone()
    }

    #[cfg(test)]
    pub fn set_wake_alarms_for_test(&self, proxy: ftalarms::WakeAlarmsProxy) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.wake_alarms_override = Some(proxy);
    }

    #[cfg(test)]
    pub fn set_sag_for_test(&self, proxy: fsystem::ActivityGovernorProxy) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sag_override = Some(proxy);
    }

    #[cfg(test)]
    pub fn set_usb_power_debug_for_test(&self, proxy: fusb_power::DebugProxy) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.usb_power_debug_override = Some(proxy);
    }

    #[cfg(test)]
    pub fn set_charger_debug_for_test(&self, proxy: fcharger::DebugProxy) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.charger_debug_override = Some(proxy);
    }

    /// Waits for an open controller and subscribes to it without returning an `Arc` handle to the
    /// caller, so long-lived `PolicyProvider` tasks cannot pin stale `ControllerState` instances.
    pub async fn subscribe_to_controller(
        &self,
    ) -> (controller::UsbState, fmpsc::UnboundedReceiver<controller::UsbState>) {
        loop {
            let rx = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(controller) = &inner.controller {
                    if let Some(subscription) = controller.try_subscribe() {
                        return subscription;
                    }
                    // The controller closed before `clear_controller_if_current()` removed it;
                    // drop the stale reference.
                    inner.controller = None;
                }
                inner.waiters.retain(|w| !w.is_canceled());
                let (sender, receiver) = futures::channel::oneshot::channel();
                inner.waiters.push(sender);
                receiver
            };
            let _ = rx.await;
        }
    }
}

#[cfg(test)]
impl Default for UsbPolicySharedState {
    fn default() -> Self {
        Self::new()
    }
}

enum IncomingRequest {
    Health(usb_policy::HealthRequestStream),
    Provider(usb_policy::PolicyProviderRequestStream),
    Configuration(usb_policy::ConfigurationRequestStream),
}

async fn get_peripheral_device() -> Result<peripheral::DeviceProxy, anyhow::Error> {
    let service = Service::open(peripheral::ServiceMarker)?;
    let instance = service.watch_for_any().await?;
    let device = instance.connect_to_device()?;
    Ok(device)
}

async fn get_usb_power_debug_device(
    shared_state: &Arc<UsbPolicySharedState>,
) -> Result<fusb_power::DebugProxy, zx::Status> {
    if let Some(proxy) = shared_state.get_usb_power_debug_override() {
        return Ok(proxy);
    }

    let connect_fut = async {
        let service =
            Service::open(fusb_power::DebugServiceMarker).map_err(|_| zx::Status::UNAVAILABLE)?;
        let instance = service.watch_for_any().await.map_err(|_| zx::Status::UNAVAILABLE)?;
        instance.connect_to_debug().map_err(|_| zx::Status::UNAVAILABLE)
    };

    connect_fut
        .on_timeout(zx::MonotonicInstant::after(GET_CONFIG_TIMEOUT), || {
            Err(zx::Status::UNAVAILABLE)
        })
        .await
}

async fn get_charger_debug_device(
    shared_state: &Arc<UsbPolicySharedState>,
) -> Option<fcharger::DebugProxy> {
    if let Some(proxy) = shared_state.get_charger_debug_override() {
        return Some(proxy);
    }

    let connect_fut = async {
        let service =
            Service::open(fcharger::DebugServiceMarker).map_err(|_| zx::Status::UNAVAILABLE)?;
        let instance = service.watch_for_any().await.map_err(|_| zx::Status::UNAVAILABLE)?;
        instance.connect_to_debug().map_err(|_| zx::Status::UNAVAILABLE)
    };

    connect_fut
        .on_timeout(zx::MonotonicInstant::after(GET_CONFIG_TIMEOUT), || {
            Err(zx::Status::UNAVAILABLE)
        })
        .await
        .ok()
}

/// Applies or clears the charger `OperatingMode::Discharging` override so that a USB-A host
/// connection (where 5V VBUS stays active after CC1/CC2 are opened) stops drawing USB power
/// during `DisconnectCable`.
async fn set_charger_cable_connected(
    charger_debug: Option<&fcharger::DebugProxy>,
    connected: bool,
) {
    let Some(charger_debug) = charger_debug else {
        return;
    };
    let options = fcharger::ControlOptions {
        operating_mode: Some(fcharger::OperatingMode::Discharging),
        ..Default::default()
    };
    let res = if connected {
        charger_debug.clear_control(&options).await
    } else {
        charger_debug.set_control(&options).await
    };
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            warn!("Charger Debug (connected={connected}) returned error: {e:?}");
        }
        Err(e) => {
            warn!("Charger Debug (connected={connected}) FIDL error: {e:?}");
        }
    }
}

async fn fetch_serial_number() -> String {
    let Ok(device_info_proxy) =
        fuchsia_component::client::connect_to_protocol::<hwinfo::DeviceMarker>()
    else {
        warn!(
            "Failed to connect to fuchsia.hwinfo.Device; using default serial {DEFAULT_SERIAL_NUMBER}"
        );
        return DEFAULT_SERIAL_NUMBER.to_string();
    };

    match device_info_proxy.get_info().await {
        Ok(info) => {
            if let Some(serial) = info.serial_number {
                if !serial.is_empty() {
                    serial
                } else {
                    warn!(
                        "fuchsia.hwinfo.Device returned empty serial; using default serial {DEFAULT_SERIAL_NUMBER}"
                    );
                    DEFAULT_SERIAL_NUMBER.to_string()
                }
            } else {
                warn!(
                    "fuchsia.hwinfo.Device returned no serial; using default serial {DEFAULT_SERIAL_NUMBER}"
                );
                DEFAULT_SERIAL_NUMBER.to_string()
            }
        }
        Err(e) => {
            warn!(
                "Failed to get info from fuchsia.hwinfo.Device: {:?}; using default serial {DEFAULT_SERIAL_NUMBER}",
                e
            );
            DEFAULT_SERIAL_NUMBER.to_string()
        }
    }
}

async fn handle_get_configuration()
-> Result<(peripheral::DeviceDescriptor, Vec<Vec<peripheral::FunctionDescriptor>>), zx::Status> {
    let get_config_fut = async {
        let device = get_peripheral_device().await.map_err(|_| zx::Status::UNAVAILABLE)?;
        let (device_desc, config_descriptors) = device
            .get_configuration()
            .await
            .map_err(|_| zx::Status::INTERNAL)?
            .map_err(zx::Status::err_from_raw)?;
        Ok((device_desc, config_descriptors))
    };

    get_config_fut
        .on_timeout(zx::MonotonicInstant::after(GET_CONFIG_TIMEOUT), || Err(zx::Status::TIMED_OUT))
        .await
}

async fn handle_set_configuration(
    mut device_desc: peripheral::DeviceDescriptor,
    config_descriptors: Vec<Vec<peripheral::FunctionDescriptor>>,
    serial_number: String,
) -> Result<(), zx::Status> {
    let device = get_peripheral_device().await.map_err(|_| zx::Status::UNAVAILABLE)?;
    if device_desc.serial.is_empty() {
        device_desc.serial = serial_number;
    }
    device.clear_functions().await.map_err(|_| zx::Status::INTERNAL)?;
    device
        .set_configuration(&device_desc, &config_descriptors)
        .await
        .map_err(|_| zx::Status::INTERNAL)?
        .map_err(zx::Status::err_from_raw)?;
    Ok(())
}

/// Records a late `WakeAlarms` wait failure and attempts a best-effort cable reconnect.
async fn fallback_reconnect_after_alarm_error(
    charger_debug: Option<&fcharger::DebugProxy>,
    usb_power_debug: &fusb_power::DebugProxy,
    policy_inspect: &controller::PolicyInspect,
) -> Result<(), zx::Status> {
    policy_inspect.record_wake_alarm_error();
    set_charger_cable_connected(charger_debug, true).await;
    match usb_power_debug.set_connected(true, None).await {
        Ok(Ok(())) => policy_inspect.clear_cable_disconnected(),
        res => {
            warn!("Fallback cable reconnect after wake alarm error failed: {:?}", res);
            policy_inspect.record_cable_op_error();
        }
    }
    Err(zx::Status::INTERNAL)
}

/// Disconnects Type-C CC lines and, when `duration > 0`, arms a wake alarm to reconnect them.
///
/// A failed `DisconnectCable` leaves any pending reconnect and its pending `wait=true` reply in
/// place.
async fn handle_disconnect_cable(
    duration: i64,
    wait: bool,
    shared_state: &Arc<UsbPolicySharedState>,
) -> Result<Option<futures::channel::oneshot::Receiver<Result<(), zx::Status>>>, zx::Status> {
    if duration < 0 || (wait && duration == 0) {
        return Err(zx::Status::INVALID_ARGS);
    }

    let _cable_op_guard = shared_state.lock_cable_ops().await;

    let usb_power_debug = get_usb_power_debug_device(shared_state).await.inspect_err(|_| {
        shared_state.policy_inspect().record_cable_op_error();
    })?;
    let charger_debug = get_charger_debug_device(shared_state).await;
    let setup_lease = if let Some(sag_proxy) = shared_state.get_sag() {
        sag_proxy.acquire_wake_lease("usb-policy-disconnect-setup").await.ok().and_then(Result::ok)
    } else {
        None
    };
    if duration == 0 {
        usb_power_debug
            .set_connected(false, None)
            .await
            .map_err(|_| zx::Status::INTERNAL)
            .and_then(|r| r.map_err(|_| zx::Status::INTERNAL))
            .inspect_err(|_| shared_state.policy_inspect().record_cable_op_error())?;
        shared_state.cancel_pending_reconnect();
        set_charger_cable_connected(charger_debug.as_ref(), false).await;
        shared_state.policy_inspect().record_disconnect_cable();
        return Ok(None);
    }

    let alarms_proxy = shared_state.get_wake_alarms().inspect_err(|_| {
        shared_state.policy_inspect().record_wake_alarm_error();
        shared_state.policy_inspect().record_cable_op_error();
    })?;

    let setup_done = zx::Event::create();
    let setup_done_dup =
        setup_done.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(|_| zx::Status::INTERNAL)?;

    let deadline = zx::BootInstant::after(zx::BootDuration::from_nanos(duration));
    let mut alarm = alarms_proxy.set_and_wait(
        deadline,
        ftalarms::SetMode::NotifySetupDone(setup_done_dup),
        "usb-policy-reconnect",
    );

    // Wait until the alarm is armed before disconnecting USB. WakeAlarms is pipelined, so an
    // unavailable service only surfaces PEER_CLOSED once SetAndWait is awaited, and without this
    // wait the caller's USB session would drop with no wake timer. `alarm` only completes first if
    // SetAndWait failed or the alarm already fired.
    let setup_wait = fuchsia_async::OnSignals::new(&setup_done, zx::Signals::EVENT_SIGNALED);
    let early_lease = futures::select! {
        _ = setup_wait.fuse() => None,
        res = alarm => match res {
            Ok(Ok(lease)) => Some(lease),
            Ok(Err(e)) => {
                warn!("WakeAlarms.SetAndWait returned error during setup: {:?}", e);
                shared_state.policy_inspect().record_wake_alarm_error();
                shared_state.policy_inspect().record_cable_op_error();
                return Err(zx::Status::INTERNAL);
            }
            Err(e) => {
                warn!("WakeAlarms.SetAndWait FIDL error during setup: {:?}", e);
                shared_state.policy_inspect().record_wake_alarm_error();
                shared_state.policy_inspect().record_cable_op_error();
                return Err(zx::Status::UNAVAILABLE);
            }
        },
    };

    if let Err(e) = usb_power_debug
        .set_connected(false, None)
        .await
        .map_err(|_| zx::Status::INTERNAL)
        .and_then(|r| r.map_err(|_| zx::Status::INTERNAL))
    {
        let _ = alarms_proxy.cancel("usb-policy-reconnect");
        shared_state.policy_inspect().record_cable_op_error();
        return Err(e);
    }
    // Cancel the previous reconnect only now, so a failed setup leaves it in place. WakeAlarms
    // alarm IDs are scoped to a connection and get_wake_alarms() opens a new connection per call,
    // so cancelling the previous alarm doesn't cancel the one armed above. The test override
    // shares one connection, so the tests don't cover this.
    shared_state.cancel_pending_reconnect();
    set_charger_cable_connected(charger_debug.as_ref(), false).await;
    shared_state.policy_inspect().record_disconnect_cable();
    drop(setup_lease);

    let (completion_tx, completion_rx) = futures::channel::oneshot::channel();
    let state_for_task = shared_state.clone();
    let reconnect_task = fuchsia_async::Task::local(async move {
        let alarm_res = match early_lease {
            Some(lease) => Ok(Ok(lease)),
            None => alarm.await,
        };
        let _cable_op_guard = state_for_task.lock_cable_ops().await;
        state_for_task.clear_pending_reconnect_alarms();

        let completion_res = match alarm_res {
            Ok(Ok(alarm_wake_lease)) => {
                state_for_task.policy_inspect().record_wake_alarm_fired();
                set_charger_cable_connected(charger_debug.as_ref(), true).await;
                let res = usb_power_debug
                    .set_connected(true, Some(alarm_wake_lease))
                    .await
                    .map_err(|_| zx::Status::INTERNAL)
                    .and_then(|r| r.map_err(|_| zx::Status::INTERNAL));
                match res {
                    Ok(()) => state_for_task.policy_inspect().clear_cable_disconnected(),
                    Err(e) => {
                        warn!("Scheduled wake alarm cable reconnect failed: {:?}", e);
                        state_for_task.policy_inspect().record_cable_op_error();
                    }
                }
                res
            }
            Ok(Err(ftalarms::WakeAlarmsError::Dropped)) => {
                warn!("WakeAlarms.SetAndWait was dropped/cancelled");
                state_for_task.policy_inspect().record_wake_alarm_cancelled();
                Err(zx::Status::CANCELED)
            }
            Ok(Err(e)) => {
                warn!("WakeAlarms.SetAndWait returned error: {:?}", e);
                fallback_reconnect_after_alarm_error(
                    charger_debug.as_ref(),
                    &usb_power_debug,
                    state_for_task.policy_inspect(),
                )
                .await
            }
            Err(e) => {
                warn!("WakeAlarms.SetAndWait FIDL error: {:?}", e);
                fallback_reconnect_after_alarm_error(
                    charger_debug.as_ref(),
                    &usb_power_debug,
                    state_for_task.policy_inspect(),
                )
                .await
            }
        };
        let _ = completion_tx.send(completion_res);
    });

    shared_state.set_pending_reconnect(reconnect_task, alarms_proxy, deadline.into_nanos());
    Ok(wait.then_some(completion_rx))
}

async fn handle_connect_cable(shared_state: &Arc<UsbPolicySharedState>) -> Result<(), zx::Status> {
    let _cable_op_guard = shared_state.lock_cable_ops().await;
    let usb_power_debug = get_usb_power_debug_device(shared_state).await.inspect_err(|e| {
        warn!("ConnectCable: failed to connect to USB power debug service: {:?}", e);
        shared_state.policy_inspect().record_cable_op_error();
    })?;
    let charger_debug = get_charger_debug_device(shared_state).await;
    let wake_lease = match shared_state.get_sag() {
        Some(sag_proxy) => match sag_proxy.acquire_wake_lease("usb-policy-connect").await {
            Ok(Ok(lease)) => Some(lease),
            Ok(Err(e)) => {
                warn!("ConnectCable: AcquireWakeLease returned error: {:?}", e);
                None
            }
            Err(e) => {
                warn!("ConnectCable: AcquireWakeLease FIDL error: {:?}", e);
                None
            }
        },
        None => {
            warn!("ConnectCable: fuchsia.power.system.ActivityGovernor unavailable");
            None
        }
    };

    set_charger_cable_connected(charger_debug.as_ref(), true).await;
    usb_power_debug
        .set_connected(true, wake_lease)
        .await
        .map_err(|e| {
            warn!("ConnectCable: SetConnected(true) FIDL error: {:?}", e);
            zx::Status::INTERNAL
        })
        .and_then(|r| {
            r.map_err(|e| {
                warn!("ConnectCable: SetConnected(true) returned error: {:?}", e);
                zx::Status::INTERNAL
            })
        })
        .inspect_err(|_| shared_state.policy_inspect().record_cable_op_error())?;

    shared_state.policy_inspect().record_connect_cable();

    // Cancel any pending reconnect only after SetConnected(true) succeeds, so a failure leaves the
    // armed fallback reconnect and its pending `wait=true` reply in place.
    shared_state.cancel_pending_reconnect();
    Ok(())
}

async fn run_configuration_server(
    mut stream: usb_policy::ConfigurationRequestStream,
    shared_state: Arc<UsbPolicySharedState>,
) {
    // Run `wait=true` replies off the request loop so the same connection can still handle
    // ConnectCable or DisconnectCable, and dropping this scope on client close drops only the
    // pending replies, not the reconnect task in shared state.
    let wait_scope = fuchsia_async::Scope::new();
    while let Some(request_result) = stream.next().await {
        match request_result {
            Ok(request) => match request {
                usb_policy::ConfigurationRequest::GetConfiguration { responder } => {
                    match handle_get_configuration().await {
                        Ok((device_desc, config_descriptors)) => {
                            if let Err(e) = responder.send(Ok((&device_desc, &config_descriptors)))
                            {
                                warn!("Failed to send GetConfiguration response: {:?}", e);
                            }
                        }
                        Err(status) => {
                            if let Err(e) = responder.send(Err(status.into_raw())) {
                                warn!("Failed to send GetConfiguration error: {:?}", e);
                            }
                        }
                    }
                }
                usb_policy::ConfigurationRequest::SetConfiguration {
                    device_desc,
                    config_descriptors,
                    responder,
                } => match handle_set_configuration(
                    device_desc,
                    config_descriptors,
                    shared_state.get_serial_number(),
                )
                .await
                {
                    Ok(()) => {
                        if let Err(e) = responder.send(Ok(())) {
                            warn!("Failed to send SetConfiguration response: {:?}", e);
                        }
                    }
                    Err(status) => {
                        if let Err(e) = responder.send(Err(status.into_raw())) {
                            warn!("Failed to send SetConfiguration error: {:?}", e);
                        }
                    }
                },
                usb_policy::ConfigurationRequest::DisconnectCable { duration, wait, responder } => {
                    match handle_disconnect_cable(duration, wait, &shared_state).await {
                        Ok(None) => {
                            if let Err(e) = responder.send(Ok(())) {
                                warn!("Failed to send DisconnectCable response: {:?}", e);
                            }
                        }
                        Ok(Some(completion_rx)) => {
                            wait_scope.spawn_local(async move {
                                let result = match completion_rx.await {
                                    Ok(Ok(())) => Ok(()),
                                    Ok(Err(status)) => Err(status.into_raw()),
                                    Err(_) => Err(zx::Status::CANCELED.into_raw()),
                                };
                                if let Err(e) = responder.send(result) {
                                    warn!("Failed to send DisconnectCable response: {:?}", e);
                                }
                            });
                        }
                        Err(status) => {
                            if let Err(e) = responder.send(Err(status.into_raw())) {
                                warn!("Failed to send DisconnectCable error: {:?}", e);
                            }
                        }
                    }
                }
                usb_policy::ConfigurationRequest::ConnectCable { responder } => {
                    match handle_connect_cable(&shared_state).await {
                        Ok(()) => {
                            if let Err(e) = responder.send(Ok(())) {
                                warn!("Failed to send ConnectCable response: {:?}", e);
                            }
                        }
                        Err(status) => {
                            if let Err(e) = responder.send(Err(status.into_raw())) {
                                warn!("Failed to send ConnectCable error: {:?}", e);
                            }
                        }
                    }
                }
                usb_policy::ConfigurationRequest::_UnknownMethod { .. } => {
                    warn!("Unknown Configuration request");
                }
            },
            Err(e) => {
                warn!("ConfigurationRequestStream error: {:?}", e);
                break;
            }
        }
    }
}

async fn wait_for_state_change(
    current_state: controller::UsbState,
    mut rx: fmpsc::UnboundedReceiver<controller::UsbState>,
    shared_state: &Arc<UsbPolicySharedState>,
) -> (controller::UsbState, fmpsc::UnboundedReceiver<controller::UsbState>) {
    loop {
        match rx.next().await {
            Some(mut new_state) => {
                // Drain any additional buffered states
                while let Some(Some(latest_state)) = rx.next().now_or_never() {
                    new_state = latest_state;
                }
                if new_state != current_state {
                    return (new_state, rx);
                }
            }
            None => {
                if current_state.device_state != DeviceState::NotAttached {
                    // The controller was dropped while attached/configured; notify client.
                    return (
                        controller::UsbState { device_state: DeviceState::NotAttached, address: 0 },
                        rx,
                    );
                }
                // Already NotAttached or notified; wait for the next controller.
                let (new_initial, new_rx) = shared_state.subscribe_to_controller().await;
                rx = new_rx;
                if new_initial != current_state {
                    return (new_initial, rx);
                }
            }
        }
    }
}

/// Awaits `fut` until it completes or `on_closed` resolves (the FIDL peer closes).
///
/// Returns `None` if `on_closed` has already resolved or resolves before `fut` completes, so
/// parked hanging-get server tasks exit promptly instead of waiting for the next controller event.
async fn await_or_closed<F, C>(fut: F, mut on_closed: &mut C) -> Option<F::Output>
where
    F: Future,
    C: FusedFuture + Unpin,
{
    if on_closed.is_terminated() {
        return None;
    }
    futures::select_biased! {
        _ = on_closed => None,
        res = fut.fuse() => Some(res),
    }
}

async fn run_provider_server(
    mut stream: usb_policy::PolicyProviderRequestStream,
    shared_state: Arc<UsbPolicySharedState>,
) {
    let control_handle = stream.control_handle();
    let mut on_closed = std::pin::pin!(control_handle.on_closed().fuse());
    let Some((mut current_state, mut rx)) =
        await_or_closed(shared_state.subscribe_to_controller(), &mut on_closed).await
    else {
        return;
    };
    // We haven't sent anything to the client yet, so the first WatchDeviceState
    // should get `current_state`.
    let mut is_first_call = true;

    while let Some(request_result) = stream.next().await {
        match request_result {
            Ok(request) => match request {
                usb_policy::PolicyProviderRequest::WatchDeviceState { responder } => {
                    if !is_first_call {
                        let Some((new_state, new_rx)) = await_or_closed(
                            wait_for_state_change(current_state, rx, &shared_state),
                            &mut on_closed,
                        )
                        .await
                        else {
                            return;
                        };
                        current_state = new_state;
                        rx = new_rx;
                    }
                    is_first_call = false;

                    let update = fpolicy::DeviceStateUpdate {
                        state: Some(current_state.device_state),
                        address: Some(current_state.address),
                        ..Default::default()
                    };
                    if let Err(e) = responder.send(Ok(&update)) {
                        warn!("Failed to send PolicyProvider response: {:?}", e);
                    }
                }
                usb_policy::PolicyProviderRequest::_UnknownMethod { .. } => {
                    warn!("Unknown PolicyProvider request");
                }
            },
            Err(e) => {
                warn!("PolicyProviderRequestStream error: {:?}", e);
                break;
            }
        }
    }
}

fn collate_function_health(
    config_descriptors: &[Vec<peripheral::FunctionDescriptor>],
    is_attached: bool,
    is_configured: bool,
) -> (usb_policy::AdbHealth, usb_policy::CdcEthernetHealth, usb_policy::VsockHealth) {
    let mut adb_configured = false;
    let mut cdc_configured = false;
    let mut vsock_configured = false;

    // TODO(https://fxbug.dev/547909518): Currently inspects all configurations; when multi-config
    // peripheral support is added, restrict this check to the currently active configuration.
    for config in config_descriptors {
        for func in config {
            match func.interface_class {
                USB_CLASS_COMMUNICATIONS | USB_CLASS_CDC_DATA => cdc_configured = true,
                USB_CLASS_VENDOR_SPECIFIC => {
                    if func.interface_subclass == USB_SUBCLASS_ADB
                        && func.interface_protocol == USB_PROTOCOL_ADB
                    {
                        adb_configured = true;
                    } else if func.interface_subclass == USB_SUBCLASS_VSOCK
                        && func.interface_protocol == USB_PROTOCOL_VSOCK
                    {
                        vsock_configured = true;
                    }
                }
                _ => {}
            }
        }
    }

    let compute_status = |configured: bool| -> (usb_policy::FunctionStatus, String) {
        if !configured {
            (usb_policy::FunctionStatus::Disabled, "Not configured".to_string())
        } else if !is_attached {
            (usb_policy::FunctionStatus::Disconnected, "Cable disconnected".to_string())
        } else if is_configured {
            (usb_policy::FunctionStatus::Connected, "Active and connected".to_string())
        } else {
            (
                usb_policy::FunctionStatus::Disconnected,
                "Enumerating / Waiting for host configuration".to_string(),
            )
        }
    };

    let (adb_status, adb_details) = compute_status(adb_configured);
    let (cdc_status, cdc_details) = compute_status(cdc_configured);
    let (vsock_status, vsock_details) = compute_status(vsock_configured);

    let adb = usb_policy::AdbHealth {
        status: Some(adb_status),
        details: Some(adb_details),
        ..Default::default()
    };

    let cdc_ethernet = usb_policy::CdcEthernetHealth {
        status: Some(cdc_status),
        details: Some(cdc_details),
        ..Default::default()
    };

    let vsock = usb_policy::VsockHealth {
        status: Some(vsock_status),
        // TODO(https://fxbug.dev/547909518): Query actual open socket channel count from the vsock-service
        // driver once an Inspect or FIDL interface is exposed.
        active_channels: None,
        details: Some(vsock_details),
        ..Default::default()
    };

    (adb, cdc_ethernet, vsock)
}

async fn build_health_report(shared_state: &Arc<UsbPolicySharedState>) -> usb_policy::HealthReport {
    let controller = shared_state.get_controller();
    let (dev_state, address) = if let Some(state) = &controller {
        let current_state = state.get_state();
        (Some(current_state.device_state), Some(current_state.address))
    } else {
        (None, None)
    };

    let is_attached = dev_state.is_some_and(|s| s != DeviceState::NotAttached);
    let is_configured = dev_state == Some(DeviceState::Configured);

    let cable_status = dev_state.map(|s| {
        if s != DeviceState::NotAttached {
            usb_policy::CableStatus::Connected
        } else {
            usb_policy::CableStatus::Disconnected
        }
    });

    let (adb, cdc_ethernet, vsock) = match handle_get_configuration().await {
        Ok((_device_desc, config_descriptors)) => {
            collate_function_health(&config_descriptors, is_attached, is_configured)
        }
        Err(status) => {
            let err_msg = format!("Failed to query peripheral configuration: {status}");
            let adb = usb_policy::AdbHealth {
                status: Some(usb_policy::FunctionStatus::Error),
                details: Some(err_msg.clone()),
                ..Default::default()
            };
            let cdc_ethernet = usb_policy::CdcEthernetHealth {
                status: Some(usb_policy::FunctionStatus::Error),
                details: Some(err_msg.clone()),
                ..Default::default()
            };
            let vsock = usb_policy::VsockHealth {
                status: Some(usb_policy::FunctionStatus::Error),
                active_channels: None,
                details: Some(err_msg),
                ..Default::default()
            };
            (adb, cdc_ethernet, vsock)
        }
    };

    usb_policy::HealthReport {
        state: dev_state,
        address,
        cable_status,
        adb: Some(adb),
        cdc_ethernet: Some(cdc_ethernet),
        vsock: Some(vsock),
        ..Default::default()
    }
}

async fn run_health_server(
    mut stream: usb_policy::HealthRequestStream,
    shared_state: Arc<UsbPolicySharedState>,
) {
    while let Some(request_result) = stream.next().await {
        match request_result {
            Ok(request) => match request {
                usb_policy::HealthRequest::GetReport { responder } => {
                    let report = build_health_report(&shared_state).await;
                    if let Err(e) = responder.send(Ok(&report)) {
                        warn!("Failed to send Health report: {:?}", e);
                    }
                }
                usb_policy::HealthRequest::_UnknownMethod { .. } => {
                    warn!("Unknown Health request");
                }
            },
            Err(e) => {
                warn!("HealthRequestStream error: {:?}", e);
                break;
            }
        }
    }
}

struct ControllerClearGuard<'a> {
    shared_state: &'a Arc<UsbPolicySharedState>,
    controller_state: Arc<controller::ControllerState>,
}

impl Drop for ControllerClearGuard<'_> {
    fn drop(&mut self) {
        self.shared_state.clear_controller_if_current(&self.controller_state);
    }
}

async fn monitor_controller_instance(
    controller: fpolicy::ControllerProxy,
    shared_state: &Arc<UsbPolicySharedState>,
) -> Result<(), Error> {
    // Install the controller immediately rather than waiting for the first WatchDeviceState reply:
    // if usb-policy restarts while a peripheral controller is already bound, WatchDeviceState may
    // hang until the next physical USB event.
    let controller_state = Arc::new(controller::ControllerState::with_inspect(
        controller,
        DeviceState::NotAttached,
        0,
        shared_state.policy_inspect().clone(),
    ));
    shared_state.set_controller(controller_state.clone());
    let _clear_guard =
        ControllerClearGuard { shared_state, controller_state: controller_state.clone() };
    controller_state.monitor_device_state().await
}

#[derive(Debug)]
struct DiscoveryOutcome {
    deferred: bool,
    result: Result<(), Error>,
}

fn log_discovery_restart(outcome: DiscoveryOutcome) {
    match outcome {
        DiscoveryOutcome { deferred: true, result: Err(e) } => info!(
            "Active controller exited after background discovery failure ({e:?}); restarting discovery"
        ),
        DiscoveryOutcome { deferred: true, result: Ok(()) } => info!(
            "Active controller exited after controller service directory watcher ended; restarting discovery"
        ),
        DiscoveryOutcome { deferred: false, result: Err(e) } => {
            warn!("Background discovery failed ({e:?}); restarting discovery");
        }
        DiscoveryOutcome { deferred: false, result: Ok(()) } => {
            warn!("Controller service directory watcher ended; restarting discovery");
        }
    }
}

/// Watches `service` on a single directory-watcher stream while concurrently monitoring the active
/// controller instance.
///
/// Using `ServiceInstanceStream::with_idle_signal` lets initial `EXISTING` instances be drained
/// immediately from the directory watcher without letting a dying `EXISTING` entry in arbitrary
/// directory order preempt an active controller (closed `EXISTING` channels are skipped via
/// `is_closed()` before promotion to active). Any new instance published after `WatchEvent::IDLE`
/// (`ADDED`) immediately supersedes the active controller and clears older `EXISTING` fallbacks so
/// a wedged `WatchDeviceState` retry loop cannot stall recovery. If the directory watcher stream
/// ends or fails while a controller is active, the active controller remains running until it exits
/// on its own before restarting discovery.
async fn monitor_service_instances(
    service: Service<fpolicy::ServiceMarker>,
    shared_state: &Arc<UsbPolicySharedState>,
) -> DiscoveryOutcome {
    let (idle_tx, idle_rx) = futures::channel::oneshot::channel();
    let instance_stream = match service.watch().await {
        Ok(stream) => stream.with_idle_signal(idle_tx),
        Err(e) => return DiscoveryOutcome { deferred: false, result: Err(e) },
    };
    monitor_instance_stream(instance_stream, idle_rx, shared_state).await
}

async fn monitor_instance_stream<S>(
    instance_stream: S,
    mut idle_rx: futures::channel::oneshot::Receiver<()>,
    shared_state: &Arc<UsbPolicySharedState>,
) -> DiscoveryOutcome
where
    S: futures::Stream<Item = Result<fpolicy::ServiceProxy, Error>> + Unpin,
{
    let mut instance_stream = Some(instance_stream);
    let mut is_idle = false;
    let mut pending_existing: VecDeque<fpolicy::ControllerProxy> = VecDeque::new();
    let mut active_monitor = Fuse::terminated();
    let mut watcher_exit: Option<DiscoveryOutcome> = None;

    let start_monitor = |proxy: fpolicy::ControllerProxy| {
        monitor_controller_instance(proxy, shared_state).boxed().fuse()
    };

    loop {
        if active_monitor.is_terminated() {
            while let Some(next) = pending_existing.pop_front() {
                if !next.is_closed() {
                    active_monitor = start_monitor(next);
                    break;
                }
            }
            if active_monitor.is_terminated()
                && let Some(outcome) = watcher_exit.take()
            {
                return outcome;
            }
        }

        futures::select_biased! {
            res = active_monitor => {
                if let Err(e) = res {
                    return DiscoveryOutcome { deferred: false, result: Err(e) };
                }
            }
            maybe_instance = async {
                match instance_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            }.fuse() => {
                let result = match maybe_instance {
                    Some(Ok(instance)) => {
                        let controller = match instance.connect_to_controller() {
                            Ok(controller) => controller,
                            Err(e) => {
                                warn!("Failed to connect to controller service instance: {e:?}");
                                continue;
                            }
                        };
                        if !is_idle && matches!(idle_rx.try_recv(), Ok(Some(()))) {
                            is_idle = true;
                        }
                        if is_idle {
                            // A newly published instance after IDLE supersedes any active or queued
                            // earlier controller immediately.
                            pending_existing.clear();
                            active_monitor = start_monitor(controller);
                        } else if active_monitor.is_terminated() {
                            active_monitor = start_monitor(controller);
                        } else {
                            pending_existing.push_back(controller);
                        }
                        continue;
                    }
                    Some(Err(e)) => Err(e),
                    None => Ok(()),
                };
                instance_stream = None;
                let deferred = !active_monitor.is_terminated();
                if deferred {
                    match &result {
                        Err(err) => warn!(
                            "Controller service directory watcher failed while controller active ({err:?}); keeping active controller running"
                        ),
                        Ok(()) => warn!(
                            "Controller service directory watcher ended while controller active; keeping active controller running"
                        ),
                    }
                }
                watcher_exit = Some(DiscoveryOutcome { deferred, result });
            }
        }
    }
}

async fn run_usb_policy_service() -> Result<(), Error> {
    let serial_number = fetch_serial_number().await;
    let root = fuchsia_inspect::component::inspector().root();
    let policy_inspect = controller::PolicyInspect::new(root);
    let shared_state =
        Arc::new(UsbPolicySharedState::new_with_inspect(serial_number, policy_inspect));

    let shared_state_clone = shared_state.clone();
    let scope = fuchsia_async::Scope::new();
    let _task = scope.spawn(async move {
        loop {
            let outcome = match Service::open(fpolicy::ServiceMarker) {
                Ok(client) => monitor_service_instances(client, &shared_state_clone).await,
                Err(e) => DiscoveryOutcome { deferred: false, result: Err(e) },
            };
            log_discovery_restart(outcome);
            fuchsia_async::Timer::new(zx::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(500),
            ))
            .await;
        }
    });

    let mut fs = ServiceFs::new_local();
    fs.dir("svc")
        .add_fidl_service(IncomingRequest::Health)
        .add_service_at(
            "fuchsia.usb.policy.PolicyProvider",
            fuchsia_component::server::FidlService::from(IncomingRequest::Provider),
        )
        .add_service_at(
            "fuchsia.usb.policy.Configuration",
            fuchsia_component::server::FidlService::from(IncomingRequest::Configuration),
        );
    fs.take_and_serve_directory_handle()?;

    let health_server_fut = fs.for_each_concurrent(None, |req| {
        let state = shared_state.clone();
        async move {
            match req {
                IncomingRequest::Health(stream) => run_health_server(stream, state).await,
                IncomingRequest::Provider(stream) => run_provider_server(stream, state).await,
                IncomingRequest::Configuration(stream) => {
                    run_configuration_server(stream, state).await
                }
            }
        }
    });

    let _ = health_server_fut.await;
    Ok(())
}

#[fuchsia::main(logging_tags = ["usb-policy"])]
async fn main() -> Result<(), Error> {
    let _inspect_server_task = inspect_runtime::publish(
        fuchsia_inspect::component::inspector(),
        inspect_runtime::PublishOptions::default(),
    );
    Box::pin(run_usb_policy_service()).await.and(Err(format_err!("USB policy layer stopped")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fidl::endpoints::{ServiceProxy as _, create_proxy_and_stream};
    use fuchsia_async as fasync;
    use std::task::Poll;

    #[fuchsia::test]
    async fn test_health_report() -> Result<(), anyhow::Error> {
        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::Attached,
            42,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state);

        let (health_proxy, stream) = create_proxy_and_stream::<usb_policy::HealthMarker>();

        fasync::Task::local(run_health_server(stream, shared_state)).detach();

        let report_res = health_proxy.get_report().await?;
        let report = match report_res {
            Ok(r) => r,
            Err(e) => return Err(format_err!("Health report error: {:?}", e)),
        };
        assert_eq!(report.state, Some(DeviceState::Attached));
        assert_eq!(report.address, Some(42));
        assert_eq!(report.cable_status, Some(usb_policy::CableStatus::Connected));
        assert!(report.adb.is_some());
        assert!(report.cdc_ethernet.is_some());
        assert!(report.vsock.is_some());
        Ok(())
    }

    #[fuchsia::test]
    async fn test_health_report_configured() -> Result<(), anyhow::Error> {
        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::Configured,
            22,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state);

        let (health_proxy, stream) = create_proxy_and_stream::<usb_policy::HealthMarker>();
        fasync::Task::local(run_health_server(stream, shared_state)).detach();

        let report_res = health_proxy.get_report().await?;
        let report = match report_res {
            Ok(r) => r,
            Err(e) => return Err(format_err!("Health report error: {:?}", e)),
        };
        assert_eq!(report.state, Some(DeviceState::Configured));
        assert_eq!(report.address, Some(22));
        assert_eq!(report.cable_status, Some(usb_policy::CableStatus::Connected));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_health_report_not_attached() -> Result<(), anyhow::Error> {
        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::NotAttached,
            0,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state);

        let (health_proxy, stream) = create_proxy_and_stream::<usb_policy::HealthMarker>();
        fasync::Task::local(run_health_server(stream, shared_state)).detach();

        let report_res = health_proxy.get_report().await?;
        let report = match report_res {
            Ok(r) => r,
            Err(e) => return Err(format_err!("Health report error: {:?}", e)),
        };
        assert_eq!(report.state, Some(DeviceState::NotAttached));
        assert_eq!(report.address, Some(0));
        assert_eq!(report.cable_status, Some(usb_policy::CableStatus::Disconnected));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_provider_server_state() -> Result<(), anyhow::Error> {
        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::Configured,
            10,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state);

        let (provider_proxy, stream) =
            create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();

        fasync::Task::local(run_provider_server(stream, shared_state)).detach();

        let update_res = provider_proxy.watch_device_state().await?;
        let update = match update_res {
            Ok(u) => u,
            Err(e) => return Err(format_err!("Watch state error: {:?}", e)),
        };
        assert_eq!(update.state, Some(DeviceState::Configured));
        assert_eq!(update.address, Some(10));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_health_report_not_ready() -> Result<(), anyhow::Error> {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let (health_proxy, stream) = create_proxy_and_stream::<usb_policy::HealthMarker>();

        fasync::Task::local(run_health_server(stream, shared_state)).detach();

        let report_res = health_proxy.get_report().await?;
        let report = match report_res {
            Ok(r) => r,
            Err(e) => return Err(format_err!("Health report error: {:?}", e)),
        };
        assert_eq!(report.state, None);
        assert_eq!(report.address, None);
        assert_eq!(report.cable_status, None);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_provider_server_wait() -> Result<(), anyhow::Error> {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let (provider_proxy, stream) =
            create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();

        fasync::Task::local(run_provider_server(stream, shared_state.clone())).detach();

        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::Configured,
            10,
            &fuchsia_inspect::Node::default(),
        ));

        let shared_state_clone = shared_state.clone();
        fasync::Task::local(async move {
            shared_state_clone.set_controller(controller_state);
        })
        .detach();

        let update_res = provider_proxy.watch_device_state().await?;
        let update = match update_res {
            Ok(u) => u,
            Err(e) => return Err(format_err!("Watch state error: {:?}", e)),
        };
        assert_eq!(update.state, Some(DeviceState::Configured));
        assert_eq!(update.address, Some(10));
        Ok(())
    }
    #[fuchsia::test]
    async fn test_fetch_serial_number_fallback() {
        let serial = fetch_serial_number().await;
        assert!(!serial.is_empty());
        assert_eq!(serial, "12345678");
    }

    #[fuchsia::test]
    async fn test_configuration_server_unavailable() -> Result<(), anyhow::Error> {
        let (config_proxy, stream) = create_proxy_and_stream::<usb_policy::ConfigurationMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        fasync::Task::local(run_configuration_server(stream, shared_state)).detach();

        let get_res = config_proxy.get_configuration().await?;
        assert_eq!(get_res.err(), Some(zx::Status::UNAVAILABLE.into_raw()));

        let dev_desc = peripheral::DeviceDescriptor {
            bcd_usb: 0x0200,
            b_device_class: 0,
            b_device_sub_class: 0,
            b_device_protocol: 0,
            b_max_packet_size0: 64,
            id_vendor: 0x18d1,
            id_product: 0xa022,
            bcd_device: 0x0100,
            manufacturer: "Test".to_string(),
            product: "Test".to_string(),
            serial: "123".to_string(),
            b_num_configurations: 1,
        };
        let set_res = config_proxy.set_configuration(&dev_desc, &[]).await?;
        assert_eq!(set_res.err(), Some(zx::Status::UNAVAILABLE.into_raw()));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_without_duration() -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            if let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
            }
            events
        });

        assert_eq!(config_proxy.disconnect_cable(0, false).await?, Ok(()));
        assert_eq!(
            config_proxy.disconnect_cable(-1, false).await?,
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            config_proxy.disconnect_cable(0, true).await?,
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(usb_power_debug_events_task.await, vec![(false, false)]);
        // INVALID_ARGS early returns must not increment cable_op_error_count.
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 1u64,
                cable_op_error_count: 0u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_with_duration_survives_client_drop()
    -> anyhow::Result<()> {
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();

        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm_fire_tx, alarm_fire_rx) = futures::channel::oneshot::channel::<()>();
        let _alarms_task = fuchsia_async::Task::local(async move {
            if let Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                mode,
                alarm_id,
                responder,
                ..
            })) = alarms_stream.next().await
            {
                assert_eq!(alarm_id, "usb-policy-reconnect");
                if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                    let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                }
                let _ = alarm_fire_rx.await;
                let (lease_client, _lease_server) = zx::EventPair::create();
                let _ = responder.send(Ok(lease_client));
            }
        });

        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            while let Some(Ok(req)) = usb_power_debug_stream.next().await {
                if let fusb_power::DebugRequest::SetConnected { connected, wake_lease, responder } =
                    req
                {
                    events.push((connected, wake_lease.is_some()));
                    let _ = responder.send(Ok(()));
                    if events.len() == 2 {
                        break;
                    }
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        assert_eq!(config_proxy.disconnect_cable(duration_nanos, false).await?, Ok(()));

        // Simulate debug-dash-launcher / sshd killing usb-cli when the USB link drops.
        drop(config_proxy);

        // Fire the hardware wake alarm and confirm usb-policy reconnects the Type-C cable on its own.
        let _ = alarm_fire_tx.send(());
        let events = usb_power_debug_events_task.await;
        assert_eq!(events, vec![(false, false), (true, true)]);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_peer_closed_does_not_disconnect()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();

        let (alarms_proxy, alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();
        // Drop the server stream immediately to simulate unavailable WakeAlarms (PEER_CLOSED).
        drop(alarms_stream);

        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        assert_eq!(
            config_proxy.disconnect_cable(duration_nanos, false).await?,
            Err(zx::Status::UNAVAILABLE.into_raw())
        );

        // Ensure `usb_power_debug.set_connected(false, None)` was never called.
        assert!(usb_power_debug_stream.next().now_or_never().is_none());
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 0u64,
                cable_op_error_count: 1u64,
                wake_alarm_error_count: 1u64,
                pending_reconnect_alarms_count: 0u64,
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_reconnects_on_late_alarm_error()
    -> anyhow::Result<()> {
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();

        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm_err_tx, alarm_err_rx) = futures::channel::oneshot::channel::<()>();
        let _alarms_task = fuchsia_async::Task::local(async move {
            if let Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                mode,
                alarm_id,
                responder,
                ..
            })) = alarms_stream.next().await
            {
                assert_eq!(alarm_id, "usb-policy-reconnect");
                if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                    let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                }
                let _ = alarm_err_rx.await;
                let _ = responder.send(Err(ftalarms::WakeAlarmsError::Internal));
            }
        });

        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            while let Some(Ok(req)) = usb_power_debug_stream.next().await {
                if let fusb_power::DebugRequest::SetConnected { connected, wake_lease, responder } =
                    req
                {
                    events.push((connected, wake_lease.is_some()));
                    let _ = responder.send(Ok(()));
                    if events.len() == 2 {
                        break;
                    }
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        assert_eq!(config_proxy.disconnect_cable(duration_nanos, false).await?, Ok(()));

        // Simulate late hrtimer failure after setup_done was already signaled.
        let _ = alarm_err_tx.send(());
        let events = usb_power_debug_events_task.await;
        assert_eq!(events, vec![(false, false), (true, false)]);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_connect_cable() -> anyhow::Result<()> {
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();
        let (sag_proxy, mut sag_stream) =
            fidl::endpoints::create_proxy_and_stream::<fsystem::ActivityGovernorMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);
        shared_state.set_sag_for_test(sag_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let sag_names_task = fuchsia_async::Task::local(async move {
            let mut names = Vec::new();
            while let Some(Ok(fsystem::ActivityGovernorRequest::AcquireWakeLease {
                name,
                responder,
            })) = sag_stream.next().await
            {
                names.push(name);
                let (lease_client, _lease_server) = zx::EventPair::create();
                let _ = responder.send(Ok(lease_client));
                if names.len() == 2 {
                    break;
                }
            }
            names
        });

        let alarms_events_task = fuchsia_async::Task::local(async move {
            let mut held_set_and_wait_responder = None;
            let mut cancelled_alarm_id = None;
            while let Some(Ok(req)) = alarms_stream.next().await {
                match req {
                    ftalarms::WakeAlarmsRequest::SetAndWait {
                        mode, alarm_id, responder, ..
                    } => {
                        assert_eq!(alarm_id, "usb-policy-reconnect");
                        if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                            let _ =
                                done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                        }
                        held_set_and_wait_responder = Some(responder);
                    }
                    ftalarms::WakeAlarmsRequest::Cancel { alarm_id, .. } => {
                        cancelled_alarm_id = Some(alarm_id);
                        break;
                    }
                    _ => panic!("unexpected WakeAlarms request: {:?}", req),
                }
            }
            (held_set_and_wait_responder, cancelled_alarm_id)
        });

        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
                if events.len() == 2 {
                    break;
                }
            }
            (events, usb_power_debug_stream)
        });

        // Arm a pending reconnect alarm via DisconnectCable(duration > 0), then cancel it via
        // ConnectCable().
        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        assert_eq!(config_proxy.disconnect_cable(duration_nanos, false).await?, Ok(()));
        assert_eq!(config_proxy.connect_cable().await?, Ok(()));

        let (held_responder, cancelled_alarm_id) = alarms_events_task.await;
        assert_eq!(cancelled_alarm_id.as_deref(), Some("usb-policy-reconnect"));
        assert_eq!(
            sag_names_task.await,
            vec!["usb-policy-disconnect-setup".to_string(), "usb-policy-connect".to_string()]
        );

        let (events, mut usb_power_debug_stream) = usb_power_debug_events_task.await;
        assert_eq!(events, vec![(false, false), (true, true)]);

        // Verify that the background reconnect task was dropped so firing the old SetAndWait
        // responder does not trigger another SetConnected(true).
        if let Some(responder) = held_responder {
            let (lease_client, _lease_server) = zx::EventPair::create();
            let _ = responder.send(Ok(lease_client));
        }
        assert!(usb_power_debug_stream.next().now_or_never().is_none());
        Ok(())
    }

    #[derive(Debug, PartialEq)]
    enum ChargerDebugCall {
        SetControl(fcharger::ControlOptions),
        ClearControl(fcharger::ControlOptions),
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_and_connect_cable_updates_charger_debug()
    -> anyhow::Result<()> {
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (charger_debug_proxy, mut charger_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fcharger::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_charger_debug_for_test(charger_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm_fire_tx, alarm_fire_rx) = futures::channel::oneshot::channel::<()>();
        let _alarms_task = fuchsia_async::Task::local(async move {
            if let Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                mode,
                alarm_id,
                responder,
                ..
            })) = alarms_stream.next().await
            {
                assert_eq!(alarm_id, "usb-policy-reconnect");
                if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                    let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                }
                let _ = alarm_fire_rx.await;
                let (lease_client, _lease_server) = zx::EventPair::create();
                let _ = responder.send(Ok(lease_client));
            }
        });

        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
                if events.len() == 4 {
                    break;
                }
            }
            events
        });

        let charger_debug_events_task = fuchsia_async::Task::local(async move {
            let mut calls = Vec::new();
            while let Some(Ok(req)) = charger_debug_stream.next().await {
                match req {
                    fcharger::DebugRequest::SetControl { options, responder } => {
                        calls.push(ChargerDebugCall::SetControl(options));
                        let _ = responder.send(Ok(()));
                    }
                    fcharger::DebugRequest::ClearControl { options, responder } => {
                        calls.push(ChargerDebugCall::ClearControl(options));
                        let _ = responder.send(Ok(()));
                    }
                    fcharger::DebugRequest::_UnknownMethod { .. } => {
                        panic!("unexpected fcharger::DebugRequest");
                    }
                }
                if calls.len() == 4 {
                    break;
                }
            }
            calls
        });

        // 1. Indefinite disconnect (`duration == 0`) followed by explicit `connect_cable()`.
        assert_eq!(config_proxy.disconnect_cable(0, false).await?, Ok(()));
        assert_eq!(config_proxy.connect_cable().await?, Ok(()));

        // 2. Timed disconnect (`duration > 0`) followed by wake-alarm reconnect.
        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        assert_eq!(config_proxy.disconnect_cable(duration_nanos, false).await?, Ok(()));
        let _ = alarm_fire_tx.send(());

        assert_eq!(
            usb_power_debug_events_task.await,
            vec![(false, false), (true, false), (false, false), (true, true)]
        );
        let expected_options = fcharger::ControlOptions {
            operating_mode: Some(fcharger::OperatingMode::Discharging),
            ..Default::default()
        };
        assert_eq!(
            charger_debug_events_task.await,
            vec![
                ChargerDebugCall::SetControl(expected_options.clone()),
                ChargerDebugCall::ClearControl(expected_options.clone()),
                ChargerDebugCall::SetControl(expected_options.clone()),
                ChargerDebugCall::ClearControl(expected_options),
            ]
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_wait_blocks_until_reconnect_completes()
    -> anyhow::Result<()> {
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm_fire_tx, alarm_fire_rx) = futures::channel::oneshot::channel::<()>();
        let alarms_task = fuchsia_async::Task::local(async move {
            if let Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                mode,
                alarm_id,
                responder,
                ..
            })) = alarms_stream.next().await
            {
                assert_eq!(alarm_id, "usb-policy-reconnect");
                if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                    let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                }
                let _ = alarm_fire_rx.await;
                let (lease_client, _lease_server) = zx::EventPair::create();
                let _ = responder.send(Ok(lease_client));
            }
        });

        let (disconnect_seen_tx, disconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let (reconnect_seen_tx, reconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let (reconnect_reply_tx, reconnect_reply_rx) = futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut disconnect_seen_tx = Some(disconnect_seen_tx);
            let mut reconnect_seen_tx = Some(reconnect_seen_tx);
            let mut reconnect_reply_rx = Some(reconnect_reply_rx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                if !connected {
                    let _ = responder.send(Ok(()));
                    if let Some(tx) = disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    if let Some(tx) = reconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = reconnect_reply_rx.take() {
                        let _ = rx.await;
                    }
                    let _ = responder.send(Ok(()));
                    break;
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let mut disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);

        // Drive until SetConnected(false) has completed, verifying DisconnectCable(wait=true) is
        // still pending while the alarm has not fired.
        disconnect_seen_rx.await?;
        assert!((&mut disconnect_fut).now_or_never().is_none());

        // Fire the alarm and confirm DisconnectCable still waits until SetConnected(true) replies.
        let _ = alarm_fire_tx.send(());
        reconnect_seen_rx.await?;
        assert!((&mut disconnect_fut).now_or_never().is_none());

        let _ = reconnect_reply_tx.send(());
        assert_eq!(disconnect_fut.await?, Ok(()));
        assert_eq!(usb_power_debug_events_task.await, vec![(false, false), (true, true)]);
        drop(config_proxy);
        server_task.await;
        alarms_task.await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_wait_cancelled_by_connect_cable()
    -> anyhow::Result<()> {
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let alarms_task = fuchsia_async::Task::local(async move {
            let mut held_responder = None;
            while let Some(Ok(req)) = alarms_stream.next().await {
                match req {
                    ftalarms::WakeAlarmsRequest::SetAndWait {
                        mode, alarm_id, responder, ..
                    } => {
                        assert_eq!(alarm_id, "usb-policy-reconnect");
                        if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                            let _ =
                                done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                        }
                        held_responder = Some(responder);
                    }
                    ftalarms::WakeAlarmsRequest::Cancel { alarm_id, .. } => {
                        assert_eq!(alarm_id, "usb-policy-reconnect");
                        if let Some(r) = held_responder.take() {
                            let _ = r.send(Err(ftalarms::WakeAlarmsError::Dropped));
                        }
                        break;
                    }
                    _ => {}
                }
            }
        });

        let (disconnect_seen_tx, disconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut disconnect_seen_tx = Some(disconnect_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
                if !connected {
                    if let Some(tx) = disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    break;
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect_seen_rx.await?;

        // A ConnectCable on the same channel must not deadlock behind the waiting DisconnectCable,
        // and must cancel the pending waiter with ZX_ERR_CANCELED.
        assert_eq!(config_proxy.connect_cable().await?, Ok(()));
        assert_eq!(disconnect_fut.await?, Err(zx::Status::CANCELED.into_raw()));
        assert_eq!(usb_power_debug_events_task.await, vec![(false, false), (true, false)]);
        drop(config_proxy);
        server_task.await;
        alarms_task.await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_wait_survives_client_drop()
    -> anyhow::Result<()> {
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task = fuchsia_async::Task::local(run_configuration_server(
            config_stream,
            shared_state.clone(),
        ));

        let (alarm_fire_tx, alarm_fire_rx) = futures::channel::oneshot::channel::<()>();
        let alarms_task = fuchsia_async::Task::local(async move {
            if let Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                mode,
                alarm_id,
                responder,
                ..
            })) = alarms_stream.next().await
            {
                assert_eq!(alarm_id, "usb-policy-reconnect");
                if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                    let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                }
                let _ = alarm_fire_rx.await;
                let (lease_client, _lease_server) = zx::EventPair::create();
                let _ = responder.send(Ok(lease_client));
            }
        });

        let (disconnect_seen_tx, disconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut disconnect_seen_tx = Some(disconnect_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
                if !connected {
                    if let Some(tx) = disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    break;
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect_seen_rx.await?;

        // Drop the waiting client and proxy and confirm the server task exits while the scheduled
        // reconnect still runs to completion.
        drop(disconnect_fut);
        drop(config_proxy);
        server_task.await;

        let _ = alarm_fire_tx.send(());
        assert_eq!(usb_power_debug_events_task.await, vec![(false, false), (true, true)]);
        alarms_task.await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_wait_returns_error_on_late_alarm_error()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm_err_tx, alarm_err_rx) = futures::channel::oneshot::channel::<()>();
        let alarms_task = fuchsia_async::Task::local(async move {
            if let Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                mode,
                alarm_id,
                responder,
                ..
            })) = alarms_stream.next().await
            {
                assert_eq!(alarm_id, "usb-policy-reconnect");
                if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                    let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                }
                let _ = alarm_err_rx.await;
                let _ = responder.send(Err(ftalarms::WakeAlarmsError::Internal));
            }
        });

        let (disconnect_seen_tx, disconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut disconnect_seen_tx = Some(disconnect_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
                if !connected {
                    if let Some(tx) = disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    break;
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect_seen_rx.await?;

        let _ = alarm_err_tx.send(());
        assert_eq!(disconnect_fut.await?, Err(zx::Status::INTERNAL.into_raw()));
        assert_eq!(usb_power_debug_events_task.await, vec![(false, false), (true, false)]);
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 1u64,
                connect_cable_count: 0u64,
                cable_op_error_count: 0u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_error_count: 1u64,
            }
        });
        drop(config_proxy);
        server_task.await;
        alarms_task.await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_wait_returns_error_on_reconnect_failure()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm_fire_tx, alarm_fire_rx) = futures::channel::oneshot::channel::<()>();
        let alarms_task = fuchsia_async::Task::local(async move {
            if let Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                mode,
                alarm_id,
                responder,
                ..
            })) = alarms_stream.next().await
            {
                assert_eq!(alarm_id, "usb-policy-reconnect");
                if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                    let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                }
                let _ = alarm_fire_rx.await;
                let (lease_client, _lease_server) = zx::EventPair::create();
                let _ = responder.send(Ok(lease_client));
            }
        });

        let (disconnect_seen_tx, disconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut disconnect_seen_tx = Some(disconnect_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                if !connected {
                    let _ = responder.send(Ok(()));
                    if let Some(tx) = disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    let _ =
                        responder.send(Err(fidl_fuchsia_hardware_power_source::Error::Internal));
                    break;
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect_seen_rx.await?;

        let _ = alarm_fire_tx.send(());
        assert_eq!(disconnect_fut.await?, Err(zx::Status::INTERNAL.into_raw()));
        assert_eq!(usb_power_debug_events_task.await, vec![(false, false), (true, true)]);
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 1u64,
                cable_op_error_count: 1u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_fired_count: 1u64,
            }
        });
        drop(config_proxy);
        server_task.await;
        alarms_task.await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_wait_cancelled_by_second_disconnect_cable()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm2_fire_tx, alarm2_fire_rx) = futures::channel::oneshot::channel::<()>();
        let alarms_task = fuchsia_async::Task::local(async move {
            let mut alarm2_fire_rx = Some(alarm2_fire_rx);
            let mut held_responders = std::collections::VecDeque::new();
            let mut set_count = 0usize;
            let mut alarm2_task = None;
            while let Some(Ok(req)) = alarms_stream.next().await {
                match req {
                    ftalarms::WakeAlarmsRequest::SetAndWait {
                        mode, alarm_id, responder, ..
                    } => {
                        assert_eq!(alarm_id, "usb-policy-reconnect");
                        if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                            let _ =
                                done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                        }
                        set_count += 1;
                        held_responders.push_back(responder);
                        if set_count == 2
                            && let Some(rx) = alarm2_fire_rx.take()
                        {
                            let fire_responder = held_responders.pop_back();
                            let cancel_responder = held_responders.pop_front();
                            held_responders = cancel_responder.into_iter().collect();
                            if let Some(r) = fire_responder {
                                alarm2_task = Some(fuchsia_async::Task::local(async move {
                                    let _ = rx.await;
                                    let (lease_client, _lease_server) = zx::EventPair::create();
                                    let _ = r.send(Ok(lease_client));
                                }));
                            }
                        }
                    }
                    ftalarms::WakeAlarmsRequest::Cancel { alarm_id, .. } => {
                        assert_eq!(alarm_id, "usb-policy-reconnect");
                        if let Some(r) = held_responders.pop_front() {
                            let _ = r.send(Err(ftalarms::WakeAlarmsError::Dropped));
                        }
                    }
                    _ => {}
                }
            }
            if let Some(task) = alarm2_task {
                task.await;
            }
        });

        let (first_disconnect_seen_tx, first_disconnect_seen_rx) =
            futures::channel::oneshot::channel::<()>();
        let (second_disconnect_seen_tx, second_disconnect_seen_rx) =
            futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut first_disconnect_seen_tx = Some(first_disconnect_seen_tx);
            let mut second_disconnect_seen_tx = Some(second_disconnect_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
                if !connected {
                    if let Some(tx) = first_disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    } else if let Some(tx) = second_disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    break;
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let first_disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        first_disconnect_seen_rx.await?;

        // A second DisconnectCable on the same channel must not deadlock behind the waiting
        // DisconnectCable, and must cancel the first waiter with ZX_ERR_CANCELED.
        let second_disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        second_disconnect_seen_rx.await?;
        assert_eq!(first_disconnect_fut.await?, Err(zx::Status::CANCELED.into_raw()));
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 2u64,
                pending_reconnect_alarms_count: 1u64,
                wake_alarm_cancelled_count: 1u64,
            }
        });

        let _ = alarm2_fire_tx.send(());
        assert_eq!(second_disconnect_fut.await?, Ok(()));
        assert_eq!(
            usb_power_debug_events_task.await,
            vec![(false, false), (false, false), (true, true)]
        );
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 2u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_fired_count: 1u64,
                wake_alarm_cancelled_count: 1u64,
            }
        });
        drop(config_proxy);
        server_task.await;
        alarms_task.await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_setup_failure_preserves_pending_wait()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm1_fire_tx, alarm1_fire_rx) = futures::channel::oneshot::channel::<()>();
        let alarms_task = fuchsia_async::Task::local(async move {
            let mut alarm1_fire_rx = Some(alarm1_fire_rx);
            let mut set_count = 0usize;
            let mut alarm1_task = None;
            while let Some(Ok(req)) = alarms_stream.next().await {
                match req {
                    ftalarms::WakeAlarmsRequest::SetAndWait {
                        mode, alarm_id, responder, ..
                    } => {
                        assert_eq!(alarm_id, "usb-policy-reconnect");
                        set_count += 1;
                        if set_count == 1 {
                            if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                                let _ = done_event
                                    .signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                            }
                            if let Some(rx) = alarm1_fire_rx.take() {
                                alarm1_task = Some(fuchsia_async::Task::local(async move {
                                    let _ = rx.await;
                                    let (lease_client, _lease_server) = zx::EventPair::create();
                                    let _ = responder.send(Ok(lease_client));
                                }));
                            }
                        } else {
                            // Fail the second SetAndWait during setup before NotifySetupDone.
                            let _ = responder.send(Err(ftalarms::WakeAlarmsError::Internal));
                        }
                    }
                    ftalarms::WakeAlarmsRequest::Cancel { .. } => {
                        panic!("failing setup must not cancel active reconnect alarm");
                    }
                    _ => {}
                }
            }
            if let Some(task) = alarm1_task {
                task.await;
            }
        });

        let (disconnect_seen_tx, disconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut disconnect_seen_tx = Some(disconnect_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                let _ = responder.send(Ok(()));
                if !connected {
                    if let Some(tx) = disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    break;
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let mut first_disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect_seen_rx.await?;

        // A failing DisconnectCable during setup must return an error without cancelling the
        // existing active wait.
        assert_eq!(
            config_proxy.disconnect_cable(duration_nanos, true).await?,
            Err(zx::Status::INTERNAL.into_raw())
        );
        assert!((&mut first_disconnect_fut).now_or_never().is_none());
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 1u64,
                cable_op_error_count: 1u64,
                pending_reconnect_alarms_count: 1u64,
                wake_alarm_cancelled_count: 0u64,
                wake_alarm_error_count: 1u64,
            }
        });

        let _ = alarm1_fire_tx.send(());
        assert_eq!(first_disconnect_fut.await?, Ok(()));
        assert_eq!(usb_power_debug_events_task.await, vec![(false, false), (true, true)]);
        drop(config_proxy);
        server_task.await;
        alarms_task.await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_connect_cable_failure_preserves_pending_wait()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));
        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let server_task =
            fuchsia_async::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm_fire_tx, alarm_fire_rx) = futures::channel::oneshot::channel::<()>();
        let alarms_task = fuchsia_async::Task::local(async move {
            let mut alarm_fire_rx = Some(alarm_fire_rx);
            let mut alarm_task = None;
            while let Some(Ok(req)) = alarms_stream.next().await {
                match req {
                    ftalarms::WakeAlarmsRequest::SetAndWait {
                        mode, alarm_id, responder, ..
                    } => {
                        assert_eq!(alarm_id, "usb-policy-reconnect");
                        if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                            let _ =
                                done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                        }
                        if let Some(rx) = alarm_fire_rx.take() {
                            alarm_task = Some(fuchsia_async::Task::local(async move {
                                let _ = rx.await;
                                let (lease_client, _lease_server) = zx::EventPair::create();
                                let _ = responder.send(Ok(lease_client));
                            }));
                        }
                    }
                    ftalarms::WakeAlarmsRequest::Cancel { .. } => {
                        panic!("failing ConnectCable must not cancel active reconnect alarm");
                    }
                    _ => {}
                }
            }
            if let Some(task) = alarm_task {
                task.await;
            }
        });

        let (disconnect_seen_tx, disconnect_seen_rx) = futures::channel::oneshot::channel::<()>();
        let usb_power_debug_events_task = fuchsia_async::Task::local(async move {
            let mut events = Vec::new();
            let mut disconnect_seen_tx = Some(disconnect_seen_tx);
            let mut reconnect_attempts = 0usize;
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                wake_lease,
                responder,
            })) = usb_power_debug_stream.next().await
            {
                events.push((connected, wake_lease.is_some()));
                if !connected {
                    let _ = responder.send(Ok(()));
                    if let Some(tx) = disconnect_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    reconnect_attempts += 1;
                    if reconnect_attempts == 1 {
                        // Fail the manual ConnectCable attempt.
                        let _ = responder
                            .send(Err(fidl_fuchsia_hardware_power_source::Error::Internal));
                    } else {
                        let _ = responder.send(Ok(()));
                        break;
                    }
                }
            }
            events
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let mut disconnect_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect_seen_rx.await?;

        // A failing ConnectCable must return an error without cancelling the pending wait or alarm.
        assert_eq!(config_proxy.connect_cable().await?, Err(zx::Status::INTERNAL.into_raw()));
        assert!((&mut disconnect_fut).now_or_never().is_none());
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 1u64,
                connect_cable_count: 0u64,
                cable_op_error_count: 1u64,
                pending_reconnect_alarms_count: 1u64,
                wake_alarm_cancelled_count: 0u64,
            }
        });

        let _ = alarm_fire_tx.send(());
        assert_eq!(disconnect_fut.await?, Ok(()));
        assert_eq!(
            usb_power_debug_events_task.await,
            vec![(false, false), (true, false), (true, true)]
        );
        drop(config_proxy);
        server_task.await;
        alarms_task.await;
        Ok(())
    }

    #[test]
    fn test_collate_function_health_all_configured() {
        let configs = vec![vec![
            peripheral::FunctionDescriptor {
                interface_class: 255,
                interface_subclass: 0x42,
                interface_protocol: 0x01,
            },
            peripheral::FunctionDescriptor {
                interface_class: 2,
                interface_subclass: 0,
                interface_protocol: 0,
            },
            peripheral::FunctionDescriptor {
                interface_class: 255,
                interface_subclass: 0x43,
                interface_protocol: 0x00,
            },
        ]];

        let (adb, cdc, vsock) = collate_function_health(&configs, true, true);
        assert_eq!(adb.status, Some(usb_policy::FunctionStatus::Connected));
        assert_eq!(adb.details, Some("Active and connected".to_string()));
        assert_eq!(adb.online, None);
        assert_eq!(adb.driver_state, None);
        assert_eq!(cdc.status, Some(usb_policy::FunctionStatus::Connected));
        assert_eq!(cdc.details, Some("Active and connected".to_string()));
        assert_eq!(cdc.online, None);
        assert_eq!(vsock.status, Some(usb_policy::FunctionStatus::Connected));
        assert_eq!(vsock.details, Some("Active and connected".to_string()));
        assert_eq!(vsock.online, None);
        assert_eq!(vsock.driver_state, None);
        assert_eq!(vsock.active_channels, None);
    }

    #[test]
    fn test_collate_function_health_fastboot_not_vsock() {
        // Fastboot is 255 / 0x42 / 0x03
        let configs = vec![vec![peripheral::FunctionDescriptor {
            interface_class: 255,
            interface_subclass: 0x42,
            interface_protocol: 0x03,
        }]];

        let (adb, cdc, vsock) = collate_function_health(&configs, true, true);
        assert_eq!(adb.status, Some(usb_policy::FunctionStatus::Disabled));
        assert_eq!(cdc.status, Some(usb_policy::FunctionStatus::Disabled));
        assert_eq!(vsock.status, Some(usb_policy::FunctionStatus::Disabled));
    }

    #[test]
    fn test_collate_function_health_disconnected_and_enumerating() {
        let configs = vec![vec![peripheral::FunctionDescriptor {
            interface_class: 255,
            interface_subclass: 0x42,
            interface_protocol: 0x01,
        }]];

        // Cable disconnected
        let (adb_disconn, _, _) = collate_function_health(&configs, false, false);
        assert_eq!(adb_disconn.status, Some(usb_policy::FunctionStatus::Disconnected));
        assert_eq!(adb_disconn.details, Some("Cable disconnected".to_string()));

        // Cable connected, but enumerating (not yet configured)
        let (adb_enum, _, _) = collate_function_health(&configs, true, false);
        assert_eq!(adb_enum.status, Some(usb_policy::FunctionStatus::Disconnected));
        assert_eq!(
            adb_enum.details,
            Some("Enumerating / Waiting for host configuration".to_string())
        );
    }

    #[fuchsia::test]
    async fn test_provider_server_reconnects_across_controller_lifecycle()
    -> Result<(), anyhow::Error> {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let (provider_proxy, stream) =
            create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();

        // Start provider server
        fasync::Task::local(run_provider_server(stream, shared_state.clone())).detach();

        // 1. Initial controller attaches in Configured state.
        let (controller_proxy_1, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state_1 = Arc::new(controller::ControllerState::new(
            controller_proxy_1,
            DeviceState::Configured,
            10,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state_1.clone());

        let update_1 = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(update_1.state, Some(DeviceState::Configured));
        assert_eq!(update_1.address, Some(10));

        // 2. Controller is stopped / removed (e.g. host mode transition).
        shared_state.clear_controller();
        drop(controller_state_1);

        // Client gets notified of disconnection (NotAttached).
        let update_2 = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(update_2.state, Some(DeviceState::NotAttached));
        assert_eq!(update_2.address, Some(0));

        // 3. New controller is bound (e.g. switching back to peripheral mode).
        let (controller_proxy_2, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state_2 = Arc::new(controller::ControllerState::new(
            controller_proxy_2,
            DeviceState::Attached,
            33,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state_2);

        // Client hanging-get immediately receives the new controller's state.
        let update_3 = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(update_3.state, Some(DeviceState::Attached));
        assert_eq!(update_3.address, Some(33));

        Ok(())
    }

    #[fuchsia::test]
    async fn test_provider_server_reconnects_when_replacement_starts_not_attached()
    -> Result<(), anyhow::Error> {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let (provider_proxy, stream) =
            create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();

        // Start provider server
        fasync::Task::local(run_provider_server(stream, shared_state.clone())).detach();

        // 1. Initial controller attaches in Configured state.
        let (controller_proxy_1, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state_1 = Arc::new(controller::ControllerState::new(
            controller_proxy_1,
            DeviceState::Configured,
            10,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state_1.clone());

        let update_1 = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(update_1.state, Some(DeviceState::Configured));
        assert_eq!(update_1.address, Some(10));

        // 2. Controller 1 drops; client receives NotAttached.
        shared_state.clear_controller();
        drop(controller_state_1);

        let update_2 = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(update_2.state, Some(DeviceState::NotAttached));
        assert_eq!(update_2.address, Some(0));

        // 3. Replacement controller 2 starts as NotAttached and drops immediately without updates.
        let (controller_proxy_2, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state_2 = Arc::new(controller::ControllerState::new(
            controller_proxy_2,
            DeviceState::NotAttached,
            0,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state_2);
        shared_state.clear_controller();

        // 4. Replacement controller 3 attaches with Attached state and address 42.
        let (controller_proxy_3, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state_3 = Arc::new(controller::ControllerState::new(
            controller_proxy_3,
            DeviceState::Attached,
            42,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state_3);

        let update_3 = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(update_3.state, Some(DeviceState::Attached));
        assert_eq!(update_3.address, Some(42));

        Ok(())
    }

    async fn spawn_configured_controller(
        shared_state: &Arc<UsbPolicySharedState>,
        address: u8,
    ) -> Result<(fpolicy::ControllerRequestStream, fasync::Task<Result<(), Error>>), anyhow::Error>
    {
        let (proxy, mut stream) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let monitor_shared = shared_state.clone();
        let monitor_task = fasync::Task::spawn(async move {
            monitor_controller_instance(proxy, &monitor_shared).await
        });

        match stream.next().await {
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                responder.send(Ok(&fpolicy::DeviceStateUpdate {
                    state: Some(DeviceState::Configured),
                    address: Some(address),
                    ..Default::default()
                }))?;
            }
            other => {
                return Err(format_err!(
                    "Unexpected controller request for address {address}: {other:?}"
                ));
            }
        }
        Ok((stream, monitor_task))
    }

    async fn wait_for_configured_state(
        provider_proxy: &usb_policy::PolicyProviderProxy,
    ) -> Result<fpolicy::DeviceStateUpdate, anyhow::Error> {
        loop {
            let update = provider_proxy
                .watch_device_state()
                .await?
                .map_err(|e| format_err!("watch failed: {e:?}"))?;
            if update.state == Some(DeviceState::Configured) {
                return Ok(update);
            }
        }
    }

    #[fuchsia::test]
    async fn test_provider_server_drops_initial_controller_and_updates_inspect_across_lifecycle()
    -> Result<(), anyhow::Error> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        controller::assert_initial_policy_state(&inspector).await;
        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            policy_inspect,
        ));
        let (provider_proxy, provider_stream) =
            create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();

        let scope = fasync::Scope::new();
        scope.spawn(run_provider_server(provider_stream, shared_state.clone()));

        // 1. First controller binds and transitions to Configured(7).
        let (mut stream_1, monitor_task_1) = spawn_configured_controller(&shared_state, 7).await?;

        // Wait until the provider client receives Configured(7), confirming run_provider_server
        // has subscribed to controller 1.
        let update = wait_for_configured_state(&provider_proxy).await?;
        assert_eq!(update.address, Some(7));

        let weak_controller_1 = {
            let active = shared_state
                .get_controller()
                .ok_or_else(|| format_err!("Expected controller 1 to be active"))?;
            Arc::downgrade(&active)
        };

        // 2. Wait for the follow-up WatchDeviceState so Configured(7) is committed to Inspect,
        // then close controller 1 (e.g. role switch to Host mode).
        assert!(matches!(
            stream_1.next().await,
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { .. }))
        ));
        drop(stream_1);
        monitor_task_1.await?;

        // Client receives NotAttached, controller 1 has no remaining strong references pinned by
        // the long-lived PolicyProvider server task, and Inspect immediately reflects NotAttached.
        let disconnect_update = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(disconnect_update.state, Some(DeviceState::NotAttached));
        assert_eq!(disconnect_update.address, Some(0));
        assert!(
            weak_controller_1.upgrade().is_none(),
            "run_provider_server leaked strong reference to initial ControllerState"
        );
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: contains {
                    not_attached: 1u64,
                    configured: 1u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "1": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 7u64,
                    },
                    "2": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                }
            }
        });

        // 3. Replacement controller 2 binds (return to Peripheral mode) and reaches Configured(8).
        let (mut stream_2, monitor_task_2) = spawn_configured_controller(&shared_state, 8).await?;

        let reconnect_update = provider_proxy
            .watch_device_state()
            .await?
            .map_err(|e| format_err!("watch failed: {:?}", e))?;
        assert_eq!(reconnect_update.state, Some(DeviceState::Configured));
        assert_eq!(reconnect_update.address, Some(8));

        // Ensure monitor_task_2 has recorded Configured(8) before dropping the responder & stream
        // to close the channel and let monitor_task_2 exit cleanly.
        assert!(matches!(
            stream_2.next().await,
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { .. }))
        ));
        drop(stream_2);
        monitor_task_2.await?;

        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: contains {
                    not_attached: 2u64,
                    configured: 2u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "1": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 7u64,
                    },
                    "2": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "3": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 8u64,
                    },
                    "4": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                }
            }
        });

        drop(provider_proxy);
        scope.join().await;
        Ok(())
    }

    #[fuchsia::test]
    async fn test_monitor_controller_instance_clears_state_when_cancelled()
    -> Result<(), anyhow::Error> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            policy_inspect,
        ));

        let (mut stream, monitor_task) = spawn_configured_controller(&shared_state, 9).await?;
        // Wait for the follow-up WatchDeviceState so Configured(9) is deterministically applied
        // before cancelling monitor_task.
        let _pending_req = match stream.next().await {
            Some(Ok(req @ fpolicy::ControllerRequest::WatchDeviceState { .. })) => req,
            other => return Err(format_err!("Unexpected follow-up controller request: {other:?}")),
        };
        let active = shared_state
            .get_controller()
            .ok_or_else(|| format_err!("Expected controller to be active"))?;
        let (_state, mut sub_rx) =
            active.try_subscribe().ok_or_else(|| format_err!("Expected open controller"))?;
        let weak_controller = Arc::downgrade(&active);

        // Cancel the monitoring task mid-await; the drop guard must clear and close the controller
        // even while another strong reference (`active`) is temporarily held.
        assert!(monitor_task.abort().await.is_none());
        assert!(shared_state.get_controller().is_none());
        assert_eq!(sub_rx.next().now_or_never(), Some(None));
        assert!(active.try_subscribe().is_none());
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: contains {
                    not_attached: 1u64,
                    configured: 1u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "1": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 9u64,
                    },
                    "2": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                }
            }
        });

        drop(active);
        assert!(weak_controller.upgrade().is_none());
        drop(stream);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_shared_state_controller_replacement_and_stale_recovery()
    -> Result<(), anyhow::Error> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            policy_inspect.clone(),
        ));

        let (proxy_1, _stream_1) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_1 = Arc::new(controller::ControllerState::with_inspect(
            proxy_1,
            DeviceState::Configured,
            7,
            policy_inspect.clone(),
        ));
        shared_state.set_controller(controller_1.clone());
        // Re-installing the exact same controller Arc must not close it.
        shared_state.set_controller(controller_1.clone());
        let (_s1, mut rx_1) =
            controller_1.try_subscribe().ok_or_else(|| format_err!("Expected c1 open"))?;

        // Replacing an open attached controller must close the old controller before recording the
        // new controller's initial state so Inspect reflects
        // Configured(7) -> NotAttached -> Configured(8).
        let (proxy_2, _stream_2) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_2 = Arc::new(controller::ControllerState::with_inspect(
            proxy_2,
            DeviceState::Configured,
            8,
            policy_inspect.clone(),
        ));
        shared_state.set_controller(controller_2.clone());
        assert_eq!(rx_1.next().now_or_never(), Some(None));
        assert!(controller_1.try_subscribe().is_none());

        // Clearing with a stale controller pointer must leave the newer replacement intact.
        shared_state.clear_controller_if_current(&controller_1);
        let current = shared_state
            .get_controller()
            .ok_or_else(|| format_err!("Expected controller_2 to remain installed"))?;
        assert!(Arc::ptr_eq(&current, &controller_2));
        assert!(controller_2.try_subscribe().is_some());

        // If the installed controller is closed before clear runs, subscribe_to_controller must
        // drop the stale reference, prune canceled waiters, and wait for a fresh open controller.
        controller_2.close();
        {
            let canceled_sub_fut = shared_state.subscribe_to_controller();
            futures::pin_mut!(canceled_sub_fut);
            assert!(canceled_sub_fut.as_mut().now_or_never().is_none());
            assert_eq!(shared_state.waiter_count(), 1);
        }
        let sub_fut = shared_state.subscribe_to_controller();
        futures::pin_mut!(sub_fut);
        assert!(sub_fut.as_mut().now_or_never().is_none());
        assert_eq!(shared_state.waiter_count(), 1);
        let sub_fut_2 = shared_state.subscribe_to_controller();
        futures::pin_mut!(sub_fut_2);
        assert!(sub_fut_2.as_mut().now_or_never().is_none());
        assert_eq!(shared_state.waiter_count(), 2);
        assert!(shared_state.get_controller().is_none());

        let (proxy_3, _stream_3) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_3 = Arc::new(controller::ControllerState::with_inspect(
            proxy_3,
            DeviceState::Configured,
            9,
            policy_inspect,
        ));
        shared_state.set_controller(controller_3);
        let (initial_state, _rx_3) = sub_fut.await;
        assert_eq!(initial_state.device_state, DeviceState::Configured);
        assert_eq!(initial_state.address, 9);
        let (initial_state_2, _rx_3b) = sub_fut_2.await;
        assert_eq!(initial_state_2.device_state, DeviceState::Configured);
        assert_eq!(initial_state_2.address, 9);

        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "Configured",
                state_transition_counts: contains {
                    not_attached: 2u64,
                    configured: 3u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 7u64,
                    },
                    "1": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "2": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 8u64,
                    },
                    "3": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "4": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 9u64,
                    },
                }
            }
        });
        Ok(())
    }

    struct DiscoveryTestRig {
        inspector: fuchsia_inspect::Inspector,
        shared_state: Arc<UsbPolicySharedState>,
        provider_proxy: usb_policy::PolicyProviderProxy,
        scope: fasync::Scope,
        conn_rx: fmpsc::UnboundedReceiver<(u8, fpolicy::ControllerRequestStream)>,
        add_tx: fmpsc::UnboundedSender<(&'static str, u8)>,
        fs_task: fasync::Task<()>,
        discovery_task: fasync::Task<DiscoveryOutcome>,
    }

    impl DiscoveryTestRig {
        fn new(initial_instances: &[(&'static str, u8)]) -> Result<Self, anyhow::Error> {
            let inspector = fuchsia_inspect::Inspector::default();
            let policy_inspect = controller::PolicyInspect::new(inspector.root());
            let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
                DEFAULT_SERIAL_NUMBER.to_string(),
                policy_inspect,
            ));
            let (provider_proxy, provider_stream) =
                create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();

            let scope = fasync::Scope::new();
            scope.spawn(run_provider_server(provider_stream, shared_state.clone()));

            let mut fs = ServiceFs::new_local();
            let (dir_proxy, dir_server) = fidl::endpoints::create_proxy();
            let (conn_tx, conn_rx) = fmpsc::unbounded::<(u8, fpolicy::ControllerRequestStream)>();
            {
                let mut svc = fs.dir("svc");
                for &(name, id) in initial_instances {
                    let tx = conn_tx.clone();
                    svc.add_fidl_service_instance(name, move |req: fpolicy::ServiceRequest| {
                        match req {
                            fpolicy::ServiceRequest::Controller(stream) => {
                                let _ = tx.unbounded_send((id, stream));
                            }
                        }
                    });
                }
            }
            fs.serve_connection(dir_server)?;
            let (add_tx, mut add_rx) = fmpsc::unbounded::<(&'static str, u8)>();
            let fs_task = fasync::Task::local(async move {
                let mut fs = fs.fuse();
                loop {
                    futures::select! {
                        _ = fs.next() => {}
                        msg = add_rx.next() => match msg {
                            Some((name, id)) => {
                                let tx = conn_tx.clone();
                                fs.get_mut().dir("svc").add_fidl_service_instance(
                                    name,
                                    move |req: fpolicy::ServiceRequest| match req {
                                        fpolicy::ServiceRequest::Controller(stream) => {
                                            let _ = tx.unbounded_send((id, stream));
                                        }
                                    },
                                );
                            }
                            None => break,
                        }
                    }
                }
            });

            let service = Service::open_from_dir_prefix(&dir_proxy, "svc", fpolicy::ServiceMarker)?;
            let discovery_shared = shared_state.clone();
            let discovery_task = fasync::Task::spawn(async move {
                monitor_service_instances(service, &discovery_shared).await
            });

            Ok(Self {
                inspector,
                shared_state,
                provider_proxy,
                scope,
                conn_rx,
                add_tx,
                fs_task,
                discovery_task,
            })
        }
    }

    #[fuchsia::test]
    fn test_monitor_service_instances_advances_without_reconnecting_stale_entry()
    -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new();
        let mut rig = DiscoveryTestRig::new(&[("inst_1", 1), ("inst_2", 2)])?;
        exec.run_singlethreaded(controller::assert_initial_policy_state(&rig.inspector));

        let mut seen_instances = Vec::new();
        for expected_address in [7u8, 8u8] {
            let (instance_id, mut stream) = exec.run_singlethreaded(async {
                rig.conn_rx
                    .next()
                    .await
                    .ok_or_else(|| format_err!("ServiceFs did not receive expected connection"))
            })?;
            seen_instances.push(instance_id);

            // Mirror real Dwc3 behavior: initial WatchDeviceState reports NotAttached(0) before
            // the device transitions to Configured(expected_address).
            exec.run_singlethreaded(async {
                for (state, addr) in
                    [(DeviceState::NotAttached, 0u8), (DeviceState::Configured, expected_address)]
                {
                    match stream.next().await {
                        Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                            responder.send(Ok(&fpolicy::DeviceStateUpdate {
                                state: Some(state),
                                address: Some(addr),
                                ..Default::default()
                            }))?;
                        }
                        other => {
                            return Err(format_err!("Unexpected controller request: {other:?}"));
                        }
                    }
                }

                let update = wait_for_configured_state(&rig.provider_proxy).await?;
                assert_eq!(update.address, Some(expected_address));

                // Confirm Configured was committed to Inspect, then close this instance's stream
                // while leaving its directory entry present in ServiceFs. A single watch() stream
                // must not reconnect to the closed instance.
                assert!(matches!(
                    stream.next().await,
                    Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { .. }))
                ));
                drop(stream);

                let disconnect = rig
                    .provider_proxy
                    .watch_device_state()
                    .await?
                    .map_err(|e| format_err!("watch failed: {:?}", e))?;
                assert_eq!(disconnect.state, Some(DeviceState::NotAttached));
                assert_eq!(disconnect.address, Some(0));
                Ok::<(), anyhow::Error>(())
            })?;
        }

        // Drive all executor tasks (discovery_task, fs_task, VFS directory tasks) until stalled to
        // establish a deterministic barrier before asserting no spurious reconnect occurred.
        assert!(exec.run_until_stalled(&mut futures::future::pending::<()>()).is_pending());

        // Both distinct instances were visited exactly once despite remaining in the directory,
        // and discovery_task stays cleanly parked waiting for future instances.
        seen_instances.sort_unstable();
        assert_eq!(seen_instances, vec![1, 2]);
        assert!(rig.shared_state.get_controller().is_none());
        assert!(rig.conn_rx.next().now_or_never().is_none());

        exec.run_singlethreaded(async {
            assert!(rig.discovery_task.abort().await.is_none());
            drop(rig.add_tx);
            assert!(rig.fs_task.abort().await.is_none());

            assert_data_tree!(rig.inspector, root: {
                policy_state: contains {
                    current_usb_state: "NotAttached",
                    state_transition_counts: contains {
                        not_attached: 2u64,
                        configured: 2u64,
                    },
                    usb_state_history: {
                        "0": {
                            "@time": AnyProperty,
                            state: "NotAttached",
                            address: 0u64,
                        },
                        "1": {
                            "@time": AnyProperty,
                            state: "Configured",
                            address: 7u64,
                        },
                        "2": {
                            "@time": AnyProperty,
                            state: "NotAttached",
                            address: 0u64,
                        },
                        "3": {
                            "@time": AnyProperty,
                            state: "Configured",
                            address: 8u64,
                        },
                        "4": {
                            "@time": AnyProperty,
                            state: "NotAttached",
                            address: 0u64,
                        },
                    }
                }
            });

            drop(rig.provider_proxy);
            rig.scope.join().await;
        });
        Ok(())
    }

    fn run_stalled_ready<T>(
        exec: &mut fasync::TestExecutor,
        fut: impl std::future::Future<Output = T>,
    ) -> Result<T, anyhow::Error> {
        let mut fut = std::pin::pin!(fut);
        match exec.run_until_stalled(&mut fut) {
            Poll::Ready(val) => Ok(val),
            Poll::Pending => {
                Err(format_err!("Expected future to complete before executor stalled"))
            }
        }
    }

    // Intentionally exercises `error!` retry logging in `monitor_device_state()`, which would fail
    // `max_severity_logs = "WARN"` if logging were initialized.
    #[fuchsia::test(logging = false)]
    fn test_monitor_service_instances_supersedes_wedged_controller_on_new_instance()
    -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let mut rig = DiscoveryTestRig::new(&[("inst_1a", 1), ("inst_1b", 2)])?;

        let (_id_1, mut stream_1) = run_stalled_ready(&mut exec, async {
            rig.conn_rx
                .next()
                .await
                .ok_or_else(|| format_err!("Expected first EXISTING connection"))
        })??;
        let (_id_pending, stream_pending) = run_stalled_ready(&mut exec, async {
            rig.conn_rx
                .next()
                .await
                .ok_or_else(|| format_err!("Expected second EXISTING connection"))
        })??;

        // Return a non-is_closed() error so the active controller enters its 1s backoff retry
        // sleep while staying open (wedged), and keep fake time frozen so it stays in the timer.
        run_stalled_ready(&mut exec, async {
            match stream_1.next().await {
                Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                    responder.send(Err(zx::Status::INTERNAL.into_raw()))?;
                }
                other => {
                    return Err(format_err!("Unexpected request on wedged instance: {other:?}"));
                }
            }
            Ok::<(), anyhow::Error>(())
        })??;

        // Ensure WatchEvent::IDLE is observed before inst_2 is added.
        assert!(exec.run_until_stalled(&mut futures::future::pending::<()>()).is_pending());

        // Publish inst_2 while wedged inst_1 is still open and the other EXISTING instance is queued
        // in pending_existing; discovery must supersede inst_1 and clear pending_existing.
        rig.add_tx.unbounded_send(("inst_2", 3))?;
        let (id_2, mut stream_2) = run_stalled_ready(&mut exec, async {
            rig.conn_rx.next().await.ok_or_else(|| format_err!("Expected connection to inst_2"))
        })??;
        assert_eq!(id_2, 3);

        run_stalled_ready(&mut exec, async {
            assert!(stream_1.next().await.is_none());
            match stream_2.next().await {
                Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                    responder.send(Ok(&fpolicy::DeviceStateUpdate {
                        state: Some(DeviceState::Configured),
                        address: Some(9),
                        ..Default::default()
                    }))?;
                }
                other => return Err(format_err!("Unexpected request on inst_2: {other:?}")),
            }
            let update = wait_for_configured_state(&rig.provider_proxy).await?;
            assert_eq!(update.address, Some(9));

            // Dropping inst_2 must report NotAttached(0) and NOT fall back to the cleared
            // pre-IDLE controller.
            drop(stream_2);
            let disconnect = rig
                .provider_proxy
                .watch_device_state()
                .await?
                .map_err(|e| format_err!("watch failed: {e:?}"))?;
            assert_eq!(disconnect.state, Some(DeviceState::NotAttached));
            assert_eq!(disconnect.address, Some(0));
            Ok::<(), anyhow::Error>(())
        })??;

        let mut follow_up_watch = rig.provider_proxy.watch_device_state();
        assert!(exec.run_until_stalled(&mut follow_up_watch).is_pending());
        assert!(rig.shared_state.get_controller().is_none());
        assert_eq!(rig.shared_state.install_count(), 2);

        run_stalled_ready(&mut exec, async {
            assert!(rig.discovery_task.abort().await.is_none());
            drop(rig.add_tx);
            assert!(rig.fs_task.abort().await.is_none());
            drop(follow_up_watch);
            drop(rig.provider_proxy);
            drop(stream_pending);
            rig.scope.cancel().await;
            assert_data_tree!(rig.inspector, root: {
                policy_state: contains {
                    current_usb_state: "NotAttached",
                    state_transition_counts: contains {
                        not_attached: 1u64,
                        configured: 1u64,
                    },
                    usb_state_history: {
                        "0": {
                            "@time": AnyProperty,
                            state: "NotAttached",
                            address: 0u64,
                        },
                        "1": {
                            "@time": AnyProperty,
                            state: "Configured",
                            address: 9u64,
                        },
                        "2": {
                            "@time": AnyProperty,
                            state: "NotAttached",
                            address: 0u64,
                        },
                    }
                }
            });
            Ok::<(), anyhow::Error>(())
        })?
    }

    #[fuchsia::test]
    fn test_monitor_service_instances_prunes_dying_existing_entry_while_active_runs()
    -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new();
        let mut rig = DiscoveryTestRig::new(&[("inst_1", 1), ("inst_2", 2)])?;

        // Both EXISTING instances are opened immediately from the directory watcher so neither sits
        // buffered behind the active controller.
        let (_id_1, mut stream_1) = exec.run_singlethreaded(async {
            rig.conn_rx
                .next()
                .await
                .ok_or_else(|| format_err!("Expected connection to first EXISTING instance"))
        })?;
        let (_id_2, stream_2) = exec.run_singlethreaded(async {
            rig.conn_rx
                .next()
                .await
                .ok_or_else(|| format_err!("Expected connection to second EXISTING instance"))
        })?;

        // Drive the active instance to Configured(7), then drop the queued second EXISTING stream
        // before the active instance closes.
        exec.run_singlethreaded(async {
            match stream_1.next().await {
                Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                    responder.send(Ok(&fpolicy::DeviceStateUpdate {
                        state: Some(DeviceState::Configured),
                        address: Some(7),
                        ..Default::default()
                    }))?;
                }
                other => {
                    return Err(format_err!("Unexpected request on active instance: {other:?}"));
                }
            }
            let update = wait_for_configured_state(&rig.provider_proxy).await?;
            assert_eq!(update.address, Some(7));
            Ok::<(), anyhow::Error>(())
        })?;

        drop(stream_2);
        assert!(exec.run_until_stalled(&mut futures::future::pending::<()>()).is_pending());

        // Close the active instance: PolicyProvider sees NotAttached(0) once, and a follow-up
        // watch remains parked with no controller installed because the closed second EXISTING
        // instance was pruned before it could ever be passed to set_controller().
        drop(stream_1);
        exec.run_singlethreaded(async {
            let disconnect = rig
                .provider_proxy
                .watch_device_state()
                .await?
                .map_err(|e| format_err!("watch failed: {e:?}"))?;
            assert_eq!(disconnect.state, Some(DeviceState::NotAttached));
            assert_eq!(disconnect.address, Some(0));
            Ok::<(), anyhow::Error>(())
        })?;

        let mut follow_up_watch = rig.provider_proxy.watch_device_state();
        assert!(exec.run_until_stalled(&mut follow_up_watch).is_pending());
        assert!(rig.shared_state.get_controller().is_none());
        assert_eq!(rig.shared_state.install_count(), 1);

        exec.run_singlethreaded(async {
            assert!(rig.discovery_task.abort().await.is_none());
            drop(rig.add_tx);
            assert!(rig.fs_task.abort().await.is_none());
            drop(follow_up_watch);
            drop(rig.provider_proxy);
            rig.scope.cancel().await;
        });
        Ok(())
    }

    struct FailingControllerOpener;

    impl fidl::endpoints::MemberOpener for FailingControllerOpener {
        fn open_member(&self, _member: &str, _server_end: zx::Channel) -> Result<(), fidl::Error> {
            Err(fidl::Error::Invalid)
        }

        fn instance_name(&self) -> &str {
            "failing"
        }
    }

    struct ChannelControllerOpener {
        tx: fmpsc::UnboundedSender<fpolicy::ControllerRequestStream>,
    }

    impl fidl::endpoints::MemberOpener for ChannelControllerOpener {
        fn open_member(&self, _member: &str, server_end: zx::Channel) -> Result<(), fidl::Error> {
            let server_end =
                fidl::endpoints::ServerEnd::<fpolicy::ControllerMarker>::new(server_end);
            let _ = self.tx.unbounded_send(server_end.into_stream());
            Ok(())
        }

        fn instance_name(&self) -> &str {
            "channel"
        }
    }

    #[fuchsia::test]
    fn test_monitor_service_instances_keeps_active_controller_when_watcher_ends_or_errors()
    -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let (provider_proxy, provider_stream) =
            create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();

        let scope = fasync::Scope::new();
        scope.spawn(run_provider_server(provider_stream, shared_state.clone()));

        let (conn_tx, mut conn_rx) = fmpsc::unbounded::<fpolicy::ControllerRequestStream>();
        let (instance_tx, instance_rx) = fmpsc::unbounded::<Result<fpolicy::ServiceProxy, Error>>();
        let (_idle_tx, idle_rx) = futures::channel::oneshot::channel();

        let discovery_shared = shared_state.clone();
        let mut discovery_task = fasync::Task::spawn(async move {
            monitor_instance_stream(instance_rx, idle_rx, &discovery_shared).await
        });

        // A valid instance becomes active and delivers Configured(7).
        instance_tx.unbounded_send(Ok(fpolicy::ServiceProxy::from_member_opener(Box::new(
            ChannelControllerOpener { tx: conn_tx },
        ))))?;

        let mut stream_1 = exec.run_singlethreaded(async {
            conn_rx.next().await.ok_or_else(|| format_err!("Expected connection for stream_1"))
        })?;

        exec.run_singlethreaded(async {
            match stream_1.next().await {
                Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                    responder.send(Ok(&fpolicy::DeviceStateUpdate {
                        state: Some(DeviceState::Configured),
                        address: Some(7),
                        ..Default::default()
                    }))?;
                }
                other => return Err(format_err!("Unexpected request on stream_1: {other:?}")),
            }
            let update = wait_for_configured_state(&provider_proxy).await?;
            assert_eq!(update.address, Some(7));
            Ok::<(), anyhow::Error>(())
        })?;

        // A single failing connect_to_controller() must warn and keep both the watcher and active
        // controller alive.
        instance_tx.unbounded_send(Ok(fpolicy::ServiceProxy::from_member_opener(Box::new(
            FailingControllerOpener,
        ))))?;
        assert!(exec.run_until_stalled(&mut futures::future::pending::<()>()).is_pending());
        assert!(shared_state.get_controller().is_some());

        // Watcher stream termination (None) while active controller runs must keep the active
        // controller delivering subsequent updates.
        drop(instance_tx);
        assert!(exec.run_until_stalled(&mut futures::future::pending::<()>()).is_pending());
        assert!(shared_state.get_controller().is_some());

        exec.run_singlethreaded(async {
            match stream_1.next().await {
                Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                    responder.send(Ok(&fpolicy::DeviceStateUpdate {
                        state: Some(DeviceState::Configured),
                        address: Some(11),
                        ..Default::default()
                    }))?;
                }
                other => {
                    return Err(format_err!("Unexpected follow-up request on stream_1: {other:?}"));
                }
            }
            let update = provider_proxy
                .watch_device_state()
                .await?
                .map_err(|e| format_err!("watch failed: {e:?}"))?;
            assert_eq!(update.state, Some(DeviceState::Configured));
            assert_eq!(update.address, Some(11));

            // Once the active controller itself closes, discovery exits cleanly.
            drop(stream_1);
            let disconnect = provider_proxy
                .watch_device_state()
                .await?
                .map_err(|e| format_err!("watch failed: {e:?}"))?;
            assert_eq!(disconnect.state, Some(DeviceState::NotAttached));
            assert_eq!(disconnect.address, Some(0));
            let outcome = discovery_task.await;
            assert!(outcome.deferred);
            outcome.result?;
            drop(provider_proxy);
            scope.cancel().await;
            Ok::<(), anyhow::Error>(())
        })?;

        // Also verify watcher stream Err(_) keeps an active controller alive and returns a
        // deferred Err once the active controller later exits.
        let shared_err = Arc::new(UsbPolicySharedState::new());
        let (err_tx, err_rx) = fmpsc::unbounded::<Result<fpolicy::ServiceProxy, Error>>();
        let (_err_idle_tx, err_idle_rx) = futures::channel::oneshot::channel();
        let (conn_err_tx, mut conn_err_rx) = fmpsc::unbounded::<fpolicy::ControllerRequestStream>();
        discovery_task = fasync::Task::spawn(async move {
            monitor_instance_stream(err_rx, err_idle_rx, &shared_err).await
        });

        err_tx.unbounded_send(Ok(fpolicy::ServiceProxy::from_member_opener(Box::new(
            ChannelControllerOpener { tx: conn_err_tx },
        ))))?;
        let stream_err = exec.run_singlethreaded(async {
            conn_err_rx.next().await.ok_or_else(|| format_err!("Expected stream_err connection"))
        })?;
        assert!(exec.run_until_stalled(&mut futures::future::pending::<()>()).is_pending());

        err_tx.unbounded_send(Err(format_err!("simulated watcher failure")))?;
        drop(err_tx);
        assert!(exec.run_until_stalled(&mut futures::future::pending::<()>()).is_pending());
        assert!(exec.run_until_stalled(&mut discovery_task).is_pending());

        drop(stream_err);
        let outcome = exec.run_singlethreaded(discovery_task);
        assert!(outcome.deferred);
        assert!(outcome.result.is_err());

        // Verify immediate watcher end and error with no active controller set deferred = false.
        let (imm_end_tx, imm_end_rx) = fmpsc::unbounded::<Result<fpolicy::ServiceProxy, Error>>();
        let (_imm_end_idle_tx, imm_end_idle_rx) = futures::channel::oneshot::channel();
        let imm_end_shared = Arc::new(UsbPolicySharedState::new());
        drop(imm_end_tx);
        let imm_end_outcome = exec.run_singlethreaded(monitor_instance_stream(
            imm_end_rx,
            imm_end_idle_rx,
            &imm_end_shared,
        ));
        assert!(!imm_end_outcome.deferred);
        imm_end_outcome.result?;

        let (imm_err_tx, imm_err_rx) = fmpsc::unbounded::<Result<fpolicy::ServiceProxy, Error>>();
        let (_imm_err_idle_tx, imm_err_idle_rx) = futures::channel::oneshot::channel();
        let imm_err_shared = Arc::new(UsbPolicySharedState::new());
        imm_err_tx.unbounded_send(Err(format_err!("immediate watcher failure")))?;
        drop(imm_err_tx);
        let imm_err_outcome = exec.run_singlethreaded(monitor_instance_stream(
            imm_err_rx,
            imm_err_idle_rx,
            &imm_err_shared,
        ));
        assert!(!imm_err_outcome.deferred);
        assert!(imm_err_outcome.result.is_err());
        Ok(())
    }

    #[fuchsia::test]
    fn test_await_or_closed_prefers_closed_and_handles_terminated() -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new();
        let mut on_closed = futures::future::ready(()).fuse();
        assert_eq!(
            run_stalled_ready(
                &mut exec,
                await_or_closed(futures::future::ready(42), &mut on_closed)
            )?,
            None
        );
        assert!(on_closed.is_terminated());
        assert_eq!(
            run_stalled_ready(
                &mut exec,
                await_or_closed(futures::future::ready(42), &mut on_closed)
            )?,
            None
        );
        assert_eq!(
            run_stalled_ready(
                &mut exec,
                await_or_closed(futures::future::pending::<()>(), &mut on_closed),
            )?,
            None
        );
        Ok(())
    }

    #[fuchsia::test]
    fn test_provider_server_exits_on_peer_closed_while_subscribing() {
        let mut exec = fasync::TestExecutor::new();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let (provider_proxy, stream) =
            create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();
        let mut server_task =
            fasync::Task::spawn(run_provider_server(stream, shared_state.clone()));

        assert!(exec.run_until_stalled(&mut server_task).is_pending());
        assert_eq!(shared_state.waiter_count(), 1);

        drop(provider_proxy);
        assert!(
            exec.run_until_stalled(&mut server_task).is_ready(),
            "run_provider_server stayed parked after client PEER_CLOSED during initial subscribe"
        );
    }

    struct ActiveProviderTestHarness {
        shared_state: Arc<UsbPolicySharedState>,
        controller_state: Arc<controller::ControllerState>,
        // Kept alive so the fake controller channel does not report PEER_CLOSED.
        _controller_stream: fpolicy::ControllerRequestStream,
        provider_proxy: usb_policy::PolicyProviderProxy,
        server_task: fasync::Task<()>,
    }

    impl ActiveProviderTestHarness {
        fn start(
            exec: &mut fasync::TestExecutor,
            initial_state: DeviceState,
            address: u8,
        ) -> Result<Self, anyhow::Error> {
            let shared_state = Arc::new(UsbPolicySharedState::new());
            let (controller_proxy, controller_stream) =
                create_proxy_and_stream::<fpolicy::ControllerMarker>();
            let controller_state = Arc::new(controller::ControllerState::new(
                controller_proxy,
                initial_state,
                address,
                &fuchsia_inspect::Node::default(),
            ));
            shared_state.set_controller(controller_state.clone());

            let (provider_proxy, stream) =
                create_proxy_and_stream::<usb_policy::PolicyProviderMarker>();
            let mut server_task =
                fasync::Task::spawn(run_provider_server(stream, shared_state.clone()));

            let initial_watch = provider_proxy.watch_device_state();
            assert!(exec.run_until_stalled(&mut server_task).is_pending());
            let initial_update = run_stalled_ready(exec, initial_watch)??
                .map_err(|e| format_err!("watch failed: {e:?}"))?;
            assert_eq!(initial_update.state, Some(initial_state));
            assert_eq!(initial_update.address, Some(address));

            Ok(Self {
                shared_state,
                controller_state,
                _controller_stream: controller_stream,
                provider_proxy,
                server_task,
            })
        }
    }

    #[fuchsia::test]
    fn test_provider_server_exits_on_peer_closed_while_waiting_for_state_change()
    -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new();
        let mut harness = ActiveProviderTestHarness::start(&mut exec, DeviceState::Configured, 5)?;

        let mut second_watch = harness.provider_proxy.watch_device_state();
        assert!(exec.run_until_stalled(&mut second_watch).is_pending());
        assert!(exec.run_until_stalled(&mut harness.server_task).is_pending());
        assert_eq!(harness.controller_state.watcher_count(), 1);

        drop(second_watch);
        drop(harness.provider_proxy);
        assert!(
            exec.run_until_stalled(&mut harness.server_task).is_ready(),
            "run_provider_server stayed parked after client PEER_CLOSED in rx.next()"
        );
        Ok(())
    }

    #[fuchsia::test]
    fn test_provider_server_exits_on_peer_closed_after_completed_watch_cycle()
    -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new();
        let mut harness = ActiveProviderTestHarness::start(&mut exec, DeviceState::Configured, 5)?;

        let mut second_watch = harness.provider_proxy.watch_device_state();
        assert!(exec.run_until_stalled(&mut second_watch).is_pending());
        assert!(exec.run_until_stalled(&mut harness.server_task).is_pending());

        // Clearing a Configured controller closes it and delivers a NotAttached update through
        // `await_or_closed`, completing one watch cycle while keeping `on_closed` alive.
        harness.shared_state.clear_controller_if_current(&harness.controller_state);
        drop(harness.controller_state);
        assert!(exec.run_until_stalled(&mut harness.server_task).is_pending());
        let second_update = run_stalled_ready(&mut exec, second_watch)??
            .map_err(|e| format_err!("watch failed: {e:?}"))?;
        assert_eq!(second_update.state, Some(DeviceState::NotAttached));
        assert_eq!(second_update.address, Some(0));

        // Install a replacement controller in NotAttached so the next watch subscribes and parks
        // in `rx.next()`, exercising `await_or_closed` on a subsequent active watch cycle.
        let (controller_proxy_2, _controller_stream_2) =
            create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state_2 = Arc::new(controller::ControllerState::new(
            controller_proxy_2,
            DeviceState::NotAttached,
            0,
            &fuchsia_inspect::Node::default(),
        ));
        harness.shared_state.set_controller(controller_state_2.clone());

        let mut third_watch = harness.provider_proxy.watch_device_state();
        assert!(exec.run_until_stalled(&mut harness.server_task).is_pending());
        assert!(exec.run_until_stalled(&mut third_watch).is_pending());
        assert_eq!(controller_state_2.watcher_count(), 1);

        drop(third_watch);
        drop(harness.provider_proxy);
        assert!(
            exec.run_until_stalled(&mut harness.server_task).is_ready(),
            "run_provider_server stayed parked after client PEER_CLOSED on subsequent watch cycle"
        );
        Ok(())
    }

    #[fuchsia::test]
    fn test_provider_server_exits_on_peer_closed_while_waiting_for_replacement_controller()
    -> Result<(), anyhow::Error> {
        let mut exec = fasync::TestExecutor::new();
        let mut harness = ActiveProviderTestHarness::start(&mut exec, DeviceState::NotAttached, 0)?;

        let mut second_watch = harness.provider_proxy.watch_device_state();
        assert!(exec.run_until_stalled(&mut second_watch).is_pending());
        assert!(exec.run_until_stalled(&mut harness.server_task).is_pending());
        assert_eq!(harness.shared_state.waiter_count(), 0);

        // Clear the NotAttached controller so `rx.next()` yields `None` and `wait_for_state_change`
        // enters `subscribe_to_controller()` waiting for a replacement controller.
        harness.shared_state.clear_controller_if_current(&harness.controller_state);
        drop(harness.controller_state);
        assert!(exec.run_until_stalled(&mut harness.server_task).is_pending());
        assert!(exec.run_until_stalled(&mut second_watch).is_pending());
        assert_eq!(harness.shared_state.waiter_count(), 1);

        drop(second_watch);
        drop(harness.provider_proxy);
        assert!(
            exec.run_until_stalled(&mut harness.server_task).is_ready(),
            "run_provider_server stayed parked after client PEER_CLOSED during replacement wait"
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_inspect_metrics() -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            policy_inspect,
        ));

        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fasync::Task::local(run_configuration_server(config_stream, shared_state));

        let (alarm1_deadline_tx, alarm1_deadline_rx) = futures::channel::oneshot::channel::<i64>();
        let (alarm1_cancel_tx, alarm1_cancel_rx) = futures::channel::oneshot::channel::<()>();
        let (disconnect2_seen_tx, disconnect2_seen_rx) = futures::channel::oneshot::channel::<()>();
        let (alarm2_fire_tx, alarm2_fire_rx) = futures::channel::oneshot::channel::<()>();
        let (alarms_done_tx, alarms_done_rx) = futures::channel::oneshot::channel::<()>();
        let _alarms_task = fasync::Task::local(async move {
            // 1. First SetAndWait: cancelled when ConnectCable runs.
            let held_responder = match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait {
                    deadline,
                    mode,
                    responder,
                    ..
                })) => {
                    let _ = alarm1_deadline_tx.send(deadline.into_nanos());
                    if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                        let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                    }
                    responder
                }
                other => panic!("unexpected first WakeAlarms request: {other:?}"),
            };
            match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::Cancel { alarm_id, .. })) => {
                    assert_eq!(alarm_id, "usb-policy-reconnect");
                    let _ = held_responder.send(Err(ftalarms::WakeAlarmsError::Dropped));
                    let _ = alarm1_cancel_tx.send(());
                }
                other => panic!("unexpected WakeAlarms cancel request: {other:?}"),
            }
            // 2. Second SetAndWait: fires via alarm2_fire_rx after SetConnected(false) completes.
            match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait { mode, responder, .. })) => {
                    if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                        let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                    }
                    let _ = alarm2_fire_rx.await;
                    let (lease_client, _lease_server) = zx::EventPair::create();
                    let _ = responder.send(Ok(lease_client));
                }
                other => panic!("unexpected second WakeAlarms request: {other:?}"),
            }
            // 3. Third SetAndWait: fails immediately during setup.
            match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait { responder, .. })) => {
                    let _ = responder.send(Err(ftalarms::WakeAlarmsError::Unspecified));
                    let _ = alarms_done_tx.send(());
                }
                other => panic!("unexpected third WakeAlarms request: {other:?}"),
            }
        });

        let _usb_power_task = fasync::Task::local(async move {
            let mut disconnect_calls = 0usize;
            let mut disconnect2_seen_tx = Some(disconnect2_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                responder,
                ..
            })) = usb_power_debug_stream.next().await
            {
                let _ = responder.send(Ok(()));
                if !connected {
                    disconnect_calls += 1;
                    if disconnect_calls == 2
                        && let Some(tx) = disconnect2_seen_tx.take()
                    {
                        let _ = tx.send(());
                    }
                }
            }
        });

        controller::assert_initial_policy_state(&inspector).await;

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let before_ns = zx::BootInstant::get().into_nanos();
        assert_eq!(config_proxy.disconnect_cable(duration_nanos, false).await?, Ok(()));
        let alarm1_deadline_ns = alarm1_deadline_rx.await?;
        assert!(
            alarm1_deadline_ns >= before_ns + duration_nanos,
            "expected deadline {alarm1_deadline_ns} >= {}",
            before_ns + duration_nanos
        );
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 1u64,
                connect_cable_count: 0u64,
                cable_op_error_count: 0u64,
                pending_reconnect_alarms_count: 1u64,
                next_reconnect_deadline_boot_ns: alarm1_deadline_ns,
                wake_alarm_fired_count: 0u64,
                wake_alarm_cancelled_count: 0u64,
                wake_alarm_error_count: 0u64,
            }
        });

        // Cancel first pending reconnect alarm early via ConnectCable.
        assert_eq!(config_proxy.connect_cable().await?, Ok(()));
        alarm1_cancel_rx.await?;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 1u64,
                connect_cable_count: 1u64,
                cable_op_error_count: 0u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_fired_count: 0u64,
                wake_alarm_cancelled_count: 1u64,
                wake_alarm_error_count: 0u64,
            }
        });

        // Second disconnect with wait=true blocks until SetConnected(false) finishes and the
        // wake alarm fires.
        let mut disconnect2_fut = config_proxy.disconnect_cable(duration_nanos, true).fuse();
        let mut disconnect2_seen_fut = disconnect2_seen_rx.fuse();
        futures::select! {
            res = disconnect2_fut => return Err(format_err!("disconnect2 finished early: {res:?}")),
            res = disconnect2_seen_fut => res?,
        }
        let _ = alarm2_fire_tx.send(());
        assert_eq!(disconnect2_fut.await?, Ok(()));
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 2u64,
                connect_cable_count: 1u64,
                cable_op_error_count: 0u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_fired_count: 1u64,
                wake_alarm_cancelled_count: 1u64,
                wake_alarm_error_count: 0u64,
            }
        });

        // Third disconnect fails during WakeAlarms setup.
        assert_eq!(
            config_proxy.disconnect_cable(duration_nanos, false).await?,
            Err(zx::Status::INTERNAL.into_raw())
        );
        alarms_done_rx.await?;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 2u64,
                connect_cable_count: 1u64,
                cable_op_error_count: 1u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_fired_count: 1u64,
                wake_alarm_cancelled_count: 1u64,
                wake_alarm_error_count: 1u64,
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_inspect_late_errors_and_external_drop()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));

        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fasync::Task::local(run_configuration_server(config_stream, shared_state));

        let (drop_alarm1_tx, drop_alarm1_rx) = futures::channel::oneshot::channel::<()>();
        let (close_alarm2_tx, close_alarm2_rx) = futures::channel::oneshot::channel::<()>();
        let _alarms_task = fasync::Task::local(async move {
            // 1. External WakeAlarmsError::Dropped (without ConnectCable calling cancel).
            match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait { mode, responder, .. })) => {
                    if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                        let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                    }
                    let _ = drop_alarm1_rx.await;
                    let _ = responder.send(Err(ftalarms::WakeAlarmsError::Dropped));
                }
                other => panic!("unexpected first WakeAlarms request: {other:?}"),
            }
            // 2. Late FIDL PEER_CLOSED (drop responder and stream after disconnect completes).
            match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait { mode, responder, .. })) => {
                    if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                        let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                    }
                    let _ = close_alarm2_rx.await;
                    drop(responder);
                }
                other => panic!("unexpected second WakeAlarms request: {other:?}"),
            }
        });

        let (disconnect1_seen_tx, disconnect1_seen_rx) = futures::channel::oneshot::channel::<()>();
        let (disconnect2_seen_tx, disconnect2_seen_rx) = futures::channel::oneshot::channel::<()>();
        let _usb_power_task = fasync::Task::local(async move {
            let mut disconnect1_seen_tx = Some(disconnect1_seen_tx);
            let mut disconnect2_seen_tx = Some(disconnect2_seen_tx);
            while let Some(Ok(fusb_power::DebugRequest::SetConnected {
                connected,
                responder,
                ..
            })) = usb_power_debug_stream.next().await
            {
                if !connected {
                    let _ = responder.send(Ok(()));
                    if let Some(tx) = disconnect1_seen_tx.take() {
                        let _ = tx.send(());
                    } else if let Some(tx) = disconnect2_seen_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    // Fail the fallback reconnect after late PEER_CLOSED.
                    let _ =
                        responder.send(Err(fidl_fuchsia_hardware_power_source::Error::Internal));
                }
            }
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        let disconnect1_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect1_seen_rx.await?;
        let _ = drop_alarm1_tx.send(());
        assert_eq!(disconnect1_fut.await?, Err(zx::Status::CANCELED.into_raw()));
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 1u64,
                cable_op_error_count: 0u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_cancelled_count: 1u64,
                wake_alarm_error_count: 0u64,
            }
        });

        let disconnect2_fut = config_proxy.disconnect_cable(duration_nanos, true);
        disconnect2_seen_rx.await?;
        let _ = close_alarm2_tx.send(());
        assert_eq!(disconnect2_fut.await?, Err(zx::Status::INTERNAL.into_raw()));
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 2u64,
                cable_op_error_count: 1u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_cancelled_count: 1u64,
                wake_alarm_error_count: 1u64,
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_configuration_server_disconnect_cable_inspect_set_connected_errors_and_zero_cancel()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let shared_state = Arc::new(UsbPolicySharedState::new_with_inspect(
            DEFAULT_SERIAL_NUMBER.to_string(),
            controller::PolicyInspect::new(inspector.root()),
        ));

        let (usb_power_debug_proxy, mut usb_power_debug_stream) =
            fidl::endpoints::create_proxy_and_stream::<fusb_power::DebugMarker>();
        let (alarms_proxy, mut alarms_stream) =
            fidl::endpoints::create_proxy_and_stream::<ftalarms::WakeAlarmsMarker>();

        shared_state.set_usb_power_debug_for_test(usb_power_debug_proxy);
        shared_state.set_wake_alarms_for_test(alarms_proxy);

        let (config_proxy, config_stream) =
            fidl::endpoints::create_proxy_and_stream::<usb_policy::ConfigurationMarker>();
        let _server_task =
            fasync::Task::local(run_configuration_server(config_stream, shared_state));

        let (rollback_cancel_tx, rollback_cancel_rx) = futures::channel::oneshot::channel::<()>();
        let (zero_cancel_tx, zero_cancel_rx) = futures::channel::oneshot::channel::<()>();
        let _alarms_task = fasync::Task::local(async move {
            // 1. Rolled back when SetConnected(false) fails.
            let held1 = match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait { mode, responder, .. })) => {
                    if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                        let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                    }
                    responder
                }
                other => panic!("unexpected first WakeAlarms request: {other:?}"),
            };
            match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::Cancel { alarm_id, .. })) => {
                    assert_eq!(alarm_id, "usb-policy-reconnect");
                    let _ = held1.send(Err(ftalarms::WakeAlarmsError::Dropped));
                    let _ = rollback_cancel_tx.send(());
                }
                other => panic!("unexpected rollback Cancel request: {other:?}"),
            }
            // 2. Armed, then cancelled by DisconnectCable(0, false).
            let held2 = match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::SetAndWait { mode, responder, .. })) => {
                    if let ftalarms::SetMode::NotifySetupDone(done_event) = mode {
                        let _ = done_event.signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED);
                    }
                    responder
                }
                other => panic!("unexpected second WakeAlarms request: {other:?}"),
            };
            match alarms_stream.next().await {
                Some(Ok(ftalarms::WakeAlarmsRequest::Cancel { alarm_id, .. })) => {
                    assert_eq!(alarm_id, "usb-policy-reconnect");
                    let _ = held2.send(Err(ftalarms::WakeAlarmsError::Dropped));
                    let _ = zero_cancel_tx.send(());
                }
                other => panic!("unexpected zero-duration Cancel request: {other:?}"),
            }
        });

        let _usb_power_task = fasync::Task::local(async move {
            let mut call_index = 0usize;
            while let Some(Ok(fusb_power::DebugRequest::SetConnected { responder, .. })) =
                usb_power_debug_stream.next().await
            {
                call_index += 1;
                if call_index <= 2 {
                    let _ =
                        responder.send(Err(fidl_fuchsia_hardware_power_source::Error::Internal));
                } else {
                    let _ = responder.send(Ok(()));
                }
            }
        });

        let duration_nanos = zx::MonotonicDuration::from_seconds(5).into_nanos();
        // 1. duration > 0 with SetConnected(false) failure rolls back alarm without incrementing
        // wake_alarm_cancelled_count.
        assert_eq!(
            config_proxy.disconnect_cable(duration_nanos, false).await?,
            Err(zx::Status::INTERNAL.into_raw())
        );
        rollback_cancel_rx.await?;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 0u64,
                cable_op_error_count: 1u64,
                pending_reconnect_alarms_count: 0u64,
                wake_alarm_cancelled_count: 0u64,
            }
        });

        // 2. duration == 0 with SetConnected(false) failure increments cable_op_error_count.
        assert_eq!(
            config_proxy.disconnect_cable(0, false).await?,
            Err(zx::Status::INTERNAL.into_raw())
        );
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: false,
                disconnect_cable_count: 0u64,
                cable_op_error_count: 2u64,
                pending_reconnect_alarms_count: 0u64,
            }
        });

        // 3. Arm reconnect alarm, then cancel it via DisconnectCable(0, false).
        assert_eq!(config_proxy.disconnect_cable(duration_nanos, false).await?, Ok(()));
        assert_eq!(config_proxy.disconnect_cable(0, false).await?, Ok(()));
        zero_cancel_rx.await?;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                cable_disconnected: true,
                disconnect_cable_count: 2u64,
                cable_op_error_count: 2u64,
                pending_reconnect_alarms_count: 0u64,
                next_reconnect_deadline_boot_ns: 0i64,
                wake_alarm_cancelled_count: 1u64,
            }
        });
        Ok(())
    }
}
