// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Inspect property keys and snapshot recording for [`crate::TypecPort`].

use crate::port::DebounceDirection;
use crate::runner::PortState;

const INSPECTOR_PROP_IS_CONNECTED: &str = "is_connected";
const INSPECTOR_PROP_LAST_UPDATED_TIME_NS: &str = "last_updated_time_ns";
const INSPECTOR_PROP_CC1_STATE: &str = "cc1_state";
const INSPECTOR_PROP_CC2_STATE: &str = "cc2_state";
const INSPECTOR_PROP_TYPEC_STATE: &str = "typec_state";
const INSPECTOR_PROP_ACTIVE_DEBOUNCE_DIRECTION: &str = "active_debounce_direction";
const INSPECTOR_PROP_ATTACH_COUNT: &str = "attach_count";
const INSPECTOR_PROP_DISCONNECT_COUNT: &str = "disconnect_count";
const INSPECTOR_PROP_DEBOUNCE_CANCELLED_COUNT: &str = "debounce_cancelled_count";
const INSPECTOR_PROP_SINK_RP_LEVEL: &str = "sink_rp_level";
const INSPECTOR_PROP_PENDING_TIMER: &str = "pending_timer";
const INSPECTOR_PROP_RP_CHANGE_COUNT: &str = "rp_change_count";
const INSPECTOR_PROP_SINK_ATTACH_FAILURE_COUNT: &str = "sink_attach_failure_count";
const INSPECTOR_PROP_SOURCE_ATTACH_FAILURE_COUNT: &str = "source_attach_failure_count";

/// Records the port's Type-C state and debounce telemetry properties onto `node`.
pub(crate) fn record(state: &PortState, node: &fuchsia_inspect::Node) {
    let machine = &state.machine;
    let typec_state = machine.typec_state();
    node.record_bool(INSPECTOR_PROP_IS_CONNECTED, typec_state.is_attached());
    node.record_int(
        INSPECTOR_PROP_LAST_UPDATED_TIME_NS,
        machine.telemetry.last_updated_time.into_nanos(),
    );
    let cc = machine.visible_cc_status();
    node.record_string(INSPECTOR_PROP_CC1_STATE, cc.cc1.as_str());
    node.record_string(INSPECTOR_PROP_CC2_STATE, cc.cc2.as_str());
    node.record_string(INSPECTOR_PROP_TYPEC_STATE, typec_state.as_str());
    let direction = state.active_direction().map_or("none", DebounceDirection::as_str);
    node.record_string(INSPECTOR_PROP_ACTIVE_DEBOUNCE_DIRECTION, direction);
    node.record_uint(INSPECTOR_PROP_ATTACH_COUNT, machine.telemetry.attach_count);
    node.record_uint(INSPECTOR_PROP_DISCONNECT_COUNT, machine.telemetry.disconnect_count);
    node.record_uint(
        INSPECTOR_PROP_DEBOUNCE_CANCELLED_COUNT,
        machine.telemetry.debounce_cancelled_count,
    );
    if let Some(rp) = machine.sink_rp_level() {
        node.record_string(INSPECTOR_PROP_SINK_RP_LEVEL, rp.as_str());
    }
    node.record_string(INSPECTOR_PROP_PENDING_TIMER, state.pending_timer());
    node.record_uint(INSPECTOR_PROP_RP_CHANGE_COUNT, machine.telemetry.rp_change_count);
    node.record_uint(
        INSPECTOR_PROP_SINK_ATTACH_FAILURE_COUNT,
        machine.telemetry.sink_attach_failure_count,
    );
    node.record_uint(
        INSPECTOR_PROP_SOURCE_ATTACH_FAILURE_COUNT,
        machine.telemetry.source_attach_failure_count,
    );
}
