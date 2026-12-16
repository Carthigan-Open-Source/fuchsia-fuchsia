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
use diagnostics_reader::{ArchiveReader, DiagnosticsHierarchy, Property, RetryConfig};
use fidl_fuchsia_diagnostics as fdiagnostics;
use fidl_fuchsia_hardware_power_charger as fcharger;
use fidl_fuchsia_hardware_power_usb as fusb_power;
use fidl_fuchsia_hardware_usb_peripheral as peripheral;
use fidl_fuchsia_hardware_usb_policy as fpolicy;
use fidl_fuchsia_hwinfo as hwinfo;
use fidl_fuchsia_power_system as fsystem;
use fidl_fuchsia_time_alarms as ftalarms;
use fidl_fuchsia_usb_policy as usb_policy;
use fuchsia_component::client::Service;

use fidl::endpoints::{ControlHandle as _, RequestStream as _};
use fidl_fuchsia_hardware_usb_connector::DataRole;
use fidl_fuchsia_hardware_usb_policy::DeviceState;
use fuchsia_async::TimeoutExt as _;

use futures::channel::mpsc as fmpsc;
use futures::future::{Fuse, FusedFuture, LocalBoxFuture};
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};

use log::{debug, info, warn};
use std::collections::VecDeque;
use std::sync::Arc;
mod controller;

use fuchsia_component::server::ServiceFs;

const DEFAULT_SERIAL_NUMBER: &str = "12345678";
const GET_CONFIG_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(500);
const XHCI_BATCH_RETRIEVAL_TIMEOUT_SECONDS: i64 = 1;
const INSPECT_SNAPSHOT_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(1500);
// `usb-xhci` runs inside a platform driver collection and publishes its Inspect under tree name
// `"xhci"` via `DriverContext::CreateInspector`. Filtering on both collection moniker and tree name
// avoids snapshotting unrelated components or lazy Inspect nodes across the system.
const XHCI_INSPECT_SELECTOR: &str = r"bootstrap/*-drivers\:*:[name=xhci]root/usb-xhci";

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

async fn handle_get_configuration_with_device<FConnect, FConnectFut>(
    connect_device: FConnect,
) -> Result<(peripheral::DeviceDescriptor, Vec<Vec<peripheral::FunctionDescriptor>>), zx::Status>
where
    FConnect: FnOnce() -> FConnectFut,
    FConnectFut: futures::Future<Output = Result<peripheral::DeviceProxy, anyhow::Error>>,
{
    let get_config_fut = async {
        let device = connect_device().await.map_err(|_| zx::Status::UNAVAILABLE)?;
        device
            .get_configuration()
            .await
            .map_err(|_| zx::Status::INTERNAL)?
            .map_err(zx::Status::err_from_raw)
    };

    get_config_fut
        .on_timeout(zx::MonotonicInstant::after(GET_CONFIG_TIMEOUT), || Err(zx::Status::TIMED_OUT))
        .await
}

async fn handle_get_configuration()
-> Result<(peripheral::DeviceDescriptor, Vec<Vec<peripheral::FunctionDescriptor>>), zx::Status> {
    handle_get_configuration_with_device(get_peripheral_device).await
}

async fn handle_set_configuration_with_device<FConnect, FConnectFut>(
    mut device_desc: peripheral::DeviceDescriptor,
    config_descriptors: Vec<Vec<peripheral::FunctionDescriptor>>,
    serial_number: String,
    connect_device: FConnect,
) -> Result<(), zx::Status>
where
    FConnect: FnOnce() -> FConnectFut,
    FConnectFut: futures::Future<Output = Result<peripheral::DeviceProxy, anyhow::Error>>,
{
    if config_descriptors.iter().any(Vec::is_empty) {
        return Err(zx::Status::INVALID_ARGS);
    }
    let b_num_configurations =
        u8::try_from(config_descriptors.len()).map_err(|_| zx::Status::INVALID_ARGS)?;
    let device = connect_device().await.map_err(|_| zx::Status::UNAVAILABLE)?;
    device.clear_functions().await.map_err(|_| zx::Status::INTERNAL)?;
    if config_descriptors.is_empty() {
        return Ok(());
    }
    if device_desc.serial.is_empty() {
        device_desc.serial = serial_number;
    }
    device_desc.b_num_configurations = b_num_configurations;
    device
        .set_configuration(&device_desc, &config_descriptors)
        .await
        .map_err(|_| zx::Status::INTERNAL)?
        .map_err(zx::Status::err_from_raw)?;
    Ok(())
}

async fn handle_set_configuration(
    device_desc: peripheral::DeviceDescriptor,
    config_descriptors: Vec<Vec<peripheral::FunctionDescriptor>>,
    serial_number: String,
) -> Result<(), zx::Status> {
    handle_set_configuration_with_device(
        device_desc,
        config_descriptors,
        serial_number,
        get_peripheral_device,
    )
    .await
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

fn inspect_uint(node: &DiagnosticsHierarchy, name: &str) -> Option<u64> {
    node.properties.iter().find_map(|prop| match prop {
        Property::Uint(k, v) if k == name => Some(*v),
        Property::Int(k, v) if k == name => u64::try_from(*v).ok(),
        _ => None,
    })
}

fn inspect_bool(node: &DiagnosticsHierarchy, name: &str) -> Option<bool> {
    node.properties.iter().find_map(|prop| match prop {
        Property::Bool(k, v) if k == name => Some(*v),
        _ => None,
    })
}

fn inspect_hex_u16(node: &DiagnosticsHierarchy, name: &str) -> Option<u16> {
    node.properties.iter().find_map(|prop| match prop {
        Property::String(k, v) if k == name => {
            let trimmed = v.trim();
            let hex = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u16::from_str_radix(hex, 16).ok()
        }
        _ => None,
    })
}

fn parse_xhci_health_from_hierarchy(
    hierarchy: &DiagnosticsHierarchy,
) -> Option<usb_policy::XhciHealth> {
    let xhci_node =
        if hierarchy.name == "usb-xhci" { hierarchy } else { hierarchy.get_child("usb-xhci")? };

    let hci_version = inspect_uint(xhci_node, "hci_version").and_then(|v| u16::try_from(v).ok());
    let max_ports = inspect_uint(xhci_node, "max_ports").and_then(|v| u32::try_from(v).ok());
    let max_device_slots =
        inspect_uint(xhci_node, "max_device_slots").and_then(|v| u32::try_from(v).ok());
    let max_interrupters =
        inspect_uint(xhci_node, "max_interrupters").and_then(|v| u32::try_from(v).ok());
    let has_64_bit_addressing = inspect_bool(xhci_node, "has_64_bit_addressing");
    let context_size_bytes =
        inspect_uint(xhci_node, "context_size_bytes").and_then(|v| u32::try_from(v).ok());

    let mut saw_interrupter = false;
    let mut total_irqs = 0u64;
    let mut total_event_trbs = 0u64;
    let mut port_status_change_events = 0u64;
    let mut host_controller_events = 0u64;
    let mut devices = std::collections::BTreeMap::new();

    for child in &xhci_node.children {
        if child.name.strip_prefix("Interrupter ").is_some_and(|s| {
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u32>().is_ok()
        }) {
            saw_interrupter = true;
            total_irqs = total_irqs.saturating_add(inspect_uint(child, "Total IRQs").unwrap_or(0));
            total_event_trbs = total_event_trbs
                .saturating_add(inspect_uint(child, "Total Event TRBs").unwrap_or(0));
            if let Some(events) = child.get_child("Events") {
                port_status_change_events = port_status_change_events
                    .saturating_add(inspect_uint(events, "PortStatusChangeEvent").unwrap_or(0));
                host_controller_events = host_controller_events
                    .saturating_add(inspect_uint(events, "HostControllerEvent").unwrap_or(0));
            }
        } else if let Some(slot_id) = child
            .name
            .strip_prefix("Device ")
            .filter(|s| {
                !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
            })
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|id| (1..=usb_policy::MAX_HOST_DEVICES).contains(id))
        {
            devices.entry(slot_id).or_insert_with(|| usb_policy::HostDeviceInfo {
                slot_id: Some(slot_id),
                vendor_id: inspect_hex_u16(child, "Vendor ID"),
                product_id: inspect_hex_u16(child, "Product ID"),
                ..Default::default()
            });
        }
    }

    if hci_version.is_none()
        && max_ports.is_none()
        && max_device_slots.is_none()
        && max_interrupters.is_none()
        && has_64_bit_addressing.is_none()
        && context_size_bytes.is_none()
        && !saw_interrupter
        && devices.is_empty()
    {
        return None;
    }

    Some(usb_policy::XhciHealth {
        status: Some(usb_policy::FunctionStatus::Connected),
        hci_version,
        max_ports,
        max_device_slots,
        max_interrupters,
        has_64_bit_addressing,
        context_size_bytes,
        total_irqs: saw_interrupter.then_some(total_irqs),
        total_event_trbs: saw_interrupter.then_some(total_event_trbs),
        port_status_change_events: saw_interrupter.then_some(port_status_change_events),
        host_controller_events: saw_interrupter.then_some(host_controller_events),
        devices: Some(devices.into_values().collect()),
        ..Default::default()
    })
}

fn truncate_id_bytes(id: &str) -> String {
    let max_bytes = usb_policy::MAX_ID_LENGTH as usize;
    if id.len() <= max_bytes {
        return id.to_string();
    }
    let mut end = max_bytes;
    while !id.is_char_boundary(end) {
        end -= 1;
    }
    id[..end].to_string()
}

fn collect_xhci_controllers<'a>(
    snapshots: impl IntoIterator<Item = (&'a str, &'a DiagnosticsHierarchy)>,
) -> Vec<usb_policy::ControllerHealth> {
    let mut controllers: Vec<(&'a str, usb_policy::XhciHealth)> = snapshots
        .into_iter()
        .filter_map(|(moniker, payload)| {
            let health = parse_xhci_health_from_hierarchy(payload)?;
            Some((moniker, health))
        })
        .collect();
    controllers.sort_by(|(moniker_a, health_a), (moniker_b, health_b)| {
        let a_count = health_a.devices.as_ref().map_or(0, Vec::len);
        let b_count = health_b.devices.as_ref().map_or(0, Vec::len);
        b_count.cmp(&a_count).then_with(|| moniker_a.cmp(moniker_b))
    });
    controllers.truncate(usb_policy::MAX_CONTROLLERS as usize);
    controllers
        .into_iter()
        .map(|(moniker, health)| usb_policy::ControllerHealth {
            id: (!moniker.is_empty()).then(|| truncate_id_bytes(moniker)),
            details: Some(usb_policy::ControllerDetails::Xhci(health)),
            ..Default::default()
        })
        .collect()
}

async fn fetch_xhci_controllers_with_archive(
    archive: Option<fdiagnostics::ArchiveAccessorProxy>,
) -> Vec<usb_policy::ControllerHealth> {
    let snapshot_fut = async {
        let mut reader = ArchiveReader::inspect();
        if let Some(proxy) = archive {
            reader.with_archive(proxy);
        }
        reader
            .add_selector(XHCI_INSPECT_SELECTOR)
            .retry(RetryConfig::never())
            .with_batch_retrieval_timeout_seconds(XHCI_BATCH_RETRIEVAL_TIMEOUT_SECONDS);
        reader.snapshot().await
    };
    // With RetryConfig::never(), an unrouted optional ArchiveAccessor fails with
    // ConnectToArchive, or StreamDiagnostics/GetNextCall(ClientChannelClosed).
    let snapshots = match snapshot_fut
        .map(Some)
        .on_timeout(fuchsia_async::MonotonicInstant::after(INSPECT_SNAPSHOT_TIMEOUT), || None)
        .await
    {
        Some(Ok(snapshots)) => snapshots,
        Some(Err(e)) => {
            match &e {
                diagnostics_reader::Error::ConnectToArchive(_) => {
                    debug!(
                        "ArchiveAccessor unavailable for xHCI Inspect ({XHCI_INSPECT_SELECTOR}): {e:?}"
                    );
                }
                diagnostics_reader::Error::StreamDiagnostics(fidl_err)
                | diagnostics_reader::Error::GetNextCall(fidl_err)
                    if fidl_err.is_closed() =>
                {
                    debug!(
                        "ArchiveAccessor closed for xHCI Inspect ({XHCI_INSPECT_SELECTOR}): {e:?}"
                    );
                }
                _ => {
                    warn!("Failed to snapshot xHCI Inspect ({XHCI_INSPECT_SELECTOR}): {e:?}");
                }
            }
            return Vec::new();
        }
        None => {
            warn!("Timed out snapshotting xHCI Inspect ({XHCI_INSPECT_SELECTOR})");
            return Vec::new();
        }
    };
    collect_xhci_controllers(snapshots.iter().filter_map(|s| {
        if let Some(errors) = s.metadata.errors.as_ref().filter(|e| !e.is_empty()) {
            warn!("xHCI Inspect snapshot for {} reported errors: {errors:?}", s.moniker);
        }
        s.payload.as_ref().map(|payload| (s.moniker.as_str(), payload))
    }))
}

async fn fetch_xhci_controllers() -> Vec<usb_policy::ControllerHealth> {
    fetch_xhci_controllers_with_archive(None).await
}

const PERIPHERAL_CONTROLLER_ID: &str = "peripheral";
const MAX_CONCURRENT_ROLE_WATCHERS: usize = (usb_policy::MAX_PORTS as usize) * 2;

fn build_ports(
    cable_status: Option<usb_policy::CableStatus>,
    data_role: Option<DataRole>,
) -> Option<Vec<usb_policy::PortHealth>> {
    if cable_status.is_none() && data_role.is_none() {
        return None;
    }
    Some(vec![usb_policy::PortHealth { cable_status, data_role, ..Default::default() }])
}

fn opt_controllers(
    mut controllers: Vec<usb_policy::ControllerHealth>,
) -> Option<Vec<usb_policy::ControllerHealth>> {
    if controllers.is_empty() {
        return None;
    }
    controllers.truncate(usb_policy::MAX_CONTROLLERS as usize);
    Some(controllers)
}

fn correlate_port_controllers(
    ports: &mut [usb_policy::PortHealth],
    controllers: &[usb_policy::ControllerHealth],
) {
    let xhci_count = controllers
        .iter()
        .filter(|c| matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Xhci(_))))
        .count();
    let sole_xhci_id = if xhci_count == 1 {
        controllers
            .iter()
            .find(|c| matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Xhci(_))))
            .and_then(|c| c.id.clone())
    } else {
        None
    };

    let peripheral_count = controllers
        .iter()
        .filter(|c| {
            matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Peripheral(_)))
        })
        .count();
    let sole_peripheral_id = if peripheral_count == 1 {
        controllers
            .iter()
            .find(|c| {
                matches!(c.details.as_ref(), Some(usb_policy::ControllerDetails::Peripheral(_)))
            })
            .and_then(|c| c.id.clone())
    } else {
        None
    };

    let host_port_count = ports.iter().filter(|p| p.data_role == Some(DataRole::Host)).count();
    let device_port_count = ports.iter().filter(|p| p.data_role == Some(DataRole::Device)).count();
    let non_host_port_count = ports.iter().filter(|p| p.data_role != Some(DataRole::Host)).count();

    for port in ports {
        if port.active_controller_id.is_some() {
            continue;
        }
        if port.data_role == Some(DataRole::Host) && host_port_count == 1 {
            port.active_controller_id = sole_xhci_id.clone();
        } else if (port.data_role == Some(DataRole::Device) && device_port_count == 1)
            || (device_port_count == 0
                && port.data_role == Some(DataRole::None)
                && non_host_port_count == 1)
        {
            port.active_controller_id = sole_peripheral_id.clone();
        }
    }
}

fn build_peripheral_controller_health(
    controller: Option<&Arc<controller::ControllerState>>,
    config_result: Result<
        (peripheral::DeviceDescriptor, Vec<Vec<peripheral::FunctionDescriptor>>),
        zx::Status,
    >,
    id: Option<String>,
) -> (Option<DeviceState>, usb_policy::ControllerHealth) {
    let (dev_state, address) = if let Some(state) = controller {
        let current_state = state.get_state();
        (Some(current_state.device_state), Some(current_state.address))
    } else {
        (None, None)
    };

    let is_attached = dev_state.is_some_and(|s| s != DeviceState::NotAttached);
    let is_configured = dev_state == Some(DeviceState::Configured);

    let (adb, cdc_ethernet, vsock) = match config_result {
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

    let ctrl = usb_policy::ControllerHealth {
        id,
        details: Some(usb_policy::ControllerDetails::Peripheral(usb_policy::PeripheralHealth {
            state: dev_state,
            address,
            adb: Some(adb),
            cdc_ethernet: Some(cdc_ethernet),
            vsock: Some(vsock),
            ..Default::default()
        })),
        ..Default::default()
    };
    (dev_state, ctrl)
}

fn derive_port_cable_status(
    port: &controller::ActiveRolePort,
    active_port_count: usize,
    dev_state: Option<DeviceState>,
) -> Option<usb_policy::CableStatus> {
    match port.data_role {
        DataRole::Host => (!port.fixed_role).then_some(usb_policy::CableStatus::Connected),
        DataRole::Device => match dev_state {
            Some(DeviceState::NotAttached) => Some(usb_policy::CableStatus::Disconnected),
            Some(_) => Some(usb_policy::CableStatus::Connected),
            None => (!port.fixed_role).then_some(usb_policy::CableStatus::Connected),
        },
        DataRole::None => {
            if active_port_count == 1 && dev_state.is_some_and(|s| s != DeviceState::NotAttached) {
                Some(usb_policy::CableStatus::Connected)
            } else {
                (!port.fixed_role).then_some(usb_policy::CableStatus::Disconnected)
            }
        }
        _ => None,
    }
}

async fn build_multi_port_health_report_with_deps<FXhci, FXhciFut, FGetCfg, FGetCfgFut>(
    shared_state: &Arc<UsbPolicySharedState>,
    initial_ports: Vec<controller::ActiveRolePort>,
    fetch_xhci: FXhci,
    get_configuration: FGetCfg,
) -> usb_policy::HealthReport
where
    FXhci: FnOnce() -> FXhciFut,
    FXhciFut: futures::Future<Output = Vec<usb_policy::ControllerHealth>>,
    FGetCfg: FnOnce() -> FGetCfgFut,
    FGetCfgFut: futures::Future<
            Output = Result<
                (peripheral::DeviceDescriptor, Vec<Vec<peripheral::FunctionDescriptor>>),
                zx::Status,
            >,
        >,
{
    let classify_ports = |ports: &[controller::ActiveRolePort]| -> (bool, bool, bool, bool) {
        let any_host = ports.iter().any(|p| p.data_role == DataRole::Host);
        let any_device = ports.iter().any(|p| p.data_role == DataRole::Device);
        let any_unknown = ports
            .iter()
            .any(|p| !matches!(p.data_role, DataRole::Host | DataRole::Device | DataRole::None));
        let any_non_host = ports.is_empty() || ports.iter().any(|p| p.data_role != DataRole::Host);
        (any_host, any_device, any_unknown, any_non_host)
    };

    let (any_host, any_device, any_unknown, any_non_host) = classify_ports(&initial_ports);
    let mut controller = shared_state.get_controller();
    let need_xhci = any_host || any_unknown || (controller.is_none() && !any_device);
    let need_peripheral = any_device || any_unknown || (controller.is_some() && any_non_host);

    let mut fetch_xhci_opt = Some(fetch_xhci);
    let mut get_cfg_opt = Some(get_configuration);

    let (mut fetched_xhci, mut fetched_config) = match (need_xhci, need_peripheral) {
        (true, true) => {
            if let (Some(fx), Some(fc)) = (fetch_xhci_opt.take(), get_cfg_opt.take()) {
                let (x, c) = futures::join!(fx(), fc());
                (Some(x), Some(c))
            } else {
                (None, None)
            }
        }
        (true, false) => {
            let x = match fetch_xhci_opt.take() {
                Some(fx) => Some(fx().await),
                None => None,
            };
            (x, None)
        }
        (false, true) => {
            let c = match get_cfg_opt.take() {
                Some(fc) => Some(fc().await),
                None => None,
            };
            (None, c)
        }
        (false, false) => (None, None),
    };

    let mut active_ports = shared_state.policy_inspect().active_ports();
    controller = shared_state.get_controller();
    let (mut any_host, mut any_device, mut any_unknown, mut any_non_host) =
        classify_ports(&active_ports);

    if fetched_xhci.is_none()
        && (any_host || any_unknown || (controller.is_none() && !any_device))
        && let Some(fx) = fetch_xhci_opt.take()
    {
        fetched_xhci = Some(fx().await);
        active_ports = shared_state.policy_inspect().active_ports();
        controller = shared_state.get_controller();
        (any_host, any_device, any_unknown, any_non_host) = classify_ports(&active_ports);
    }
    if fetched_config.is_none()
        && (any_device || any_unknown || (controller.is_some() && any_non_host))
        && let Some(fc) = get_cfg_opt.take()
    {
        fetched_config = Some(fc().await);
        active_ports = shared_state.policy_inspect().active_ports();
        controller = shared_state.get_controller();
        (any_host, any_device, any_unknown, any_non_host) = classify_ports(&active_ports);
    }

    let mut controllers = Vec::new();
    let mut dev_state = None;
    let include_peripheral = match &fetched_config {
        Some(Ok(_)) => any_device || any_unknown || (controller.is_some() && any_non_host),
        Some(Err(_)) => any_device || (controller.is_some() && any_non_host),
        None => false,
    };
    if include_peripheral && let Some(cfg) = fetched_config {
        let (state, peripheral_ctrl) = build_peripheral_controller_health(
            controller.as_ref(),
            cfg,
            Some(PERIPHERAL_CONTROLLER_ID.to_string()),
        );
        dev_state = state;
        controllers.push(peripheral_ctrl);
    }

    if (any_host || any_unknown || (!any_device && controller.is_none()))
        && let Some(xhci) = fetched_xhci
    {
        controllers.extend(xhci);
    }

    let mut ports: Vec<usb_policy::PortHealth> = active_ports
        .iter()
        .take(usb_policy::MAX_PORTS as usize)
        .map(|port| {
            let cable_status = derive_port_cable_status(port, active_ports.len(), dev_state);
            usb_policy::PortHealth {
                id: port.port_id.clone(),
                cable_status,
                data_role: Some(port.data_role),
                ..Default::default()
            }
        })
        .collect();

    if ports.is_empty()
        && let Some(state) = dev_state
    {
        let cable_status = if state != DeviceState::NotAttached {
            usb_policy::CableStatus::Connected
        } else {
            usb_policy::CableStatus::Disconnected
        };
        ports.push(usb_policy::PortHealth {
            cable_status: Some(cable_status),
            ..Default::default()
        });
    }

    correlate_port_controllers(&mut ports, &controllers);

    usb_policy::HealthReport {
        ports: (!ports.is_empty()).then_some(ports),
        controllers: opt_controllers(controllers),
        ..Default::default()
    }
}

async fn build_health_report_with_deps<FXhci, FXhciFut, FGetCfg, FGetCfgFut>(
    shared_state: &Arc<UsbPolicySharedState>,
    fetch_xhci: FXhci,
    get_configuration: FGetCfg,
) -> usb_policy::HealthReport
where
    FXhci: FnOnce() -> FXhciFut,
    FXhciFut: futures::Future<Output = Vec<usb_policy::ControllerHealth>>,
    FGetCfg: FnOnce() -> FGetCfgFut,
    FGetCfgFut: futures::Future<
            Output = Result<
                (peripheral::DeviceDescriptor, Vec<Vec<peripheral::FunctionDescriptor>>),
                zx::Status,
            >,
        >,
{
    let active_ports = shared_state.policy_inspect().active_ports();
    if active_ports.len() > 1 || active_ports.first().and_then(|p| p.port_id.as_ref()).is_some() {
        return build_multi_port_health_report_with_deps(
            shared_state,
            active_ports,
            fetch_xhci,
            get_configuration,
        )
        .await;
    }

    let active_port = active_ports.first();
    let mut active_role = active_port.map(|p| p.data_role);
    let mut is_fixed_role = active_port.is_some_and(|p| p.fixed_role);
    if active_role == Some(DataRole::Host) {
        let xhci_controllers = fetch_xhci().await;
        let cable_status = (!is_fixed_role).then_some(usb_policy::CableStatus::Connected);
        let mut ports = build_ports(cable_status, active_role);
        if let Some(ports_slice) = ports.as_deref_mut() {
            correlate_port_controllers(ports_slice, &xhci_controllers);
        }
        return usb_policy::HealthReport {
            ports,
            controllers: opt_controllers(xhci_controllers),
            ..Default::default()
        };
    }

    let mut controller = shared_state.get_controller();
    if controller.is_none() && active_role == Some(DataRole::None) {
        let xhci_controllers = fetch_xhci().await;
        let cable_status = (!is_fixed_role).then_some(usb_policy::CableStatus::Disconnected);
        return usb_policy::HealthReport {
            ports: build_ports(cable_status, active_role),
            controllers: opt_controllers(xhci_controllers),
            ..Default::default()
        };
    }

    let (xhci_controllers, config_result) = if controller.is_none()
        && active_role != Some(DataRole::Device)
    {
        // Boards like VIM3 pair dwc2 + usb-peripheral with xhci and have no RoleService or
        // policy.Service. Query xhci and peripheral configuration concurrently so dual-controller
        // boards preserve peripheral functions alongside xhci, while host-only boards fall back
        // to xhci-only if configuration is unavailable.
        let (fetched_xhci, fetched_config) = futures::join!(fetch_xhci(), get_configuration());
        // Re-read after awaiting so a peripheral controller or role update that arrived
        // concurrently is reflected consistently with the returned report.
        let latest_ports = shared_state.policy_inspect().active_ports();
        if latest_ports.len() > 1 || latest_ports.first().and_then(|p| p.port_id.as_ref()).is_some()
        {
            return build_multi_port_health_report_with_deps(
                shared_state,
                latest_ports,
                || async move { fetched_xhci },
                || async move { fetched_config },
            )
            .await;
        }
        let latest_single = latest_ports.first();
        active_role = latest_single.map(|p| p.data_role);
        is_fixed_role = latest_single.is_some_and(|p| p.fixed_role);
        controller = shared_state.get_controller();

        if active_role == Some(DataRole::Host) {
            let cable_status = (!is_fixed_role).then_some(usb_policy::CableStatus::Connected);
            let mut ports = build_ports(cable_status, active_role);
            if let Some(ports_slice) = ports.as_deref_mut() {
                correlate_port_controllers(ports_slice, &fetched_xhci);
            }
            return usb_policy::HealthReport {
                ports,
                controllers: opt_controllers(fetched_xhci),
                ..Default::default()
            };
        }
        if controller.is_none() && active_role == Some(DataRole::None) {
            let cable_status = (!is_fixed_role).then_some(usb_policy::CableStatus::Disconnected);
            return usb_policy::HealthReport {
                ports: build_ports(cable_status, active_role),
                controllers: opt_controllers(fetched_xhci),
                ..Default::default()
            };
        }
        let xhci_controllers =
            if active_role == Some(DataRole::Device) { Vec::new() } else { fetched_xhci };
        if controller.is_none()
            && !xhci_controllers.is_empty()
            && matches!(fetched_config, Err(zx::Status::UNAVAILABLE | zx::Status::TIMED_OUT))
        {
            return usb_policy::HealthReport {
                ports: build_ports(None, active_role),
                controllers: opt_controllers(xhci_controllers),
                ..Default::default()
            };
        }
        (xhci_controllers, fetched_config)
    } else {
        (Vec::new(), get_configuration().await)
    };

    let (dev_state, peripheral_ctrl) =
        build_peripheral_controller_health(controller.as_ref(), config_result, None);

    let cable_status = dev_state.map(|s| {
        if s != DeviceState::NotAttached {
            usb_policy::CableStatus::Connected
        } else {
            usb_policy::CableStatus::Disconnected
        }
    });

    let mut controllers = Vec::with_capacity(1 + xhci_controllers.len());
    controllers.push(peripheral_ctrl);
    controllers.extend(xhci_controllers);

    usb_policy::HealthReport {
        ports: build_ports(cable_status, active_role),
        controllers: opt_controllers(controllers),
        ..Default::default()
    }
}

async fn build_health_report_with_xhci<F, Fut>(
    shared_state: &Arc<UsbPolicySharedState>,
    fetch_xhci: F,
) -> usb_policy::HealthReport
where
    F: FnOnce() -> Fut,
    Fut: futures::Future<Output = Vec<usb_policy::ControllerHealth>>,
{
    build_health_report_with_deps(shared_state, fetch_xhci, handle_get_configuration).await
}

async fn build_health_report(shared_state: &Arc<UsbPolicySharedState>) -> usb_policy::HealthReport {
    build_health_report_with_xhci(shared_state, fetch_xhci_controllers).await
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

const WATCH_RETRY_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(1);

#[derive(Debug)]
struct DiscoveryOutcome {
    deferred: bool,
    watched: bool,
    result: Result<(), Error>,
}

fn log_discovery_restart(label: &str, outcome: DiscoveryOutcome) {
    match outcome {
        DiscoveryOutcome { deferred: true, result: Err(e), .. } => info!(
            "Active {label} exited after background discovery failure ({e:?}); restarting discovery"
        ),
        DiscoveryOutcome { deferred: true, result: Ok(()), .. } => info!(
            "Active {label} exited after {label} service directory watcher ended; restarting discovery"
        ),
        DiscoveryOutcome { deferred: false, result: Err(e), .. } => {
            warn!("Background {label} discovery failed ({e:?}); restarting discovery");
        }
        DiscoveryOutcome { deferred: false, result: Ok(()), .. } => {
            warn!("Service directory watcher for {label} ended; restarting discovery");
        }
    }
}

struct RoleClearGuard {
    policy_inspect: controller::PolicyInspect,
    watcher_id: u64,
    claimed_port_id: Option<Option<String>>,
}

impl Drop for RoleClearGuard {
    fn drop(&mut self) {
        if let Some(port_id) = &self.claimed_port_id {
            self.policy_inspect.clear_port_role(self.watcher_id, port_id);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoleWatchErrorKind {
    DuplicateRole,
    MissingRole,
    Domain(i32),
}

#[cfg(test)]
async fn monitor_role_watcher(
    watcher: fpolicy::RoleWatcherProxy,
    policy_inspect: controller::PolicyInspect,
) -> Result<(), Error> {
    monitor_role_watcher_inner(
        watcher,
        policy_inspect,
        None,
        controller::LEGACY_SINGLE_WATCHER_ID,
        None,
    )
    .await
}

async fn monitor_role_watcher_inner(
    watcher: fpolicy::RoleWatcherProxy,
    policy_inspect: controller::PolicyInspect,
    observed_role: Option<&std::sync::atomic::AtomicBool>,
    watcher_id: u64,
    cancel: Option<(
        futures::channel::oneshot::Sender<()>,
        futures::channel::oneshot::Receiver<()>,
    )>,
) -> Result<(), Error> {
    let mut clear_guard = RoleClearGuard {
        policy_inspect: policy_inspect.clone(),
        watcher_id,
        claimed_port_id: (watcher_id == controller::LEGACY_SINGLE_WATCHER_ID).then_some(None),
    };
    let (mut cancel_tx, mut cancel_rx) = match cancel {
        Some((tx, rx)) => (Some(tx), rx.fuse()),
        None => (None, Fuse::terminated()),
    };
    let mut stream = async_utils::hanging_get::client::HangingGetStream::new_with_fn_ptr(
        watcher,
        fpolicy::RoleWatcherProxy::watch_role,
    );
    let mut last_seen: Option<DataRole> = None;
    let mut last_error: Option<RoleWatchErrorKind> = None;
    loop {
        let next = futures::select_biased! {
            _ = cancel_rx => break,
            res = stream.next().fuse() => res,
        };
        let Some(res) = next else {
            break;
        };
        let error_kind = match res {
            Ok(Ok(update)) => match update.data_role {
                Some(role) if last_seen == Some(role) => {
                    if last_error != Some(RoleWatchErrorKind::DuplicateRole) {
                        warn!("WatchRole returned unchanged role {role:?}; backing off");
                    }
                    RoleWatchErrorKind::DuplicateRole
                }
                Some(role) => {
                    let incoming_port_id =
                        update.port_id.filter(|s| !s.is_empty()).map(|s| truncate_id_bytes(&s));
                    let port_id = if last_seen.is_none() {
                        clear_guard.claimed_port_id = Some(incoming_port_id.clone());
                        incoming_port_id
                    } else {
                        let established = clear_guard.claimed_port_id.clone().flatten();
                        if established != incoming_port_id {
                            warn!(
                                "WatchRole changed port_id mid-stream from {:?} to {:?}; keeping original port_id",
                                established, incoming_port_id
                            );
                        }
                        established
                    };
                    let fixed_role = update.fixed_role.unwrap_or(false);
                    last_seen = Some(role);
                    last_error = None;
                    info!("Received active USB data role (port={:?}): {role:?}", port_id);
                    if !policy_inspect.record_port_role(
                        watcher_id,
                        port_id,
                        role,
                        fixed_role,
                        cancel_tx.take(),
                    ) {
                        info!(
                            "RoleWatcher (watcher_id={watcher_id}) rejected or superseded; exiting watcher loop"
                        );
                        break;
                    }
                    if let Some(flag) = observed_role {
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
                None => {
                    if last_error != Some(RoleWatchErrorKind::MissingRole) {
                        warn!("WatchRole reply missing data_role; ignoring update");
                    }
                    RoleWatchErrorKind::MissingRole
                }
            },
            Ok(Err(status)) if status == zx::Status::NOT_SUPPORTED.into_raw() => {
                warn!("WatchRole returned ZX_ERR_NOT_SUPPORTED; exiting watcher loop");
                break;
            }
            Ok(Err(e)) => {
                let kind = RoleWatchErrorKind::Domain(e);
                if last_error != Some(kind) {
                    match zx::Status::try_from_raw(e) {
                        Some(status) => warn!("WatchRole returned error: {status}"),
                        None => warn!("WatchRole returned unexpected raw status: {e}"),
                    }
                }
                kind
            }
            Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(zx::Status::NO_RESOURCES)),
                ..
            }) => {
                return Err(format_err!("RoleWatcher rejected connection (ZX_ERR_NO_RESOURCES)"));
            }
            Err(fidl::Error::ClientChannelClosed { epitaph, .. }) => {
                info!("RoleWatcher channel closed by server ({epitaph}); exiting watcher loop");
                break;
            }
            Err(fidl::Error::UnsupportedMethod { method_name, protocol_name }) => {
                warn!(
                    "WatchRole unsupported ({protocol_name}.{method_name}); exiting watcher loop"
                );
                break;
            }
            Err(e) => {
                warn!("WatchRole FIDL error: {e:?}; exiting watcher loop");
                break;
            }
        };
        last_error = Some(error_kind);
        let sleep =
            fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(WATCH_RETRY_DELAY));
        futures::select_biased! {
            _ = cancel_rx => break,
            _ = sleep.fuse() => {}
        }
    }
    Ok(())
}

async fn watch_service_instances<M, F, Fut>(service: Service<M>, monitor: F) -> DiscoveryOutcome
where
    M: fidl::endpoints::ServiceMarker,
    F: FnOnce(
        fuchsia_component::client::ServiceInstanceStream<M>,
        futures::channel::oneshot::Receiver<()>,
    ) -> Fut,
    Fut: futures::Future<Output = DiscoveryOutcome>,
{
    let (idle_tx, idle_rx) = futures::channel::oneshot::channel();
    let instance_stream = match service.watch().await {
        Ok(stream) => stream.with_idle_signal(idle_tx),
        Err(e) => return DiscoveryOutcome { deferred: false, watched: false, result: Err(e) },
    };
    let mut outcome = monitor(instance_stream, idle_rx).await;
    outcome.watched = true;
    outcome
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
    watch_service_instances(service, |stream, idle_rx| {
        monitor_instance_stream(stream, idle_rx, shared_state)
    })
    .await
}

/// Watches optional `RoleService` instances concurrently across all active ports, keying each
/// watcher by its reported `RoleUpdate.port_id` (or `None` for single-port legacy providers).
///
/// Newer watchers (`watcher_id`) reporting the same `port_id` supersede older ones via per-port
/// cancellation. Instances rejected with `ZX_ERR_NO_RESOURCES` retry per instance with bounded
/// exponential backoff while other ports remain active, or surface an error to the outer
/// discovery loop when no active watchers remain.
async fn monitor_role_service_instances(
    service: Service<fpolicy::RoleServiceMarker>,
    policy_inspect: &controller::PolicyInspect,
    observed_role: Option<&std::sync::atomic::AtomicBool>,
) -> DiscoveryOutcome {
    watch_service_instances(service, |stream, idle_rx| {
        monitor_role_instance_stream_with_signal(stream, idle_rx, policy_inspect, observed_role)
    })
    .await
}

fn is_service_not_found(err: &Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<fidl::Error>(),
            Some(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(zx::Status::NOT_FOUND)),
                ..
            })
        ) || matches!(cause.downcast_ref::<zx::Status>(), Some(&zx::Status::NOT_FOUND))
    })
}

async fn run_role_discovery_loop(role_inspect: controller::PolicyInspect) {
    run_role_discovery_loop_with(role_inspect, || Service::open(fpolicy::RoleServiceMarker)).await;
}

async fn run_role_discovery_loop_with<F>(
    role_inspect: controller::PolicyInspect,
    mut open_service: F,
) where
    F: FnMut() -> Result<Service<fpolicy::RoleServiceMarker>, Error>,
{
    let mut logged_unavailable = false;
    let mut ever_watched = false;
    let observed_role = std::sync::atomic::AtomicBool::new(false);
    loop {
        observed_role.store(false, std::sync::atomic::Ordering::Relaxed);
        let outcome = match open_service() {
            Ok(client) => {
                monitor_role_service_instances(client, &role_inspect, Some(&observed_role)).await
            }
            Err(e) => DiscoveryOutcome { deferred: false, watched: false, result: Err(e) },
        };
        if outcome.watched {
            ever_watched = true;
        }
        if observed_role.swap(false, std::sync::atomic::Ordering::Relaxed) {
            logged_unavailable = false;
        }
        let mut retry_backoff = false;
        if outcome.deferred {
            logged_unavailable = false;
            log_discovery_restart("role", outcome);
        } else {
            match (&outcome.result, logged_unavailable) {
                (Err(e), _) if !ever_watched && is_service_not_found(e) => {
                    info!("RoleService is not routed in this realm ({e:?}); disabling discovery");
                    break;
                }
                (Err(e), false) => {
                    info!("RoleService discovery unavailable ({e:?}); will retry");
                    logged_unavailable = true;
                }
                (Ok(()), _) => {
                    logged_unavailable = false;
                    log_discovery_restart("role", outcome);
                }
                (Err(_), true) => {
                    retry_backoff = true;
                }
            }
        }
        let delay = if retry_backoff {
            zx::MonotonicDuration::from_seconds(5)
        } else {
            zx::MonotonicDuration::from_millis(500)
        };
        fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(delay)).await;
    }
}

async fn monitor_instance_stream<S>(
    instance_stream: S,
    idle_rx: futures::channel::oneshot::Receiver<()>,
    shared_state: &Arc<UsbPolicySharedState>,
) -> DiscoveryOutcome
where
    S: futures::Stream<Item = Result<fpolicy::ServiceProxy, Error>> + Unpin,
{
    monitor_service_stream(
        "controller",
        true,
        instance_stream,
        idle_rx,
        |instance| instance.connect_to_controller(),
        |proxy| monitor_controller_instance(proxy, shared_state),
    )
    .await
}

#[cfg(test)]
async fn monitor_role_instance_stream<S>(
    instance_stream: S,
    idle_rx: futures::channel::oneshot::Receiver<()>,
    policy_inspect: &controller::PolicyInspect,
) -> DiscoveryOutcome
where
    S: futures::Stream<Item = Result<fpolicy::RoleServiceProxy, Error>> + Unpin,
{
    monitor_role_instance_stream_with_signal(instance_stream, idle_rx, policy_inspect, None).await
}

const ROLE_RETRY_INITIAL_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(500);
const ROLE_RETRY_MAX_DELAY: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);

struct RoleWatcherTaskResult {
    instance: fpolicy::RoleServiceProxy,
    watcher_id: u64,
    retry_delay: zx::MonotonicDuration,
    result: Result<(), Error>,
}

type RoleRetryFuture<'a> =
    LocalBoxFuture<'a, (fpolicy::RoleServiceProxy, u64, zx::MonotonicDuration)>;

fn spawn_role_watcher_task<'a>(
    instance: fpolicy::RoleServiceProxy,
    watcher_id: u64,
    retry_delay: zx::MonotonicDuration,
    policy_inspect: controller::PolicyInspect,
    observed_role: Option<&'a std::sync::atomic::AtomicBool>,
) -> LocalBoxFuture<'a, RoleWatcherTaskResult> {
    Box::pin(async move {
        let proxy = match instance.connect_to_watcher() {
            Ok(proxy) => proxy,
            Err(e) => {
                warn!("Failed to connect to role service instance: {e:?}");
                return RoleWatcherTaskResult { instance, watcher_id, retry_delay, result: Ok(()) };
            }
        };
        let (cancel_tx, cancel_rx) = futures::channel::oneshot::channel();
        let attempt_observed = std::sync::atomic::AtomicBool::new(false);
        let result = monitor_role_watcher_inner(
            proxy,
            policy_inspect,
            Some(&attempt_observed),
            watcher_id,
            Some((cancel_tx, cancel_rx)),
        )
        .await;
        let saw_role = attempt_observed.load(std::sync::atomic::Ordering::Relaxed);
        if saw_role && let Some(flag) = observed_role {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let next_base_delay = if saw_role { ROLE_RETRY_INITIAL_DELAY } else { retry_delay };
        RoleWatcherTaskResult { instance, watcher_id, retry_delay: next_base_delay, result }
    })
}

async fn monitor_role_instance_stream_with_signal<S>(
    instance_stream: S,
    idle_rx: futures::channel::oneshot::Receiver<()>,
    policy_inspect: &controller::PolicyInspect,
    observed_role: Option<&std::sync::atomic::AtomicBool>,
) -> DiscoveryOutcome
where
    S: futures::Stream<Item = Result<fpolicy::RoleServiceProxy, Error>> + Unpin,
{
    let mut instance_stream = Some(instance_stream);
    let mut idle_rx = idle_rx.fuse();
    let mut is_idle = false;
    let mut active_watchers: FuturesUnordered<LocalBoxFuture<'_, RoleWatcherTaskResult>> =
        FuturesUnordered::new();
    let mut pending_retries: FuturesUnordered<RoleRetryFuture<'_>> = FuturesUnordered::new();
    let mut next_watcher_id: u64 = 1;
    let mut watcher_exit: Option<DiscoveryOutcome> = None;
    let mut monitor_err: Option<Error> = None;

    loop {
        if active_watchers.is_empty() {
            if (is_idle || watcher_exit.is_some())
                && let Some(err) = monitor_err.take()
            {
                return DiscoveryOutcome {
                    deferred: watcher_exit.is_some(),
                    watched: false,
                    result: Err(err),
                };
            }
            if let Some(outcome) = watcher_exit.take() {
                return outcome;
            }
        }

        futures::select_biased! {
            res = async {
                if active_watchers.is_empty() {
                    std::future::pending().await
                } else {
                    active_watchers.next().await
                }
            }.fuse() => {
                if let Some(RoleWatcherTaskResult { instance, watcher_id, retry_delay, result: Err(e) }) = res {
                    monitor_err = Some(e);
                    let next_delay = zx::MonotonicDuration::from_nanos(
                        retry_delay
                            .into_nanos()
                            .saturating_mul(2)
                            .min(ROLE_RETRY_MAX_DELAY.into_nanos()),
                    );
                    pending_retries.push(Box::pin(async move {
                        fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                            retry_delay,
                        ))
                        .await;
                        (instance, watcher_id, next_delay)
                    }));
                }
            }
            retry = async {
                if pending_retries.is_empty() {
                    std::future::pending().await
                } else {
                    pending_retries.next().await
                }
            }.fuse() => {
                if let Some((instance, watcher_id, next_delay)) = retry {
                    if pending_retries.is_empty() {
                        monitor_err = None;
                    }
                    active_watchers.push(spawn_role_watcher_task(
                        instance,
                        watcher_id,
                        next_delay,
                        policy_inspect.clone(),
                        observed_role,
                    ));
                }
            }
            _ = idle_rx => {
                is_idle = true;
            }
            maybe_instance = async {
                match instance_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            }.fuse() => {
                let result = match maybe_instance {
                    Some(Ok(instance)) => {
                        if active_watchers.len() + pending_retries.len()
                            >= MAX_CONCURRENT_ROLE_WATCHERS
                        {
                            warn!(
                                "Ignoring new RoleService instance: reached MAX_CONCURRENT_ROLE_WATCHERS ({MAX_CONCURRENT_ROLE_WATCHERS})"
                            );
                            continue;
                        }
                        if is_idle && pending_retries.is_empty() {
                            monitor_err = None;
                        }
                        let watcher_id = next_watcher_id;
                        next_watcher_id = next_watcher_id.saturating_add(1);
                        active_watchers.push(spawn_role_watcher_task(
                            instance,
                            watcher_id,
                            ROLE_RETRY_INITIAL_DELAY,
                            policy_inspect.clone(),
                            observed_role,
                        ));
                        continue;
                    }
                    Some(Err(e)) => Err(e),
                    None => Ok(()),
                };
                instance_stream = None;
                let deferred = !active_watchers.is_empty();
                if deferred {
                    match &result {
                        Err(err) => warn!(
                            "Service directory watcher for role failed while active ({err:?}); keeping active role running"
                        ),
                        Ok(()) => warn!(
                            "Service directory watcher for role ended while active; keeping active role running"
                        ),
                    }
                }
                watcher_exit = Some(DiscoveryOutcome { deferred, watched: false, result });
            }
        }
    }
}

async fn monitor_service_stream<S, Inst, P, FConnect, FMonitor, Fut>(
    label: &str,
    prune_closed_pending: bool,
    instance_stream: S,
    mut idle_rx: futures::channel::oneshot::Receiver<()>,
    mut connect: FConnect,
    start_monitor: FMonitor,
) -> DiscoveryOutcome
where
    S: futures::Stream<Item = Result<Inst, Error>> + Unpin,
    P: fidl::endpoints::Proxy,
    FConnect: FnMut(Inst) -> Result<P, fidl::Error>,
    FMonitor: Fn(P) -> Fut,
    Fut: futures::Future<Output = Result<(), Error>>,
{
    let mut instance_stream = Some(instance_stream);
    let mut is_idle = false;
    let mut pending_existing: VecDeque<P> = VecDeque::new();
    let mut active_monitor = Fuse::terminated();
    let mut watcher_exit: Option<DiscoveryOutcome> = None;
    let mut monitor_err: Option<Error> = None;

    loop {
        if active_monitor.is_terminated() {
            while let Some(next) = pending_existing.pop_front() {
                if !prune_closed_pending || !next.is_closed() {
                    active_monitor = Box::pin(start_monitor(next)).fuse();
                    break;
                }
            }
            if active_monitor.is_terminated() {
                if let Some(err) = monitor_err.take() {
                    return DiscoveryOutcome {
                        deferred: watcher_exit.is_some(),
                        watched: false,
                        result: Err(err),
                    };
                }
                if let Some(outcome) = watcher_exit.take() {
                    return outcome;
                }
            }
        }

        futures::select_biased! {
            res = active_monitor => {
                if let Err(e) = res {
                    monitor_err = Some(e);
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
                        let proxy = match connect(instance) {
                            Ok(proxy) => proxy,
                            Err(e) => {
                                warn!("Failed to connect to {label} service instance: {e:?}");
                                continue;
                            }
                        };
                        if !is_idle && matches!(idle_rx.try_recv(), Ok(Some(()))) {
                            is_idle = true;
                        }
                        if is_idle {
                            // A newly published instance after IDLE supersedes any active or queued
                            // earlier instance immediately.
                            pending_existing.clear();
                            monitor_err = None;
                            active_monitor = Box::pin(start_monitor(proxy)).fuse();
                        } else if active_monitor.is_terminated() {
                            active_monitor = Box::pin(start_monitor(proxy)).fuse();
                        } else {
                            if prune_closed_pending {
                                pending_existing.retain(|p| !p.is_closed());
                            }
                            pending_existing.push_back(proxy);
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
                            "Service directory watcher for {label} failed while active ({err:?}); keeping active {label} running"
                        ),
                        Ok(()) => warn!(
                            "Service directory watcher for {label} ended while active; keeping active {label} running"
                        ),
                    }
                }
                watcher_exit = Some(DiscoveryOutcome { deferred, watched: false, result });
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
    let _task = scope.spawn_local(async move {
        loop {
            let outcome = match Service::open(fpolicy::ServiceMarker) {
                Ok(client) => monitor_service_instances(client, &shared_state_clone).await,
                Err(e) => DiscoveryOutcome { deferred: false, watched: false, result: Err(e) },
            };
            log_discovery_restart("controller", outcome);
            fuchsia_async::Timer::new(zx::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(500),
            ))
            .await;
        }
    });

    let role_inspect = shared_state.policy_inspect().clone();
    let _role_task = scope.spawn_local(run_role_discovery_loop(role_inspect));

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
        let port = report
            .ports
            .as_deref()
            .and_then(|ports| ports.first())
            .ok_or_else(|| format_err!("expected port health"))?;
        let peripheral = report
            .controllers
            .as_deref()
            .and_then(|controllers| {
                controllers.iter().find_map(|c| match c.details.as_ref() {
                    Some(usb_policy::ControllerDetails::Peripheral(p)) => Some(p),
                    _ => None,
                })
            })
            .ok_or_else(|| format_err!("expected peripheral controller health"))?;
        assert_eq!(peripheral.state, Some(DeviceState::Attached));
        assert_eq!(peripheral.address, Some(42));
        assert_eq!(port.cable_status, Some(usb_policy::CableStatus::Connected));
        assert!(peripheral.adb.is_some());
        assert!(peripheral.cdc_ethernet.is_some());
        assert!(peripheral.vsock.is_some());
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
        let port = report
            .ports
            .as_deref()
            .and_then(|ports| ports.first())
            .ok_or_else(|| format_err!("expected port health"))?;
        let peripheral = report
            .controllers
            .as_deref()
            .and_then(|controllers| {
                controllers.iter().find_map(|c| match c.details.as_ref() {
                    Some(usb_policy::ControllerDetails::Peripheral(p)) => Some(p),
                    _ => None,
                })
            })
            .ok_or_else(|| format_err!("expected peripheral controller health"))?;
        assert_eq!(peripheral.state, Some(DeviceState::Configured));
        assert_eq!(peripheral.address, Some(22));
        assert_eq!(port.cable_status, Some(usb_policy::CableStatus::Connected));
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
        let port = report
            .ports
            .as_deref()
            .and_then(|ports| ports.first())
            .ok_or_else(|| format_err!("expected port health"))?;
        let peripheral = report
            .controllers
            .as_deref()
            .and_then(|controllers| {
                controllers.iter().find_map(|c| match c.details.as_ref() {
                    Some(usb_policy::ControllerDetails::Peripheral(p)) => Some(p),
                    _ => None,
                })
            })
            .ok_or_else(|| format_err!("expected peripheral controller health"))?;
        assert_eq!(peripheral.state, Some(DeviceState::NotAttached));
        assert_eq!(peripheral.address, Some(0));
        assert_eq!(port.cable_status, Some(usb_policy::CableStatus::Disconnected));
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
        let peripheral = report
            .controllers
            .as_deref()
            .and_then(|controllers| {
                controllers.iter().find_map(|c| match c.details.as_ref() {
                    Some(usb_policy::ControllerDetails::Peripheral(p)) => Some(p),
                    _ => None,
                })
            })
            .ok_or_else(|| format_err!("expected peripheral controller health"))?;
        assert_eq!(peripheral.state, None);
        assert_eq!(peripheral.address, None);
        assert_eq!(report.ports, None);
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

    #[fuchsia::test]
    async fn test_monitor_role_watcher_records_transitions_and_clears_on_close()
    -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        controller::assert_initial_policy_state(&inspector).await;

        let (watcher_proxy, mut watcher_stream) =
            create_proxy_and_stream::<fpolicy::RoleWatcherMarker>();
        let monitor_task =
            fasync::Task::local(monitor_role_watcher(watcher_proxy, policy_inspect.clone()));

        for role in [DataRole::None, DataRole::Device, DataRole::Host, DataRole::None] {
            match watcher_stream.next().await {
                Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => {
                    responder.send(Ok(&fpolicy::RoleUpdate {
                        data_role: Some(role),
                        ..Default::default()
                    }))?;
                }
                other => return Err(format_err!("unexpected RoleWatcher request: {other:?}")),
            }
        }
        // Wait for the next hanging get and keep its responder bound until teardown so
        // DataRole::None is committed without shutting down the channel early.
        let _parked = match watcher_stream.next().await {
            Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => responder,
            other => return Err(format_err!("unexpected parked RoleWatcher request: {other:?}")),
        };
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "None",
                role_transition_counts: {
                    none: 1u64,
                    device: 1u64,
                    host: 1u64,
                    unknown: 0u64,
                },
                role_history: {
                    "0": { "@time": AnyProperty, role: "None" },
                    "1": { "@time": AnyProperty, role: "Device" },
                    "2": { "@time": AnyProperty, role: "Host" },
                    "3": { "@time": AnyProperty, role: "None" },
                },
            }
        });

        drop(_parked);
        drop(watcher_stream);
        monitor_task.await?;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "Unavailable",
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    fn test_monitor_role_watcher_retries_transient_errors_and_stops_on_not_supported()
    -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let (watcher_proxy, mut watcher_stream) =
            create_proxy_and_stream::<fpolicy::RoleWatcherMarker>();
        #[allow(clippy::redundant_clone, reason = "Keep RAII PolicyInspect alive after task exit")]
        let mut monitor_task =
            fasync::Task::local(monitor_role_watcher(watcher_proxy, policy_inspect.clone()));

        // 1. Missing data_role logs a warning and backs off for 1s without spinning.
        let first_req = match exec.run_until_stalled(&mut watcher_stream.next()) {
            std::task::Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole {
                responder,
            }))) => responder,
            other => return Err(format_err!("expected initial WatchRole, got {other:?}")),
        };
        first_req.send(Ok(&fpolicy::RoleUpdate::default()))?;
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());
        assert!(exec.run_until_stalled(&mut watcher_stream.next()).is_pending());

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());

        // 2. Domain error ZX_ERR_BAD_STATE backs off 1s, then retries and records Device.
        let second_req = match exec.run_until_stalled(&mut watcher_stream.next()) {
            std::task::Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole {
                responder,
            }))) => responder,
            other => return Err(format_err!("expected second WatchRole after 1s, got {other:?}")),
        };
        second_req.send(Err(zx::Status::BAD_STATE.into_raw()))?;
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());
        assert!(exec.run_until_stalled(&mut watcher_stream.next()).is_pending());

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(2_000_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());

        let third_req = match exec.run_until_stalled(&mut watcher_stream.next()) {
            std::task::Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole {
                responder,
            }))) => responder,
            other => return Err(format_err!("expected third WatchRole after 1s, got {other:?}")),
        };
        third_req.send(Ok(&fpolicy::RoleUpdate {
            data_role: Some(DataRole::Device),
            ..Default::default()
        }))?;
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());

        // 3. ZX_ERR_NOT_SUPPORTED exits the watcher loop without retrying and clears current_role.
        let fourth_req = match exec.run_until_stalled(&mut watcher_stream.next()) {
            std::task::Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole {
                responder,
            }))) => responder,
            other => return Err(format_err!("expected fourth WatchRole, got {other:?}")),
        };
        let mut check_device = Box::pin(async {
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "Device",
                    role_transition_counts: contains { device: 1u64 },
                }
            });
        });
        assert!(exec.run_until_stalled(&mut check_device).is_ready());
        fourth_req.send(Err(zx::Status::NOT_SUPPORTED.into_raw()))?;
        match exec.run_until_stalled(&mut monitor_task) {
            std::task::Poll::Ready(Ok(())) => {}
            other => {
                return Err(format_err!("expected monitor_task to exit Ok(()), got {other:?}"));
            }
        }
        let mut check_unavailable = Box::pin(async {
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "Unavailable",
                }
            });
        });
        assert!(exec.run_until_stalled(&mut check_unavailable).is_ready());
        Ok(())
    }

    fn make_role_service(
        name: &'static str,
    ) -> Result<
        (
            fpolicy::RoleServiceProxy,
            fmpsc::UnboundedReceiver<fpolicy::RoleWatcherRequestStream>,
            fasync::Task<()>,
        ),
        Error,
    > {
        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy();
        let (watcher_tx, watcher_rx) = fmpsc::unbounded::<fpolicy::RoleWatcherRequestStream>();
        let mut fs = ServiceFs::new_local();
        fs.add_fidl_service_at("watcher", move |stream: fpolicy::RoleWatcherRequestStream| {
            let _ = watcher_tx.unbounded_send(stream);
        });
        fs.serve_connection(dir_server)?;
        let task = fasync::Task::local(async move {
            fs.collect::<()>().await;
        });
        let proxy = fpolicy::RoleServiceProxy::from_member_opener(Box::new(
            fuchsia_component::client::ServiceInstanceDirectory(dir_proxy, name.to_string()),
        ));
        Ok((proxy, watcher_rx, task))
    }

    async fn accept_and_park_role_watcher(
        rx: &mut fmpsc::UnboundedReceiver<fpolicy::RoleWatcherRequestStream>,
        update: &fpolicy::RoleUpdate,
    ) -> Result<(fpolicy::RoleWatcherRequestStream, fpolicy::RoleWatcherWatchRoleResponder), Error>
    {
        let mut stream =
            rx.next().await.ok_or_else(|| format_err!("missing RoleWatcher stream"))?;
        match stream.next().await {
            Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => {
                responder.send(Ok(update))?;
            }
            other => return Err(format_err!("unexpected WatchRole request: {other:?}")),
        }
        let parked = match stream.next().await {
            Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => responder,
            other => return Err(format_err!("unexpected parked WatchRole request: {other:?}")),
        };
        Ok((stream, parked))
    }

    #[fuchsia::test]
    fn test_monitor_role_instance_stream_supersedes_and_recovers() -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new();
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let (instance_tx, instance_rx) =
            fmpsc::unbounded::<Result<fpolicy::RoleServiceProxy, Error>>();
        let (idle_tx, idle_rx) = futures::channel::oneshot::channel::<()>();

        let (svc1, mut rx1, _svc1_task) = make_role_service("inst1")?;
        let (svc2, mut rx2, _svc2_task) = make_role_service("inst2")?;

        #[allow(clippy::redundant_clone, reason = "Keep RAII PolicyInspect alive after task drop")]
        let inspect_clone = policy_inspect.clone();
        let mut discovery_task = fasync::Task::local(async move {
            monitor_role_instance_stream(instance_rx, idle_rx, &inspect_clone).await
        });

        instance_tx.unbounded_send(Ok(svc1))?;
        let (mut stream1, parked1) = exec.run_singlethreaded(async {
            let mut stream1 =
                rx1.next().await.ok_or_else(|| format_err!("missing inst1 watcher"))?;
            match stream1.next().await {
                Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => {
                    responder.send(Ok(&fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Device),
                        ..Default::default()
                    }))?;
                }
                other => return Err(format_err!("unexpected inst1 request: {other:?}")),
            }
            // Hold the second WatchRole parked on inst1 so it is active when inst2 arrives after IDLE.
            let parked1 = match stream1.next().await {
                Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => responder,
                other => return Err(format_err!("unexpected parked inst1 request: {other:?}")),
            };
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "Device",
                    role_transition_counts: contains { device: 1u64 },
                }
            });
            Ok::<_, Error>((stream1, parked1))
        })?;

        let _ = idle_tx.send(());
        instance_tx.unbounded_send(Ok(svc2))?;
        let (stream2, parked2) = exec.run_singlethreaded(async {
            let mut stream2 =
                rx2.next().await.ok_or_else(|| format_err!("missing inst2 watcher"))?;
            // Once inst2 replies for the same anonymous port (`port_id: None`), it supersedes
            // inst1 immediately (closing stream1 while parked1 is still held on the server side).
            match stream2.next().await {
                Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => {
                    responder.send(Ok(&fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Host),
                        ..Default::default()
                    }))?;
                }
                other => return Err(format_err!("unexpected inst2 request: {other:?}")),
            }
            let parked2 = match stream2.next().await {
                Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => responder,
                other => return Err(format_err!("unexpected parked inst2 request: {other:?}")),
            };
            assert!(stream1.next().await.is_none());
            drop(parked1);
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "Host",
                    role_transition_counts: contains { device: 1u64, host: 1u64 },
                }
            });
            Ok::<_, Error>((stream2, parked2))
        })?;

        // Closing the directory watcher stream while inst2 is active must defer exit until inst2
        // itself closes. Stall the executor so discovery_task processes instance_tx's EOF first.
        drop(instance_tx);
        assert!(exec.run_until_stalled(&mut discovery_task).is_pending());

        drop(parked2);
        drop(stream2);
        let outcome = exec.run_singlethreaded(discovery_task);
        assert!(outcome.deferred);
        assert!(outcome.result.is_ok());
        exec.run_singlethreaded(async {
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "Unavailable",
                }
            });
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_monitor_role_watcher_returns_err_on_no_resources_epitaph() -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        policy_inspect.record_role_if_changed(DataRole::Device);

        let (watcher_proxy, server_end) =
            fidl::endpoints::create_proxy::<fpolicy::RoleWatcherMarker>();
        server_end.close_with_epitaph(zx::Status::NO_RESOURCES)?;

        let res = monitor_role_watcher(watcher_proxy, policy_inspect.clone()).await;
        assert!(res.is_err(), "expected NO_RESOURCES epitaph to return Err for discovery retry");
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "Unavailable",
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_monitor_role_watcher_stops_on_unsupported_method() -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        policy_inspect.record_role_if_changed(DataRole::Device);

        // Binding the server end to a different open protocol causes fidlgen_rust to reply with
        // FrameworkErr::UnknownMethod (fidl::Error::UnsupportedMethod on the client).
        let (watcher_proxy, server_end) =
            fidl::endpoints::create_proxy::<fpolicy::RoleWatcherMarker>();
        let mut wrong_stream =
            fidl::endpoints::ServerEnd::<fpolicy::ControllerMarker>::new(server_end.into_channel())
                .into_stream();
        let _server_task =
            fasync::Task::local(
                async move { while let Some(Ok(_)) = wrong_stream.next().await {} },
            );

        monitor_role_watcher(watcher_proxy, policy_inspect.clone()).await?;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "Unavailable",
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    fn test_monitor_role_watcher_backs_off_on_duplicate_role() -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        let (watcher_proxy, mut watcher_stream) =
            create_proxy_and_stream::<fpolicy::RoleWatcherMarker>();
        let mut monitor_task =
            fasync::Task::local(monitor_role_watcher(watcher_proxy, policy_inspect));

        let first = match exec.run_until_stalled(&mut watcher_stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder }))) => {
                responder
            }
            other => return Err(format_err!("expected first WatchRole, got {other:?}")),
        };
        first.send(Ok(&fpolicy::RoleUpdate {
            data_role: Some(DataRole::Device),
            ..Default::default()
        }))?;
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());

        // Immediately repeating the same role violates the hanging-get contract and must sleep 1s.
        let second = match exec.run_until_stalled(&mut watcher_stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder }))) => {
                responder
            }
            other => return Err(format_err!("expected second WatchRole, got {other:?}")),
        };
        second.send(Ok(&fpolicy::RoleUpdate {
            data_role: Some(DataRole::Device),
            ..Default::default()
        }))?;
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());
        assert!(exec.run_until_stalled(&mut watcher_stream.next()).is_pending());

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut monitor_task).is_pending());
        assert!(matches!(
            exec.run_until_stalled(&mut watcher_stream.next()),
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { .. })))
        ));
        Ok(())
    }

    #[fuchsia::test]
    async fn test_monitor_role_watcher_breaks_on_fidl_error() -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());
        policy_inspect.record_role_if_changed(DataRole::Device);

        let (client_end, server_end) =
            fidl::endpoints::create_endpoints::<fpolicy::RoleWatcherMarker>();
        let watcher_proxy = client_end.into_proxy();
        let monitor_task =
            fasync::Task::local(monitor_role_watcher(watcher_proxy, policy_inspect.clone()));

        let server_chan = fasync::Channel::from_channel(server_end.into_channel());
        let mut msg_buf = zx::MessageBufEtc::new();
        server_chan.recv_etc_msg(&mut msg_buf).await?;
        // Write a malformed short FIDL frame so HangingGetStream fails decoding and breaks out.
        server_chan.write_etc(&[0u8; 8], &mut [])?;

        monitor_task.await?;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "Unavailable",
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    fn test_is_service_not_found_and_discovery_loop() {
        let not_found_epitaph = anyhow::Error::new(fidl::Error::ClientChannelClosed {
            protocol_name: "fuchsia.io.Directory",
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::NOT_FOUND)),
        });
        assert!(is_service_not_found(&not_found_epitaph));
        assert!(is_service_not_found(&anyhow::Error::new(zx::Status::NOT_FOUND)));

        let peer_closed = anyhow::Error::new(fidl::Error::ClientChannelClosed {
            protocol_name: "fuchsia.io.Directory",
            epitaph: fidl::Epitaph::PeerClosed,
        });
        assert!(!is_service_not_found(&peer_closed));

        let no_resources = anyhow::Error::new(fidl::Error::ClientChannelClosed {
            protocol_name: "fuchsia.hardware.usb.policy.RoleWatcher",
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::NO_RESOURCES)),
        });
        assert!(!is_service_not_found(&no_resources));

        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        // First call returns transient UNAVAILABLE (retries after 500ms); second returns
        // UNAVAILABLE again (backs off to 5s); third returns NOT_FOUND before ever watching.
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_clone = attempts.clone();
        let mut loop_task =
            fasync::Task::local(run_role_discovery_loop_with(policy_inspect, move || {
                match attempts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 | 1 => Err(anyhow::Error::new(zx::Status::UNAVAILABLE)),
                    _ => Err(anyhow::Error::new(zx::Status::NOT_FOUND)),
                }
            }));

        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(499_999_999));
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(500_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_499_999_999));
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_500_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_ready());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[fuchsia::test]
    fn test_role_discovery_loop_exits_on_directory_not_found_epitaph() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_clone = attempts.clone();
        let mut loop_task =
            fasync::Task::local(run_role_discovery_loop_with(policy_inspect, move || {
                attempts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (dir_proxy, dir_server) =
                    fidl::endpoints::create_proxy::<fidl_fuchsia_io::DirectoryMarker>();
                dir_server.close_with_epitaph(zx::Status::NOT_FOUND)?;
                Ok(Service::from_service_dir_proxy(dir_proxy, fpolicy::RoleServiceMarker))
            }));

        assert!(exec.run_until_stalled(&mut loop_task).is_ready());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[fuchsia::test]
    fn test_role_discovery_loop_no_resources_not_found_and_recovery_clears_backoff()
    -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (fs_task_tx, mut fs_task_rx) = fmpsc::unbounded::<fasync::Task<()>>();
        let (host_req_tx, mut host_req_rx) =
            fmpsc::unbounded::<fpolicy::RoleWatcherRequestStream>();
        let (dir3_server_tx, mut dir3_server_rx) = fmpsc::unbounded::<fasync::Task<()>>();

        let attempts_clone = attempts.clone();
        let mut loop_task =
            fasync::Task::local(run_role_discovery_loop_with(policy_inspect, move || {
                let attempt = attempts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                match attempt {
                    0 => {
                        // Attempt 0: RoleService watcher rejected with ZX_ERR_NO_RESOURCES.
                        let mut fs = ServiceFs::new_local();
                        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy();
                        fs.dir("svc").add_fidl_service_instance(
                            "default",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(stream) => {
                                    stream
                                        .control_handle()
                                        .shutdown_with_epitaph(zx::Status::NO_RESOURCES);
                                }
                            },
                        );
                        fs.serve_connection(dir_server)?;
                        let task = fasync::Task::local(fs.collect::<()>());
                        let _ = fs_task_tx.unbounded_send(task);
                        Service::open_from_dir_prefix(&dir_proxy, "svc", fpolicy::RoleServiceMarker)
                    }
                    1 => {
                        // Attempt 1: Directory closed with NOT_FOUND after ever_watched=true must
                        // not disable discovery and must back off 5s.
                        let (dir_proxy, dir_server) =
                            fidl::endpoints::create_proxy::<fidl_fuchsia_io::DirectoryMarker>();
                        dir_server.close_with_epitaph(zx::Status::NOT_FOUND)?;
                        Ok(Service::from_service_dir_proxy(dir_proxy, fpolicy::RoleServiceMarker))
                    }
                    2 => {
                        // Attempt 2: First instance serves DataRole::Host (clearing
                        // logged_unavailable), then closes cleanly; second instance rejects with
                        // NO_RESOURCES so discovery exits with deferred=false, Err(NO_RESOURCES)
                        // and must retry in 500ms rather than 5s.
                        let mut fs = ServiceFs::new_local();
                        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy();
                        let tx = host_req_tx.clone();
                        let mut svc = fs.dir("svc");
                        svc.add_fidl_service_instance(
                            "a_live",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(stream) => {
                                    let _ = tx.unbounded_send(stream);
                                }
                            },
                        );
                        svc.add_fidl_service_instance(
                            "b_capped",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(stream) => {
                                    stream
                                        .control_handle()
                                        .shutdown_with_epitaph(zx::Status::NO_RESOURCES);
                                }
                            },
                        );
                        fs.serve_connection(dir_server)?;
                        let task = fasync::Task::local(fs.collect::<()>());
                        let _ = dir3_server_tx.unbounded_send(task);
                        Service::open_from_dir_prefix(&dir_proxy, "svc", fpolicy::RoleServiceMarker)
                    }
                    _ => {
                        let (dir_proxy, dir_server) =
                            fidl::endpoints::create_proxy::<fidl_fuchsia_io::DirectoryMarker>();
                        dir_server.close_with_epitaph(zx::Status::NOT_FOUND)?;
                        Ok(Service::from_service_dir_proxy(dir_proxy, fpolicy::RoleServiceMarker))
                    }
                }
            }));

        // Drive attempt 0 (NO_RESOURCES -> ever_watched=true, retries after 500ms).
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        let _fs0_task = match exec.run_until_stalled(&mut fs_task_rx.next()) {
            Poll::Ready(Some(t)) => t,
            other => return Err(format_err!("expected fs0 task, got {other:?}")),
        };
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Advance 500ms -> attempt 1 (transient NOT_FOUND with ever_watched=true, backs off 5s).
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(500_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_499_999_999));
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Advance to 5.5s -> attempt 2 connects and serves DataRole::Host.
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_500_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);

        let fs2_task = match exec.run_until_stalled(&mut dir3_server_rx.next()) {
            Poll::Ready(Some(t)) => t,
            other => return Err(format_err!("expected fs2 task, got {other:?}")),
        };
        let mut host_stream = match exec.run_until_stalled(&mut host_req_rx.next()) {
            Poll::Ready(Some(s)) => s,
            _ => return Err(format_err!("expected host RoleWatcher stream")),
        };
        match exec.run_until_stalled(&mut host_stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder }))) => {
                responder.send(Ok(&fpolicy::RoleUpdate {
                    data_role: Some(DataRole::Host),
                    ..Default::default()
                }))?;
            }
            other => return Err(format_err!("expected WatchRole, got {other:?}")),
        }
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        let mut check_host = Box::pin(async {
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "Host",
                    role_transition_counts: contains { host: 1u64 },
                }
            });
        });
        assert!(exec.run_until_stalled(&mut check_host).is_ready());

        // Close a_live cleanly; b_capped fails with NO_RESOURCES (deferred=false, Err). Because
        // Host cleared logged_unavailable, the post-recovery failure must retry in 500ms.
        drop(host_stream);
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        drop(fs2_task);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_999_999_999));
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(6_000_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
        Ok(())
    }

    #[fuchsia::test]
    fn test_role_discovery_loop_multi_existing_no_resources_failover() -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (fs_task_tx, mut fs_task_rx) = fmpsc::unbounded::<fasync::Task<()>>();
        let (host_req_tx, mut host_req_rx) =
            fmpsc::unbounded::<fpolicy::RoleWatcherRequestStream>();

        let attempts_clone = attempts.clone();
        let mut loop_task =
            fasync::Task::local(run_role_discovery_loop_with(policy_inspect, move || {
                let attempt = attempts_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut fs = ServiceFs::new_local();
                let (dir_proxy, dir_server) = fidl::endpoints::create_proxy();
                match attempt {
                    0 => {
                        // Case A: first EXISTING fails with NO_RESOURCES, second returns
                        // ZX_ERR_NOT_SUPPORTED. monitor_service_stream must preserve NO_RESOURCES.
                        let mut svc = fs.dir("svc");
                        svc.add_fidl_service_instance(
                            "a_capped",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(stream) => {
                                    stream
                                        .control_handle()
                                        .shutdown_with_epitaph(zx::Status::NO_RESOURCES);
                                }
                            },
                        );
                        svc.add_fidl_service_instance(
                            "b_unsupported",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(mut stream) => {
                                    fasync::Task::local(async move {
                                        if let Some(Ok(fpolicy::RoleWatcherRequest::WatchRole {
                                            responder,
                                        })) = stream.next().await
                                        {
                                            let _ = responder
                                                .send(Err(zx::Status::NOT_SUPPORTED.into_raw()));
                                        }
                                    })
                                    .detach();
                                }
                            },
                        );
                    }
                    1 => {
                        // Case B: first EXISTING closes cleanly (dying instance), second EXISTING
                        // is queued in pending_existing with buffered NO_RESOURCES epitaph.
                        // Because prune_closed_pending=false for role, second is promoted and read.
                        let mut svc = fs.dir("svc");
                        svc.add_fidl_service_instance(
                            "a_dying",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(stream) => {
                                    drop(stream);
                                }
                            },
                        );
                        svc.add_fidl_service_instance(
                            "b_capped",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(stream) => {
                                    stream
                                        .control_handle()
                                        .shutdown_with_epitaph(zx::Status::NO_RESOURCES);
                                }
                            },
                        );
                    }
                    _ => {
                        let tx = host_req_tx.clone();
                        fs.dir("svc").add_fidl_service_instance(
                            "c_live",
                            move |req: fpolicy::RoleServiceRequest| match req {
                                fpolicy::RoleServiceRequest::Watcher(stream) => {
                                    let _ = tx.unbounded_send(stream);
                                }
                            },
                        );
                    }
                }
                fs.serve_connection(dir_server)?;
                let task = fasync::Task::local(fs.collect::<()>());
                let _ = fs_task_tx.unbounded_send(task);
                Service::open_from_dir_prefix(&dir_proxy, "svc", fpolicy::RoleServiceMarker)
            }));

        // Attempt 0: both EXISTING instances drain and loop retries after 500ms.
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        let _fs0 = match exec.run_until_stalled(&mut fs_task_rx.next()) {
            Poll::Ready(Some(t)) => t,
            other => return Err(format_err!("expected fs0 task, got {other:?}")),
        };
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(500_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Attempt 1: a_dying exits Ok(()), b_capped is promoted despite PEER_CLOSED and yields
        // NO_RESOURCES, backing off 5s.
        let _fs1 = match exec.run_until_stalled(&mut fs_task_rx.next()) {
            Poll::Ready(Some(t)) => t,
            other => return Err(format_err!("expected fs1 task, got {other:?}")),
        };
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(5_500_000_000));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);

        let _fs2 = match exec.run_until_stalled(&mut fs_task_rx.next()) {
            Poll::Ready(Some(t)) => t,
            other => return Err(format_err!("expected fs2 task, got {other:?}")),
        };
        let mut live_stream = match exec.run_until_stalled(&mut host_req_rx.next()) {
            Poll::Ready(Some(s)) => s,
            _ => return Err(format_err!("expected live stream")),
        };
        match exec.run_until_stalled(&mut live_stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder }))) => {
                responder.send(Ok(&fpolicy::RoleUpdate {
                    data_role: Some(DataRole::Host),
                    ..Default::default()
                }))?;
            }
            other => return Err(format_err!("expected WatchRole, got {other:?}")),
        }
        assert!(exec.run_until_stalled(&mut loop_task).is_pending());
        let mut check_host = Box::pin(async {
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "Host",
                    role_transition_counts: contains { host: 1u64 },
                }
            });
        });
        assert!(exec.run_until_stalled(&mut check_host).is_ready());
        Ok(())
    }

    #[fuchsia::test]
    fn test_parse_xhci_health_from_hierarchy() {
        let empty = DiagnosticsHierarchy::new_root();
        assert_eq!(parse_xhci_health_from_hierarchy(&empty), None);

        let empty_xhci = DiagnosticsHierarchy::new(
            "root",
            vec![],
            vec![DiagnosticsHierarchy::new("usb-xhci", vec![], vec![])],
        );
        assert_eq!(parse_xhci_health_from_hierarchy(&empty_xhci), None);

        let xhci = DiagnosticsHierarchy::new(
            "usb-xhci",
            vec![
                Property::Uint("hci_version".to_string(), 0x0110),
                Property::Uint("max_ports".to_string(), 4),
                Property::Uint("max_device_slots".to_string(), 32),
                Property::Uint("max_interrupters".to_string(), 2),
                Property::Bool("has_64_bit_addressing".to_string(), true),
                Property::Uint("context_size_bytes".to_string(), 64),
            ],
            vec![
                DiagnosticsHierarchy::new(
                    "Interrupter 0",
                    vec![
                        Property::Uint("Total IRQs".to_string(), 100),
                        Property::Uint("Total Event TRBs".to_string(), 250),
                    ],
                    vec![DiagnosticsHierarchy::new(
                        "Events",
                        vec![
                            Property::Uint("PortStatusChangeEvent".to_string(), 3),
                            Property::Uint("HostControllerEvent".to_string(), 1),
                        ],
                        vec![],
                    )],
                ),
                DiagnosticsHierarchy::new(
                    "Interrupter 1",
                    vec![
                        Property::Uint("Total IRQs".to_string(), 25),
                        Property::Uint("Total Event TRBs".to_string(), 50),
                    ],
                    vec![],
                ),
                DiagnosticsHierarchy::new(
                    "Device 10",
                    vec![
                        Property::String("Vendor ID".to_string(), "18d1".to_string()),
                        Property::String("Product ID".to_string(), "4ee7".to_string()),
                    ],
                    vec![],
                ),
                DiagnosticsHierarchy::new(
                    "Device 2",
                    vec![
                        Property::String("Vendor ID".to_string(), "0x046d".to_string()),
                        Property::String("Product ID".to_string(), "0xc52b".to_string()),
                    ],
                    vec![],
                ),
            ],
        );
        let root = DiagnosticsHierarchy::new("root", vec![], vec![xhci]);
        let parsed = parse_xhci_health_from_hierarchy(&root);
        assert_eq!(
            parsed,
            Some(usb_policy::XhciHealth {
                status: Some(usb_policy::FunctionStatus::Connected),
                hci_version: Some(0x0110),
                max_ports: Some(4),
                max_device_slots: Some(32),
                max_interrupters: Some(2),
                has_64_bit_addressing: Some(true),
                context_size_bytes: Some(64),
                total_irqs: Some(125),
                total_event_trbs: Some(300),
                port_status_change_events: Some(3),
                host_controller_events: Some(1),
                devices: Some(vec![
                    usb_policy::HostDeviceInfo {
                        slot_id: Some(2),
                        vendor_id: Some(0x046d),
                        product_id: Some(0xc52b),
                        ..Default::default()
                    },
                    usb_policy::HostDeviceInfo {
                        slot_id: Some(10),
                        vendor_id: Some(0x18d1),
                        product_id: Some(0x4ee7),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            })
        );
    }

    #[fuchsia::test]
    fn test_xhci_inspect_selector_is_valid() -> anyhow::Result<()> {
        use selectors::SelectorExt as _;

        let selector = selectors::parse_verbose(XHCI_INSPECT_SELECTOR)?;
        for matching_moniker in [
            "bootstrap/boot-drivers:dev.sys.platform.xhci",
            "bootstrap/base-drivers:dev.sys.pci.00_14_0",
            "bootstrap/full-drivers:xhci",
        ] {
            let moniker = diagnostics_data::ExtendedMoniker::parse_str(matching_moniker)?;
            assert!(
                moniker.match_against_selectors_and_tree_name("xhci", [&selector]).next().is_some(),
                "expected {matching_moniker} with tree xhci to match {XHCI_INSPECT_SELECTOR}"
            );
            assert!(
                moniker.match_against_selectors_and_tree_name("root", [&selector]).next().is_none(),
                "expected {matching_moniker} with tree root to be rejected"
            );
        }

        for unrelated_moniker in
            ["core/usb-policy", "bootstrap/usb-policy", "bootstrap/boot-drivers"]
        {
            let moniker = diagnostics_data::ExtendedMoniker::parse_str(unrelated_moniker)?;
            assert!(
                moniker.match_against_selectors_and_tree_name("xhci", [&selector]).next().is_none(),
                "expected unrelated moniker {unrelated_moniker} to be rejected"
            );
        }
        Ok(())
    }

    #[fuchsia::test]
    fn test_parse_xhci_health_rejects_invalid_slots_hex_and_overflow() {
        let mut children = vec![
            DiagnosticsHierarchy::new("Device 0", vec![], vec![]),
            DiagnosticsHierarchy::new("Device 01", vec![], vec![]),
            DiagnosticsHierarchy::new("Device +1", vec![], vec![]),
            DiagnosticsHierarchy::new("Device 256", vec![], vec![]),
            DiagnosticsHierarchy::new("Device foo", vec![], vec![]),
            DiagnosticsHierarchy::new(
                "Interrupter bar",
                vec![Property::Uint("Total IRQs".to_string(), 99)],
                vec![],
            ),
            DiagnosticsHierarchy::new(
                "Interrupter +0",
                vec![Property::Uint("Total IRQs".to_string(), 88)],
                vec![],
            ),
        ];
        // Insert valid slots in descending order, including duplicate slot 1 and mixed hex inputs,
        // verifying deduplication and sorting retain slot 255 without exceeding MAX_HOST_DEVICES.
        for slot in (1..=usb_policy::MAX_HOST_DEVICES).rev() {
            let (vid, pid) = match slot {
                1 => (" 0X18D1 ", " 4ee7 "),
                2 => ("+18d1", "0x+1000"),
                3 => ("zzzz", "0x10000"),
                _ => ("18d1", "0001"),
            };
            children.push(DiagnosticsHierarchy::new(
                format!("Device {slot}"),
                vec![
                    Property::String("Vendor ID".to_string(), vid.to_string()),
                    Property::String("Product ID".to_string(), pid.to_string()),
                ],
                vec![],
            ));
        }
        // Push a duplicate slot 1 to exceed MAX_HOST_DEVICES (256 total valid nodes); deduplication
        // must keep the first slot 1 entry and preserve slot 255.
        children.push(DiagnosticsHierarchy::new(
            "Device 1",
            vec![
                Property::String("Vendor ID".to_string(), "18d1".to_string()),
                Property::String("Product ID".to_string(), "ffff".to_string()),
            ],
            vec![],
        ));

        let xhci = DiagnosticsHierarchy::new(
            "usb-xhci",
            vec![
                Property::Uint("hci_version".to_string(), u64::from(u16::MAX) + 1),
                Property::Uint("max_ports".to_string(), u64::from(u32::MAX) + 1),
                Property::Int("max_device_slots".to_string(), -5),
            ],
            children,
        );
        let root = DiagnosticsHierarchy::new("root", vec![], vec![xhci]);
        let Some(parsed) = parse_xhci_health_from_hierarchy(&root) else {
            panic!("expected Some(XhciHealth)");
        };
        assert_eq!(parsed.hci_version, None);
        assert_eq!(parsed.max_ports, None);
        assert_eq!(parsed.max_device_slots, None);
        assert_eq!(parsed.total_irqs, None);
        let Some(devices) = parsed.devices else {
            panic!("expected devices list");
        };
        assert_eq!(devices.len(), usb_policy::MAX_HOST_DEVICES as usize);
        assert_eq!(
            devices.first(),
            Some(&usb_policy::HostDeviceInfo {
                slot_id: Some(1),
                vendor_id: Some(0x18d1),
                product_id: Some(0x4ee7),
                ..Default::default()
            })
        );
        assert_eq!(
            devices.get(1),
            Some(&usb_policy::HostDeviceInfo {
                slot_id: Some(2),
                vendor_id: None,
                product_id: None,
                ..Default::default()
            })
        );
        assert_eq!(
            devices.get(2),
            Some(&usb_policy::HostDeviceInfo {
                slot_id: Some(3),
                vendor_id: None,
                product_id: None,
                ..Default::default()
            })
        );
        assert_eq!(devices.last().and_then(|d| d.slot_id), Some(usb_policy::MAX_HOST_DEVICES));
    }

    fn single_port(report: &usb_policy::HealthReport) -> Option<&usb_policy::PortHealth> {
        match report.ports.as_deref() {
            Some([port]) => Some(port),
            _ => None,
        }
    }

    fn peripheral_health(
        report: &usb_policy::HealthReport,
    ) -> Option<&usb_policy::PeripheralHealth> {
        report.controllers.as_deref()?.iter().find_map(|c| match c.details.as_ref() {
            Some(usb_policy::ControllerDetails::Peripheral(p)) => Some(p),
            _ => None,
        })
    }

    fn xhci_controllers(
        report: &usb_policy::HealthReport,
    ) -> Vec<(Option<&str>, &usb_policy::XhciHealth)> {
        report
            .controllers
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(|c| match c.details.as_ref() {
                Some(usb_policy::ControllerDetails::Xhci(x)) => Some((c.id.as_deref(), x)),
                _ => None,
            })
            .collect()
    }

    fn xhci_controller(id: &str, health: usb_policy::XhciHealth) -> usb_policy::ControllerHealth {
        usb_policy::ControllerHealth {
            id: Some(id.to_string()),
            details: Some(usb_policy::ControllerDetails::Xhci(health)),
            ..Default::default()
        }
    }

    #[fuchsia::test]
    fn test_collect_xhci_controllers_orders_all_and_enforces_fidl_bounds() {
        let idle_a = DiagnosticsHierarchy::new(
            "root",
            vec![],
            vec![DiagnosticsHierarchy::new(
                "usb-xhci",
                vec![Property::Uint("hci_version".to_string(), 0x0100)],
                vec![],
            )],
        );
        let idle_b = DiagnosticsHierarchy::new(
            "root",
            vec![],
            vec![DiagnosticsHierarchy::new(
                "usb-xhci",
                vec![Property::Uint("hci_version".to_string(), 0x0120)],
                vec![],
            )],
        );
        let busy = DiagnosticsHierarchy::new(
            "root",
            vec![],
            vec![DiagnosticsHierarchy::new(
                "usb-xhci",
                vec![Property::Uint("hci_version".to_string(), 0x0110)],
                vec![DiagnosticsHierarchy::new(
                    "Device 1",
                    vec![
                        Property::String("Vendor ID".to_string(), "18d1".to_string()),
                        Property::String("Product ID".to_string(), "a001".to_string()),
                    ],
                    vec![],
                )],
            )],
        );

        let collected = collect_xhci_controllers([
            ("bootstrap/boot-drivers:b", &idle_b),
            ("bootstrap/boot-drivers:a", &idle_a),
            ("bootstrap/boot-drivers:c", &busy),
        ]);
        assert_eq!(collected.len(), 3);
        let summary: Vec<(Option<&str>, Option<u16>)> = collected
            .iter()
            .map(|c| {
                let ver = match c.details.as_ref() {
                    Some(usb_policy::ControllerDetails::Xhci(x)) => x.hci_version,
                    _ => None,
                };
                (c.id.as_deref(), ver)
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (Some("bootstrap/boot-drivers:c"), Some(0x0110)),
                (Some("bootstrap/boot-drivers:a"), Some(0x0100)),
                (Some("bootstrap/boot-drivers:b"), Some(0x0120)),
            ]
        );

        // Long UTF-8 moniker is truncated on a character boundary to <= MAX_ID_LENGTH bytes.
        let long_utf8 =
            format!("{}\u{00e9}tail", "a".repeat(usb_policy::MAX_ID_LENGTH as usize - 1));
        let truncated = collect_xhci_controllers([(long_utf8.as_str(), &idle_a)]);
        assert_eq!(truncated.len(), 1);
        let truncated_id = truncated.first().and_then(|c| c.id.as_deref()).unwrap_or("");
        assert_eq!(truncated_id.len(), usb_policy::MAX_ID_LENGTH as usize - 1);
        assert!(truncated_id.bytes().all(|b| b == b'a'));

        // More than MAX_CONTROLLERS snapshots are capped to MAX_CONTROLLERS.
        let many_monikers: Vec<String> = (0..(usb_policy::MAX_CONTROLLERS + 4))
            .map(|i| format!("bootstrap/boot-drivers:xhci-{i:02}"))
            .collect();
        let capped = collect_xhci_controllers(many_monikers.iter().map(|m| (m.as_str(), &idle_a)));
        assert_eq!(capped.len(), usb_policy::MAX_CONTROLLERS as usize);
        assert_eq!(
            capped.first().and_then(|c| c.id.as_deref()),
            Some("bootstrap/boot-drivers:xhci-00")
        );
    }

    fn assert_xhci_stream_parameters(stream_parameters: &fdiagnostics::StreamParameters) {
        assert_eq!(stream_parameters.stream_mode, Some(fdiagnostics::StreamMode::Snapshot));
        assert_eq!(stream_parameters.data_type, Some(fdiagnostics::DataType::Inspect));
        assert_eq!(
            stream_parameters.client_selector_configuration,
            Some(fdiagnostics::ClientSelectorConfiguration::Selectors(vec![
                fdiagnostics::SelectorArgument::RawSelector(XHCI_INSPECT_SELECTOR.to_string()),
            ]))
        );
        assert_eq!(
            stream_parameters
                .performance_configuration
                .as_ref()
                .and_then(|p| p.batch_retrieval_timeout_seconds),
            Some(XHCI_BATCH_RETRIEVAL_TIMEOUT_SECONDS)
        );
        assert_eq!(
            stream_parameters
                .performance_configuration
                .as_ref()
                .and_then(|p| p.max_aggregate_content_size_bytes),
            None
        );
    }

    fn spawn_fake_xhci_archive(
        json_payload: &'static str,
    ) -> (fdiagnostics::ArchiveAccessorProxy, fasync::Task<()>) {
        let (proxy, mut stream) = create_proxy_and_stream::<fdiagnostics::ArchiveAccessorMarker>();
        let task = fasync::Task::local(async move {
            while let Some(Ok(req)) = stream.next().await {
                if let fdiagnostics::ArchiveAccessorRequest::StreamDiagnostics {
                    stream_parameters,
                    result_stream,
                    ..
                } = req
                {
                    assert_xhci_stream_parameters(&stream_parameters);
                    let mut iter_stream = result_stream.into_stream();
                    let mut sent = false;
                    while let Some(Ok(iter_req)) = iter_stream.next().await {
                        match iter_req {
                            fdiagnostics::BatchIteratorRequest::WaitForReady { responder } => {
                                let _ = responder.send();
                            }
                            fdiagnostics::BatchIteratorRequest::GetNext { responder } => {
                                if sent {
                                    let _ = responder.send(Ok(Vec::new()));
                                    continue;
                                }
                                sent = true;
                                let bytes = json_payload.as_bytes();
                                let Ok(vmo) = zx::Vmo::create(bytes.len() as u64) else {
                                    return;
                                };
                                if vmo.write(bytes, 0).is_err() {
                                    return;
                                }
                                let buf =
                                    fidl_fuchsia_mem::Buffer { vmo, size: bytes.len() as u64 };
                                let _ = responder
                                    .send(Ok(vec![fdiagnostics::FormattedContent::Json(buf)]));
                            }
                            fdiagnostics::BatchIteratorRequest::_UnknownMethod { .. } => {}
                        }
                    }
                }
            }
        });
        (proxy, task)
    }

    #[fuchsia::test]
    async fn test_fetch_xhci_controllers_valid_closed_and_error_snapshots() {
        let valid_json = r#"[{
            "moniker": "bootstrap/boot-drivers:xhci",
            "version": 1,
            "data_source": "Inspect",
            "metadata": { "component_url": "fuchsia-boot:///xhci", "name": "xhci", "timestamp": 0 },
            "payload": {
                "root": {
                    "usb-xhci": {
                        "hci_version": 272,
                        "max_ports": 4,
                        "max_device_slots": 32,
                        "Device 1": { "Vendor ID": "18d1", "Product ID": "4ee7" }
                    }
                }
            }
        }]"#;
        let (valid_proxy, _valid_task) = spawn_fake_xhci_archive(valid_json);
        let parsed = fetch_xhci_controllers_with_archive(Some(valid_proxy)).await;
        assert_eq!(
            parsed,
            vec![xhci_controller(
                "bootstrap/boot-drivers:xhci",
                usb_policy::XhciHealth {
                    status: Some(usb_policy::FunctionStatus::Connected),
                    hci_version: Some(0x0110),
                    max_ports: Some(4),
                    max_device_slots: Some(32),
                    devices: Some(vec![usb_policy::HostDeviceInfo {
                        slot_id: Some(1),
                        vendor_id: Some(0x18d1),
                        product_id: Some(0x4ee7),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
            )]
        );

        // Closed ArchiveAccessor channel returns an empty vector cleanly.
        let (closed_proxy, server_end) =
            fidl::endpoints::create_proxy::<fdiagnostics::ArchiveAccessorMarker>();
        drop(server_end);
        assert!(fetch_xhci_controllers_with_archive(Some(closed_proxy)).await.is_empty());

        // Closed BatchIterator channel returns an empty vector cleanly.
        let (iter_drop_proxy, mut iter_drop_stream) =
            create_proxy_and_stream::<fdiagnostics::ArchiveAccessorMarker>();
        let _iter_drop_task = fasync::Task::local(async move {
            if let Some(Ok(fdiagnostics::ArchiveAccessorRequest::StreamDiagnostics {
                result_stream,
                ..
            })) = iter_drop_stream.next().await
            {
                drop(result_stream);
            }
        });
        assert!(fetch_xhci_controllers_with_archive(Some(iter_drop_proxy)).await.is_empty());

        // Snapshot with payload: None and metadata.errors logs and skips, returning empty alone or
        // returning valid sibling snapshots when present.
        let errored_only_json = r#"[{
            "moniker": "bootstrap/boot-drivers:broken",
            "version": 1,
            "data_source": "Inspect",
            "metadata": {
                "component_url": "fuchsia-boot:///xhci",
                "name": "xhci",
                "timestamp": 0,
                "errors": ["Timed out reading component"]
            },
            "payload": null
        }]"#;
        let (err_proxy, _err_task) = spawn_fake_xhci_archive(errored_only_json);
        assert!(fetch_xhci_controllers_with_archive(Some(err_proxy)).await.is_empty());

        let mixed_json = r#"[
            {
                "moniker": "bootstrap/boot-drivers:broken",
                "version": 1,
                "data_source": "Inspect",
                "metadata": {
                    "component_url": "fuchsia-boot:///xhci",
                    "name": "xhci",
                    "timestamp": 0,
                    "errors": ["Read error"]
                },
                "payload": null
            },
            {
                "moniker": "bootstrap/boot-drivers:healthy-a",
                "version": 1,
                "data_source": "Inspect",
                "metadata": { "component_url": "fuchsia-boot:///xhci", "name": "xhci", "timestamp": 0 },
                "payload": { "root": { "usb-xhci": { "hci_version": 256, "max_ports": 2 } } }
            },
            {
                "moniker": "bootstrap/boot-drivers:healthy-b",
                "version": 1,
                "data_source": "Inspect",
                "metadata": { "component_url": "fuchsia-boot:///xhci", "name": "xhci", "timestamp": 0 },
                "payload": {
                    "root": {
                        "usb-xhci": {
                            "hci_version": 272,
                            "max_ports": 4,
                            "Device 1": { "Vendor ID": "18d1", "Product ID": "4ee7" }
                        }
                    }
                }
            }
        ]"#;
        let (mixed_proxy, _mixed_task) = spawn_fake_xhci_archive(mixed_json);
        let mixed_controllers = fetch_xhci_controllers_with_archive(Some(mixed_proxy)).await;
        assert_eq!(mixed_controllers.len(), 2);
        assert_eq!(
            mixed_controllers.first().and_then(|c| c.id.as_deref()),
            Some("bootstrap/boot-drivers:healthy-b")
        );
        assert_eq!(
            mixed_controllers.get(1).and_then(|c| c.id.as_deref()),
            Some("bootstrap/boot-drivers:healthy-a")
        );
    }

    #[fuchsia::test]
    fn test_fetch_xhci_controllers_timeout_returns_empty() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let (proxy, mut stream) = create_proxy_and_stream::<fdiagnostics::ArchiveAccessorMarker>();
        let (parked_tx, mut parked_rx) = fmpsc::unbounded();
        let _archive_task = fasync::Task::local(async move {
            if let Some(Ok(fdiagnostics::ArchiveAccessorRequest::StreamDiagnostics {
                stream_parameters,
                result_stream,
                ..
            })) = stream.next().await
            {
                assert_xhci_stream_parameters(&stream_parameters);
                let mut iter_stream = result_stream.into_stream();
                while let Some(Ok(req)) = iter_stream.next().await {
                    if let fdiagnostics::BatchIteratorRequest::GetNext { responder } = req {
                        let _ = parked_tx.unbounded_send(responder);
                    }
                }
            }
        });

        let mut fetch_fut = Box::pin(fetch_xhci_controllers_with_archive(Some(proxy)));
        assert!(exec.run_until_stalled(&mut fetch_fut).is_pending());
        let _parked_responder = match exec.run_until_stalled(&mut parked_rx.next()) {
            Poll::Ready(Some(r)) => r,
            other => panic!("expected parked GetNext responder, got {other:?}"),
        };

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(
            INSPECT_SNAPSHOT_TIMEOUT.into_nanos() - 1,
        ));
        assert!(!exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut fetch_fut).is_pending());

        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(
            INSPECT_SNAPSHOT_TIMEOUT.into_nanos(),
        ));
        assert!(exec.wake_expired_timers());
        assert_eq!(exec.run_until_stalled(&mut fetch_fut), Poll::Ready(Vec::new()));
    }

    fn test_peripheral_device_desc() -> peripheral::DeviceDescriptor {
        peripheral::DeviceDescriptor {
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
        }
    }

    #[fuchsia::test]
    async fn test_health_report_host_role_omits_peripheral_and_includes_xhci() {
        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        // Even if a stale peripheral controller is momentarily still present during role swap,
        // Host role omits peripheral-only fields and avoids querying peripheral configuration.
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::Configured,
            9,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state);
        shared_state.policy_inspect().record_role_if_changed(DataRole::Host);

        let fake_xhci = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            hci_version: Some(0x0110),
            max_ports: Some(2),
            max_device_slots: Some(32),
            devices: Some(vec![usb_policy::HostDeviceInfo {
                slot_id: Some(1),
                vendor_id: Some(0x18d1),
                product_id: Some(0x4ee7),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let expected = fake_xhci.clone();

        let report = build_health_report_with_deps(
            &shared_state,
            || async move { vec![xhci_controller("bootstrap/boot-drivers:xhci", fake_xhci)] },
            || async { panic!("get_configuration must not be called in Host role") },
        )
        .await;
        assert_eq!(single_port(&report).and_then(|p| p.data_role), Some(DataRole::Host));
        assert_eq!(
            single_port(&report).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Connected)
        );
        assert_eq!(peripheral_health(&report), None);
        assert_eq!(
            xhci_controllers(&report),
            vec![(Some("bootstrap/boot-drivers:xhci"), &expected)]
        );

        let unbound_report =
            build_health_report_with_xhci(&shared_state, || async { Vec::new() }).await;
        assert_eq!(single_port(&unbound_report).and_then(|p| p.data_role), Some(DataRole::Host));
        assert_eq!(
            single_port(&unbound_report).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Connected)
        );
        assert_eq!(unbound_report.controllers, None);
    }

    #[fuchsia::test]
    async fn test_health_report_none_role_without_controller_omits_peripheral_errors() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_role_if_changed(DataRole::None);

        let report = build_health_report_with_deps(
            &shared_state,
            || async { Vec::new() },
            || async { panic!("get_configuration must not be called in unbound None role") },
        )
        .await;
        assert_eq!(single_port(&report).and_then(|p| p.data_role), Some(DataRole::None));
        assert_eq!(
            single_port(&report).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Disconnected)
        );
        assert_eq!(report.controllers, None);

        let fake_xhci = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            hci_version: Some(0x0110),
            ..Default::default()
        };
        let expected = fake_xhci.clone();
        let report_with_xhci = build_health_report_with_xhci(&shared_state, || async move {
            vec![xhci_controller("bootstrap/boot-drivers:xhci", fake_xhci)]
        })
        .await;
        assert_eq!(single_port(&report_with_xhci).and_then(|p| p.data_role), Some(DataRole::None));
        assert_eq!(
            single_port(&report_with_xhci).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Disconnected)
        );
        assert_eq!(peripheral_health(&report_with_xhci), None);
        assert_eq!(
            xhci_controllers(&report_with_xhci),
            vec![(Some("bootstrap/boot-drivers:xhci"), &expected)]
        );
    }

    #[fuchsia::test]
    async fn test_health_report_none_role_with_bound_controller_skips_xhci() {
        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::NotAttached,
            0,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state);
        shared_state.policy_inspect().record_role_if_changed(DataRole::None);

        let configs = vec![vec![peripheral::FunctionDescriptor {
            interface_class: 255,
            interface_subclass: 0x42,
            interface_protocol: 0x01,
        }]];
        let report = build_health_report_with_deps(
            &shared_state,
            || async { panic!("fetch_xhci must not be called when controller is bound") },
            || async move { Ok((test_peripheral_device_desc(), configs)) },
        )
        .await;
        assert_eq!(single_port(&report).and_then(|p| p.data_role), Some(DataRole::None));
        assert_eq!(
            single_port(&report).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Disconnected)
        );
        assert_eq!(
            peripheral_health(&report).and_then(|p| p.state),
            Some(DeviceState::NotAttached)
        );
        assert_eq!(peripheral_health(&report).and_then(|p| p.address), Some(0));
        assert_eq!(
            peripheral_health(&report).and_then(|p| p.adb.as_ref()).and_then(|a| a.status),
            Some(usb_policy::FunctionStatus::Disconnected)
        );
        assert!(xhci_controllers(&report).is_empty());
    }

    #[fuchsia::test]
    async fn test_health_report_host_only_and_dual_controller_without_role_service() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let fake_xhci_a = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            hci_version: Some(0x0100),
            max_ports: Some(4),
            ..Default::default()
        };
        let fake_xhci_b = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            hci_version: Some(0x0110),
            max_ports: Some(2),
            ..Default::default()
        };
        let expected_a = fake_xhci_a.clone();
        let expected_b = fake_xhci_b.clone();

        // Host-only fallback with multiple xHCI controllers: UNAVAILABLE and TIMED_OUT omit
        // peripheral health and keep all xHCI controllers.
        for status in [zx::Status::UNAVAILABLE, zx::Status::TIMED_OUT] {
            let xhci_a = expected_a.clone();
            let xhci_b = expected_b.clone();
            let host_only_report = build_health_report_with_deps(
                &shared_state,
                || async move {
                    vec![
                        xhci_controller("bootstrap/boot-drivers:xhci-0", xhci_a),
                        xhci_controller("bootstrap/boot-drivers:xhci-1", xhci_b),
                    ]
                },
                || async move { Err(status) },
            )
            .await;
            assert_eq!(host_only_report.ports, None);
            assert_eq!(peripheral_health(&host_only_report), None);
            assert_eq!(
                xhci_controllers(&host_only_report),
                vec![
                    (Some("bootstrap/boot-drivers:xhci-0"), &expected_a),
                    (Some("bootstrap/boot-drivers:xhci-1"), &expected_b),
                ]
            );
        }

        // Dual-controller board where usb-peripheral is bound but unconfigured (BAD_STATE) or
        // failing (INTERNAL): preserve peripheral FunctionStatus::Error alongside xHCI.
        for status in [zx::Status::BAD_STATE, zx::Status::INTERNAL] {
            let dual_err_xhci = expected_a.clone();
            let err_report =
                build_health_report_with_deps(
                    &shared_state,
                    || async move {
                        vec![xhci_controller("bootstrap/boot-drivers:xhci", dual_err_xhci)]
                    },
                    || async move { Err(status) },
                )
                .await;
            assert_eq!(err_report.ports, None);
            assert_eq!(
                peripheral_health(&err_report).and_then(|p| p.adb.as_ref()).and_then(|a| a.status),
                Some(usb_policy::FunctionStatus::Error)
            );
            assert_eq!(
                peripheral_health(&err_report)
                    .and_then(|p| p.cdc_ethernet.as_ref())
                    .and_then(|c| c.status),
                Some(usb_policy::FunctionStatus::Error)
            );
            assert_eq!(
                peripheral_health(&err_report)
                    .and_then(|p| p.vsock.as_ref())
                    .and_then(|v| v.status),
                Some(usb_policy::FunctionStatus::Error)
            );
            assert_eq!(
                xhci_controllers(&err_report),
                vec![(Some("bootstrap/boot-drivers:xhci"), &expected_a)]
            );
        }

        // Dual-controller board (e.g. VIM3 with dwc2 + usb-peripheral + xhci and no RoleService):
        // xhci present and peripheral config succeeds -> preserve both peripheral health and xhci.
        let dual_xhci = expected_a.clone();
        let configs = vec![vec![peripheral::FunctionDescriptor {
            interface_class: 255,
            interface_subclass: 0x42,
            interface_protocol: 0x01,
        }]];
        let dual_report = build_health_report_with_deps(
            &shared_state,
            || async move { vec![xhci_controller("bootstrap/boot-drivers:xhci", dual_xhci)] },
            || async move { Ok((test_peripheral_device_desc(), configs)) },
        )
        .await;
        assert_eq!(dual_report.ports, None);
        assert!(peripheral_health(&dual_report).is_some());
        assert_eq!(peripheral_health(&dual_report).and_then(|p| p.state), None);
        assert_eq!(peripheral_health(&dual_report).and_then(|p| p.address), None);
        assert_eq!(
            peripheral_health(&dual_report).and_then(|p| p.adb.as_ref()).and_then(|a| a.status),
            Some(usb_policy::FunctionStatus::Disconnected)
        );
        assert_eq!(
            peripheral_health(&dual_report)
                .and_then(|p| p.cdc_ethernet.as_ref())
                .and_then(|c| c.status),
            Some(usb_policy::FunctionStatus::Disabled)
        );
        assert_eq!(
            peripheral_health(&dual_report).and_then(|p| p.vsock.as_ref()).and_then(|v| v.status),
            Some(usb_policy::FunctionStatus::Disabled)
        );
        assert_eq!(
            xhci_controllers(&dual_report),
            vec![(Some("bootstrap/boot-drivers:xhci"), &expected_a)]
        );
    }

    #[fuchsia::test]
    async fn test_health_report_unknown_role_supports_host_only_and_dual_paths() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_role_if_changed(DataRole::unknown());

        let fake_xhci = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            hci_version: Some(0x0110),
            ..Default::default()
        };
        let expected_xhci = fake_xhci.clone();

        let fallback_report = build_health_report_with_deps(
            &shared_state,
            || async move { vec![xhci_controller("bootstrap/boot-drivers:xhci", fake_xhci)] },
            || async { Err(zx::Status::UNAVAILABLE) },
        )
        .await;
        assert_eq!(
            single_port(&fallback_report).and_then(|p| p.data_role),
            Some(DataRole::unknown())
        );
        assert_eq!(single_port(&fallback_report).and_then(|p| p.cable_status), None);
        assert_eq!(peripheral_health(&fallback_report), None);
        assert_eq!(
            xhci_controllers(&fallback_report),
            vec![(Some("bootstrap/boot-drivers:xhci"), &expected_xhci)]
        );

        let configs = vec![vec![peripheral::FunctionDescriptor {
            interface_class: 255,
            interface_subclass: 0x42,
            interface_protocol: 0x01,
        }]];
        let dual_xhci = expected_xhci.clone();
        let dual_report = build_health_report_with_deps(
            &shared_state,
            || async move { vec![xhci_controller("bootstrap/boot-drivers:xhci", dual_xhci)] },
            || async move { Ok((test_peripheral_device_desc(), configs)) },
        )
        .await;
        assert_eq!(single_port(&dual_report).and_then(|p| p.data_role), Some(DataRole::unknown()));
        assert!(peripheral_health(&dual_report).and_then(|p| p.adb.as_ref()).is_some());
        assert_eq!(
            xhci_controllers(&dual_report),
            vec![(Some("bootstrap/boot-drivers:xhci"), &expected_xhci)]
        );
    }

    #[fuchsia::test]
    async fn test_health_report_concurrent_role_transitions_during_fetch() {
        // 1. Concurrent transition to Host while fetch_xhci returns empty discards peripheral errors.
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let state_for_xhci = shared_state.clone();
        let report_host = build_health_report_with_deps(
            &shared_state,
            move || async move {
                state_for_xhci.policy_inspect().record_role_if_changed(DataRole::Host);
                Vec::new()
            },
            || async { Err(zx::Status::UNAVAILABLE) },
        )
        .await;
        assert_eq!(single_port(&report_host).and_then(|p| p.data_role), Some(DataRole::Host));
        assert_eq!(
            single_port(&report_host).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Connected)
        );
        assert_eq!(report_host.controllers, None);

        // 2. Concurrent transition to unbound None while fetch_xhci returns empty discards errors.
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let state_for_xhci = shared_state.clone();
        let report_none = build_health_report_with_deps(
            &shared_state,
            move || async move {
                state_for_xhci.policy_inspect().record_role_if_changed(DataRole::None);
                Vec::new()
            },
            || async { Err(zx::Status::UNAVAILABLE) },
        )
        .await;
        assert_eq!(single_port(&report_none).and_then(|p| p.data_role), Some(DataRole::None));
        assert_eq!(
            single_port(&report_none).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Disconnected)
        );
        assert_eq!(report_none.controllers, None);

        // 3. Concurrent transition to Device clears xhci controllers and keeps peripheral health.
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let state_for_xhci = shared_state.clone();
        let report_device = build_health_report_with_deps(
            &shared_state,
            move || async move {
                state_for_xhci.policy_inspect().record_role_if_changed(DataRole::Device);
                vec![xhci_controller(
                    "bootstrap/boot-drivers:xhci",
                    usb_policy::XhciHealth {
                        status: Some(usb_policy::FunctionStatus::Connected),
                        ..Default::default()
                    },
                )]
            },
            || async { Err(zx::Status::UNAVAILABLE) },
        )
        .await;
        assert_eq!(single_port(&report_device).and_then(|p| p.data_role), Some(DataRole::Device));
        assert!(xhci_controllers(&report_device).is_empty());
        assert_eq!(
            peripheral_health(&report_device).and_then(|p| p.adb.as_ref()).and_then(|a| a.status),
            Some(usb_policy::FunctionStatus::Error)
        );
    }

    #[fuchsia::test]
    async fn test_health_report_device_role_skips_xhci_and_clear_restore() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_role_if_changed(DataRole::Device);
        assert_eq!(shared_state.policy_inspect().active_role(), Some(DataRole::Device));

        // Even while no peripheral controller is bound yet in Device role, fetch_xhci is skipped
        // and peripheral health remains populated instead of collapsing to a host-only view.
        let transient_report = build_health_report_with_deps(
            &shared_state,
            || async { panic!("fetch_xhci must not be called in Device role") },
            || async { Err(zx::Status::UNAVAILABLE) },
        )
        .await;
        assert_eq!(
            single_port(&transient_report).and_then(|p| p.data_role),
            Some(DataRole::Device)
        );
        assert!(xhci_controllers(&transient_report).is_empty());
        assert!(peripheral_health(&transient_report).and_then(|p| p.adb.as_ref()).is_some());

        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_state = Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::Configured,
            12,
            &fuchsia_inspect::Node::default(),
        ));
        shared_state.set_controller(controller_state);

        let report = build_health_report_with_deps(
            &shared_state,
            || async { panic!("fetch_xhci must not be called when controller is bound") },
            || async { Err(zx::Status::UNAVAILABLE) },
        )
        .await;
        assert_eq!(single_port(&report).and_then(|p| p.data_role), Some(DataRole::Device));
        assert_eq!(
            single_port(&report).and_then(|p| p.cable_status),
            Some(usb_policy::CableStatus::Connected)
        );
        assert_eq!(peripheral_health(&report).and_then(|p| p.state), Some(DeviceState::Configured));
        assert_eq!(peripheral_health(&report).and_then(|p| p.address), Some(12));
        assert!(peripheral_health(&report).and_then(|p| p.adb.as_ref()).is_some());
        assert!(peripheral_health(&report).and_then(|p| p.cdc_ethernet.as_ref()).is_some());
        assert!(peripheral_health(&report).and_then(|p| p.vsock.as_ref()).is_some());
        assert!(xhci_controllers(&report).is_empty());

        shared_state.policy_inspect().clear_active_role();
        assert_eq!(shared_state.policy_inspect().active_role(), None);
        // Reconnecting with the same role restores active_role on the fast path.
        shared_state.policy_inspect().record_role_if_changed(DataRole::Device);
        assert_eq!(shared_state.policy_inspect().active_role(), Some(DataRole::Device));
    }

    fn test_device_descriptor() -> peripheral::DeviceDescriptor {
        peripheral::DeviceDescriptor {
            bcd_usb: 0x0200,
            b_device_class: 0,
            b_device_sub_class: 0,
            b_device_protocol: 0,
            b_max_packet_size0: 64,
            id_vendor: 0x18d1,
            id_product: 0xa020,
            bcd_device: 0x0100,
            manufacturer: "Google Inc.".to_string(),
            product: "CDC Ethernet".to_string(),
            serial: "SER-HW-999".to_string(),
            b_num_configurations: 1,
        }
    }

    #[fuchsia::test]
    async fn test_empty_configuration_only_clears_functions() -> Result<(), anyhow::Error> {
        let (periph_proxy, mut periph_stream) =
            create_proxy_and_stream::<peripheral::DeviceMarker>();
        let events: Arc<std::sync::Mutex<Vec<&'static str>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_for_mock = events.clone();

        let scope = fasync::Scope::new();
        let _mock_periph = scope.spawn_local(async move {
            while let Some(Ok(req)) = periph_stream.next().await {
                match req {
                    peripheral::DeviceRequest::ClearFunctions { responder } => {
                        events_for_mock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("clear_functions");
                        let _ = responder.send();
                    }
                    peripheral::DeviceRequest::SetConfiguration { responder, .. } => {
                        events_for_mock
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("set_configuration");
                        let _ = responder.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });

        handle_set_configuration_with_device(
            test_device_descriptor(),
            Vec::new(),
            "SER-BOOT".to_string(),
            || async { Ok(periph_proxy) },
        )
        .await
        .map_err(|s| format_err!("empty handle_set_configuration failed: {s}"))?;

        assert_eq!(*events.lock().unwrap_or_else(|e| e.into_inner()), vec!["clear_functions"]);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_set_configuration_rejects_empty_inner_function_list() {
        let res = handle_set_configuration_with_device(
            test_device_descriptor(),
            vec![Vec::new()],
            "SER-BOOT".to_string(),
            || async { panic!("connect_device must not be called for invalid config") },
        )
        .await;
        assert_eq!(res, Err(zx::Status::INVALID_ARGS));
    }

    #[fuchsia::test]
    async fn test_set_configuration_fills_serial_and_config_count() -> Result<(), anyhow::Error> {
        let (periph_proxy, mut periph_stream) =
            create_proxy_and_stream::<peripheral::DeviceMarker>();
        let recorded: Arc<std::sync::Mutex<Option<(peripheral::DeviceDescriptor, usize)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let recorded_for_mock = recorded.clone();

        let scope = fasync::Scope::new();
        let _mock_periph = scope.spawn_local(async move {
            while let Some(Ok(req)) = periph_stream.next().await {
                match req {
                    peripheral::DeviceRequest::ClearFunctions { responder } => {
                        let _ = responder.send();
                    }
                    peripheral::DeviceRequest::SetConfiguration {
                        device_desc,
                        config_descriptors,
                        responder,
                    } => {
                        *recorded_for_mock.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((device_desc, config_descriptors.len()));
                        let _ = responder.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });

        let mut req_desc = test_device_descriptor();
        req_desc.serial.clear();
        req_desc.b_num_configurations = 0;
        let cdc_fn = peripheral::FunctionDescriptor {
            interface_class: USB_CLASS_COMMUNICATIONS,
            interface_subclass: 0x06,
            interface_protocol: 0x00,
        };
        handle_set_configuration_with_device(
            req_desc,
            vec![vec![cdc_fn]],
            "SER-BOOT".to_string(),
            || async { Ok(periph_proxy) },
        )
        .await
        .map_err(|s| format_err!("handle_set_configuration failed: {s}"))?;

        let (sent_desc, sent_cfgs) = recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| format_err!("peripheral SetConfiguration was not called"))?;
        assert_eq!(sent_cfgs, 1);
        assert_eq!(sent_desc.serial, "SER-BOOT");
        assert_eq!(sent_desc.b_num_configurations, 1);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_health_report_empty_configuration_marks_functions_disabled() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let mut unconfigured_desc = test_device_descriptor();
        unconfigured_desc.id_product = 0;
        unconfigured_desc.product.clear();
        unconfigured_desc.b_num_configurations = 0;

        let report = build_health_report_with_deps(
            &shared_state,
            || async { Vec::new() },
            || async move { Ok((unconfigured_desc, Vec::new())) },
        )
        .await;
        assert_eq!(
            peripheral_health(&report).and_then(|p| p.adb.as_ref()).and_then(|h| h.status),
            Some(usb_policy::FunctionStatus::Disabled)
        );
        assert_eq!(
            peripheral_health(&report).and_then(|p| p.cdc_ethernet.as_ref()).and_then(|h| h.status),
            Some(usb_policy::FunctionStatus::Disabled)
        );
        assert_eq!(
            peripheral_health(&report).and_then(|p| p.vsock.as_ref()).and_then(|h| h.status),
            Some(usb_policy::FunctionStatus::Disabled)
        );
    }

    #[fuchsia::test]
    fn test_monitor_multi_port_role_instances_concurrent() -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new();
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let (instance_tx, instance_rx) =
            fmpsc::unbounded::<Result<fpolicy::RoleServiceProxy, Error>>();
        let (idle_tx, idle_rx) = futures::channel::oneshot::channel::<()>();

        let (svc_usbc, mut rx_usbc, _task_usbc) = make_role_service("hash_usbc")?;
        let (svc_usba, mut rx_usba, _task_usba) = make_role_service("hash_usba")?;

        let inspect_clone = policy_inspect.clone();
        let discovery_task = fasync::Task::local(async move {
            monitor_role_instance_stream(instance_rx, idle_rx, &inspect_clone).await
        });

        instance_tx.unbounded_send(Ok(svc_usbc))?;
        let _ = idle_tx.send(());
        // Even arriving after IDLE, a second port ("usb-a") must run concurrently with "usb-c".
        instance_tx.unbounded_send(Ok(svc_usba))?;

        let (stream_usbc, parked_usbc, stream_usba, parked_usba) =
            exec.run_singlethreaded(async {
                let (stream_usbc, parked_usbc) = accept_and_park_role_watcher(
                    &mut rx_usbc,
                    &fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Device),
                        port_id: Some("usb-c".to_string()),
                        ..Default::default()
                    },
                )
                .await?;
                let (stream_usba, parked_usba) = accept_and_park_role_watcher(
                    &mut rx_usba,
                    &fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Host),
                        port_id: Some("usb-a".to_string()),
                        fixed_role: Some(true),
                        ..Default::default()
                    },
                )
                .await?;

                assert_eq!(
                    policy_inspect.active_ports(),
                    vec![
                        controller::ActiveRolePort {
                            port_id: Some("usb-a".to_string()),
                            data_role: DataRole::Host,
                            fixed_role: true,
                        },
                        controller::ActiveRolePort {
                            port_id: Some("usb-c".to_string()),
                            data_role: DataRole::Device,
                            fixed_role: false,
                        },
                    ]
                );
                assert_data_tree!(inspector, root: {
                    policy_state: contains {
                        current_role: "MultiPort",
                        ports: {
                            "usb-a": "Host",
                            "usb-c": "Device",
                        }
                    }
                });
                Ok::<_, Error>((stream_usbc, parked_usbc, stream_usba, parked_usba))
            })?;

        drop((parked_usbc, stream_usbc, parked_usba, stream_usba, instance_tx));
        let outcome = exec.run_singlethreaded(discovery_task);
        assert!(outcome.result.is_ok());
        assert!(policy_inspect.active_ports().is_empty());
        Ok(())
    }

    #[fuchsia::test]
    fn test_monitor_multi_port_per_port_supersession() -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new();
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let (instance_tx, instance_rx) =
            fmpsc::unbounded::<Result<fpolicy::RoleServiceProxy, Error>>();
        let (idle_tx, idle_rx) = futures::channel::oneshot::channel::<()>();

        let (svc_usbc, mut rx_usbc, _task_usbc) = make_role_service("hash_usbc")?;
        let (svc_usba, mut rx_usba, _task_usba) = make_role_service("hash_usba")?;
        let (svc_usbc_v2, mut rx_usbc_v2, _task_usbc_v2) = make_role_service("hash_usbc_v2")?;

        let inspect_clone = policy_inspect.clone();
        let discovery_task = fasync::Task::local(async move {
            monitor_role_instance_stream(instance_rx, idle_rx, &inspect_clone).await
        });

        instance_tx.unbounded_send(Ok(svc_usbc))?;
        let _ = idle_tx.send(());
        instance_tx.unbounded_send(Ok(svc_usba))?;

        let (mut stream_usbc, parked_usbc, stream_usba, parked_usba) =
            exec.run_singlethreaded(async {
                let (stream_usbc, parked_usbc) = accept_and_park_role_watcher(
                    &mut rx_usbc,
                    &fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Device),
                        port_id: Some("usb-c".to_string()),
                        ..Default::default()
                    },
                )
                .await?;
                let (stream_usba, parked_usba) = accept_and_park_role_watcher(
                    &mut rx_usba,
                    &fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Host),
                        port_id: Some("usb-a".to_string()),
                        fixed_role: Some(true),
                        ..Default::default()
                    },
                )
                .await?;
                Ok::<_, Error>((stream_usbc, parked_usbc, stream_usba, parked_usba))
            })?;

        // Superseding "usb-c" closes old usb-c stream without disturbing "usb-a".
        instance_tx.unbounded_send(Ok(svc_usbc_v2))?;
        let (stream_usbc_v2, parked_usbc_v2) = exec.run_singlethreaded(async {
            let (stream_v2, parked_v2) = accept_and_park_role_watcher(
                &mut rx_usbc_v2,
                &fpolicy::RoleUpdate {
                    data_role: Some(DataRole::None),
                    port_id: Some("usb-c".to_string()),
                    ..Default::default()
                },
            )
            .await?;
            assert!(stream_usbc.next().await.is_none());
            drop(parked_usbc);
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "MultiPort",
                    ports: {
                        "usb-a": "Host",
                        "usb-c": "None",
                    }
                }
            });
            Ok::<_, Error>((stream_v2, parked_v2))
        })?;

        drop((parked_usbc_v2, stream_usbc_v2, parked_usba, stream_usba, instance_tx));
        let outcome = exec.run_singlethreaded(discovery_task);
        assert!(outcome.result.is_ok());
        assert!(policy_inspect.active_ports().is_empty());
        Ok(())
    }

    #[fuchsia::test]
    fn test_monitor_multi_port_falls_back_to_single_port_on_disconnect() -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new();
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let (instance_tx, instance_rx) =
            fmpsc::unbounded::<Result<fpolicy::RoleServiceProxy, Error>>();
        let (idle_tx, idle_rx) = futures::channel::oneshot::channel::<()>();

        let (svc_usbc, mut rx_usbc, _task_usbc) = make_role_service("hash_usbc")?;
        let (svc_usba, mut rx_usba, _task_usba) = make_role_service("hash_usba")?;

        let inspect_clone = policy_inspect.clone();
        let discovery_task = fasync::Task::local(async move {
            monitor_role_instance_stream(instance_rx, idle_rx, &inspect_clone).await
        });

        instance_tx.unbounded_send(Ok(svc_usbc))?;
        let _ = idle_tx.send(());
        instance_tx.unbounded_send(Ok(svc_usba))?;

        let (stream_usbc, parked_usbc, mut stream_usba, parked_usba) =
            exec.run_singlethreaded(async {
                let (stream_usbc, parked_usbc) = accept_and_park_role_watcher(
                    &mut rx_usbc,
                    &fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Device),
                        port_id: Some("usb-c".to_string()),
                        ..Default::default()
                    },
                )
                .await?;
                let (stream_usba, parked_usba) = accept_and_park_role_watcher(
                    &mut rx_usba,
                    &fpolicy::RoleUpdate {
                        data_role: Some(DataRole::Host),
                        port_id: Some("usb-a".to_string()),
                        fixed_role: Some(true),
                        ..Default::default()
                    },
                )
                .await?;
                Ok::<_, Error>((stream_usbc, parked_usbc, stream_usba, parked_usba))
            })?;

        // Closing usb-c leaves usb-a active and restores single-port current_role reporting.
        drop(parked_usbc);
        drop(stream_usbc);
        exec.run_singlethreaded(async {
            // Confirm usb-a is still alive by driving a role transition on it.
            parked_usba.send(Ok(&fpolicy::RoleUpdate {
                data_role: Some(DataRole::None),
                port_id: Some("usb-a".to_string()),
                ..Default::default()
            }))?;
            let parked_usba_2 = match stream_usba.next().await {
                Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder })) => responder,
                other => return Err(format_err!("expected next WatchRole on usb-a: {other:?}")),
            };
            assert_data_tree!(inspector, root: {
                policy_state: contains {
                    current_role: "None",
                    ports: {
                        "usb-a": "None",
                    }
                }
            });
            drop(parked_usba_2);
            drop(stream_usba);
            Ok::<_, Error>(())
        })?;

        drop(instance_tx);
        let outcome = exec.run_singlethreaded(discovery_task);
        assert!(outcome.result.is_ok());
        assert!(policy_inspect.active_ports().is_empty());
        Ok(())
    }

    fn test_multi_port_xhci() -> usb_policy::XhciHealth {
        usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            hci_version: Some(0x0110),
            max_ports: Some(3),
            ..Default::default()
        }
    }

    fn test_adb_configs() -> Vec<Vec<peripheral::FunctionDescriptor>> {
        vec![vec![peripheral::FunctionDescriptor {
            interface_class: 255,
            interface_subclass: 0x42,
            interface_protocol: 0x01,
        }]]
    }

    #[fuchsia::test]
    async fn test_health_report_multi_port_plugged_in_correlates_one_to_one() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_port_role(
            1,
            Some("usb-c".to_string()),
            DataRole::Device,
            false,
            None,
        );
        shared_state.policy_inspect().record_port_role(
            2,
            Some("usb-a".to_string()),
            DataRole::Host,
            true,
            None,
        );
        let (controller_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        shared_state.set_controller(Arc::new(controller::ControllerState::new(
            controller_proxy,
            DeviceState::Configured,
            29,
            &fuchsia_inspect::Node::default(),
        )));

        let fake_xhci = test_multi_port_xhci();
        let xhci_clone = fake_xhci.clone();
        let configs = test_adb_configs();
        let report =
            build_health_report_with_deps(
                &shared_state,
                || async move {
                    vec![xhci_controller("bootstrap/boot-drivers:usb-ff500000", xhci_clone)]
                },
                || async move { Ok((test_peripheral_device_desc(), configs)) },
            )
            .await;

        let Some([port_a, port_c]) = report.ports.as_deref() else {
            panic!("expected 2 ports, got {:?}", report.ports);
        };
        assert_eq!(port_a.id.as_deref(), Some("usb-a"));
        assert_eq!(port_a.data_role, Some(DataRole::Host));
        assert_eq!(port_a.cable_status, None);
        assert_eq!(
            port_a.active_controller_id.as_deref(),
            Some("bootstrap/boot-drivers:usb-ff500000")
        );
        assert_eq!(port_c.id.as_deref(), Some("usb-c"));
        assert_eq!(port_c.data_role, Some(DataRole::Device));
        assert_eq!(port_c.cable_status, Some(usb_policy::CableStatus::Connected));
        assert_eq!(port_c.active_controller_id.as_deref(), Some(PERIPHERAL_CONTROLLER_ID));
        assert_eq!(peripheral_health(&report).and_then(|p| p.state), Some(DeviceState::Configured));
        assert_eq!(peripheral_health(&report).and_then(|p| p.address), Some(29));
        assert_eq!(
            xhci_controllers(&report),
            vec![(Some("bootstrap/boot-drivers:usb-ff500000"), &fake_xhci)]
        );
    }

    #[fuchsia::test]
    async fn test_health_report_multi_port_unplugged_with_controller_correlates_peripheral() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_port_role(
            1,
            Some("usb-c".to_string()),
            DataRole::None,
            false,
            None,
        );
        shared_state.policy_inspect().record_port_role(
            2,
            Some("usb-a".to_string()),
            DataRole::Host,
            true,
            None,
        );
        let (unplugged_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        shared_state.set_controller(Arc::new(controller::ControllerState::new(
            unplugged_proxy,
            DeviceState::NotAttached,
            0,
            &fuchsia_inspect::Node::default(),
        )));

        let fake_xhci = test_multi_port_xhci();
        let xhci_clone = fake_xhci.clone();
        let configs = test_adb_configs();
        let report =
            build_health_report_with_deps(
                &shared_state,
                || async move {
                    vec![xhci_controller("bootstrap/boot-drivers:usb-ff500000", xhci_clone)]
                },
                || async move { Ok((test_peripheral_device_desc(), configs)) },
            )
            .await;

        let Some([port_a, port_c]) = report.ports.as_deref() else {
            panic!("expected 2 ports, got {:?}", report.ports);
        };
        assert_eq!(port_a.id.as_deref(), Some("usb-a"));
        assert_eq!(
            port_a.active_controller_id.as_deref(),
            Some("bootstrap/boot-drivers:usb-ff500000")
        );
        assert_eq!(port_c.id.as_deref(), Some("usb-c"));
        assert_eq!(port_c.data_role, Some(DataRole::None));
        assert_eq!(port_c.cable_status, Some(usb_policy::CableStatus::Disconnected));
        assert_eq!(port_c.active_controller_id.as_deref(), Some(PERIPHERAL_CONTROLLER_ID));
        assert_eq!(
            peripheral_health(&report).and_then(|p| p.state),
            Some(DeviceState::NotAttached)
        );
    }

    #[fuchsia::test]
    async fn test_health_report_multi_port_unplugged_without_controller_omits_peripheral() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_port_role(
            1,
            Some("usb-c".to_string()),
            DataRole::None,
            false,
            None,
        );
        shared_state.policy_inspect().record_port_role(
            2,
            Some("usb-a".to_string()),
            DataRole::Host,
            true,
            None,
        );

        let fake_xhci = test_multi_port_xhci();
        let xhci_clone = fake_xhci.clone();
        let report =
            build_health_report_with_deps(
                &shared_state,
                || async move {
                    vec![xhci_controller("bootstrap/boot-drivers:usb-ff500000", xhci_clone)]
                },
                || async {
                    panic!(
                        "get_configuration must not be called when usb-c is None without controller"
                    )
                },
            )
            .await;

        let Some([_, port_c]) = report.ports.as_deref() else {
            panic!("expected 2 ports, got {:?}", report.ports);
        };
        assert_eq!(port_c.active_controller_id, None);
        assert_eq!(peripheral_health(&report), None);
        assert_eq!(
            xhci_controllers(&report),
            vec![(Some("bootstrap/boot-drivers:usb-ff500000"), &fake_xhci)]
        );
    }

    #[fuchsia::test]
    async fn test_health_report_multi_port_ambiguous_topology_leaves_controller_unset() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_port_role(
            1,
            Some("usb-c".to_string()),
            DataRole::Host,
            false,
            None,
        );
        shared_state.policy_inspect().record_port_role(
            2,
            Some("usb-a".to_string()),
            DataRole::Host,
            true,
            None,
        );

        let fake_xhci = test_multi_port_xhci();
        let xhci_a = fake_xhci.clone();
        let xhci_b = fake_xhci.clone();
        let report = build_health_report_with_deps(
            &shared_state,
            || async move {
                vec![
                    xhci_controller("bootstrap/boot-drivers:xhci-0", xhci_a),
                    xhci_controller("bootstrap/boot-drivers:xhci-1", xhci_b),
                ]
            },
            || async { Err(zx::Status::UNAVAILABLE) },
        )
        .await;

        let Some([port_a, port_c]) = report.ports.as_deref() else {
            panic!("expected 2 ports, got {:?}", report.ports);
        };
        assert_eq!(port_a.active_controller_id, None);
        assert_eq!(port_c.active_controller_id, None);
    }

    #[fuchsia::test]
    async fn test_stale_role_watcher_cannot_supersede_newer_watcher() -> anyhow::Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        // Newer watcher (id=2) registers "usb-c" as Device.
        let (cancel2_tx, mut cancel2_rx) = futures::channel::oneshot::channel();
        assert!(policy_inspect.record_port_role(
            2,
            Some("usb-c".to_string()),
            DataRole::Device,
            false,
            Some(cancel2_tx),
        ));

        // Stale watcher (id=1) tries to report "usb-c" as Host -> must be rejected without
        // overwriting the role or cancelling watcher 2.
        let (cancel1_tx, _cancel1_rx) = futures::channel::oneshot::channel();
        assert!(!policy_inspect.record_port_role(
            1,
            Some("usb-c".to_string()),
            DataRole::Host,
            false,
            Some(cancel1_tx),
        ));
        assert!(cancel2_rx.try_recv()?.is_none(), "newer watcher must not be cancelled");
        assert_eq!(
            policy_inspect.active_ports(),
            vec![controller::ActiveRolePort {
                port_id: Some("usb-c".to_string()),
                data_role: DataRole::Device,
                fixed_role: false,
            }]
        );

        // Even newer watcher (id=3) legitimately supersedes id=2 and cancels it.
        assert!(policy_inspect.record_port_role(
            3,
            Some("usb-c".to_string()),
            DataRole::Host,
            false,
            None,
        ));
        assert!(cancel2_rx.await.is_ok(), "superseded watcher 2 should be cancelled");
        assert_eq!(
            policy_inspect.active_ports(),
            vec![controller::ActiveRolePort {
                port_id: Some("usb-c".to_string()),
                data_role: DataRole::Host,
                fixed_role: false,
            }]
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_named_single_port_host_omits_stale_peripheral_controller() {
        let shared_state = Arc::new(UsbPolicySharedState::new());

        // Lingering peripheral controller while a named single "otg" port is in Host mode.
        let (ctrl_proxy, _ctrl_server) =
            fidl::endpoints::create_proxy::<fpolicy::ControllerMarker>();
        shared_state.set_controller(Arc::new(controller::ControllerState::new(
            ctrl_proxy,
            DeviceState::Configured,
            9,
            &fuchsia_inspect::Node::default(),
        )));
        shared_state.policy_inspect().record_port_role(
            1,
            Some("otg".to_string()),
            DataRole::Host,
            false,
            None,
        );

        let fake_xhci = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            max_ports: Some(2),
            ..Default::default()
        };
        let xhci_clone = fake_xhci.clone();
        let report = build_health_report_with_deps(
            &shared_state,
            || async move { vec![xhci_controller("bootstrap/boot-drivers:xhci", xhci_clone)] },
            || async {
                panic!("get_configuration must not be called when all named ports are Host")
            },
        )
        .await;

        assert_eq!(peripheral_health(&report), None);
        assert_eq!(
            xhci_controllers(&report),
            vec![(Some("bootstrap/boot-drivers:xhci"), &fake_xhci)]
        );
        let Some([port]) = report.ports.as_deref() else {
            panic!("expected 1 port, got {:?}", report.ports);
        };
        assert_eq!(port.id.as_deref(), Some("otg"));
        assert_eq!(port.data_role, Some(DataRole::Host));
        assert_eq!(port.active_controller_id.as_deref(), Some("bootstrap/boot-drivers:xhci"));
    }

    #[fuchsia::test]
    fn test_multi_port_no_resources_retries_while_other_port_active() -> anyhow::Result<()> {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(0));

        let inspector = fuchsia_inspect::Inspector::default();
        let policy_inspect = controller::PolicyInspect::new(inspector.root());

        let (svc_a, mut rx_a, _task_a) = make_role_service("port_a")?;
        let (svc_c, mut rx_c, _task_c) = make_role_service("port_c")?;

        let (instance_tx, instance_rx) =
            fmpsc::unbounded::<Result<fpolicy::RoleServiceProxy, Error>>();
        let (idle_tx, idle_rx) = futures::channel::oneshot::channel::<()>();
        instance_tx.unbounded_send(Ok(svc_a))?;
        instance_tx.unbounded_send(Ok(svc_c))?;
        let _ = idle_tx.send(());

        let mut monitor_fut =
            Box::pin(monitor_role_instance_stream(instance_rx, idle_rx, &policy_inspect));
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());

        // Accept usb-a (Host) and reject first usb-c connection with ZX_ERR_NO_RESOURCES.
        let mut stream_a = match exec.run_until_stalled(&mut rx_a.next()) {
            Poll::Ready(Some(s)) => s,
            _ => return Err(format_err!("expected stream_a")),
        };
        let stream_c1 = match exec.run_until_stalled(&mut rx_c.next()) {
            Poll::Ready(Some(s)) => s,
            _ => return Err(format_err!("expected stream_c1")),
        };
        stream_c1.control_handle().shutdown_with_epitaph(zx::Status::NO_RESOURCES);

        match exec.run_until_stalled(&mut stream_a.next()) {
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder }))) => {
                responder.send(Ok(&fpolicy::RoleUpdate {
                    data_role: Some(DataRole::Host),
                    port_id: Some("usb-a".to_string()),
                    ..Default::default()
                }))?;
            }
            _ => return Err(format_err!("expected WatchRole on usb-a")),
        }
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());
        // Keep usb-a parked on its second WatchRole.
        let _parked_a = match exec.run_until_stalled(&mut stream_a.next()) {
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder }))) => {
                responder
            }
            _ => return Err(format_err!("expected parked WatchRole on usb-a")),
        };

        assert_eq!(
            policy_inspect.active_ports(),
            vec![controller::ActiveRolePort {
                port_id: Some("usb-a".to_string()),
                data_role: DataRole::Host,
                fixed_role: false,
            }]
        );
        // No second usb-c connect attempt before backoff expires.
        assert!(exec.run_until_stalled(&mut rx_c.next()).is_pending());

        // Advance fake time past ROLE_RETRY_INITIAL_DELAY -> usb-c retries and recovers!
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(
            ROLE_RETRY_INITIAL_DELAY.into_nanos(),
        ));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());

        let mut stream_c2 = match exec.run_until_stalled(&mut rx_c.next()) {
            Poll::Ready(Some(s)) => s,
            _ => return Err(format_err!("expected retry stream_c2")),
        };
        match exec.run_until_stalled(&mut stream_c2.next()) {
            Poll::Ready(Some(Ok(fpolicy::RoleWatcherRequest::WatchRole { responder }))) => {
                responder.send(Ok(&fpolicy::RoleUpdate {
                    data_role: Some(DataRole::Device),
                    port_id: Some("usb-c".to_string()),
                    ..Default::default()
                }))?;
            }
            _ => return Err(format_err!("expected WatchRole on usb-c retry")),
        }
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());

        assert_eq!(
            policy_inspect.active_ports(),
            vec![
                controller::ActiveRolePort {
                    port_id: Some("usb-a".to_string()),
                    data_role: DataRole::Host,
                    fixed_role: false,
                },
                controller::ActiveRolePort {
                    port_id: Some("usb-c".to_string()),
                    data_role: DataRole::Device,
                    fixed_role: false,
                },
            ]
        );
        Ok(())
    }

    #[fuchsia::test]
    async fn test_single_port_unnamed_fixed_host_omits_cable_status() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        shared_state.policy_inspect().record_port_role(1, None, DataRole::Host, true, None);
        let fake_xhci = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            max_ports: Some(2),
            ..Default::default()
        };
        let xhci_clone = fake_xhci.clone();
        let report = build_health_report_with_deps(
            &shared_state,
            || async move { vec![xhci_controller("bootstrap/boot-drivers:xhci", xhci_clone)] },
            || async { panic!("get_configuration must not be called for fixed Host port") },
        )
        .await;
        let Some([port]) = report.ports.as_deref() else {
            panic!("expected 1 port, got {:?}", report.ports);
        };
        assert_eq!(port.id, None);
        assert_eq!(port.data_role, Some(DataRole::Host));
        assert_eq!(port.cable_status, None);
        assert_eq!(port.active_controller_id.as_deref(), Some("bootstrap/boot-drivers:xhci"));
    }

    #[fuchsia::test]
    async fn test_single_port_named_fixed_device_uses_controller_cable_status() {
        let fixed_dev_state = Arc::new(UsbPolicySharedState::new());
        let (ctrl_proxy, _) = create_proxy_and_stream::<fpolicy::ControllerMarker>();
        fixed_dev_state.set_controller(Arc::new(controller::ControllerState::new(
            ctrl_proxy,
            DeviceState::Configured,
            11,
            &fuchsia_inspect::Node::default(),
        )));
        fixed_dev_state.policy_inspect().record_port_role(
            1,
            Some("usb-dev".to_string()),
            DataRole::Device,
            true,
            None,
        );
        let dev_report = build_health_report_with_deps(
            &fixed_dev_state,
            || async { panic!("fetch_xhci must not be called for Device-only fixed port") },
            || async { Ok((test_peripheral_device_desc(), vec![])) },
        )
        .await;
        let Some([dev_port]) = dev_report.ports.as_deref() else {
            panic!("expected 1 port, got {:?}", dev_report.ports);
        };
        assert_eq!(dev_port.id.as_deref(), Some("usb-dev"));
        assert_eq!(dev_port.data_role, Some(DataRole::Device));
        assert_eq!(dev_port.cable_status, Some(usb_policy::CableStatus::Connected));
    }

    #[fuchsia::test]
    async fn test_startup_race_multi_port_arriving_during_join_preserves_ports() {
        let shared_state = Arc::new(UsbPolicySharedState::new());
        let fake_xhci = usb_policy::XhciHealth {
            status: Some(usb_policy::FunctionStatus::Connected),
            max_ports: Some(3),
            ..Default::default()
        };
        let xhci_clone = fake_xhci.clone();
        let state_for_fetch = Arc::clone(&shared_state);

        // Start GetReport before any role watchers have reported; register named ports mid-join.
        let report = build_health_report_with_deps(
            &shared_state,
            || async move {
                state_for_fetch.policy_inspect().record_port_role(
                    1,
                    Some("usb-a".to_string()),
                    DataRole::Host,
                    true,
                    None,
                );
                state_for_fetch.policy_inspect().record_port_role(
                    2,
                    Some("usb-c".to_string()),
                    DataRole::Device,
                    false,
                    None,
                );
                vec![xhci_controller("bootstrap/boot-drivers:xhci", xhci_clone)]
            },
            || async { Ok((test_peripheral_device_desc(), vec![])) },
        )
        .await;

        let Some([port_a, port_c]) = report.ports.as_deref() else {
            panic!("expected 2 ports after startup race, got {:?}", report.ports);
        };
        assert_eq!(port_a.id.as_deref(), Some("usb-a"));
        assert_eq!(port_a.data_role, Some(DataRole::Host));
        assert_eq!(port_a.cable_status, None);
        assert_eq!(port_a.active_controller_id.as_deref(), Some("bootstrap/boot-drivers:xhci"));
        assert_eq!(port_c.id.as_deref(), Some("usb-c"));
        assert_eq!(port_c.data_role, Some(DataRole::Device));
        assert_eq!(port_c.cable_status, Some(usb_policy::CableStatus::Connected));
        assert_eq!(port_c.active_controller_id.as_deref(), Some(PERIPHERAL_CONTROLLER_ID));
    }
}
