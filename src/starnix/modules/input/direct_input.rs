// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::input_device::{DeviceInfo, InputDevice, InputDeviceInfo, InputDeviceInfoHandle};
use crate::input_event_relay::{INPUT_RELAY_ROLE_NAME, OpenedFiles};
use crate::lid_touch_gate::{LidTouchGate, LidTouchGateConfig, SharedLidState};
use fidl::endpoints::{ClientEnd, Proxy};
use fidl_fuchsia_input_report as fir;
use fidl_fuchsia_ui_input_internal as fuii;
use fidl_fuchsia_ui_views as fuiviews;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use futures::future::{AbortHandle, BoxFuture, abortable};
use futures::{FutureExt as _, StreamExt as _};
use starnix_core::device::kobject::Device;
use starnix_core::task::Kernel;
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_logging::{log_debug, log_warn};
use starnix_modules_input_report_event_conversion::{
    InputReportConverter, descriptor_has_switches,
};
use starnix_sync::{
    DirectInputConverterLock, DirectInputReservedMinorsLock, DirectInputSharedSourceDevicesLock,
    DirectInputStateLock, LockDepMutex, LockGuarded,
};
use starnix_types::time::timeval_from_time;
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, uapi};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

/// Maximum unacknowledged reports passed to `InputReportsReaderV2`.
pub const MAX_UNACKNOWLEDGED_REPORTS_LIMIT: u16 = 120;

/// Signal bit corresponding to `InputOwnershipSignal.DISPLAY_UNOWNED` (ZX_USER_SIGNAL_0).
pub(crate) const DISPLAY_UNOWNED_SIGNAL: zx::Signals = zx::Signals::USER_0;

/// Signal bit corresponding to `InputOwnershipSignal.DISPLAY_PLATFORM_OWNED` (ZX_USER_SIGNAL_1).
pub(crate) const DISPLAY_PLATFORM_OWNED_SIGNAL: zx::Signals = zx::Signals::USER_1;

/// Signal bit corresponding to `InputOwnershipSignal.INPUT_CLIENT_OWNED` (ZX_USER_SIGNAL_3).
pub(crate) const INPUT_CLIENT_OWNED_SIGNAL: zx::Signals = zx::Signals::USER_3;

/// Signal bit corresponding to `InputOwnershipSignal.INPUT_PLATFORM_OWNED` (ZX_USER_SIGNAL_4).
pub(crate) const INPUT_PLATFORM_OWNED_SIGNAL: zx::Signals = zx::Signals::USER_4;

/// Combined signals required for Starnix direct input ownership.
pub(crate) const STARNIX_DIRECT_OWNERSHIP_SIGNALS: zx::Signals = zx::Signals::from_bits_truncate(
    DISPLAY_PLATFORM_OWNED_SIGNAL.bits() | INPUT_CLIENT_OWNED_SIGNAL.bits(),
);

/// Signals that disqualify Starnix direct input ownership if asserted.
pub(crate) const DISQUALIFYING_SIGNALS: zx::Signals = zx::Signals::from_bits_truncate(
    DISPLAY_UNOWNED_SIGNAL.bits() | INPUT_PLATFORM_OWNED_SIGNAL.bits(),
);

/// Combined mask of all signals governing display and input ownership.
pub(crate) const ALL_OWNERSHIP_SIGNALS: zx::Signals = zx::Signals::from_bits_truncate(
    DISPLAY_UNOWNED_SIGNAL.bits()
        | DISPLAY_PLATFORM_OWNED_SIGNAL.bits()
        | INPUT_CLIENT_OWNED_SIGNAL.bits()
        | INPUT_PLATFORM_OWNED_SIGNAL.bits(),
);

/// Evaluates whether the given signal set grants Starnix direct input ownership.
///
/// Under the 4-bit orthogonal ownership model:
/// - Starnix direct input is active iff both `DISPLAY_PLATFORM_OWNED` (Bit 1) and
///   `INPUT_CLIENT_OWNED` (Bit 3) are asserted, AND neither `DISPLAY_UNOWNED` (Bit 0)
///   nor `INPUT_PLATFORM_OWNED` (Bit 4) is asserted.
pub(crate) fn evaluate_ownership(signals: zx::Signals) -> bool {
    let has_required = (signals.bits() & STARNIX_DIRECT_OWNERSHIP_SIGNALS.bits())
        == STARNIX_DIRECT_OWNERSHIP_SIGNALS.bits();
    let has_disqualifying = (signals.bits() & DISQUALIFYING_SIGNALS.bits()) != 0;
    has_required && !has_disqualifying
}

/// Helper for extracting currently asserted signals on a `zx::Event` without blocking.
pub(crate) fn current_signals(event: &zx::Event) -> zx::Signals {
    match event.wait_one(zx::Signals::NONE, zx::MonotonicInstant::INFINITE_PAST) {
        zx::WaitResult::Ok(s) | zx::WaitResult::TimedOut(s) | zx::WaitResult::Canceled(s) => s,
        zx::WaitResult::Err(_) => zx::Signals::NONE,
    }
}

/// Trait abstracting button shortcut processing and action execution for dependency injection.
pub trait ButtonShortcutProcessor: Send + Sync {
    fn process_button_state(&self, volume_up: bool, volume_down: bool, power: bool) -> bool;
    fn trigger_action(self: Arc<Self>) -> BoxFuture<'static, bool>;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RelayActiveState {
    pub(crate) touch_slots: HashSet<i32>,
    pub(crate) mouse_buttons: HashSet<u16>,
    pub(crate) keyboard_keys: HashSet<u16>,
    pub(crate) media_buttons: HashSet<u16>,
    pub(crate) touch_buttons: HashSet<u16>,
}

impl RelayActiveState {
    pub(crate) fn is_empty(&self) -> bool {
        self.touch_slots.is_empty()
            && self.mouse_buttons.is_empty()
            && self.keyboard_keys.is_empty()
            && self.media_buttons.is_empty()
            && self.touch_buttons.is_empty()
    }

    pub(crate) fn into_release_events(self) -> Vec<uapi::input_event> {
        let time = timeval_from_time(zx::MonotonicInstant::get());
        let sync_event = uapi::input_event {
            time,
            type_: uapi::EV_SYN as u16,
            code: uapi::SYN_REPORT as u16,
            value: 0,
        };
        let mut events = Vec::new();
        if !self.touch_slots.is_empty() {
            for slot in self.touch_slots {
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
            events.push(sync_event);
        }
        for codes in
            [self.mouse_buttons, self.keyboard_keys, self.media_buttons, self.touch_buttons]
        {
            if !codes.is_empty() {
                for code in codes {
                    events.push(uapi::input_event {
                        time,
                        type_: uapi::EV_KEY as u16,
                        code,
                        value: 0,
                    });
                }
                events.push(sync_event);
            }
        }
        events
    }
}

#[derive(Default)]
struct SharedSourceEntry {
    open_files: OpenedFiles,
    relay_active: bool,
    direct_count: usize,
    relay_state: RelayActiveState,
    flushed_generation: u64,
}

impl std::fmt::Debug for SharedSourceEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSourceEntry")
            .field("relay_active", &self.relay_active)
            .field("direct_count", &self.direct_count)
            .field("flushed_generation", &self.flushed_generation)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct SharedSourceDevicesInner {
    entries: HashMap<u32, SharedSourceEntry>,
    display_size: Option<(i32, i32)>,
    direct_ownership_active: bool,
    last_resume_generation: u64,
}

/// Non-`Clone` RAII lease keeping an `InputEventsRelay` reference alive in [`SharedSourceDevices`].
pub(crate) struct SharedRelayLease {
    shared: Arc<SharedSourceDevices>,
    source_device_id: u32,
    open_files: OpenedFiles,
}

impl SharedRelayLease {
    pub(crate) fn open_files(&self) -> &OpenedFiles {
        &self.open_files
    }

    /// Updates `RelayActiveState` and runs `dispatch()` atomically under
    /// `DirectInputSharedSourceDevicesLock` while direct input ownership is inactive and no
    /// `DirectInputManager::resume()` has occurred since `expected_generation` was sampled.
    ///
    /// Returns `false` without mutating shared `relay_state` or calling `dispatch()` if
    /// `direct_ownership_active` raced to `true` or `last_resume_generation != expected_generation`.
    pub(crate) fn sync_and_dispatch_if_relay_active(
        &self,
        expected_generation: u64,
        update_state: impl FnOnce(&mut RelayActiveState),
        dispatch: impl FnOnce(),
    ) -> bool {
        let mut inner = self.shared.inner.lock();
        if inner.direct_ownership_active || inner.last_resume_generation != expected_generation {
            return false;
        }
        if let Some(entry) = inner.entries.get_mut(&self.source_device_id) {
            entry.flushed_generation = 0;
            update_state(&mut entry.relay_state);
        }
        dispatch();
        true
    }

    /// Synchronously flushes any un-flushed relay active state into shared `OpenedFiles` while
    /// holding `DirectInputSharedSourceDevicesLock`, unless `DirectInputManager::resume()` has
    /// already flushed handoff releases for `resume_generation`.
    pub(crate) fn flush_pending_releases_for_generation(&self, resume_generation: u64) {
        let mut inner = self.shared.inner.lock();
        let Some(entry) = inner.entries.get_mut(&self.source_device_id) else {
            return;
        };
        if resume_generation > 0 && entry.flushed_generation >= resume_generation {
            entry.relay_state = RelayActiveState::default();
            return;
        }
        entry.flushed_generation = resume_generation;
        let state = std::mem::take(&mut entry.relay_state);
        if !state.is_empty() {
            let releases = state.into_release_events();
            if !releases.is_empty() {
                let _ = entry.open_files.lock().dispatch_events(&releases);
            }
        }
    }
}

impl Drop for SharedRelayLease {
    fn drop(&mut self) {
        self.shared.release_from_relay(self.source_device_id);
    }
}

/// Non-`Clone` RAII lease keeping a `DirectInputManager` reference alive in [`SharedSourceDevices`].
pub(crate) struct SharedDirectLease {
    shared: Arc<SharedSourceDevices>,
    source_device_id: u32,
    open_files: OpenedFiles,
}

impl SharedDirectLease {
    pub(crate) fn open_files(&self) -> &OpenedFiles {
        &self.open_files
    }

    pub(crate) fn source_device_id(&self) -> u32 {
        self.source_device_id
    }
}

impl Drop for SharedDirectLease {
    fn drop(&mut self) {
        self.shared.release_from_direct(self.source_device_id);
    }
}

/// Coordinates shared [`OpenedFiles`], display dimensions, and ownership handoff release state
/// between `InputEventsRelay` and `DirectInputManager` for synthetic input devices correlated
/// by `scene_manager` `source_device_id`.
#[derive(Default)]
pub(crate) struct SharedSourceDevices {
    inner: LockDepMutex<SharedSourceDevicesInner, DirectInputSharedSourceDevicesLock>,
    device_listener_active: AtomicBool,
    display_size_seq: LockGuarded<AtomicU64, SharedSourceDevicesInner>,
}

impl std::fmt::Debug for SharedSourceDevices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSourceDevices")
            .field("device_listener_active", &self.is_device_listener_active())
            .finish_non_exhaustive()
    }
}

impl SharedSourceDevices {
    pub(crate) fn new_with_ownership(direct_ownership_active: bool) -> Self {
        Self {
            inner: LockDepMutex::new(SharedSourceDevicesInner {
                direct_ownership_active,
                last_resume_generation: if direct_ownership_active { 1 } else { 0 },
                ..Default::default()
            }),
            device_listener_active: AtomicBool::new(false),
            display_size_seq: LockGuarded::new(AtomicU64::new(0)),
        }
    }

    /// Acquires (or creates) the shared [`OpenedFiles`] for a `scene_manager` device added to
    /// `InputEventsRelay`, returning an RAII lease.
    pub(crate) fn acquire_for_relay(self: &Arc<Self>, source_device_id: u32) -> SharedRelayLease {
        let open_files = {
            let mut inner = self.inner.lock();
            let entry = inner.entries.entry(source_device_id).or_default();
            entry.relay_active = true;
            entry.open_files.clone()
        };
        SharedRelayLease { shared: self.clone(), source_device_id, open_files }
    }

    /// Releases the `InputEventsRelay` reference to `source_device_id`, removing the entry when
    /// neither side holds a reference.
    fn release_from_relay(&self, source_device_id: u32) {
        let mut inner = self.inner.lock();
        if let std::collections::hash_map::Entry::Occupied(mut occupied) =
            inner.entries.entry(source_device_id)
        {
            let entry = occupied.get_mut();
            entry.relay_active = false;
            entry.relay_state = RelayActiveState::default();
            entry.flushed_generation = 0;
            if entry.direct_count == 0 {
                occupied.remove();
            } else {
                // Reset shared `OpenedFilesState` so stale `InputFile` references from the
                // removed relay node are cleared and any pre-open direct events buffer until
                // the relay node is re-added and opened.
                entry.open_files.lock().reset_for_relay_removal();
            }
        }
    }

    /// Acquires (or creates) the shared [`OpenedFiles`] for a synthetic device registered in
    /// `DirectInputManager` with `source_device_id`, returning an RAII lease.
    pub(crate) fn acquire_for_direct(self: &Arc<Self>, source_device_id: u32) -> SharedDirectLease {
        let open_files = {
            let mut inner = self.inner.lock();
            let entry = inner.entries.entry(source_device_id).or_default();
            entry.direct_count += 1;
            entry.open_files.clone()
        };
        SharedDirectLease { shared: self.clone(), source_device_id, open_files }
    }

    /// Releases a `DirectInputManager` reference to `source_device_id`, removing the entry when
    /// neither side holds a reference.
    fn release_from_direct(&self, source_device_id: u32) {
        let mut inner = self.inner.lock();
        if let std::collections::hash_map::Entry::Occupied(mut occupied) =
            inner.entries.entry(source_device_id)
        {
            let entry = occupied.get_mut();
            entry.direct_count = entry.direct_count.saturating_sub(1);
            if !entry.relay_active && entry.direct_count == 0 {
                occupied.remove();
            }
        }
    }

    /// Marks direct input ownership active under `DirectInputSharedSourceDevicesLock` and
    /// synchronously dispatches release events for any active relay state on correlated entries
    /// while still holding the lock, preventing a racing relay kthread from emitting UI presses
    /// after direct ownership begins.
    pub(crate) fn begin_direct_ownership_and_flush_releases(&self, generation: u64) {
        let mut inner = self.inner.lock();
        inner.direct_ownership_active = true;
        inner.last_resume_generation = inner.last_resume_generation.max(generation);
        for entry in inner.entries.values_mut() {
            if !entry.relay_active {
                continue;
            }
            entry.flushed_generation = entry.flushed_generation.max(generation);
            let state = std::mem::take(&mut entry.relay_state);
            if !state.is_empty() {
                let releases = state.into_release_events();
                if !releases.is_empty() {
                    let _ = entry.open_files.lock().dispatch_events(&releases);
                }
            }
        }
    }

    pub(crate) fn set_direct_ownership_active(&self, active: bool) {
        let mut inner = self.inner.lock();
        inner.direct_ownership_active = active;
        if !active {
            for entry in inner.entries.values_mut() {
                entry.flushed_generation = 0;
            }
        }
    }

    pub(crate) fn set_display_size(&self, display_size: Option<(i32, i32)>) {
        let mut inner = self.inner.lock();
        inner.display_size = display_size;
        self.display_size_seq.write(&inner).fetch_add(1, Ordering::Release);
    }

    pub(crate) fn display_size(&self) -> Option<(i32, i32)> {
        self.inner.lock().display_size
    }

    pub(crate) fn display_size_seq(&self) -> u64 {
        self.display_size_seq.load(Ordering::Acquire)
    }

    pub(crate) fn display_size_and_seq(&self) -> (Option<(i32, i32)>, u64) {
        let inner = self.inner.lock();
        (inner.display_size, self.display_size_seq.load(Ordering::Acquire))
    }

    pub(crate) fn set_device_listener_active(&self, active: bool) {
        self.device_listener_active.store(active, Ordering::Release);
    }

    pub(crate) fn is_device_listener_active(&self) -> bool {
        self.device_listener_active.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, source_device_id: u32) -> bool {
        self.inner.lock().entries.contains_key(&source_device_id)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    #[cfg(test)]
    pub(crate) fn direct_count(&self, source_device_id: u32) -> usize {
        self.inner.lock().entries.get(&source_device_id).map_or(0, |e| e.direct_count)
    }

    #[cfg(test)]
    pub(crate) fn relay_active(&self, source_device_id: u32) -> bool {
        self.inner.lock().entries.get(&source_device_id).is_some_and(|e| e.relay_active)
    }

    #[cfg(test)]
    pub(crate) fn relay_state(&self, source_device_id: u32) -> Option<RelayActiveState> {
        self.inner.lock().entries.get(&source_device_id).map(|e| e.relay_state.clone())
    }
}

/// Optional metadata and correlation options when registering a direct input device.
///
/// When `source_device_id` is `Some`, `InputEventsRelay` owns the single `/dev/input/eventX`
/// character device and its `InputDeviceInfo` (`instance_name`, `physical_location`, and
/// `bus_type` are ignored on the direct registration, and correlation requires an active relay
/// `DeviceListener`; secondary device functions, optional multitouch axes, >11 touch slots, and
/// unadvertised keys/buttons are suppressed).
///
/// In standalone mode (`source_device_id` is `None`), `bus_type == Some(0)` and empty
/// `physical_location` strings are ignored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DirectInputDeviceOptions {
    pub instance_name: Option<String>,
    pub source_device_id: Option<u32>,
    pub physical_location: Option<String>,
    pub bus_type: Option<u16>,
}

pub(crate) enum DirectInputDeviceBacking {
    Correlated(SharedDirectLease),
    Standalone {
        minor: u32,
        #[cfg(test)]
        input_device: InputDevice,
        starnix_device: Device,
    },
}

/// Represents an active or registered direct input device managed by [`DirectInputManager`].
///
/// In [`DirectInputDeviceBacking::Correlated`] mode (`source_device_id` correlation is active),
/// `InputEventsRelay` owns `/dev/input/eventX` and its `InputDeviceInfo`, so no standalone minor
/// or character device is registered.
pub(crate) struct DirectInputDevice {
    pub(crate) device_id: u32,
    pub(crate) backing: DirectInputDeviceBacking,
    pub(crate) instance_name: String,
    pub(crate) open_files: OpenedFiles,
    pub(crate) device_info: Option<InputDeviceInfoHandle>,
    pub(crate) device_proxy: fir::InputDeviceProxy,
    pub(crate) converter: Arc<LockDepMutex<InputReportConverter, DirectInputConverterLock>>,
    /// Whether the device reports switches (e.g. the lid). The reader of such a device keeps
    /// running while direct input is paused, to keep reporting the state of its switches.
    pub(crate) has_switches: bool,
    /// Lid-based touch gating for this device.
    pub(crate) lid_gate: LidTouchGate,
}

impl DirectInputDevice {
    pub(crate) fn source_device_id(&self) -> Option<u32> {
        match &self.backing {
            DirectInputDeviceBacking::Correlated(lease) => Some(lease.source_device_id()),
            DirectInputDeviceBacking::Standalone { .. } => None,
        }
    }

    pub(crate) fn minor(&self) -> Option<u32> {
        match &self.backing {
            DirectInputDeviceBacking::Correlated(_) => None,
            DirectInputDeviceBacking::Standalone { minor, .. } => Some(*minor),
        }
    }
}

/// Non-owning test snapshot of [`DirectInputDevice`] that omits [`SharedDirectLease`] so tests
/// cannot accidentally clone or retain an RAII lease.
#[cfg(test)]
pub(crate) struct DirectInputDeviceSnapshot {
    pub(crate) source_device_id: Option<u32>,
    pub(crate) minor: Option<u32>,
    pub(crate) open_files: OpenedFiles,
    pub(crate) input_device: Option<InputDevice>,
    pub(crate) starnix_device: Option<Device>,
    pub(crate) converter: Arc<LockDepMutex<InputReportConverter, DirectInputConverterLock>>,
    pub(crate) has_switches: bool,
}

#[cfg(test)]
impl From<&DirectInputDevice> for DirectInputDeviceSnapshot {
    fn from(device: &DirectInputDevice) -> Self {
        let (minor, input_device, starnix_device) = match &device.backing {
            DirectInputDeviceBacking::Correlated(_) => (None, None, None),
            DirectInputDeviceBacking::Standalone { minor, input_device, starnix_device } => {
                (Some(*minor), Some(input_device.clone()), Some(starnix_device.clone()))
            }
        };
        Self {
            source_device_id: device.source_device_id(),
            minor,
            open_files: device.open_files.clone(),
            input_device,
            starnix_device,
            converter: device.converter.clone(),
            has_switches: device.has_switches,
        }
    }
}

impl std::fmt::Debug for DirectInputDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let starnix_device = match &self.backing {
            DirectInputDeviceBacking::Correlated(_) => None,
            DirectInputDeviceBacking::Standalone { starnix_device, .. } => Some(starnix_device),
        };
        f.debug_struct("DirectInputDevice")
            .field("device_id", &self.device_id)
            .field("source_device_id", &self.source_device_id())
            .field("instance_name", &self.instance_name)
            .field("minor", &self.minor())
            .field("starnix_device", &starnix_device)
            .finish()
    }
}

struct ReservedMinorGuard<'a> {
    reserved_minors: &'a LockDepMutex<HashSet<u32>, DirectInputReservedMinorsLock>,
    minor: u32,
}

impl Drop for ReservedMinorGuard<'_> {
    fn drop(&mut self) {
        self.reserved_minors.lock().remove(&self.minor);
    }
}

#[derive(Default)]
struct DirectInputState {
    is_paused: bool,
    devices: HashMap<u32, DirectInputDevice>,
    abort_handles: HashMap<u32, AbortHandle>,
    watcher_abort_handles: HashMap<u32, AbortHandle>,
}

#[derive(Clone)]
enum TaskSpawner {
    Scope(fasync::ScopeHandle),
    Channel(futures::channel::mpsc::UnboundedSender<BoxFuture<'static, ()>>),
}

impl TaskSpawner {
    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        match self {
            Self::Scope(scope) => {
                scope.spawn(future);
            }
            Self::Channel(tx) => {
                let _ = tx.unbounded_send(Box::pin(future));
            }
        }
    }

    async fn compute<T: Send + 'static>(
        &self,
        future: impl Future<Output = Result<T, Errno>> + Send + 'static,
    ) -> Result<T, Errno> {
        match self {
            Self::Scope(scope) => scope.compute(future).await,
            Self::Channel(tx) => {
                let (result_tx, result_rx) = futures::channel::oneshot::channel();
                let (abortable_fut, abort_handle) = abortable(async move {
                    let _ = result_tx.send(future.await);
                });
                struct AbortOnDrop(AbortHandle);
                impl Drop for AbortOnDrop {
                    fn drop(&mut self) {
                        self.0.abort();
                    }
                }
                let _guard = AbortOnDrop(abort_handle);
                if tx.unbounded_send(Box::pin(abortable_fut.map(|_| ()))).is_err() {
                    return Err(errno!(ECANCELED));
                }
                result_rx.await.unwrap_or_else(|_| Err(errno!(ECANCELED)))
            }
        }
    }

    #[cfg(test)]
    fn as_scope(&self) -> Option<&fasync::ScopeHandle> {
        match self {
            Self::Scope(scope) => Some(scope),
            Self::Channel(_) => None,
        }
    }
}

/// Manages direct hardware input report reading, device lifecycle, shortcut detection,
/// and runtime ownership negotiation via `fuchsia.ui.input.internal.InputOwnership`.
pub struct DirectInputManager {
    kernel: Weak<Kernel>,
    shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
    ownership_event: OnceLock<zx::Event>,
    ownership_active: Arc<LockGuarded<AtomicBool, DirectInputState>>,
    resume_generation: LockGuarded<AtomicU64, DirectInputState>,
    next_device_id: AtomicU32,
    state: LockDepMutex<DirectInputState, DirectInputStateLock>,
    reserved_minors: LockDepMutex<HashSet<u32>, DirectInputReservedMinorsLock>,
    shared_source_devices: Arc<SharedSourceDevices>,
    spawner: TaskSpawner,
    executor_thread: std::thread::ThreadId,
    _scope_guard: Option<fasync::Scope>,
    _shutdown_tx: Option<futures::channel::oneshot::Sender<()>>,
    /// Shared lid switch state observed by switch-reporting devices, used by [`LidTouchGate`].
    lid: SharedLidState,
    /// Configuration specifying which touchscreens are gated in each lid state.
    lid_gate_config: Arc<LidTouchGateConfig>,
}

impl std::fmt::Debug for DirectInputManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectInputManager")
            .field("ownership_active", &self.ownership_active.load(Ordering::SeqCst))
            .field("devices", &self.state.lock().devices.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Drop for DirectInputManager {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        for (_, handle) in state.abort_handles.drain() {
            handle.abort();
        }
        for (_, handle) in state.watcher_abort_handles.drain() {
            handle.abort();
        }
        // Drain devices unconditionally before `_shutdown_tx` drops so every `InputDeviceProxy`
        // (whose `RWHandle` may be bound to the kthread executor) drops prior to executor teardown.
        let devices = std::mem::take(&mut state.devices);
        let kernel = self.kernel.upgrade();
        let mut empty_report = None;
        for (_, device) in devices {
            teardown_device(kernel.as_ref(), device, &mut empty_report);
        }
        self.shared_source_devices.set_direct_ownership_active(false);
    }
}

impl DirectInputManager {
    /// Creates a new `DirectInputManager`.
    ///
    /// If `ownership_event` is provided, spawns an asynchronous listener to dynamically
    /// observe ownership transitions (pause on lost, resume on acquired).
    /// If `ownership_event` is `None`, direct input defaults to inactive.
    pub fn new(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        ownership_event: Option<zx::Event>,
    ) -> Arc<Self> {
        Self::new_with_channel(kernel, shortcut_handler, ownership_event, None)
    }

    pub(crate) fn shared_source_devices(&self) -> Arc<SharedSourceDevices> {
        self.shared_source_devices.clone()
    }

    /// Refreshes touch coordinate scaling on all correlated devices from `shared_source_devices`.
    pub(crate) fn refresh_correlated_display_size(&self) {
        let display_size = self.shared_source_devices.display_size();
        let state = self.state.lock();
        for device in state.devices.values() {
            if device.source_device_id().is_some() {
                device.converter.lock().set_display_size(display_size);
            }
        }
    }

    fn new_inner(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        ownership_event: OnceLock<zx::Event>,
        initial_active: bool,
        spawner: TaskSpawner,
        executor_thread: std::thread::ThreadId,
        scope_guard: Option<fasync::Scope>,
        shutdown_tx: Option<futures::channel::oneshot::Sender<()>>,
        lid_gate_config: LidTouchGateConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            kernel,
            shortcut_handler,
            ownership_event,
            ownership_active: Arc::new(LockGuarded::new(AtomicBool::new(initial_active))),
            resume_generation: LockGuarded::new(AtomicU64::new(if initial_active { 1 } else { 0 })),
            next_device_id: AtomicU32::new(1),
            state: LockDepMutex::new(DirectInputState {
                is_paused: !initial_active,
                devices: HashMap::new(),
                abort_handles: HashMap::new(),
                watcher_abort_handles: HashMap::new(),
            }),
            reserved_minors: LockDepMutex::new(HashSet::new()),
            shared_source_devices: Arc::new(SharedSourceDevices::new_with_ownership(
                initial_active,
            )),
            spawner,
            executor_thread,
            _scope_guard: scope_guard,
            _shutdown_tx: shutdown_tx,
            lid: SharedLidState::default(),
            lid_gate_config: Arc::new(lid_gate_config),
        })
    }

    #[cfg(test)]
    fn scope(&self) -> &fasync::ScopeHandle {
        self.spawner.as_scope().expect("scope() is only available for Scope-backed managers")
    }

    /// Creates a new `DirectInputManager` optionally monitoring an `ownership_channel` for
    /// `PEER_CLOSED` alongside the `ownership_event`.
    pub fn new_with_channel(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        ownership_event: Option<zx::Event>,
        ownership_channel: Option<zx::Channel>,
    ) -> Arc<Self> {
        let initial_active = match &ownership_event {
            Some(event) => evaluate_ownership(current_signals(event)),
            None => false,
        };

        let ownership_event_lock = OnceLock::new();
        if let Some(event) = ownership_event.as_ref() {
            match event.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                Ok(dup) => {
                    let _ = ownership_event_lock.set(dup);
                }
                Err(status) => {
                    log_warn!("Failed to duplicate ownership event handle: {:?}", status);
                }
            }
        }

        let scope = fasync::Scope::new();
        let spawner = TaskSpawner::Scope(scope.to_handle());
        let manager = Self::new_inner(
            kernel,
            shortcut_handler,
            ownership_event_lock,
            initial_active,
            spawner,
            std::thread::current().id(),
            Some(scope),
            None,
            LidTouchGateConfig::default(),
        );

        if let Some(event) = ownership_event {
            let this = Arc::downgrade(&manager);
            manager.spawner.spawn(async move {
                Self::run_ownership_listener(event, ownership_channel, this).await;
            });
        }

        manager
    }

    /// Creates a new `DirectInputManager` and initializes ownership monitoring using the provided
    /// `ownership_proxy` and Starnix container `view_ref`.
    ///
    /// If `ownership_proxy` and `view_ref` are `Some`, calls `GetEvent(InputOwnershipTarget::ViewRef(view_ref))`,
    /// duplicates and stores the event handle for `sync_ownership()`, and spawns an asynchronous
    /// listener task on the manager's scope. When direct input ownership is acquired, direct reading
    /// resumes and `ownership_active` is asserted (suppressing app-protocol relays); when ownership
    /// is lost, direct reading pauses and `ownership_active` is cleared (falling back to the legacy
    /// app protocol).
    ///
    /// If `ownership_proxy` or `view_ref` is `None` or fails to retrieve the ownership event, ownership
    /// defaults to inactive, falling back to the legacy app protocol.
    pub fn new_with_ownership_proxy(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        ownership_proxy: Option<fuii::InputOwnershipProxy>,
        view_ref: Option<fuiviews::ViewRef>,
    ) -> Arc<Self> {
        let scope = fasync::Scope::new();
        let spawner = TaskSpawner::Scope(scope.to_handle());
        let manager = Self::new_inner(
            kernel,
            shortcut_handler,
            OnceLock::new(),
            false,
            spawner,
            std::thread::current().id(),
            Some(scope),
            None,
            LidTouchGateConfig::default(),
        );

        if let (Some(proxy), Some(view_ref)) = (ownership_proxy, view_ref) {
            manager.spawn_ownership_task(proxy, view_ref);
        }

        manager
    }

    fn spawn_ownership_task(
        self: &Arc<Self>,
        ownership_proxy: fuii::InputOwnershipProxy,
        view_ref: fuiviews::ViewRef,
    ) {
        let this = Arc::downgrade(self);
        self.spawner.spawn(async move {
            match query_ownership_event(
                &ownership_proxy,
                fuii::InputOwnershipTarget::ViewRef(view_ref),
            )
            .await
            {
                Ok(event) => {
                    if let Ok(dup) = event.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                        if let Some(m) = this.upgrade() {
                            let _ = m.ownership_event.set(dup);
                        }
                    }
                    let ownership_channel =
                        ownership_proxy.into_channel().ok().map(|c| c.into_zx_channel());
                    Self::run_ownership_listener(event, ownership_channel, this).await;
                }
                Err(e) => {
                    log_debug!(
                        "Failed to query ownership event from InputOwnership: {:?}; falling back to app protocol",
                        e
                    );
                }
            }
        });
    }

    fn start_on_kthread<F>(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        view_ref: Option<fuiviews::ViewRef>,
        lid_gate_config: LidTouchGateConfig,
        connect_ownership: F,
    ) -> Arc<Self>
    where
        F: FnOnce() -> Option<fuii::InputOwnershipProxy> + Send + 'static,
    {
        let Some(kernel_arc) = kernel.upgrade() else {
            return Self::new_with_ownership_proxy(kernel, shortcut_handler, None, None);
        };

        let (task_tx, mut task_rx) = futures::channel::mpsc::unbounded::<BoxFuture<'static, ()>>();
        let (thread_tx, thread_rx) = std::sync::mpsc::sync_channel(1);
        let (shutdown_tx, shutdown_rx) = futures::channel::oneshot::channel::<()>();

        let req = SpawnRequestBuilder::new()
            .with_debug_name("direct-input")
            .with_role(INPUT_RELAY_ROLE_NAME)
            .with_async_closure(async move |_| {
                // Drive all spawned futures directly inside this `with_async_closure` future so
                // `WrappedSpawnedFuture` flushes `DelayedReleaser` and `ThreadLockupDetector`
                // tracks every poll on this kthread's `LocalExecutor`.
                if thread_tx.send(std::thread::current().id()).is_err() {
                    return;
                }
                let mut tasks = futures::stream::FuturesUnordered::<BoxFuture<'static, ()>>::new();
                let mut shutdown_rx = shutdown_rx.fuse();
                loop {
                    futures::select! {
                        task = task_rx.next() => match task {
                            Some(task) => tasks.push(task),
                            None => break,
                        },
                        () = tasks.select_next_some() => {}
                        _ = shutdown_rx => break,
                    }
                }
            })
            .build();

        kernel_arc.kthreads.spawner().spawn_from_request(req);

        let executor_thread = thread_rx.recv().expect("direct-input kthread failed to initialize");
        let manager = Self::new_inner(
            kernel,
            shortcut_handler,
            OnceLock::new(),
            false,
            TaskSpawner::Channel(task_tx),
            executor_thread,
            None,
            Some(shutdown_tx),
            lid_gate_config,
        );
        if let Some(view_ref) = view_ref {
            let this = Arc::downgrade(&manager);
            manager.spawner.spawn(async move {
                if let (Some(this), Some(proxy)) = (this.upgrade(), connect_ownership()) {
                    this.spawn_ownership_task(proxy, view_ref);
                }
            });
        }
        manager
    }

    /// Connects to `fuchsia.ui.input.internal.InputOwnership` from the incoming namespace and creates
    /// a `DirectInputManager` on a dedicated profiled kernel thread. Also starts watching driver
    /// instances via `start_service_watcher`.
    ///
    /// Direct input devices are registered as they are discovered, even while paused, so that
    /// device nodes are enumerated ahead of time. Their reader loops remain paused until direct
    /// input ownership is acquired, except for devices reporting switches (e.g. the lid), which
    /// keep reporting only their switches while paused.
    ///
    /// If connecting to `InputOwnership` fails or `view_ref` is `None`, ownership remains inactive,
    /// falling back to the legacy app protocol.
    pub fn connect_and_start(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        view_ref: Option<fuiviews::ViewRef>,
    ) -> Arc<Self> {
        Self::connect_and_start_with_lid_gate(
            kernel,
            shortcut_handler,
            view_ref,
            LidTouchGateConfig::default(),
        )
    }

    /// Like [`Self::connect_and_start`], configuring lid-switch-based touch gating.
    pub fn connect_and_start_with_lid_gate(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        view_ref: Option<fuiviews::ViewRef>,
        lid_gate_config: LidTouchGateConfig,
    ) -> Arc<Self> {
        let manager =
            Self::start_on_kthread(kernel, shortcut_handler, view_ref, lid_gate_config, || {
                fuchsia_component::client::connect_to_protocol::<fuii::InputOwnershipMarker>().ok()
            });
        manager.spawn_service_watcher();
        manager
    }

    #[cfg(test)]
    pub(crate) fn connect_and_start_with_client_end(
        kernel: Weak<Kernel>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        ownership_client_end: Option<ClientEnd<fuii::InputOwnershipMarker>>,
        view_ref: Option<fuiviews::ViewRef>,
    ) -> Arc<Self> {
        Self::start_on_kthread(
            kernel,
            shortcut_handler,
            view_ref,
            LidTouchGateConfig::default(),
            move || ownership_client_end.map(ClientEnd::into_proxy),
        )
    }

    /// Spawns the driver service watcher on the manager's spawner.
    pub fn spawn_service_watcher(self: &Arc<Self>) {
        let this = Arc::downgrade(self);
        self.spawner.spawn(async move {
            if let Some(this) = this.upgrade() {
                if let Err(e) = this.start_service_watcher().await {
                    log_debug!("Direct input service watcher stopped: {:?}", e);
                }
            }
        });
    }

    /// Background task monitoring `fuchsia.ui.input.internal.InputOwnership` signals.
    async fn run_ownership_listener(
        event: zx::Event,
        ownership_channel: Option<zx::Channel>,
        manager_weak: Weak<Self>,
    ) {
        let fasync_channel = ownership_channel.map(fasync::Channel::from_channel);
        let channel_closed_fut = match &fasync_channel {
            Some(chan) => futures::future::Either::Left(fasync::OnSignals::new(
                chan.as_ref(),
                zx::Signals::CHANNEL_PEER_CLOSED,
            )),
            None => futures::future::Either::Right(futures::future::pending()),
        }
        .fuse();
        let mut channel_closed_fut = std::pin::pin!(channel_closed_fut);

        loop {
            let wait_signals = {
                let Some(manager) = manager_weak.upgrade() else {
                    break;
                };

                let current = current_signals(&event);
                let is_active = evaluate_ownership(current);
                let prev_active = manager.ownership_active.load(Ordering::SeqCst);

                if is_active != prev_active {
                    if is_active {
                        manager.resume();
                    } else {
                        manager.pause();
                    }
                }

                // Decide which signals to wait for to detect the next transition.
                // Any signal bit currently asserted on `event` is excluded from wait_signals,
                // preventing immediate return and 100% CPU spinning.
                let wait = zx::Signals::from_bits_truncate(
                    ALL_OWNERSHIP_SIGNALS.bits() ^ (current.bits() & ALL_OWNERSHIP_SIGNALS.bits()),
                );

                if wait.is_empty() {
                    log_warn!("All ownership signals asserted simultaneously; stopping listener");
                    manager.pause();
                    break;
                }
                wait
            }; // Arc<DirectInputManager> dropped here before awaiting signals!

            // Await signal transition or server channel closure.
            let mut signal_fut =
                std::pin::pin!(fasync::OnSignals::new(&event, wait_signals).fuse());
            futures::select! {
                signal_res = signal_fut => {
                    match signal_res {
                        Ok(_) => {}
                        Err(e) => {
                            log_warn!("Ownership event wait returned error: {:?}", e);
                            if let Some(manager) = manager_weak.upgrade() {
                                manager.pause();
                            }
                            break;
                        }
                    }
                }
                closed_res = channel_closed_fut => {
                    log_warn!("Ownership channel closed by peer (Scenic crash/restart): {:?}", closed_res);
                    if let Some(manager) = manager_weak.upgrade() {
                        manager.pause();
                    }
                    break;
                }
            }
        }
    }

    /// Returns `true` if Starnix currently holds direct input ownership.
    pub fn is_ownership_active(&self) -> bool {
        self.ownership_active.load(Ordering::SeqCst)
    }

    /// Returns the current generation counter, incremented whenever ownership resumes.
    pub fn resume_generation(&self) -> u64 {
        self.resume_generation.load(Ordering::SeqCst)
    }

    /// Returns `true` if any direct input devices are registered.
    pub fn has_devices(&self) -> bool {
        !self.state.lock().devices.is_empty()
    }

    /// Returns the shared lid switch state kept up to date by switch-reporting readers.
    pub(crate) fn lid_state(&self) -> SharedLidState {
        self.lid.clone()
    }

    /// Returns the lid touch gate configuration for touchscreens managed by this instance and any
    /// attached input relay.
    pub(crate) fn lid_gate_config(&self) -> Arc<LidTouchGateConfig> {
        self.lid_gate_config.clone()
    }

    /// Pauses all direct reader loops, flushes synthetic release events for any active
    /// touches/buttons, and then marks direct input ownership inactive.
    pub(crate) fn pause(&self) {
        let mut state = self.state.lock();
        if state.is_paused {
            return;
        }
        state.is_paused = true;
        // Readers of devices with switches keep running, reporting only switches while paused.
        let DirectInputState { devices, abort_handles, .. } = &mut *state;
        abort_handles.retain(|device_id, handle| {
            if devices.get(device_id).is_some_and(|device| device.has_switches) {
                true
            } else {
                handle.abort();
                false
            }
        });

        // Flush releases for all registered direct input devices to avoid stuck contacts/buttons
        // before clearing `ownership_active` so `InputEventsRelay` cannot inject UI presses ahead
        // of direct release events.
        let empty_report = empty_release_report();
        for device in state.devices.values() {
            flush_device_releases(device, &empty_report);
        }
        self.shared_source_devices.set_direct_ownership_active(false);
        self.ownership_active.write(&state).store(false, Ordering::SeqCst);
    }

    /// Synchronously flushes any active correlated relay state, resumes all direct reader loops,
    /// and marks direct input ownership active.
    pub(crate) fn resume(self: &Arc<Self>) {
        let mut state = self.state.lock();
        if !state.is_paused {
            return;
        }
        state.is_paused = false;
        let generation = self.resume_generation.write(&state).fetch_add(1, Ordering::SeqCst) + 1;
        self.ownership_active.write(&state).store(true, Ordering::SeqCst);

        // Flush stale active relay contacts/buttons/keys into shared `OpenedFiles` synchronously
        // before spawning direct reader tasks so a fast direct press cannot be canceled later by
        // `InputEventsRelay::flush_all_releases()`, and mark direct ownership active under the same
        // lock so a racing relay kthread cannot emit a UI press after the flush.
        self.shared_source_devices.begin_direct_ownership_and_flush_releases(generation);

        for device in state.devices.values() {
            let mut conv = device.converter.lock();
            conv.paused = false;
        }

        // Reader tasks are only spawned for currently existing devices,
        // and duplicate tasks are never spawned if already active.
        let to_spawn: Vec<(
            u32,
            fir::InputDeviceProxy,
            OpenedFiles,
            Option<InputDeviceInfoHandle>,
            Arc<LockDepMutex<InputReportConverter, DirectInputConverterLock>>,
            LidTouchGate,
            Option<(Arc<SharedSourceDevices>, u64)>,
        )> = state
            .devices
            .iter()
            .filter(|(id, _)| !state.abort_handles.contains_key(id))
            .map(|(id, dev)| {
                (
                    *id,
                    dev.device_proxy.clone(),
                    dev.open_files.clone(),
                    dev.device_info.clone(),
                    dev.converter.clone(),
                    dev.lid_gate.clone(),
                    dev.source_device_id().map(|_| (self.shared_source_devices.clone(), 0)),
                )
            })
            .collect();

        for (
            device_id,
            device_proxy,
            open_files,
            device_info,
            converter,
            lid_gate,
            correlated_display_sync,
        ) in to_spawn
        {
            let handle = self.spawn_reader_task(
                device_id,
                device_proxy,
                open_files,
                device_info,
                converter,
                lid_gate,
                correlated_display_sync,
            );
            state.abort_handles.insert(device_id, handle);
        }
    }

    fn update_ownership_active(self: &Arc<Self>, active: bool) {
        if active {
            self.resume();
        } else {
            self.pause();
        }
    }

    /// Explicitly updates ownership state (useful in test harnesses).
    #[cfg(test)]
    pub fn set_ownership_active(self: &Arc<Self>, active: bool) {
        self.update_ownership_active(active);
    }

    /// Synchronizes ownership status with the underlying `ownership_event` (if available, either
    /// passed at construction or retrieved via `InputOwnership`).
    pub fn sync_ownership(self: &Arc<Self>) {
        if let Some(event) = self.ownership_event.get() {
            let active = evaluate_ownership(current_signals(event));
            self.update_ownership_active(active);
        }
    }

    /// Registers an input driver `ClientEnd` on the manager's executor so that its
    /// `InputDeviceProxy` and reader task bind to the manager's executor rather than the caller's.
    pub async fn add_device_client_end(
        self: &Arc<Self>,
        device_client_end: ClientEnd<fir::InputDeviceMarker>,
        instance_name: Option<String>,
    ) -> Result<u32, Errno> {
        self.add_device_client_end_with_options(
            device_client_end,
            DirectInputDeviceOptions { instance_name, ..Default::default() },
        )
        .await
    }

    /// Registers an input driver `ClientEnd` with correlation and metadata options on the
    /// manager's executor.
    pub(crate) async fn add_device_client_end_with_options(
        self: &Arc<Self>,
        device_client_end: ClientEnd<fir::InputDeviceMarker>,
        options: DirectInputDeviceOptions,
    ) -> Result<u32, Errno> {
        if std::thread::current().id() == self.executor_thread {
            return self.add_device_with_options(device_client_end.into_proxy(), options).await;
        }
        let this = Arc::downgrade(self);
        self.spawner
            .compute(async move {
                match this.upgrade() {
                    Some(this) => {
                        this.add_device_with_options(device_client_end.into_proxy(), options).await
                    }
                    None => Err(errno!(ENODEV)),
                }
            })
            .await
    }

    /// Registers a discovered input driver instance, parses its descriptor (with 5s timeout),
    /// registers a character device in the kernel, and starts a reader loop if ownership is active.
    pub async fn add_device(
        self: &Arc<Self>,
        device_proxy: fir::InputDeviceProxy,
        instance_name: Option<String>,
    ) -> Result<u32, Errno> {
        self.add_device_with_options(
            device_proxy,
            DirectInputDeviceOptions { instance_name, ..Default::default() },
        )
        .await
    }

    /// Registers a discovered input driver instance with correlation and metadata options.
    async fn add_device_with_options(
        self: &Arc<Self>,
        device_proxy: fir::InputDeviceProxy,
        options: DirectInputDeviceOptions,
    ) -> Result<u32, Errno> {
        let descriptor = device_proxy
            .get_descriptor()
            .on_timeout(
                fasync::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(5)),
                || {
                    Err(fidl::Error::ClientChannelClosed {
                        epitaph: zx::Status::TIMED_OUT.into(),
                        protocol_name: "InputDevice",
                    })
                },
            )
            .await
            .map_err(|e| {
                log_warn!("Failed getting descriptor: {:?}", e);
                errno!(EIO)
            })?;
        self.add_device_with_descriptor_and_options(device_proxy, descriptor, options).await
    }

    /// Registers an input driver instance with a pre-fetched descriptor.
    pub async fn add_device_with_descriptor(
        self: &Arc<Self>,
        device_proxy: fir::InputDeviceProxy,
        instance_name: Option<String>,
        descriptor: fir::DeviceDescriptor,
    ) -> Result<u32, Errno> {
        self.add_device_with_descriptor_and_options(
            device_proxy,
            descriptor,
            DirectInputDeviceOptions { instance_name, ..Default::default() },
        )
        .await
    }

    /// Registers an input driver instance with a pre-fetched descriptor and options.
    ///
    /// When `options.source_device_id` is `Some`, `InputEventsRelay` owns the single
    /// `/dev/input/eventX` character device and its `InputDeviceInfo` (`minor`, `input_device`,
    /// and `starnix_device` are `None`, and `instance_name`, `physical_location`, and `bus_type`
    /// are ignored). This correlation mode requires an active `InputEventsRelay` `DeviceListener`
    /// and suppresses secondary functions, optional multitouch axes, >11 touch slots, and
    /// unadvertised keys/buttons.
    ///
    /// When `options.source_device_id` is `None`, registers a standalone `/dev/input/eventX`
    /// character device, ignoring `bus_type == Some(0)` and empty `physical_location` strings.
    pub(crate) async fn add_device_with_descriptor_and_options(
        self: &Arc<Self>,
        device_proxy: fir::InputDeviceProxy,
        descriptor: fir::DeviceDescriptor,
        options: DirectInputDeviceOptions,
    ) -> Result<u32, Errno> {
        if descriptor.touch.is_none()
            && descriptor.keyboard.is_none()
            && descriptor.mouse.is_none()
            && descriptor.consumer_control.is_none()
        {
            log_warn!(
                "Ignoring unsupported direct input device {:?}: descriptor has no touch, keyboard, mouse, or consumer_control capabilities",
                options.instance_name
            );
            return Err(errno!(ENOTSUP));
        }

        let kernel = self.kernel.upgrade().ok_or_else(|| errno!(ENODEV))?;
        let device_id = self.next_device_id.fetch_add(1, Ordering::Relaxed);
        let name = options.instance_name.unwrap_or_else(|| format!("direct_input_{device_id}"));

        let (backing, open_files, device_info) = if let Some(source_device_id) =
            options.source_device_id
        {
            if !self.shared_source_devices.is_device_listener_active() {
                log_warn!(
                    "Registering correlated synthetic device {:?} (source_device_id={}) without an active InputEventsRelay DeviceListener; no /dev/input/eventX node will be created by the relay",
                    name,
                    source_device_id
                );
            }
            warn_on_unsupported_correlated_capabilities(&descriptor, &name, source_device_id);
            // Correlated synthetic device: `InputEventsRelay` owns the single `/dev/input/eventX`
            // node for `source_device_id`; share its `OpenedFiles` without registering a second
            // character device.
            let lease = self.shared_source_devices.acquire_for_direct(source_device_id);
            let open_files = lease.open_files().clone();
            (DirectInputDeviceBacking::Correlated(lease), open_files, None)
        } else {
            self.register_kernel_input_device(
                &kernel,
                &descriptor,
                &name,
                options.physical_location,
                options.bus_type,
            )?
        };

        let (display_size, display_size_seq) = if options.source_device_id.is_some() {
            self.shared_source_devices.display_size_and_seq()
        } else {
            (None, 0)
        };
        let mut conv = if options.source_device_id.is_some() {
            InputReportConverter::from_correlated_device_descriptor(&descriptor, display_size)
        } else {
            InputReportConverter::from_device_descriptor(&descriptor)
        };

        let this_weak = Arc::downgrade(self);
        let watcher_proxy = device_proxy.clone();
        let (watcher_task, watcher_abort_handle) = abortable(async move {
            let _ = watcher_proxy.on_closed().await;
            if let Some(this) = this_weak.upgrade() {
                this.remove_device(device_id);
            }
        });
        let correlated_display_sync = options
            .source_device_id
            .map(|_| (self.shared_source_devices.clone(), display_size_seq));
        let has_switches = descriptor_has_switches(&descriptor);
        let lid_gate = LidTouchGate::new(&descriptor, self.lid.clone(), &self.lid_gate_config);
        {
            let mut state = self.state.lock();
            conv.paused = state.is_paused;
            let converter = Arc::new(LockDepMutex::new(conv));

            let direct_device = DirectInputDevice {
                device_id,
                backing,
                instance_name: name,
                open_files: open_files.clone(),
                device_info: device_info.clone(),
                device_proxy: device_proxy.clone(),
                converter: converter.clone(),
                has_switches,
                lid_gate: lid_gate.clone(),
            };

            state.devices.insert(device_id, direct_device);
            state.watcher_abort_handles.insert(device_id, watcher_abort_handle);

            // Switches (e.g. the lid) are reported even while paused, see `process_switch_report`.
            if !state.is_paused || has_switches {
                let handle = self.spawn_reader_task(
                    device_id,
                    device_proxy,
                    open_files,
                    device_info,
                    converter,
                    lid_gate,
                    correlated_display_sync,
                );
                state.abort_handles.insert(device_id, handle);
            }
        }

        self.spawner.spawn(async move {
            let _ = watcher_task.await;
        });

        Ok(device_id)
    }

    fn register_kernel_input_device(
        &self,
        kernel: &Arc<Kernel>,
        descriptor: &fir::DeviceDescriptor,
        name: &str,
        physical_location: Option<String>,
        bus_type: Option<u16>,
    ) -> Result<(DirectInputDeviceBacking, OpenedFiles, Option<InputDeviceInfoHandle>), Errno> {
        let inspect_node = kernel.inspect_node.clone_weak();
        let device_info = bus_type
            .filter(|&bus| bus != 0)
            .map(|bus_type| DeviceInfo { bus_type, ..Default::default() });
        let input_device =
            InputDevice::from_device_descriptor(descriptor, device_info, name, &inspect_node);
        if let Some(phys) = physical_location.filter(|p| !p.is_empty()) {
            input_device.info.lock().phys = Some(phys);
        }

        let mut tried_minors = HashSet::new();
        let (starnix_device, minor, _minor_guard) = loop {
            let (candidate_minor, guard) = {
                let mut reserved = self.reserved_minors.lock();
                let state = self.state.lock();
                let mut used_minors: HashSet<u32> =
                    state.devices.values().filter_map(|d| d.minor()).collect();
                drop(state);
                used_minors.extend(reserved.iter().copied());
                used_minors.extend(tried_minors.iter().copied());
                let devt_start = starnix_uapi::device_id::DeviceId::new(
                    starnix_uapi::device_id::INPUT_MAJOR,
                    crate::DIRECT_INPUT_MINOR_RANGE.start,
                );
                let devt_end = starnix_uapi::device_id::DeviceId::new(
                    starnix_uapi::device_id::INPUT_MAJOR,
                    crate::DIRECT_INPUT_MINOR_RANGE.end,
                );
                for (devt, _) in kernel.device_registry.list_minor_devices(
                    starnix_core::device::DeviceMode::Char,
                    devt_start..devt_end,
                ) {
                    used_minors.insert(devt.minor());
                }
                let cand = crate::DIRECT_INPUT_MINOR_RANGE
                    .clone()
                    .find(|m| !used_minors.contains(m))
                    .ok_or_else(|| errno!(ENOSPC))?;
                reserved.insert(cand);
                let guard =
                    ReservedMinorGuard { reserved_minors: &self.reserved_minors, minor: cand };
                (cand, guard)
            };

            match input_device.clone().register(kernel, candidate_minor) {
                Ok(dev) => break (dev, candidate_minor, guard),
                Err(e) => {
                    drop(guard);
                    if e == errno!(EEXIST) || e == errno!(EBUSY) {
                        tried_minors.insert(candidate_minor);
                        continue;
                    }
                    return Err(e);
                }
            }
        };
        #[cfg(test)]
        let backing = DirectInputDeviceBacking::Standalone {
            minor,
            input_device: input_device.clone(),
            starnix_device,
        };
        #[cfg(not(test))]
        let backing = DirectInputDeviceBacking::Standalone { minor, starnix_device };
        Ok((backing, input_device.open_files, Some(input_device.info)))
    }

    /// Spawns an asynchronous report reader task for the given device.
    fn spawn_reader_task(
        self: &Arc<Self>,
        device_id: u32,
        device_proxy: fir::InputDeviceProxy,
        open_files: OpenedFiles,
        device_info: Option<InputDeviceInfoHandle>,
        converter: Arc<LockDepMutex<InputReportConverter, DirectInputConverterLock>>,
        lid_gate: LidTouchGate,
        correlated_display_sync: Option<(Arc<SharedSourceDevices>, u64)>,
    ) -> AbortHandle {
        let this_weak = Arc::downgrade(self);
        let ownership_active = self.ownership_active.clone();
        let shortcut_handler = self.shortcut_handler.clone();
        let spawner = self.spawner.clone();

        let (abortable_task, abort_handle) = abortable(async move {
            let (v2_client, v2_server) =
                fidl::endpoints::create_endpoints::<fir::InputReportsReaderV2Marker>();
            let v2_result = device_proxy
                .get_input_reports_reader_v2(v2_server, MAX_UNACKNOWLEDGED_REPORTS_LIMIT)
                .await;

            match v2_result {
                Ok(max_unacknowledged_reports) => {
                    let effective_max =
                        max_unacknowledged_reports.min(MAX_UNACKNOWLEDGED_REPORTS_LIMIT);
                    let ack_threshold = ((effective_max as u64 * 7) / 10).max(1);
                    let reader_proxy = v2_client.into_proxy();
                    Self::run_reports_reader_v2(
                        reader_proxy,
                        open_files,
                        device_info,
                        converter,
                        lid_gate,
                        ownership_active,
                        shortcut_handler,
                        spawner,
                        ack_threshold,
                        correlated_display_sync,
                    )
                    .await;
                }
                Err(e) => {
                    log_warn!(
                        "Device {} does not support InputReportsReaderV2 or failed connecting: {:?}",
                        device_id,
                        e
                    );
                }
            }

            // On driver channel disconnect / termination:
            if let Some(this) = this_weak.upgrade() {
                this.remove_device(device_id);
            }
        });

        self.spawner.spawn(async move {
            let _ = abortable_task.await;
        });

        abort_handle
    }

    /// Asynchronous report processing loop for `fuchsia.input.report.InputReportsReaderV2`.
    async fn run_reports_reader_v2(
        reader_proxy: fir::InputReportsReaderV2Proxy,
        open_files: OpenedFiles,
        device_info: Option<InputDeviceInfoHandle>,
        converter: Arc<LockDepMutex<InputReportConverter, DirectInputConverterLock>>,
        lid_gate: LidTouchGate,
        ownership_active: Arc<LockGuarded<AtomicBool, DirectInputState>>,
        shortcut_handler: Option<Arc<dyn ButtonShortcutProcessor>>,
        spawner: TaskSpawner,
        ack_threshold: u64,
        mut correlated_display_sync: Option<(Arc<SharedSourceDevices>, u64)>,
    ) {
        let mut event_stream = reader_proxy.take_event_stream();
        let mut last_acknowledged_stamp: u64 = 0;

        while let Some(event) = event_stream.next().await {
            match event {
                Ok(fir::InputReportsReaderV2Event::OnInputReports {
                    reports,
                    last_report_stamp,
                }) => {
                    for report in &reports {
                        lid_gate.observe(report);
                    }
                    if ownership_active.load(Ordering::SeqCst) {
                        fuchsia_trace::duration!("input", "input-device-process-reports");
                        if let Some((shared, last_seq)) = correlated_display_sync.as_mut() {
                            let seq = shared.display_size_seq();
                            if seq != *last_seq {
                                // Read `shared_source_devices` before locking `converter` so
                                // `DirectInputSharedSourceDevicesLock` is never nested inside
                                // `DirectInputConverterLock`.
                                let (display_size, new_seq) = shared.display_size_and_seq();
                                converter.lock().set_display_size(display_size);
                                *last_seq = new_seq;
                            }
                        }
                        for report in &reports {
                            if let Some(trace_id) = report.trace_id {
                                fuchsia_trace::flow_end!("input", "input_report", trace_id.into());
                            }
                            let gated = lid_gate.gate(report);
                            process_input_report(
                                gated.as_ref().unwrap_or(report),
                                &converter,
                                &open_files,
                                device_info.as_ref(),
                                shortcut_handler.as_ref(),
                                &spawner,
                            );
                        }
                    } else {
                        // Without ownership, other input is delivered through the UI pipeline,
                        // which has no notion of switches: keep reporting them here.
                        for report in &reports {
                            process_switch_report(
                                report,
                                &converter,
                                &open_files,
                                device_info.as_ref(),
                            );
                        }
                    }

                    if last_report_stamp.saturating_sub(last_acknowledged_stamp) >= ack_threshold {
                        if let Err(e) = reader_proxy.acknowledge_reports(last_report_stamp) {
                            log_debug!("Failed to acknowledge input reports: {:?}", e);
                            break;
                        }
                        last_acknowledged_stamp = last_report_stamp;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    log_debug!("InputReportsReaderV2 event stream error: {:?}", e);
                    break;
                }
            }
        }
    }

    /// Removes and unregisters a device by its ID.
    pub fn remove_device(&self, device_id: u32) {
        let (removed, reader_handle, watcher_handle) = {
            let mut state = self.state.lock();
            let reader_handle = state.abort_handles.remove(&device_id);
            let watcher_handle = state.watcher_abort_handles.remove(&device_id);
            let dev = state.devices.remove(&device_id);
            (dev, reader_handle, watcher_handle)
        };
        if let Some(handle) = reader_handle {
            handle.abort();
        }
        if let Some(handle) = watcher_handle {
            handle.abort();
        }
        if let Some(device) = removed {
            let kernel = self.kernel.upgrade();
            let mut empty_report = None;
            teardown_device(kernel.as_ref(), device, &mut empty_report);
        }
    }

    /// Returns a non-owning snapshot of a registered device by its ID.
    #[cfg(test)]
    pub(crate) fn device(&self, device_id: u32) -> Option<DirectInputDeviceSnapshot> {
        self.state.lock().devices.get(&device_id).map(DirectInputDeviceSnapshot::from)
    }

    /// Returns the number of registered devices.
    pub fn num_devices(&self) -> usize {
        self.state.lock().devices.len()
    }

    /// Starts monitoring driver instances from the component namespace (`/svc/fuchsia.input.report.Service`).
    pub async fn start_service_watcher(self: &Arc<Self>) -> Result<(), Errno> {
        let service =
            fuchsia_component::client::Service::open(fir::ServiceMarker).map_err(|e| {
                log_debug!("Failed to open fuchsia.input.report.Service: {:?}", e);
                errno!(ENOENT)
            })?;
        let mut watcher = service.watch().await.map_err(|e| {
            log_debug!("Failed to watch fuchsia.input.report.Service: {:?}", e);
            errno!(EIO)
        })?;

        let weak_manager = Arc::downgrade(self);
        self.spawner.spawn(async move {
            while let Some(instance_res) = watcher.next().await {
                let Some(this) = weak_manager.upgrade() else {
                    break;
                };
                match instance_res {
                    Ok(instance) => {
                        let instance_name = instance.instance_name().to_string();
                        match instance.connect_to_input_device() {
                            Ok(device_proxy) => {
                                let weak_for_task = Arc::downgrade(&this);
                                this.spawner.spawn(async move {
                                    let Some(this) = weak_for_task.upgrade() else {
                                        return;
                                    };
                                    if let Err(e) =
                                        this.add_device(device_proxy, Some(instance_name)).await
                                    {
                                        log_warn!("Failed to add direct input device: {:?}", e);
                                    }
                                });
                            }
                            Err(e) => {
                                log_warn!(
                                    "Failed to connect to input device in {}: {:?}",
                                    instance_name,
                                    e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        log_warn!("Driver service watcher error: {:?}", e);
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    /// Dependency injection entry point: monitors a custom stream of driver `InputDeviceProxy` instances.
    pub fn start_with_driver_stream<S>(self: &Arc<Self>, mut stream: S)
    where
        S: futures::Stream<Item = fir::InputDeviceProxy> + Send + Unpin + 'static,
    {
        let weak_manager = Arc::downgrade(self);
        self.spawner.spawn(async move {
            while let Some(device_proxy) = stream.next().await {
                let Some(this) = weak_manager.upgrade() else {
                    break;
                };
                if let Err(e) = this.add_device(device_proxy, None).await {
                    log_warn!("Failed to add injected driver device: {:?}", e);
                }
            }
        });
    }
}

fn teardown_device(
    kernel: Option<&Arc<Kernel>>,
    device: DirectInputDevice,
    empty_report: &mut Option<fir::InputReport>,
) {
    // Correlated devices share `InputEventsRelay`'s `/dev/input/eventX` node, which stays open
    // after direct teardown, so flush releases to prevent stuck contacts/buttons (standalone
    // devices unregister their character device instead).
    if device.source_device_id().is_some() {
        let report = empty_report.get_or_insert_with(empty_release_report);
        flush_device_releases(&device, report);
    }
    if let DirectInputDeviceBacking::Standalone { starnix_device, .. } = device.backing {
        if let Some(kernel) = kernel {
            unregister_device(kernel, starnix_device);
        }
    }
}

fn empty_release_report() -> fir::InputReport {
    fir::InputReport {
        event_time: Some(zx::MonotonicInstant::get().into_nanos()),
        // Leave `pressed_buttons: None` so `TouchReportConverter::handle()` does not classify
        // this as a button-only report with empty contacts and skip lifting active touches; touch
        // buttons are released separately in `flush_device_releases()`.
        touch: Some(fir::TouchInputReport {
            contacts: Some(vec![]),
            pressed_buttons: None,
            ..Default::default()
        }),
        mouse: Some(fir::MouseInputReport { pressed_buttons: Some(vec![]), ..Default::default() }),
        keyboard: Some(fir::KeyboardInputReport {
            pressed_keys3: Some(vec![]),
            ..Default::default()
        }),
        consumer_control: Some(fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn flush_device_releases(device: &DirectInputDevice, empty_report: &fir::InputReport) {
    let mut conv = device.converter.lock();
    if !conv.paused {
        conv.paused = true;
        let mut releases = conv.handle_report(empty_report);
        let touch_button_release_report = fir::InputReport {
            event_time: empty_report.event_time,
            touch: Some(fir::TouchInputReport {
                contacts: None,
                pressed_buttons: Some(vec![]),
                ..Default::default()
            }),
            ..Default::default()
        };
        releases.extend(conv.handle_report(&touch_button_release_report));
        if !releases.is_empty() {
            let _ = device.open_files.lock().dispatch_events(&releases);
        }
    }
}

fn warn_on_unsupported_correlated_capabilities(
    descriptor: &fir::DeviceDescriptor,
    name: &str,
    source_device_id: u32,
) {
    let function_count = usize::from(descriptor.touch.is_some())
        + usize::from(descriptor.keyboard.is_some() || descriptor.consumer_control.is_some())
        + usize::from(descriptor.mouse.is_some());
    if function_count > 1 {
        log_warn!(
            "Correlated synthetic device {:?} (source_device_id={}) declares multiple device functions; secondary functions are suppressed on the primary InputEventsRelay node",
            name,
            source_device_id
        );
    }
    if let Some(touch_input) = descriptor.touch.as_ref().and_then(|t| t.input.as_ref()) {
        if touch_input.touch_type == Some(fir::TouchType::Touchpad) {
            log_warn!(
                "Correlated synthetic device {:?} (source_device_id={}) uses TouchType::Touchpad, which is not advertised on the InputEventsRelay touchscreen node",
                name,
                source_device_id
            );
        }
        if touch_input.contacts.as_ref().is_some_and(|contacts| {
            contacts.iter().any(|c| {
                c.pressure.is_some() || c.contact_width.is_some() || c.contact_height.is_some()
            })
        }) {
            log_warn!(
                "Correlated synthetic device {:?} (source_device_id={}) declares pressure or contact size axes not advertised on the InputEventsRelay node; those axes are suppressed",
                name,
                source_device_id
            );
        }
    }
    if descriptor
        .keyboard
        .as_ref()
        .and_then(|k| k.output.as_ref())
        .and_then(|o| o.leds.as_ref())
        .is_some_and(|leds| !leds.is_empty())
    {
        log_warn!(
            "Correlated synthetic device {:?} (source_device_id={}) declares keyboard LEDs (EV_LED), which are not advertised on the InputEventsRelay node and are suppressed",
            name,
            source_device_id
        );
    }
}

fn process_input_report(
    report: &fir::InputReport,
    converter: &LockDepMutex<InputReportConverter, DirectInputConverterLock>,
    open_files: &OpenedFiles,
    device_info: Option<&InputDeviceInfoHandle>,
    shortcut_handler: Option<&Arc<dyn ButtonShortcutProcessor>>,
    spawner: &TaskSpawner,
) {
    // Forward ConsumerControl button state to ButtonShortcutProcessor.
    if let Some(ref consumer_control) = report.consumer_control {
        if let Some(ref pressed_buttons) = consumer_control.pressed_buttons {
            let volume_up = pressed_buttons.contains(&fir::ConsumerControlButton::VolumeUp);
            let volume_down = pressed_buttons.contains(&fir::ConsumerControlButton::VolumeDown);
            let power = pressed_buttons.contains(&fir::ConsumerControlButton::Power);
            if let Some(handler) = shortcut_handler {
                if handler.process_button_state(volume_up, volume_down, power) {
                    let h = handler.clone();
                    spawner.spawn(async move {
                        h.trigger_action().await;
                    });
                }
            }
        }
    }

    // Convert and dispatch events to OpenedFiles while holding converter lock.
    let mut conv = converter.lock();
    if !conv.paused {
        let events = conv.handle_report(report);
        if !events.is_empty() {
            if let Some(info) = device_info {
                InputDeviceInfo::update_switch_state(info, &events);
            }
            let _ = open_files.lock().dispatch_events(&events);
        }
    }
}

/// Converts and dispatches only the switch state (e.g. the lid) carried by `report`.
///
/// Used while Starnix does not own direct input: buttons, touches, etc. then reach Starnix through
/// the UI pipeline, which does not carry switches.
fn process_switch_report(
    report: &fir::InputReport,
    converter: &LockDepMutex<InputReportConverter, DirectInputConverterLock>,
    open_files: &OpenedFiles,
    device_info: Option<&InputDeviceInfoHandle>,
) {
    let mut conv = converter.lock();
    let events = conv.handle_switches_only(report);
    if !events.is_empty() {
        if let Some(info) = device_info {
            InputDeviceInfo::update_switch_state(info, &events);
        }
        let _ = open_files.lock().dispatch_events(&events);
    }
}

fn unregister_device(kernel: &Arc<Kernel>, event_device: Device) {
    let spawner = kernel.kthreads.spawner();
    let req = SpawnRequestBuilder::new()
        .with_sync_closure(move |current_task| {
            InputDevice::unregister(current_task, event_device);
        })
        .build();
    spawner.spawn_from_request(req);
}

/// Helper connecting to `fuchsia.ui.input.internal.InputOwnership` and requesting an ownership event.
pub async fn query_ownership_event(
    ownership_proxy: &fuii::InputOwnershipProxy,
    target: fuii::InputOwnershipTarget,
) -> Result<zx::Event, Errno> {
    let res = ownership_proxy.get_event(target).await.map_err(|_| errno!(EIO))?;
    res.map_err(|_| errno!(EACCES))
}

/// Helper for testing that asynchronously waits until `manager.is_ownership_active() == expected`.
#[cfg(test)]
pub(crate) async fn wait_for_ownership(manager: &DirectInputManager, expected: bool) {
    while manager.is_ownership_active() != expected {
        fasync::Timer::new(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_millis(2)))
            .await;
    }
}

/// Spawns a fake `fuchsia.ui.input.internal.InputOwnership` server task for testing.
#[cfg(test)]
pub(crate) fn spawn_fake_input_ownership(
    event: &zx::Event,
) -> (fuii::InputOwnershipProxy, futures::channel::oneshot::Receiver<()>, fasync::Task<()>) {
    let (proxy, mut stream) =
        fidl::endpoints::create_proxy_and_stream::<fuii::InputOwnershipMarker>();
    let server_event = event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
    let (get_event_tx, get_event_rx) = futures::channel::oneshot::channel();
    let mut get_event_tx = Some(get_event_tx);
    let server_task = fasync::Task::local(async move {
        while let Some(Ok(request)) = stream.next().await {
            match request {
                fuii::InputOwnershipRequest::GetEvent { target, responder } => match target {
                    fuii::InputOwnershipTarget::ViewRef(view_ref) => {
                        assert!(!view_ref.reference.is_invalid());
                        let ev = server_event
                            .duplicate_handle(
                                zx::Rights::TRANSFER
                                    | zx::Rights::DUPLICATE
                                    | zx::Rights::WAIT
                                    | zx::Rights::INSPECT,
                            )
                            .expect("duplicate event");
                        responder.send(Ok(ev)).expect("send GetEvent response");
                        if let Some(tx) = get_event_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                    _ => {
                        responder
                            .send(Err(fuii::InputOwnershipError::InvalidTarget))
                            .expect("send error");
                    }
                },
            }
        }
    });
    (proxy, get_event_rx, server_task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InputDeviceRegistry;
    use fidl::endpoints::{self, ServerEnd};
    use starnix_core::task::{EventHandler, Waiter};
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::{FileHandle, VecOutputBuffer};
    use starnix_uapi::errors::EAGAIN;
    use starnix_uapi::vfs::FdEvents;
    use zerocopy::FromBytes;

    const INPUT_EVENT_SIZE: usize = std::mem::size_of::<starnix_uapi::input_event>();

    fn make_test_descriptor() -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                vendor_id: Some(0x18d1),
                product_id: Some(0xabcd),
                version: Some(1),
                product_name: Some("Direct Touch Screen".to_string()),
                ..Default::default()
            }),
            touch: Some(fir::TouchDescriptor {
                input: Some(fir::TouchInputDescriptor {
                    contacts: Some(vec![fir::ContactInputDescriptor {
                        position_x: Some(fir::Axis {
                            range: fir::Range { min: 0, max: 1000 },
                            unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                        }),
                        position_y: Some(fir::Axis {
                            range: fir::Range { min: 0, max: 2000 },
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

    fn make_consumer_control_descriptor() -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                vendor_id: Some(0x18d1),
                product_id: Some(0x5678),
                version: Some(1),
                product_name: Some("Direct Consumer Control".to_string()),
                ..Default::default()
            }),
            consumer_control: Some(fir::ConsumerControlDescriptor {
                input: Some(fir::ConsumerControlInputDescriptor {
                    buttons: Some(vec![
                        fir::ConsumerControlButton::VolumeUp,
                        fir::ConsumerControlButton::VolumeDown,
                        fir::ConsumerControlButton::Power,
                    ]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_mouse_descriptor() -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                vendor_id: Some(0x18d1),
                product_id: Some(0x1234),
                version: Some(1),
                product_name: Some("Direct Mouse".to_string()),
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
                    buttons: Some(vec![1, 2]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn read_uapi_events(
        file: &FileHandle,
        current_task: &starnix_core::task::CurrentTask,
    ) -> Vec<starnix_uapi::input_event> {
        std::iter::from_fn(|| {
            let mut event_bytes = VecOutputBuffer::new(INPUT_EVENT_SIZE);
            match file.read(current_task, &mut event_bytes) {
                Ok(INPUT_EVENT_SIZE) => Some(
                    starnix_uapi::input_event::read_from_bytes(Vec::from(event_bytes).as_slice())
                        .map_err(|_| anyhow::anyhow!("failed to read input_event from buffer")),
                ),
                Ok(other_size) => Some(Err(anyhow::anyhow!(
                    "got {} bytes (expected {})",
                    other_size,
                    INPUT_EVENT_SIZE
                ))),
                Err(Errno { code: EAGAIN, .. }) => None,
                Err(other_error) => Some(Err(anyhow::anyhow!("read failed: {:?}", other_error))),
            }
        })
        .enumerate()
        .map(|(i, read_res)| match read_res {
            Ok(event) => event,
            Err(e) => panic!("unexpected result {:?} on iteration {}", e, i),
        })
        .collect()
    }

    #[::fuchsia::test]
    fn test_ownership_signal_evaluation() {
        // Active: Bit 1 (DISPLAY_PLATFORM_OWNED) & Bit 3 (INPUT_CLIENT_OWNED)
        let active_signals = DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL;
        assert!(evaluate_ownership(active_signals));

        // Inactive: Bit 1 (DISPLAY_PLATFORM_OWNED) & Bit 4 (INPUT_PLATFORM_OWNED)
        let normal_ui = DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_PLATFORM_OWNED_SIGNAL;
        assert!(!evaluate_ownership(normal_ui));

        // Inactive: Bit 0 (DISPLAY_UNOWNED) & Bit 3 (INPUT_CLIENT_OWNED) - Virtcon active
        let virtcon_active = DISPLAY_UNOWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL;
        assert!(!evaluate_ownership(virtcon_active));

        // Inactive: All zeros
        assert!(!evaluate_ownership(zx::Signals::NONE));

        // Inactive: Bit 1 alone or Bit 3 alone
        assert!(!evaluate_ownership(DISPLAY_PLATFORM_OWNED_SIGNAL));
        assert!(!evaluate_ownership(INPUT_CLIENT_OWNED_SIGNAL));
    }

    #[::fuchsia::test]
    async fn test_ownership_listener_pause_and_resume() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let event = zx::Event::create();

            // Initialize with active signals: Bit 1 & Bit 3
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL,
                )
                .unwrap();

            let manager = DirectInputManager::new(
                Arc::downgrade(&kernel),
                None,
                Some(
                    event
                        .duplicate_handle(
                            zx::Rights::TRANSFER | zx::Rights::WAIT | zx::Rights::INSPECT,
                        )
                        .unwrap(),
                ),
            );

            assert!(manager.is_ownership_active());

            // Switch ownership to Virtcon: Clear Bit 1, Set Bit 0
            event.signal(DISPLAY_PLATFORM_OWNED_SIGNAL, DISPLAY_UNOWNED_SIGNAL).unwrap();

            // Wait deterministically for manager to process signal change to paused
            while manager.is_ownership_active() {
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(2),
                ))
                .await;
            }
            assert!(!manager.is_ownership_active());

            // Switch back to Starnix display: Clear Bit 0, Set Bit 1
            event.signal(DISPLAY_UNOWNED_SIGNAL, DISPLAY_PLATFORM_OWNED_SIGNAL).unwrap();

            while !manager.is_ownership_active() {
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(2),
                ))
                .await;
            }
            assert!(manager.is_ownership_active());

            // Switch input ownership to platform: Clear Bit 3, Set Bit 4
            event.signal(INPUT_CLIENT_OWNED_SIGNAL, INPUT_PLATFORM_OWNED_SIGNAL).unwrap();

            while manager.is_ownership_active() {
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(2),
                ))
                .await;
            }
            assert!(!manager.is_ownership_active());

            // Switch input ownership back to client: Clear Bit 4, Set Bit 3
            event.signal(INPUT_PLATFORM_OWNED_SIGNAL, INPUT_CLIENT_OWNED_SIGNAL).unwrap();

            while !manager.is_ownership_active() {
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(2),
                ))
                .await;
            }
            assert!(manager.is_ownership_active());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_driver_discovery_and_report_dispatch() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, reader_receiver) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let mut reader_sender_opt = Some(reader_sender);

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            if let Some(s) = reader_sender_opt.take() {
                                let _ = s.send(reader);
                            }
                            responder.send(16).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let device_id =
                manager.add_device(device_proxy, Some("touch0".to_string())).await.unwrap();
            let dev = manager.device(device_id).expect("device added");

            let file_handle = dev
                .input_device
                .as_ref()
                .expect("input_device")
                .open_test(&current_task)
                .expect("open input device");

            let reader_server = reader_receiver.await.unwrap();
            let (_, reader_control) = reader_server.into_stream_and_control_handle();

            // Send touch report from driver
            let contact = fir::ContactInputReport {
                contact_id: Some(1),
                position_x: Some(300),
                position_y: Some(600),
                ..Default::default()
            };
            let report = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![contact]),
                    ..Default::default()
                }),
                ..Default::default()
            };

            reader_control.send_on_input_reports(vec![report], 1).expect("send report");

            // Wait deterministically for report to be received and processed
            let mut received_events = Vec::new();
            for _ in 0..100 {
                received_events = read_uapi_events(&file_handle, &current_task);
                if !received_events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }

            assert!(!received_events.is_empty());
            let has_x = received_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_POSITION_X as u16
                    && e.value == 300
            });
            let has_y = received_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 600
            });
            assert!(has_x);
            assert!(has_y);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_reader_v2_acknowledge_reports_deferred_to_threshold() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, reader_receiver) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let mut reader_sender_opt = Some(reader_sender);

            // Report limit of 10 -> ack_threshold = (10 * 7 / 10).max(1) = 7
            const CONFIGURED_LIMIT: u16 = 10;
            const EXPECTED_THRESHOLD: u64 = 7;

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            max_unacknowledged_reports_limit,
                        } => {
                            assert_eq!(
                                max_unacknowledged_reports_limit,
                                MAX_UNACKNOWLEDGED_REPORTS_LIMIT
                            );
                            if let Some(s) = reader_sender_opt.take() {
                                let _ = s.send(reader);
                            }
                            responder.send(CONFIGURED_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let _device_id =
                manager.add_device(device_proxy, Some("touch0".to_string())).await.unwrap();

            let reader_server = reader_receiver.await.unwrap();
            let (mut reader_stream, reader_control) =
                reader_server.into_stream_and_control_handle();

            let make_report = |x, y| {
                let contact = fir::ContactInputReport {
                    contact_id: Some(1),
                    position_x: Some(x),
                    position_y: Some(y),
                    ..Default::default()
                };
                fir::InputReport {
                    event_time: Some(100_000_000),
                    touch: Some(fir::TouchInputReport {
                        contacts: Some(vec![contact]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            };

            // Send reports 1..=6 (below threshold 7). No acknowledgment should be received.
            for stamp in 1..EXPECTED_THRESHOLD {
                reader_control
                    .send_on_input_reports(vec![make_report(100, 200)], stamp)
                    .expect("send report");
            }

            // Yield / wait briefly to ensure events were delivered and processed
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(20),
            ))
            .await;

            // Assert no AcknowledgeReports request has arrived yet
            assert!(
                reader_stream.next().now_or_never().is_none(),
                "AcknowledgeReports must not be sent before threshold is reached"
            );

            // Send 7th report (stamp = 7). Now stamp - last_ack (7 - 0) >= 7.
            reader_control
                .send_on_input_reports(vec![make_report(100, 200)], 7)
                .expect("send 7th report");

            // Expect AcknowledgeReports with last_acknowledged_report_stamp == 7
            let ack_event = reader_stream.next().await.expect("receive ack request").unwrap();
            match ack_event {
                fir::InputReportsReaderV2Request::AcknowledgeReports {
                    last_acknowledged_report_stamp,
                    ..
                } => {
                    assert_eq!(last_acknowledged_report_stamp, 7);
                }
                other => panic!("Unexpected request: {:?}", other),
            }

            // Now last_acknowledged_stamp is 7.
            // Send reports 8..=13 (stamps 8 to 13: 13 - 7 = 6 < 7).
            for stamp in 8..14 {
                reader_control
                    .send_on_input_reports(vec![make_report(100, 200)], stamp)
                    .expect("send report");
            }

            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(20),
            ))
            .await;

            assert!(
                reader_stream.next().now_or_never().is_none(),
                "AcknowledgeReports must not be sent before threshold delta from last ack"
            );

            // Send 14th report (stamp = 14: 14 - 7 = 7 >= 7).
            reader_control
                .send_on_input_reports(vec![make_report(100, 200)], 14)
                .expect("send 14th report");

            let ack_event2 = reader_stream.next().await.expect("receive ack request").unwrap();
            match ack_event2 {
                fir::InputReportsReaderV2Request::AcknowledgeReports {
                    last_acknowledged_report_stamp,
                    ..
                } => {
                    assert_eq!(last_acknowledged_report_stamp, 14);
                }
                other => panic!("Unexpected request: {:?}", other),
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_reader_v2_acknowledge_reports_called_when_unowned() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, reader_receiver) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let mut reader_sender_opt = Some(reader_sender);

            const CONFIGURED_LIMIT: u16 = 10;

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            if let Some(s) = reader_sender_opt.take() {
                                let _ = s.send(reader);
                            }
                            responder.send(CONFIGURED_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let device_id =
                manager.add_device(device_proxy, Some("touch0".to_string())).await.unwrap();
            let dev = manager.device(device_id).expect("device added");
            let file_handle = dev
                .input_device
                .as_ref()
                .expect("input_device")
                .open_test(&current_task)
                .expect("open input device");

            // Simulate unowned input while keeping the active reader loop running
            manager.ownership_active.write(&manager.state.lock()).store(false, Ordering::SeqCst);
            assert!(!manager.is_ownership_active());

            let reader_server = reader_receiver.await.unwrap();
            let (mut reader_stream, reader_control) =
                reader_server.into_stream_and_control_handle();

            let make_report = || {
                let contact = fir::ContactInputReport {
                    contact_id: Some(1),
                    position_x: Some(100),
                    position_y: Some(200),
                    ..Default::default()
                };
                fir::InputReport {
                    event_time: Some(100_000_000),
                    touch: Some(fir::TouchInputReport {
                        contacts: Some(vec![contact]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
            };

            // Send 7 reports while unowned
            for stamp in 1..=7 {
                reader_control
                    .send_on_input_reports(vec![make_report()], stamp)
                    .expect("send report");
            }

            // Even when unowned, AcknowledgeReports must be sent once threshold is reached
            let ack_event = reader_stream.next().await.expect("receive ack request").unwrap();
            match ack_event {
                fir::InputReportsReaderV2Request::AcknowledgeReports {
                    last_acknowledged_report_stamp,
                    ..
                } => {
                    assert_eq!(last_acknowledged_report_stamp, 7);
                }
                other => panic!("Unexpected request: {:?}", other),
            }

            // Verify that while reports were acknowledged, no events were dispatched to UAPI
            let received = read_uapi_events(&file_handle, &current_task);
            assert!(received.is_empty(), "Reports received while unowned must be dropped");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_consumer_control_button_shortcut() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let action_triggered = Arc::new(AtomicBool::new(false));
            let action_triggered_clone = action_triggered.clone();

            struct MockShortcutProcessor {
                press_count: AtomicU32,
                action_triggered: Arc<AtomicBool>,
            }
            impl ButtonShortcutProcessor for MockShortcutProcessor {
                fn process_button_state(
                    &self,
                    volume_up: bool,
                    volume_down: bool,
                    _power: bool,
                ) -> bool {
                    if volume_up && volume_down {
                        if self.press_count.fetch_add(1, Ordering::SeqCst) + 1 >= 5 {
                            return true;
                        }
                    }
                    false
                }
                fn trigger_action(self: Arc<Self>) -> BoxFuture<'static, bool> {
                    let triggered = self.action_triggered.clone();
                    Box::pin(async move {
                        triggered.store(true, Ordering::SeqCst);
                        true
                    })
                }
            }

            let shortcut_handler = Arc::new(MockShortcutProcessor {
                press_count: AtomicU32::new(0),
                action_triggered: action_triggered_clone,
            });

            let manager =
                DirectInputManager::new(Arc::downgrade(&kernel), Some(shortcut_handler), None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, reader_receiver) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let mut reader_sender_opt = Some(reader_sender);

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_consumer_control_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            if let Some(s) = reader_sender_opt.take() {
                                let _ = s.send(reader);
                            }
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let _device_id =
                manager.add_device(device_proxy, Some("buttons0".to_string())).await.unwrap();

            let reader_server = reader_receiver.await.unwrap();
            let (_, reader_control) = reader_server.into_stream_and_control_handle();

            // Send 5 consecutive VolumeUp + VolumeDown button presses
            for i in 1..=5 {
                let report_down = fir::InputReport {
                    event_time: Some(i * 10_000_000),
                    consumer_control: Some(fir::ConsumerControlInputReport {
                        pressed_buttons: Some(vec![
                            fir::ConsumerControlButton::VolumeUp,
                            fir::ConsumerControlButton::VolumeDown,
                        ]),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let report_up = fir::InputReport {
                    event_time: Some(i * 10_000_000 + 5_000),
                    consumer_control: Some(fir::ConsumerControlInputReport {
                        pressed_buttons: Some(vec![]),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                reader_control
                    .send_on_input_reports(vec![report_down], (i * 2 - 1) as u64)
                    .unwrap();
                // Brief pause so boot clock advances between presses
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
                reader_control.send_on_input_reports(vec![report_up], (i * 2) as u64).unwrap();
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }

            // Wait deterministically for shortcut action to trigger
            for _ in 0..100 {
                if action_triggered.load(Ordering::SeqCst) {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(10),
                ))
                .await;
            }

            assert!(action_triggered.load(Ordering::SeqCst));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_pause_drops_reports_until_resumed() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let event = zx::Event::create();
            // Start active
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL,
                )
                .unwrap();

            let manager = DirectInputManager::new(
                Arc::downgrade(&kernel),
                None,
                Some(
                    event
                        .duplicate_handle(
                            zx::Rights::TRANSFER | zx::Rights::WAIT | zx::Rights::INSPECT,
                        )
                        .unwrap(),
                ),
            );
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, mut reader_receiver) =
                futures::channel::mpsc::unbounded::<ServerEnd<fir::InputReportsReaderV2Marker>>();

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            let _ = reader_sender.unbounded_send(reader);
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let device_id =
                manager.add_device(device_proxy, Some("touch0".to_string())).await.unwrap();
            let dev = manager.device(device_id).expect("device added");

            let file_handle = dev
                .input_device
                .as_ref()
                .expect("input_device")
                .open_test(&current_task)
                .expect("open input device");

            let reader_server = reader_receiver.next().await.unwrap();
            let (_, reader_control) = reader_server.into_stream_and_control_handle();

            // Send initial report before pause
            let contact_initial = fir::ContactInputReport {
                contact_id: Some(1),
                position_x: Some(300),
                position_y: Some(700),
                ..Default::default()
            };
            let report_initial = fir::InputReport {
                event_time: Some(50_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![contact_initial]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![report_initial], 1).expect("send report");

            let mut initial_events = Vec::new();
            for _ in 0..100 {
                initial_events = read_uapi_events(&file_handle, &current_task);
                if !initial_events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }
            assert!(!initial_events.is_empty());
            assert!(initial_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_KEY as u16
                    && e.code == starnix_uapi::BTN_TOUCH as u16
                    && e.value == 1
            }));

            // Pause manager -> must flush releases for active contact
            manager.pause();
            assert!(!manager.is_ownership_active());

            let mut lift_events = Vec::new();
            for _ in 0..100 {
                lift_events = read_uapi_events(&file_handle, &current_task);
                if !lift_events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }
            assert!(lift_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == -1
            }));
            assert!(lift_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_KEY as u16
                    && e.code == starnix_uapi::BTN_TOUCH as u16
                    && e.value == 0
            }));

            // Send report while paused
            let contact = fir::ContactInputReport {
                contact_id: Some(1),
                position_x: Some(400),
                position_y: Some(800),
                ..Default::default()
            };
            let report = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![contact]),
                    ..Default::default()
                }),
                ..Default::default()
            };

            reader_control.send_on_input_reports(vec![report], 2).expect("send report");

            // Give some time for processing loop to drop it
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(20),
            ))
            .await;

            let received = read_uapi_events(&file_handle, &current_task);
            assert!(received.is_empty(), "Reports received while paused must be dropped");

            // Resume manager and verify that report reading resumes
            manager.resume();
            assert!(manager.is_ownership_active());

            let reader_server_resumed = reader_receiver.next().await.unwrap();
            let (_, reader_control_resumed) =
                reader_server_resumed.into_stream_and_control_handle();

            let contact_resumed = fir::ContactInputReport {
                contact_id: Some(1),
                position_x: Some(500),
                position_y: Some(900),
                ..Default::default()
            };
            let report_resumed = fir::InputReport {
                event_time: Some(200_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![contact_resumed]),
                    ..Default::default()
                }),
                ..Default::default()
            };

            reader_control_resumed
                .send_on_input_reports(vec![report_resumed], 1)
                .expect("send report after resume");

            let mut received_resumed = Vec::new();
            for _ in 0..100 {
                received_resumed = read_uapi_events(&file_handle, &current_task);
                if !received_resumed.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }
            assert!(
                !received_resumed.is_empty(),
                "Reports received after resume must be delivered"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_clean_teardown_on_driver_disconnect() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, reader_receiver) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let mut reader_sender_opt = Some(reader_sender);

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            if let Some(s) = reader_sender_opt.take() {
                                let _ = s.send(reader);
                            }
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let device_id =
                manager.add_device(device_proxy, Some("touch0".to_string())).await.unwrap();
            assert!(manager.device(device_id).is_some());

            // Receive reader server end and drop it immediately to simulate driver disconnect
            let reader_server = reader_receiver.await.unwrap();
            drop(reader_server);

            // Wait deterministically for disconnect handler to trigger
            while manager.device(device_id).is_some() {
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(2),
                ))
                .await;
            }

            assert!(manager.device(device_id).is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_start_with_driver_stream() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, mut reader_receiver) =
                futures::channel::mpsc::unbounded::<ServerEnd<fir::InputReportsReaderV2Marker>>();

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            let _ = reader_sender.unbounded_send(reader);
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let (sender, receiver) = futures::channel::mpsc::unbounded();
            manager.start_with_driver_stream(receiver);

            let proxy = device_client.into_proxy();
            sender.unbounded_send(proxy).unwrap();

            let _reader = reader_receiver.next().await.unwrap();

            while manager.num_devices() == 0 {
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(2),
                ))
                .await;
            }

            assert_eq!(manager.num_devices(), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_reports_reader_v2_with_trace_id() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, reader_receiver) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let mut reader_sender_opt = Some(reader_sender);

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            if let Some(s) = reader_sender_opt.take() {
                                let _ = s.send(reader);
                            }
                            responder.send(16).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let device_id =
                manager.add_device(device_proxy, Some("touch0".to_string())).await.unwrap();
            let dev = manager.device(device_id).expect("device added");

            let file_handle = dev
                .input_device
                .as_ref()
                .expect("input_device")
                .open_test(&current_task)
                .expect("open input device");

            let reader_server = reader_receiver.await.unwrap();
            let (_, reader_control) = reader_server.into_stream_and_control_handle();

            let contact = fir::ContactInputReport {
                contact_id: Some(1),
                position_x: Some(300),
                position_y: Some(600),
                ..Default::default()
            };
            let report = fir::InputReport {
                event_time: Some(100_000_000),
                trace_id: Some(12345),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![contact]),
                    ..Default::default()
                }),
                ..Default::default()
            };

            reader_control.send_on_input_reports(vec![report], 1).expect("send report");

            let mut received_events = Vec::new();
            for _ in 0..100 {
                received_events = read_uapi_events(&file_handle, &current_task);
                if !received_events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }

            assert!(!received_events.is_empty());
            let has_x = received_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_POSITION_X as u16
                    && e.value == 300
            });
            let has_y = received_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 600
            });
            assert!(has_x);
            assert!(has_y);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_query_ownership_event() {
        let (proxy, mut stream) =
            endpoints::create_proxy_and_stream::<fuii::InputOwnershipMarker>();

        let task = fasync::Task::local(async move {
            if let Some(Ok(fuii::InputOwnershipRequest::GetEvent { target, responder })) =
                stream.next().await
            {
                assert_matches::assert_matches!(target, fuii::InputOwnershipTarget::ViewRef(_));
                let ev = zx::Event::create();
                responder.send(Ok(ev)).unwrap();
            }
            if let Some(Ok(fuii::InputOwnershipRequest::GetEvent { target, responder })) =
                stream.next().await
            {
                assert_matches::assert_matches!(target, fuii::InputOwnershipTarget::ViewRef(_));
                responder.send(Err(fuii::InputOwnershipError::AccessDenied)).unwrap();
            }
        });

        let view_ref_pair = fuchsia_scenic::ViewRefPair::new().expect("create ViewRefPair");
        let vr1 = fuchsia_scenic::duplicate_view_ref(&view_ref_pair.view_ref).unwrap();
        let vr2 = fuchsia_scenic::duplicate_view_ref(&view_ref_pair.view_ref).unwrap();

        // 1. Success path
        let ev = query_ownership_event(&proxy, fuii::InputOwnershipTarget::ViewRef(vr1))
            .await
            .expect("query succeeds");
        assert!(ev.duplicate_handle(zx::Rights::SAME_RIGHTS).is_ok());

        // 2. Application error path (ACCESS_DENIED -> EACCES)
        let err = query_ownership_event(&proxy, fuii::InputOwnershipTarget::ViewRef(vr2))
            .await
            .expect_err("query returns access denied");
        assert_eq!(err, errno!(EACCES));

        drop(task);
        // 3. Transport error path (closed -> EIO)
        let vr3 = fuchsia_scenic::duplicate_view_ref(&view_ref_pair.view_ref).unwrap();
        let err2 = query_ownership_event(&proxy, fuii::InputOwnershipTarget::ViewRef(vr3))
            .await
            .expect_err("query returns EIO when channel closed");
        assert_eq!(err2, errno!(EIO));
    }

    #[::fuchsia::test]
    async fn test_multi_device_registration_and_lifecycle() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);
            let mut _tasks = Vec::new();

            // Set up mock touch device
            let (touch_client, touch_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (touch_reader_sender, mut touch_reader_receiver) =
                futures::channel::mpsc::unbounded::<ServerEnd<fir::InputReportsReaderV2Marker>>();

            _tasks.push(fasync::Task::local(async move {
                let mut stream = touch_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            let _ = touch_reader_sender.unbounded_send(reader);
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            // Set up mock mouse device
            let (mouse_client, mouse_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (mouse_reader_sender, mut mouse_reader_receiver) =
                futures::channel::mpsc::unbounded::<ServerEnd<fir::InputReportsReaderV2Marker>>();

            _tasks.push(fasync::Task::local(async move {
                let mut stream = mouse_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_mouse_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            let _ = mouse_reader_sender.unbounded_send(reader);
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            // Register touch device
            let touch_proxy = touch_client.into_proxy();
            let touch_id =
                manager.add_device(touch_proxy, Some("touch0".to_string())).await.unwrap();

            // Register mouse device
            let mouse_proxy = mouse_client.into_proxy();
            let mouse_id =
                manager.add_device(mouse_proxy, Some("mouse0".to_string())).await.unwrap();

            // Verify both devices registered and have unique minors
            assert_eq!(manager.num_devices(), 2);
            let touch_dev = manager.device(touch_id).expect("touch device exists");
            let mouse_dev = manager.device(mouse_id).expect("mouse device exists");
            assert_ne!(touch_id, mouse_id);
            let touch_minor = touch_dev.minor.expect("touch minor");
            let mouse_minor = mouse_dev.minor.expect("mouse minor");
            assert_ne!(touch_minor, mouse_minor);

            let touch_file = touch_dev
                .input_device
                .as_ref()
                .expect("touch input_device")
                .open_test(&current_task)
                .expect("open touch");
            let mouse_file = mouse_dev
                .input_device
                .as_ref()
                .expect("mouse input_device")
                .open_test(&current_task)
                .expect("open mouse");

            let touch_reader_server = touch_reader_receiver.next().await.unwrap();
            let (_, touch_reader_control) = touch_reader_server.into_stream_and_control_handle();

            let mouse_reader_server = mouse_reader_receiver.next().await.unwrap();
            let (_, mouse_reader_control) = mouse_reader_server.into_stream_and_control_handle();

            // Pause manager and verify reports are dropped for both devices
            manager.pause();
            assert!(!manager.is_ownership_active());

            let touch_report = fir::InputReport {
                event_time: Some(10_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(100),
                        position_y: Some(200),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            touch_reader_control.send_on_input_reports(vec![touch_report], 1).unwrap();

            let mouse_report = fir::InputReport {
                event_time: Some(10_000_000),
                mouse: Some(fir::MouseInputReport {
                    movement_x: Some(15),
                    movement_y: Some(25),
                    ..Default::default()
                }),
                ..Default::default()
            };
            mouse_reader_control.send_on_input_reports(vec![mouse_report], 1).unwrap();

            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(20),
            ))
            .await;

            assert!(read_uapi_events(&touch_file, &current_task).is_empty());
            assert!(read_uapi_events(&mouse_file, &current_task).is_empty());

            // Resume manager
            manager.resume();
            assert!(manager.is_ownership_active());

            let _touch_reader_resumed = touch_reader_receiver.next().await.unwrap();
            let mouse_reader_resumed = mouse_reader_receiver.next().await.unwrap();
            let (_, mouse_reader_control_resumed) =
                mouse_reader_resumed.into_stream_and_control_handle();

            // Remove touch device while mouse device continues
            manager.remove_device(touch_id);
            assert_eq!(manager.num_devices(), 1);
            assert!(manager.device(touch_id).is_none());
            assert!(manager.device(mouse_id).is_some());

            // Send report from the remaining mouse device
            let mouse_report2 = fir::InputReport {
                event_time: Some(20_000_000),
                mouse: Some(fir::MouseInputReport {
                    movement_x: Some(30),
                    movement_y: Some(40),
                    ..Default::default()
                }),
                ..Default::default()
            };
            mouse_reader_control_resumed.send_on_input_reports(vec![mouse_report2], 1).unwrap();

            let mut received_mouse_events = Vec::new();
            for _ in 0..100 {
                received_mouse_events = read_uapi_events(&mouse_file, &current_task);
                if !received_mouse_events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }

            assert!(
                !received_mouse_events.is_empty(),
                "Mouse device should continue receiving reports after touch device removal"
            );
            let has_rel_x = received_mouse_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_REL as u16
                    && e.code == starnix_uapi::REL_X as u16
                    && e.value == 30
            });
            assert!(has_rel_x);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_manager_drops_cleanly() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let event = zx::Event::create();
            let weak_manager = {
                let manager = DirectInputManager::new(
                    Arc::downgrade(&kernel),
                    None,
                    Some(
                        event
                            .duplicate_handle(
                                zx::Rights::TRANSFER | zx::Rights::WAIT | zx::Rights::INSPECT,
                            )
                            .unwrap(),
                    ),
                );
                Arc::downgrade(&manager)
            };
            // With outer manager dropped, the listener must not hold a strong cycle across OnSignals.
            // Wait briefly for drop to take effect.
            for _ in 0..50 {
                if weak_manager.upgrade().is_none() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }
            assert!(
                weak_manager.upgrade().is_none(),
                "DirectInputManager should be dropped without reference cycle in listener"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_ownership_channel_closure_pauses_direct_input() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let event = zx::Event::create();
            // Start active
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL,
                )
                .unwrap();

            let (client_channel, server_channel) = zx::Channel::create();
            let manager = DirectInputManager::new_with_channel(
                Arc::downgrade(&kernel),
                None,
                Some(
                    event
                        .duplicate_handle(
                            zx::Rights::TRANSFER | zx::Rights::WAIT | zx::Rights::INSPECT,
                        )
                        .unwrap(),
                ),
                Some(client_channel),
            );

            assert!(manager.is_ownership_active());

            // Simulate Scenic crash/restart by dropping server channel end
            drop(server_channel);

            while manager.is_ownership_active() {
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(2),
                ))
                .await;
            }

            assert!(
                !manager.is_ownership_active(),
                "Manager should pause when ownership channel is closed by peer"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_minor_range_partitioning() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let mut _tasks = Vec::new();

            // Set up mock touch device
            let (touch_client, touch_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            _tasks.push(fasync::Task::local(async move {
                let mut stream = touch_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 { responder, .. } => {
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let touch_proxy = touch_client.into_proxy();
            let touch_id =
                manager.add_device(touch_proxy, Some("touch0".to_string())).await.unwrap();
            let dev = manager.device(touch_id).expect("device added");

            // Verify minor is allocated within DIRECT_INPUT_MINOR_RANGE (64..128)
            let minor = dev.minor.expect("minor");
            assert!(
                crate::DIRECT_INPUT_MINOR_RANGE.contains(&minor),
                "Direct input minor {} must fall within DIRECT_INPUT_MINOR_RANGE ({:?})",
                minor,
                crate::DIRECT_INPUT_MINOR_RANGE
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_ownership_transitions_with_fake_server() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();

            let event = zx::Event::create();
            // Initially, platform owns input
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_PLATFORM_OWNED_SIGNAL,
                )
                .unwrap();

            let (proxy, get_event_rx, _server_task) = spawn_fake_input_ownership(&event);

            let view_ref_pair = fuchsia_scenic::ViewRefPair::new().expect("create ViewRefPair");
            let manager = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                Some(proxy),
                Some(view_ref_pair.view_ref),
            );

            // Wait for fake server to handle GetEvent
            get_event_rx.await.expect("GetEvent handled by fake server");

            // Initially platform owns input, so direct input ownership is inactive
            assert!(!manager.is_ownership_active());
            assert_eq!(manager.resume_generation(), 0);

            let mut _tasks = Vec::new();
            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, mut reader_receiver) =
                futures::channel::mpsc::unbounded::<ServerEnd<fir::InputReportsReaderV2Marker>>();

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&make_test_descriptor()).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            let _ = reader_sender.unbounded_send(reader);
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let device_id =
                manager.add_device(device_proxy, Some("touch0".to_string())).await.unwrap();
            let dev = manager.device(device_id).expect("device added");
            let file_handle = dev
                .input_device
                .as_ref()
                .expect("input_device")
                .open_test(&current_task)
                .expect("open input device");
            assert_eq!(manager.num_devices(), 1);
            assert!(reader_receiver.try_recv().is_err());

            // Transition 1: Grant direct input ownership to Starnix client view
            // Clear INPUT_PLATFORM_OWNED and assert INPUT_CLIENT_OWNED
            event.signal(INPUT_PLATFORM_OWNED_SIGNAL, INPUT_CLIENT_OWNED_SIGNAL).unwrap();

            wait_for_ownership(&manager, true).await;
            assert!(manager.is_ownership_active());
            assert_eq!(manager.resume_generation(), 1);

            let reader_server = reader_receiver.next().await.unwrap();
            let (_, reader_control) = reader_server.into_stream_and_control_handle();

            let contact_down = fir::ContactInputReport {
                contact_id: Some(1),
                position_x: Some(100),
                position_y: Some(200),
                ..Default::default()
            };
            let report_down = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![contact_down]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![report_down], 1).expect("send report");

            let mut touch_down_events = Vec::new();
            for _ in 0..100 {
                touch_down_events = read_uapi_events(&file_handle, &current_task);
                if !touch_down_events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }
            assert!(!touch_down_events.is_empty());
            assert!(touch_down_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_KEY as u16
                    && e.code == starnix_uapi::BTN_TOUCH as u16
                    && e.value == 1
            }));
            assert!(touch_down_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_POSITION_X as u16
                    && e.value == 100
            }));

            // Transition 2: Revoke direct input ownership back to platform
            // Clear INPUT_CLIENT_OWNED and assert INPUT_PLATFORM_OWNED
            event.signal(INPUT_CLIENT_OWNED_SIGNAL, INPUT_PLATFORM_OWNED_SIGNAL).unwrap();

            wait_for_ownership(&manager, false).await;
            assert!(!manager.is_ownership_active());
            assert_eq!(manager.resume_generation(), 1);

            let mut lift_events = Vec::new();
            for _ in 0..100 {
                lift_events = read_uapi_events(&file_handle, &current_task);
                if !lift_events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }
            assert!(!lift_events.is_empty());
            assert!(lift_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_TRACKING_ID as u16
                    && e.value == -1
            }));
            assert!(lift_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_KEY as u16
                    && e.code == starnix_uapi::BTN_TOUCH as u16
                    && e.value == 0
            }));

            // Transition 3: Re-grant direct input ownership
            event.signal(INPUT_PLATFORM_OWNED_SIGNAL, INPUT_CLIENT_OWNED_SIGNAL).unwrap();

            wait_for_ownership(&manager, true).await;
            assert!(manager.is_ownership_active());
            assert_eq!(manager.resume_generation(), 2);

            drop(_server_task);
            wait_for_ownership(&manager, false).await;
            assert!(!manager.is_ownership_active());
            assert_eq!(manager.resume_generation(), 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_ownership_fallback_when_unavailable() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();

            // Case 1: ownership_proxy is None
            let manager1 = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                None,
                None,
            );
            assert!(!manager1.is_ownership_active());

            // Case 2: ownership_proxy is Some, but view_ref is None (fallback to app protocol)
            let (proxy_no_vr, _server_no_vr) =
                endpoints::create_proxy::<fuii::InputOwnershipMarker>();
            let manager_no_vr = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                Some(proxy_no_vr),
                None,
            );
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(10),
            ))
            .await;
            assert!(!manager_no_vr.is_ownership_active());

            // Case 3: ownership_proxy is connected to a closed server endpoint
            let (proxy, server_end) = endpoints::create_proxy::<fuii::InputOwnershipMarker>();
            drop(server_end);

            let view_ref_pair2 = fuchsia_scenic::ViewRefPair::new().expect("create ViewRefPair");
            let manager2 = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                Some(proxy),
                Some(view_ref_pair2.view_ref),
            );
            manager2.scope().on_no_tasks().await;
            assert!(!manager2.is_ownership_active());

            // Case 4: ownership_proxy returns an error (e.g. AccessDenied)
            let (proxy3, mut stream3) =
                endpoints::create_proxy_and_stream::<fuii::InputOwnershipMarker>();
            let (case3_tx, case3_rx) = futures::channel::oneshot::channel();
            let mut case3_tx = Some(case3_tx);
            let _server_task3 = fasync::Task::local(async move {
                if let Some(Ok(fuii::InputOwnershipRequest::GetEvent { responder, .. })) =
                    stream3.next().await
                {
                    responder.send(Err(fuii::InputOwnershipError::AccessDenied)).unwrap();
                    if let Some(tx) = case3_tx.take() {
                        let _ = tx.send(());
                    }
                }
            });

            let view_ref_pair3 = fuchsia_scenic::ViewRefPair::new().expect("create ViewRefPair");
            let manager3 = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                Some(proxy3),
                Some(view_ref_pair3.view_ref),
            );
            case3_rx.await.expect("GetEvent handled by fake server");
            manager3.scope().on_no_tasks().await;
            assert!(!manager3.is_ownership_active());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_ownership_pre_signalled_active() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();

            let event = zx::Event::create();
            // Pre-signal INPUT_CLIENT_OWNED before GetEvent returns
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL,
                )
                .unwrap();

            let (proxy, _get_event_rx, _server_task) = spawn_fake_input_ownership(&event);

            let view_ref_pair = fuchsia_scenic::ViewRefPair::new().expect("create ViewRefPair");
            let manager = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                Some(proxy),
                Some(view_ref_pair.view_ref),
            );

            // Ownership should transition to active because the event was already INPUT_CLIENT_OWNED.
            wait_for_ownership(&manager, true).await;
            assert!(manager.is_ownership_active());
            assert_eq!(manager.resume_generation(), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_ownership_handle_without_wait_pauses_manager() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();

            let event = zx::Event::create();
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL,
                )
                .unwrap();
            // Duplicate event handle without ZX_RIGHT_WAIT.
            let event_without_wait = event
                .duplicate_handle(
                    zx::Rights::TRANSFER | zx::Rights::DUPLICATE | zx::Rights::INSPECT,
                )
                .expect("duplicate event without wait rights");

            let manager = DirectInputManager::new_with_ownership_proxy(
                Arc::downgrade(&kernel),
                None,
                None,
                None,
            );

            // Make ownership active initially
            manager.set_ownership_active(true);
            assert!(manager.is_ownership_active());

            // Run the listener directly with an event handle lacking WAIT rights.
            // On the initial iteration, `current_signals()` cannot inspect signals without
            // ZX_RIGHT_WAIT, returns `Signals::NONE`, evaluates ownership as inactive,
            // and pauses the manager.
            let this = Arc::downgrade(&manager);
            manager.spawner.spawn(async move {
                DirectInputManager::run_ownership_listener(event_without_wait, None, this).await;
            });

            wait_for_ownership(&manager, false).await;
            manager.scope().on_no_tasks().await;
            assert!(!manager.is_ownership_active());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_add_device_unsupported_descriptor_fails() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);

            let (device_proxy, _server_end) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let descriptor =
                fir::DeviceDescriptor { sensor: Some(Default::default()), ..Default::default() };

            let result = manager
                .add_device_with_descriptor(device_proxy, Some("sensor0".to_string()), descriptor)
                .await;
            assert_eq!(result.unwrap_err(), errno!(ENOTSUP));
            assert_eq!(manager.num_devices(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_add_device_skips_conflicting_minor() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let first_minor = crate::DIRECT_INPUT_MINOR_RANGE.start;

            // Occupy `input{first_minor}` in sysfs without registering `(INPUT_MAJOR, first_minor)`
            // in char_devices so `list_minor_devices` does not report `first_minor`.
            let input_class = kernel.device_registry.objects.input_class();
            let _conflicting_device = kernel
                .device_registry
                .add_numberless_device(
                    format!("input{first_minor}").as_str().into(),
                    None,
                    input_class,
                    starnix_core::fs::sysfs::build_device_directory,
                )
                .expect("register conflicting input device");

            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let (device_proxy, _server_end) = endpoints::create_proxy::<fir::InputDeviceMarker>();

            let device_id = manager
                .add_device_with_descriptor(
                    device_proxy,
                    Some("touch0".to_string()),
                    make_test_descriptor(),
                )
                .await
                .expect("add_device_with_descriptor skips conflicting minor");
            let dev = manager.device(device_id).expect("registered device");
            assert_eq!(dev.minor, Some(first_minor + 1));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_runs_off_caller_thread_and_survives_caller_block() {
        spawn_kernel_and_run(async move |current_task| {
            let caller_thread_id = std::thread::current().id();
            let kernel = current_task.kernel().clone();

            struct ThreadRecordingShortcutProcessor {
                thread_tx: std::sync::mpsc::SyncSender<std::thread::ThreadId>,
            }
            impl ButtonShortcutProcessor for ThreadRecordingShortcutProcessor {
                fn process_button_state(
                    &self,
                    _volume_up: bool,
                    _volume_down: bool,
                    _power: bool,
                ) -> bool {
                    let _ = self.thread_tx.try_send(std::thread::current().id());
                    false
                }
                fn trigger_action(self: Arc<Self>) -> BoxFuture<'static, bool> {
                    Box::pin(async { false })
                }
            }

            let (thread_tx, thread_rx) = std::sync::mpsc::sync_channel(1);
            let shortcut_handler = Arc::new(ThreadRecordingShortcutProcessor { thread_tx });

            let manager = DirectInputManager::connect_and_start(
                Arc::downgrade(&kernel),
                Some(shortcut_handler),
                None,
            );
            manager.set_ownership_active(true);
            let registry = InputDeviceRegistry::new(manager.clone());

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_tx, reader_rx) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let (stop_tx, stop_rx) = futures::channel::oneshot::channel::<()>();

            // Host the mock InputDevice server on an independent thread so blocking the
            // caller thread's LocalExecutor does not block the mock driver.
            let driver_thread = std::thread::spawn(move || {
                let mut exec = fasync::LocalExecutor::default();
                exec.run_singlethreaded(async move {
                    let mut stream = device_server.into_stream();
                    let mut reader_tx = Some(reader_tx);
                    let mut stop_rx = stop_rx.fuse();
                    loop {
                        futures::select! {
                            req = stream.next() => {
                                match req {
                                    Some(Ok(fir::InputDeviceRequest::GetDescriptor { responder })) => {
                                        responder.send(&make_test_descriptor()).unwrap();
                                    }
                                    Some(Ok(fir::InputDeviceRequest::GetInputReportsReaderV2 {
                                        reader,
                                        responder,
                                        ..
                                    })) => {
                                        if let Some(tx) = reader_tx.take() {
                                            let _ = tx.send(reader);
                                        }
                                        responder.send(16).unwrap();
                                    }
                                    Some(Ok(_)) => {}
                                    _ => break,
                                }
                            }
                            _ = stop_rx => break,
                        }
                    }
                });
            });

            let device_id = registry.register_device(device_client).await.unwrap();
            let file_handle = manager
                .device(device_id)
                .expect("device added")
                .input_device
                .as_ref()
                .expect("input_device")
                .open_test(&current_task)
                .expect("open input device");

            let waiter = Waiter::new();
            file_handle.wait_async(&current_task, &waiter, FdEvents::POLLIN, EventHandler::None);

            let reader_server = reader_rx.await.unwrap();
            let (_, reader_control) = reader_server.into_stream_and_control_handle();

            let report = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(321),
                        position_y: Some(654),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                consumer_control: Some(fir::ConsumerControlInputReport {
                    pressed_buttons: Some(vec![]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![report], 1).expect("send report");

            // Synchronously block the caller thread's LocalExecutor without awaiting.
            // If DirectInputManager runs on the caller thread, this starves report delivery
            // and times out.
            waiter
                .wait_until(
                    &current_task,
                    zx::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(2)),
                )
                .expect("DirectInputManager kthread must process report while caller is blocked");

            let processor_thread_id = thread_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("process_input_report must run on kthread");
            assert_ne!(
                processor_thread_id, caller_thread_id,
                "DirectInputManager report processing must run off the caller thread"
            );

            let received_events = read_uapi_events(&file_handle, &current_task);
            assert!(received_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_POSITION_X as u16
                    && e.value == 321
            }));
            assert!(received_events.iter().any(|e| {
                e.type_ == starnix_uapi::EV_ABS as u16
                    && e.code == starnix_uapi::ABS_MT_POSITION_Y as u16
                    && e.value == 654
            }));

            drop(reader_control);
            drop(registry);
            drop(manager);
            let _ = stop_tx.send(());
            driver_thread.join().expect("join driver thread");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_direct_input_ownership_runs_on_kthread_while_caller_blocked() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let event = zx::Event::create();
            event
                .signal(
                    zx::Signals::NONE,
                    DISPLAY_PLATFORM_OWNED_SIGNAL | INPUT_CLIENT_OWNED_SIGNAL,
                )
                .unwrap();
            let server_event = event.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

            let (ownership_client, ownership_server) =
                endpoints::create_endpoints::<fuii::InputOwnershipMarker>();
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
            let (stop_tx, stop_rx) = futures::channel::oneshot::channel::<()>();

            let ownership_thread = std::thread::spawn(move || {
                let mut exec = fasync::LocalExecutor::default();
                exec.run_singlethreaded(async move {
                    let mut stream = ownership_server.into_stream();
                    let mut stop_rx = stop_rx.fuse();
                    loop {
                        futures::select! {
                            req = stream.next() => {
                                match req {
                                    Some(Ok(fuii::InputOwnershipRequest::GetEvent {
                                        responder,
                                        ..
                                    })) => {
                                        let ev = server_event
                                            .duplicate_handle(
                                                zx::Rights::TRANSFER
                                                    | zx::Rights::DUPLICATE
                                                    | zx::Rights::WAIT
                                                    | zx::Rights::INSPECT,
                                            )
                                            .expect("duplicate event");
                                        responder.send(Ok(ev)).expect("send GetEvent response");
                                        let _ = done_tx.send(());
                                    }
                                    _ => break,
                                }
                            }
                            _ = stop_rx => break,
                        }
                    }
                });
            });

            let view_ref_pair = fuchsia_scenic::ViewRefPair::new().expect("create ViewRefPair");
            let manager = DirectInputManager::connect_and_start_with_client_end(
                Arc::downgrade(&kernel),
                None,
                Some(ownership_client),
                Some(view_ref_pair.view_ref),
            );

            // Synchronously block the caller thread's LocalExecutor; ownership activation must
            // complete on the kthread without polling the caller's executor.
            done_rx.recv_timeout(std::time::Duration::from_secs(2)).expect("GetEvent handled");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !manager.is_ownership_active() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "DirectInputManager ownership listener did not activate off caller thread"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(manager.resume_generation(), 1);

            drop(manager);
            let _ = stop_tx.send(());
            ownership_thread.join().expect("join ownership thread");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_add_device_client_end_cancels_on_drop() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager =
                DirectInputManager::connect_and_start(Arc::downgrade(&kernel), None, None);

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (desc_req_tx, desc_req_rx) = futures::channel::oneshot::channel::<()>();
            let (closed_tx, closed_rx) = futures::channel::oneshot::channel::<()>();

            let _server_task = fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                let mut desc_req_tx = Some(desc_req_tx);
                let mut _held_responder = None;
                while let Some(req) = stream.next().await {
                    if let Ok(fir::InputDeviceRequest::GetDescriptor { responder }) = req {
                        // Hold the responder so `add_device` stays suspended in `get_descriptor`.
                        _held_responder = Some(responder);
                        if let Some(tx) = desc_req_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                }
                let _ = closed_tx.send(());
            });

            {
                let add_fut = manager.add_device_client_end(device_client, None).fuse();
                let mut add_fut = std::pin::pin!(add_fut);
                let mut desc_req_rx = desc_req_rx.fuse();
                futures::select! {
                    res = add_fut => {
                        panic!("add_device_client_end unexpectedly resolved: {:?}", res);
                    }
                    _ = desc_req_rx => {}
                }
            }

            closed_rx.await.expect("server must observe peer closed after future drop");
            assert_eq!(manager.num_devices(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_shared_source_devices_direct_refcounting() {
        let shared = Arc::new(SharedSourceDevices::default());
        const SOURCE_ID: u32 = 42;

        let lease1 = shared.acquire_for_direct(SOURCE_ID);
        assert!(shared.contains(SOURCE_ID));
        assert_eq!(shared.len(), 1);
        assert_eq!(shared.direct_count(SOURCE_ID), 1);
        assert!(!shared.relay_active(SOURCE_ID));

        let lease2 = shared.acquire_for_direct(SOURCE_ID);
        assert!(Arc::ptr_eq(lease1.open_files(), lease2.open_files()));
        assert_eq!(shared.len(), 1);
        assert_eq!(shared.direct_count(SOURCE_ID), 2);

        let lease3 = shared.acquire_for_direct(SOURCE_ID);
        assert!(Arc::ptr_eq(lease1.open_files(), lease3.open_files()));
        assert_eq!(shared.direct_count(SOURCE_ID), 3);

        drop(lease3);
        assert!(shared.contains(SOURCE_ID));
        assert_eq!(shared.direct_count(SOURCE_ID), 2);

        drop(lease2);
        assert!(shared.contains(SOURCE_ID));
        assert_eq!(shared.direct_count(SOURCE_ID), 1);

        // With relay also active, dropping the last direct lease keeps the entry alive.
        let relay_lease = shared.acquire_for_relay(SOURCE_ID);
        assert!(Arc::ptr_eq(lease1.open_files(), relay_lease.open_files()));
        assert!(shared.relay_active(SOURCE_ID));
        assert_eq!(shared.direct_count(SOURCE_ID), 1);

        drop(lease1);
        assert!(shared.contains(SOURCE_ID));
        assert_eq!(shared.direct_count(SOURCE_ID), 0);
        assert!(shared.relay_active(SOURCE_ID));

        // Dropping the relay lease removes the entry now that direct_count == 0 and !relay_active.
        drop(relay_lease);
        assert!(!shared.contains(SOURCE_ID));
        assert_eq!(shared.len(), 0);
    }

    #[::fuchsia::test]
    fn test_shared_source_devices_interleavings() {
        let shared = Arc::new(SharedSourceDevices::default());

        // Interleaving 1: relay acquires first, multiple direct acquire, relay drops first.
        const ID_1: u32 = 10;
        let relay_lease = shared.acquire_for_relay(ID_1);
        let direct_lease_a = shared.acquire_for_direct(ID_1);
        let direct_lease_b = shared.acquire_for_direct(ID_1);
        assert!(Arc::ptr_eq(relay_lease.open_files(), direct_lease_a.open_files()));
        assert!(Arc::ptr_eq(relay_lease.open_files(), direct_lease_b.open_files()));
        assert!(shared.relay_active(ID_1));
        assert_eq!(shared.direct_count(ID_1), 2);

        drop(relay_lease);
        assert!(shared.contains(ID_1));
        assert!(!shared.relay_active(ID_1));
        assert_eq!(shared.direct_count(ID_1), 2);

        drop(direct_lease_a);
        assert!(shared.contains(ID_1));
        assert_eq!(shared.direct_count(ID_1), 1);

        drop(direct_lease_b);
        assert!(!shared.contains(ID_1));
        assert_eq!(shared.len(), 0);

        // Interleaving 2: direct acquires first, relay acquires twice (idempotent flag), direct drops first.
        const ID_2: u32 = 20;
        let d_lease = shared.acquire_for_direct(ID_2);
        let r_lease_1 = shared.acquire_for_relay(ID_2);
        let r_lease_2 = shared.acquire_for_relay(ID_2);
        assert!(Arc::ptr_eq(d_lease.open_files(), r_lease_1.open_files()));
        assert!(Arc::ptr_eq(d_lease.open_files(), r_lease_2.open_files()));
        assert!(shared.relay_active(ID_2));
        assert_eq!(shared.direct_count(ID_2), 1);

        drop(d_lease);
        assert!(shared.contains(ID_2));
        assert_eq!(shared.direct_count(ID_2), 0);
        assert!(shared.relay_active(ID_2));

        drop(r_lease_1);
        drop(r_lease_2);
        assert!(!shared.contains(ID_2));
        assert_eq!(shared.len(), 0);
    }

    #[::fuchsia::test]
    async fn test_direct_input_manager_drop_releases_shared_source_devices() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            let shared = manager.shared_source_devices();

            const SOURCE_DIRECT_ONLY: u32 = 101;
            const SOURCE_SHARED_WITH_RELAY: u32 = 102;

            // Keep server ends alive so devices remain active until `DirectInputManager` drops.
            let (proxy1, _server1) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let (proxy2, _server2) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let (proxy3, _server3) = endpoints::create_proxy::<fir::InputDeviceMarker>();

            manager
                .add_device_with_descriptor_and_options(
                    proxy1,
                    make_test_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_DIRECT_ONLY),
                        ..Default::default()
                    },
                )
                .await
                .expect("add first direct device for SOURCE_DIRECT_ONLY");
            manager
                .add_device_with_descriptor_and_options(
                    proxy2,
                    make_test_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_DIRECT_ONLY),
                        ..Default::default()
                    },
                )
                .await
                .expect("add second direct device for SOURCE_DIRECT_ONLY");

            let relay_lease = shared.acquire_for_relay(SOURCE_SHARED_WITH_RELAY);
            manager
                .add_device_with_descriptor_and_options(
                    proxy3,
                    make_test_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_SHARED_WITH_RELAY),
                        ..Default::default()
                    },
                )
                .await
                .expect("add direct device for SOURCE_SHARED_WITH_RELAY");

            assert_eq!(manager.num_devices(), 3);
            assert_eq!(shared.direct_count(SOURCE_DIRECT_ONLY), 2);
            assert!(!shared.relay_active(SOURCE_DIRECT_ONLY));
            assert_eq!(shared.direct_count(SOURCE_SHARED_WITH_RELAY), 1);
            assert!(shared.relay_active(SOURCE_SHARED_WITH_RELAY));

            // Drop `DirectInputManager` while all correlated devices are still active.
            drop(manager);

            assert!(!shared.contains(SOURCE_DIRECT_ONLY));
            assert!(shared.contains(SOURCE_SHARED_WITH_RELAY));
            assert_eq!(shared.direct_count(SOURCE_SHARED_WITH_RELAY), 0);
            assert!(shared.relay_active(SOURCE_SHARED_WITH_RELAY));

            drop(relay_lease);
            assert!(!shared.contains(SOURCE_SHARED_WITH_RELAY));
            assert_eq!(shared.len(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_pause_keeps_ownership_active_until_releases_queued() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);

            const SOURCE_ID: u32 = 700;
            let relay_lease = manager.shared_source_devices().acquire_for_relay(SOURCE_ID);

            let (proxy, _server) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let device_id = manager
                .add_device_with_descriptor_and_options(
                    proxy,
                    make_test_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_ID),
                        ..Default::default()
                    },
                )
                .await
                .expect("add touch device");
            let dev = manager.device(device_id).expect("device must be registered");

            // Press a touch contact so `pause()` has release events to queue.
            let touch_down = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(100),
                        position_y: Some(200),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let events = dev.converter.lock().handle_report(&touch_down);
            assert!(!events.is_empty());

            let (probe_tx, probe_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let (result_tx, result_rx) = std::sync::mpsc::sync_channel::<bool>(1);
            let helper = std::thread::spawn(move || {
                probe_rx.recv().expect("receive probe signal from on_dispatch_hook");
                // Use a no-op dispatch closure so `InputEventRelayOpenedFilesLock` is not
                // re-acquired while `on_dispatch_hook` already holds it.
                let dispatched = relay_lease.sync_and_dispatch_if_relay_active(1, |_| {}, || {});
                result_tx.send(dispatched).expect("send probe result");
                relay_lease
            });

            let observed_during_release: Arc<starnix_sync::Mutex<Vec<(bool, bool, usize)>>> =
                Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let observed_clone = observed_during_release.clone();
            let manager_weak = Arc::downgrade(&manager);
            dev.open_files.lock().set_on_dispatch_hook(move |dispatched| {
                let has_lift = dispatched.iter().any(|e| {
                    e.type_ == uapi::EV_ABS as u16
                        && e.code == uapi::ABS_MT_TRACKING_ID as u16
                        && e.value == -1
                });
                if has_lift {
                    let active = manager_weak.upgrade().is_some_and(|m| m.is_ownership_active());
                    probe_tx.send(()).expect("signal helper thread");
                    let relay_dispatched = result_rx.recv().expect("receive relay probe result");
                    observed_clone.lock().push((active, relay_dispatched, dispatched.len()));
                }
            });

            manager.pause();

            let relay_lease = helper.join().expect("helper thread must finish");
            assert!(!manager.is_ownership_active());
            assert!(
                relay_lease.sync_and_dispatch_if_relay_active(1, |_| {}, || {}),
                "direct_ownership_active must be cleared after pause() finishes"
            );
            let recorded = observed_during_release.lock();
            assert_eq!(recorded.len(), 1);
            assert!(
                recorded[0].0,
                "ownership_active must remain true while direct releases are queued"
            );
            assert!(
                !recorded[0].1,
                "direct_ownership_active must remain true while direct releases are queued"
            );
            assert!(recorded[0].2 > 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_correlated_device_suppresses_unadvertised_axes_and_capabilities() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);

            const SOURCE_ID: u32 = 202;
            let composite_descriptor = fir::DeviceDescriptor {
                device_information: Some(fir::DeviceInformation {
                    vendor_id: Some(0x18d1),
                    product_id: Some(0xabcd),
                    version: Some(1),
                    product_name: Some("Correlated Composite Touch".to_string()),
                    ..Default::default()
                }),
                touch: Some(fir::TouchDescriptor {
                    input: Some(fir::TouchInputDescriptor {
                        contacts: Some(vec![fir::ContactInputDescriptor {
                            position_x: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 1000 },
                                unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                            }),
                            position_y: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 2000 },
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

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, reader_receiver) =
                futures::channel::oneshot::channel::<ServerEnd<fir::InputReportsReaderV2Marker>>();
            let mut reader_sender_opt = Some(reader_sender);
            let _server_task = fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            responder.send(&composite_descriptor).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            if let Some(s) = reader_sender_opt.take() {
                                let _ = s.send(reader);
                            }
                            responder.send(1).unwrap();
                        }
                        _ => {}
                    }
                }
            });

            let shared = manager.shared_source_devices();
            let _relay_lease = shared.acquire_for_relay(SOURCE_ID);

            let device_id = manager
                .add_device_with_options(
                    device_client.into_proxy(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_ID),
                        ..Default::default()
                    },
                )
                .await
                .expect("register correlated composite device");
            let dev = manager.device(device_id).expect("device must be registered");
            assert_eq!(
                dev.converter.lock().touch.max_slots(),
                starnix_modules_input_report_event_conversion::RELAY_MAX_TOUCH_SLOTS
            );

            let dispatched_events: Arc<starnix_sync::Mutex<Vec<uapi::input_event>>> =
                Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let dispatched_clone = dispatched_events.clone();
            dev.open_files.lock().set_on_dispatch_hook(move |events| {
                dispatched_clone.lock().extend_from_slice(events);
            });

            let reader_server = reader_receiver.await.unwrap();
            let (mut reader_stream, reader_control) =
                reader_server.into_stream_and_control_handle();

            // Send up to FIDL TOUCH_MAX_CONTACTS (10) contacts with pressure/width/height +
            // mouse + keyboard fields.
            let contacts = (1..=10)
                .map(|id| fir::ContactInputReport {
                    contact_id: Some(id),
                    position_x: Some(id as i64 * 10),
                    position_y: Some(id as i64 * 20),
                    pressure: Some(50),
                    contact_width: Some(30),
                    contact_height: Some(40),
                    ..Default::default()
                })
                .collect();
            let report = fir::InputReport {
                event_time: Some(100_000_000),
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
            reader_control.send_on_input_reports(vec![report], 1).expect("send report");

            // Wait for reader to acknowledge the batch.
            while let Some(Ok(req)) = reader_stream.next().await {
                if matches!(req, fir::InputReportsReaderV2Request::AcknowledgeReports { .. }) {
                    break;
                }
            }

            let events = dispatched_events.lock().clone();
            assert!(!events.is_empty());
            assert!(events.iter().any(|e| {
                e.type_ == uapi::EV_ABS as u16 && e.code == uapi::ABS_MT_POSITION_X as u16
            }));
            assert!(events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 1
            }));
            // Optional MT axes must be suppressed.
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
            // Secondary mouse/keyboard capabilities must be suppressed.
            assert!(!events.iter().any(|e| e.type_ == uapi::EV_REL as u16));
            assert!(!events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16
                    && matches!(e.code as u32, uapi::KEY_A | uapi::BTN_LEFT)
            }));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_flush_device_releases_lifts_touch_contacts_and_touch_buttons_on_pause_and_drop() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);

            let make_touch_with_palm_descriptor = || fir::DeviceDescriptor {
                touch: Some(fir::TouchDescriptor {
                    input: Some(fir::TouchInputDescriptor {
                        contacts: Some(vec![fir::ContactInputDescriptor {
                            position_x: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 1000 },
                                unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                            }),
                            position_y: Some(fir::Axis {
                                range: fir::Range { min: 0, max: 2000 },
                                unit: fir::Unit { type_: fir::UnitType::Meters, exponent: -3 },
                            }),
                            ..Default::default()
                        }]),
                        max_contacts: Some(10),
                        touch_type: Some(fir::TouchType::Touchscreen),
                        buttons: Some(vec![fir::TouchButton::Palm]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let touch_and_palm_down = fir::InputReport {
                event_time: Some(100_000_000),
                touch: Some(fir::TouchInputReport {
                    contacts: Some(vec![fir::ContactInputReport {
                        contact_id: Some(1),
                        position_x: Some(100),
                        position_y: Some(200),
                        ..Default::default()
                    }]),
                    pressed_buttons: Some(vec![fir::TouchButton::Palm]),
                    ..Default::default()
                }),
                ..Default::default()
            };

            // 1. Verify `pause()` releases both the active touch contact and `TouchButton::Palm`.
            const SOURCE_ID_PAUSE: u32 = 701;
            let (proxy1, _server1) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let dev1_id = manager
                .add_device_with_descriptor_and_options(
                    proxy1,
                    make_touch_with_palm_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_ID_PAUSE),
                        ..Default::default()
                    },
                )
                .await
                .expect("add correlated touch device for pause test");
            let dev1 = manager.device(dev1_id).expect("dev1 must exist");

            let down_events = dev1.converter.lock().handle_report(&touch_and_palm_down);
            assert!(down_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 1
            }));
            assert!(down_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_SLEEP as u16 && e.value == 1
            }));

            let pause_dispatched: Arc<starnix_sync::Mutex<Vec<uapi::input_event>>> =
                Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let pause_dispatched_clone = pause_dispatched.clone();
            dev1.open_files.lock().set_on_dispatch_hook(move |events| {
                pause_dispatched_clone.lock().extend_from_slice(events);
            });

            manager.pause();

            let pause_events = pause_dispatched.lock().clone();
            assert!(
                pause_events.iter().any(|e| {
                    e.type_ == uapi::EV_ABS as u16
                        && e.code == uapi::ABS_MT_TRACKING_ID as u16
                        && e.value == -1
                }),
                "pause() must emit ABS_MT_TRACKING_ID = -1"
            );
            assert!(
                pause_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::BTN_TOUCH as u16
                        && e.value == 0
                }),
                "pause() must emit BTN_TOUCH = 0"
            );
            assert!(
                pause_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::KEY_SLEEP as u16
                        && e.value == 0
                }),
                "pause() must emit KEY_SLEEP = 0"
            );

            // 2. Verify `Drop` releases both the active touch contact and `TouchButton::Palm`
            // on a correlated device whose shared `OpenedFiles` outlives `DirectInputManager`.
            manager.resume();
            const SOURCE_ID_DROP: u32 = 702;
            let _relay_lease = manager.shared_source_devices().acquire_for_relay(SOURCE_ID_DROP);
            let (proxy2, _server2) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let dev2_id = manager
                .add_device_with_descriptor_and_options(
                    proxy2,
                    make_touch_with_palm_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_ID_DROP),
                        ..Default::default()
                    },
                )
                .await
                .expect("add correlated touch device for drop test");
            let dev2 = manager.device(dev2_id).expect("dev2 must exist");
            let drop_down_events = dev2.converter.lock().handle_report(&touch_and_palm_down);
            assert!(!drop_down_events.is_empty());

            let drop_dispatched: Arc<starnix_sync::Mutex<Vec<uapi::input_event>>> =
                Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let drop_dispatched_clone = drop_dispatched.clone();
            dev2.open_files.lock().set_on_dispatch_hook(move |events| {
                drop_dispatched_clone.lock().extend_from_slice(events);
            });
            drop(dev2);
            drop(manager);

            let drop_events = drop_dispatched.lock().clone();
            assert!(
                drop_events.iter().any(|e| {
                    e.type_ == uapi::EV_ABS as u16
                        && e.code == uapi::ABS_MT_TRACKING_ID as u16
                        && e.value == -1
                }),
                "Drop must emit ABS_MT_TRACKING_ID = -1"
            );
            assert!(
                drop_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::BTN_TOUCH as u16
                        && e.value == 0
                }),
                "Drop must emit BTN_TOUCH = 0"
            );
            assert!(
                drop_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::KEY_SLEEP as u16
                        && e.value == 0
                }),
                "Drop must emit KEY_SLEEP = 0"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_flush_device_releases_consumer_control_buttons_on_pause_and_drop() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            manager.set_ownership_active(true);

            let make_consumer_control_descriptor = || fir::DeviceDescriptor {
                consumer_control: Some(fir::ConsumerControlDescriptor {
                    input: Some(fir::ConsumerControlInputDescriptor {
                        buttons: Some(vec![
                            fir::ConsumerControlButton::VolumeUp,
                            fir::ConsumerControlButton::Power,
                        ]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let buttons_down = fir::InputReport {
                event_time: Some(100_000_000),
                consumer_control: Some(fir::ConsumerControlInputReport {
                    pressed_buttons: Some(vec![
                        fir::ConsumerControlButton::VolumeUp,
                        fir::ConsumerControlButton::Power,
                    ]),
                    ..Default::default()
                }),
                ..Default::default()
            };

            // 1. Verify `pause()` releases held `ConsumerControl` buttons.
            const SOURCE_ID_PAUSE: u32 = 703;
            let (proxy1, _server1) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let dev1_id = manager
                .add_device_with_descriptor_and_options(
                    proxy1,
                    make_consumer_control_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_ID_PAUSE),
                        ..Default::default()
                    },
                )
                .await
                .expect("add correlated consumer_control device for pause test");
            let dev1 = manager.device(dev1_id).expect("dev1 must exist");

            let down_events = dev1.converter.lock().handle_report(&buttons_down);
            assert!(down_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16
                    && e.code == uapi::KEY_VOLUMEUP as u16
                    && e.value == 1
            }));
            assert!(down_events.iter().any(|e| {
                e.type_ == uapi::EV_KEY as u16 && e.code == uapi::KEY_POWER as u16 && e.value == 1
            }));

            let pause_dispatched: Arc<starnix_sync::Mutex<Vec<uapi::input_event>>> =
                Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let pause_dispatched_clone = pause_dispatched.clone();
            dev1.open_files.lock().set_on_dispatch_hook(move |events| {
                pause_dispatched_clone.lock().extend_from_slice(events);
            });

            manager.pause();

            let pause_events = pause_dispatched.lock().clone();
            assert!(
                pause_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::KEY_VOLUMEUP as u16
                        && e.value == 0
                }),
                "pause() must emit KEY_VOLUMEUP = 0"
            );
            assert!(
                pause_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::KEY_POWER as u16
                        && e.value == 0
                }),
                "pause() must emit KEY_POWER = 0"
            );

            // 2. Verify `Drop` releases held `ConsumerControl` buttons on a correlated device
            // whose shared `OpenedFiles` outlives `DirectInputManager`.
            manager.resume();
            const SOURCE_ID_DROP: u32 = 704;
            let _relay_lease = manager.shared_source_devices().acquire_for_relay(SOURCE_ID_DROP);
            let (proxy2, _server2) = endpoints::create_proxy::<fir::InputDeviceMarker>();
            let dev2_id = manager
                .add_device_with_descriptor_and_options(
                    proxy2,
                    make_consumer_control_descriptor(),
                    DirectInputDeviceOptions {
                        source_device_id: Some(SOURCE_ID_DROP),
                        ..Default::default()
                    },
                )
                .await
                .expect("add correlated consumer_control device for drop test");
            let dev2 = manager.device(dev2_id).expect("dev2 must exist");
            let drop_down_events = dev2.converter.lock().handle_report(&buttons_down);
            assert!(!drop_down_events.is_empty());

            let drop_dispatched: Arc<starnix_sync::Mutex<Vec<uapi::input_event>>> =
                Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let drop_dispatched_clone = drop_dispatched.clone();
            dev2.open_files.lock().set_on_dispatch_hook(move |events| {
                drop_dispatched_clone.lock().extend_from_slice(events);
            });
            drop(dev2);
            drop(manager);

            let drop_events = drop_dispatched.lock().clone();
            assert!(
                drop_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::KEY_VOLUMEUP as u16
                        && e.value == 0
                }),
                "Drop must emit KEY_VOLUMEUP = 0"
            );
            assert!(
                drop_events.iter().any(|e| {
                    e.type_ == uapi::EV_KEY as u16
                        && e.code == uapi::KEY_POWER as u16
                        && e.value == 0
                }),
                "Drop must emit KEY_POWER = 0"
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_sync_and_dispatch_rejects_stale_generation_after_pause() {
        let shared = Arc::new(SharedSourceDevices::new_with_ownership(false));
        const SOURCE_ID: u32 = 705;
        let relay_lease = shared.acquire_for_relay(SOURCE_ID);

        // Simulate `start_relays()` sampling `expected_generation = 0`, followed by both
        // `resume()` (`generation = 1`) and `pause()` (`direct_ownership_active = false`)
        // before `sync_and_dispatch_if_relay_active` acquires `shared.inner`.
        shared.begin_direct_ownership_and_flush_releases(1);
        shared.set_direct_ownership_active(false);

        let dispatched_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_clone = dispatched_count.clone();
        assert!(
            !relay_lease.sync_and_dispatch_if_relay_active(
                0,
                |state| {
                    state.touch_slots.insert(0);
                },
                move || {
                    count_clone.fetch_add(1, Ordering::Relaxed);
                },
            ),
            "stale expected_generation = 0 must be rejected after resume()+pause() cycle"
        );
        assert_eq!(dispatched_count.load(Ordering::Relaxed), 0);
        assert!(shared.relay_state(SOURCE_ID).unwrap().is_empty());

        let count_clone = dispatched_count.clone();
        assert!(
            relay_lease.sync_and_dispatch_if_relay_active(
                1,
                |state| {
                    state.touch_slots.insert(0);
                },
                move || {
                    count_clone.fetch_add(1, Ordering::Relaxed);
                },
            ),
            "current expected_generation = 1 must succeed once direct ownership is inactive"
        );
        assert_eq!(dispatched_count.load(Ordering::Relaxed), 1);
        assert!(shared.relay_state(SOURCE_ID).unwrap().touch_slots.contains(&0));
    }

    #[::fuchsia::test]
    async fn test_switches_reported_while_paused() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel().clone();
            // No ownership event: direct input stays paused.
            let manager = DirectInputManager::new(Arc::downgrade(&kernel), None, None);
            assert!(!manager.is_ownership_active());
            let mut _tasks = Vec::new();

            let (device_client, device_server) =
                endpoints::create_endpoints::<fir::InputDeviceMarker>();
            let (reader_sender, mut reader_receiver) =
                futures::channel::mpsc::unbounded::<ServerEnd<fir::InputReportsReaderV2Marker>>();

            _tasks.push(fasync::Task::local(async move {
                let mut stream = device_server.into_stream();
                while let Some(request) = stream.next().await {
                    match request.unwrap() {
                        fir::InputDeviceRequest::GetDescriptor { responder } => {
                            let mut descriptor = make_consumer_control_descriptor();
                            descriptor
                                .consumer_control
                                .as_mut()
                                .and_then(|cc| cc.input.as_mut())
                                .and_then(|input| input.buttons.as_mut())
                                .unwrap()
                                .push(fir::ConsumerControlButton::Lid);
                            responder.send(&descriptor).unwrap();
                        }
                        fir::InputDeviceRequest::GetInputReportsReaderV2 {
                            reader,
                            responder,
                            ..
                        } => {
                            let _ = reader_sender.unbounded_send(reader);
                            responder.send(MAX_UNACKNOWLEDGED_REPORTS_LIMIT).unwrap();
                        }
                        _ => {}
                    }
                }
            }));

            let device_proxy = device_client.into_proxy();
            let device_id =
                manager.add_device(device_proxy, Some("buttons0".to_string())).await.unwrap();
            let dev = manager.device(device_id).expect("device added");
            assert!(dev.has_switches);
            let input_device = dev.input_device.as_ref().expect("standalone input device");
            let file_handle = input_device.open_test(&current_task).expect("open input device");

            // The reader runs even though direct input is paused.
            let reader_server = reader_receiver.next().await.unwrap();
            let (_, reader_control) = reader_server.into_stream_and_control_handle();

            // Close the lid while pressing power: only the lid is reported, as power reaches
            // Starnix through the UI pipeline while paused.
            let report = fir::InputReport {
                event_time: Some(100_000_000),
                consumer_control: Some(fir::ConsumerControlInputReport {
                    pressed_buttons: Some(vec![
                        fir::ConsumerControlButton::Lid,
                        fir::ConsumerControlButton::Power,
                    ]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            reader_control.send_on_input_reports(vec![report], 1).expect("send report");

            let mut events = Vec::new();
            for _ in 0..100 {
                events = read_uapi_events(&file_handle, &current_task);
                if !events.is_empty() {
                    break;
                }
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(5),
                ))
                .await;
            }
            let summary: Vec<_> = events.iter().map(|e| (e.type_, e.code, e.value)).collect();
            assert_eq!(
                summary,
                vec![
                    (starnix_uapi::EV_SW as u16, starnix_uapi::SW_LID as u16, 1),
                    (starnix_uapi::EV_SYN as u16, starnix_uapi::SYN_REPORT as u16, 0),
                ]
            );

            // Losing ownership again keeps the reader of a device with switches.
            manager.resume();
            manager.pause();
            assert!(manager.state.lock().abort_handles.contains_key(&device_id));
        })
        .await;
    }
}
