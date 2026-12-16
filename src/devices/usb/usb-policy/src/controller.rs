// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use futures::StreamExt;

use async_utils::hanging_get::client::HangingGetStream;

use fidl_fuchsia_hardware_usb_connector::DataRole;
use fidl_fuchsia_hardware_usb_policy as fpolicy;
use fidl_fuchsia_usb_policy as usb_policy;
use fpolicy::{ControllerProxy, DeviceState};

use fuchsia_async::{MonotonicInstant, Timer};
use futures::channel::mpsc as fmpsc;
use zx::MonotonicDuration;

use fuchsia_inspect::{
    BoolProperty, IntProperty, Node, NumericProperty, Property, StringProperty, UintProperty,
};
use fuchsia_inspect_contrib::inspect_log;
use fuchsia_inspect_contrib::nodes::BoundedListNode;
use futures::channel::oneshot;
use log::{error, info, warn};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const HISTORY_CAPACITY: usize = 50;
const MAX_ROLE_PORTS: usize = usb_policy::MAX_PORTS as usize;
pub const LEGACY_SINGLE_WATCHER_ID: u64 = 0;

/// Snapshot of an active USB port's role reported by a `RoleWatcher`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRolePort {
    pub port_id: Option<String>,
    pub data_role: DataRole,
    pub fixed_role: bool,
}

#[derive(Debug)]
struct InspectHistory<T> {
    history: Option<BoundedListNode>,
    last_recorded: Option<T>,
}

#[derive(Debug)]
struct ActivePortSlot {
    watcher_id: u64,
    data_role: DataRole,
    fixed_role: bool,
    cancel_tx: Option<oneshot::Sender<()>>,
    inspect_prop: Option<StringProperty>,
}

#[derive(Debug)]
struct RoleInspectState {
    history: InspectHistory<DataRole>,
    ports_node: Option<Node>,
    active_ports: BTreeMap<Option<String>, ActivePortSlot>,
}

fn device_state_to_str(state: DeviceState) -> &'static str {
    match state {
        DeviceState::NotAttached => "NotAttached",
        DeviceState::Attached => "Attached",
        DeviceState::Powered => "Powered",
        DeviceState::Default => "Default",
        DeviceState::Address => "Address",
        DeviceState::Configured => "Configured",
        DeviceState::Suspended => "Suspended",
        _ => "Unknown",
    }
}

fn data_role_to_str(role: DataRole) -> &'static str {
    match role {
        DataRole::None => "None",
        DataRole::Device => "Device",
        DataRole::Host => "Host",
        _ => "Unknown",
    }
}

#[derive(Debug)]
struct RoleTransitionCounters {
    _node: Node,
    none: UintProperty,
    device: UintProperty,
    host: UintProperty,
    unknown: UintProperty,
}

impl RoleTransitionCounters {
    fn new(parent: &Node) -> Self {
        let node = parent.create_child("role_transition_counts");
        Self {
            none: node.create_uint("none", 0),
            device: node.create_uint("device", 0),
            host: node.create_uint("host", 0),
            unknown: node.create_uint("unknown", 0),
            _node: node,
        }
    }

    fn record(&self, role: DataRole) {
        let counter = match role {
            DataRole::None => &self.none,
            DataRole::Device => &self.device,
            DataRole::Host => &self.host,
            _ => &self.unknown,
        };
        counter.add(1);
    }
}

#[derive(Debug)]
struct StateTransitionCounters {
    _node: Node,
    not_attached: UintProperty,
    attached: UintProperty,
    powered: UintProperty,
    default: UintProperty,
    address: UintProperty,
    configured: UintProperty,
    suspended: UintProperty,
    unknown: UintProperty,
}

impl StateTransitionCounters {
    fn new(parent: &Node) -> Self {
        let node = parent.create_child("state_transition_counts");
        Self {
            not_attached: node.create_uint("not_attached", 0),
            attached: node.create_uint("attached", 0),
            powered: node.create_uint("powered", 0),
            default: node.create_uint("default", 0),
            address: node.create_uint("address", 0),
            configured: node.create_uint("configured", 0),
            suspended: node.create_uint("suspended", 0),
            unknown: node.create_uint("unknown", 0),
            _node: node,
        }
    }

    fn record(&self, state: DeviceState) {
        let counter = match state {
            DeviceState::NotAttached => &self.not_attached,
            DeviceState::Attached => &self.attached,
            DeviceState::Powered => &self.powered,
            DeviceState::Default => &self.default,
            DeviceState::Address => &self.address,
            DeviceState::Configured => &self.configured,
            DeviceState::Suspended => &self.suspended,
            _ => &self.unknown,
        };
        counter.add(1);
    }
}

#[derive(Debug)]
struct PolicyInspectInner {
    node: Node,
    current_usb_state: StringProperty,
    current_role: StringProperty,
    state_counts: StateTransitionCounters,
    role_counts: RoleTransitionCounters,
    history: Mutex<InspectHistory<UsbState>>,
    role_state: Mutex<RoleInspectState>,
    cable_disconnected: BoolProperty,
    disconnect_cable_count: UintProperty,
    connect_cable_count: UintProperty,
    cable_op_error_count: UintProperty,
    pending_reconnect_alarms_count: UintProperty,
    next_reconnect_deadline_boot_ns: IntProperty,
    wake_alarm_fired_count: UintProperty,
    wake_alarm_cancelled_count: UintProperty,
    wake_alarm_error_count: UintProperty,
}

/// Shared, thread-safe handle to the component's `policy_state` Inspect node, including its
/// lazily created `usb_state_history`, `role_history`, and multi-port `ports` children.
///
/// Both history child nodes are created lazily on their first recorded entry so startup without a
/// bound controller or role provider does not publish empty history nodes. Seeding an initial
/// `NotAttached` state (or initial `DataRole::None` idle boot seed) logs entry `"0"` in history
/// without incrementing `state_transition_counts.not_attached` (or `role_transition_counts.none`).
/// `role_transition_counts` and `role_history` count observed role transitions (intermediate
/// transitions may be coalesced by `RoleWatcher`). `current_role` is `"Unavailable"` before any
/// `RoleWatcher` reports a role or while disconnected, `"MultiPort"` while more than one port is
/// active simultaneously (with individual named ports published under `policy_state/ports`), and
/// distinct from `"Unknown"` for unrecognized flexible `DataRole` ordinals.
#[derive(Clone, Debug)]
pub struct PolicyInspect {
    inner: Arc<PolicyInspectInner>,
}

impl PolicyInspect {
    pub fn new(parent: &Node) -> Self {
        let node = parent.create_child("policy_state");
        let state_counts = StateTransitionCounters::new(&node);
        let role_counts = RoleTransitionCounters::new(&node);
        Self {
            inner: Arc::new(PolicyInspectInner {
                current_usb_state: node.create_string(
                    "current_usb_state",
                    device_state_to_str(DeviceState::NotAttached),
                ),
                current_role: node.create_string("current_role", "Unavailable"),
                state_counts,
                role_counts,
                history: Mutex::new(InspectHistory { history: None, last_recorded: None }),
                role_state: Mutex::new(RoleInspectState {
                    history: InspectHistory { history: None, last_recorded: None },
                    ports_node: None,
                    active_ports: BTreeMap::new(),
                }),
                cable_disconnected: node.create_bool("cable_disconnected", false),
                disconnect_cable_count: node.create_uint("disconnect_cable_count", 0),
                connect_cable_count: node.create_uint("connect_cable_count", 0),
                cable_op_error_count: node.create_uint("cable_op_error_count", 0),
                pending_reconnect_alarms_count: node
                    .create_uint("pending_reconnect_alarms_count", 0),
                next_reconnect_deadline_boot_ns: node
                    .create_int("next_reconnect_deadline_boot_ns", 0),
                wake_alarm_fired_count: node.create_uint("wake_alarm_fired_count", 0),
                wake_alarm_cancelled_count: node.create_uint("wake_alarm_cancelled_count", 0),
                wake_alarm_error_count: node.create_uint("wake_alarm_error_count", 0),
                node,
            }),
        }
    }

    #[cfg(test)]
    pub fn noop() -> Self {
        Self::new(&Node::default())
    }

    fn record_state_locked(&self, inner: &mut InspectHistory<UsbState>, state: UsbState) {
        let is_initial_not_attached =
            inner.last_recorded.is_none() && state.device_state == DeviceState::NotAttached;
        self.inner.node.atomic_update(|node| {
            let history = inner.history.get_or_insert_with(|| {
                BoundedListNode::new(node.create_child("usb_state_history"), HISTORY_CAPACITY)
            });
            inspect_log!(
                history,
                state: device_state_to_str(state.device_state),
                address: state.address as u64
            );
            self.inner.current_usb_state.set(device_state_to_str(state.device_state));
            // Do not count the initial NotAttached seed on controller install as a transition,
            // since `current_usb_state` starts at "NotAttached".
            if !is_initial_not_attached {
                self.inner.state_counts.record(state.device_state);
            }
        });
        inner.last_recorded = Some(state);
    }

    /// Unconditionally records an explicit controller state update (preserving repeated
    /// transitions such as back-to-back USB bus resets with distinct timestamps).
    fn record_state(&self, state: UsbState) {
        let mut guard = self.inner.history.lock().unwrap_or_else(|e| e.into_inner());
        self.record_state_locked(&mut guard, state);
    }

    /// Records `state` only if it differs from the most recently recorded entry. Used for
    /// lifecycle transitions and `NotAttached` updates.
    fn record_state_if_changed(&self, state: UsbState) {
        let mut guard = self.inner.history.lock().unwrap_or_else(|e| e.into_inner());
        if guard.last_recorded == Some(state) {
            return;
        }
        self.record_state_locked(&mut guard, state);
    }

    fn refresh_current_role_locked(&self, guard: &mut RoleInspectState) {
        match guard.active_ports.len() {
            0 => self.inner.current_role.set("Unavailable"),
            1 => {
                if let Some(only) = guard.active_ports.values().next() {
                    self.inner.current_role.set(data_role_to_str(only.data_role));
                    guard.history.last_recorded = Some(only.data_role);
                }
            }
            _ => self.inner.current_role.set("MultiPort"),
        }
        if !guard.active_ports.keys().any(Option::is_some) {
            guard.ports_node = None;
        }
    }

    /// Records `role` for a `RoleWatcher` instance identified by `(watcher_id, port_id)`.
    ///
    /// Returns `true` if the update was accepted, or `false` if rejected because a newer watcher
    /// (`existing.watcher_id > watcher_id`) already owns the slot or `MAX_ROLE_PORTS` was reached.
    /// When a newer watcher supersedes an older one on the same `port_id` slot, the superseded
    /// watcher's stored cancellation sender is signaled after releasing the lock.
    pub fn record_port_role(
        &self,
        watcher_id: u64,
        port_id: Option<String>,
        role: DataRole,
        fixed_role: bool,
        cancel_tx: Option<oneshot::Sender<()>>,
    ) -> bool {
        let superseded_cancel = {
            let mut guard = self.inner.role_state.lock().unwrap_or_else(|e| e.into_inner());
            let mut superseded = None;
            let role_str = data_role_to_str(role);

            if !guard.active_ports.contains_key(&port_id)
                && guard.active_ports.len() >= MAX_ROLE_PORTS
            {
                warn!(
                    "Ignoring RoleWatcher update for port {:?}: reached MAX_ROLE_PORTS ({MAX_ROLE_PORTS})",
                    port_id
                );
                return false;
            }

            if let Some(existing) = guard.active_ports.get_mut(&port_id) {
                if watcher_id < existing.watcher_id {
                    info!(
                        "Ignoring stale RoleWatcher (watcher_id={watcher_id}) for port {:?}; superseded by watcher_id={}",
                        port_id, existing.watcher_id
                    );
                    return false;
                }
                if watcher_id > existing.watcher_id {
                    superseded = existing.cancel_tx.take();
                    existing.watcher_id = watcher_id;
                    existing.cancel_tx = cancel_tx;
                } else if cancel_tx.is_some() {
                    existing.cancel_tx = cancel_tx;
                }
                existing.data_role = role;
                existing.fixed_role = fixed_role;
                if let Some(prop) = &existing.inspect_prop {
                    prop.set(role_str);
                }
            } else {
                let inspect_prop = port_id.as_ref().map(|name| {
                    let ports_node = guard
                        .ports_node
                        .get_or_insert_with(|| self.inner.node.create_child("ports"));
                    ports_node.create_string(name, role_str)
                });
                guard.active_ports.insert(
                    port_id,
                    ActivePortSlot {
                        watcher_id,
                        data_role: role,
                        fixed_role,
                        cancel_tx,
                        inspect_prop,
                    },
                );
            }

            if guard.active_ports.len() == 1 {
                if guard.history.last_recorded == Some(role) {
                    self.inner.current_role.set(role_str);
                } else {
                    let is_initial_none =
                        guard.history.last_recorded.is_none() && role == DataRole::None;
                    self.inner.node.atomic_update(|node| {
                        let history = guard.history.history.get_or_insert_with(|| {
                            BoundedListNode::new(
                                node.create_child("role_history"),
                                HISTORY_CAPACITY,
                            )
                        });
                        inspect_log!(history, role: role_str);
                        self.inner.current_role.set(role_str);
                        if !is_initial_none {
                            self.inner.role_counts.record(role);
                        }
                    });
                    guard.history.last_recorded = Some(role);
                }
            } else {
                self.inner.current_role.set("MultiPort");
            }

            superseded
        };

        if let Some(tx) = superseded_cancel {
            let _ = tx.send(());
        }
        true
    }

    /// Clears the active role for `(watcher_id, port_id)` if `watcher_id` still owns that slot.
    pub fn clear_port_role(&self, watcher_id: u64, port_id: &Option<String>) {
        let mut guard = self.inner.role_state.lock().unwrap_or_else(|e| e.into_inner());
        let is_owner =
            guard.active_ports.get(port_id).is_some_and(|slot| slot.watcher_id == watcher_id);
        if !is_owner {
            return;
        }
        guard.active_ports.remove(port_id);
        self.refresh_current_role_locked(&mut guard);
    }

    /// Records `role` atomically across `role_history`, `current_role`, and
    /// `role_transition_counts` when it differs from the most recently recorded role.
    ///
    /// If a previous `RoleWatcher` disconnected (clearing `current_role` to `"Unavailable"`) and a
    /// replacement reports the same role, `current_role` is restored without duplicating history
    /// entries or transition counts.
    #[cfg(test)]
    pub fn record_role_if_changed(&self, role: DataRole) {
        self.record_port_role(LEGACY_SINGLE_WATCHER_ID, None, role, false, None);
    }

    /// Resets `current_role` to `"Unavailable"` and clears the active anonymous role slot when the
    /// single active `RoleWatcher` disconnects.
    #[cfg(test)]
    pub fn clear_active_role(&self) {
        self.clear_port_role(LEGACY_SINGLE_WATCHER_ID, &None);
    }

    /// Returns the currently active USB data role reported by a single active `RoleWatcher`, or
    /// `None` when unavailable, disconnected, or when multiple ports are active.
    #[cfg(test)]
    pub fn active_role(&self) -> Option<DataRole> {
        let guard = self.inner.role_state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_ports.len() == 1 {
            guard.active_ports.values().next().map(|slot| slot.data_role)
        } else {
            None
        }
    }

    /// Returns all currently active USB ports reported by `RoleWatcher`s, ordered deterministically
    /// by `port_id`.
    pub fn active_ports(&self) -> Vec<ActiveRolePort> {
        let guard = self.inner.role_state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .active_ports
            .iter()
            .map(|(port_id, slot)| ActiveRolePort {
                port_id: port_id.clone(),
                data_role: slot.data_role,
                fixed_role: slot.fixed_role,
            })
            .collect()
    }

    /// Clears `cable_disconnected` after an automatic scheduled or fallback reconnect without
    /// incrementing `connect_cable_count` (which tracks explicit `ConnectCable` RPCs).
    pub fn clear_cable_disconnected(&self) {
        self.inner.cable_disconnected.set(false);
    }

    /// Records a successful `DisconnectCable` RPC atomically across `cable_disconnected` and
    /// `disconnect_cable_count`.
    pub fn record_disconnect_cable(&self) {
        self.inner.node.atomic_update(|_| {
            self.inner.cable_disconnected.set(true);
            self.inner.disconnect_cable_count.add(1);
        });
    }

    /// Records a successful explicit `ConnectCable` RPC atomically across `cable_disconnected`
    /// and `connect_cable_count`.
    pub fn record_connect_cable(&self) {
        self.inner.node.atomic_update(|_| {
            self.inner.cable_disconnected.set(false);
            self.inner.connect_cable_count.add(1);
        });
    }

    /// Increments `cable_op_error_count` for a failed cable-breaker or reconnect operation.
    pub fn record_cable_op_error(&self) {
        self.inner.cable_op_error_count.add(1);
    }

    /// Records the single active reconnect wake alarm and its boot-clock deadline atomically.
    pub fn set_pending_reconnect_alarm(&self, deadline_boot_ns: i64) {
        self.inner.node.atomic_update(|_| {
            self.inner.pending_reconnect_alarms_count.set(1);
            self.inner.next_reconnect_deadline_boot_ns.set(deadline_boot_ns);
        });
    }

    /// Clears the pending reconnect wake alarm count and deadline atomically.
    pub fn clear_pending_reconnect_alarm(&self) {
        self.inner.node.atomic_update(|_| {
            self.inner.pending_reconnect_alarms_count.set(0);
            self.inner.next_reconnect_deadline_boot_ns.set(0);
        });
    }

    /// Clears the pending reconnect wake alarm and increments `wake_alarm_cancelled_count`
    /// atomically.
    pub fn cancel_pending_reconnect_alarm(&self) {
        self.inner.node.atomic_update(|_| {
            self.inner.pending_reconnect_alarms_count.set(0);
            self.inner.next_reconnect_deadline_boot_ns.set(0);
            self.inner.wake_alarm_cancelled_count.add(1);
        });
    }

    /// Increments `wake_alarm_fired_count`.
    pub fn record_wake_alarm_fired(&self) {
        self.inner.wake_alarm_fired_count.add(1);
    }

    /// Increments `wake_alarm_cancelled_count`.
    pub fn record_wake_alarm_cancelled(&self) {
        self.inner.wake_alarm_cancelled_count.add(1);
    }

    /// Increments `wake_alarm_error_count`.
    pub fn record_wake_alarm_error(&self) {
        self.inner.wake_alarm_error_count.add(1);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsbState {
    pub device_state: DeviceState,
    pub address: u8,
}

struct InnerControllerState {
    usb_state: UsbState,
    // `Some` while the controller is open; `None` once closed so no new subscribers can register.
    watchers: Option<Vec<fmpsc::UnboundedSender<UsbState>>>,
}

pub struct ControllerState {
    proxy: ControllerProxy,
    inner: Mutex<InnerControllerState>,
    policy_inspect: PolicyInspect,
}

impl ControllerState {
    #[cfg(test)]
    pub fn new(
        proxy: ControllerProxy,
        device_state: DeviceState, // initial state value
        address: u8,
        parent_node: &Node,
    ) -> Self {
        let state =
            Self::with_inspect(proxy, device_state, address, PolicyInspect::new(parent_node));
        state.record_current_state();
        state
    }

    /// Creates a controller state attached to a shared `PolicyInspect`. Initial Inspect recording
    /// is deferred until `record_current_state()` is called.
    pub fn with_inspect(
        proxy: ControllerProxy,
        device_state: DeviceState, // initial state value
        address: u8,
        policy_inspect: PolicyInspect,
    ) -> Self {
        let initial_state = UsbState { device_state, address };
        Self {
            proxy,
            inner: Mutex::new(InnerControllerState {
                usb_state: initial_state,
                watchers: Some(Vec::new()),
            }),
            policy_inspect,
        }
    }

    /// Records the controller's current state to `PolicyInspect` if still open and distinct from
    /// the most recently recorded entry.
    pub fn record_current_state(&self) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.watchers.is_some() {
            self.policy_inspect.record_state_if_changed(inner.usb_state);
        }
    }

    fn is_closed(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).watchers.is_none()
    }

    /// Subscribes to state updates if the controller is still open, returning `None` if closed.
    pub fn try_subscribe(&self) -> Option<(UsbState, fmpsc::UnboundedReceiver<UsbState>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let watchers = inner.watchers.as_mut()?;
        watchers.retain(|tx| !tx.is_closed());
        let (tx, rx) = fmpsc::unbounded();
        watchers.push(tx);
        Some((inner.usb_state, rx))
    }

    #[cfg(test)]
    pub fn watcher_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).watchers.as_ref().map_or(0, Vec::len)
    }

    pub async fn monitor_device_state(&self) -> anyhow::Result<()> {
        // Clone the proxy to give the stream its own handle.
        let stream_proxy = self.proxy.clone();

        let mut stream = HangingGetStream::new(stream_proxy, |p| p.watch_device_state());

        while !self.is_closed() {
            let Some(result) = stream.next().await else {
                break;
            };
            match result {
                Ok(Ok(update)) => {
                    let new_state = update.state.unwrap_or_else(DeviceState::unknown);
                    let new_address = update.address.unwrap_or(0);
                    info!("Received new state: {:?} address: {}", new_state, new_address);
                    let usb_state = UsbState { device_state: new_state, address: new_address };

                    {
                        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let inner = &mut *guard;
                        let Some(watchers) = inner.watchers.as_mut() else {
                            info!(
                                "monitor_device_state() loop exited because controller was closed."
                            );
                            return Ok(());
                        };
                        inner.usb_state = usb_state;
                        // Deduplicate NotAttached because Dwc3 may reply with its initial
                        // NotAttached(0) state right after the controller is installed, while
                        // preserving repeated non-NotAttached updates (e.g. back-to-back bus
                        // resets).
                        if usb_state.device_state == DeviceState::NotAttached {
                            self.policy_inspect.record_state_if_changed(usb_state);
                        } else {
                            self.policy_inspect.record_state(usb_state);
                        }
                        watchers.retain(|tx| tx.unbounded_send(usb_state).is_ok());
                    }

                    info!("State updated, waiting for next...");
                }
                Err(e) if e.is_closed() => {
                    info!(
                        "monitor_device_state() loop exited because the server closed the channel."
                    );
                    self.close();
                    return Ok(());
                }
                Ok(Err(_)) | Err(_) if self.is_closed() => {
                    info!("monitor_device_state() loop exited because controller was closed.");
                    return Ok(());
                }
                Ok(Err(e)) => {
                    error!("Monitor loop failed! System Error: {:?}", e);
                    Timer::new(MonotonicInstant::after(MonotonicDuration::from_seconds(1))).await;
                }
                Err(e) => {
                    error!("Monitor loop failed! FIDL Error: {:?}", e);
                    Timer::new(MonotonicInstant::after(MonotonicDuration::from_seconds(1))).await;
                }
            }
        }
        info!("monitor_device_state() loop exited because stream ended or controller closed.");
        self.close();
        Ok(())
    }

    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.watchers.take().is_none() {
            return;
        }
        let prev_state = std::mem::replace(
            &mut inner.usb_state,
            UsbState { device_state: DeviceState::NotAttached, address: 0 },
        );
        if prev_state.device_state != DeviceState::NotAttached {
            self.policy_inspect.record_state_if_changed(inner.usb_state);
        }
    }

    pub fn get_state(&self) -> UsbState {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.usb_state
    }
}

#[cfg(test)]
pub async fn assert_initial_policy_state(inspector: &fuchsia_inspect::Inspector) {
    diagnostics_assertions::assert_data_tree!(inspector, root: {
        policy_state: {
            current_usb_state: "NotAttached",
            current_role: "Unavailable",
            state_transition_counts: {
                not_attached: 0u64,
                attached: 0u64,
                powered: 0u64,
                default: 0u64,
                address: 0u64,
                configured: 0u64,
                suspended: 0u64,
                unknown: 0u64,
            },
            role_transition_counts: {
                none: 0u64,
                device: 0u64,
                host: 0u64,
                unknown: 0u64,
            },
            cable_disconnected: false,
            disconnect_cable_count: 0u64,
            connect_cable_count: 0u64,
            cable_op_error_count: 0u64,
            pending_reconnect_alarms_count: 0u64,
            next_reconnect_deadline_boot_ns: 0i64,
            wake_alarm_fired_count: 0u64,
            wake_alarm_cancelled_count: 0u64,
            wake_alarm_error_count: 0u64,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fuchsia_async::TimeoutExt as _;
    use fuchsia_inspect::Inspector;
    use futures::FutureExt as _;
    use std::task::Poll;

    #[test]
    fn test_device_state_to_str_mapping() {
        assert_eq!(device_state_to_str(DeviceState::NotAttached), "NotAttached");
        assert_eq!(device_state_to_str(DeviceState::Attached), "Attached");
        assert_eq!(device_state_to_str(DeviceState::Powered), "Powered");
        assert_eq!(device_state_to_str(DeviceState::Default), "Default");
        assert_eq!(device_state_to_str(DeviceState::Address), "Address");
        assert_eq!(device_state_to_str(DeviceState::Configured), "Configured");
        assert_eq!(device_state_to_str(DeviceState::Suspended), "Suspended");
        assert_eq!(device_state_to_str(DeviceState::unknown()), "Unknown");
    }

    #[fuchsia::test]
    async fn test_controller_inspect_initialization() {
        let inspector = Inspector::default();

        let (controller_proxy, _) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();

        // Initialize controller
        let _controller =
            ControllerState::new(controller_proxy, DeviceState::Attached, 42, inspector.root());

        // Verify the initial entry was logged
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "Attached",
                state_transition_counts: contains {
                    attached: 1u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "Attached",
                        address: 42u64,
                    }
                }
            }
        });
    }

    #[fuchsia::test]
    async fn test_controller_inspect_series() -> anyhow::Result<()> {
        let inspector = Inspector::default();

        let (controller_proxy, mut request_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();

        let controller = Arc::new(ControllerState::new(
            controller_proxy,
            DeviceState::NotAttached,
            0,
            inspector.root(),
        ));

        let (initial_state, mut state_rx) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("open controller must accept subscribers"))?;
        assert_eq!(initial_state.device_state, DeviceState::NotAttached);
        assert_eq!(initial_state.address, 0);

        let controller_clone = controller.clone();
        let _task = fuchsia_async::Task::local(async move {
            let _ = controller_clone.monitor_device_state().await;
        });

        // Simulate server responses
        for i in 1..=2 {
            if let Some(Ok(request)) = request_stream.next().await {
                match request {
                    fpolicy::ControllerRequest::WatchDeviceState { responder } => {
                        let (state, address) = if i == 1 {
                            (DeviceState::Attached, 42)
                        } else {
                            (DeviceState::Configured, 42)
                        };
                        responder.send(Ok(&fpolicy::DeviceStateUpdate {
                            state: Some(state),
                            address: Some(address),
                            ..Default::default()
                        }))?;
                    }
                    _ => panic!("Unexpected request"),
                }
            }
        }

        // Wait for and verify the expected state transitions in order.
        let state1 = match state_rx.next().await {
            Some(s) => s,
            None => return Err(anyhow::Error::msg("Stream closed before receiving Attached")),
        };
        assert_eq!(state1.device_state, DeviceState::Attached);
        assert_eq!(state1.address, 42);

        let state2 = match state_rx.next().await {
            Some(s) => s,
            None => return Err(anyhow::Error::msg("Stream closed before receiving Configured")),
        };
        assert_eq!(state2.device_state, DeviceState::Configured);
        assert_eq!(state2.address, 42);

        // Verify the entries
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "Configured",
                state_transition_counts: contains {
                    not_attached: 0u64,
                    attached: 1u64,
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
                        state: "Attached",
                        address: 42u64,
                    },
                    "2": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 42u64,
                    }
                }
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_monitor_device_state_terminates_on_channel_closed() -> anyhow::Result<()> {
        let inspector = Inspector::default();

        let (controller_proxy, request_stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();

        let controller = Arc::new(ControllerState::new(
            controller_proxy,
            DeviceState::NotAttached,
            0,
            inspector.root(),
        ));

        // Close the server end of the channel to simulate driver teardown (e.g. Dwc3::Stop).
        drop(request_stream);

        // Without the fix, monitor_device_state loops forever logging FIDL errors and sleeping 1s.
        // It must cleanly terminate with Ok(()) when the server closes the channel.
        let monitor_fut = controller.monitor_device_state();
        let result = monitor_fut
            .on_timeout(
                zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(500)),
                || {
                    Err(anyhow::anyhow!(
                        "monitor_device_state hung and did not terminate upon channel closure"
                    ))
                },
            )
            .await;
        assert!(result.is_ok(), "Expected monitor_device_state to terminate cleanly: {:?}", result);
        // Channel closure must also close the controller so no new subscribers can register.
        assert!(controller.try_subscribe().is_none(), "Expected the controller to be closed");
        Ok(())
    }

    #[fuchsia::test]
    async fn test_close_terminates_subscribers_resets_state_and_guards_shared_history()
    -> anyhow::Result<()> {
        let inspector = Inspector::default();
        let policy_inspect = PolicyInspect::new(inspector.root());

        // policy_state exists eagerly, while usb_state_history must not be published until a
        // controller records a state.
        assert_initial_policy_state(&inspector).await;

        let (proxy_1, mut stream_1) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_1 = Arc::new(ControllerState::with_inspect(
            proxy_1,
            DeviceState::Configured,
            7,
            policy_inspect.clone(),
        ));
        controller_1.record_current_state();

        let (pre_state, mut pre_close_rx) = controller_1
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("open controller must accept subscribers"))?;
        assert_eq!(pre_state.device_state, DeviceState::Configured);
        assert_eq!(pre_state.address, 7);

        let monitor_1_ref = controller_1.clone();
        let monitor_1 =
            fuchsia_async::Task::spawn(async move { monitor_1_ref.monitor_device_state().await });
        let pending_responder = match stream_1.next().await {
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => responder,
            other => return Err(anyhow::anyhow!("Unexpected controller request: {other:?}")),
        };

        controller_1.close();

        // Keep `controller_1` alive while checking subscriber termination, reset state, and
        // rejection of future subscribers.
        assert_eq!(pre_close_rx.next().now_or_never(), Some(None));
        assert!(controller_1.try_subscribe().is_none());
        assert_eq!(
            controller_1.get_state(),
            UsbState { device_state: DeviceState::NotAttached, address: 0 }
        );

        // An in-flight WatchDeviceState reply arriving after close() must exit the monitor loop
        // without mutating state or appending to the shared Inspect history.
        pending_responder.send(Ok(&fpolicy::DeviceStateUpdate {
            state: Some(DeviceState::Configured),
            address: Some(99),
            ..Default::default()
        }))?;
        monitor_1.await?;
        assert_eq!(
            controller_1.get_state(),
            UsbState { device_state: DeviceState::NotAttached, address: 0 }
        );

        // A replacement controller advances the shared history to Configured(8).
        let (proxy_2, _stream_2) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_2 = ControllerState::with_inspect(
            proxy_2,
            DeviceState::Configured,
            8,
            policy_inspect.clone(),
        );
        controller_2.record_current_state();

        // Closing the already-closed controller_1 again must NOT append NotAttached(0) after
        // controller_2's Configured(8).
        controller_1.close();
        // Calling record_current_state() on a closed controller must also be a no-op.
        controller_1.record_current_state();

        // Closing an open NotAttached controller must NOT append NotAttached(0) onto the shared
        // history either.
        let (proxy_idle, _stream_idle) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let idle_controller =
            ControllerState::with_inspect(proxy_idle, DeviceState::NotAttached, 0, policy_inspect);
        idle_controller.close();

        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "Configured",
                state_transition_counts: contains {
                    not_attached: 1u64,
                    configured: 2u64,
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
                }
            }
        });
        Ok(())
    }

    // Intentionally exercises `error!` retry logging in `monitor_device_state()`, which would fail
    // `max_severity_logs = "WARN"` if logging were initialized.
    #[fuchsia::test(logging = false)]
    fn test_monitor_exits_immediately_on_error_after_close() -> anyhow::Result<()> {
        let mut exec = fuchsia_async::TestExecutor::new_with_fake_time();
        let inspector = Inspector::default();
        let policy_inspect = PolicyInspect::new(inspector.root());
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller = Arc::new(ControllerState::with_inspect(
            proxy,
            DeviceState::NotAttached,
            0,
            policy_inspect.clone(),
        ));
        let monitor_ref = controller.clone();
        let mut monitor_fut = Box::pin(async move { monitor_ref.monitor_device_state().await });

        // While open, a transient system error must back off for 1s and retry WatchDeviceState.
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());
        let responder_1 = match exec.run_until_stalled(&mut stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder }))) => {
                responder
            }
            other => {
                return Err(anyhow::anyhow!("Expected first WatchDeviceState, got {other:?}"));
            }
        };
        responder_1.send(Err(zx::Status::INTERNAL.into_raw()))?;
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());

        exec.set_fake_time(exec.now() + MonotonicDuration::from_seconds(1));
        assert!(exec.wake_expired_timers());
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());
        let responder_2 = match exec.run_until_stalled(&mut stream.next()) {
            Poll::Ready(Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder }))) => {
                responder
            }
            other => {
                return Err(anyhow::anyhow!("Expected retried WatchDeviceState, got {other:?}"));
            }
        };

        // If close() occurs while parked in the retry timer, exiting the loop must not send a
        // fresh WatchDeviceState RPC on the closed controller.
        responder_2.send(Err(zx::Status::INTERNAL.into_raw()))?;
        assert!(exec.run_until_stalled(&mut monitor_fut).is_pending());
        controller.close();
        exec.set_fake_time(exec.now() + MonotonicDuration::from_seconds(1));
        assert!(exec.wake_expired_timers());
        match exec.run_until_stalled(&mut monitor_fut) {
            Poll::Ready(Ok(())) => {}
            other => {
                return Err(anyhow::anyhow!(
                    "Expected clean exit after close() during retry backoff, got {other:?}"
                ));
            }
        }
        assert!(exec.run_until_stalled(&mut stream.next()).is_pending());

        // If close() occurs while WatchDeviceState is in flight and an error arrives, exit
        // immediately without sleeping on the 1s retry timer.
        let (proxy_2, mut stream_2) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller_2 = Arc::new(ControllerState::with_inspect(
            proxy_2,
            DeviceState::NotAttached,
            0,
            policy_inspect.clone(),
        ));
        let monitor_2_ref = controller_2.clone();
        let mut monitor_2_fut = Box::pin(async move { monitor_2_ref.monitor_device_state().await });
        assert!(exec.run_until_stalled(&mut monitor_2_fut).is_pending());
        let responder_3 = match exec.run_until_stalled(&mut stream_2.next()) {
            Poll::Ready(Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder }))) => {
                responder
            }
            other => {
                return Err(anyhow::anyhow!("Expected WatchDeviceState on c2, got {other:?}"));
            }
        };
        controller_2.close();
        responder_3.send(Err(zx::Status::INTERNAL.into_raw()))?;
        match exec.run_until_stalled(&mut monitor_2_fut) {
            Poll::Ready(Ok(())) => {}
            other => {
                return Err(anyhow::anyhow!(
                    "Expected immediate Ok(()) exit after close(), got {other:?}"
                ));
            }
        }

        // Also verify a non-is_closed() FIDL decode error (`Err(_)`) exits immediately once closed.
        let (client_end_3, server_end_3) =
            fidl::endpoints::create_endpoints::<fpolicy::ControllerMarker>();
        let controller_3 = Arc::new(ControllerState::with_inspect(
            client_end_3.into_proxy(),
            DeviceState::NotAttached,
            0,
            policy_inspect,
        ));
        let monitor_3_ref = controller_3.clone();
        let mut monitor_3_fut = Box::pin(async move { monitor_3_ref.monitor_device_state().await });
        assert!(exec.run_until_stalled(&mut monitor_3_fut).is_pending());
        let server_channel_3 = server_end_3.into_channel();
        let mut msg_buf = zx::MessageBuf::new();
        server_channel_3.read(&mut msg_buf)?;
        let mut bad_reply = [0u8; 16];
        let txid = msg_buf
            .bytes()
            .get(..4)
            .ok_or_else(|| anyhow::anyhow!("WatchDeviceState request shorter than 4 bytes"))?;
        bad_reply.split_at_mut(4).0.copy_from_slice(txid);
        controller_3.close();
        server_channel_3.write(&bad_reply, &mut [])?;
        match exec.run_until_stalled(&mut monitor_3_fut) {
            Poll::Ready(Ok(())) => Ok(()),
            other => Err(anyhow::anyhow!(
                "Expected immediate Ok(()) on FIDL error after close(), got {other:?}"
            )),
        }
    }

    #[fuchsia::test]
    async fn test_shared_inspect_history_persists_across_controllers() -> anyhow::Result<()> {
        let inspector = Inspector::default();
        let policy_inspect = PolicyInspect::new(inspector.root());

        // usb_state_history child must not exist before any controller binds.
        assert_initial_policy_state(&inspector).await;

        for (iter, address) in [7u8, 8u8].into_iter().enumerate() {
            let (proxy, mut stream) =
                fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
            let controller = ControllerState::with_inspect(
                proxy,
                DeviceState::NotAttached,
                0,
                policy_inspect.clone(),
            );
            // Lifecycle initial recording deduplicates consecutive NotAttached(0) across rebinds.
            controller.record_current_state();
            if iter == 0 {
                assert_data_tree!(inspector, root: {
                    policy_state: contains {
                        current_usb_state: "NotAttached",
                        state_transition_counts: contains {
                            not_attached: 0u64,
                        },
                        usb_state_history: {
                            "0": {
                                "@time": AnyProperty,
                                state: "NotAttached",
                                address: 0u64,
                            },
                        }
                    }
                });
            }
            let monitor_task =
                fuchsia_async::Task::spawn(async move { controller.monitor_device_state().await });

            // Mirror real Dwc3 behavior: the first WatchDeviceState reply on bind reports
            // NotAttached(0) (deduplicated), consecutive Default(0) updates (e.g. repeated USB bus
            // resets) are preserved, and a live unplug (Configured -> NotAttached) is recorded
            // once without being duplicated when the controller subsequently closes.
            let updates: &[(DeviceState, u8)] = if iter == 0 {
                &[
                    (DeviceState::NotAttached, 0),
                    (DeviceState::Default, 0),
                    (DeviceState::Default, 0),
                    (DeviceState::Configured, address),
                ]
            } else {
                &[
                    (DeviceState::NotAttached, 0),
                    (DeviceState::Configured, address),
                    (DeviceState::NotAttached, 0),
                ]
            };
            for &(state, addr) in updates {
                match stream.next().await {
                    Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                        responder.send(Ok(&fpolicy::DeviceStateUpdate {
                            state: Some(state),
                            address: Some(addr),
                            ..Default::default()
                        }))?;
                    }
                    other => {
                        return Err(anyhow::anyhow!(
                            "Unexpected controller request for address {address}: {other:?}"
                        ));
                    }
                }
            }
            // Wait for the follow-up hanging-get request so Configured is committed, then
            // drop the responder and stream to close the channel.
            assert!(matches!(
                stream.next().await,
                Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { .. }))
            ));
            drop(stream);
            monitor_task.await?;
        }

        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: {
                    not_attached: 2u64,
                    attached: 0u64,
                    powered: 0u64,
                    default: 2u64,
                    address: 0u64,
                    configured: 2u64,
                    suspended: 0u64,
                    unknown: 0u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "1": {
                        "@time": AnyProperty,
                        state: "Default",
                        address: 0u64,
                    },
                    "2": {
                        "@time": AnyProperty,
                        state: "Default",
                        address: 0u64,
                    },
                    "3": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 7u64,
                    },
                    "4": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                    "5": {
                        "@time": AnyProperty,
                        state: "Configured",
                        address: 8u64,
                    },
                    "6": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                }
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_try_subscribe_prunes_closed_watchers() -> anyhow::Result<()> {
        let (proxy, _stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller = ControllerState::new(proxy, DeviceState::Attached, 3, &Node::default());

        let (_state, rx_keep) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_keep"))?;
        let (_, rx_drop_1) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_drop_1"))?;
        let (_, rx_drop_2) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_drop_2"))?;
        assert_eq!(controller.watcher_count(), 3);

        drop(rx_drop_1);
        drop(rx_drop_2);

        let (_state, rx_new) = controller
            .try_subscribe()
            .ok_or_else(|| anyhow::anyhow!("Expected open controller for rx_new"))?;
        assert_eq!(controller.watcher_count(), 2);
        drop(rx_keep);
        drop(rx_new);
        Ok(())
    }

    #[fuchsia::test]
    async fn test_controller_with_policy_inspect() -> anyhow::Result<()> {
        let inspector = Inspector::default();
        let policy_inspect = PolicyInspect::new(inspector.root());

        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fpolicy::ControllerMarker>();
        let controller = Arc::new(ControllerState::with_inspect(
            proxy,
            DeviceState::NotAttached,
            0,
            policy_inspect,
        ));
        controller.record_current_state();

        // Initial NotAttached controller does not increment state_transition_counts.not_attached.
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: {
                    not_attached: 0u64,
                    attached: 0u64,
                    powered: 0u64,
                    default: 0u64,
                    address: 0u64,
                    configured: 0u64,
                    suspended: 0u64,
                    unknown: 0u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                },
            }
        });

        let controller_clone = controller.clone();
        let monitor_task =
            fuchsia_async::Task::local(
                async move { controller_clone.monitor_device_state().await },
            );

        // First spurious NotAttached reply from driver should remain deduplicated.
        match stream.next().await {
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                responder.send(Ok(&fpolicy::DeviceStateUpdate {
                    state: Some(DeviceState::NotAttached),
                    address: Some(0),
                    ..Default::default()
                }))?;
            }
            other => return Err(anyhow::anyhow!("Unexpected first controller request: {other:?}")),
        }
        // Wait for the next WatchDeviceState poll before transitioning to Configured.
        let second_req = stream.next().await;
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: {
                    not_attached: 0u64,
                    attached: 0u64,
                    powered: 0u64,
                    default: 0u64,
                    address: 0u64,
                    configured: 0u64,
                    suspended: 0u64,
                    unknown: 0u64,
                },
                usb_state_history: {
                    "0": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                },
            }
        });

        match second_req {
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { responder })) => {
                responder.send(Ok(&fpolicy::DeviceStateUpdate {
                    state: Some(DeviceState::Configured),
                    address: Some(12),
                    ..Default::default()
                }))?;
            }
            other => {
                return Err(anyhow::anyhow!("Unexpected second controller request: {other:?}"));
            }
        }
        // Wait until the loop issues the next WatchDeviceState, then drop responder and stream
        // to trigger PEER_CLOSED -> close().
        assert!(matches!(
            stream.next().await,
            Some(Ok(fpolicy::ControllerRequest::WatchDeviceState { .. }))
        ));
        drop(stream);
        monitor_task.await?;

        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: {
                    not_attached: 1u64,
                    attached: 0u64,
                    powered: 0u64,
                    default: 0u64,
                    address: 0u64,
                    configured: 1u64,
                    suspended: 0u64,
                    unknown: 0u64,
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
                        address: 12u64,
                    },
                    "2": {
                        "@time": AnyProperty,
                        state: "NotAttached",
                        address: 0u64,
                    },
                },
            }
        });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_policy_inspect_counts_all_device_state_variants() {
        let inspector = Inspector::default();
        let policy_inspect = PolicyInspect::new(inspector.root());

        for state in [
            DeviceState::Attached,
            DeviceState::Powered,
            DeviceState::Default,
            DeviceState::Address,
            DeviceState::Configured,
            DeviceState::Suspended,
            DeviceState::unknown(),
            DeviceState::NotAttached,
        ] {
            policy_inspect.record_state(UsbState { device_state: state, address: 1 });
        }

        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_usb_state: "NotAttached",
                state_transition_counts: {
                    not_attached: 1u64,
                    attached: 1u64,
                    powered: 1u64,
                    default: 1u64,
                    address: 1u64,
                    configured: 1u64,
                    suspended: 1u64,
                    unknown: 1u64,
                },
            }
        });
    }

    #[test]
    fn test_data_role_to_str_mapping() {
        assert_eq!(data_role_to_str(DataRole::None), "None");
        assert_eq!(data_role_to_str(DataRole::Device), "Device");
        assert_eq!(data_role_to_str(DataRole::Host), "Host");
        assert_eq!(data_role_to_str(DataRole::unknown()), "Unknown");
    }

    #[fuchsia::test]
    async fn test_policy_inspect_role_transitions_lazy_history_and_reconnect() {
        let inspector = Inspector::default();
        let policy_inspect = PolicyInspect::new(inspector.root());

        assert_initial_policy_state(&inspector).await;

        // Initial None seed creates role_history without incrementing role_transition_counts.none.
        policy_inspect.record_role_if_changed(DataRole::None);
        policy_inspect.record_role_if_changed(DataRole::None);
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "None",
                role_transition_counts: {
                    none: 0u64,
                    device: 0u64,
                    host: 0u64,
                    unknown: 0u64,
                },
                role_history: {
                    "0": {
                        "@time": AnyProperty,
                        role: "None",
                    },
                },
            }
        });

        // Disconnect resets current_role to "Unavailable"; reconnecting with None restores "None"
        // without duplicating role_history or incrementing none.
        policy_inspect.clear_active_role();
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "Unavailable",
            }
        });
        policy_inspect.record_role_if_changed(DataRole::None);
        policy_inspect.record_role_if_changed(DataRole::Device);
        // Disconnect and reconnect while still in Device must restore "Device" without adding a
        // duplicate history entry or incrementing device again.
        policy_inspect.clear_active_role();
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "Unavailable",
            }
        });
        policy_inspect.record_role_if_changed(DataRole::Device);
        policy_inspect.record_role_if_changed(DataRole::Host);
        policy_inspect.record_role_if_changed(DataRole::unknown());
        policy_inspect.record_role_if_changed(DataRole::None);

        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "None",
                role_transition_counts: {
                    none: 1u64,
                    device: 1u64,
                    host: 1u64,
                    unknown: 1u64,
                },
                role_history: {
                    "0": {
                        "@time": AnyProperty,
                        role: "None",
                    },
                    "1": {
                        "@time": AnyProperty,
                        role: "Device",
                    },
                    "2": {
                        "@time": AnyProperty,
                        role: "Host",
                    },
                    "3": {
                        "@time": AnyProperty,
                        role: "Unknown",
                    },
                    "4": {
                        "@time": AnyProperty,
                        role: "None",
                    },
                },
            }
        });
    }

    #[fuchsia::test]
    async fn test_policy_inspect_initial_active_role_and_bounded_history() -> anyhow::Result<()> {
        let inspector = Inspector::default();
        let policy_inspect = PolicyInspect::new(inspector.root());

        // An initial non-None role increments its counter immediately alongside entry "0".
        policy_inspect.record_role_if_changed(DataRole::Host);
        assert_data_tree!(inspector, root: {
            policy_state: contains {
                current_role: "Host",
                role_transition_counts: {
                    none: 0u64,
                    device: 0u64,
                    host: 1u64,
                    unknown: 0u64,
                },
                role_history: {
                    "0": {
                        "@time": AnyProperty,
                        role: "Host",
                    },
                },
            }
        });

        // Alternating transitions beyond HISTORY_CAPACITY evict oldest entries.
        for i in 1..=(HISTORY_CAPACITY + 5) {
            let role = if i % 2 == 0 { DataRole::Host } else { DataRole::Device };
            policy_inspect.record_role_if_changed(role);
        }
        let hierarchy = fuchsia_inspect::reader::read(&inspector).await?;
        let role_history = hierarchy
            .get_child("policy_state")
            .and_then(|n| n.get_child("role_history"))
            .ok_or_else(|| anyhow::anyhow!("missing role_history child"))?;
        assert_eq!(role_history.children.len(), HISTORY_CAPACITY);
        assert!(role_history.get_child("0").is_none());
        assert!(role_history.get_child("6").is_some());
        assert!(role_history.get_child(&(HISTORY_CAPACITY + 5).to_string()).is_some());
        Ok(())
    }
}
