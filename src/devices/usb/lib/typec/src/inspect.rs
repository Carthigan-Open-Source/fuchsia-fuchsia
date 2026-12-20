// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Inspect diagnostic recording for [`crate::port::PortSnapshot`].

use crate::Orientation;
use crate::port::{DebounceDirection, PortSnapshot, PortType};
use fuchsia_async as fasync;

const INSPECTOR_NODE_ACTOR: &str = "actor";
const INSPECTOR_PROP_ACTOR_RUNNING: &str = "actor_running";
const INSPECTOR_PROP_ACTIVE_TURN: &str = "active_turn";
const INSPECTOR_PROP_ACTIVE_TURN_STARTED_NS: &str = "active_turn_started_ns";
const INSPECTOR_PROP_QUEUED_MESSAGES: &str = "queued_messages";
const INSPECTOR_PROP_MAX_TURN_DURATION_NS: &str = "max_turn_duration_ns";
const INSPECTOR_PROP_SLOW_TURN_COUNT: &str = "slow_turn_count";
const INSPECTOR_PROP_IRQ_COUNT: &str = "irq_count";

#[derive(Clone, Copy)]
pub(crate) struct ActiveTurn {
    pub(crate) kind: &'static str,
    pub(crate) started_at: fasync::MonotonicInstant,
}

#[derive(Clone, Copy)]
pub(crate) struct ActorTelemetry {
    pub(crate) actor_running: bool,
    pub(crate) active_turn: Option<ActiveTurn>,
    pub(crate) queued_messages: usize,
    pub(crate) max_turn_duration: zx::MonotonicDuration,
    pub(crate) slow_turn_count: u64,
    pub(crate) irq_count: u64,
}

impl ActorTelemetry {
    pub(crate) const fn new() -> Self {
        Self {
            actor_running: false,
            active_turn: None,
            queued_messages: 0,
            max_turn_duration: zx::MonotonicDuration::ZERO,
            slow_turn_count: 0,
            irq_count: 0,
        }
    }
}

/// Records `telemetry` properties onto an `"actor"` child node under `node`.
pub(crate) fn record_actor(telemetry: ActorTelemetry, node: &fuchsia_inspect::Node) {
    node.record_child(INSPECTOR_NODE_ACTOR, |actor_node| {
        actor_node.record_bool(INSPECTOR_PROP_ACTOR_RUNNING, telemetry.actor_running);
        match telemetry.active_turn {
            Some(active) => {
                actor_node.record_string(INSPECTOR_PROP_ACTIVE_TURN, active.kind);
                actor_node.record_int(
                    INSPECTOR_PROP_ACTIVE_TURN_STARTED_NS,
                    active.started_at.into_zx().into_nanos(),
                );
            }
            None => {
                actor_node.record_string(INSPECTOR_PROP_ACTIVE_TURN, "none");
            }
        }
        actor_node.record_uint(
            INSPECTOR_PROP_QUEUED_MESSAGES,
            u64::try_from(telemetry.queued_messages).unwrap_or(u64::MAX),
        );
        actor_node.record_uint(
            INSPECTOR_PROP_MAX_TURN_DURATION_NS,
            u64::try_from(telemetry.max_turn_duration.into_nanos().max(0)).unwrap_or(0),
        );
        actor_node.record_uint(INSPECTOR_PROP_SLOW_TURN_COUNT, telemetry.slow_turn_count);
        actor_node.record_uint(INSPECTOR_PROP_IRQ_COUNT, telemetry.irq_count);
    });
}

const INSPECTOR_PROP_IS_CONNECTED: &str = "is_connected";
const INSPECTOR_PROP_LAST_UPDATED_TIME_NS: &str = "last_updated_time_ns";
const INSPECTOR_PROP_CC1_STATE: &str = "cc1_state";
const INSPECTOR_PROP_CC2_STATE: &str = "cc2_state";
const INSPECTOR_PROP_TYPEC_STATE: &str = "typec_state";
const INSPECTOR_PROP_ACTIVE_DEBOUNCE_DIRECTION: &str = "active_debounce_direction";
const INSPECTOR_PROP_ATTACH_COUNT: &str = "attach_count";
const INSPECTOR_PROP_SOURCE_ATTACH_COUNT: &str = "source_attach_count";
const INSPECTOR_PROP_DISCONNECT_COUNT: &str = "disconnect_count";
const INSPECTOR_PROP_DEBOUNCE_CANCELLED_COUNT: &str = "debounce_cancelled_count";
const INSPECTOR_PROP_SINK_RP_LEVEL: &str = "sink_rp_level";
const INSPECTOR_PROP_ORIENTATION: &str = "orientation";
const INSPECTOR_PROP_PORT_TYPE: &str = "port_type";
const INSPECTOR_PROP_TRY_ROLE: &str = "try_role";
const INSPECTOR_PROP_VBUS_SOURCE_ENABLED: &str = "vbus_source_enabled";
const INSPECTOR_PROP_VCONN_ENABLED: &str = "vconn_enabled";
const INSPECTOR_PROP_VBUS_DISCHARGE_ARMED: &str = "vbus_discharge_armed";
const INSPECTOR_PROP_VBUS_SINK_ENABLED: &str = "vbus_sink_enabled";
const INSPECTOR_PROP_ROLE_CONTROL_SYNCED: &str = "role_control_synced";
const INSPECTOR_PROP_NEEDS_CLEAR_ATTACHED: &str = "needs_clear_attached";
const INSPECTOR_PROP_DISABLED_REASON: &str = "disabled_reason";
const INSPECTOR_PROP_ROLE_CONTROL: &str = "role_control";
const INSPECTOR_PROP_PENDING_TIMER: &str = "pending_timer";
const INSPECTOR_PROP_PARTNER_HELD: &str = "partner_held";
const INSPECTOR_PROP_PARTNER_HELD_REASON: &str = "partner_held_reason";
const INSPECTOR_PROP_TURN_ABORTED: &str = "turn_aborted";
const INSPECTOR_PROP_RP_CHANGE_COUNT: &str = "rp_change_count";
const INSPECTOR_PROP_SINK_ATTACH_FAILURE_COUNT: &str = "sink_attach_failure_count";
const INSPECTOR_PROP_SINK_ROLE_COMMIT_FAILURE_COUNT: &str = "sink_role_commit_failure_count";
const INSPECTOR_PROP_SOURCE_ATTACH_FAILURE_COUNT: &str = "source_attach_failure_count";
const INSPECTOR_PROP_VBUS_FAULT_COUNT: &str = "vbus_fault_count";
const INSPECTOR_PROP_VCONN_FAULT_COUNT: &str = "vconn_fault_count";
const INSPECTOR_PROP_SOURCE_SUPPLY_LOST_COUNT: &str = "source_supply_lost_count";
const INSPECTOR_PROP_SOURCE_STUCK_COUNT: &str = "source_stuck_count";
const INSPECTOR_PROP_DISABLE_FAILURE_COUNT: &str = "disable_failure_count";
const INSPECTOR_PROP_ENABLE_FAILURE_COUNT: &str = "enable_failure_count";
const INSPECTOR_PROP_RESET_RECOVERY_COUNT: &str = "reset_recovery_count";
const INSPECTOR_PROP_DISCHARGE_TIMEOUT_COUNT: &str = "discharge_timeout_count";
const INSPECTOR_PROP_VSAFE0V_COUNT: &str = "vsafe0v_count";
const INSPECTOR_PROP_TRY_SNK_COUNT: &str = "try_snk_count";
const INSPECTOR_PROP_TRY_SNK_SINK_COUNT: &str = "try_snk_sink_count";

const fn orientation_as_str(orientation: Orientation) -> Option<&'static str> {
    match orientation {
        Orientation::Normal => Some("normal"),
        Orientation::Reverse => Some("reverse"),
        Orientation::UnknownOrdinal_(_) => None,
    }
}

/// Records `snapshot`'s Type-C state and telemetry properties onto `node`.
pub(crate) fn record(snapshot: &PortSnapshot, node: &fuchsia_inspect::Node) {
    let status = &snapshot.status;
    let typec_state = status.state;
    node.record_bool(INSPECTOR_PROP_IS_CONNECTED, typec_state.is_attached());
    node.record_int(
        INSPECTOR_PROP_LAST_UPDATED_TIME_NS,
        snapshot.telemetry.last_updated_time.into_nanos(),
    );
    let cc = status.cc_status;
    node.record_string(INSPECTOR_PROP_CC1_STATE, cc.cc1.as_str());
    node.record_string(INSPECTOR_PROP_CC2_STATE, cc.cc2.as_str());
    node.record_string(INSPECTOR_PROP_TYPEC_STATE, typec_state.as_str());
    let direction = status.active_debounce_direction.map_or("none", DebounceDirection::as_str);
    node.record_string(INSPECTOR_PROP_ACTIVE_DEBOUNCE_DIRECTION, direction);
    if let Some(rp) = status.sink_rp_level {
        node.record_string(INSPECTOR_PROP_SINK_RP_LEVEL, rp.as_str());
    }
    if typec_state.is_attached()
        && let Some(orientation) = status.orientation.and_then(orientation_as_str)
    {
        node.record_string(INSPECTOR_PROP_ORIENTATION, orientation);
    }
    node.record_string(INSPECTOR_PROP_PORT_TYPE, status.port_type.as_str());
    if let PortType::Drp(try_role) = status.port_type {
        node.record_string(INSPECTOR_PROP_TRY_ROLE, try_role.as_str());
    }
    node.record_bool(INSPECTOR_PROP_VBUS_SOURCE_ENABLED, status.vbus_source_enabled);
    node.record_bool(INSPECTOR_PROP_VCONN_ENABLED, status.vconn_enabled);
    node.record_bool(INSPECTOR_PROP_VBUS_DISCHARGE_ARMED, status.vbus_discharge_armed);
    node.record_bool(INSPECTOR_PROP_VBUS_SINK_ENABLED, snapshot.vbus_sink_enabled);
    node.record_bool(INSPECTOR_PROP_ROLE_CONTROL_SYNCED, status.role_control_synced);
    node.record_bool(INSPECTOR_PROP_NEEDS_CLEAR_ATTACHED, snapshot.needs_clear_attached);
    if let Some(reason) = snapshot.disabled_reason {
        node.record_string(INSPECTOR_PROP_DISABLED_REASON, reason.as_str());
    }
    match status.role_control {
        Some(rc) => node.record_string(INSPECTOR_PROP_ROLE_CONTROL, rc.to_string()),
        None => node.record_string(INSPECTOR_PROP_ROLE_CONTROL, "unknown"),
    }
    node.record_string(INSPECTOR_PROP_PENDING_TIMER, snapshot.pending_timer);
    node.record_bool(INSPECTOR_PROP_PARTNER_HELD, snapshot.hold_reason.is_some());
    node.record_string(
        INSPECTOR_PROP_PARTNER_HELD_REASON,
        snapshot.hold_reason.map_or("none", crate::state::HoldReason::as_str),
    );
    node.record_bool(INSPECTOR_PROP_TURN_ABORTED, status.turn_aborted);
    let telemetry = &snapshot.telemetry;
    for (name, count) in [
        (INSPECTOR_PROP_ATTACH_COUNT, telemetry.attach_count),
        (INSPECTOR_PROP_SOURCE_ATTACH_COUNT, telemetry.source_attach_count),
        (INSPECTOR_PROP_DISCONNECT_COUNT, telemetry.disconnect_count),
        (INSPECTOR_PROP_DEBOUNCE_CANCELLED_COUNT, telemetry.debounce_cancelled_count),
        (INSPECTOR_PROP_RP_CHANGE_COUNT, telemetry.rp_change_count),
        (INSPECTOR_PROP_SINK_ATTACH_FAILURE_COUNT, telemetry.sink_attach_failure_count),
        (INSPECTOR_PROP_SINK_ROLE_COMMIT_FAILURE_COUNT, telemetry.sink_role_commit_failure_count),
        (INSPECTOR_PROP_SOURCE_ATTACH_FAILURE_COUNT, telemetry.source_attach_failure_count),
        (INSPECTOR_PROP_VBUS_FAULT_COUNT, telemetry.vbus_fault_count),
        (INSPECTOR_PROP_VCONN_FAULT_COUNT, telemetry.vconn_fault_count),
        (INSPECTOR_PROP_SOURCE_SUPPLY_LOST_COUNT, telemetry.source_supply_lost_count),
        (INSPECTOR_PROP_SOURCE_STUCK_COUNT, telemetry.source_stuck_count),
        (INSPECTOR_PROP_DISABLE_FAILURE_COUNT, telemetry.disable_failure_count),
        (INSPECTOR_PROP_ENABLE_FAILURE_COUNT, telemetry.enable_failure_count),
        (INSPECTOR_PROP_RESET_RECOVERY_COUNT, telemetry.reset_recovery_count),
        (INSPECTOR_PROP_DISCHARGE_TIMEOUT_COUNT, telemetry.discharge_timeout_count),
        (INSPECTOR_PROP_VSAFE0V_COUNT, telemetry.vsafe0v_count),
        (INSPECTOR_PROP_TRY_SNK_COUNT, telemetry.try_snk_count),
        (INSPECTOR_PROP_TRY_SNK_SINK_COUNT, telemetry.try_snk_sink_count),
    ] {
        node.record_uint(name, count);
    }
}
