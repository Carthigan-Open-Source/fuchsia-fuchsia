// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::direct_input::{
    DirectInputManager, RelayActiveState, SharedRelayLease, SharedSourceDevices,
};
use crate::lid_touch_gate::{LidTouchGate, LidTouchGateConfig, SharedLidState};
use crate::{
    InputDevice, InputDeviceInfo, InputDeviceInfoHandle, InputDeviceStatus, InputFile, uinput,
};

// Add a fuchsia-specific vendor ID. 0xfc1a is currently not allocated
// to any vendor in the USB spec.
//
// May not be zero, see below.
pub(crate) const FUCHSIA_VENDOR_ID: u16 = 0xfc1a;
pub(crate) const FUCHSIA_KEYBOARD_PRODUCT_ID: u16 = 0x1;
pub(crate) const FUCHSIA_TOUCH_PRODUCT_ID: u16 = 0x2;
pub(crate) const FUCHSIA_MOUSE_PRODUCT_ID: u16 = 0x3;

// Touch, keyboard, and mouse input IDs should be distinct.
// Per https://www.linuxjournal.com/article/6429, the bus type should be populated with a
// sensible value, but other fields may not be.
//
// While this may be the case for Linux itself, Android is not so relaxed.
// Devices with apparently-invalid vendor or product IDs don't get extra
// device configuration.  So we must make a minimum effort to present
// sensibly-looking product and vendor IDs.  Zero version only means that
// version-specific config files will not be applied.
//
// For background, see:
//
// * Allowable file locations:
//   https://source.android.com/docs/core/interaction/input/input-device-configuration-files#location
// * Android configuration selection code:
//   https://source.corp.google.com/h/googleplex-android/platform/superproject/main/+/main:frameworks/native/libs/input/InputDevice.cpp;l=60;drc=285211e60bff87fc5a9c9b4105a4b4ccb7edffaf
pub(crate) const TOUCH_INPUT_ID: uapi::input_id = uapi::input_id {
    bustype: uapi::BUS_VIRTUAL as u16,
    vendor: FUCHSIA_VENDOR_ID,
    product: FUCHSIA_TOUCH_PRODUCT_ID,
    version: 0,
};
pub(crate) const KEYBOARD_INPUT_ID: uapi::input_id = uapi::input_id {
    bustype: uapi::BUS_VIRTUAL as u16,
    vendor: FUCHSIA_VENDOR_ID,
    product: FUCHSIA_KEYBOARD_PRODUCT_ID,
    version: 1,
};
pub(crate) const MOUSE_INPUT_ID: uapi::input_id = uapi::input_id {
    bustype: uapi::BUS_VIRTUAL as u16,
    vendor: FUCHSIA_VENDOR_ID,
    product: FUCHSIA_MOUSE_PRODUCT_ID,
    version: 1,
};
#[cfg(test)]
use crate::direct_input::{
    DISPLAY_PLATFORM_OWNED_SIGNAL, INPUT_CLIENT_OWNED_SIGNAL, INPUT_PLATFORM_OWNED_SIGNAL,
    spawn_fake_input_ownership, wait_for_ownership,
};
use fidl::endpoints::{ClientEnd, RequestStream, ServerEnd};
use fidl_fuchsia_ui_input::{self as fuiinput, TouchDeviceInfo};
use fidl_fuchsia_ui_input3::{
    KeyEventStatus, KeyboardListenerMarker, KeyboardListenerRequest, KeyboardListenerRequestStream,
    KeyboardSynchronousProxy,
};
use fidl_fuchsia_ui_pointer::{
    MouseEvent as FidlMouseEvent, TouchEvent as FidlTouchEvent, TouchPointerSample,
    {self as fuipointer},
};
use fidl_fuchsia_ui_policy as fuipolicy;
use fidl_fuchsia_ui_views as fuiviews;
#[cfg(test)]
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
#[cfg(test)]
use futures::channel::oneshot;
#[cfg(test)]
use futures::channel::oneshot::Sender;
#[cfg(test)]
use futures::executor::block_on;
use futures::{FutureExt as _, StreamExt as _};
use sorted_vec_map::SortedVecMap;
use starnix_core::device::DeviceMode;
use starnix_core::device::kobject::Device;
use starnix_core::power::{ContainerWakingStream, create_proxy_for_wake_events_counter};
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_core::task::{CurrentTask, Kernel};
use starnix_logging::{log_debug, log_error, log_warn};
use starnix_modules_input_app_event_conversion::button_fuchsia_to_linux::{
    new_touch_buttons_bitvec, parse_fidl_media_button_event, parse_fidl_touch_button_event,
};
use starnix_modules_input_app_event_conversion::key_fuchsia_to_linux::parse_fidl_keyboard_event_to_linux_input_event;
use starnix_modules_input_app_event_conversion::mouse_fuchsia_to_linux::FuchsiaMouseEventToLinuxMouseEventConverter;
use starnix_modules_input_app_event_conversion::touch_fuchsia_to_linux::FuchsiaTouchEventToLinuxTouchEventConverter;
use starnix_sync::{
    InputEventRelayOpenedFilesLock, InputRelayDeviceInfosLock, InputRelayDisplaySizeLock,
    LockDepMutex,
};
use starnix_types::time::{duration_from_timeval, timeval_from_time};
use starnix_uapi::device_id::{DeviceId as StarnixDeviceId, INPUT_MAJOR};
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, error, uapi};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

pub(crate) const INPUT_RELAY_ROLE_NAME: &str = "fuchsia.starnix.kthread.input_relay";

#[derive(Clone, Copy)]
pub enum EventProxyMode {
    /// Don't proxy input events at all.
    None,

    /// Have the Starnix runner proxy events such that the container
    /// will wake up if events are received while the container is
    /// suspended.
    WakeContainer,
}

pub struct StartRelaysArgs {
    pub event_proxy_mode: EventProxyMode,
    pub touch_source_client_end: ClientEnd<fuipointer::TouchSourceV2Marker>,
    pub keyboard_proxy: KeyboardSynchronousProxy,
    pub mouse_source_client_end: ClientEnd<fuipointer::MouseSourceV2Marker>,
    pub view_ref: fuiviews::ViewRef,
    pub registry_proxy: fuipolicy::DeviceListenerRegistrySynchronousProxy,
    pub device_listener_registry: Option<fuiinput::DeviceListenerRegistrySynchronousProxy>,
    pub display_width: i32,
    pub display_height: i32,
}

const MAX_PRE_OPEN_BUFFERED_EVENTS: usize = 1024;

/// Computes the event timestamp in nanoseconds from the last event in a slice, using
/// `duration_from_timeval` and falling back to saturating arithmetic.
pub fn event_time_ns_from_events(events: &[uapi::input_event]) -> i64 {
    events.last().map_or(0, |last| {
        duration_from_timeval::<zx::MonotonicTimeline>(last.time)
            .map(|d| d.into_nanos())
            .unwrap_or_else(|_| {
                (last.time.tv_sec as i64)
                    .saturating_mul(1_000_000_000)
                    .saturating_add((last.time.tv_usec as i64).saturating_mul(1_000))
            })
    })
}

pub struct OpenedFilesState {
    files: Vec<Weak<InputFile>>,
    has_been_opened: bool,
    buffered_events: Vec<uapi::input_event>,
    device_inspect_status: Option<Arc<InputDeviceStatus>>,
    #[cfg(test)]
    on_dispatch_hook: Option<Box<dyn FnMut(&[uapi::input_event]) + Send>>,
    #[cfg(test)]
    on_reset_hook: Option<Box<dyn FnMut() + Send>>,
}

impl Default for OpenedFilesState {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            has_been_opened: false,
            buffered_events: Vec::new(),
            device_inspect_status: None,
            #[cfg(test)]
            on_dispatch_hook: None,
            #[cfg(test)]
            on_reset_hook: None,
        }
    }
}

impl OpenedFilesState {
    pub(crate) fn set_device_inspect_status(&mut self, status: Arc<InputDeviceStatus>) {
        if self.device_inspect_status.as_ref().is_none_or(|prev| !Arc::ptr_eq(prev, &status))
            && !self.buffered_events.is_empty()
        {
            let event_time_ns = event_time_ns_from_events(&self.buffered_events);
            status.count_total_generated_events(self.buffered_events.len() as u64, event_time_ns);
        }
        self.device_inspect_status = Some(status);
    }

    #[cfg(test)]
    pub(crate) fn device_inspect_status(&self) -> Option<Arc<InputDeviceStatus>> {
        self.device_inspect_status.clone()
    }

    pub(crate) fn reset_for_relay_removal(&mut self) {
        self.files.clear();
        self.has_been_opened = false;
        self.buffered_events.clear();
        self.device_inspect_status = None;
        #[cfg(test)]
        if let Some(hook) = &mut self.on_reset_hook {
            hook();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_on_dispatch_hook(
        &mut self,
        hook: impl FnMut(&[uapi::input_event]) + Send + 'static,
    ) {
        self.on_dispatch_hook = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_on_reset_hook(&mut self, hook: impl FnMut() + Send + 'static) {
        self.on_reset_hook = Some(Box::new(hook));
    }

    pub fn on_file_opened(&mut self, file: &Arc<InputFile>) {
        if !self.has_been_opened {
            self.has_been_opened = true;
            if !self.buffered_events.is_empty() {
                let events = std::mem::take(&mut self.buffered_events);
                if let Some(inspect) = &file.inspect_status {
                    let event_time_ns = event_time_ns_from_events(&events);
                    inspect.count_generated_events(events.len() as u64, event_time_ns);
                }
                file.add_events(events);
            }
        }
        self.files.push(Arc::downgrade(file));
    }

    pub fn dispatch_events(&mut self, events: &[uapi::input_event]) -> bool {
        if events.is_empty() {
            return false;
        }
        #[cfg(test)]
        if let Some(hook) = &mut self.on_dispatch_hook {
            hook(events);
        }
        let event_time_ns = event_time_ns_from_events(events);
        if !self.has_been_opened {
            let available_space =
                MAX_PRE_OPEN_BUFFERED_EVENTS.saturating_sub(self.buffered_events.len());
            if events.len() <= available_space {
                self.buffered_events.extend_from_slice(events);
                if let Some(status) = &self.device_inspect_status {
                    status.count_total_generated_events(events.len() as u64, event_time_ns);
                }
                return true;
            } else {
                log_warn!(
                    "Dropping {} pre-open input events: buffer capacity exceeded (buffered: {}, limit: {})",
                    events.len(),
                    self.buffered_events.len(),
                    MAX_PRE_OPEN_BUFFERED_EVENTS
                );
                return false;
            }
        }
        if let Some(status) = &self.device_inspect_status {
            status.count_total_generated_events(events.len() as u64, event_time_ns);
        }
        self.files.retain(|f| {
            let Some(file) = f.upgrade() else {
                return false;
            };
            if let Some(inspect) = &file.inspect_status {
                inspect.count_generated_events(events.len() as u64, event_time_ns);
            }
            file.add_events(events.to_vec());
            true
        });
        true
    }
}

impl std::ops::Deref for OpenedFilesState {
    type Target = Vec<Weak<InputFile>>;
    fn deref(&self) -> &Self::Target {
        &self.files
    }
}

impl std::ops::DerefMut for OpenedFilesState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.files
    }
}

pub type OpenedFiles = Arc<LockDepMutex<OpenedFilesState, InputEventRelayOpenedFilesLock>>;

pub enum InputDeviceType {
    Touch(FuchsiaTouchEventToLinuxTouchEventConverter),
    Keyboard,
    Mouse(FuchsiaMouseEventToLinuxMouseEventConverter),
}

impl std::fmt::Display for InputDeviceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InputDeviceType::Touch(_) => write!(f, "touch"),
            InputDeviceType::Keyboard => write!(f, "keyboard"),
            InputDeviceType::Mouse(_) => write!(f, "mouse"),
        }
    }
}

struct DeviceState {
    device_type: InputDeviceType,
    open_files: OpenedFiles,
    inspect_status: Option<Arc<InputDeviceStatus>>,
    starnix_device: Option<Device>,
    shared_lease: Option<SharedRelayLease>,
    minor: u32,
    active_touch_slots: HashSet<i32>,
    active_mouse_buttons: HashSet<u16>,
    active_keyboard_keys: HashSet<u16>,
    active_media_buttons: HashSet<u16>,
    active_touch_buttons: HashSet<u16>,
}

impl DeviceState {
    #[cfg(test)]
    fn new_touch(
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) -> Self {
        Self {
            device_type: InputDeviceType::Touch(
                FuchsiaTouchEventToLinuxTouchEventConverter::create(),
            ),
            open_files,
            inspect_status,
            starnix_device: None,
            shared_lease: None,
            minor: device_id,
            active_touch_slots: HashSet::new(),
            active_mouse_buttons: HashSet::new(),
            active_keyboard_keys: HashSet::new(),
            active_media_buttons: HashSet::new(),
            active_touch_buttons: HashSet::new(),
        }
    }

    #[cfg(test)]
    fn new_keyboard(
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) -> Self {
        Self {
            device_type: InputDeviceType::Keyboard,
            open_files,
            inspect_status,
            starnix_device: None,
            shared_lease: None,
            minor: device_id,
            active_touch_slots: HashSet::new(),
            active_mouse_buttons: HashSet::new(),
            active_keyboard_keys: HashSet::new(),
            active_media_buttons: HashSet::new(),
            active_touch_buttons: HashSet::new(),
        }
    }

    #[cfg(test)]
    fn new_mouse(
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) -> Self {
        Self {
            device_type: InputDeviceType::Mouse(
                FuchsiaMouseEventToLinuxMouseEventConverter::create(),
            ),
            open_files,
            inspect_status,
            starnix_device: None,
            shared_lease: None,
            minor: device_id,
            active_touch_slots: HashSet::new(),
            active_mouse_buttons: HashSet::new(),
            active_keyboard_keys: HashSet::new(),
            active_media_buttons: HashSet::new(),
            active_touch_buttons: HashSet::new(),
        }
    }
}

pub struct TrackedWakeLease {
    _lease: fidl::EventPair,
    device_status: Arc<InputDeviceStatus>,
}

impl TrackedWakeLease {
    pub fn new(lease: fidl::EventPair, device_status: Arc<InputDeviceStatus>) -> Self {
        device_status.increment_active_wake_leases(1);
        device_status.count_events_with_wake_lease(1);
        Self { _lease: lease, device_status }
    }
}

impl Drop for TrackedWakeLease {
    fn drop(&mut self) {
        self.device_status.decrement_active_wake_leases(1);
    }
}

pub type DeviceId = u32;

// TODO(https://fxbug.dev/502662433): Default devices are no longer needed because
// existing devices are enumerated via the DeviceIterator before start_relays().
// Remove them in a follow-up change.
pub const DEFAULT_TOUCH_DEVICE_ID: DeviceId = 0;
pub const DEFAULT_KEYBOARD_DEVICE_ID: DeviceId = 1;
pub const DEFAULT_MOUSE_DEVICE_ID: DeviceId = 2;

const DEVICE_LISTENER_NOT_ATTEMPTED: u8 = 0;
const DEVICE_LISTENER_REGISTERED: u8 = 1;
const DEVICE_LISTENER_DISCONNECTED: u8 = 2;

// TODO(https://fxbug.dev/502662433): Migrate `add_touch_device` and `add_keyboard_device`
// in tests to `DeviceListener`, and remove `DeviceStateChange` and this channel.
#[cfg(test)]
enum DeviceStateChange {
    Add(DeviceId, Box<DeviceState>, Sender<()>),
}

pub fn new_input_relay() -> (InputEventsRelay, Arc<InputEventsRelayHandle>) {
    #[cfg(test)]
    let (sender, receiver) = unbounded();
    let num_unregistered_device_events = Arc::new(AtomicU64::new(0));
    let num_devices = Arc::new(AtomicU64::new(0));
    let device_infos = Arc::new(LockDepMutex::new(SortedVecMap::new()));
    let display_size = Arc::new(LockDepMutex::new(None));

    let handle = Arc::new(InputEventsRelayHandle {
        #[cfg(test)]
        sender,
        num_unregistered_device_events: num_unregistered_device_events.clone(),
        #[cfg(test)]
        num_devices: num_devices.clone(),
        device_infos: device_infos.clone(),
        display_size: display_size.clone(),
    });
    let relay = InputEventsRelay {
        devices: SortedVecMap::new(),
        #[cfg(test)]
        receiver: Some(receiver),
        num_unregistered_device_events,
        num_devices,
        device_listener_registered: Arc::new(AtomicU8::new(DEVICE_LISTENER_NOT_ATTEMPTED)),
        _inspect_node: None,
        device_infos,
        display_size,
        direct_input_manager: None,
        shared_source_devices: None,
        lid: SharedLidState::default(),
        lid_gate_config: Arc::new(LidTouchGateConfig::default()),
        lid_gates: SortedVecMap::new(),
    };
    (relay, handle)
}

/// Handle for managing input devices registered with the input event relay.
pub struct InputEventsRelayHandle {
    #[cfg(test)]
    sender: UnboundedSender<DeviceStateChange>,
    num_unregistered_device_events: Arc<AtomicU64>,
    #[cfg(test)]
    num_devices: Arc<AtomicU64>,
    pub(crate) device_infos:
        Arc<LockDepMutex<SortedVecMap<DeviceId, InputDeviceInfoHandle>, InputRelayDeviceInfosLock>>,
    pub(crate) display_size: Arc<LockDepMutex<Option<(i32, i32)>, InputRelayDisplaySizeLock>>,
}

impl InputEventsRelayHandle {
    /// Returns the number of events received for unregistered devices across all input streams.
    pub fn num_unregistered_device_events(&self) -> u64 {
        self.num_unregistered_device_events.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn num_devices(&self) -> u64 {
        self.num_devices.load(Ordering::Acquire)
    }

    /// Updates or inserts metadata (such as device name, input ID, and physical location) for a
    /// uinput device.
    pub(crate) fn update_uinput_device(
        &self,
        device_id: DeviceId,
        input_id: uapi::input_id,
        name: String,
        phys: Option<String>,
    ) {
        let mut device_infos = self.device_infos.lock();
        if let Some(info) = device_infos.get(&device_id) {
            let mut locked_info = info.lock();
            locked_info.input_id = input_id;
            locked_info.name = name;
            if let Some(phys) = phys.filter(|p| !p.is_empty()) {
                locked_info.phys = Some(phys);
            }
        } else {
            device_infos.insert(device_id, InputDeviceInfo::new_with_phys(input_id, name, phys));
        }
    }

    /// Adds a touch device to the relay.
    ///
    /// # Precondition / Lifecycle
    /// Only call after [`InputEventsRelay::start_relays`].
    #[cfg(test)]
    pub fn add_touch_device(
        &self,
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) {
        let (sender, receiver) = oneshot::channel();
        let _ = self.sender.unbounded_send(DeviceStateChange::Add(
            device_id,
            Box::new(DeviceState::new_touch(device_id, open_files, inspect_status)),
            sender,
        ));
        let _ = block_on(receiver);
    }

    /// Adds a keyboard device to the relay.
    ///
    /// # Precondition / Lifecycle
    /// Only call after [`InputEventsRelay::start_relays`].
    #[cfg(test)]
    pub fn add_keyboard_device(
        &self,
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) {
        let (sender, receiver) = oneshot::channel();
        let _ = self.sender.unbounded_send(DeviceStateChange::Add(
            device_id,
            Box::new(DeviceState::new_keyboard(device_id, open_files, inspect_status)),
            sender,
        ));
        let _ = block_on(receiver);
    }
}

pub struct InputEventsRelay {
    devices: SortedVecMap<DeviceId, DeviceState>,
    #[cfg(test)]
    receiver: Option<UnboundedReceiver<DeviceStateChange>>,
    num_unregistered_device_events: Arc<AtomicU64>,
    /// Number of devices currently tracked by the relay, exposed via inspect.
    num_devices: Arc<AtomicU64>,
    device_listener_registered: Arc<AtomicU8>,
    _inspect_node: Option<fuchsia_inspect::Node>,
    device_infos:
        Arc<LockDepMutex<SortedVecMap<DeviceId, InputDeviceInfoHandle>, InputRelayDeviceInfosLock>>,
    display_size: Arc<LockDepMutex<Option<(i32, i32)>, InputRelayDisplaySizeLock>>,
    direct_input_manager: Option<Arc<DirectInputManager>>,
    /// Cached after `start_relays()` moves `direct_input_manager` into the relay task.
    shared_source_devices: Option<Arc<SharedSourceDevices>>,
    /// Shared lid switch state updated by direct-input switch devices.
    lid: SharedLidState,
    /// Lid-based touch gating configuration shared with `direct_input_manager`.
    lid_gate_config: Arc<LidTouchGateConfig>,
    /// Lid touch gates for touch devices matched by `lid_gate_config`, keyed by device ID.
    lid_gates: SortedVecMap<DeviceId, LidTouchGate>,
}

impl InputEventsRelay {
    /// Builder pattern setting `DirectInputManager`.
    pub fn with_direct_input_manager(mut self, manager: Arc<DirectInputManager>) -> Self {
        self.lid = manager.lid_state();
        self.lid_gate_config = manager.lid_gate_config();
        self.shared_source_devices = Some(manager.shared_source_devices());
        self.direct_input_manager = Some(manager);
        self
    }

    fn set_device_listener_state(&self, registration_state: u8) {
        self.device_listener_registered.store(registration_state, Ordering::Relaxed);
        if let Some(shared) = &self.shared_source_devices {
            shared.set_device_listener_active(registration_state == DEVICE_LISTENER_REGISTERED);
        }
    }

    fn remove_device(&mut self, current_task: &CurrentTask, device_id: DeviceId) {
        self.lid_gates.remove(&device_id);
        if let Some(mut device_state) = self.devices.remove(&device_id) {
            if let Some(starnix_device) = device_state.starnix_device.take() {
                InputDevice::unregister(current_task, starnix_device);
            }
            // Drop `device_state` (and its `shared_lease`) before `update_num_devices()` so
            // `SharedRelayLease::drop()` calls `release_from_relay()` and resets shared
            // `OpenedFilesState` before observers see the decremented device count.
            drop(device_state);
            self.update_num_devices();
        }
    }

    /// Flushes release events for any currently active touches, mouse buttons, or pressed media/touch
    /// buttons across all devices when ownership transitions to direct driver input.
    fn flush_all_releases(
        &mut self,
        current_resume_gen: u64,
        power_was_pressed: &mut bool,
        function_was_pressed: &mut bool,
        volume_up_was_pressed: &mut bool,
        volume_down_was_pressed: &mut bool,
        touch_buttons_were_pressed: &mut bit_vec::BitVec,
    ) {
        for dev in self.devices.values_mut() {
            match dev.device_type {
                InputDeviceType::Touch(_) => {
                    // Reset touch converter state so subsequent touches start fresh.
                    dev.device_type = InputDeviceType::Touch(
                        FuchsiaTouchEventToLinuxTouchEventConverter::create(),
                    );
                }
                InputDeviceType::Mouse(_) => {
                    // Reset mouse converter state so subsequent clicks start fresh.
                    dev.device_type = InputDeviceType::Mouse(
                        FuchsiaMouseEventToLinuxMouseEventConverter::create(),
                    );
                }
                InputDeviceType::Keyboard => {}
            }
            if let Some(lease) = &dev.shared_lease {
                dev.active_touch_slots.clear();
                dev.active_mouse_buttons.clear();
                dev.active_keyboard_keys.clear();
                dev.active_media_buttons.clear();
                dev.active_touch_buttons.clear();
                // Skip re-emitting releases if `DirectInputManager::resume()` already flushed
                // handoff releases for `current_resume_gen`.
                lease.flush_pending_releases_for_generation(current_resume_gen);
            } else {
                let pending = RelayActiveState {
                    touch_slots: std::mem::take(&mut dev.active_touch_slots),
                    mouse_buttons: std::mem::take(&mut dev.active_mouse_buttons),
                    keyboard_keys: std::mem::take(&mut dev.active_keyboard_keys),
                    media_buttons: std::mem::take(&mut dev.active_media_buttons),
                    touch_buttons: std::mem::take(&mut dev.active_touch_buttons),
                };
                let events = pending.into_release_events();
                if !events.is_empty() {
                    let _ = dev.open_files.lock().dispatch_events(&events);
                }
            }
        }

        *power_was_pressed = false;
        *function_was_pressed = false;
        *volume_up_was_pressed = false;
        *volume_down_was_pressed = false;
        *touch_buttons_were_pressed = new_touch_buttons_bitvec();
    }

    /// Updates the inspect-visible device count. Must be called after every mutation of
    /// `self.devices` once the relay has started.
    fn update_num_devices(&self) {
        self.num_devices.store(self.devices.len() as u64, Ordering::Release);
    }

    /// Adds a touch device to the relay prior to starting the relay loop.
    #[cfg(test)]
    pub fn add_touch_device(
        &mut self,
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) {
        self.devices
            .insert(device_id, DeviceState::new_touch(device_id, open_files, inspect_status));
        self.update_num_devices();
    }

    /// Adds a keyboard device to the relay prior to starting the relay loop.
    #[cfg(test)]
    pub fn add_keyboard_device(
        &mut self,
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) {
        self.devices
            .insert(device_id, DeviceState::new_keyboard(device_id, open_files, inspect_status));
        self.update_num_devices();
    }

    /// Adds a mouse device to the relay prior to starting the relay loop.
    #[cfg(test)]
    pub fn add_mouse_device(
        &mut self,
        device_id: DeviceId,
        open_files: OpenedFiles,
        inspect_status: Option<Arc<InputDeviceStatus>>,
    ) {
        self.devices
            .insert(device_id, DeviceState::new_mouse(device_id, open_files, inspect_status));
        self.update_num_devices();
    }

    fn record_inspect(&mut self, parent: &fuchsia_inspect::Node) {
        let inspect_node = parent.create_child("input_events_relay");
        let unregistered_counter = self.num_unregistered_device_events.clone();
        let num_devices = self.num_devices.clone();
        let device_listener_registered = self.device_listener_registered.clone();
        // `record_lazy_values` records an inline lazy node (LinkNodeDisposition::Inline),
        // exposing properties directly on `inspect_node` (input_events_relay).
        inspect_node.record_lazy_values("status", move || {
            let count = unregistered_counter.load(Ordering::Relaxed);
            let num_devices = num_devices.load(Ordering::Relaxed);
            let registration_state = device_listener_registered.load(Ordering::Relaxed);
            async move {
                let inspector = fuchsia_inspect::Inspector::default();
                inspector.root().record_uint("num_unregistered_device_events", count);
                inspector.root().record_uint("num_devices", num_devices);
                match registration_state {
                    DEVICE_LISTENER_REGISTERED => {
                        inspector.root().record_bool("device_listener_registered", true);
                    }
                    DEVICE_LISTENER_DISCONNECTED => {
                        inspector.root().record_bool("device_listener_registered", false);
                    }
                    _ => {}
                }
                Ok(inspector)
            }
            .boxed()
        });
        self._inspect_node = Some(inspect_node);
    }

    #[cfg(test)]
    pub fn with_inspect_node(mut self, parent: &fuchsia_inspect::Node) -> Self {
        self.record_inspect(parent);
        self
    }

    // TODO(https://fxbug.dev/371602479): Use `fuchsia.ui.SupportedInputDevices` to create
    // relays.
    // start_relays will take over the ownership of InputEventsRelay.
    pub fn start_relays(mut self: Self, kernel: &Kernel, args: StartRelaysArgs) {
        if self._inspect_node.is_none() {
            self.record_inspect(&kernel.inspect_node);
        }
        self.update_num_devices();

        let display_width = args.display_width;
        let display_height = args.display_height;
        let event_proxy_mode = args.event_proxy_mode;
        let direct_input_manager = self.direct_input_manager.take();
        #[cfg(test)]
        let mut receiver = self.receiver.take().expect("start_relays called once");
        let display_size = if display_width > 0 && display_height > 0 {
            Some((display_width, display_height))
        } else {
            None
        };
        *self.display_size.lock() = display_size;
        if let Some(shared) = &self.shared_source_devices {
            shared.set_display_size(display_size);
        }
        if let Some(direct_input) = &direct_input_manager {
            direct_input.refresh_correlated_display_size();
        }
        let f = async move |current_task: &CurrentTask| {
            let kernel = current_task.kernel();
            // touch
            let (touch_source_proxy, mut touch_waking_stream) =
                setup_touch_relay(kernel, event_proxy_mode, args.touch_source_client_end);

            // mouse
            let (mouse_source_proxy, mut mouse_waking_stream) =
                setup_mouse_relay(kernel, event_proxy_mode, args.mouse_source_client_end);

            // keyboard
            // `_keyboard_proxy` is load-bearing despite being unused: it holds the channel to
            // text_manager open for the lifetime of the relay loop below. Dropping it closes
            // the channel, which deregisters our `KeyboardListener` and silently stops all
            // key delivery. Do not remove it as an unused binding.
            let (mut keyboard_event_stream, _keyboard_proxy) =
                setup_keyboard_relay(args.keyboard_proxy, args.view_ref);

            // button
            let (mut media_buttons_waking_stream, mut touch_buttons_waking_stream) =
                setup_button_relay(kernel, args.registry_proxy, event_proxy_mode);

            let (mut device_listener_stream, existing_devices_iterator) =
                if let Some(registry) = args.device_listener_registry {
                    let (client_end, server_end) =
                        fidl::endpoints::create_endpoints::<fuiinput::DeviceListenerMarker>();
                    let stream = setup_device_listener_relay(kernel, server_end, event_proxy_mode);
                    match registry.register_listener(client_end, zx::MonotonicInstant::INFINITE) {
                        Ok(iterator) => {
                            self.set_device_listener_state(DEVICE_LISTENER_REGISTERED);
                            (Some(stream), Some(iterator))
                        }
                        Err(e) => {
                            log_error!("Failed to register device listener: {:?}", e);
                            self.set_device_listener_state(DEVICE_LISTENER_DISCONNECTED);
                            drop(stream);
                            (None, None)
                        }
                    }
                } else {
                    self.set_device_listener_state(DEVICE_LISTENER_DISCONNECTED);
                    (None, None)
                };

            if let Some(iterator) = existing_devices_iterator {
                let iterator_proxy = iterator.into_proxy();
                loop {
                    match iterator_proxy.get_next().await {
                        Ok(devices) => {
                            if devices.is_empty() {
                                log_debug!("Finished getting existing devices (empty batch)");
                                break;
                            }
                            for device in devices {
                                match device.action {
                                    Some(fuiinput::Action::Added) => {
                                        let (Some(device_id), Some(descriptor)) =
                                            (device.device_id, device.descriptor)
                                        else {
                                            log_warn!(
                                                "DeviceEvent in existing devices iterator missing device_id or descriptor"
                                            );
                                            continue;
                                        };
                                        if let Err(e) = register_and_add_device(
                                            current_task,
                                            &mut self,
                                            device_id,
                                            descriptor,
                                            display_width,
                                            display_height,
                                        ) {
                                            log_warn!(
                                                "Failed to register existing device {}: {:?}",
                                                device_id,
                                                e
                                            );
                                        }
                                    }
                                    other => {
                                        log_warn!(
                                            "Unexpected action in existing devices iterator: {:?}",
                                            other
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            log_warn!("Error getting existing devices: {:?}", e);
                            break;
                        }
                    }
                }
            }

            let mut touch_future = touch_waking_stream.next().fuse();
            let mut mouse_future = mouse_waking_stream.next().fuse();
            let mut keyboard_future = keyboard_event_stream.next().fuse();
            let mut media_buttons_future = media_buttons_waking_stream.next().fuse();
            let mut touch_buttons_future = touch_buttons_waking_stream.next().fuse();
            #[cfg(test)]
            let mut receiver_future = receiver.next().fuse();
            #[cfg(not(test))]
            let mut receiver_future =
                futures::future::Fuse::<futures::future::Pending<()>>::terminated();
            let mut device_listener_future = futures::future::OptionFuture::from(
                device_listener_stream.as_mut().map(|s| s.next()),
            );

            let mut power_was_pressed = false;
            let mut function_was_pressed = false;
            let mut volume_up_was_pressed = false;
            let mut volume_down_was_pressed = false;
            let mut touch_buttons_were_pressed = new_touch_buttons_bitvec();
            let mut prev_direct_active = false;
            let is_direct_active = |m: &Option<Arc<DirectInputManager>>| -> bool {
                m.as_ref().is_some_and(|m| m.is_ownership_active())
            };
            let get_resume_gen = |m: &Option<Arc<DirectInputManager>>| -> u64 {
                m.as_ref().map_or(0, |m| m.resume_generation())
            };
            let mut prev_resume_gen = get_resume_gen(&direct_input_manager);

            loop {
                futures::select! {
                    touch_res = touch_future => {
                        match touch_res {
                            Some(Ok(fuipointer::TouchSourceV2Event::OnTouchEvents {
                                events,
                                last_event_stamp,
                            })) => {
                                let direct_active = is_direct_active(&direct_input_manager);
                                let current_resume_gen = get_resume_gen(&direct_input_manager);
                                if (!prev_direct_active && direct_active)
                                    || current_resume_gen != prev_resume_gen
                                {
                                    // TODO(https://fxbug.dev/533426336): Inject cancel/release events when transitioning
                                    // ownership between relay and direct input to prevent stuck pointers or stale media-button state mid-gesture.
                                    self.flush_all_releases(
                                        current_resume_gen,
                                        &mut power_was_pressed,
                                        &mut function_was_pressed,
                                        &mut volume_up_was_pressed,
                                        &mut volume_down_was_pressed,
                                        &mut touch_buttons_were_pressed,
                                    );
                                }
                                prev_direct_active = direct_active;
                                prev_resume_gen = current_resume_gen;
                                if !direct_active {
                                    self.process_touch_event(events, current_resume_gen);
                                }
                                if let Err(e) = touch_source_proxy.acknowledge_events(last_event_stamp) {
                                    log_warn!("error acknowledging touch events: {:?}", e);
                                }
                                drop(touch_future);
                                touch_future = touch_waking_stream.next().fuse();
                            }
                            Some(Ok(fuipointer::TouchSourceV2Event::_UnknownEvent { ordinal, .. })) => {
                                log_warn!("unknown event on TouchSourceV2: {}", ordinal);
                                drop(touch_future);
                                touch_future = touch_waking_stream.next().fuse();
                            }
                            Some(Err(e)) => {
                                log_warn!(
                                    "error {:?} reading from TouchSourceV2Proxy; input is stopped",
                                    e
                                );
                                touch_future = futures::future::Fuse::terminated();
                            }
                            None => {
                                touch_future = futures::future::Fuse::terminated();
                            }
                        }
                    }
                    mouse_res = mouse_future => {
                        match mouse_res {
                            Some(Ok(fuipointer::MouseSourceV2Event::OnMouseEvents {
                                events,
                                last_event_stamp,
                            })) => {
                                let direct_active = is_direct_active(&direct_input_manager);
                                let current_resume_gen = get_resume_gen(&direct_input_manager);
                                if (!prev_direct_active && direct_active)
                                    || current_resume_gen != prev_resume_gen
                                {
                                    self.flush_all_releases(
                                        current_resume_gen,
                                        &mut power_was_pressed,
                                        &mut function_was_pressed,
                                        &mut volume_up_was_pressed,
                                        &mut volume_down_was_pressed,
                                        &mut touch_buttons_were_pressed,
                                    );
                                }
                                prev_direct_active = direct_active;
                                prev_resume_gen = current_resume_gen;
                                if !direct_active {
                                    self.process_mouse_event(events, current_resume_gen);
                                }
                                if let Err(e) = mouse_source_proxy.acknowledge_events(last_event_stamp) {
                                    log_warn!("error acknowledging mouse events: {:?}", e);
                                }
                                drop(mouse_future);
                                mouse_future = mouse_waking_stream.next().fuse();
                            }
                            Some(Ok(fuipointer::MouseSourceV2Event::_UnknownEvent { ordinal, .. })) => {
                                log_warn!("unknown event on MouseSourceV2: {}", ordinal);
                                drop(mouse_future);
                                mouse_future = mouse_waking_stream.next().fuse();
                            }
                            Some(Err(e)) => {
                                log_warn!(
                                    "error {:?} reading from MouseSourceV2Proxy; input is stopped",
                                    e
                                );
                                mouse_future = futures::future::Fuse::terminated();
                            }
                            None => {
                                mouse_future = futures::future::Fuse::terminated();
                            }
                        }
                    }
                    media_buttons_res = media_buttons_future => {
                        match media_buttons_res {
                            Some(Ok(event)) => {
                                let direct_active = is_direct_active(&direct_input_manager);
                                let current_resume_gen = get_resume_gen(&direct_input_manager);
                                if (!prev_direct_active && direct_active)
                                    || current_resume_gen != prev_resume_gen
                                {
                                    self.flush_all_releases(
                                        current_resume_gen,
                                        &mut power_was_pressed,
                                        &mut function_was_pressed,
                                        &mut volume_up_was_pressed,
                                        &mut volume_down_was_pressed,
                                        &mut touch_buttons_were_pressed,
                                    );
                                }
                                prev_direct_active = direct_active;
                                prev_resume_gen = current_resume_gen;
                                if direct_active {
                                    match event {
                                        fuipolicy::MediaButtonsListenerRequest::OnEvent {
                                            responder,
                                            ..
                                        } => {
                                            let _ = responder.send();
                                        }
                                        _ => {}
                                    }
                                } else {
                                    (
                                        power_was_pressed,
                                        function_was_pressed,
                                        volume_up_was_pressed,
                                        volume_down_was_pressed,
                                    ) = self.process_media_button_event(
                                        event,
                                        power_was_pressed,
                                        function_was_pressed,
                                        volume_up_was_pressed,
                                        volume_down_was_pressed,
                                        current_resume_gen,
                                    );
                                }
                                drop(media_buttons_future);
                                media_buttons_future = media_buttons_waking_stream.next().fuse();
                            }
                            _ => {
                                media_buttons_future = futures::future::Fuse::terminated();
                            }
                        }
                    }
                    touch_buttons_res = touch_buttons_future => {
                        match touch_buttons_res {
                            Some(Ok(event)) => {
                                let direct_active = is_direct_active(&direct_input_manager);
                                let current_resume_gen = get_resume_gen(&direct_input_manager);
                                if (!prev_direct_active && direct_active)
                                    || current_resume_gen != prev_resume_gen
                                {
                                    self.flush_all_releases(
                                        current_resume_gen,
                                        &mut power_was_pressed,
                                        &mut function_was_pressed,
                                        &mut volume_up_was_pressed,
                                        &mut volume_down_was_pressed,
                                        &mut touch_buttons_were_pressed,
                                    );
                                }
                                prev_direct_active = direct_active;
                                prev_resume_gen = current_resume_gen;
                                if direct_active {
                                    match event {
                                        fuipolicy::TouchButtonsListenerRequest::OnEvent {
                                            responder,
                                            ..
                                        } => {
                                            let _ = responder.send();
                                        }
                                        _ => {}
                                    }
                                } else {
                                    touch_buttons_were_pressed = self.process_touch_button_event(
                                        event,
                                        &touch_buttons_were_pressed,
                                        current_resume_gen,
                                    );
                                }
                                drop(touch_buttons_future);
                                touch_buttons_future = touch_buttons_waking_stream.next().fuse();
                            }
                            _ => {
                                touch_buttons_future = futures::future::Fuse::terminated();
                            }
                        }
                    }
                    device_listener_res = device_listener_future => {
                        match device_listener_res {
                            Some(Some(Ok(request))) => {
                                self.process_device_listener_request(
                                    current_task,
                                    request,
                                    display_width,
                                    display_height,
                                );
                                device_listener_future = futures::future::OptionFuture::from(
                                    device_listener_stream.as_mut().map(|s| s.next()),
                                );
                            }
                            other => {
                                match other {
                                    Some(Some(Err(e))) => {
                                        log_warn!("DeviceListener stream error: {:?}", e);
                                    }
                                    Some(None) => {
                                        log_warn!("DeviceListener stream closed by peer");
                                    }
                                    _ => {}
                                }
                                self.set_device_listener_state(DEVICE_LISTENER_DISCONNECTED);
                                device_listener_stream = None;
                                device_listener_future = futures::future::OptionFuture::from(None);
                            }
                        }
                    }
                    keyboard_res = keyboard_future => {
                        match keyboard_res {
                            Some(Ok(request)) => {
                                let direct_active = is_direct_active(&direct_input_manager);
                                let current_resume_gen = get_resume_gen(&direct_input_manager);
                                if (!prev_direct_active && direct_active)
                                    || current_resume_gen != prev_resume_gen
                                {
                                    self.flush_all_releases(
                                        current_resume_gen,
                                        &mut power_was_pressed,
                                        &mut function_was_pressed,
                                        &mut volume_up_was_pressed,
                                        &mut volume_down_was_pressed,
                                        &mut touch_buttons_were_pressed,
                                    );
                                }
                                prev_direct_active = direct_active;
                                prev_resume_gen = current_resume_gen;
                                if direct_active {
                                    match request {
                                        KeyboardListenerRequest::OnKeyEvent { responder, .. } => {
                                            let _ = responder.send(KeyEventStatus::NotHandled);
                                        }
                                    }
                                } else {
                                    self.process_keyboard(request, current_resume_gen);
                                }
                                drop(keyboard_future);
                                keyboard_future = keyboard_event_stream.next().fuse();
                            }
                            _ => {
                                keyboard_future = futures::future::Fuse::terminated();
                            }
                        }
                    }
                    e = receiver_future => {
                        #[cfg(test)]
                        match e {
                            Some(event) => {
                                match event {
                                    DeviceStateChange::Add(id, device_state, sender) => {
                                        self.devices.insert(id, *device_state);
                                        self.update_num_devices();
                                        let _ = sender.send(());
                                    }
                                }
                                drop(receiver_future);
                                receiver_future = receiver.next().fuse();
                            }
                            None => {
                                receiver_future = futures::future::Fuse::terminated();
                            }
                        }
                        #[cfg(not(test))]
                        let _ = e;
                    }
                    complete => break,
                }
            }
            // Release the relay's `Arc<DirectInputManager>` before `self` (and its
            // `SharedRelayLease`s) drops when the relay task exits.
            drop(direct_input_manager);
        };
        let req = SpawnRequestBuilder::new()
            .with_debug_name("input-event-relay")
            .with_role(INPUT_RELAY_ROLE_NAME)
            .with_async_closure(f)
            .build();
        kernel.kthreads.spawner().spawn_from_request(req);
    }

    fn get_device_mut(
        &mut self,
        device_id: Option<DeviceId>,
        default_id: DeviceId,
        predicate: impl Fn(&InputDeviceType) -> bool,
    ) -> Option<&mut DeviceState> {
        let target_device_id = device_id
            .filter(|id| self.devices.get(id).is_some_and(|d| predicate(&d.device_type)))
            .unwrap_or(default_id);
        self.devices.get_mut(&target_device_id).filter(|d| predicate(&d.device_type))
    }

    fn process_touch_event(
        self: &mut Self,
        touch_events: Vec<FidlTouchEvent>,
        expected_resume_gen: u64,
    ) {
        fuchsia_trace::duration!("input", "starnix_process_touch_event");
        for e in &touch_events {
            match e.trace_flow_id {
                Some(trace_flow_id) => {
                    fuchsia_trace::flow_end!(
                        "input",
                        "dispatch_event_to_client",
                        trace_flow_id.into()
                    );
                }
                None => {
                    log_warn!("touch event has no tracing id");
                }
            }
        }
        let num_received_events: u64 = touch_events.len().try_into().unwrap();

        let mut num_ignored_events: u64 = 0;

        // 1 vec may contains events from different device.
        let (events_by_device, ignored_events) = group_touch_events_by_device_id(touch_events);
        num_ignored_events += ignored_events;

        for (device_id, mut events) in events_by_device {
            fuchsia_trace::duration_begin!("input", "starnix_process_per_device_touch_event");

            let lid_gated = self.lid_gates.get(&device_id).is_some_and(|g| g.drops_touches());

            // TODO(https://fxbug.dev/502662433): Default devices are no longer needed because
            // existing devices are enumerated via the DeviceIterator before start_relays().
            // Remove them in a follow-up change.
            let Some(dev) = self.get_device_mut(Some(device_id), DEFAULT_TOUCH_DEVICE_ID, |t| {
                matches!(t, InputDeviceType::Touch(_))
            }) else {
                fuchsia_trace::duration_end!("input", "starnix_process_per_device_touch_event");
                log_warn!(
                    "Received touch event for unregistered device {} and default touch device is missing",
                    device_id
                );
                self.num_unregistered_device_events
                    .fetch_add(events.len() as u64, Ordering::Relaxed);
                continue;
            };

            if lid_gated {
                // Dropping the events also drops their wake leases.
                let num_gated_events = events.len() as u64;
                lift_lid_gated_touches(dev, expected_resume_gen);
                if let Some(dev_inspect_status) = &dev.inspect_status {
                    dev_inspect_status.count_total_received_events(num_gated_events);
                    dev_inspect_status.count_total_ignored_events(num_gated_events);
                }
                fuchsia_trace::duration_end!("input", "starnix_process_per_device_touch_event");
                continue;
            }

            let mut num_converted_events: u64 = 0;
            let mut num_unexpected_events: u64 = 0;
            let mut new_events: VecDeque<uapi::input_event> = VecDeque::new();

            #[allow(clippy::collection_is_never_read)]
            let mut tracked_leases = vec![];
            for event in &mut events {
                if let Some(lease) = event.wake_lease.take() {
                    if let Some(status) = &dev.inspect_status {
                        tracked_leases.push(TrackedWakeLease::new(lease, status.clone()));
                    }
                }
            }

            let InputDeviceType::Touch(ref mut converter) = dev.device_type else { unreachable!() };
            let mut batch = converter.handle(events);
            new_events.append(&mut batch.events);
            num_converted_events += batch.count_converted_fidl_events;
            num_ignored_events += batch.count_ignored_fidl_events;
            num_unexpected_events += batch.count_unexpected_fidl_events;
            let last_event_time_ns = batch.last_event_time_ns;

            let mut active_changed = false;
            let mut current_slot = 0i32;
            for ev in &new_events {
                if ev.type_ == uapi::EV_ABS as u16 && ev.code == uapi::ABS_MT_SLOT as u16 {
                    current_slot = ev.value;
                } else if ev.type_ == uapi::EV_ABS as u16
                    && ev.code == uapi::ABS_MT_TRACKING_ID as u16
                {
                    if ev.value < 0 {
                        active_changed |= dev.active_touch_slots.remove(&current_slot);
                    } else {
                        active_changed |= dev.active_touch_slots.insert(current_slot);
                    }
                }
            }

            let dispatch_touch = || {
                if let Some(dev_inspect_status) = &dev.inspect_status {
                    dev_inspect_status.count_total_received_events(num_received_events);
                    dev_inspect_status.count_total_ignored_events(num_ignored_events);
                    dev_inspect_status.count_total_unexpected_events(num_unexpected_events);
                    dev_inspect_status.count_total_converted_events(num_converted_events);
                    dev_inspect_status.count_total_generated_events(
                        new_events.len().try_into().unwrap(),
                        last_event_time_ns,
                    );
                } else {
                    log_warn!(
                        "unable to record inspect for device_id: {}, device_type: {}",
                        device_id,
                        dev.device_type
                    );
                }

                dev.open_files.lock().retain(|f| {
                    let Some(file) = f.upgrade() else {
                        log_warn!("Dropping input file for touch that failed to upgrade");
                        return false;
                    };
                    match &file.inspect_status {
                        Some(file_inspect_status) => {
                            file_inspect_status.count_received_events(num_received_events);
                            file_inspect_status.count_ignored_events(num_ignored_events);
                            file_inspect_status.count_unexpected_events(num_unexpected_events);
                            file_inspect_status.count_converted_events(num_converted_events);
                        }
                        None => {
                            log_warn!("unable to record inspect within the input file")
                        }
                    }
                    if !new_events.is_empty() {
                        // TODO(https://fxbug.dev/42075438): Reading from an `InputFile` should
                        // not provide access to events that occurred before the file was
                        // opened.
                        if let Some(file_inspect_status) = &file.inspect_status {
                            file_inspect_status.count_generated_events(
                                new_events.len().try_into().unwrap(),
                                last_event_time_ns,
                            );
                        }
                        file.add_events(new_events.clone().into_iter().collect());
                    }

                    true
                });
            };

            let dispatched = if let Some(lease) = &dev.shared_lease {
                let active_touch_slots = &dev.active_touch_slots;
                lease.sync_and_dispatch_if_relay_active(
                    expected_resume_gen,
                    |relay_state| {
                        if active_changed {
                            relay_state.touch_slots.clone_from(active_touch_slots);
                        }
                    },
                    dispatch_touch,
                )
            } else {
                dispatch_touch();
                true
            };

            fuchsia_trace::duration_end!("input", "starnix_process_per_device_touch_event");
            if !dispatched {
                dev.active_touch_slots.clear();
                if let InputDeviceType::Touch(_) = dev.device_type {
                    dev.device_type = InputDeviceType::Touch(
                        FuchsiaTouchEventToLinuxTouchEventConverter::create(),
                    );
                }
            }
        }
    }

    fn process_keyboard(
        self: &mut Self,
        request: KeyboardListenerRequest,
        expected_resume_gen: u64,
    ) {
        match request {
            KeyboardListenerRequest::OnKeyEvent { event, responder } => {
                fuchsia_trace::duration!("input", "starnix_process_keyboard_event");

                let Some(dev) =
                    self.get_device_mut(event.device_id, DEFAULT_KEYBOARD_DEVICE_ID, |t| {
                        matches!(t, InputDeviceType::Keyboard)
                    })
                else {
                    log_warn!(
                        "Received key event for device {:?} but neither it nor default keyboard device is registered",
                        event.device_id
                    );
                    self.num_unregistered_device_events.fetch_add(1, Ordering::Relaxed);
                    let _ = responder.send(KeyEventStatus::NotHandled);
                    return;
                };

                let new_events = parse_fidl_keyboard_event_to_linux_input_event(
                    &event,
                    uinput::uinput_running(),
                );

                // These counters are denominated in FIDL events, not uapi events: the
                // documented invariant is received = ignored + unexpected + converted (see
                // `InputDeviceStatus`). One FIDL key event converts to several uapi events
                // (the key itself plus a SYN), so only the *generated* counters take
                // `new_events.len()`.
                let (converted_events, ignored_events, generated_events) = match new_events.len() {
                    0 => (0u64, 1u64, 0u64),
                    len => (1u64, 0u64, len as u64),
                };
                let last_time = event.timestamp.unwrap_or(0);

                let mut active_changed = false;
                for ev in &new_events {
                    if ev.type_ == uapi::EV_KEY as u16 {
                        if ev.value == 0 {
                            active_changed |= dev.active_keyboard_keys.remove(&ev.code);
                        } else if ev.value == 1 {
                            active_changed |= dev.active_keyboard_keys.insert(ev.code);
                        }
                    }
                }

                let dispatch_keyboard = || {
                    if let Some(dev_inspect_status) = &dev.inspect_status {
                        dev_inspect_status.count_total_received_events(1);
                        dev_inspect_status.count_total_ignored_events(ignored_events);
                        dev_inspect_status.count_total_converted_events(converted_events);
                        // Guarded because `count_total_generated_events` *stores* the timestamp:
                        // calling it with a count of 0 would move
                        // `last_generated_uapi_event_timestamp_ns` on an event that generated
                        // nothing.
                        if generated_events > 0 {
                            dev_inspect_status
                                .count_total_generated_events(generated_events, last_time);
                        }
                    } else {
                        log_warn!("unable to record inspect for keyboard device");
                    }

                    dev.open_files.lock().retain(|f| {
                        let Some(file) = f.upgrade() else {
                            log_warn!("Dropping input file for keyboard that failed to upgrade");
                            return false;
                        };
                        match &file.inspect_status {
                            Some(file_inspect_status) => {
                                file_inspect_status.count_received_events(1);
                                file_inspect_status.count_ignored_events(ignored_events);
                                file_inspect_status.count_converted_events(converted_events);
                                if generated_events > 0 {
                                    file_inspect_status
                                        .count_generated_events(generated_events, last_time);
                                }
                            }
                            None => {
                                log_warn!("unable to record inspect within the input file")
                            }
                        }
                        if !new_events.is_empty() {
                            file.add_events(new_events.clone().into_iter().collect());
                        }

                        true
                    });
                };

                let dispatched = if let Some(lease) = &dev.shared_lease {
                    let active_keyboard_keys = &dev.active_keyboard_keys;
                    lease.sync_and_dispatch_if_relay_active(
                        expected_resume_gen,
                        |relay_state| {
                            if active_changed {
                                relay_state.keyboard_keys.clone_from(active_keyboard_keys);
                            }
                        },
                        dispatch_keyboard,
                    )
                } else {
                    dispatch_keyboard();
                    true
                };

                if !dispatched {
                    dev.active_keyboard_keys.clear();
                    let _ = responder.send(KeyEventStatus::NotHandled);
                } else {
                    let _ = responder.send(KeyEventStatus::Handled);
                }
            }
        }
    }

    fn process_device_listener_request(
        &mut self,
        current_task: &CurrentTask,
        request: fuiinput::DeviceListenerRequest,
        display_width: i32,
        display_height: i32,
    ) {
        match request {
            fuiinput::DeviceListenerRequest::OnDeviceChanged { event, control_handle: _ } => {
                let action = match event.action {
                    Some(fuiinput::Action::Added) => "add",
                    Some(fuiinput::Action::Removed) => "remove",
                    _ => "unknown",
                };
                fuchsia_trace::duration!(
                    "input",
                    "starnix_process_device_changed",
                    "action" => action
                );
                match event.action {
                    Some(fuiinput::Action::Added) => {
                        let (Some(device_id), Some(descriptor)) =
                            (event.device_id, event.descriptor)
                        else {
                            log_warn!("DeviceEvent missing device_id or descriptor");
                            return;
                        };
                        if let Err(e) = register_and_add_device(
                            current_task,
                            self,
                            device_id,
                            descriptor,
                            display_width,
                            display_height,
                        ) {
                            log_warn!("Failed to register dynamic device {}: {:?}", device_id, e);
                        }
                    }
                    Some(fuiinput::Action::Removed) => {
                        let Some(device_id) = event.device_id else {
                            log_warn!("DeviceEvent missing device_id");
                            return;
                        };
                        self.device_infos.lock().remove(&device_id);
                        self.remove_device(current_task, device_id);
                    }
                    action => {
                        log_warn!("Unexpected action in DeviceListener event: {:?}", action);
                    }
                }
            }
        }
    }

    fn process_media_button_event(
        &mut self,
        button_event: fuipolicy::MediaButtonsListenerRequest,
        power_was_pressed: bool,
        function_was_pressed: bool,
        volume_up_was_pressed: bool,
        volume_down_was_pressed: bool,
        expected_resume_gen: u64,
    ) -> (bool, bool, bool, bool) {
        let mut power_was_pressed_after = power_was_pressed;
        let mut function_was_pressed_after = function_was_pressed;
        let mut volume_up_was_pressed_after = volume_up_was_pressed;
        let mut volume_down_was_pressed_after = volume_down_was_pressed;
        match button_event {
            fuipolicy::MediaButtonsListenerRequest::OnEvent { mut event, responder } => {
                if let Some(trace_flow_id) = event.trace_flow_id {
                    fuchsia_trace::flow_end!(
                        "input",
                        "dispatch_media_buttons_to_listeners",
                        trace_flow_id.into()
                    );
                }
                fuchsia_trace::duration!("input", "starnix_process_media_button_event");

                let Some(dev) =
                    self.get_device_mut(event.device_id, DEFAULT_KEYBOARD_DEVICE_ID, |t| {
                        matches!(t, InputDeviceType::Keyboard)
                    })
                else {
                    log_warn!(
                        "Received media button event for device {:?} but neither it nor default keyboard device is registered",
                        event.device_id
                    );
                    self.num_unregistered_device_events.fetch_add(1, Ordering::Relaxed);
                    let _ = responder.send();
                    return (
                        power_was_pressed,
                        function_was_pressed,
                        volume_up_was_pressed,
                        volume_down_was_pressed,
                    );
                };

                let batch = parse_fidl_media_button_event(
                    &event,
                    power_was_pressed,
                    function_was_pressed,
                    volume_up_was_pressed,
                    volume_down_was_pressed,
                );

                power_was_pressed_after = batch.power_is_pressed;
                function_was_pressed_after = batch.function_is_pressed;
                volume_up_was_pressed_after = batch.volume_up_is_pressed;
                volume_down_was_pressed_after = batch.volume_down_is_pressed;

                let (converted_events, ignored_events, generated_events) = match batch.events.len()
                {
                    0 => (0u64, 1u64, 0u64),
                    len => {
                        if len % 2 == 1 {
                            log_warn!(
                                "unexpectedly received {} events: there should always be an even number of non-empty events.",
                                len
                            );
                        }
                        (1u64, 0u64, len as u64)
                    }
                };

                #[allow(clippy::collection_is_never_read)]
                let mut tracked_leases = vec![];
                if let Some(lease) = event.wake_lease.take() {
                    if let Some(status) = &dev.inspect_status {
                        tracked_leases.push(TrackedWakeLease::new(lease, status.clone()));
                    }
                }

                let mut active_changed = false;
                for ev in &batch.events {
                    if ev.type_ == uapi::EV_KEY as u16 {
                        if ev.value == 0 {
                            active_changed |= dev.active_media_buttons.remove(&ev.code);
                        } else if ev.value == 1 {
                            active_changed |= dev.active_media_buttons.insert(ev.code);
                        }
                    }
                }

                let dispatch_media_buttons = || {
                    if let Some(dev_inspect_status) = &dev.inspect_status {
                        dev_inspect_status.count_total_received_events(1);
                        dev_inspect_status.count_total_ignored_events(ignored_events);
                        dev_inspect_status.count_total_converted_events(converted_events);
                        dev_inspect_status.count_total_generated_events(
                            generated_events,
                            batch.event_time.into_nanos().try_into().unwrap(),
                        );
                    } else {
                        log_warn!("unable to record inspect for button device");
                    }

                    dev.open_files.lock().retain(|f| {
                        let Some(file) = f.upgrade() else {
                            log_warn!("Dropping input file for buttons that failed to upgrade");
                            return false;
                        };
                        match &file.inspect_status {
                            Some(file_inspect_status) => {
                                file_inspect_status.count_received_events(1);
                                file_inspect_status.count_ignored_events(ignored_events);
                                file_inspect_status.count_converted_events(converted_events);
                            }
                            None => {
                                log_warn!("unable to record inspect within the input file")
                            }
                        }
                        if !batch.events.is_empty() {
                            if let Some(file_inspect_status) = &file.inspect_status {
                                file_inspect_status.count_generated_events(
                                    generated_events,
                                    batch.event_time.into_nanos().try_into().unwrap(),
                                );
                            }
                            file.add_events(batch.events.clone());
                        }

                        true
                    });
                };

                let dispatched = if let Some(lease) = &dev.shared_lease {
                    let active_media_buttons = &dev.active_media_buttons;
                    lease.sync_and_dispatch_if_relay_active(
                        expected_resume_gen,
                        |relay_state| {
                            if active_changed {
                                relay_state.media_buttons.clone_from(active_media_buttons);
                            }
                        },
                        dispatch_media_buttons,
                    )
                } else {
                    dispatch_media_buttons();
                    true
                };

                if !dispatched {
                    dev.active_media_buttons.clear();
                    power_was_pressed_after = false;
                    function_was_pressed_after = false;
                    volume_up_was_pressed_after = false;
                    volume_down_was_pressed_after = false;
                }

                let _ = responder.send();
            }
            _ => { /* Ignore deprecated OnMediaButtonsEvent */ }
        }

        (
            power_was_pressed_after,
            function_was_pressed_after,
            volume_up_was_pressed_after,
            volume_down_was_pressed_after,
        )
    }

    fn process_touch_button_event(
        &mut self,
        button_event: fuipolicy::TouchButtonsListenerRequest,
        touch_buttons_were_pressed: &bit_vec::BitVec,
        expected_resume_gen: u64,
    ) -> bit_vec::BitVec {
        fuchsia_trace::duration!("input", "starnix_process_touch_button_event");
        match button_event {
            fuipolicy::TouchButtonsListenerRequest::OnEvent { mut event, responder } => {
                if let Some(trace_flow_id) = event.trace_flow_id {
                    fuchsia_trace::flow_end!(
                        "input",
                        "dispatch_touch_button_to_listeners",
                        trace_flow_id.into()
                    );
                }
                let device_id = match &event.device_info {
                    Some(TouchDeviceInfo { id: Some(id), .. }) => Some(*id),
                    _ => None,
                };

                let Some(dev) = self.get_device_mut(device_id, DEFAULT_TOUCH_DEVICE_ID, |t| {
                    matches!(t, InputDeviceType::Touch(_))
                }) else {
                    log_warn!(
                        "Received touch button event for device {:?} but neither it nor default touch device is registered",
                        device_id
                    );
                    self.num_unregistered_device_events.fetch_add(1, Ordering::Relaxed);
                    let _ = responder.send();
                    return touch_buttons_were_pressed.clone();
                };

                let batch = parse_fidl_touch_button_event(&event, touch_buttons_were_pressed);

                let (converted_events, ignored_events, generated_events) = match batch.events.len()
                {
                    0 => (0u64, 1u64, 0u64),
                    len => {
                        if len % 2 == 1 {
                            log_warn!(
                                "unexpectedly received {} events: there should always be an even number of non-empty events.",
                                len
                            );
                        }
                        (1u64, 0u64, len as u64)
                    }
                };

                #[allow(clippy::collection_is_never_read)]
                let mut tracked_leases = vec![];
                if let Some(lease) = event.wake_lease.take() {
                    if let Some(status) = &dev.inspect_status {
                        tracked_leases.push(TrackedWakeLease::new(lease, status.clone()));
                    }
                }

                let mut active_changed = false;
                for ev in &batch.events {
                    if ev.type_ == uapi::EV_KEY as u16 {
                        if ev.value == 0 {
                            active_changed |= dev.active_touch_buttons.remove(&ev.code);
                        } else if ev.value == 1 {
                            active_changed |= dev.active_touch_buttons.insert(ev.code);
                        }
                    }
                }

                let dispatch_touch_buttons = || {
                    if let Some(dev_inspect_status) = &dev.inspect_status {
                        dev_inspect_status.count_total_received_events(1);
                        dev_inspect_status.count_total_ignored_events(ignored_events);
                        dev_inspect_status.count_total_converted_events(converted_events);
                        dev_inspect_status.count_total_generated_events(
                            generated_events,
                            batch.event_time.into_nanos().try_into().unwrap(),
                        );
                    } else {
                        log_warn!("unable to record inspect for touch device");
                    }

                    dev.open_files.lock().retain(|f| {
                        let Some(file) = f.upgrade() else {
                            log_warn!("Dropping input file for touch that failed to upgrade");
                            return false;
                        };
                        match &file.inspect_status {
                            Some(file_inspect_status) => {
                                file_inspect_status.count_received_events(1);
                                file_inspect_status.count_ignored_events(ignored_events);
                                file_inspect_status.count_converted_events(converted_events);
                            }
                            None => {
                                log_warn!("unable to record inspect within the input file")
                            }
                        }
                        if !batch.events.is_empty() {
                            if let Some(file_inspect_status) = &file.inspect_status {
                                file_inspect_status.count_generated_events(
                                    generated_events,
                                    batch.event_time.into_nanos().try_into().unwrap(),
                                );
                            }
                            file.add_events(batch.events.clone());
                        }

                        true
                    });
                };

                let dispatched = if let Some(lease) = &dev.shared_lease {
                    let active_touch_buttons = &dev.active_touch_buttons;
                    lease.sync_and_dispatch_if_relay_active(
                        expected_resume_gen,
                        |relay_state| {
                            if active_changed {
                                relay_state.touch_buttons.clone_from(active_touch_buttons);
                            }
                        },
                        dispatch_touch_buttons,
                    )
                } else {
                    dispatch_touch_buttons();
                    true
                };

                let _ = responder.send();

                if !dispatched {
                    dev.active_touch_buttons.clear();
                    new_touch_buttons_bitvec()
                } else {
                    batch.touch_buttons
                }
            }
            fuipolicy::TouchButtonsListenerRequest::_UnknownMethod { ordinal, .. } => {
                log_warn!("Received an unknown method with ordinal {ordinal}");
                touch_buttons_were_pressed.clone()
            }
        }
    }

    fn process_mouse_event(
        self: &mut Self,
        mouse_events: Vec<FidlMouseEvent>,
        expected_resume_gen: u64,
    ) {
        fuchsia_trace::duration!("input", "starnix_process_mouse_event");
        for e in &mouse_events {
            if let Some(trace_flow_id) = e.trace_flow_id {
                fuchsia_trace::flow_end!("input", "dispatch_event_to_client", trace_flow_id.into());
            }
        }
        // TODO(https://fxbug.dev/563345995): `num_received_events` counts the whole
        // batch and `num_ignored_events` accumulates across devices, yet both are
        // recorded against every device in the loop below. With more than one mouse
        // device in use simultaneously these counters over-report and violate the
        // inspect invariants. Scope them per device before multi-mouse is supported.
        let num_received_events: u64 = mouse_events.len().try_into().unwrap();
        let mut num_ignored_events: u64 = 0;

        let (events_by_device, ignored_events) = group_mouse_events_by_device_id(mouse_events);
        num_ignored_events += ignored_events;

        for (device_id, mut events) in events_by_device {
            fuchsia_trace::duration_begin!("input", "starnix_process_per_device_mouse_event");

            let Some(dev) = self.get_device_mut(Some(device_id), DEFAULT_MOUSE_DEVICE_ID, |t| {
                matches!(t, InputDeviceType::Mouse(_))
            }) else {
                fuchsia_trace::duration_end!("input", "starnix_process_per_device_mouse_event");
                log_warn!(
                    "Received mouse event for unregistered device {} and default mouse device is missing",
                    device_id
                );
                self.num_unregistered_device_events
                    .fetch_add(events.len() as u64, Ordering::Relaxed);
                continue;
            };

            let mut num_converted_events: u64 = 0;
            let mut num_unexpected_events: u64 = 0;
            let mut new_events: VecDeque<uapi::input_event> = VecDeque::new();

            #[allow(clippy::collection_is_never_read)]
            let mut tracked_leases = vec![];
            for event in &mut events {
                if let Some(lease) = event.wake_lease.take() {
                    if let Some(status) = &dev.inspect_status {
                        tracked_leases.push(TrackedWakeLease::new(lease, status.clone()));
                    }
                }
            }

            let InputDeviceType::Mouse(ref mut converter) = dev.device_type else { unreachable!() };
            let mut batch = converter.handle(events);
            new_events.append(&mut batch.events);
            num_converted_events += batch.count_converted_events;
            num_ignored_events += batch.count_ignored_events;
            num_unexpected_events += batch.count_unexpected_events;
            let last_event_time_ns = batch.last_event_time_ns;

            let mut active_changed = false;
            for ev in &new_events {
                if ev.type_ == uapi::EV_KEY as u16 {
                    if ev.value == 0 {
                        active_changed |= dev.active_mouse_buttons.remove(&ev.code);
                    } else if ev.value == 1 {
                        active_changed |= dev.active_mouse_buttons.insert(ev.code);
                    }
                }
            }

            let dispatch_mouse = || {
                if let Some(dev_inspect_status) = &dev.inspect_status {
                    dev_inspect_status.count_total_received_events(num_received_events);
                    dev_inspect_status.count_total_ignored_events(num_ignored_events);
                    dev_inspect_status.count_total_unexpected_events(num_unexpected_events);
                    dev_inspect_status.count_total_converted_events(num_converted_events);
                    if !new_events.is_empty() {
                        dev_inspect_status.count_total_generated_events(
                            new_events.len().try_into().unwrap(),
                            last_event_time_ns,
                        );
                    }
                } else {
                    log_warn!(
                        "unable to record inspect for device_id: {}, device_type: {}",
                        device_id,
                        dev.device_type
                    );
                }

                let mut open_files = dev.open_files.lock();
                if !open_files.has_been_opened && !new_events.is_empty() {
                    open_files.buffered_events.extend(new_events.iter().copied());
                }
                open_files.retain(|f| {
                    let Some(file) = f.upgrade() else {
                        log_warn!("Dropping input file for mouse that failed to upgrade");
                        return false;
                    };
                    if let Some(file_inspect_status) = &file.inspect_status {
                        file_inspect_status.count_received_events(num_received_events);
                        file_inspect_status.count_ignored_events(num_ignored_events);
                        file_inspect_status.count_unexpected_events(num_unexpected_events);
                        file_inspect_status.count_converted_events(num_converted_events);
                    }
                    if !new_events.is_empty() {
                        if let Some(file_inspect_status) = &file.inspect_status {
                            file_inspect_status.count_generated_events(
                                new_events.len().try_into().unwrap(),
                                last_event_time_ns,
                            );
                        }
                        file.add_events(new_events.clone().into_iter().collect());
                    }
                    true
                });
            };

            let dispatched = if let Some(lease) = &dev.shared_lease {
                let active_mouse_buttons = &dev.active_mouse_buttons;
                lease.sync_and_dispatch_if_relay_active(
                    expected_resume_gen,
                    |relay_state| {
                        if active_changed {
                            relay_state.mouse_buttons.clone_from(active_mouse_buttons);
                        }
                    },
                    dispatch_mouse,
                )
            } else {
                dispatch_mouse();
                true
            };

            fuchsia_trace::duration_end!("input", "starnix_process_per_device_mouse_event");
            if !dispatched {
                dev.active_mouse_buttons.clear();
                if let InputDeviceType::Mouse(_) = dev.device_type {
                    dev.device_type = InputDeviceType::Mouse(
                        FuchsiaMouseEventToLinuxMouseEventConverter::create(),
                    );
                }
            }
        }
    }
}

fn setup_touch_relay(
    kernel: &Arc<Kernel>,
    event_proxy_mode: EventProxyMode,
    touch_source_client_end: ClientEnd<fuipointer::TouchSourceV2Marker>,
) -> (fuipointer::TouchSourceV2Proxy, ContainerWakingStream<fuipointer::TouchSourceV2EventStream>) {
    let touch_counter_name = "touch";
    let (touch_source_proxy, counter) = match event_proxy_mode {
        EventProxyMode::WakeContainer => {
            // Proxy the touch events through the Starnix runner. This allows touch events to
            // wake the container when it is suspended.
            let (touch_source_channel, counter) = create_proxy_for_wake_events_counter(
                touch_source_client_end.into_channel(),
                touch_counter_name.to_string(),
            );
            (
                fuipointer::TouchSourceV2Proxy::new(fidl::AsyncChannel::from_channel(
                    touch_source_channel,
                )),
                Some(counter),
            )
        }
        EventProxyMode::None => (touch_source_client_end.into_proxy(), None),
    };
    let waking_stream = ContainerWakingStream::new(
        kernel.suspend_resume_manager.add_message_counter(touch_counter_name, counter),
        touch_source_proxy.take_event_stream(),
    );
    (touch_source_proxy, waking_stream)
}

fn setup_keyboard_relay(
    keyboard: KeyboardSynchronousProxy,
    view_ref: fuiviews::ViewRef,
) -> (KeyboardListenerRequestStream, KeyboardSynchronousProxy) {
    let (keyboard_listener, event_stream) =
        fidl::endpoints::create_request_stream::<KeyboardListenerMarker>();
    if let Err(e) =
        keyboard.add_listener(view_ref, keyboard_listener, zx::MonotonicInstant::INFINITE)
    {
        log_warn!("Could not register keyboard listener: {:?}", e);
    }

    (event_stream, keyboard)
}

fn setup_button_relay(
    kernel: &Arc<Kernel>,
    registry_proxy: fuipolicy::DeviceListenerRegistrySynchronousProxy,
    event_proxy_mode: EventProxyMode,
) -> (
    ContainerWakingStream<fuipolicy::MediaButtonsListenerRequestStream>,
    ContainerWakingStream<fuipolicy::TouchButtonsListenerRequestStream>,
) {
    let media_buttons_name = "media buttons";
    let touch_buttons_name = "touch buttons";

    let (remote_media_button_client, remote_media_button_server) =
        fidl::endpoints::create_endpoints::<fuipolicy::MediaButtonsListenerMarker>();
    if let Err(e) =
        registry_proxy.register_listener(remote_media_button_client, zx::MonotonicInstant::INFINITE)
    {
        log_warn!("Failed to register media buttons listener: {:?}", e);
    }

    let (remote_touch_button_client, remote_touch_button_server) =
        fidl::endpoints::create_endpoints::<fuipolicy::TouchButtonsListenerMarker>();
    if let Err(e) = registry_proxy
        .register_touch_buttons_listener(remote_touch_button_client, zx::MonotonicInstant::INFINITE)
    {
        log_warn!("Failed to register touch buttons listener: {:?}", e);
    }

    let (
        local_media_buttons_listener_stream,
        media_buttons_counter,
        local_touch_buttons_listener_stream,
        touch_buttons_counter,
    ) = match event_proxy_mode {
        EventProxyMode::WakeContainer => {
            let (local_media_buttons_channel, media_buttons_counter) =
                create_proxy_for_wake_events_counter(
                    remote_media_button_server.into_channel(),
                    media_buttons_name.to_string(),
                );
            let local_media_buttons_listener_stream =
                fuipolicy::MediaButtonsListenerRequestStream::from_channel(
                    fidl::AsyncChannel::from_channel(local_media_buttons_channel),
                );

            let (local_touch_buttons_channel, touch_buttons_counter) =
                create_proxy_for_wake_events_counter(
                    remote_touch_button_server.into_channel(),
                    touch_buttons_name.to_string(),
                );
            let local_touch_buttons_listener_stream =
                fuipolicy::TouchButtonsListenerRequestStream::from_channel(
                    fidl::AsyncChannel::from_channel(local_touch_buttons_channel),
                );
            (
                local_media_buttons_listener_stream,
                Some(media_buttons_counter),
                local_touch_buttons_listener_stream,
                Some(touch_buttons_counter),
            )
        }
        EventProxyMode::None => (
            remote_media_button_server.into_stream(),
            None,
            remote_touch_button_server.into_stream(),
            None,
        ),
    };

    (
        ContainerWakingStream::new(
            kernel
                .suspend_resume_manager
                .add_message_counter(media_buttons_name, media_buttons_counter),
            local_media_buttons_listener_stream,
        ),
        ContainerWakingStream::new(
            kernel
                .suspend_resume_manager
                .add_message_counter(touch_buttons_name, touch_buttons_counter),
            local_touch_buttons_listener_stream,
        ),
    )
}

fn setup_device_listener_relay(
    kernel: &Arc<Kernel>,
    device_listener_server: ServerEnd<fuiinput::DeviceListenerMarker>,
    event_proxy_mode: EventProxyMode,
) -> ContainerWakingStream<fuiinput::DeviceListenerRequestStream> {
    let device_listener_name = "device listener";

    let (local_device_listener_stream, device_listener_counter) = match event_proxy_mode {
        EventProxyMode::WakeContainer => {
            let (local_device_listener_channel, device_listener_counter) =
                create_proxy_for_wake_events_counter(
                    device_listener_server.into_channel(),
                    device_listener_name.to_string(),
                );
            let local_device_listener_stream = fuiinput::DeviceListenerRequestStream::from_channel(
                fidl::AsyncChannel::from_channel(local_device_listener_channel),
            );
            (local_device_listener_stream, Some(device_listener_counter))
        }
        EventProxyMode::None => (device_listener_server.into_stream(), None),
    };

    ContainerWakingStream::new(
        kernel
            .suspend_resume_manager
            .add_message_counter(device_listener_name, device_listener_counter),
        local_device_listener_stream,
    )
}

pub(crate) fn resolve_input_id_fields(
    vendor: Option<u16>,
    product: Option<u16>,
    version: Option<u16>,
    fallback: uapi::input_id,
) -> (u16, u16, u16) {
    // Only apply synthetic Fuchsia defaults when both vendor and product are omitted; partial
    // descriptors default omitted fields to 0 so hardware devices never get hybrid Fuchsia IDs
    // or a forced version = 1.
    if vendor.is_none() && product.is_none() {
        (fallback.vendor, fallback.product, version.unwrap_or(fallback.version))
    } else {
        (vendor.unwrap_or(0), product.unwrap_or(0), version.unwrap_or(0))
    }
}

fn parse_input_id(
    info: Option<&fuiinput::DeviceInformation>,
    fallback: uapi::input_id,
) -> uapi::input_id {
    let Some(info) = info else {
        return fallback;
    };
    // Treat bus_type == 0 as unset, while preserving explicit Some(0) for
    // vendor_id and product_id (valid for virtual devices).
    let bustype = info
        .bus_type
        .map(|bus| bus.into_primitive())
        .filter(|&bus| bus != 0)
        .unwrap_or(fallback.bustype);
    let (vendor, product, version) = resolve_input_id_fields(
        info.vendor_id.map(|v| v as u16),
        info.product_id.map(|p| p as u16),
        info.version.map(|v| v as u16),
        fallback,
    );
    uapi::input_id { bustype, vendor, product, version }
}

fn parse_phys(info: Option<&fuiinput::DeviceInformation>) -> Option<String> {
    info.and_then(|info| info.physical_location.as_ref()).filter(|s| !s.is_empty()).cloned()
}

/// Inserts `info` into `device_infos` for `device_id`, merging any metadata inserted concurrently
/// (for example via `update_uinput_device`) into `info` so the registered `InputDevice` and map
/// entry share the same `InputDeviceInfoHandle`.
fn commit_new_device_info(
    device_infos: &LockDepMutex<
        SortedVecMap<DeviceId, InputDeviceInfoHandle>,
        InputRelayDeviceInfosLock,
    >,
    device_id: DeviceId,
    info: InputDeviceInfoHandle,
) {
    let mut device_infos = device_infos.lock();
    if let Some(concurrent_info) = device_infos.get(&device_id) {
        let updated = concurrent_info.lock().clone();
        let mut target = info.lock();
        target.input_id = updated.input_id;
        target.name = updated.name;
        if updated.phys.is_some() {
            target.phys = updated.phys;
        }
    }
    device_infos.insert(device_id, info);
}

fn register_and_add_device(
    current_task: &CurrentTask,
    devices_relay: &mut InputEventsRelay,
    device_id: u32,
    descriptor: fuiinput::DeviceDescriptor,
    display_width: i32,
    display_height: i32,
) -> Result<(), Errno> {
    let kernel = current_task.kernel();

    let lid_gate = descriptor
        .touch
        .as_ref()
        .map(|_| {
            LidTouchGate::for_relay_touchscreen(
                descriptor.device_information.as_ref().and_then(|i| i.product_name.as_deref()),
                devices_relay.lid.clone(),
                &devices_relay.lid_gate_config,
            )
        })
        .filter(|gate| gate.is_gated_touchscreen());

    // Composite devices are registered under their primary function only
    // (priority: touch > keyboard/consumer control > mouse).
    let (default_name, default_input_id, device_type) = if let Some(_touch) = &descriptor.touch {
        let name = descriptor
            .device_information
            .as_ref()
            .and_then(|info| info.product_name.clone())
            .unwrap_or_else(|| "starnix_touch".to_string());
        let input_id = parse_input_id(descriptor.device_information.as_ref(), TOUCH_INPUT_ID);
        (
            name,
            input_id,
            InputDeviceType::Touch(FuchsiaTouchEventToLinuxTouchEventConverter::create()),
        )
    } else if descriptor.keyboard.is_some() || descriptor.consumer_control.is_some() {
        let name = descriptor
            .device_information
            .as_ref()
            .and_then(|info| info.product_name.clone())
            .unwrap_or_else(|| "starnix_buttons".to_string());
        let input_id = parse_input_id(descriptor.device_information.as_ref(), KEYBOARD_INPUT_ID);
        (name, input_id, InputDeviceType::Keyboard)
    } else if descriptor.mouse.is_some() {
        let name = descriptor
            .device_information
            .as_ref()
            .and_then(|info| info.product_name.clone())
            .unwrap_or_else(|| "starnix_mouse".to_string());
        let input_id = parse_input_id(descriptor.device_information.as_ref(), MOUSE_INPUT_ID);
        (
            name,
            input_id,
            InputDeviceType::Mouse(FuchsiaMouseEventToLinuxMouseEventConverter::create()),
        )
    } else {
        return error!(ENOTSUP);
    };
    let (info, has_existing_info) = {
        let device_infos = devices_relay.device_infos.lock();
        if let Some(info) = device_infos.get(&device_id) {
            (info.clone(), true)
        } else {
            let phys = parse_phys(descriptor.device_information.as_ref());
            (InputDeviceInfo::new_with_phys(default_input_id, default_name, phys), false)
        }
    };

    let mut input_device = match &device_type {
        InputDeviceType::Touch(_) => InputDevice::new_touch(
            display_width,
            display_height,
            info.clone(),
            &format!("touch_device_{}", device_id),
            &kernel.inspect_node,
        ),
        InputDeviceType::Keyboard => InputDevice::new_keyboard(
            info.clone(),
            &format!("keyboard_device_{}", device_id),
            &kernel.inspect_node,
        ),
        InputDeviceType::Mouse(_) => InputDevice::new_mouse(
            info.clone(),
            &format!("mouse_device_{}", device_id),
            &kernel.inspect_node,
        ),
    };

    devices_relay.remove_device(current_task, device_id);

    // Collect minors already occupied in the relay range before mutating `SharedSourceDevices`
    // (`set_display_size`, `acquire_for_relay`, or `set_device_inspect_status`), so normal
    // capacity exhaustion returns `ENOSPC` without resetting an active direct-input lease's
    // buffered events.
    // Note: `DeviceRegistry` does not provide dynamic minor allocation or recycling for
    // `INPUT_MAJOR`, so minors are tracked and recycled locally here while skipping any
    // externally occupied char minors or `inputN`/`eventN` sysfs names.
    let used_minors: HashSet<u32> = devices_relay
        .devices
        .values()
        .map(|s| s.minor)
        .chain(
            kernel
                .device_registry
                .list_minor_devices(
                    DeviceMode::Char,
                    StarnixDeviceId::new_range(INPUT_MAJOR, crate::RELAY_MINOR_RANGE),
                )
                .into_iter()
                .map(|(devt, _)| devt.minor()),
        )
        .collect();
    if crate::RELAY_MINOR_RANGE.clone().all(|m| used_minors.contains(&m)) {
        return error!(ENOSPC);
    }

    if display_width > 0 && display_height > 0 {
        if let Some(shared) = &devices_relay.shared_source_devices {
            shared.set_display_size(Some((display_width, display_height)));
        }
    }

    let shared_lease = devices_relay.shared_source_devices.as_ref().map(|shared| {
        let lease = shared.acquire_for_relay(device_id);
        input_device.open_files = lease.open_files().clone();
        lease
    });
    input_device.open_files.lock().set_device_inspect_status(input_device.inspect_status.clone());

    let mut registered = None;
    for candidate_minor in crate::RELAY_MINOR_RANGE {
        if used_minors.contains(&candidate_minor) {
            continue;
        }
        match input_device.clone().register(kernel, candidate_minor) {
            Ok(dev) => {
                registered = Some((dev, candidate_minor));
                break;
            }
            Err(e) if e == errno!(EEXIST) || e == errno!(EBUSY) => continue,
            Err(e) => return Err(e),
        }
    }
    let (starnix_device, minor) = registered.ok_or_else(|| errno!(ENOSPC))?;

    if !has_existing_info {
        commit_new_device_info(&devices_relay.device_infos, device_id, info);
    }

    let device_state = DeviceState {
        device_type,
        open_files: input_device.open_files,
        inspect_status: Some(input_device.inspect_status),
        starnix_device: Some(starnix_device),
        shared_lease,
        minor,
        active_touch_slots: HashSet::new(),
        active_mouse_buttons: HashSet::new(),
        active_keyboard_keys: HashSet::new(),
        active_media_buttons: HashSet::new(),
        active_touch_buttons: HashSet::new(),
    };
    devices_relay.devices.insert(device_id, device_state);
    devices_relay.update_num_devices();
    if let Some(lid_gate) = lid_gate {
        devices_relay.lid_gates.insert(device_id, lid_gate);
    }
    Ok(())
}

/// Lifts active contacts on a touch device whose touches are currently dropped by [`LidTouchGate`],
/// and resets its converter so subsequent touches start cleanly once the gate opens.
fn lift_lid_gated_touches(dev: &mut DeviceState, expected_resume_gen: u64) {
    dev.device_type = InputDeviceType::Touch(FuchsiaTouchEventToLinuxTouchEventConverter::create());
    if dev.active_touch_slots.is_empty() {
        return;
    }
    let time = timeval_from_time(zx::MonotonicInstant::get());
    let mut events = Vec::new();
    for slot in dev.active_touch_slots.drain() {
        events.push(uapi::input_event {
            time,
            type_: uapi::EV_ABS as u16,
            code: uapi::ABS_MT_SLOT as u16,
            value: slot,
        });
        events.push(uapi::input_event {
            time,
            type_: uapi::EV_ABS as u16,
            code: uapi::ABS_MT_TRACKING_ID as u16,
            value: -1,
        });
    }
    events.push(uapi::input_event {
        time,
        type_: uapi::EV_KEY as u16,
        code: uapi::BTN_TOUCH as u16,
        value: 0,
    });
    events.push(uapi::input_event {
        time,
        type_: uapi::EV_SYN as u16,
        code: uapi::SYN_REPORT as u16,
        value: 0,
    });
    let dispatch_lift = || {
        dev.open_files.lock().retain(|f| {
            let Some(file) = f.upgrade() else {
                return false;
            };
            file.add_events(events.clone());
            true
        });
    };
    if let Some(lease) = &dev.shared_lease {
        lease.sync_and_dispatch_if_relay_active(
            expected_resume_gen,
            |relay_state| {
                relay_state.touch_slots.clear();
            },
            dispatch_lift,
        );
    } else {
        dispatch_lift();
    }
}

fn setup_mouse_relay(
    kernel: &Arc<Kernel>,
    event_proxy_mode: EventProxyMode,
    mouse_source_client_end: ClientEnd<fuipointer::MouseSourceV2Marker>,
) -> (fuipointer::MouseSourceV2Proxy, ContainerWakingStream<fuipointer::MouseSourceV2EventStream>) {
    let mouse_counter_name = "mouse";
    let (mouse_source_proxy, counter) = match event_proxy_mode {
        EventProxyMode::WakeContainer => {
            // Proxy the mouse events through the Starnix runner. This allows mouse events to
            // wake the container when it is suspended.
            let (mouse_source_channel, resume_event) = create_proxy_for_wake_events_counter(
                mouse_source_client_end.into_channel(),
                "mouse".to_string(),
            );
            (
                fuipointer::MouseSourceV2Proxy::new(fidl::AsyncChannel::from_channel(
                    mouse_source_channel,
                )),
                Some(resume_event),
            )
        }
        EventProxyMode::None => (mouse_source_client_end.into_proxy(), None),
    };

    let waking_stream = ContainerWakingStream::new(
        kernel.suspend_resume_manager.add_message_counter(mouse_counter_name, counter),
        mouse_source_proxy.take_event_stream(),
    );

    (mouse_source_proxy, waking_stream)
}

fn group_mouse_events_by_device_id(
    events: Vec<FidlMouseEvent>,
) -> (SortedVecMap<DeviceId, Vec<FidlMouseEvent>>, u64) {
    let mut events_by_device: SortedVecMap<u32, Vec<FidlMouseEvent>> = SortedVecMap::new();
    let mut ignored_events: u64 = 0;
    for e in events {
        match e {
            FidlMouseEvent { pointer_sample: Some(ref sample), .. } => {
                let id = sample.device_id.unwrap_or(DEFAULT_MOUSE_DEVICE_ID);
                if let Some(vec) = events_by_device.get_mut(&id) {
                    vec.push(e);
                } else {
                    events_by_device.insert(id, vec![e]);
                }
            }
            _ => {
                ignored_events += 1;
            }
        }
    }

    (events_by_device, ignored_events)
}

fn group_touch_events_by_device_id(
    events: Vec<FidlTouchEvent>,
) -> (SortedVecMap<DeviceId, Vec<FidlTouchEvent>>, u64) {
    let mut events_by_device: SortedVecMap<u32, Vec<FidlTouchEvent>> = SortedVecMap::new();
    let mut ignored_events: u64 = 0;
    for e in events {
        match e {
            FidlTouchEvent {
                pointer_sample: Some(TouchPointerSample { interaction: Some(id), .. }),
                ..
            } => {
                if let Some(vec) = events_by_device.get_mut(&id.device_id) {
                    vec.push(e);
                } else {
                    events_by_device.insert(id.device_id, vec![e]);
                }
            }
            _ => {
                ignored_events += 1;
            }
        }
    }

    (events_by_device, ignored_events)
}

#[cfg(test)]
pub async fn start_input_relays_for_test(
    current_task: &starnix_core::task::CurrentTask,
    event_proxy_mode: EventProxyMode,
) -> (
    Arc<InputEventsRelayHandle>,
    crate::InputDevice,
    crate::InputDevice,
    crate::InputDevice,
    starnix_core::vfs::FileHandle,
    starnix_core::vfs::FileHandle,
    starnix_core::vfs::FileHandle,
    fuipointer::TouchSourceV2RequestStream,
    fuipointer::MouseSourceV2RequestStream,
    fidl_fuchsia_ui_input3::KeyboardListenerProxy,
    fuipolicy::MediaButtonsListenerProxy,
    fuipolicy::TouchButtonsListenerProxy,
) {
    let inspector = fuchsia_inspect::Inspector::default();

    let touch_device = crate::InputDevice::new_touch(
        700,
        1200,
        crate::InputDeviceInfo::new(TOUCH_INPUT_ID, "starnix_touch".to_string()),
        "touch_device",
        inspector.root(),
    );
    let touch_file = touch_device.open_test(current_task).expect("Failed to create input file");

    let keyboard_device = crate::InputDevice::new_keyboard(
        crate::InputDeviceInfo::new(KEYBOARD_INPUT_ID, "starnix_buttons".to_string()),
        "keyboard_device",
        inspector.root(),
    );
    let keyboard_file =
        keyboard_device.open_test(current_task).expect("Failed to create input file");

    let mouse_device = crate::InputDevice::new_mouse(
        crate::InputDeviceInfo::new(MOUSE_INPUT_ID, "starnix_mouse".to_string()),
        "mouse_device",
        inspector.root(),
    );
    let mouse_file = mouse_device.open_test(current_task).expect("Failed to create input file");

    let (touch_source_client_end, touch_source_stream) =
        fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
    let (mouse_source_client_end, mouse_stream) =
        fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
    let (keyboard_proxy, mut keyboard_stream) =
        fidl::endpoints::create_sync_proxy_and_stream::<fidl_fuchsia_ui_input3::KeyboardMarker>();
    let view_ref_pair = fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
    let (device_registry_proxy, mut device_listener_stream) =
        fidl::endpoints::create_sync_proxy_and_stream::<fuipolicy::DeviceListenerRegistryMarker>();

    let (mut relay, relay_handle) = new_input_relay();
    // TODO(https://fxbug.dev/502662433): Default devices are no longer needed because
    // existing devices are enumerated via the DeviceIterator before start_relays().
    // Remove them in a follow-up change.
    relay.add_touch_device(
        DEFAULT_TOUCH_DEVICE_ID,
        touch_device.open_files.clone(),
        Some(touch_device.inspect_status.clone()),
    );
    relay.add_keyboard_device(
        DEFAULT_KEYBOARD_DEVICE_ID,
        keyboard_device.open_files.clone(),
        Some(keyboard_device.inspect_status.clone()),
    );
    relay.add_mouse_device(
        DEFAULT_MOUSE_DEVICE_ID,
        mouse_device.open_files.clone(),
        Some(mouse_device.inspect_status.clone()),
    );
    relay.start_relays(
        &current_task.kernel(),
        StartRelaysArgs {
            event_proxy_mode,
            touch_source_client_end,
            keyboard_proxy,
            mouse_source_client_end,
            view_ref: view_ref_pair.view_ref,
            registry_proxy: device_registry_proxy,
            device_listener_registry: None,
            display_width: 700,
            display_height: 1200,
        },
    );

    let keyboard_listener = match keyboard_stream.next().await {
        Some(Ok(fidl_fuchsia_ui_input3::KeyboardRequest::AddListener {
            view_ref: _,
            listener,
            responder,
        })) => {
            let _ = responder.send();
            listener.into_proxy()
        }
        _ => {
            panic!("Failed to get event");
        }
    };

    let media_buttons_listener = match device_listener_stream.next().await {
        Some(Ok(fuipolicy::DeviceListenerRegistryRequest::RegisterListener {
            listener,
            responder,
        })) => {
            let _ = responder.send();
            listener.into_proxy()
        }
        _ => {
            panic!("Failed to get event");
        }
    };

    let touch_buttons_listener = match device_listener_stream.next().await {
        Some(Ok(fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
            listener,
            responder,
        })) => {
            let _ = responder.send();
            listener.into_proxy()
        }
        _ => {
            panic!("Failed to get event");
        }
    };

    (
        relay_handle,
        touch_device,
        keyboard_device,
        mouse_device,
        touch_file,
        keyboard_file,
        mouse_file,
        touch_source_stream,
        mouse_stream,
        keyboard_listener,
        media_buttons_listener,
        touch_buttons_listener,
    )
}

#[cfg(test)]
mod test {
    use super::*;
    use anyhow::anyhow;
    use diagnostics_assertions::assert_data_tree;
    use fidl_fuchsia_input_report as fir;
    use fidl_fuchsia_ui_input::{
        MediaButtonsEvent, TouchButton, TouchButtonsEvent, TouchDeviceInfo,
    };
    use fidl_fuchsia_ui_input3 as fuiinput;
    use fuipointer::{
        EventPhase, MouseEvent, MousePointerSample, TouchEvent, TouchInteractionId,
        TouchPointerSample, TouchSourceV2Request, TouchSourceV2RequestStream,
    };
    use starnix_core::mm::MemoryAccessorExt as _;
    use starnix_core::task::CurrentTask;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::{FileHandle, FileObject, VecOutputBuffer};

    use starnix_types::time::timeval_from_time;
    use starnix_uapi::errors::{EAGAIN, Errno};
    use starnix_uapi::input_id;
    use starnix_uapi::open_flags::OpenFlags;
    use zerocopy::FromBytes as _;

    const INPUT_EVENT_SIZE: usize = std::mem::size_of::<uapi::input_event>();

    // Sends `touch_events` to the client stream and waits for `AcknowledgeEvents`.
    async fn answer_next_touch_watch_request(
        request_stream: &mut TouchSourceV2RequestStream,
        touch_events: Vec<TouchEvent>,
    ) {
        let control_handle = request_stream.control_handle();
        control_handle
            .send_on_touch_events(touch_events, 1)
            .expect("failure sending OnTouchEvents");
        match request_stream.next().await {
            Some(Ok(TouchSourceV2Request::AcknowledgeEvents { .. })) => {}
            unexpected_request => panic!("unexpected request {:?}", unexpected_request),
        }
    }

    // Sends `mouse_events` to the client stream and waits for `AcknowledgeEvents`.
    async fn answer_next_mouse_watch_request(
        request_stream: &mut fuipointer::MouseSourceV2RequestStream,
        mouse_events: Vec<MouseEvent>,
    ) {
        let control_handle = request_stream.control_handle();
        control_handle
            .send_on_mouse_events(mouse_events, 1)
            .expect("failure sending OnMouseEvents");
        match request_stream.next().await {
            Some(Ok(fuipointer::MouseSourceV2Request::AcknowledgeEvents { .. })) => {}
            unexpected_request => panic!("unexpected request {:?}", unexpected_request),
        }
    }

    fn make_empty_touch_event(device_id: u32) -> TouchEvent {
        TouchEvent {
            pointer_sample: Some(TouchPointerSample {
                interaction: Some(TouchInteractionId {
                    pointer_id: 0,
                    device_id,
                    interaction_id: 0,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_touch_event_with_phase_device_id(
        phase: EventPhase,
        pointer_id: u32,
        device_id: u32,
    ) -> TouchEvent {
        make_touch_event_with_phase_device_id_position(phase, pointer_id, device_id, 0.0, 0.0)
    }

    fn make_touch_event_with_phase_device_id_position(
        phase: EventPhase,
        pointer_id: u32,
        device_id: u32,
        x: f32,
        y: f32,
    ) -> TouchEvent {
        TouchEvent {
            timestamp: Some(0),
            pointer_sample: Some(TouchPointerSample {
                position_in_viewport: Some([x, y]),
                phase: Some(phase),
                interaction: Some(TouchInteractionId { pointer_id, device_id, interaction_id: 0 }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_mouse_wheel_event(scroll_v_ticks: i64, device_id: u32) -> MouseEvent {
        MouseEvent {
            timestamp: Some(0),
            pointer_sample: Some(MousePointerSample {
                device_id: Some(device_id),
                scroll_v: Some(scroll_v_ticks),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn read_uapi_events(file: &FileHandle, current_task: &CurrentTask) -> Vec<uapi::input_event> {
        std::iter::from_fn(|| {
            let mut event_bytes = VecOutputBuffer::new(INPUT_EVENT_SIZE);
            match file.read(current_task, &mut event_bytes) {
                Ok(INPUT_EVENT_SIZE) => Some(
                    uapi::input_event::read_from_bytes(Vec::from(event_bytes).as_slice())
                        .map_err(|_| anyhow!("failed to read input_event from buffer")),
                ),
                Ok(other_size) => {
                    Some(Err(anyhow!("got {} bytes (expected {})", other_size, INPUT_EVENT_SIZE)))
                }
                Err(Errno { code: EAGAIN, .. }) => None,
                Err(other_error) => Some(Err(anyhow!("read failed: {:?}", other_error))),
            }
        })
        .enumerate()
        .map(|(i, read_res)| match read_res {
            Ok(event) => event,
            Err(e) => panic!("unexpected result {:?} on iteration {}", e, i),
        })
        .collect()
    }

    fn create_test_touch_device(
        current_task: &CurrentTask,
        input_relay: Arc<InputEventsRelayHandle>,
        device_id: u32,
    ) -> FileHandle {
        let open_files: OpenedFiles = Default::default();
        input_relay.add_touch_device(device_id, open_files.clone(), None);
        let inspector = fuchsia_inspect::Inspector::default();
        let device_file = Arc::new(InputFile::new_touch(
            InputDeviceInfo::new(
                input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                "touch_device".to_string(),
            ),
            1000,
            1000,
            inspector.root(),
        ));
        open_files.lock().push(Arc::downgrade(&device_file));

        let root_namespace_node = current_task
            .lookup_path_from_root(".".into())
            .expect("failed to get namespace node for root");

        FileObject::new(
            &current_task,
            Box::new(crate::input_file::ArcInputFile(device_file)),
            root_namespace_node,
            OpenFlags::empty(),
        )
        .expect("FileObject::new failed")
    }

    fn make_uapi_input_event(ty: u32, code: u32, value: i32) -> uapi::input_event {
        uapi::input_event {
            time: timeval_from_time(zx::MonotonicInstant::from_nanos(0)),
            type_: ty as u16,
            code: code as u16,
            value,
        }
    }

    #[::fuchsia::test]
    async fn route_touch_event_by_device_id() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                input_relay,
                _touch_device,
                _keyboard_device,
                _mouse_device,
                input_file,
                _keyboard_file,
                _mouse_file,
                mut touch_source_stream,
                _mouse_source_stream,
                _keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            const DEVICE_ID: u32 = 10;

            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_touch_event_with_phase_device_id(EventPhase::Add, 1, DEVICE_ID)],
            )
            .await;

            // Wait for another `Watch` to ensure input_file done processing the first reply.
            // Use an empty `TouchEvent`, to minimize the chance that this event creates unexpected
            // `uapi::input_event`s.
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;

            // Consume all of the `uapi::input_event`s that are available.
            let events = read_uapi_events(&input_file, &current_task);
            // Default device should receive events because device id 10 falls back to default.
            assert_ne!(events.len(), 0);
            assert_eq!(input_relay.num_unregistered_device_events(), 0);

            // add a device, mock uinput.
            let device_id_10_file =
                create_test_touch_device(&current_task, input_relay.clone(), DEVICE_ID);

            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_touch_event_with_phase_device_id(EventPhase::Add, 1, DEVICE_ID)],
            )
            .await;

            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;

            let events = read_uapi_events(&input_file, &current_task);
            // Default device should not receive events because they matched device id 10.
            assert_eq!(events.len(), 0);

            let events = read_uapi_events(&device_id_10_file, &current_task);
            // file of device id 10 should receive events.
            assert_ne!(events.len(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn route_touch_event_with_wake_lease() {
        spawn_kernel_and_run(async move |current_task| {
            let (
                _input_relay,
                touch_device,
                _keyboard_device,
                _mouse_device,
                _input_file,
                _keyboard_file,
                _mouse_file,
                mut touch_source_stream,
                _mouse_source_stream,
                _keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            const DEVICE_ID: u32 = DEFAULT_TOUCH_DEVICE_ID;
            let mut event = make_touch_event_with_phase_device_id(EventPhase::Add, 1, DEVICE_ID);
            let (p1, _p2) = fidl::EventPair::create();
            event.wake_lease = Some(p1);

            answer_next_touch_watch_request(&mut touch_source_stream, vec![event]).await;

            // Wait for another `Watch` to ensure input_file done processing the first reply.
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;

            let status = &touch_device.inspect_status;
            assert_eq!(
                status
                    .total_events_with_wake_lease_count
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(
                status.active_wake_leases_count.load(std::sync::atomic::Ordering::Relaxed),
                0
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn route_touch_event_by_device_id_multi_device_events_in_one_sequence() {
        spawn_kernel_and_run(async move |current_task| {
            let (
                input_relay,
                _touch_device,
                _keyboard_device,
                _mouse_device,
                _input_file,
                _keyboard_file,
                _mouse_file,
                mut touch_source_stream,
                _mouse_source_stream,
                _keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            const DEVICE_ID_10: u32 = 10;
            const DEVICE_ID_11: u32 = 11;

            let device_id_10_file =
                create_test_touch_device(&current_task, input_relay.clone(), DEVICE_ID_10);
            crate::input_file::set_clock_id_for_test(
                &device_id_10_file,
                &current_task,
                uapi::CLOCK_MONOTONIC as i32,
            )
            .expect("set CLOCK_MONOTONIC");

            let device_id_11_file =
                create_test_touch_device(&current_task, input_relay.clone(), DEVICE_ID_11);
            crate::input_file::set_clock_id_for_test(
                &device_id_11_file,
                &current_task,
                uapi::CLOCK_MONOTONIC as i32,
            )
            .expect("set CLOCK_MONOTONIC");

            // 2 pointer down on different touch device.
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![
                    make_touch_event_with_phase_device_id_position(
                        EventPhase::Add,
                        1,
                        DEVICE_ID_10,
                        10.0,
                        20.0,
                    ),
                    make_touch_event_with_phase_device_id_position(
                        EventPhase::Add,
                        2,
                        DEVICE_ID_11,
                        30.0,
                        40.0,
                    ),
                ],
            )
            .await;

            answer_next_touch_watch_request(&mut touch_source_stream, vec![]).await;

            let events_10 = read_uapi_events(&device_id_10_file, &current_task);
            let events_11 = read_uapi_events(&device_id_11_file, &current_task);
            assert_eq!(events_10.len(), events_11.len());

            assert_eq!(
                events_10,
                vec![
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_SLOT, 0),
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_TRACKING_ID, 1),
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_POSITION_X, 10),
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_POSITION_Y, 20),
                    make_uapi_input_event(uapi::EV_KEY, uapi::BTN_TOUCH, 1),
                    make_uapi_input_event(uapi::EV_SYN, uapi::SYN_REPORT, 0),
                ]
            );

            assert_eq!(
                events_11,
                vec![
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_SLOT, 0),
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_TRACKING_ID, 2),
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_POSITION_X, 30),
                    make_uapi_input_event(uapi::EV_ABS, uapi::ABS_MT_POSITION_Y, 40),
                    make_uapi_input_event(uapi::EV_KEY, uapi::BTN_TOUCH, 1),
                    make_uapi_input_event(uapi::EV_SYN, uapi::SYN_REPORT, 0),
                ]
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn route_key_event_by_device_id() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                input_relay,
                _touch_device,
                _keyboard_device,
                _mouse_device,
                _touch_file,
                keyboard_file,
                _mouse_file,
                _touch_source_stream,
                _mouse_source_stream,
                keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            const DEVICE_ID: u32 = 10;

            let key_event = fuiinput::KeyEvent {
                timestamp: Some(0),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(DEVICE_ID),
                ..Default::default()
            };

            let _ = keyboard_listener.on_key_event(&key_event).await;

            let events = read_uapi_events(&keyboard_file, &current_task);
            // Default device should receive events because device id 10 falls back to default.
            assert_ne!(events.len(), 0);
            assert_eq!(input_relay.num_unregistered_device_events(), 0);

            // add a device, mock uinput.
            let open_files: OpenedFiles = Default::default();
            input_relay.add_keyboard_device(DEVICE_ID, open_files.clone(), None);
            let inspector = fuchsia_inspect::Inspector::default();
            let device_id_10_file = Arc::new(InputFile::new_keyboard(
                InputDeviceInfo::new(
                    input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                    "keyboard_10".to_string(),
                ),
                inspector.root(),
            ));
            open_files.lock().push(Arc::downgrade(&device_id_10_file));
            let root_namespace_node = current_task
                .lookup_path_from_root(".".into())
                .expect("failed to get namespace node for root");
            let device_id_10_file_object = FileObject::new(
                &current_task,
                Box::new(crate::input_file::ArcInputFile(device_id_10_file)),
                root_namespace_node,
                OpenFlags::empty(),
            )
            .expect("FileObject::new failed");

            let _ = keyboard_listener.on_key_event(&key_event).await;

            let events = read_uapi_events(&keyboard_file, &current_task);
            // Default device should not receive events because they matched device id 10.
            assert_eq!(events.len(), 0);

            let events = read_uapi_events(&device_id_10_file_object, &current_task);
            // file of device id 10 should receive events.
            assert_ne!(events.len(), 0);

            std::mem::drop(keyboard_listener); // Close Zircon channel.
        })
        .await;
    }

    #[::fuchsia::test]
    async fn route_media_button_event_by_device_id() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                input_relay,
                _touch_device,
                _keyboard_device,
                _mouse_device,
                _touch_file,
                keyboard_file,
                _mouse_file,
                _touch_source_stream,
                _mouse_source_stream,
                _keyboard_listener,
                media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            const DEVICE_ID: u32 = 10;

            let power_pressed_event = MediaButtonsEvent {
                volume: Some(0),
                mic_mute: Some(false),
                pause: Some(false),
                camera_disable: Some(false),
                power: Some(true),
                function: Some(false),
                device_id: Some(DEVICE_ID),
                ..Default::default()
            };

            let _ = media_buttons_listener.on_event(power_pressed_event).await;

            let events = read_uapi_events(&keyboard_file, &current_task);
            // Default device should receive events because device id 10 falls back to default.
            assert_ne!(events.len(), 0);
            assert_eq!(input_relay.num_unregistered_device_events(), 0);

            // add a device, mock uinput.
            let open_files: OpenedFiles = Default::default();
            input_relay.add_keyboard_device(DEVICE_ID, open_files.clone(), None);
            let inspector = fuchsia_inspect::Inspector::default();
            let device_id_10_file = Arc::new(InputFile::new_keyboard(
                InputDeviceInfo::new(
                    input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                    "keyboard_10".to_string(),
                ),
                inspector.root(),
            ));
            open_files.lock().push(Arc::downgrade(&device_id_10_file));
            let root_namespace_node = current_task
                .lookup_path_from_root(".".into())
                .expect("failed to get namespace node for root");
            let device_id_10_file_object = FileObject::new(
                &current_task,
                Box::new(crate::input_file::ArcInputFile(device_id_10_file)),
                root_namespace_node,
                OpenFlags::empty(),
            )
            .expect("FileObject::new failed");

            let power_released_event = MediaButtonsEvent {
                volume: Some(0),
                mic_mute: Some(false),
                pause: Some(false),
                camera_disable: Some(false),
                power: Some(false),
                function: Some(false),
                device_id: Some(DEVICE_ID),
                ..Default::default()
            };

            let _ = media_buttons_listener.on_event(power_released_event).await;

            let events = read_uapi_events(&keyboard_file, &current_task);
            // Default device should not receive events because they matched device id 10.
            assert_eq!(events.len(), 0);

            let events = read_uapi_events(&device_id_10_file_object, &current_task);
            // file of device id 10 should receive events.
            assert_ne!(events.len(), 0);

            std::mem::drop(media_buttons_listener); // Close Zircon channel.
        })
        .await;
    }

    #[::fuchsia::test]
    async fn route_touch_button_event_by_device_id() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                input_relay,
                _touch_device,
                _keyboard_device,
                _mouse_device,
                touch_file,
                _keyboard_file,
                _mouse_file,
                _touch_source_stream,
                _mouse_source_stream,
                _keyboard_listener,
                _media_buttons_listener,
                touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            const DEVICE_ID: u32 = 10;

            let palm_pressed_event: TouchButtonsEvent = TouchButtonsEvent {
                pressed_buttons: Some(vec![TouchButton::Palm]),
                device_info: Some(TouchDeviceInfo { id: Some(DEVICE_ID), ..Default::default() }),
                ..Default::default()
            };

            let _ = touch_buttons_listener.on_event(palm_pressed_event).await;

            let events = read_uapi_events(&touch_file, &current_task);
            // Default device should receive events because device id 10 falls back to default.
            assert_ne!(events.len(), 0);
            assert_eq!(input_relay.num_unregistered_device_events(), 0);

            // add a device, mock uinput.
            let device_id_10_file =
                create_test_touch_device(&current_task, input_relay.clone(), DEVICE_ID);

            let palm_released_event: TouchButtonsEvent = TouchButtonsEvent {
                pressed_buttons: Some(vec![]),
                device_info: Some(TouchDeviceInfo { id: Some(DEVICE_ID), ..Default::default() }),
                ..Default::default()
            };

            let _ = touch_buttons_listener.on_event(palm_released_event).await;

            let events = read_uapi_events(&touch_file, &current_task);
            // Default device should not receive events because they matched device id 10.
            assert_eq!(events.len(), 0);

            let events = read_uapi_events(&device_id_10_file, &current_task);
            // file of device id 10 should receive events.
            assert_ne!(events.len(), 0);

            std::mem::drop(touch_buttons_listener); // Close Zircon channel.
        })
        .await;
    }

    #[::fuchsia::test]
    async fn touch_device_multi_reader() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                _input_relay,
                touch_device,
                _keyboard_device,
                _mouse_device,
                touch_reader1,
                _keyboard_file,
                _mouse_file,
                mut touch_source_stream,
                _mouse_source_stream,
                _keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            let touch_reader2 =
                touch_device.open_test(&current_task).expect("Failed to create input file");

            const DEVICE_ID: u32 = DEFAULT_TOUCH_DEVICE_ID;

            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_touch_event_with_phase_device_id(EventPhase::Add, 1, DEVICE_ID)],
            )
            .await;

            // Wait for another `Watch` to ensure input_file done processing the first reply.
            // Use an empty `TouchEvent`, to minimize the chance that this event creates unexpected
            // `uapi::input_event`s.
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;

            // Consume all of the `uapi::input_event`s that are available.
            let events_from_reader1 = read_uapi_events(&touch_reader1, &current_task);
            let events_from_reader2 = read_uapi_events(&touch_reader2, &current_task);
            assert_ne!(events_from_reader1.len(), 0);
            assert_eq!(events_from_reader1.len(), events_from_reader2.len());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn keyboard_device_multi_reader() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                _input_relay,
                _touch_device,
                keyboard_device,
                _mouse_device,
                _touch_file,
                keyboard_reader1,
                _mouse_file,
                _touch_source_stream,
                _mouse_source_stream,
                keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            let keyboard_reader2 =
                keyboard_device.open_test(&current_task).expect("Failed to create input file");

            const DEVICE_ID: u32 = DEFAULT_KEYBOARD_DEVICE_ID;

            let key_event = fuiinput::KeyEvent {
                timestamp: Some(0),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(DEVICE_ID),
                ..Default::default()
            };

            let _ = keyboard_listener.on_key_event(&key_event).await;

            // Consume all of the `uapi::input_event`s that are available.
            let events_from_reader1 = read_uapi_events(&keyboard_reader1, &current_task);
            let events_from_reader2 = read_uapi_events(&keyboard_reader2, &current_task);
            assert_ne!(events_from_reader1.len(), 0);
            assert_eq!(events_from_reader1.len(), events_from_reader2.len());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn button_device_multi_reader() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                _input_relay,
                _touch_device,
                keyboard_device,
                _mouse_device,
                _touch_file,
                keyboard_reader1,
                _mouse_file,
                _touch_source_stream,
                _mouse_source_stream,
                _keyboard_listener,
                media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            let keyboard_reader2 =
                keyboard_device.open_test(&current_task).expect("Failed to create input file");

            const DEVICE_ID: u32 = DEFAULT_KEYBOARD_DEVICE_ID;

            let power_pressed_event = MediaButtonsEvent {
                volume: Some(0),
                mic_mute: Some(false),
                pause: Some(false),
                camera_disable: Some(false),
                power: Some(true),
                function: Some(false),
                device_id: Some(DEVICE_ID),
                ..Default::default()
            };

            let _ = media_buttons_listener.on_event(power_pressed_event).await;

            // Consume all of the `uapi::input_event`s that are available.
            let events_from_reader1 = read_uapi_events(&keyboard_reader1, &current_task);
            let events_from_reader2 = read_uapi_events(&keyboard_reader2, &current_task);
            assert_ne!(events_from_reader1.len(), 0);
            assert_eq!(events_from_reader1.len(), events_from_reader2.len());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn mouse_device_multi_reader() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.

            let (
                _input_relay,
                _touch_device,
                _keyboard_device,
                mouse_device,
                _touch_file,
                _keyboard_file,
                mouse_reader1,
                _touch_stream,
                mut mouse_stream,
                _keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::None).await;

            let mouse_reader2 =
                mouse_device.open_test(&current_task).expect("Failed to create input file");

            const DEVICE_ID: u32 = DEFAULT_MOUSE_DEVICE_ID;

            answer_next_mouse_watch_request(
                &mut mouse_stream,
                vec![make_mouse_wheel_event(1, DEVICE_ID)],
            )
            .await;

            // Wait for another `Watch` to ensure input_file done processing the first reply.
            // Use an empty `MouseEvent`, to minimize the chance that this event creates unexpected
            // `uapi::input_event`s.
            answer_next_mouse_watch_request(
                &mut mouse_stream,
                vec![make_mouse_wheel_event(0, DEVICE_ID)],
            )
            .await;

            // Consume all of the `uapi::input_event`s that are available.
            let events_from_reader1 = read_uapi_events(&mouse_reader1, &current_task);
            let events_from_reader2 = read_uapi_events(&mouse_reader2, &current_task);
            assert_ne!(events_from_reader1.len(), 0);
            assert_eq!(events_from_reader1.len(), events_from_reader2.len());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn input_message_counters() {
        spawn_kernel_and_run(async move |current_task| {
            // Set up resources.
            let kernel = current_task.kernel().clone();
            let (
                _input_relay,
                _touch_device,
                _keyboard_device,
                _mouse_device,
                _touch_file,
                keyboard_file,
                _mouse_file,
                _touch_source_stream,
                _mouse_source_stream,
                keyboard_listener,
                _media_buttons_listener,
                _touch_buttons_listener,
            ) = start_input_relays_for_test(&current_task, EventProxyMode::WakeContainer).await;

            const DEVICE_ID: u32 = DEFAULT_KEYBOARD_DEVICE_ID;

            let key_event = fuiinput::KeyEvent {
                timestamp: Some(0),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(DEVICE_ID),
                ..Default::default()
            };

            let _ = keyboard_listener.on_key_event(&key_event).await;

            let events = read_uapi_events(&keyboard_file, &current_task);
            assert_ne!(events.len(), 0);

            assert!(!kernel.suspend_resume_manager.has_nonzero_message_counter());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn dynamic_mouse_device_registers_and_unregisters_on_device_changed() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let (touch_source_client_end, _touch_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
            let (mouse_source_client_end, mut mouse_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
            let (keyboard_proxy, mut keyboard_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<fuiinput::KeyboardMarker>();
            let view_ref_pair =
                fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
            let (device_registry_proxy, mut device_listener_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fuipolicy::DeviceListenerRegistryMarker,
                >();
            let (input_device_registry_proxy, mut input_device_registry_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fidl_fuchsia_ui_input::DeviceListenerRegistryMarker,
                >();
            let (relay, relay_handle) = new_input_relay();
            relay.start_relays(
                &kernel,
                StartRelaysArgs {
                    event_proxy_mode: EventProxyMode::None,
                    touch_source_client_end,
                    keyboard_proxy,
                    mouse_source_client_end,
                    view_ref: view_ref_pair.view_ref,
                    registry_proxy: device_registry_proxy,
                    device_listener_registry: Some(input_device_registry_proxy),
                    display_width: 700,
                    display_height: 1200,
                },
            );

            let fuiinput::KeyboardRequest::AddListener { responder, .. } =
                keyboard_stream.next().await.unwrap().unwrap();
            let _ = responder.send();

            let fuipolicy::DeviceListenerRegistryRequest::RegisterListener { responder, .. } =
                device_listener_stream.next().await.unwrap().unwrap()
            else {
                panic!("expected DeviceListenerRegistry.RegisterListener");
            };
            let _ = responder.send();

            let fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
                responder,
                ..
            } = device_listener_stream.next().await.unwrap().unwrap()
            else {
                panic!("expected DeviceListenerRegistry.RegisterTouchButtonsListener");
            };
            let _ = responder.send();

            let fidl_fuchsia_ui_input::DeviceListenerRegistryRequest::RegisterListener {
                listener,
                responder,
            } = input_device_registry_stream.next().await.unwrap().unwrap()
            else {
                panic!("expected ui.input.DeviceListenerRegistry.RegisterListener");
            };
            let (iterator_client_end, mut iterator_stream) = fidl::endpoints::create_request_stream::<
                fidl_fuchsia_ui_input::DeviceIteratorMarker,
            >();
            responder.send(iterator_client_end).expect("send DeviceIterator");
            let fidl_fuchsia_ui_input::DeviceIteratorRequest::GetNext { responder } =
                iterator_stream.next().await.unwrap().unwrap();
            responder.send(&[]).expect("send empty existing devices batch");
            let device_listener_proxy = listener.into_proxy();

            const DYNAMIC_MOUSE_ID: u32 = 10;
            let mouse_dev_id = starnix_uapi::device_id::DeviceId::new(
                starnix_uapi::device_id::INPUT_MAJOR,
                crate::RELAY_MINOR_RANGE.start,
            );
            let sysfs_root = &kernel.device_registry.objects.root;
            let input_sysfs_path = format!("class/input/input{}", crate::RELAY_MINOR_RANGE.start);
            let event_sysfs_path = format!("class/input/event{}", crate::RELAY_MINOR_RANGE.start);

            let assert_registered = |expected: bool| {
                assert_eq!(
                    kernel
                        .device_registry
                        .get_device(mouse_dev_id, starnix_core::device::DeviceMode::Char)
                        .is_ok(),
                    expected
                );
                assert_eq!(sysfs_root.lookup(input_sysfs_path.as_str().into()).is_some(), expected);
                assert_eq!(sysfs_root.lookup(event_sysfs_path.as_str().into()).is_some(), expected);
            };
            assert_registered(false);

            // Adding a dynamic mouse device via DeviceListener registers both `inputN` and `eventN`.
            device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(DYNAMIC_MOUSE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        mouse: Some(fidl_fuchsia_ui_input::MouseDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_registered(true);

            // Mouse events arriving before the registered device is first opened are buffered and
            // flushed on first open (1 wheel event -> 2 uapi events: EV_REL + EV_SYN).
            answer_next_mouse_watch_request(
                &mut mouse_stream,
                vec![make_mouse_wheel_event(1, DYNAMIC_MOUSE_ID)],
            )
            .await;
            answer_next_mouse_watch_request(
                &mut mouse_stream,
                vec![make_mouse_wheel_event(0, DYNAMIC_MOUSE_ID)],
            )
            .await;
            let root_namespace_node = current_task
                .lookup_path_from_root(".".into())
                .expect("failed to get namespace node for root");
            let file_ops = kernel
                .device_registry
                .open_device(
                    &current_task,
                    &root_namespace_node,
                    starnix_uapi::open_flags::OpenFlags::empty(),
                    mouse_dev_id,
                    starnix_core::device::DeviceMode::Char,
                )
                .expect("open dynamic mouse device");
            let mouse_file = starnix_core::vfs::FileObject::new(
                &current_task,
                file_ops,
                root_namespace_node,
                starnix_uapi::open_flags::OpenFlags::empty(),
            )
            .expect("FileObject::new failed");
            assert_eq!(read_uapi_events(&mouse_file, &current_task).len(), 2);

            // Removing the dynamic mouse device unregisters both `inputN` and `eventN`.
            device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(DYNAMIC_MOUSE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Removed),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Removed)");
            while relay_handle.num_devices() != 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_registered(false);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn events_dropped_and_counted_when_no_default_device_registered() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let (touch_source_client_end, mut touch_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
            let (mouse_source_client_end, mut mouse_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
            let (keyboard_proxy, mut keyboard_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<fuiinput::KeyboardMarker>();
            let view_ref_pair =
                fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
            let (device_registry_proxy, mut device_listener_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fuipolicy::DeviceListenerRegistryMarker,
                >();

            let inspector = fuchsia_inspect::Inspector::default();
            let (relay, relay_handle) = new_input_relay();
            let relay = relay.with_inspect_node(inspector.root());
            relay.start_relays(
                &kernel,
                StartRelaysArgs {
                    event_proxy_mode: EventProxyMode::None,
                    touch_source_client_end,
                    keyboard_proxy,
                    mouse_source_client_end,
                    view_ref: view_ref_pair.view_ref,
                    registry_proxy: device_registry_proxy,
                    device_listener_registry: None,
                    display_width: 0,
                    display_height: 0,
                },
            );

            let keyboard_listener = match keyboard_stream.next().await {
                Some(Ok(fidl_fuchsia_ui_input3::KeyboardRequest::AddListener {
                    listener,
                    responder,
                    ..
                })) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get AddListener event"),
            };
            let media_buttons_listener = match device_listener_stream.next().await {
                Some(Ok(fuipolicy::DeviceListenerRegistryRequest::RegisterListener {
                    listener,
                    responder,
                })) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get RegisterListener event"),
            };
            let touch_buttons_listener = match device_listener_stream.next().await {
                Some(Ok(
                    fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
                        listener,
                        responder,
                    },
                )) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get RegisterTouchButtonsListener event"),
            };

            const UNREGISTERED_ID: u32 = 42;

            // 1. Key event with unregistered ID and no default keyboard device.
            let key_event = fidl_fuchsia_ui_input3::KeyEvent {
                timestamp: Some(0),
                type_: Some(fidl_fuchsia_ui_input3::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(UNREGISTERED_ID),
                ..Default::default()
            };
            let status = keyboard_listener.on_key_event(&key_event).await.unwrap();
            assert_eq!(status, KeyEventStatus::NotHandled);
            assert_eq!(relay_handle.num_unregistered_device_events(), 1);

            // 2. Media button event with unregistered ID and no default keyboard device.
            let media_event = MediaButtonsEvent {
                volume: Some(0),
                power: Some(true),
                device_id: Some(UNREGISTERED_ID),
                ..Default::default()
            };
            let _ = media_buttons_listener.on_event(media_event).await;
            assert_eq!(relay_handle.num_unregistered_device_events(), 2);

            // 3. Touch button event with unregistered ID and no default touch device.
            let touch_btn_event = TouchButtonsEvent {
                pressed_buttons: Some(vec![TouchButton::Palm]),
                device_info: Some(TouchDeviceInfo {
                    id: Some(UNREGISTERED_ID),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let _ = touch_buttons_listener.on_event(touch_btn_event).await;
            assert_eq!(relay_handle.num_unregistered_device_events(), 3);

            // 4. Touch event with unregistered ID and no default touch device.
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_touch_event_with_phase_device_id(EventPhase::Add, 1, UNREGISTERED_ID)],
            )
            .await;
            answer_next_touch_watch_request(&mut touch_source_stream, vec![]).await;
            assert_eq!(relay_handle.num_unregistered_device_events(), 4);

            // 5. Mouse event with unregistered ID and no default mouse device.
            answer_next_mouse_watch_request(
                &mut mouse_stream,
                vec![make_mouse_wheel_event(1, UNREGISTERED_ID)],
            )
            .await;
            assert_eq!(relay_handle.num_unregistered_device_events(), 5);

            assert_data_tree!(inspector, root: contains {
                input_events_relay: {
                    num_unregistered_device_events: 5u64,
                    num_devices: 0u64,
                    device_listener_registered: false,
                }
            });
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_opened_files_state_bounding_and_buffering() {
        let mut state = OpenedFilesState::default();
        let dummy_event = uapi::input_event {
            time: uapi::timeval { tv_sec: 0, tv_usec: 0 },
            type_: uapi::EV_KEY as u16,
            code: 1,
            value: 1,
        };
        // Dispatch batch that fits within MAX_PRE_OPEN_BUFFERED_EVENTS (1024)
        let batch = vec![dummy_event; 1000];
        assert!(state.dispatch_events(&batch));
        assert_eq!(state.buffered_events.len(), 1000);

        // Dispatch a batch that exceeds remaining space (24); entire batch should be dropped
        let overflow_batch = vec![dummy_event; 50];
        assert!(!state.dispatch_events(&overflow_batch));
        assert_eq!(state.buffered_events.len(), 1000);

        // Flushing buffered pre-open events into the first opened InputFile via on_file_opened
        let inspector = fuchsia_inspect::Inspector::default();
        let file1 = Arc::new(InputFile::new_keyboard(
            InputDeviceInfo::new(
                uapi::input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                "keyboard_1".to_string(),
            ),
            inspector.root(),
        ));
        file1.init_inspect_status();
        state.on_file_opened(&file1);

        assert_eq!(file1.read_events(2000).len(), 1000);
        assert_eq!(
            file1
                .inspect_status
                .as_ref()
                .unwrap()
                .uapi_events_generated_count
                .load(Ordering::Relaxed),
            1000
        );

        // A second opened file should not receive the flushed pre-open events
        let file2 = Arc::new(InputFile::new_keyboard(
            InputDeviceInfo::new(
                uapi::input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                "keyboard_2".to_string(),
            ),
            inspector.root(),
        ));
        file2.init_inspect_status();
        state.on_file_opened(&file2);

        assert!(file2.read_events(2000).is_empty());
        assert_eq!(
            file2
                .inspect_status
                .as_ref()
                .unwrap()
                .uapi_events_generated_count
                .load(Ordering::Relaxed),
            0
        );
    }

    #[::fuchsia::test]
    fn test_input_device_dispatch_events_and_inspect_counters() {
        let inspector = fuchsia_inspect::Inspector::default();
        let input_device = InputDevice::new_keyboard(
            InputDeviceInfo::new(
                uapi::input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                "test_keyboard".to_string(),
            ),
            "test_keyboard",
            inspector.root(),
        );

        // 1. Dispatch events prior to any files being opened (buffered and counted)
        let pre_open_event = uapi::input_event {
            time: uapi::timeval { tv_sec: 1, tv_usec: 0 },
            type_: uapi::EV_KEY as u16,
            code: 10,
            value: 1,
        };
        let _ = input_device.open_files.lock().dispatch_events(&[pre_open_event]);
        assert_eq!(
            input_device.inspect_status.total_uapi_events_generated_count.load(Ordering::Relaxed),
            1
        );

        // 2. Open first file; receives buffered pre-open event and updates its inspect counter
        let _file_ops1 = input_device.open_internal();
        let file1 = input_device.open_files.lock()[0].upgrade().expect("file1 upgraded");
        assert_eq!(file1.read_events(10).len(), 1);
        assert_eq!(
            file1
                .inspect_status
                .as_ref()
                .unwrap()
                .uapi_events_generated_count
                .load(Ordering::Relaxed),
            1
        );

        // 3. Open second file; does NOT receive flushed pre-open event
        let _file_ops2 = input_device.open_internal();
        let file2 = input_device.open_files.lock()[1].upgrade().expect("file2 upgraded");
        assert!(file2.read_events(10).is_empty());
        assert_eq!(
            file2
                .inspect_status
                .as_ref()
                .unwrap()
                .uapi_events_generated_count
                .load(Ordering::Relaxed),
            0
        );

        // 4. Dispatch events while files are open; delivers to both files and updates counters
        let live_event = uapi::input_event {
            time: uapi::timeval { tv_sec: 2, tv_usec: 0 },
            type_: uapi::EV_KEY as u16,
            code: 20,
            value: 1,
        };
        let _ = input_device.open_files.lock().dispatch_events(&[live_event]);

        assert_eq!(file1.read_events(10).len(), 1);
        assert_eq!(file2.read_events(10).len(), 1);

        let total_device_events =
            input_device.inspect_status.total_uapi_events_generated_count.load(Ordering::Relaxed);
        let file1_events = file1
            .inspect_status
            .as_ref()
            .unwrap()
            .uapi_events_generated_count
            .load(Ordering::Relaxed);
        let file2_events = file2
            .inspect_status
            .as_ref()
            .unwrap()
            .uapi_events_generated_count
            .load(Ordering::Relaxed);

        assert_eq!(total_device_events, 2);
        assert_eq!(file1_events, 2);
        assert_eq!(file2_events, 1);
    }

    #[::fuchsia::test]
    fn test_set_device_inspect_status_credits_buffered_events_on_replacement() {
        let inspector = fuchsia_inspect::Inspector::default();
        let status1 = InputDeviceStatus::new(inspector.root().create_child("dev1"));
        let status2 = InputDeviceStatus::new(inspector.root().create_child("dev2"));

        let mut state = OpenedFilesState::default();
        state.set_device_inspect_status(status1.clone());

        let ev = uapi::input_event {
            time: uapi::timeval { tv_sec: 3, tv_usec: 0 },
            type_: uapi::EV_KEY as u16,
            code: uapi::KEY_A as u16,
            value: 1,
        };
        assert!(state.dispatch_events(&[ev, ev]));
        assert_eq!(status1.total_uapi_events_generated_count.load(Ordering::Relaxed), 2);

        // Re-setting the exact same `Arc` must not double-credit `buffered_events`.
        state.set_device_inspect_status(status1.clone());
        assert_eq!(status1.total_uapi_events_generated_count.load(Ordering::Relaxed), 2);

        // Replacing with a distinct `InputDeviceStatus` must credit `buffered_events.len()`.
        state.set_device_inspect_status(status2.clone());
        assert_eq!(status2.total_uapi_events_generated_count.load(Ordering::Relaxed), 2);
    }

    #[::fuchsia::test]
    async fn test_direct_input_coordination_suppresses_scenic_events() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let inspector = fuchsia_inspect::Inspector::default();

            let touch_device = crate::InputDevice::new_touch(
                700,
                1200,
                crate::InputDeviceInfo::new(TOUCH_INPUT_ID, "starnix_touch".to_string()),
                "touch_device",
                inspector.root(),
            );
            let touch_file =
                touch_device.open_test(&current_task).expect("Failed to create input file");

            let keyboard_device = crate::InputDevice::new_keyboard(
                crate::InputDeviceInfo::new(KEYBOARD_INPUT_ID, "starnix_keyboard".to_string()),
                "keyboard_device",
                inspector.root(),
            );
            let keyboard_file =
                keyboard_device.open_test(&current_task).expect("Failed to create input file");

            let mouse_device = crate::InputDevice::new_mouse(
                crate::InputDeviceInfo::new(MOUSE_INPUT_ID, "starnix_mouse".to_string()),
                "mouse_device",
                inspector.root(),
            );
            let mouse_file =
                mouse_device.open_test(&current_task).expect("Failed to create input file");

            let (touch_source_client_end, mut touch_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
            let (mouse_source_client_end, mut mouse_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
            let (keyboard_proxy, mut keyboard_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<fuiinput::KeyboardMarker>();
            let view_ref_pair =
                fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
            let (device_registry_proxy, mut device_listener_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fuipolicy::DeviceListenerRegistryMarker,
                >();

            let (mut relay, _relay_handle) = new_input_relay();
            relay.add_touch_device(
                DEFAULT_TOUCH_DEVICE_ID,
                touch_device.open_files.clone(),
                Some(touch_device.inspect_status.clone()),
            );
            relay.add_keyboard_device(
                DEFAULT_KEYBOARD_DEVICE_ID,
                keyboard_device.open_files.clone(),
                Some(keyboard_device.inspect_status.clone()),
            );
            relay.add_mouse_device(
                DEFAULT_MOUSE_DEVICE_ID,
                mouse_device.open_files.clone(),
                Some(mouse_device.inspect_status.clone()),
            );

            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            direct_input.set_ownership_active(true);
            assert!(direct_input.is_ownership_active());
            let relay = relay.with_direct_input_manager(direct_input.clone());

            relay.start_relays(
                &current_task.kernel(),
                StartRelaysArgs {
                    event_proxy_mode: EventProxyMode::None,
                    touch_source_client_end,
                    keyboard_proxy,
                    mouse_source_client_end,
                    view_ref: view_ref_pair.view_ref,
                    registry_proxy: device_registry_proxy,
                    device_listener_registry: None,
                    display_width: 700,
                    display_height: 1200,
                },
            );

            let keyboard_listener = match keyboard_stream.next().await {
                Some(Ok(fuiinput::KeyboardRequest::AddListener {
                    listener, responder, ..
                })) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get keyboard listener"),
            };

            if let Some(Ok(fuipolicy::DeviceListenerRegistryRequest::RegisterListener {
                responder,
                ..
            })) = device_listener_stream.next().await
            {
                let _ = responder.send();
            }
            if let Some(Ok(
                fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
                    responder,
                    ..
                },
            )) = device_listener_stream.next().await
            {
                let _ = responder.send();
            }

            const DEVICE_ID: u32 = DEFAULT_TOUCH_DEVICE_ID;
            let event1 = make_touch_event_with_phase_device_id(EventPhase::Add, 1, DEVICE_ID);

            // While direct_input ownership is active, Scenic touch, mouse, and keyboard events must be suppressed
            answer_next_touch_watch_request(&mut touch_source_stream, vec![event1]).await;
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;
            let touch_received = read_uapi_events(&touch_file, &current_task);
            assert!(
                touch_received.is_empty(),
                "Touch events must be suppressed while direct input ownership is active"
            );

            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(1, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(0, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            let mouse_received = read_uapi_events(&mouse_file, &current_task);
            assert!(
                mouse_received.is_empty(),
                "Mouse events must be suppressed while direct input ownership is active"
            );

            let key_event1 = fuiinput::KeyEvent {
                timestamp: Some(10),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(DEFAULT_KEYBOARD_DEVICE_ID),
                ..Default::default()
            };
            let status = keyboard_listener.on_key_event(&key_event1).await.unwrap();
            assert_eq!(status, KeyEventStatus::NotHandled);
            let key_received = read_uapi_events(&keyboard_file, &current_task);
            assert!(
                key_received.is_empty(),
                "Keyboard events must be suppressed while direct input ownership is active"
            );

            // Pause direct input ownership (e.g. lost ownership to Scenic)
            direct_input.pause();
            assert!(!direct_input.is_ownership_active());

            // Now send Scenic touch, mouse, and keyboard events; they should NOT be suppressed
            let event2 = make_touch_event_with_phase_device_id(EventPhase::Add, 2, DEVICE_ID);
            answer_next_touch_watch_request(&mut touch_source_stream, vec![event2]).await;
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;
            let touch_received_after = read_uapi_events(&touch_file, &current_task);
            assert!(
                !touch_received_after.is_empty(),
                "Touch events must be processed after direct input ownership is paused"
            );

            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(1, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(0, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            let mouse_received_after = read_uapi_events(&mouse_file, &current_task);
            assert!(
                !mouse_received_after.is_empty(),
                "Mouse events must be processed after direct input ownership is paused"
            );

            let key_event2 = fuiinput::KeyEvent {
                timestamp: Some(20),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::B),
                device_id: Some(DEFAULT_KEYBOARD_DEVICE_ID),
                ..Default::default()
            };
            let status2 = keyboard_listener.on_key_event(&key_event2).await.unwrap();
            assert_eq!(status2, KeyEventStatus::Handled);
            let key_received_after = read_uapi_events(&keyboard_file, &current_task);
            assert!(
                !key_received_after.is_empty(),
                "Keyboard events must be processed after direct input ownership is paused"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_relay_handoff_flushes_releases() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let inspector = fuchsia_inspect::Inspector::default();

            let touch_device = crate::InputDevice::new_touch(
                700,
                1200,
                crate::InputDeviceInfo::new(TOUCH_INPUT_ID, "starnix_touch".to_string()),
                "touch_device",
                inspector.root(),
            );
            let touch_file =
                touch_device.open_test(&current_task).expect("Failed to create input file");

            let keyboard_device = crate::InputDevice::new_keyboard(
                crate::InputDeviceInfo::new(KEYBOARD_INPUT_ID, "starnix_keyboard".to_string()),
                "keyboard_device",
                inspector.root(),
            );
            let keyboard_file =
                keyboard_device.open_test(&current_task).expect("Failed to create input file");

            let (touch_source_client_end, mut touch_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
            let (mouse_source_client_end, _mouse_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
            let (keyboard_proxy, mut keyboard_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<fuiinput::KeyboardMarker>();
            let view_ref_pair =
                fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
            let (device_registry_proxy, mut device_listener_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fuipolicy::DeviceListenerRegistryMarker,
                >();

            let (mut relay, _relay_handle) = new_input_relay();
            relay.add_touch_device(
                DEFAULT_TOUCH_DEVICE_ID,
                touch_device.open_files.clone(),
                Some(touch_device.inspect_status.clone()),
            );
            relay.add_keyboard_device(
                DEFAULT_KEYBOARD_DEVICE_ID,
                keyboard_device.open_files.clone(),
                Some(keyboard_device.inspect_status.clone()),
            );

            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            // Initially direct input ownership is inactive
            assert!(!direct_input.is_ownership_active());
            let relay = relay.with_direct_input_manager(direct_input.clone());

            relay.start_relays(
                &current_task.kernel(),
                StartRelaysArgs {
                    event_proxy_mode: EventProxyMode::None,
                    touch_source_client_end,
                    keyboard_proxy,
                    mouse_source_client_end,
                    view_ref: view_ref_pair.view_ref,
                    registry_proxy: device_registry_proxy,
                    device_listener_registry: None,
                    display_width: 700,
                    display_height: 1200,
                },
            );

            let keyboard_listener = match keyboard_stream.next().await {
                Some(Ok(fuiinput::KeyboardRequest::AddListener {
                    listener, responder, ..
                })) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get keyboard listener"),
            };

            let media_buttons_proxy = match device_listener_stream.next().await {
                Some(Ok(fuipolicy::DeviceListenerRegistryRequest::RegisterListener {
                    listener,
                    responder,
                    ..
                })) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get media buttons listener"),
            };
            let touch_buttons_proxy = match device_listener_stream.next().await {
                Some(Ok(
                    fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
                        listener,
                        responder,
                        ..
                    },
                )) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get touch buttons listener"),
            };

            const DEVICE_ID: u32 = DEFAULT_TOUCH_DEVICE_ID;
            // Send touch Add event while Scenic owns input
            let event1 = make_touch_event_with_phase_device_id(EventPhase::Add, 1, DEVICE_ID);
            answer_next_touch_watch_request(&mut touch_source_stream, vec![event1]).await;
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;

            let touch_received = read_uapi_events(&touch_file, &current_task);
            assert!(
                !touch_received.is_empty(),
                "Touch events should be received when direct input is inactive"
            );
            // Verify slot is active (BTN_TOUCH down)
            assert!(touch_received.iter().any(|e| e.type_ == uapi::EV_KEY as u16
                && e.code == uapi::BTN_TOUCH as u16
                && e.value == 1));

            // Press a keyboard key while Scenic owns input
            let key_event1 = fuiinput::KeyEvent {
                timestamp: Some(10),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(DEFAULT_KEYBOARD_DEVICE_ID),
                ..Default::default()
            };
            let status = keyboard_listener.on_key_event(&key_event1).await.unwrap();
            assert_eq!(status, KeyEventStatus::Handled);
            let key_received = read_uapi_events(&keyboard_file, &current_task);
            assert!(
                !key_received.is_empty(),
                "Keyboard events should be received when direct input is inactive"
            );
            assert!(key_received.iter().any(|e| e.type_ == uapi::EV_KEY as u16
                && e.code == uapi::KEY_A as u16
                && e.value == 1));

            // Now activate direct input ownership (Scenic -> Direct handoff)
            direct_input.set_ownership_active(true);
            assert!(direct_input.is_ownership_active());

            // Next touch event arrives; handoff transition flushes releases for active touches and keys
            let event2 = make_touch_event_with_phase_device_id(EventPhase::Change, 1, DEVICE_ID);
            answer_next_touch_watch_request(&mut touch_source_stream, vec![event2]).await;
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;

            let touch_received_handoff = read_uapi_events(&touch_file, &current_task);
            assert!(
                !touch_received_handoff.is_empty(),
                "Synthetic release events must be flushed on handoff"
            );
            // Verify lifted tracking ID (-1) and BTN_TOUCH up (0) were flushed
            assert!(
                touch_received_handoff.iter().any(|e| e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == -1),
                "Expected ABS_MT_TRACKING_ID -1 on handoff"
            );
            assert!(
                touch_received_handoff.iter().any(|e| e.type_ == uapi::EV_KEY as u16
                    && e.code == uapi::BTN_TOUCH as u16
                    && e.value == 0),
                "Expected BTN_TOUCH 0 on handoff"
            );

            // Verify pressed keyboard key was flushed on handoff
            let key_received_handoff = read_uapi_events(&keyboard_file, &current_task);
            assert!(
                !key_received_handoff.is_empty(),
                "Synthetic keyboard release events must be flushed on handoff"
            );
            assert!(
                key_received_handoff.iter().any(|e| e.type_ == uapi::EV_KEY as u16
                    && e.code == uapi::KEY_A as u16
                    && e.value == 0),
                "Expected KEY_A release (0) on handoff"
            );

            // Verify button listener events during direct ownership receive responses without closing stream
            let media_res = media_buttons_proxy
                .on_event(MediaButtonsEvent { volume: Some(1), ..Default::default() })
                .await;
            assert!(
                media_res.is_ok(),
                "MediaButtons OnEvent must succeed when direct input is active"
            );

            let touch_btn_res = touch_buttons_proxy
                .on_event(TouchButtonsEvent { pressed_buttons: Some(vec![]), ..Default::default() })
                .await;
            assert!(
                touch_btn_res.is_ok(),
                "TouchButtons OnEvent must succeed when direct input is active"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_relay_switches_between_direct_input_and_app_protocol_via_input_ownership() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let inspector = fuchsia_inspect::Inspector::default();
            let touch_device = crate::InputDevice::new_touch(
                700,
                1200,
                crate::InputDeviceInfo::new(TOUCH_INPUT_ID, "starnix_touch".to_string()),
                "touch_device",
                inspector.root(),
            );
            let keyboard_device = crate::InputDevice::new_keyboard(
                crate::InputDeviceInfo::new(KEYBOARD_INPUT_ID, "starnix_keyboard".to_string()),
                "keyboard_device",
                inspector.root(),
            );
            let mouse_device = crate::InputDevice::new_mouse(
                crate::InputDeviceInfo::new(MOUSE_INPUT_ID, "starnix_mouse".to_string()),
                "mouse_device",
                inspector.root(),
            );

            let touch_file =
                touch_device.open_test(&current_task).expect("Failed to create input file");
            let keyboard_file =
                keyboard_device.open_test(&current_task).expect("Failed to create input file");
            let mouse_file =
                mouse_device.open_test(&current_task).expect("Failed to create input file");

            let (touch_source_client_end, mut touch_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
            let (mouse_source_client_end, mut mouse_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
            let (keyboard_proxy, mut keyboard_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<fuiinput::KeyboardMarker>();
            let view_ref_pair =
                fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
            let (device_registry_proxy, mut device_listener_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fuipolicy::DeviceListenerRegistryMarker,
                >();

            let (mut relay, _relay_handle) = new_input_relay();
            relay.add_touch_device(
                DEFAULT_TOUCH_DEVICE_ID,
                touch_device.open_files.clone(),
                Some(touch_device.inspect_status.clone()),
            );
            relay.add_keyboard_device(
                DEFAULT_KEYBOARD_DEVICE_ID,
                keyboard_device.open_files.clone(),
                Some(keyboard_device.inspect_status.clone()),
            );
            relay.add_mouse_device(
                DEFAULT_MOUSE_DEVICE_ID,
                mouse_device.open_files.clone(),
                Some(mouse_device.inspect_status.clone()),
            );

            let event = zx::Event::create();
            // Initially, platform owns input
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_PLATFORM_OWNED_SIGNAL,
                )
                .unwrap();

            let (ownership_proxy, get_event_rx, _server_task) = spawn_fake_input_ownership(&event);

            let direct_input_view_ref =
                fuchsia_scenic::duplicate_view_ref(&view_ref_pair.view_ref).ok();
            let direct_input = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                Some(ownership_proxy),
                direct_input_view_ref,
            );
            let relay = relay.with_direct_input_manager(direct_input.clone());

            relay.start_relays(
                &current_task.kernel(),
                StartRelaysArgs {
                    event_proxy_mode: EventProxyMode::None,
                    touch_source_client_end,
                    keyboard_proxy,
                    mouse_source_client_end,
                    view_ref: view_ref_pair.view_ref,
                    registry_proxy: device_registry_proxy,
                    device_listener_registry: None,
                    display_width: 700,
                    display_height: 1200,
                },
            );

            let keyboard_listener = match keyboard_stream.next().await {
                Some(Ok(fuiinput::KeyboardRequest::AddListener {
                    listener, responder, ..
                })) => {
                    let _ = responder.send();
                    listener.into_proxy()
                }
                _ => panic!("Failed to get keyboard listener"),
            };

            if let Some(Ok(fuipolicy::DeviceListenerRegistryRequest::RegisterListener {
                responder,
                ..
            })) = device_listener_stream.next().await
            {
                let _ = responder.send();
            }
            if let Some(Ok(
                fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
                    responder,
                    ..
                },
            )) = device_listener_stream.next().await
            {
                let _ = responder.send();
            }

            // Wait for fake server to handle GetEvent
            get_event_rx.await.expect("GetEvent handled by fake server");

            // Initially, ownership is inactive (Platform owned)
            assert!(!direct_input.is_ownership_active());

            // Transition 1: Scenic grants direct input ownership to Starnix
            event.signal(INPUT_PLATFORM_OWNED_SIGNAL, INPUT_CLIENT_OWNED_SIGNAL).unwrap();

            wait_for_ownership(&direct_input, true).await;
            assert!(direct_input.is_ownership_active());

            const DEVICE_ID: u32 = DEFAULT_TOUCH_DEVICE_ID;
            let event1 = make_touch_event_with_phase_device_id(EventPhase::Add, 1, DEVICE_ID);

            // While direct_input ownership is active, Scenic touch, mouse, and keyboard events must be suppressed
            answer_next_touch_watch_request(&mut touch_source_stream, vec![event1]).await;
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;
            let touch_received = read_uapi_events(&touch_file, &current_task);
            assert!(
                touch_received.is_empty(),
                "Touch events must be suppressed while direct input ownership is active"
            );

            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(1, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(0, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            let mouse_received = read_uapi_events(&mouse_file, &current_task);
            assert!(
                mouse_received.is_empty(),
                "Mouse events must be suppressed while direct input ownership is active"
            );

            let key_event1 = fuiinput::KeyEvent {
                timestamp: Some(10),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(DEFAULT_KEYBOARD_DEVICE_ID),
                ..Default::default()
            };
            let status = keyboard_listener.on_key_event(&key_event1).await.unwrap();
            assert_eq!(status, KeyEventStatus::NotHandled);
            let key_received = read_uapi_events(&keyboard_file, &current_task);
            assert!(
                key_received.is_empty(),
                "Keyboard events must be suppressed while direct input ownership is active"
            );

            // Transition 2: Scenic revokes direct input ownership back to platform
            event.signal(INPUT_CLIENT_OWNED_SIGNAL, INPUT_PLATFORM_OWNED_SIGNAL).unwrap();

            wait_for_ownership(&direct_input, false).await;
            assert!(!direct_input.is_ownership_active());

            // Now send Scenic touch, mouse, and keyboard events; they should NOT be suppressed
            let event2 = make_touch_event_with_phase_device_id(EventPhase::Add, 2, DEVICE_ID);
            answer_next_touch_watch_request(&mut touch_source_stream, vec![event2]).await;
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;
            let touch_received_after = read_uapi_events(&touch_file, &current_task);
            assert!(
                !touch_received_after.is_empty(),
                "Touch events must be processed after direct input ownership is revoked"
            );

            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(1, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            answer_next_mouse_watch_request(
                &mut mouse_source_stream,
                vec![make_mouse_wheel_event(0, DEFAULT_MOUSE_DEVICE_ID)],
            )
            .await;
            let mouse_received_after = read_uapi_events(&mouse_file, &current_task);
            assert!(
                !mouse_received_after.is_empty(),
                "Mouse events must be processed after direct input ownership is revoked"
            );

            let key_event2 = fuiinput::KeyEvent {
                timestamp: Some(20),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::B),
                device_id: Some(DEFAULT_KEYBOARD_DEVICE_ID),
                ..Default::default()
            };
            let status2 = keyboard_listener.on_key_event(&key_event2).await.unwrap();
            assert_eq!(status2, KeyEventStatus::Handled);
            let key_received_after = read_uapi_events(&keyboard_file, &current_task);
            assert!(
                !key_received_after.is_empty(),
                "Keyboard events must be processed after direct input ownership is revoked"
            );

            // Bounce direct input ownership to active and immediately back to inactive
            // with no Scenic events in between.
            event.signal(INPUT_PLATFORM_OWNED_SIGNAL, INPUT_CLIENT_OWNED_SIGNAL).unwrap();
            wait_for_ownership(&direct_input, true).await;

            event.signal(INPUT_CLIENT_OWNED_SIGNAL, INPUT_PLATFORM_OWNED_SIGNAL).unwrap();
            wait_for_ownership(&direct_input, false).await;

            // Follow-up Scenic event triggers resume generation change check,
            // which flushes synthetic releases for held contacts and keys.
            answer_next_touch_watch_request(
                &mut touch_source_stream,
                vec![make_empty_touch_event(DEVICE_ID)],
            )
            .await;

            let touch_releases = read_uapi_events(&touch_file, &current_task);
            assert!(
                !touch_releases.is_empty(),
                "Synthetic touch releases must be flushed after ownership bounce"
            );
            assert!(
                touch_releases.iter().any(|e| {
                    e.type_ == uapi::EV_ABS as u16
                        && e.code == uapi::ABS_MT_TRACKING_ID as u16
                        && e.value == -1
                }),
                "Expected ABS_MT_TRACKING_ID -1"
            );
            assert!(
                touch_releases.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::BTN_TOUCH as u16
                        && e.value == 0
                }),
                "Expected BTN_TOUCH 0"
            );

            let key_releases = read_uapi_events(&keyboard_file, &current_task);
            assert!(
                !key_releases.is_empty(),
                "Synthetic keyboard releases must be flushed after ownership bounce"
            );
            assert!(
                key_releases.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_B as u16 && e.value == 0
                }),
                "Expected KEY_B 0"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_parse_device_information_bus_type_and_phys() {
        // Absent DeviceInformation falls back to TOUCH_INPUT_ID and None phys.
        assert_eq!(parse_input_id(None, TOUCH_INPUT_ID), TOUCH_INPUT_ID);
        assert_eq!(parse_phys(None), None);

        // Present bus_type and physical_location are preserved.
        let info = fidl_fuchsia_ui_input::DeviceInformation {
            vendor_id: Some(0x18d1),
            product_id: Some(0x5050),
            version: Some(3),
            bus_type: Some(fidl_fuchsia_input::BusType::Usb),
            physical_location: Some("usb-1-2/input0".to_string()),
            ..Default::default()
        };
        assert_eq!(
            parse_input_id(Some(&info), KEYBOARD_INPUT_ID),
            uapi::input_id {
                bustype: uapi::BUS_USB as u16,
                vendor: 0x18d1,
                product: 0x5050,
                version: 3,
            }
        );
        assert_eq!(parse_phys(Some(&info)), Some("usb-1-2/input0".to_string()));

        // Zero bus_type and empty physical_location fall back cleanly.
        let empty_info = fidl_fuchsia_ui_input::DeviceInformation {
            bus_type: Some(fidl_fuchsia_input::BusType::from_primitive_allow_unknown(0)),
            physical_location: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(parse_input_id(Some(&empty_info), MOUSE_INPUT_ID), MOUSE_INPUT_ID);
        assert_eq!(parse_phys(Some(&empty_info)), None);
    }

    #[::fuchsia::test]
    fn test_parse_input_id_preserves_explicit_zero_ids() {
        // Explicit Some(0) vendor/product/version values are preserved rather than replaced
        // with Fuchsia fallback IDs.
        let explicit_zero = fidl_fuchsia_ui_input::DeviceInformation {
            vendor_id: Some(0),
            product_id: Some(0),
            version: Some(0),
            bus_type: Some(fidl_fuchsia_input::BusType::Virtual),
            ..Default::default()
        };
        assert_eq!(
            parse_input_id(Some(&explicit_zero), KEYBOARD_INPUT_ID),
            uapi::input_id { bustype: uapi::BUS_VIRTUAL as u16, vendor: 0, product: 0, version: 0 }
        );

        let virtual_kbd = fidl_fuchsia_ui_input::DeviceInformation {
            vendor_id: Some(0),
            product_id: Some(0),
            version: Some(1),
            bus_type: Some(fidl_fuchsia_input::BusType::Virtual),
            ..Default::default()
        };
        assert_eq!(
            parse_input_id(Some(&virtual_kbd), KEYBOARD_INPUT_ID),
            uapi::input_id { bustype: uapi::BUS_VIRTUAL as u16, vendor: 0, product: 0, version: 1 }
        );

        // Partial vendor/product defaults remaining omitted fields to 0 without Fuchsia IDs.
        let vendor_zero_only = fidl_fuchsia_ui_input::DeviceInformation {
            vendor_id: Some(0),
            product_id: None,
            version: None,
            bus_type: None,
            ..Default::default()
        };
        assert_eq!(
            parse_input_id(Some(&vendor_zero_only), KEYBOARD_INPUT_ID),
            uapi::input_id {
                bustype: KEYBOARD_INPUT_ID.bustype,
                vendor: 0,
                product: 0,
                version: 0,
            }
        );

        let product_zero_only = fidl_fuchsia_ui_input::DeviceInformation {
            vendor_id: None,
            product_id: Some(0),
            version: Some(0),
            bus_type: Some(fidl_fuchsia_input::BusType::from_primitive_allow_unknown(0)),
            ..Default::default()
        };
        assert_eq!(
            parse_input_id(Some(&product_zero_only), KEYBOARD_INPUT_ID),
            uapi::input_id {
                bustype: KEYBOARD_INPUT_ID.bustype,
                vendor: 0,
                product: 0,
                version: 0,
            }
        );

        // Hardware device with non-zero vendor/product and omitted version gets version 0.
        let hardware_no_version = fidl_fuchsia_ui_input::DeviceInformation {
            vendor_id: Some(0x1234),
            product_id: Some(0x5678),
            version: None,
            bus_type: Some(fidl_fuchsia_input::BusType::Usb),
            ..Default::default()
        };
        assert_eq!(
            parse_input_id(Some(&hardware_no_version), KEYBOARD_INPUT_ID),
            uapi::input_id {
                bustype: uapi::BUS_USB as u16,
                vendor: 0x1234,
                product: 0x5678,
                version: 0,
            }
        );

        // Omitted vendor/product with explicit Some(0) version keeps fallback vendor/product
        // and preserves version 0.
        let omitted_ids_version_zero = fidl_fuchsia_ui_input::DeviceInformation {
            vendor_id: None,
            product_id: None,
            version: Some(0),
            bus_type: None,
            ..Default::default()
        };
        assert_eq!(
            parse_input_id(Some(&omitted_ids_version_zero), KEYBOARD_INPUT_ID),
            uapi::input_id {
                bustype: KEYBOARD_INPUT_ID.bustype,
                vendor: KEYBOARD_INPUT_ID.vendor,
                product: KEYBOARD_INPUT_ID.product,
                version: 0,
            }
        );

        // Absent vendor_id and product_id fall back to KEYBOARD_INPUT_ID.
        let none_ids = fidl_fuchsia_ui_input::DeviceInformation::default();
        assert_eq!(parse_input_id(Some(&none_ids), KEYBOARD_INPUT_ID), KEYBOARD_INPUT_ID);
    }

    #[::fuchsia::test]
    async fn test_device_listener_preserves_zero_vendor_product_before_uinput_update() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let relay_env = start_test_relay_with_device_listener(&kernel, None, 700, 1200).await;

            // Register a virtual keyboard with explicit zero vendor/product IDs without calling
            // `update_uinput_device()`, and verify EVIOCGID immediately sees 0:0 instead of
            // fallback FUCHSIA_VENDOR_ID:FUCHSIA_KEYBOARD_PRODUCT_ID.
            let virtual_id = 200;
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(virtual_id),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                        device_information: Some(fidl_fuchsia_ui_input::DeviceInformation {
                            vendor_id: Some(0),
                            product_id: Some(0),
                            version: Some(1),
                            product_name: Some("BackNavigationKeyboard-display-0".to_string()),
                            physical_location: Some("virtualKeyboard:1".to_string()),
                            bus_type: Some(fidl_fuchsia_input::BusType::Virtual),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let kbd_file = open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            let user_addr = starnix_core::testing::map_memory(
                &current_task,
                starnix_uapi::user_address::UserAddress::default(),
                4096,
            );
            let res = kbd_file.ioctl(&current_task, uapi::EVIOCGID, user_addr.into());
            assert_eq!(res, Ok(starnix_syscalls::SUCCESS));
            let got_input_id: uapi::input_id = current_task
                .read_object(starnix_uapi::user_address::UserRef::new(user_addr))
                .expect("read input_id");
            assert_eq!(
                got_input_id,
                uapi::input_id {
                    bustype: uapi::BUS_VIRTUAL as u16,
                    vendor: 0,
                    product: 0,
                    version: 1,
                }
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_device_listener_populates_phys_and_bus_type() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let (touch_source_client_end, _touch_source_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
            let (mouse_source_client_end, _mouse_stream) =
                fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
            let (keyboard_proxy, mut keyboard_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<fuiinput::KeyboardMarker>();
            let view_ref_pair =
                fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
            let (device_registry_proxy, mut device_listener_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fuipolicy::DeviceListenerRegistryMarker,
                >();
            let (device_listener_registry_proxy, mut input_device_registry_stream) =
                fidl::endpoints::create_sync_proxy_and_stream::<
                    fidl_fuchsia_ui_input::DeviceListenerRegistryMarker,
                >();

            let (relay, relay_handle) = new_input_relay();
            relay.start_relays(
                &kernel,
                StartRelaysArgs {
                    event_proxy_mode: EventProxyMode::None,
                    touch_source_client_end,
                    keyboard_proxy,
                    mouse_source_client_end,
                    view_ref: view_ref_pair.view_ref,
                    registry_proxy: device_registry_proxy,
                    device_listener_registry: Some(device_listener_registry_proxy),
                    display_width: 700,
                    display_height: 1200,
                },
            );

            let fuiinput::KeyboardRequest::AddListener { responder, .. } =
                keyboard_stream.next().await.unwrap().unwrap();
            let _ = responder.send();

            let fuipolicy::DeviceListenerRegistryRequest::RegisterListener { responder, .. } =
                device_listener_stream.next().await.unwrap().unwrap()
            else {
                panic!("expected DeviceListenerRegistry.RegisterListener");
            };
            let _ = responder.send();

            let fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
                responder,
                ..
            } = device_listener_stream.next().await.unwrap().unwrap()
            else {
                panic!("expected DeviceListenerRegistry.RegisterTouchButtonsListener");
            };
            let _ = responder.send();

            let fidl_fuchsia_ui_input::DeviceListenerRegistryRequest::RegisterListener {
                listener,
                responder,
            } = input_device_registry_stream.next().await.unwrap().unwrap()
            else {
                panic!("expected ui.input.DeviceListenerRegistry.RegisterListener");
            };
            let (iterator_client_end, mut iterator_stream) = fidl::endpoints::create_request_stream::<
                fidl_fuchsia_ui_input::DeviceIteratorMarker,
            >();
            responder.send(iterator_client_end).expect("send DeviceIterator");
            let fidl_fuchsia_ui_input::DeviceIteratorRequest::GetNext { responder } =
                iterator_stream.next().await.unwrap().unwrap();
            responder.send(&[]).expect("send empty existing devices batch");
            let device_listener_proxy = listener.into_proxy();

            // 1. Device with custom physical_location and bus_type.
            let custom_id = 100;
            device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(custom_id),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                        device_information: Some(fidl_fuchsia_ui_input::DeviceInformation {
                            vendor_id: Some(0x18d1),
                            product_id: Some(0x2222),
                            version: Some(4),
                            product_name: Some("custom_kbd".to_string()),
                            physical_location: Some("virt-input/100".to_string()),
                            bus_type: Some(fidl_fuchsia_input::BusType::Usb),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            // 2. Device without physical_location or bus_type falls back to defaults.
            let fallback_id = 101;
            device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(fallback_id),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        mouse: Some(fidl_fuchsia_ui_input::MouseDescriptor::default()),
                        device_information: Some(fidl_fuchsia_ui_input::DeviceInformation {
                            product_name: Some("fallback_mouse".to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_handle.num_devices() != 2 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let custom_info =
                relay_handle.device_infos.lock().get(&custom_id).expect("custom info").clone();
            assert_eq!(custom_info.lock().name, "custom_kbd");
            assert_eq!(
                custom_info.lock().input_id,
                uapi::input_id {
                    bustype: uapi::BUS_USB as u16,
                    vendor: 0x18d1,
                    product: 0x2222,
                    version: 4,
                }
            );
            assert_eq!(custom_info.lock().phys, Some("virt-input/100".to_string()));
            assert_eq!(custom_info.lock().effective_phys(), "virt-input/100");

            let fallback_info =
                relay_handle.device_infos.lock().get(&fallback_id).expect("fallback info").clone();
            assert_eq!(fallback_info.lock().name, "fallback_mouse");
            assert_eq!(fallback_info.lock().input_id, MOUSE_INPUT_ID);
            assert_eq!(fallback_info.lock().phys, None);
            assert_eq!(fallback_info.lock().effective_phys(), "starnix/fallback_mouse");

            let sysfs_root = &kernel.device_registry.objects.root;
            let read_attr = |path: &str| -> String {
                let node = sysfs_root.lookup(path.into()).unwrap_or_else(|| panic!("missing {path}"));
                let file_ops = node
                    .create_file_ops(&current_task, OpenFlags::RDONLY)
                    .expect("open attr");
                let file = starnix_core::testing::anon_test_file(
                    &current_task,
                    file_ops,
                    OpenFlags::RDONLY,
                );
                let mut buf = VecOutputBuffer::new(64);
                let bytes_read = file.read(&current_task, &mut buf).expect("read attr");
                String::from_utf8(Vec::from(&buf.data()[..bytes_read])).expect("utf8 attr")
            };
            let first_minor = crate::RELAY_MINOR_RANGE.start;
            let second_minor = first_minor + 1;
            assert_eq!(
                read_attr(&format!("devices/virtual/input/input{first_minor}/phys")),
                "virt-input/100\n"
            );
            assert_eq!(
                read_attr(&format!("devices/virtual/input/input{first_minor}/id/bustype")),
                format!("{:04x}\n", uapi::BUS_USB)
            );
            assert_eq!(
                read_attr(&format!("devices/virtual/input/input{second_minor}/phys")),
                "starnix/fallback_mouse\n"
            );
            assert_eq!(
                read_attr(&format!("devices/virtual/input/input{second_minor}/id/bustype")),
                format!("{:04x}\n", uapi::BUS_VIRTUAL)
            );
        })
        .await;
    }

    fn make_direct_touch_descriptor_with_ranges(
        x_range: (i64, i64),
        y_range: (i64, i64),
    ) -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                vendor_id: Some(0x18d1),
                product_id: Some(0xabcd),
                version: Some(1),
                product_name: Some("Synthetic Touch".to_string()),
                ..Default::default()
            }),
            touch: Some(fir::TouchDescriptor {
                input: Some(fir::TouchInputDescriptor {
                    contacts: Some(vec![fir::ContactInputDescriptor {
                        position_x: Some(fir::Axis {
                            range: fir::Range { min: x_range.0, max: x_range.1 },
                            unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                        }),
                        position_y: Some(fir::Axis {
                            range: fir::Range { min: y_range.0, max: y_range.1 },
                            unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                        }),
                        ..Default::default()
                    }]),
                    max_contacts: Some(10),
                    touch_type: Some(fir::TouchType::Touchscreen),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_direct_touch_descriptor() -> fir::DeviceDescriptor {
        make_direct_touch_descriptor_with_ranges((0, 1080), (0, 2400))
    }

    fn make_direct_keyboard_descriptor() -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                vendor_id: Some(0x18d1),
                product_id: Some(0xbeef),
                version: Some(1),
                product_name: Some("Synthetic Keyboard".to_string()),
                ..Default::default()
            }),
            keyboard: Some(fir::KeyboardDescriptor {
                input: Some(fir::KeyboardInputDescriptor {
                    keys3: Some(vec![fidl_fuchsia_input::Key::A, fidl_fuchsia_input::Key::B]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_direct_consumer_control_descriptor() -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                vendor_id: Some(0x18d1),
                product_id: Some(0xc001),
                version: Some(1),
                product_name: Some("Synthetic Consumer Control".to_string()),
                ..Default::default()
            }),
            consumer_control: Some(fir::ConsumerControlDescriptor {
                input: Some(fir::ConsumerControlInputDescriptor {
                    buttons: Some(vec![
                        fir::ConsumerControlButton::VolumeUp,
                        fir::ConsumerControlButton::VolumeDown,
                        fir::ConsumerControlButton::Power,
                        fir::ConsumerControlButton::MicMute,
                    ]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_direct_mouse_descriptor() -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                vendor_id: Some(0x18d1),
                product_id: Some(0xcafe),
                version: Some(1),
                product_name: Some("Synthetic Mouse".to_string()),
                ..Default::default()
            }),
            mouse: Some(fir::MouseDescriptor {
                input: Some(fir::MouseInputDescriptor {
                    movement_x: Some(fir::Axis {
                        range: fir::Range { min: -127, max: 127 },
                        unit: fir::Unit { type_: fir::UnitType::None, exponent: 0 },
                    }),
                    movement_y: Some(fir::Axis {
                        range: fir::Range { min: -127, max: 127 },
                        unit: fir::Unit { type_: fir::UnitType::None, exponent: 0 },
                    }),
                    buttons: Some(vec![1, 2, 3, 4, 5, 6, 7, 8]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn list_all_input_char_minors(kernel: &Kernel) -> Vec<u32> {
        let start = starnix_uapi::device_id::DeviceId::new(
            starnix_uapi::device_id::INPUT_MAJOR,
            crate::RELAY_MINOR_RANGE.start,
        );
        let end = starnix_uapi::device_id::DeviceId::new(
            starnix_uapi::device_id::INPUT_MAJOR,
            crate::DIRECT_INPUT_MINOR_RANGE.end,
        );
        kernel
            .device_registry
            .list_minor_devices(starnix_core::device::DeviceMode::Char, start..end)
            .into_iter()
            .map(|(devt, _)| devt.minor())
            .collect()
    }

    struct TestRelayWithDeviceListener {
        relay_handle: Arc<InputEventsRelayHandle>,
        touch_source_stream: TouchSourceV2RequestStream,
        mouse_stream: fuipointer::MouseSourceV2RequestStream,
        _keyboard_stream: fuiinput::KeyboardRequestStream,
        keyboard_listener: fuiinput::KeyboardListenerProxy,
        media_buttons_listener: fuipolicy::MediaButtonsListenerProxy,
        touch_buttons_listener: fuipolicy::TouchButtonsListenerProxy,
        _device_listener_stream: fuipolicy::DeviceListenerRegistryRequestStream,
        _input_device_registry_stream: fidl_fuchsia_ui_input::DeviceListenerRegistryRequestStream,
        _iterator_stream: fidl_fuchsia_ui_input::DeviceIteratorRequestStream,
        device_listener_proxy: fidl_fuchsia_ui_input::DeviceListenerProxy,
    }

    async fn start_test_relay_with_device_listener(
        kernel: &Arc<Kernel>,
        direct_input: Option<Arc<DirectInputManager>>,
        display_width: i32,
        display_height: i32,
    ) -> TestRelayWithDeviceListener {
        let (touch_source_client_end, touch_source_stream) =
            fidl::endpoints::create_request_stream::<fuipointer::TouchSourceV2Marker>();
        let (mouse_source_client_end, mouse_stream) =
            fidl::endpoints::create_request_stream::<fuipointer::MouseSourceV2Marker>();
        let (keyboard_proxy, mut keyboard_stream) =
            fidl::endpoints::create_sync_proxy_and_stream::<fuiinput::KeyboardMarker>();
        let view_ref_pair =
            fuchsia_scenic::ViewRefPair::new().expect("Failed to create ViewRefPair");
        let (device_registry_proxy, mut device_listener_stream) =
            fidl::endpoints::create_sync_proxy_and_stream::<fuipolicy::DeviceListenerRegistryMarker>(
            );
        let (device_listener_registry_proxy, mut input_device_registry_stream) =
            fidl::endpoints::create_sync_proxy_and_stream::<
                fidl_fuchsia_ui_input::DeviceListenerRegistryMarker,
            >();

        let (mut relay, relay_handle) = new_input_relay();
        if let Some(direct_input) = direct_input {
            relay = relay.with_direct_input_manager(direct_input);
        }
        relay.start_relays(
            kernel,
            StartRelaysArgs {
                event_proxy_mode: EventProxyMode::None,
                touch_source_client_end,
                keyboard_proxy,
                mouse_source_client_end,
                view_ref: view_ref_pair.view_ref,
                registry_proxy: device_registry_proxy,
                device_listener_registry: Some(device_listener_registry_proxy),
                display_width,
                display_height,
            },
        );

        let fuiinput::KeyboardRequest::AddListener { listener, responder, .. } =
            keyboard_stream.next().await.unwrap().unwrap();
        let _ = responder.send();
        let keyboard_listener = listener.into_proxy();
        let fuipolicy::DeviceListenerRegistryRequest::RegisterListener {
            listener, responder, ..
        } = device_listener_stream.next().await.unwrap().unwrap()
        else {
            panic!("expected DeviceListenerRegistry.RegisterListener");
        };
        let _ = responder.send();
        let media_buttons_listener = listener.into_proxy();
        let fuipolicy::DeviceListenerRegistryRequest::RegisterTouchButtonsListener {
            listener,
            responder,
            ..
        } = device_listener_stream.next().await.unwrap().unwrap()
        else {
            panic!("expected DeviceListenerRegistry.RegisterTouchButtonsListener");
        };
        let _ = responder.send();
        let touch_buttons_listener = listener.into_proxy();

        let fidl_fuchsia_ui_input::DeviceListenerRegistryRequest::RegisterListener {
            listener,
            responder,
        } = input_device_registry_stream.next().await.unwrap().unwrap()
        else {
            panic!("expected ui.input.DeviceListenerRegistry.RegisterListener");
        };
        let (iterator_client_end, mut iterator_stream) =
            fidl::endpoints::create_request_stream::<fidl_fuchsia_ui_input::DeviceIteratorMarker>();
        responder.send(iterator_client_end).expect("send DeviceIterator");
        let fidl_fuchsia_ui_input::DeviceIteratorRequest::GetNext { responder } =
            iterator_stream.next().await.unwrap().unwrap();
        responder.send(&[]).expect("send empty existing devices batch");
        let device_listener_proxy = listener.into_proxy();

        TestRelayWithDeviceListener {
            relay_handle,
            touch_source_stream,
            mouse_stream,
            _keyboard_stream: keyboard_stream,
            keyboard_listener,
            media_buttons_listener,
            touch_buttons_listener,
            _device_listener_stream: device_listener_stream,
            _input_device_registry_stream: input_device_registry_stream,
            _iterator_stream: iterator_stream,
            device_listener_proxy,
        }
    }

    fn spawn_mock_direct_input_device(
        descriptor: fir::DeviceDescriptor,
    ) -> (
        fidl::endpoints::ClientEnd<fir::InputDeviceMarker>,
        oneshot::Receiver<fir::InputReportsReaderV2ControlHandle>,
        futures::channel::mpsc::Receiver<()>,
        fuchsia_async::Task<()>,
    ) {
        let (device_client, device_server) =
            fidl::endpoints::create_endpoints::<fir::InputDeviceMarker>();
        let (reader_tx, reader_rx) = oneshot::channel::<fir::InputReportsReaderV2ControlHandle>();
        let mut reader_tx = Some(reader_tx);
        let (ack_tx, ack_rx) = futures::channel::mpsc::channel::<()>(8);

        let device_server_task = fuchsia_async::Task::local(async move {
            let mut stream = device_server.into_stream();
            let mut reader_tasks = Vec::new();
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fir::InputDeviceRequest::GetDescriptor { responder } => {
                        responder.send(&descriptor).unwrap();
                    }
                    fir::InputDeviceRequest::GetInputReportsReaderV2 {
                        reader, responder, ..
                    } => {
                        let reader_stream = reader.into_stream();
                        let control = reader_stream.control_handle();
                        if let Some(tx) = reader_tx.take() {
                            let _ = tx.send(control);
                        }
                        responder.send(1).unwrap();
                        let mut ack_tx = ack_tx.clone();
                        reader_tasks.push(fuchsia_async::Task::local(async move {
                            let mut reader_stream = reader_stream;
                            while let Some(Ok(req)) = reader_stream.next().await {
                                if let fir::InputReportsReaderV2Request::AcknowledgeReports {
                                    ..
                                } = req
                                {
                                    let _ = ack_tx.try_send(());
                                }
                            }
                        }));
                    }
                    _ => {}
                }
            }
        });

        (device_client, reader_rx, ack_rx, device_server_task)
    }

    fn open_input_event_device(current_task: &CurrentTask, minor: u32) -> FileHandle {
        let kernel = current_task.kernel();
        let devt =
            starnix_uapi::device_id::DeviceId::new(starnix_uapi::device_id::INPUT_MAJOR, minor);
        let root_namespace_node =
            current_task.lookup_path_from_root(".".into()).expect("root node");
        let file_ops = kernel
            .device_registry
            .open_device(
                current_task,
                &root_namespace_node,
                OpenFlags::empty(),
                devt,
                starnix_core::device::DeviceMode::Char,
            )
            .expect("open shared event device");
        FileObject::new(current_task, file_ops, root_namespace_node, OpenFlags::empty())
            .expect("FileObject::new")
    }

    async fn shutdown_test_relay_and_direct_input(
        relay_env: TestRelayWithDeviceListener,
        registry: Arc<crate::InputDeviceRegistry>,
        direct_input: Arc<DirectInputManager>,
    ) {
        drop(relay_env);
        drop(registry);
        while direct_input.num_devices() != 0 || Arc::strong_count(&direct_input) > 1 {
            fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(1),
            ))
            .await;
        }
    }

    #[::fuchsia::test]
    async fn test_deduplicate_synthetic_device_relay_first_and_ownership_handoff() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            assert!(!direct_input.is_ownership_active());

            let mut relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 42;

            // 1. Relay learns about the synthetic device first via OnDeviceChanged(Added).
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            // 2. DirectInputManager subsequently receives RegisterSyntheticDevice with source_device_id = 42.
            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, device_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor());

            let direct_dev_id = registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register synthetic device");
            assert_eq!(direct_input.num_devices(), 1);
            assert!(direct_input.shared_source_devices().contains(SOURCE_ID));

            // Still only ONE /dev/input/eventX node exists!
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            // Open the single /dev/input/eventX character device.
            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            // 3. UI owns input: TouchSourceV2 events go through InputEventsRelay to the shared file.
            let ui_event = make_touch_event_with_phase_device_id_position(
                EventPhase::Add,
                1,
                SOURCE_ID,
                123.0,
                456.0,
            );
            answer_next_touch_watch_request(&mut relay_env.touch_source_stream, vec![ui_event])
                .await;
            answer_next_touch_watch_request(
                &mut relay_env.touch_source_stream,
                vec![make_empty_touch_event(SOURCE_ID)],
            )
            .await;
            let events_from_ui = read_uapi_events(&shared_file, &current_task);
            assert!(events_from_ui.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 123
            }));

            // 4. Starnix takes direct ownership: `resume()` flushes stale relay releases BEFORE
            // direct input emits a press, and a subsequent suppressed UI event must NOT emit a
            // post-direct cancellation.
            direct_input.set_ownership_active(true);
            let reader_control = reader_rx.await.unwrap();

            let direct_report = fir::InputReport {
                event_time: Some(200_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(777),
                        position_y: Some(888),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![direct_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            let events_from_direct = read_uapi_events(&shared_file, &current_task);
            let lift_pos = events_from_direct
                .iter()
                .position(|e| {
                    e.type_ == uapi::EV_ABS as u16
                        && e.code == uapi::ABS_MT_TRACKING_ID as u16
                        && e.value == -1
                })
                .expect("stale relay touch must be lifted synchronously on resume");
            let direct_x_pos = events_from_direct
                .iter()
                .position(|e| {
                    e.type_ == uapi::EV_ABS as u16
                        && e.code == uapi::ABS_MT_POSITION_X as u16
                        && e.value == 777
                })
                .expect("direct touch X must be delivered");
            assert!(lift_pos < direct_x_pos, "relay release flush must precede direct touch press");
            assert!(events_from_direct.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 888
            }));

            // Send a suppressed UI touch event AFTER direct input has already emitted a press:
            // must NOT emit a post-direct ABS_MT_TRACKING_ID == -1 cancellation.
            let suppressed_ui_event = make_touch_event_with_phase_device_id_position(
                EventPhase::Change,
                1,
                SOURCE_ID,
                222.0,
                333.0,
            );
            answer_next_touch_watch_request(
                &mut relay_env.touch_source_stream,
                vec![suppressed_ui_event],
            )
            .await;
            answer_next_touch_watch_request(
                &mut relay_env.touch_source_stream,
                vec![make_empty_touch_event(SOURCE_ID)],
            )
            .await;
            let flush_events = read_uapi_events(&shared_file, &current_task);
            assert!(!flush_events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 222
            }));
            assert!(!flush_events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == -1
            }));

            // Verify Inspect invariant: device `total_uapi_events_generated_count` matches per-file
            // `uapi_events_generated_count` after both relay and direct deliveries.
            {
                let open_files = direct_input.device(direct_dev_id).unwrap().open_files;
                let open_files_guard = open_files.lock();
                let dev_total = open_files_guard
                    .device_inspect_status()
                    .expect("device_inspect_status should be attached")
                    .total_uapi_events_generated_count
                    .load(Ordering::Relaxed);
                let file_total: u64 = open_files_guard
                    .iter()
                    .filter_map(|f| f.upgrade())
                    .map(|f| {
                        f.inspect_status
                            .as_ref()
                            .unwrap()
                            .uapi_events_generated_count
                            .load(Ordering::Relaxed)
                    })
                    .sum();
                assert_eq!(dev_total, file_total);
                assert!(dev_total > 0);
            }

            // 5. Return ownership to UI: `pause()` immediately flushes direct releases before any
            // new UI event arrives, then InputEventsRelay resumes delivering to `shared_file`.
            direct_input.pause();
            let pause_releases = read_uapi_events(&shared_file, &current_task);
            assert!(pause_releases.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == -1
            }));
            assert!(pause_releases.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 0
            }));

            let ui_event2 = make_touch_event_with_phase_device_id_position(
                EventPhase::Add,
                2,
                SOURCE_ID,
                321.0,
                654.0,
            );
            answer_next_touch_watch_request(&mut relay_env.touch_source_stream, vec![ui_event2])
                .await;
            answer_next_touch_watch_request(
                &mut relay_env.touch_source_stream,
                vec![make_empty_touch_event(SOURCE_ID)],
            )
            .await;
            let events_from_ui2 = read_uapi_events(&shared_file, &current_task);
            assert!(events_from_ui2.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 321
            }));

            // 6. Teardown Order 1: Relay removes device first, then DirectInputManager closes.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Removed),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Removed)");
            while relay_env.relay_handle.num_devices() != 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert!(list_all_input_char_minors(&kernel).is_empty());
            assert!(direct_input.shared_source_devices().contains(SOURCE_ID));

            // Now close DirectInputManager's device; shared map must be cleaned up completely.
            drop(reader_control);
            drop(device_server_task);
            while direct_input.num_devices() != 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert!(registry.device(direct_dev_id).is_none());
            assert!(!direct_input.shared_source_devices().contains(SOURCE_ID));
            assert_eq!(direct_input.shared_source_devices().len(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_deduplicate_synthetic_device_direct_first_and_direct_teardown_first() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            direct_input.set_ownership_active(true);

            let mut relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 55;

            // 1. DirectInputManager registers synthetic device FIRST before relay OnDeviceChanged(Added).
            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, device_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor());

            let direct_dev_id = registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register synthetic device");
            let shared_open_files = direct_input.device(direct_dev_id).unwrap().open_files;
            assert!(list_all_input_char_minors(&kernel).is_empty());
            assert!(direct_input.shared_source_devices().contains(SOURCE_ID));

            // Send a direct report BEFORE relay receives OnDeviceChanged(Added); it must buffer
            // in the shared OpenedFiles and flush when the relay node is opened.
            let reader_control = reader_rx.await.unwrap();
            let pre_open_report = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(111),
                        position_y: Some(222),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![pre_open_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            // 2. Relay subsequently receives OnDeviceChanged(Added) for SOURCE_ID.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            // Open the single /dev/input/eventX device and confirm pre-open buffered events flush.
            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            let buffered_events = read_uapi_events(&shared_file, &current_task);
            assert!(buffered_events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 111
            }));
            assert!(buffered_events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 222
            }));
            {
                let open_files_guard = shared_open_files.lock();
                let dev_total = open_files_guard
                    .device_inspect_status()
                    .expect("device_inspect_status should be attached")
                    .total_uapi_events_generated_count
                    .load(Ordering::Relaxed);
                let file_total: u64 = open_files_guard
                    .iter()
                    .filter_map(|f| f.upgrade())
                    .map(|f| {
                        f.inspect_status
                            .as_ref()
                            .unwrap()
                            .uapi_events_generated_count
                            .load(Ordering::Relaxed)
                    })
                    .sum();
                assert_eq!(dev_total, file_total);
                assert!(dev_total > 0);
            }

            // 3. Teardown Order 2: DirectInputManager closes FIRST while contact 1 is still active
            // and relay keeps device alive; release events must flush to `shared_file`.
            drop(reader_control);
            drop(device_server_task);
            while direct_input.num_devices() != 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            let teardown_releases = read_uapi_events(&shared_file, &current_task);
            assert!(teardown_releases.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == -1
            }));
            assert!(teardown_releases.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 0
            }));
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);
            assert_eq!(relay_env.relay_handle.num_devices(), 1);
            assert!(direct_input.shared_source_devices().contains(SOURCE_ID));

            // Remaining relay side still delivers events cleanly when ownership returns to UI.
            direct_input.pause();
            let ui_event = make_touch_event_with_phase_device_id_position(
                EventPhase::Add,
                2,
                SOURCE_ID,
                333.0,
                444.0,
            );
            answer_next_touch_watch_request(&mut relay_env.touch_source_stream, vec![ui_event])
                .await;
            answer_next_touch_watch_request(
                &mut relay_env.touch_source_stream,
                vec![make_empty_touch_event(SOURCE_ID)],
            )
            .await;
            let events_after_direct_close = read_uapi_events(&shared_file, &current_task);
            assert!(events_after_direct_close.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 333
            }));
            {
                let open_files_guard = shared_open_files.lock();
                let dev_total = open_files_guard
                    .device_inspect_status()
                    .expect("device_inspect_status should be attached")
                    .total_uapi_events_generated_count
                    .load(Ordering::Relaxed);
                let file_total: u64 = open_files_guard
                    .iter()
                    .filter_map(|f| f.upgrade())
                    .map(|f| {
                        f.inspect_status
                            .as_ref()
                            .unwrap()
                            .uapi_events_generated_count
                            .load(Ordering::Relaxed)
                    })
                    .sum();
                assert_eq!(dev_total, file_total);
                assert!(dev_total > 0);
            }

            // 4. Now relay removes the device: char device and shared map entry are cleaned up.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Removed),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Removed)");
            while relay_env.relay_handle.num_devices() != 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert!(list_all_input_char_minors(&kernel).is_empty());
            assert!(!direct_input.shared_source_devices().contains(SOURCE_ID));
            assert_eq!(direct_input.shared_source_devices().len(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_deduplicate_synthetic_keyboard_and_ownership_handoff() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            assert!(!direct_input.is_ownership_active());

            let relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 66;

            // 1. Relay learns about the synthetic keyboard via OnDeviceChanged(Added).
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            // 2. Register correlated synthetic keyboard in DirectInputManager.
            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, _device_server_task) =
                spawn_mock_direct_input_device(make_direct_keyboard_descriptor());
            registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register synthetic keyboard");
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            // 3. UI owns input: KeyboardListener delivers KEY_A press to shared_file.
            let status = relay_env
                .keyboard_listener
                .on_key_event(&fuiinput::KeyEvent {
                    timestamp: Some(10_000_000),
                    type_: Some(fuiinput::KeyEventType::Pressed),
                    key: Some(fidl_fuchsia_input::Key::A),
                    device_id: Some(SOURCE_ID),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(status, KeyEventStatus::Handled);
            let ui_keys = read_uapi_events(&shared_file, &current_task);
            assert!(ui_keys.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_A as u16 && e.value == 1
            }));

            // 4. Starnix takes direct ownership: KEY_A release flushes before direct KEY_B press,
            // and suppressed UI key events return NotHandled without canceling KEY_B.
            direct_input.set_ownership_active(true);
            let reader_control = reader_rx.await.unwrap();

            let direct_key_report = fir::InputReport {
                event_time: Some(20_000_000),
                keyboard: Some(fir::KeyboardInputReport {
                    pressed_keys3: Some(vec![fidl_fuchsia_input::Key::B]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![direct_key_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            let direct_keys = read_uapi_events(&shared_file, &current_task);
            let release_a_pos = direct_keys
                .iter()
                .position(|e| {
                    e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_A as u16 && e.value == 0
                })
                .expect("stale relay KEY_A must be released on resume");
            let press_b_pos = direct_keys
                .iter()
                .position(|e| {
                    e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_B as u16 && e.value == 1
                })
                .expect("direct KEY_B press must be delivered");
            assert!(release_a_pos < press_b_pos);

            let suppressed_status = relay_env
                .keyboard_listener
                .on_key_event(&fuiinput::KeyEvent {
                    timestamp: Some(30_000_000),
                    type_: Some(fuiinput::KeyEventType::Pressed),
                    key: Some(fidl_fuchsia_input::Key::A),
                    device_id: Some(SOURCE_ID),
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(suppressed_status, KeyEventStatus::NotHandled);
            assert!(read_uapi_events(&shared_file, &current_task).is_empty());

            // 5. Return ownership to UI: `pause()` flushes direct KEY_B release before next UI key.
            direct_input.pause();
            let pause_releases = read_uapi_events(&shared_file, &current_task);
            assert!(pause_releases.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_B as u16 && e.value == 0
            }));

            drop(reader_control);
            drop(_device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_deduplicate_synthetic_touch_scales_coordinates_to_display() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            direct_input.set_ownership_active(true);

            let relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 91;
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, _device_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor_with_ranges(
                    (-1000, 1000),
                    (0, 4000),
                ));
            registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register correlated touch device");

            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            let reader_control = reader_rx.await.unwrap();

            // Send (0, 2000) then (-1000, 4000) in X [-1000, 1000], Y [0, 4000] on 1080x2400 display.
            let report1 = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(0),
                        position_y: Some(2000),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![report1], 1).unwrap();
            ack_rx.next().await.unwrap();

            let events1 = read_uapi_events(&shared_file, &current_task);
            assert!(events1.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 540
            }));
            assert!(events1.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 1200
            }));

            let report2 = fir::InputReport {
                event_time: Some(200_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(-1000),
                        position_y: Some(4000),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![report2], 2).unwrap();
            ack_rx.next().await.unwrap();

            let events2 = read_uapi_events(&shared_file, &current_task);
            assert!(events2.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 0
            }));
            assert!(events2.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 2400
            }));

            drop(reader_control);
            drop(_device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_early_correlated_touch_registration_before_start_relays_scales_coordinates() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);

            const SOURCE_ID: u32 = 92;
            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, _device_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor_with_ranges(
                    (0, 4000),
                    (0, 8000),
                ));
            registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register correlated touch device before start_relays");

            let relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            direct_input.set_ownership_active(true);
            let reader_control = reader_rx.await.unwrap();

            let report = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(1000),
                        position_y: Some(2000),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![report], 1).unwrap();
            ack_rx.next().await.unwrap();

            let events = read_uapi_events(&shared_file, &current_task);
            assert!(events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 270
            }));
            assert!(events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 600
            }));

            drop(reader_control);
            drop(_device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_register_and_add_device_error_releases_shared_source_device() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = direct_input.shared_source_devices();

            let (mut relay, relay_handle) = new_input_relay();
            relay.shared_source_devices = Some(shared.clone());

            // Pre-occupy all minors in RELAY_MINOR_RANGE in kernel.device_registry so the upfront
            // `used_minors` check fails with ENOSPC before mutating `SharedSourceDevices`.
            let mut occupied_devs: Vec<_> = crate::RELAY_MINOR_RANGE
                .map(|minor| {
                    let occupying_device = crate::InputDevice::new_keyboard(
                        crate::InputDeviceInfo::new(KEYBOARD_INPUT_ID, format!("occupied_{minor}")),
                        &format!("occupied_{minor}"),
                        &kernel.inspect_node,
                    );
                    occupying_device.register(&kernel, minor).expect("occupy minor")
                })
                .collect();

            // Case 1: No active direct lease -> `shared` entry is not created and `device_infos` is
            // not leaked.
            const SOURCE_ID_1: u32 = 95;
            let err = register_and_add_device(
                &current_task,
                &mut relay,
                SOURCE_ID_1,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                    ..Default::default()
                },
                1080,
                2400,
            );
            assert_eq!(err, Err(errno!(ENOSPC)));
            assert!(!shared.contains(SOURCE_ID_1));
            assert!(relay_handle.device_infos.lock().get(&SOURCE_ID_1).is_none());

            // Case 2: Active direct lease with pre-open buffered events -> normal capacity
            // exhaustion returns ENOSPC without calling `reset_for_relay_removal()`, clearing
            // `buffered_events`, attaching a discarded inspect status, or leaking `device_infos`.
            const SOURCE_ID_2: u32 = 96;
            let direct_lease = shared.acquire_for_direct(SOURCE_ID_2);
            let reset_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reset_called_clone = reset_called.clone();
            let sample_event = uapi::input_event {
                time: timeval_from_time(zx::MonotonicInstant::from_nanos(10_000_000)),
                type_: uapi::EV_SYN as u16,
                code: uapi::SYN_REPORT as u16,
                value: 0,
            };
            {
                let mut open_files = direct_lease.open_files().lock();
                open_files.set_on_reset_hook(move || {
                    reset_called_clone.store(true, Ordering::Relaxed);
                });
                assert!(open_files.dispatch_events(&[sample_event]));
                assert_eq!(open_files.buffered_events.len(), 1);
            }
            let err2 = register_and_add_device(
                &current_task,
                &mut relay,
                SOURCE_ID_2,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                    ..Default::default()
                },
                1080,
                2400,
            );
            assert_eq!(err2, Err(errno!(ENOSPC)));
            assert!(shared.contains(SOURCE_ID_2));
            assert!(!shared.relay_active(SOURCE_ID_2));
            assert_eq!(shared.direct_count(SOURCE_ID_2), 1);
            assert!(relay_handle.device_infos.lock().get(&SOURCE_ID_2).is_none());
            assert!(!reset_called.load(Ordering::Relaxed));
            {
                let open_files = direct_lease.open_files().lock();
                assert_eq!(open_files.buffered_events.len(), 1);
                assert!(open_files.device_inspect_status().is_none());
            }

            // Case 3: Pre-existing `device_infos` entry (e.g. from uinput) is preserved on error.
            const SOURCE_ID_3: u32 = 97;
            let pre_existing_info = crate::InputDeviceInfo::new(
                TOUCH_INPUT_ID,
                "pre_existing_uinput_device".to_string(),
            );
            relay_handle.device_infos.lock().insert(SOURCE_ID_3, pre_existing_info.clone());
            let err3 = register_and_add_device(
                &current_task,
                &mut relay,
                SOURCE_ID_3,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                    ..Default::default()
                },
                1080,
                2400,
            );
            assert_eq!(err3, Err(errno!(ENOSPC)));
            assert!(!shared.contains(SOURCE_ID_3));
            let preserved = relay_handle
                .device_infos
                .lock()
                .get(&SOURCE_ID_3)
                .expect("pre-existing device_infos entry must be preserved")
                .clone();
            assert!(Arc::ptr_eq(&preserved, &pre_existing_info));

            // Replace the last occupied char minor with a numberless `inputN` sysfs collision so
            // `used_minors` leaves one candidate, `acquire_for_relay` runs, and `register()` fails
            // with EEXIST across all remaining candidates -> `shared_lease` drop must still release
            // `shared_source_devices`.
            let last_minor = crate::RELAY_MINOR_RANGE.end - 1;
            crate::InputDevice::unregister(
                &current_task,
                occupied_devs.pop().expect("last occupied device"),
            );
            let input_class = kernel.device_registry.objects.input_class();
            let _occupied_sysfs = kernel
                .device_registry
                .add_numberless_device(
                    format!("input{last_minor}").as_str().into(),
                    None,
                    input_class,
                    starnix_core::fs::sysfs::build_device_directory,
                )
                .expect("occupy last input sysfs name");

            // Case 4: Late `register()` failure with no direct lease -> `shared_lease` drop evicts
            // the `shared` entry and does not leak `device_infos`.
            const SOURCE_ID_4: u32 = 98;
            let err4 = register_and_add_device(
                &current_task,
                &mut relay,
                SOURCE_ID_4,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                    ..Default::default()
                },
                1080,
                2400,
            );
            assert_eq!(err4, Err(errno!(ENOSPC)));
            assert!(!shared.contains(SOURCE_ID_4));
            assert!(relay_handle.device_infos.lock().get(&SOURCE_ID_4).is_none());

            // Case 5: Late `register()` failure with an active direct lease -> `shared_lease` drop
            // keeps the entry with `relay_active == false` and does not leak `device_infos`.
            const SOURCE_ID_5: u32 = 99;
            let _direct_lease_5 = shared.acquire_for_direct(SOURCE_ID_5);
            let err5 = register_and_add_device(
                &current_task,
                &mut relay,
                SOURCE_ID_5,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                    ..Default::default()
                },
                1080,
                2400,
            );
            assert_eq!(err5, Err(errno!(ENOSPC)));
            assert!(shared.contains(SOURCE_ID_5));
            assert!(!shared.relay_active(SOURCE_ID_5));
            assert_eq!(shared.direct_count(SOURCE_ID_5), 1);
            assert!(relay_handle.device_infos.lock().get(&SOURCE_ID_5).is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_on_device_changed_added_replaces_existing_relay_device_preserving_direct_ref() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = direct_input.shared_source_devices();

            let mut relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 42;
            const SENTINEL_ID: u32 = 43;

            // 1. Add SOURCE_ID in relay first.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send initial OnDeviceChanged(Added)");
            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            // 2. Register correlated synthetic device in DirectInputManager.
            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, _device_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor());

            let direct_dev_id = registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register synthetic device");
            let initial_open_files = direct_input.device(direct_dev_id).unwrap().open_files;
            assert!(shared.relay_active(SOURCE_ID));
            assert_eq!(shared.direct_count(SOURCE_ID), 1);

            // Open /dev/input/eventX prior to replacing SOURCE_ID on the relay side.
            let initial_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            // 3. Send a replacement OnDeviceChanged(Added) for the same SOURCE_ID, followed by a
            // sentinel device addition on the ordered FIDL channel so we can deterministically wait
            // until the replacement has completed.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send replacement OnDeviceChanged(Added)");
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SENTINEL_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send sentinel OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 2 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SENTINEL_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Removed),
                    ..Default::default()
                })
                .expect("send sentinel OnDeviceChanged(Removed)");
            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            // Verify shared state: old relay ref was released and re-acquired without disturbing
            // `direct_count` or invalidating the shared `OpenedFiles`.
            assert!(shared.contains(SOURCE_ID));
            assert!(shared.relay_active(SOURCE_ID));
            assert_eq!(shared.direct_count(SOURCE_ID), 1);
            assert!(Arc::ptr_eq(
                &initial_open_files,
                &direct_input.device(direct_dev_id).unwrap().open_files
            ));
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            // Open the newly registered replacement /dev/input/eventX node; the stale pre-removal
            // file handle was cleared by `reset_for_relay_removal()` and no longer receives events.
            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            // Both the replaced relay device and the direct device continue delivering to `shared_file`.
            let ui_event = make_touch_event_with_phase_device_id_position(
                EventPhase::Add,
                1,
                SOURCE_ID,
                210.0,
                320.0,
            );
            answer_next_touch_watch_request(&mut relay_env.touch_source_stream, vec![ui_event])
                .await;
            answer_next_touch_watch_request(
                &mut relay_env.touch_source_stream,
                vec![make_empty_touch_event(SOURCE_ID)],
            )
            .await;
            assert!(read_uapi_events(&initial_file, &current_task).is_empty());
            let events_from_ui = read_uapi_events(&shared_file, &current_task);
            assert!(events_from_ui.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 210
            }));

            direct_input.set_ownership_active(true);
            let reader_control = reader_rx.await.unwrap();
            let direct_report = fir::InputReport {
                event_time: Some(300_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(640),
                        position_y: Some(480),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![direct_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            let events_from_direct = read_uapi_events(&shared_file, &current_task);
            assert!(events_from_direct.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 640
            }));

            {
                let open_files = direct_input.device(direct_dev_id).unwrap().open_files;
                let open_files_guard = open_files.lock();
                let dev_total = open_files_guard
                    .device_inspect_status()
                    .expect("device_inspect_status should be attached")
                    .total_uapi_events_generated_count
                    .load(Ordering::Relaxed);
                let file_total: u64 = open_files_guard
                    .iter()
                    .filter_map(|f| f.upgrade())
                    .map(|f| {
                        f.inspect_status
                            .as_ref()
                            .unwrap()
                            .uapi_events_generated_count
                            .load(Ordering::Relaxed)
                    })
                    .sum();
                assert_eq!(dev_total, file_total);
                assert!(dev_total > 0);
            }

            drop(reader_control);
            drop(_device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_drop_relay_then_direct_input_manager_cleans_up_shared_source_devices() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = direct_input.shared_source_devices();

            let relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_RELAY_AND_DIRECT: u32 = 71;
            const SOURCE_RELAY_ONLY: u32 = 72;

            for source_id in [SOURCE_RELAY_AND_DIRECT, SOURCE_RELAY_ONLY] {
                relay_env
                    .device_listener_proxy
                    .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                        device_id: Some(source_id),
                        action: Some(fidl_fuchsia_ui_input::Action::Added),
                        descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                            touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .expect("send OnDeviceChanged(Added)");
            }
            while relay_env.relay_handle.num_devices() != 2 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            // Register a correlated direct device for SOURCE_RELAY_AND_DIRECT and keep its server
            // end alive so it does not disconnect via PEER_CLOSED.
            let (device_proxy, _device_server) =
                fidl::endpoints::create_proxy::<fir::InputDeviceMarker>();
            let direct_dev_id = direct_input
                .add_device_with_descriptor_and_options(
                    device_proxy,
                    make_direct_touch_descriptor(),
                    crate::direct_input::DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_RELAY_AND_DIRECT),
                        ..Default::default()
                    },
                )
                .await
                .expect("add correlated direct device");

            let shared_open_files = direct_input.device(direct_dev_id).unwrap().open_files;
            let observed_strong_count = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
            let observed_strong_count_clone = observed_strong_count.clone();
            let direct_input_weak = Arc::downgrade(&direct_input);
            shared_open_files.lock().set_on_reset_hook(move || {
                observed_strong_count_clone
                    .store(direct_input_weak.strong_count(), Ordering::SeqCst);
            });

            assert!(shared.relay_active(SOURCE_RELAY_AND_DIRECT));
            assert_eq!(shared.direct_count(SOURCE_RELAY_AND_DIRECT), 1);
            assert!(shared.relay_active(SOURCE_RELAY_ONLY));
            assert_eq!(shared.direct_count(SOURCE_RELAY_ONLY), 0);

            // Drop all relay streams/channels without sending OnDeviceChanged(Removed) so the
            // relay loop terminates and drops `InputEventsRelay`.
            drop(relay_env);

            while shared.contains(SOURCE_RELAY_ONLY)
                || shared.relay_active(SOURCE_RELAY_AND_DIRECT)
                || Arc::strong_count(&direct_input) > 1
            {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            // `InputEventsRelay::start_relays()` must drop its `Arc<DirectInputManager>` before
            // dropping `self` (and its `SharedRelayLease`s), so `direct_input`'s strong count
            // is already 1 when `reset_for_relay_removal()` runs.
            assert_eq!(observed_strong_count.load(Ordering::SeqCst), 1);

            // SOURCE_RELAY_ONLY must be evicted, while SOURCE_RELAY_AND_DIRECT stays alive with
            // `direct_count == 1` until `DirectInputManager` drops.
            assert!(!shared.contains(SOURCE_RELAY_ONLY));
            assert!(shared.contains(SOURCE_RELAY_AND_DIRECT));
            assert!(!shared.relay_active(SOURCE_RELAY_AND_DIRECT));
            assert_eq!(shared.direct_count(SOURCE_RELAY_AND_DIRECT), 1);

            // Drop `DirectInputManager` while `_device_server` is still open.
            drop(direct_input);
            assert!(!shared.contains(SOURCE_RELAY_AND_DIRECT));
            assert_eq!(shared.len(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_drop_direct_input_manager_then_relay_cleans_up_shared_source_devices() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            direct_input.set_ownership_active(true);
            let shared = direct_input.shared_source_devices();

            let (mut relay, _relay_handle) = new_input_relay();
            relay.shared_source_devices = Some(shared.clone());

            const SOURCE_ID: u32 = 81;
            register_and_add_device(
                &current_task,
                &mut relay,
                SOURCE_ID,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                    ..Default::default()
                },
                1080,
                2400,
            )
            .expect("register relay device");

            let (device_client, reader_rx, mut ack_rx, _device_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor());
            direct_input
                .add_device_with_descriptor_and_options(
                    device_client.into_proxy(),
                    make_direct_touch_descriptor(),
                    crate::direct_input::DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_ID),
                        ..Default::default()
                    },
                )
                .await
                .expect("add correlated direct device");

            assert!(shared.relay_active(SOURCE_ID));
            assert_eq!(shared.direct_count(SOURCE_ID), 1);

            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            let reader_control = reader_rx.await.unwrap();
            let touch_down = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(300),
                        position_y: Some(400),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![touch_down], 1).unwrap();
            ack_rx.next().await.unwrap();

            let touch_events = read_uapi_events(&shared_file, &current_task);
            assert!(touch_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 1
            }));

            // Drop `DirectInputManager` first while `InputEventsRelay` and `_device_server_task`
            // are still alive; `Drop` must flush contact releases to `shared_file`.
            drop(direct_input);
            let drop_releases = read_uapi_events(&shared_file, &current_task);
            assert!(drop_releases.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == -1
            }));
            assert!(drop_releases.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 0
            }));
            assert!(shared.contains(SOURCE_ID));
            assert!(shared.relay_active(SOURCE_ID));
            assert_eq!(shared.direct_count(SOURCE_ID), 0);

            // Dropping `DirectInputManager` must also clear `direct_ownership_active` so
            // subsequent relay events resume delivering to `shared_file`.
            relay.process_touch_event(
                vec![make_touch_event_with_phase_device_id_position(
                    EventPhase::Add,
                    2,
                    SOURCE_ID,
                    500.0,
                    600.0,
                )],
                1,
            );
            let resumed_relay_events = read_uapi_events(&shared_file, &current_task);
            assert!(resumed_relay_events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 500
            }));

            // Drop `InputEventsRelay` without removing SOURCE_ID explicitly.
            drop(relay);
            assert!(!shared.contains(SOURCE_ID));
            assert_eq!(shared.len(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remove_device_drops_shared_lease_before_updating_num_devices() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = direct_input.shared_source_devices();

            let (mut relay, relay_handle) = new_input_relay();
            relay.shared_source_devices = Some(shared.clone());

            const SOURCE_ID: u32 = 82;
            register_and_add_device(
                &current_task,
                &mut relay,
                SOURCE_ID,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                    ..Default::default()
                },
                1080,
                2400,
            )
            .expect("register relay device");
            assert_eq!(relay_handle.num_devices(), 1);

            let direct_lease = shared.acquire_for_direct(SOURCE_ID);
            let observed_num_devices = Arc::new(AtomicU64::new(u64::MAX));
            let observed_num_devices_clone = observed_num_devices.clone();
            let relay_handle_clone = relay_handle.clone();
            direct_lease.open_files().lock().set_on_reset_hook(move || {
                observed_num_devices_clone
                    .store(relay_handle_clone.num_devices(), Ordering::SeqCst);
            });

            relay.remove_device(&current_task, SOURCE_ID);

            assert_eq!(observed_num_devices.load(Ordering::SeqCst), 1);
            assert_eq!(relay_handle.num_devices(), 0);
            assert!(!shared.relay_active(SOURCE_ID));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_correlated_synthetic_touch_suppresses_unadvertised_axes_and_capabilities() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);

            let relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 91;

            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let composite_descriptor = fir::DeviceDescriptor {
                device_information: Some(fir::DeviceInformation {
                    vendor_id: Some(0x18d1),
                    product_id: Some(0xabcd),
                    version: Some(1),
                    product_name: Some("Synthetic Composite Touch".to_string()),
                    ..Default::default()
                }),
                touch: Some(fir::TouchDescriptor {
                    input: Some(fir::TouchInputDescriptor {
                        contacts: Some(vec![fir::ContactInputDescriptor {
                            position_x: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 1080 },
                                unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                            }),
                            position_y: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 2400 },
                                unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                            }),
                            pressure: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 100 },
                                unit: fir::Unit { type_: fir::UnitType::None, exponent: 0 },
                            }),
                            contact_width: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 100 },
                                unit: fir::Unit { type_: fir::UnitType::None, exponent: 0 },
                            }),
                            contact_height: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 100 },
                                unit: fir::Unit { type_: fir::UnitType::None, exponent: 0 },
                            }),
                            ..Default::default()
                        }]),
                        max_contacts: Some(20),
                        touch_type: Some(fir::TouchType::Touchscreen),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                mouse: Some(fir::MouseDescriptor::default()),
                keyboard: Some(fir::KeyboardDescriptor::default()),
                ..Default::default()
            };

            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, device_server_task) =
                spawn_mock_direct_input_device(composite_descriptor);

            let device_id = registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register correlated synthetic device");
            assert_eq!(
                direct_input.device(device_id).unwrap().converter.lock().touch.max_slots(),
                starnix_modules_input_report_event_conversion::RELAY_MAX_TOUCH_SLOTS
            );

            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            direct_input.set_ownership_active(true);
            let reader_control = reader_rx.await.unwrap();

            let contacts = (1..=10)
                .map(|id| fir::ContactInputReport {
                    contact_id: Some(id),
                    position_x: Some(id as i64 * 50),
                    position_y: Some(id as i64 * 100),
                    pressure: Some(42),
                    contact_width: Some(20),
                    contact_height: Some(30),
                    ..Default::default()
                })
                .collect();
            let direct_report = fir::InputReport {
                event_time: Some(200_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(contacts),
                    ..Default::default()
                }),
                mouse: Some(fir::MouseInputReport {
                    movement_x: Some(15),
                    pressed_buttons: Some(vec![1]),
                    ..Default::default()
                }),
                keyboard: Some(fir::KeyboardInputReport {
                    pressed_keys3: Some(vec![fidl_fuchsia_input::Key::A]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![direct_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            let events = read_uapi_events(&shared_file, &current_task);
            assert!(events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16 && e.code == uapi::ABS_MT_POSITION_X as u16
            }));
            assert!(events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 1
            }));
            assert!(!events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && matches!(
                        e.code as u32,
                        uapi::ABS_MT_PRESSURE | uapi::ABS_MT_TOUCH_MAJOR | uapi::ABS_MT_TOUCH_MINOR
                    )
            }));
            // FIDL `TOUCH_MAX_CONTACTS` is 10, so all 10 contacts map to slots `0..=9` while
            // `max_slots()` is clamped to `RELAY_MAX_TOUCH_SLOTS` (11, `0..=10`).
            let slots: Vec<i32> = events
                .iter()
                .filter(|e| e.type_ == uapi::EV_ABS as u16 && e.code == uapi::ABS_MT_SLOT as u16)
                .map(|e| e.value)
                .collect();
            assert_eq!(slots, (0..10).collect::<Vec<_>>());
            assert!(!events.iter().any(|e| e.type_ == uapi::EV_REL as u16));
            assert!(!events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16
                    && matches!(e.code as u32, uapi::KEY_A | uapi::BTN_LEFT)
            }));

            drop(reader_control);
            drop(device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_deduplicate_synthetic_mouse_and_ownership_handoff() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            assert!(!direct_input.is_ownership_active());

            let mut relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 77;

            // 1. Relay adds mouse device via DeviceListener.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        mouse: Some(fidl_fuchsia_ui_input::MouseDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            // 2. DirectInputManager registers correlated mouse with `source_device_id`.
            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, _device_server_task) =
                spawn_mock_direct_input_device(make_direct_mouse_descriptor());
            registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register synthetic mouse");
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            // 3. UI owns input: MouseSourceV2 delivers BTN_LEFT press to `shared_file`.
            let ui_mouse_press = fuipointer::MouseEvent {
                timestamp: Some(10_000_000),
                pointer_sample: Some(fuipointer::MousePointerSample {
                    device_id: Some(SOURCE_ID),
                    pressed_buttons: Some(vec![1]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            answer_next_mouse_watch_request(&mut relay_env.mouse_stream, vec![ui_mouse_press])
                .await;

            let ui_events = read_uapi_events(&shared_file, &current_task);
            assert!(ui_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_LEFT as u16 && e.value == 1
            }));

            // 4. Direct ownership resumes: stale UI BTN_LEFT release flushes synchronously before
            // direct mouse events; extended buttons (6, 7, 8) are suppressed while BTN_LEFT and
            // REL_X are delivered.
            direct_input.set_ownership_active(true);
            let reader_control = reader_rx.await.unwrap();

            let direct_mouse_report = fir::InputReport {
                event_time: Some(20_000_000),
                mouse: Some(fir::MouseInputReport {
                    movement_x: Some(12),
                    pressed_buttons: Some(vec![1, 6, 7, 8]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![direct_mouse_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            let direct_events = read_uapi_events(&shared_file, &current_task);
            let release_left_pos = direct_events
                .iter()
                .position(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::BTN_LEFT as u16
                        && e.value == 0
                })
                .expect("stale relay BTN_LEFT must be released on resume");
            let press_left_pos = direct_events
                .iter()
                .position(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::BTN_LEFT as u16
                        && e.value == 1
                })
                .expect("direct BTN_LEFT press must be delivered");
            assert!(release_left_pos < press_left_pos);
            assert!(direct_events.iter().any(|e| {
                e.type_ == uapi::EV_REL as u16 && e.code == uapi::REL_X as u16 && e.value == 12
            }));
            assert!(!direct_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16
                    && matches!(e.code as u32, uapi::BTN_FORWARD | uapi::BTN_BACK | uapi::BTN_TASK)
            }));

            // Suppressed UI mouse events while direct ownership is active must emit nothing.
            let suppressed_ui_mouse = fuipointer::MouseEvent {
                timestamp: Some(30_000_000),
                pointer_sample: Some(fuipointer::MousePointerSample {
                    device_id: Some(SOURCE_ID),
                    relative_motion: Some([25.0, 0.0]),
                    pressed_buttons: Some(vec![]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            answer_next_mouse_watch_request(&mut relay_env.mouse_stream, vec![suppressed_ui_mouse])
                .await;
            assert!(read_uapi_events(&shared_file, &current_task).is_empty());

            // 5. `pause()` flushes direct BTN_LEFT release.
            direct_input.pause();
            let pause_releases = read_uapi_events(&shared_file, &current_task);
            assert!(pause_releases.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_LEFT as u16 && e.value == 0
            }));

            drop(reader_control);
            drop(_device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_shared_source_devices_race_suppression_and_reverse_generation_ordering() {
        let shared = Arc::new(SharedSourceDevices::default());
        const SOURCE_ID: u32 = 303;
        let relay_lease = shared.acquire_for_relay(SOURCE_ID);

        let dispatch_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // 1. When direct ownership is inactive, `sync_and_dispatch_if_relay_active` updates
        // `relay_state` and executes `dispatch()`.
        let count_clone = dispatch_count.clone();
        assert!(relay_lease.sync_and_dispatch_if_relay_active(
            0,
            |state| {
                state.touch_slots.insert(0);
            },
            move || {
                count_clone.fetch_add(1, Ordering::Relaxed);
            },
        ));
        assert_eq!(dispatch_count.load(Ordering::Relaxed), 1);

        // 2. Once `begin_direct_ownership_and_flush_releases(1)` runs, `relay_state` is drained
        // and any racing `sync_and_dispatch_if_relay_active` returns `false` without dispatching.
        let flushed_events = Arc::new(starnix_sync::Mutex::new(Vec::new()));
        let flushed_clone = flushed_events.clone();
        relay_lease.open_files().lock().set_on_dispatch_hook(move |events| {
            flushed_clone.lock().extend_from_slice(events);
        });
        shared.begin_direct_ownership_and_flush_releases(1);
        assert!(flushed_events.lock().iter().any(|e| {
            e.type_ == uapi::EV_ABS as u16
                && e.code == uapi::ABS_MT_TRACKING_ID as u16
                && e.value == -1
        }));
        flushed_events.lock().clear();

        let count_clone = dispatch_count.clone();
        assert!(!relay_lease.sync_and_dispatch_if_relay_active(
            0,
            |state| {
                state.touch_slots.insert(1);
            },
            move || {
                count_clone.fetch_add(1, Ordering::Relaxed);
            },
        ));
        assert_eq!(dispatch_count.load(Ordering::Relaxed), 1);

        // `flush_pending_releases_for_generation(1)` sees `flushed_generation >= 1` and flushes nothing.
        relay_lease.flush_pending_releases_for_generation(1);
        assert!(flushed_events.lock().is_empty());
        assert!(shared.relay_state(SOURCE_ID).unwrap().is_empty());

        // 3. Return to relay ownership and test reverse generation ordering:
        // `flush_pending_releases_for_generation(2)` dispatches while holding
        // `DirectInputSharedSourceDevicesLock`, so a concurrent
        // `begin_direct_ownership_and_flush_releases(2)` blocks until dispatch completes and
        // does not double-flush.
        shared.set_direct_ownership_active(false);
        let count_clone = dispatch_count.clone();
        assert!(relay_lease.sync_and_dispatch_if_relay_active(
            1,
            |state| {
                state.mouse_buttons.insert(uapi::BTN_LEFT as u16);
            },
            move || {
                count_clone.fetch_add(1, Ordering::Relaxed);
            },
        ));
        assert_eq!(dispatch_count.load(Ordering::Relaxed), 2);

        let (hook_entered_tx, hook_entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (helper_ready_tx, helper_ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let helper_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let helper_completed_clone = helper_completed.clone();
        let shared_for_helper = shared.clone();
        let helper = std::thread::spawn(move || {
            hook_entered_rx.recv().expect("receive dispatch hook signal");
            helper_ready_tx.send(()).expect("signal helper ready");
            shared_for_helper.begin_direct_ownership_and_flush_releases(2);
            helper_completed_clone.store(true, Ordering::SeqCst);
        });

        let mut hook_entered_tx = Some(hook_entered_tx);
        let mut helper_ready_rx = Some(helper_ready_rx);
        let flushed_clone = flushed_events.clone();
        let helper_completed_check = helper_completed.clone();
        relay_lease.open_files().lock().set_on_dispatch_hook(move |events| {
            flushed_clone.lock().extend_from_slice(events);
            if let (Some(tx), Some(rx)) = (hook_entered_tx.take(), helper_ready_rx.take()) {
                tx.send(()).expect("signal helper thread");
                rx.recv().expect("wait for helper to enter begin_direct_ownership");
                std::thread::sleep(std::time::Duration::from_millis(20));
                assert!(
                    !helper_completed_check.load(Ordering::SeqCst),
                    "begin_direct_ownership_and_flush_releases(2) must block until flush_pending_releases_for_generation(2) finishes dispatch"
                );
            }
        });

        relay_lease.flush_pending_releases_for_generation(2);
        helper.join().expect("helper thread must finish");
        assert!(helper_completed.load(Ordering::SeqCst));
        assert_eq!(
            flushed_events
                .lock()
                .iter()
                .filter(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::BTN_LEFT as u16
                        && e.value == 0
                })
                .count(),
            1,
            "BTN_LEFT release must be flushed exactly once without double-flushing"
        );
    }

    #[::fuchsia::test]
    async fn test_relay_remove_and_readd_while_direct_active_resets_and_buffers_events() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = direct_input.shared_source_devices();

            let relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 88;

            // 1. Add relay device and correlated direct device, then open initial relay node.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send initial OnDeviceChanged(Added)");
            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, device_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor());
            let direct_dev_id = registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register correlated direct device");
            let shared_open_files = direct_input.device(direct_dev_id).unwrap().open_files;

            let initial_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            {
                let guard = shared_open_files.lock();
                assert_eq!(guard.files.len(), 1);
                assert!(guard.has_been_opened);
                assert!(guard.device_inspect_status.is_some());
            }

            // 2. Remove relay device while direct device still holds `SharedDirectLease`.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Removed),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Removed)");
            while relay_env.relay_handle.num_devices() != 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert!(shared.contains(SOURCE_ID));
            assert!(!shared.relay_active(SOURCE_ID));
            assert_eq!(shared.direct_count(SOURCE_ID), 1);
            {
                let guard = shared_open_files.lock();
                assert!(guard.files.is_empty(), "stale Weak<InputFile> refs must be cleared");
                assert!(!guard.has_been_opened, "has_been_opened must reset to false");
                assert!(guard.device_inspect_status.is_none());
            }

            // 3. Dispatch direct events before relay re-adds the device: they must buffer in
            // `buffered_events` rather than going to the old closed node or being dropped.
            direct_input.set_ownership_active(true);
            let reader_control = reader_rx.await.unwrap();
            let pre_readd_report = fir::InputReport {
                event_time: Some(150_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(432),
                        position_y: Some(876),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![pre_readd_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            assert!(read_uapi_events(&initial_file, &current_task).is_empty());
            let buffered_count = {
                let guard = shared_open_files.lock();
                assert!(
                    !guard.buffered_events.is_empty(),
                    "pre-open events before re-add must be buffered"
                );
                guard.buffered_events.len() as u64
            };

            // 4. Re-add the relay device: `register_and_add_device()` backfills `buffered_events`
            // into the new `InputDeviceStatus` and opening the new node delivers them.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send re-add OnDeviceChanged(Added)");
            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            {
                let guard = shared_open_files.lock();
                let status = guard
                    .device_inspect_status()
                    .expect("new InputDeviceStatus must be attached after re-add");
                assert_eq!(
                    status.total_uapi_events_generated_count.load(Ordering::Relaxed),
                    buffered_count
                );
            }

            let readded_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            let delivered = read_uapi_events(&readded_file, &current_task);
            assert!(delivered.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_X as u16
                    && e.value == 432
            }));
            assert!(delivered.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 876
            }));

            drop(reader_control);
            drop(device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_relay_remove_while_direct_active_clears_buffered_events_and_relay_state() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = direct_input.shared_source_devices();

            let mut relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 89;

            // 1. Add relay mouse device and correlated direct device, keeping the initial relay
            // node unopened so UI events buffer in `buffered_events` while populating
            // `relay_state`.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        mouse: Some(fidl_fuchsia_ui_input::MouseDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send initial OnDeviceChanged(Added)");
            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, _reader_rx, _ack_rx, device_server_task) =
                spawn_mock_direct_input_device(make_direct_mouse_descriptor());
            let direct_dev_id = registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register correlated direct device");
            let shared_open_files = direct_input.device(direct_dev_id).unwrap().open_files;

            let ui_mouse_press = fuipointer::MouseEvent {
                timestamp: Some(10_000_000),
                pointer_sample: Some(fuipointer::MousePointerSample {
                    device_id: Some(SOURCE_ID),
                    pressed_buttons: Some(vec![1]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            answer_next_mouse_watch_request(&mut relay_env.mouse_stream, vec![ui_mouse_press])
                .await;

            assert!(
                !shared_open_files.lock().buffered_events.is_empty(),
                "unopened relay node must buffer UI mouse press in buffered_events"
            );
            assert!(
                !shared.relay_state(SOURCE_ID).unwrap().is_empty(),
                "UI mouse press must populate shared relay_state"
            );

            // 2. Remove relay device while direct device still holds `SharedDirectLease`:
            // `release_from_relay()` must clear both `buffered_events` and `relay_state`.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Removed),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Removed)");
            while relay_env.relay_handle.num_devices() != 0 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert!(shared.contains(SOURCE_ID));
            assert!(!shared.relay_active(SOURCE_ID));
            assert_eq!(shared.direct_count(SOURCE_ID), 1);
            assert!(
                shared.relay_state(SOURCE_ID).unwrap().is_empty(),
                "release_from_relay() must clear relay_state"
            );
            assert!(
                shared_open_files.lock().buffered_events.is_empty(),
                "reset_for_relay_removal() must clear pre-removal buffered_events"
            );

            // 3. Re-add the relay device, open the new node, and resume direct ownership: neither
            // pre-removal buffered events nor stale relay release events may be delivered.
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        mouse: Some(fidl_fuchsia_ui_input::MouseDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send re-add OnDeviceChanged(Added)");
            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let readded_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            assert!(
                read_uapi_events(&readded_file, &current_task).is_empty(),
                "pre-removal buffered events must not be delivered after re-add"
            );

            direct_input.set_ownership_active(true);
            assert!(
                read_uapi_events(&readded_file, &current_task).is_empty(),
                "stale relay release events must not be delivered on resume after removal"
            );

            drop(device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_correlated_media_and_touch_buttons_flushed_on_resume_without_double_flush() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);

            let mut relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const TOUCH_SOURCE_ID: u32 = 111;
            const KB_SOURCE_ID: u32 = 112;

            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(TOUCH_SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("add touch device");
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(KB_SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("add keyboard device");

            while relay_env.relay_handle.num_devices() != 2 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (touch_client, _touch_reader_rx, _touch_ack_rx, touch_server_task) =
                spawn_mock_direct_input_device(make_direct_touch_descriptor());
            let (kb_client, _kb_reader_rx, _kb_ack_rx, kb_server_task) =
                spawn_mock_direct_input_device(make_direct_keyboard_descriptor());

            registry
                .register_synthetic_device(touch_client, Some(TOUCH_SOURCE_ID), None, None)
                .await
                .expect("register correlated touch");
            registry
                .register_synthetic_device(kb_client, Some(KB_SOURCE_ID), None, None)
                .await
                .expect("register correlated keyboard");

            let touch_file = open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            let kb_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start + 1);

            // Press media button (KEY_POWER) and touch button (TouchButton::Palm -> KEY_SLEEP)
            // while UI owns input.
            relay_env
                .media_buttons_listener
                .on_event(MediaButtonsEvent {
                    power: Some(true),
                    device_id: Some(KB_SOURCE_ID),
                    ..Default::default()
                })
                .await
                .expect("send media button press");
            relay_env
                .touch_buttons_listener
                .on_event(TouchButtonsEvent {
                    pressed_buttons: Some(vec![TouchButton::Palm]),
                    device_info: Some(TouchDeviceInfo {
                        id: Some(TOUCH_SOURCE_ID),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .await
                .expect("send touch button press");

            let kb_press = read_uapi_events(&kb_file, &current_task);
            assert!(kb_press.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_POWER as u16 && e.value == 1
            }));
            let touch_press = read_uapi_events(&touch_file, &current_task);
            assert!(touch_press.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_SLEEP as u16 && e.value == 1
            }));

            // Synchronous handoff on `DirectInputManager::resume()` must flush KEY_POWER = 0 and
            // KEY_SLEEP = 0 immediately.
            direct_input.set_ownership_active(true);

            let kb_resume_releases = read_uapi_events(&kb_file, &current_task);
            assert_eq!(
                kb_resume_releases
                    .iter()
                    .filter(|e| {
                        e.type_ == uapi::EV_KEY as u16
                            && e.code == uapi::KEY_POWER as u16
                            && e.value == 0
                    })
                    .count(),
                1,
                "KEY_POWER release must be flushed synchronously on resume"
            );
            let touch_resume_releases = read_uapi_events(&touch_file, &current_task);
            assert_eq!(
                touch_resume_releases
                    .iter()
                    .filter(|e| {
                        e.type_ == uapi::EV_KEY as u16
                            && e.code == uapi::KEY_SLEEP as u16
                            && e.value == 0
                    })
                    .count(),
                1,
                "KEY_SLEEP release must be flushed synchronously on resume"
            );

            // Trigger `flush_all_releases` in `run_relays` via a follow-up UI touch event; must
            // NOT double-flush KEY_POWER = 0 or KEY_SLEEP = 0.
            answer_next_touch_watch_request(
                &mut relay_env.touch_source_stream,
                vec![make_empty_touch_event(TOUCH_SOURCE_ID)],
            )
            .await;
            assert!(read_uapi_events(&kb_file, &current_task).is_empty());
            assert!(read_uapi_events(&touch_file, &current_task).is_empty());

            drop(touch_server_task);
            drop(kb_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_deduplicate_synthetic_consumer_control_and_media_buttons_handoff() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);

            let relay_env = start_test_relay_with_device_listener(
                &kernel,
                Some(direct_input.clone()),
                1080,
                2400,
            )
            .await;

            const SOURCE_ID: u32 = 67;

            // 1. Relay adds a consumer-control-only device (`keyboard: None`).
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(SOURCE_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        consumer_control: Some(
                            fidl_fuchsia_ui_input::ConsumerControlDescriptor::default(),
                        ),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != 1 {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            // 2. Register correlated synthetic consumer-control device in DirectInputManager.
            let registry = crate::InputDeviceRegistry::new(direct_input.clone());
            let (device_client, reader_rx, mut ack_rx, _device_server_task) =
                spawn_mock_direct_input_device(make_direct_consumer_control_descriptor());
            registry
                .register_synthetic_device(device_client, Some(SOURCE_ID), None, None)
                .await
                .expect("register synthetic consumer control");
            assert_eq!(list_all_input_char_minors(&kernel), vec![crate::RELAY_MINOR_RANGE.start]);

            let shared_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            // 3. UI owns input: MediaButtonsListener delivers KEY_VOLUMEUP press to `shared_file`.
            relay_env
                .media_buttons_listener
                .on_event(MediaButtonsEvent {
                    volume_up: Some(true),
                    device_id: Some(SOURCE_ID),
                    ..Default::default()
                })
                .await
                .expect("send media volume_up");
            let ui_events = read_uapi_events(&shared_file, &current_task);
            assert!(ui_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16
                    && e.code == uapi::KEY_VOLUMEUP as u16
                    && e.value == 1
            }));

            // 4. Starnix takes direct ownership: synchronous handoff flushes KEY_VOLUMEUP = 0,
            // direct ConsumerControlInputReport delivers KEY_POWER while suppressing KEY_MICMUTE,
            // and subsequent MediaButtonsListener events are suppressed.
            direct_input.set_ownership_active(true);
            let resume_releases = read_uapi_events(&shared_file, &current_task);
            assert!(resume_releases.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16
                    && e.code == uapi::KEY_VOLUMEUP as u16
                    && e.value == 0
            }));

            let reader_control = reader_rx.await.unwrap();
            let direct_report = fir::InputReport {
                event_time: Some(20_000_000),
                consumer_control: Some(fir::ConsumerControlInputReport {
                    pressed_buttons: Some(vec![
                        fir::ConsumerControlButton::Power,
                        fir::ConsumerControlButton::MicMute,
                    ]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![direct_report], 1).unwrap();
            ack_rx.next().await.unwrap();

            let direct_events = read_uapi_events(&shared_file, &current_task);
            assert!(direct_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_POWER as u16 && e.value == 1
            }));
            assert!(!direct_events.iter().any(|e| e.code == uapi::KEY_MICMUTE as u16));

            relay_env
                .media_buttons_listener
                .on_event(MediaButtonsEvent {
                    volume_down: Some(true),
                    device_id: Some(SOURCE_ID),
                    ..Default::default()
                })
                .await
                .expect("send suppressed media volume_down");
            assert!(read_uapi_events(&shared_file, &current_task).is_empty());

            // 5. Return ownership to UI: `pause()` flushes direct KEY_POWER = 0 and subsequent
            // MediaButtonsListener events deliver KEY_VOLUMEDOWN = 1 again.
            direct_input.pause();
            let pause_releases = read_uapi_events(&shared_file, &current_task);
            assert!(pause_releases.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_POWER as u16 && e.value == 0
            }));

            relay_env
                .media_buttons_listener
                .on_event(MediaButtonsEvent {
                    volume_down: Some(true),
                    device_id: Some(SOURCE_ID),
                    ..Default::default()
                })
                .await
                .expect("send resumed media volume_down");
            let resumed_ui_events = read_uapi_events(&shared_file, &current_task);
            assert!(resumed_ui_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16
                    && e.code == uapi::KEY_VOLUMEDOWN as u16
                    && e.value == 1
            }));

            drop(reader_control);
            drop(_device_server_task);
            shutdown_test_relay_and_direct_input(relay_env, registry, direct_input).await;
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_racing_media_and_touch_button_events_suppressed_when_direct_active() {
        spawn_kernel_and_run(async move |current_task| {
            let shared = Arc::new(SharedSourceDevices::default());
            const TOUCH_SOURCE_ID: u32 = 201;
            const KB_SOURCE_ID: u32 = 202;

            let (mut relay, _relay_handle) = new_input_relay();
            relay.shared_source_devices = Some(shared.clone());

            let touch_lease = shared.acquire_for_relay(TOUCH_SOURCE_ID);
            let kb_lease = shared.acquire_for_relay(KB_SOURCE_ID);

            let inspector = fuchsia_inspect::Inspector::default();
            let root_namespace_node = current_task
                .lookup_path_from_root(".".into())
                .expect("failed to get namespace node for root");

            let touch_input_file = Arc::new(InputFile::new_touch(
                InputDeviceInfo::new(
                    input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                    "touch_device".to_string(),
                ),
                1080,
                2400,
                inspector.root(),
            ));
            touch_lease.open_files().lock().on_file_opened(&touch_input_file);
            let touch_file_handle = FileObject::new(
                &current_task,
                Box::new(crate::input_file::ArcInputFile(touch_input_file)),
                root_namespace_node.clone(),
                OpenFlags::empty(),
            )
            .expect("FileObject::new failed");

            let kb_input_file = Arc::new(InputFile::new_keyboard(
                InputDeviceInfo::new(
                    input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                    "keyboard_device".to_string(),
                ),
                inspector.root(),
            ));
            kb_lease.open_files().lock().on_file_opened(&kb_input_file);
            let kb_file_handle = FileObject::new(
                &current_task,
                Box::new(crate::input_file::ArcInputFile(kb_input_file)),
                root_namespace_node,
                OpenFlags::empty(),
            )
            .expect("FileObject::new failed");

            // Also push a dead `Weak<InputFile>` so we can verify `open_files.retain(...)` does
            // not run and mutate `open_files` when suppressed.
            touch_lease.open_files().lock().push(std::sync::Weak::new());
            kb_lease.open_files().lock().push(std::sync::Weak::new());

            let mut touch_state =
                DeviceState::new_touch(TOUCH_SOURCE_ID, touch_lease.open_files().clone(), None);
            touch_state.shared_lease = Some(touch_lease);
            relay.devices.insert(TOUCH_SOURCE_ID, touch_state);

            let mut kb_state =
                DeviceState::new_keyboard(KB_SOURCE_ID, kb_lease.open_files().clone(), None);
            kb_state.shared_lease = Some(kb_lease);
            relay.devices.insert(KB_SOURCE_ID, kb_state);

            // Simulate direct ownership racing to `true` before `process_media_button_event` /
            // `process_touch_button_event` execute.
            shared.begin_direct_ownership_and_flush_releases(1);

            let (media_proxy, mut media_stream) =
                fidl::endpoints::create_proxy_and_stream::<fuipolicy::MediaButtonsListenerMarker>();
            let media_fut = media_proxy.on_event(MediaButtonsEvent {
                power: Some(true),
                function: Some(true),
                device_id: Some(KB_SOURCE_ID),
                ..Default::default()
            });
            let media_req = media_stream.next().await.unwrap().unwrap();
            let pressed_after =
                relay.process_media_button_event(media_req, false, true, false, false, 0);
            media_fut.await.expect("media responder must be answered");
            assert_eq!(pressed_after, (false, false, false, false));
            assert!(read_uapi_events(&kb_file_handle, &current_task).is_empty());
            assert_eq!(relay.devices.get(&KB_SOURCE_ID).unwrap().open_files.lock().len(), 2);
            assert!(relay.devices.get(&KB_SOURCE_ID).unwrap().active_media_buttons.is_empty());
            assert!(shared.relay_state(KB_SOURCE_ID).unwrap().is_empty());

            let (touch_btn_proxy, mut touch_btn_stream) =
                fidl::endpoints::create_proxy_and_stream::<fuipolicy::TouchButtonsListenerMarker>();
            let mut prev_touch_buttons = new_touch_buttons_bitvec();
            prev_touch_buttons.set(TouchButton::SwipeUp.into_primitive() as usize, true);
            let touch_btn_fut = touch_btn_proxy.on_event(TouchButtonsEvent {
                pressed_buttons: Some(vec![TouchButton::Palm, TouchButton::SwipeUp]),
                device_info: Some(TouchDeviceInfo {
                    id: Some(TOUCH_SOURCE_ID),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let touch_btn_req = touch_btn_stream.next().await.unwrap().unwrap();
            let touch_buttons_after =
                relay.process_touch_button_event(touch_btn_req, &prev_touch_buttons, 0);
            touch_btn_fut.await.expect("touch buttons responder must be answered");
            assert_eq!(touch_buttons_after, new_touch_buttons_bitvec());
            assert!(read_uapi_events(&touch_file_handle, &current_task).is_empty());
            assert_eq!(relay.devices.get(&TOUCH_SOURCE_ID).unwrap().open_files.lock().len(), 2);
            assert!(relay.devices.get(&TOUCH_SOURCE_ID).unwrap().active_touch_buttons.is_empty());
            assert!(shared.relay_state(TOUCH_SOURCE_ID).unwrap().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_racing_touch_event_suppressed_and_resets_converter_when_direct_active() {
        spawn_kernel_and_run(async move |current_task| {
            let shared = Arc::new(SharedSourceDevices::default());
            const TOUCH_SOURCE_ID: u32 = 203;

            let (mut relay, _relay_handle) = new_input_relay();
            relay.shared_source_devices = Some(shared.clone());

            let touch_lease = shared.acquire_for_relay(TOUCH_SOURCE_ID);
            let inspector = fuchsia_inspect::Inspector::default();
            let root_namespace_node = current_task
                .lookup_path_from_root(".".into())
                .expect("failed to get namespace node for root");

            let touch_input_file = Arc::new(InputFile::new_touch(
                InputDeviceInfo::new(
                    input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                    "touch_device".to_string(),
                ),
                1080,
                2400,
                inspector.root(),
            ));
            touch_lease.open_files().lock().on_file_opened(&touch_input_file);
            let touch_file_handle = FileObject::new(
                &current_task,
                Box::new(crate::input_file::ArcInputFile(touch_input_file)),
                root_namespace_node,
                OpenFlags::empty(),
            )
            .expect("FileObject::new failed");

            let mut touch_state =
                DeviceState::new_touch(TOUCH_SOURCE_ID, touch_lease.open_files().clone(), None);
            touch_state.shared_lease = Some(touch_lease);
            relay.devices.insert(TOUCH_SOURCE_ID, touch_state);

            // Establish active touch slot and converter state while relay owns input.
            relay.process_touch_event(
                vec![make_touch_event_with_phase_device_id_position(
                    EventPhase::Add,
                    1,
                    TOUCH_SOURCE_ID,
                    100.0,
                    200.0,
                )],
                0,
            );
            assert!(!read_uapi_events(&touch_file_handle, &current_task).is_empty());
            assert!(!relay.devices.get(&TOUCH_SOURCE_ID).unwrap().active_touch_slots.is_empty());

            // Simulate direct ownership racing to `true` before `process_touch_event` executes.
            shared.begin_direct_ownership_and_flush_releases(1);
            assert!(!read_uapi_events(&touch_file_handle, &current_task).is_empty());

            // Push a dead `Weak<InputFile>` after the resume flush to verify
            // `open_files.retain(...)` does not run when suppressed.
            relay
                .devices
                .get(&TOUCH_SOURCE_ID)
                .unwrap()
                .open_files
                .lock()
                .push(std::sync::Weak::new());

            relay.process_touch_event(
                vec![make_touch_event_with_phase_device_id_position(
                    EventPhase::Add,
                    2,
                    TOUCH_SOURCE_ID,
                    300.0,
                    400.0,
                )],
                0,
            );
            assert!(read_uapi_events(&touch_file_handle, &current_task).is_empty());
            assert_eq!(relay.devices.get(&TOUCH_SOURCE_ID).unwrap().open_files.lock().len(), 2);
            assert!(relay.devices.get(&TOUCH_SOURCE_ID).unwrap().active_touch_slots.is_empty());
            assert!(shared.relay_state(TOUCH_SOURCE_ID).unwrap().is_empty());

            // Verify the touch converter was reset: a fresh `Add` for `pointer_id: 1` after
            // direct ownership ends succeeds cleanly as a new contact in slot 0.
            shared.set_direct_ownership_active(false);
            relay.process_touch_event(
                vec![make_touch_event_with_phase_device_id_position(
                    EventPhase::Add,
                    1,
                    TOUCH_SOURCE_ID,
                    150.0,
                    250.0,
                )],
                1,
            );
            let post_reset_events = read_uapi_events(&touch_file_handle, &current_task);
            assert!(post_reset_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 1
            }));
            assert!(post_reset_events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16
                    && e.code == uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == 1
            }));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_racing_keyboard_event_suppressed_and_replies_not_handled_when_direct_active() {
        spawn_kernel_and_run(async move |current_task| {
            let shared = Arc::new(SharedSourceDevices::default());
            const KB_SOURCE_ID: u32 = 204;

            let (mut relay, _relay_handle) = new_input_relay();
            relay.shared_source_devices = Some(shared.clone());

            let kb_lease = shared.acquire_for_relay(KB_SOURCE_ID);
            let inspector = fuchsia_inspect::Inspector::default();
            let root_namespace_node = current_task
                .lookup_path_from_root(".".into())
                .expect("failed to get namespace node for root");

            let kb_input_file = Arc::new(InputFile::new_keyboard(
                InputDeviceInfo::new(
                    input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                    "keyboard_device".to_string(),
                ),
                inspector.root(),
            ));
            kb_lease.open_files().lock().on_file_opened(&kb_input_file);
            let kb_file_handle = FileObject::new(
                &current_task,
                Box::new(crate::input_file::ArcInputFile(kb_input_file)),
                root_namespace_node,
                OpenFlags::empty(),
            )
            .expect("FileObject::new failed");

            let mut kb_state =
                DeviceState::new_keyboard(KB_SOURCE_ID, kb_lease.open_files().clone(), None);
            kb_state.shared_lease = Some(kb_lease);
            relay.devices.insert(KB_SOURCE_ID, kb_state);

            let (kb_proxy, mut kb_stream) =
                fidl::endpoints::create_proxy_and_stream::<fuiinput::KeyboardListenerMarker>();

            // Establish active key state while relay owns input.
            let press_a_fut = kb_proxy.on_key_event(&fuiinput::KeyEvent {
                timestamp: Some(10_000_000),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::A),
                device_id: Some(KB_SOURCE_ID),
                ..Default::default()
            });
            let press_a_req = kb_stream.next().await.unwrap().unwrap();
            relay.process_keyboard(press_a_req, 0);
            assert_eq!(press_a_fut.await.unwrap(), fuiinput::KeyEventStatus::Handled);
            assert!(!read_uapi_events(&kb_file_handle, &current_task).is_empty());
            assert!(!relay.devices.get(&KB_SOURCE_ID).unwrap().active_keyboard_keys.is_empty());

            // Simulate direct ownership racing to `true` before `process_keyboard` executes.
            shared.begin_direct_ownership_and_flush_releases(1);
            assert!(!read_uapi_events(&kb_file_handle, &current_task).is_empty());

            relay
                .devices
                .get(&KB_SOURCE_ID)
                .unwrap()
                .open_files
                .lock()
                .push(std::sync::Weak::new());

            let press_b_fut = kb_proxy.on_key_event(&fuiinput::KeyEvent {
                timestamp: Some(20_000_000),
                type_: Some(fuiinput::KeyEventType::Pressed),
                key: Some(fidl_fuchsia_input::Key::B),
                device_id: Some(KB_SOURCE_ID),
                ..Default::default()
            });
            let press_b_req = kb_stream.next().await.unwrap().unwrap();
            relay.process_keyboard(press_b_req, 0);
            assert_eq!(press_b_fut.await.unwrap(), fuiinput::KeyEventStatus::NotHandled);
            assert!(read_uapi_events(&kb_file_handle, &current_task).is_empty());
            assert_eq!(relay.devices.get(&KB_SOURCE_ID).unwrap().open_files.lock().len(), 2);
            assert!(relay.devices.get(&KB_SOURCE_ID).unwrap().active_keyboard_keys.is_empty());
            assert!(shared.relay_state(KB_SOURCE_ID).unwrap().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_racing_mouse_event_suppressed_and_resets_converter_when_direct_active() {
        spawn_kernel_and_run(async move |current_task| {
            let shared = Arc::new(SharedSourceDevices::default());
            const MOUSE_SOURCE_ID: u32 = 205;

            let (mut relay, _relay_handle) = new_input_relay();
            relay.shared_source_devices = Some(shared.clone());

            let mouse_lease = shared.acquire_for_relay(MOUSE_SOURCE_ID);
            let inspector = fuchsia_inspect::Inspector::default();
            let root_namespace_node = current_task
                .lookup_path_from_root(".".into())
                .expect("failed to get namespace node for root");

            let mouse_input_file = Arc::new(InputFile::new_mouse(
                InputDeviceInfo::new(
                    input_id { bustype: 0, vendor: 0, product: 0, version: 0 },
                    "mouse_device".to_string(),
                ),
                inspector.root(),
            ));
            mouse_lease.open_files().lock().on_file_opened(&mouse_input_file);
            let mouse_file_handle = FileObject::new(
                &current_task,
                Box::new(crate::input_file::ArcInputFile(mouse_input_file)),
                root_namespace_node,
                OpenFlags::empty(),
            )
            .expect("FileObject::new failed");

            let mut mouse_state =
                DeviceState::new_mouse(MOUSE_SOURCE_ID, mouse_lease.open_files().clone(), None);
            mouse_state.shared_lease = Some(mouse_lease);
            relay.devices.insert(MOUSE_SOURCE_ID, mouse_state);

            // Establish active mouse button and converter state while relay owns input.
            relay.process_mouse_event(
                vec![fuipointer::MouseEvent {
                    timestamp: Some(10_000_000),
                    pointer_sample: Some(fuipointer::MousePointerSample {
                        device_id: Some(MOUSE_SOURCE_ID),
                        pressed_buttons: Some(vec![1]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                0,
            );
            assert!(!read_uapi_events(&mouse_file_handle, &current_task).is_empty());
            assert!(!relay.devices.get(&MOUSE_SOURCE_ID).unwrap().active_mouse_buttons.is_empty());

            // Simulate direct ownership racing to `true` before `process_mouse_event` executes.
            shared.begin_direct_ownership_and_flush_releases(1);
            assert!(!read_uapi_events(&mouse_file_handle, &current_task).is_empty());

            relay
                .devices
                .get(&MOUSE_SOURCE_ID)
                .unwrap()
                .open_files
                .lock()
                .push(std::sync::Weak::new());

            relay.process_mouse_event(
                vec![fuipointer::MouseEvent {
                    timestamp: Some(20_000_000),
                    pointer_sample: Some(fuipointer::MousePointerSample {
                        device_id: Some(MOUSE_SOURCE_ID),
                        pressed_buttons: Some(vec![1, 2]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                0,
            );
            assert!(read_uapi_events(&mouse_file_handle, &current_task).is_empty());
            assert_eq!(relay.devices.get(&MOUSE_SOURCE_ID).unwrap().open_files.lock().len(), 2);
            assert!(relay.devices.get(&MOUSE_SOURCE_ID).unwrap().active_mouse_buttons.is_empty());
            assert!(shared.relay_state(MOUSE_SOURCE_ID).unwrap().is_empty());

            // Verify the mouse converter was reset: sending `[1]` after direct ownership ends
            // emits `BTN_LEFT = 1` cleanly without a spurious `BTN_RIGHT = 0`.
            shared.set_direct_ownership_active(false);
            relay.process_mouse_event(
                vec![fuipointer::MouseEvent {
                    timestamp: Some(30_000_000),
                    pointer_sample: Some(fuipointer::MousePointerSample {
                        device_id: Some(MOUSE_SOURCE_ID),
                        pressed_buttons: Some(vec![1]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                1,
            );
            let post_reset_events = read_uapi_events(&mouse_file_handle, &current_task);
            assert!(post_reset_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_LEFT as u16 && e.value == 1
            }));
            assert!(
                !post_reset_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_RIGHT as u16
                })
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_register_and_add_device_skips_conflicting_minors() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let (mut relay, relay_handle) = new_input_relay();
            let first_minor = crate::RELAY_MINOR_RANGE.start;
            let input_class = kernel.device_registry.objects.input_class();

            // 1. Occupy `first_minor` as a char device (visible in `list_minor_devices`).
            let occupying_device = crate::InputDevice::new_keyboard(
                crate::InputDeviceInfo::new(KEYBOARD_INPUT_ID, "occupied_char".to_string()),
                "occupied_char",
                &kernel.inspect_node,
            );
            let _occupied_char =
                occupying_device.register(&kernel, first_minor).expect("occupy char minor");

            // 2. Occupy `input{first_minor + 1}` in sysfs without registering a char minor so
            // `list_minor_devices` does not report it and `register()` must retry past `EEXIST`.
            let _occupied_input_sysfs = kernel
                .device_registry
                .add_numberless_device(
                    format!("input{}", first_minor + 1).as_str().into(),
                    None,
                    input_class.clone(),
                    starnix_core::fs::sysfs::build_device_directory,
                )
                .expect("occupy input sysfs name");

            // 3. Occupy `event{first_minor + 2}` in sysfs without registering a char minor so
            // `input{first_minor + 2}` succeeds, `event{first_minor + 2}` fails with `EEXIST` and
            // rolls back `input{first_minor + 2}`, and registration retries on `first_minor + 3`.
            let _occupied_event_sysfs = kernel
                .device_registry
                .add_numberless_device(
                    format!("event{}", first_minor + 2).as_str().into(),
                    None,
                    input_class.clone(),
                    starnix_core::fs::sysfs::build_device_directory,
                )
                .expect("occupy event sysfs name");

            const DEVICE_ID: u32 = 10;
            register_and_add_device(
                &current_task,
                &mut relay,
                DEVICE_ID,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                    ..Default::default()
                },
                700,
                1200,
            )
            .expect("register_and_add_device should skip conflicting minors");

            assert_eq!(
                relay.devices.get(&DEVICE_ID).expect("device registered").minor,
                first_minor + 3
            );
            assert_eq!(relay_handle.num_devices(), 1);
            let _opened = open_input_event_device(&current_task, first_minor + 3);

            // Verify that the transient `input{first_minor + 2}` parent created before
            // `event{first_minor + 2}` collided was rolled back from the device registry.
            let sysfs_root = &kernel.device_registry.objects.root;
            assert!(
                sysfs_root
                    .lookup(
                        format!("devices/virtual/input/input{}", first_minor + 2).as_str().into()
                    )
                    .is_none()
            );
            assert!(
                sysfs_root
                    .lookup(format!("class/input/input{}", first_minor + 2).as_str().into())
                    .is_none()
            );

            // Occupy every remaining minor in RELAY_MINOR_RANGE with numberless `inputN` sysfs
            // devices (invisible to `list_minor_devices`) and verify retrying past all `EEXIST`
            // collisions exhausts the range with ENOSPC and does not leak `device_infos`.
            let _occupied_rest: Vec<_> = ((first_minor + 4)..crate::RELAY_MINOR_RANGE.end)
                .map(|minor| {
                    kernel
                        .device_registry
                        .add_numberless_device(
                            format!("input{minor}").as_str().into(),
                            None,
                            input_class.clone(),
                            starnix_core::fs::sysfs::build_device_directory,
                        )
                        .expect("occupy remaining input sysfs name")
                })
                .collect();

            const OVERFLOW_ID: u32 = 11;
            let err = register_and_add_device(
                &current_task,
                &mut relay,
                OVERFLOW_ID,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                    ..Default::default()
                },
                700,
                1200,
            );
            assert_eq!(err, Err(errno!(ENOSPC)));
            assert_eq!(relay.devices.len(), 1);
            assert!(relay_handle.device_infos.lock().get(&OVERFLOW_ID).is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_register_and_add_device_exhausts_and_recycles_relay_minors() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let direct_input = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = direct_input.shared_source_devices();

            let (mut relay, relay_handle) = new_input_relay();
            relay = relay.with_direct_input_manager(direct_input);
            relay.lid_gate_config = Arc::new(LidTouchGateConfig {
                disable_when_closed: vec!["gated_touch".to_string()],
                disable_when_open: Vec::new(),
            });

            let relay_capacity = crate::RELAY_MINOR_RANGE.len() as u32;
            for id in 1..=relay_capacity {
                register_and_add_device(
                    &current_task,
                    &mut relay,
                    id,
                    fidl_fuchsia_ui_input::DeviceDescriptor {
                        keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                        ..Default::default()
                    },
                    700,
                    1200,
                )
                .expect("register relay device within capacity");
            }

            assert_eq!(relay.devices.len(), relay_capacity as usize);
            assert_eq!(relay_handle.num_devices(), u64::from(relay_capacity));
            assert_eq!(
                list_all_input_char_minors(&kernel),
                crate::RELAY_MINOR_RANGE.collect::<Vec<_>>()
            );

            // Attempting to register a 65th device must fail cleanly with ENOSPC without panicking
            // or leaking device_infos, shared_source_devices, or lid_gates.
            let overflow_id = relay_capacity + 1;
            let gated_touch_descriptor = || fidl_fuchsia_ui_input::DeviceDescriptor {
                touch: Some(fidl_fuchsia_ui_input::TouchDescriptor::default()),
                device_information: Some(fidl_fuchsia_ui_input::DeviceInformation {
                    product_name: Some("gated_touch".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let err = register_and_add_device(
                &current_task,
                &mut relay,
                overflow_id,
                gated_touch_descriptor(),
                700,
                1200,
            );
            assert_eq!(err, Err(errno!(ENOSPC)));
            assert_eq!(relay.devices.len(), relay_capacity as usize);
            assert_eq!(relay_handle.num_devices(), u64::from(relay_capacity));
            assert!(relay_handle.device_infos.lock().get(&overflow_id).is_none());
            assert!(!shared.contains(overflow_id));
            assert!(relay.lid_gates.get(&overflow_id).is_none());
            let _existing_file =
                open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);

            // Replacing an already-registered device succeeds even at full capacity because its
            // previous minor is freed before allocating for the replacement.
            const REPLACE_ID: u32 = 10;
            let expected_minor = relay.devices.get(&REPLACE_ID).expect("existing device").minor;
            register_and_add_device(
                &current_task,
                &mut relay,
                REPLACE_ID,
                fidl_fuchsia_ui_input::DeviceDescriptor {
                    mouse: Some(fidl_fuchsia_ui_input::MouseDescriptor::default()),
                    ..Default::default()
                },
                700,
                1200,
            )
            .expect("replacing existing device should succeed at full capacity");
            assert_eq!(relay.devices.len(), relay_capacity as usize);
            assert_eq!(
                relay.devices.get(&REPLACE_ID).expect("replaced device").minor,
                expected_minor
            );

            // Removing one device recycles its minor so a new registration succeeds.
            relay.device_infos.lock().remove(&REPLACE_ID);
            relay.remove_device(&current_task, REPLACE_ID);
            assert_eq!(relay.devices.len(), (relay_capacity - 1) as usize);
            assert_eq!(relay_handle.num_devices(), u64::from(relay_capacity - 1));

            register_and_add_device(
                &current_task,
                &mut relay,
                overflow_id,
                gated_touch_descriptor(),
                700,
                1200,
            )
            .expect("registering after removal should recycle freed minor");
            assert_eq!(relay.devices.len(), relay_capacity as usize);
            assert_eq!(relay_handle.num_devices(), u64::from(relay_capacity));
            assert_eq!(
                relay.devices.get(&overflow_id).expect("newly registered device").minor,
                expected_minor
            );
            assert!(relay_handle.device_infos.lock().get(&overflow_id).is_some());
            assert!(shared.contains(overflow_id));
            assert!(shared.relay_active(overflow_id));
            assert!(relay.lid_gates.get(&overflow_id).is_some());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_device_listener_handles_more_than_64_devices_without_panicking() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let relay_env = start_test_relay_with_device_listener(&kernel, None, 700, 1200).await;

            let relay_capacity = crate::RELAY_MINOR_RANGE.len() as u32;
            for id in 1..=relay_capacity {
                relay_env
                    .device_listener_proxy
                    .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                        device_id: Some(id),
                        action: Some(fidl_fuchsia_ui_input::Action::Added),
                        descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                            keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .expect("send OnDeviceChanged(Added)");
            }

            while relay_env.relay_handle.num_devices() != u64::from(relay_capacity) {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
            assert_eq!(
                list_all_input_char_minors(&kernel),
                crate::RELAY_MINOR_RANGE.collect::<Vec<_>>()
            );

            // Overflow RELAY_MINOR_RANGE via DeviceListener, then remove device 1. Because
            // OnDeviceChanged events are processed in FIFO order, observing `num_devices() == 63`
            // proves the overflow additions were handled without panicking the relay task.
            let overflow_id_1 = relay_capacity + 1;
            let overflow_id_2 = relay_capacity + 2;
            for overflow_id in [overflow_id_1, overflow_id_2] {
                relay_env
                    .device_listener_proxy
                    .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                        device_id: Some(overflow_id),
                        action: Some(fidl_fuchsia_ui_input::Action::Added),
                        descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                            keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                    .expect("send overflow OnDeviceChanged(Added)");
            }

            const REMOVED_ID: u32 = 1;
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(REMOVED_ID),
                    action: Some(fidl_fuchsia_ui_input::Action::Removed),
                    ..Default::default()
                })
                .expect("send OnDeviceChanged(Removed)");

            while relay_env.relay_handle.num_devices() != u64::from(relay_capacity - 1) {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            assert!(relay_env.relay_handle.device_infos.lock().get(&overflow_id_1).is_none());
            assert!(relay_env.relay_handle.device_infos.lock().get(&overflow_id_2).is_none());
            assert!(relay_env.relay_handle.device_infos.lock().get(&REMOVED_ID).is_none());
            assert_eq!(
                list_all_input_char_minors(&kernel),
                ((crate::RELAY_MINOR_RANGE.start + 1)..crate::RELAY_MINOR_RANGE.end)
                    .collect::<Vec<_>>()
            );

            // A subsequent addition recycles the freed minor and exposes a working event device.
            let recycled_id = relay_capacity + 3;
            relay_env
                .device_listener_proxy
                .on_device_changed(&fidl_fuchsia_ui_input::DeviceEvent {
                    device_id: Some(recycled_id),
                    action: Some(fidl_fuchsia_ui_input::Action::Added),
                    descriptor: Some(fidl_fuchsia_ui_input::DeviceDescriptor {
                        keyboard: Some(fidl_fuchsia_ui_input::KeyboardDescriptor::default()),
                        device_information: Some(fidl_fuchsia_ui_input::DeviceInformation {
                            vendor_id: Some(0x1234),
                            product_id: Some(0x5678),
                            version: Some(2),
                            bus_type: Some(fidl_fuchsia_input::BusType::Virtual),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .expect("send post-removal OnDeviceChanged(Added)");

            while relay_env.relay_handle.num_devices() != u64::from(relay_capacity) {
                fuchsia_async::Timer::new(fuchsia_async::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }

            assert_eq!(
                list_all_input_char_minors(&kernel),
                crate::RELAY_MINOR_RANGE.collect::<Vec<_>>()
            );
            let kbd_file = open_input_event_device(&current_task, crate::RELAY_MINOR_RANGE.start);
            let user_addr = starnix_core::testing::map_memory(
                &current_task,
                starnix_uapi::user_address::UserAddress::default(),
                4096,
            );
            assert_eq!(
                kbd_file.ioctl(&current_task, uapi::EVIOCGID, user_addr.into()),
                Ok(starnix_syscalls::SUCCESS)
            );
            let got_input_id: uapi::input_id = current_task
                .read_object(starnix_uapi::user_address::UserRef::new(user_addr))
                .expect("read input_id");
            assert_eq!(
                got_input_id,
                uapi::input_id {
                    bustype: uapi::BUS_VIRTUAL as u16,
                    vendor: 0x1234,
                    product: 0x5678,
                    version: 2,
                }
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_commit_new_device_info_merges_concurrent_uinput_update() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let (_relay, relay_handle) = new_input_relay();
            let sysfs_root = &kernel.device_registry.objects.root;
            let read_attr = |path: &str| -> String {
                let node =
                    sysfs_root.lookup(path.into()).unwrap_or_else(|| panic!("missing {path}"));
                let file_ops =
                    node.create_file_ops(&current_task, OpenFlags::RDONLY).expect("open attr");
                let file = starnix_core::testing::anon_test_file(
                    &current_task,
                    file_ops,
                    OpenFlags::RDONLY,
                );
                let mut buf = VecOutputBuffer::new(64);
                let bytes_read = file.read(&current_task, &mut buf).expect("read attr");
                String::from_utf8(Vec::from(&buf.data()[..bytes_read])).expect("utf8 attr")
            };
            let user_addr = starnix_core::testing::map_memory(
                &current_task,
                starnix_uapi::user_address::UserAddress::default(),
                4096,
            );
            let read_eviocgid = |minor: u32| -> uapi::input_id {
                let file = open_input_event_device(&current_task, minor);
                assert_eq!(
                    file.ioctl(&current_task, uapi::EVIOCGID, user_addr.into()),
                    Ok(starnix_syscalls::SUCCESS)
                );
                current_task
                    .read_object(starnix_uapi::user_address::UserRef::new(user_addr))
                    .expect("read input_id")
            };

            let first_minor = crate::RELAY_MINOR_RANGE.start;
            let verify_concurrent_merge =
                |device_id: u32,
                 minor: u32,
                 uinput_id: uapi::input_id,
                 name: &str,
                 concurrent_phys: Option<&str>,
                 expected_phys: &str| {
                    let info = crate::InputDeviceInfo::new_with_phys(
                        KEYBOARD_INPUT_ID,
                        format!("initial_name_{device_id}"),
                        Some(format!("initial/phys_{device_id}")),
                    );
                    let registered_dev = crate::InputDevice::new_keyboard(
                        info.clone(),
                        &format!("kbd_{device_id}"),
                        &kernel.inspect_node,
                    )
                    .register(&kernel, minor)
                    .expect("register keyboard");

                    relay_handle.update_uinput_device(
                        device_id,
                        uinput_id,
                        name.to_string(),
                        concurrent_phys.map(str::to_string),
                    );
                    let pre_commit_handle = relay_handle
                        .device_infos
                        .lock()
                        .get(&device_id)
                        .expect("concurrent entry")
                        .clone();
                    assert!(!Arc::ptr_eq(&pre_commit_handle, &info));

                    commit_new_device_info(&relay_handle.device_infos, device_id, info.clone());

                    let post_commit_handle = relay_handle
                        .device_infos
                        .lock()
                        .get(&device_id)
                        .expect("committed entry")
                        .clone();
                    assert!(Arc::ptr_eq(&post_commit_handle, &info));
                    assert_eq!(read_eviocgid(minor), uinput_id);
                    assert_eq!(
                        read_attr(&format!("devices/virtual/input/input{minor}/name")),
                        format!("{name}\n")
                    );
                    assert_eq!(
                        read_attr(&format!("devices/virtual/input/input{minor}/phys")),
                        format!("{expected_phys}\n")
                    );
                    assert_eq!(info.lock().effective_phys(), expected_phys);
                    registered_dev
                };

            let cases = [
                // Case 1: Concurrent `update_uinput_device` with `phys = None` preserves initial
                // `phys`.
                (
                    301,
                    first_minor,
                    uapi::input_id {
                        bustype: uapi::BUS_USB as u16,
                        vendor: 0x18d1,
                        product: 0x0101,
                        version: 3,
                    },
                    "uinput_name_1",
                    None,
                    "initial/phys_301",
                ),
                // Case 2: Concurrent `update_uinput_device` with empty `phys` preserves initial
                // `phys`.
                (
                    302,
                    first_minor + 1,
                    uapi::input_id {
                        bustype: uapi::BUS_VIRTUAL as u16,
                        vendor: 0x18d1,
                        product: 0x0201,
                        version: 5,
                    },
                    "uinput_name_2",
                    Some(""),
                    "initial/phys_302",
                ),
                // Case 3: Concurrent `update_uinput_device` with non-empty `phys` updates `phys`.
                (
                    303,
                    first_minor + 2,
                    uapi::input_id {
                        bustype: uapi::BUS_USB as u16,
                        vendor: 0x18d1,
                        product: 0x0301,
                        version: 6,
                    },
                    "uinput_name_3",
                    Some("uinput/custom_phys_3"),
                    "uinput/custom_phys_3",
                ),
            ];
            let _registered_devs: Vec<_> = cases
                .into_iter()
                .map(|(device_id, minor, uinput_id, name, concurrent_phys, expected_phys)| {
                    verify_concurrent_merge(
                        device_id,
                        minor,
                        uinput_id,
                        name,
                        concurrent_phys,
                        expected_phys,
                    )
                })
                .collect();

            // Verify subsequent `update_uinput_device` calls mutate the registered device's handle.
            let followup_id = uapi::input_id {
                bustype: uapi::BUS_VIRTUAL as u16,
                vendor: 0x18d1,
                product: 0x0102,
                version: 4,
            };
            relay_handle.update_uinput_device(
                301,
                followup_id,
                "uinput_name_1_followup".to_string(),
                Some("followup/phys_1".to_string()),
            );
            assert_eq!(read_eviocgid(first_minor), followup_id);
            assert_eq!(
                read_attr(&format!("devices/virtual/input/input{first_minor}/name")),
                "uinput_name_1_followup\n"
            );
            assert_eq!(
                read_attr(&format!("devices/virtual/input/input{first_minor}/phys")),
                "followup/phys_1\n"
            );
        })
        .await;
    }
}
