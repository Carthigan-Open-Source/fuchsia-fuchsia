// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_avctp::AvcCommandType;
use fidl_fuchsia_bluetooth_avrcp::AvcPanelCommand;
use fuchsia_async as fasync;
use fuchsia_bluetooth::profile::avrcp::AvrcpService;
use fuchsia_bluetooth::types::PeerId;
use fuchsia_inspect as inspect;
use fuchsia_inspect_contrib::inspect_log;
use fuchsia_inspect_contrib::nodes::{BoundedListNode, MonotonicTimeProperty, NodeTimeExt};
use fuchsia_inspect_derive::{AttachError, Inspect};
use std::borrow::Cow;

use crate::metrics::MetricsNode;
use crate::packets::{NotificationEventId, PduId};

/// The maximum number of feature sets we store for a remote peer.
/// This is useful in the case of peer disconnecting/reconnecting, as we will
/// save the last `MAX_FEATURE_SETS` feature sets.
const MAX_FEATURE_SETS: usize = 3;

/// The maximum number of recent commands kept per peer command log in inspect.
const MAX_RECENT_COMMANDS: usize = 20;

/// Bit mask for the 7-bit AV/C panel operation ID inside a passthrough payload byte.
const PASSTHROUGH_OPERATION_ID_MASK: u8 = 0x7f;

/// Bit mask indicating a passthrough key release (0 = pressed, 1 = released).
const PASSTHROUGH_RELEASED_BIT: u8 = 0x80;

/// Identifies a known or unrecognized AVRCP PDU ID for inspect logging without
/// storing raw payload bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoggedPduId {
    Known(PduId),
    Unknown(u8),
}

impl LoggedPduId {
    pub fn from_raw(raw: u8) -> Self {
        PduId::try_from(raw).map_or(Self::Unknown(raw), Self::Known)
    }

    fn name(self) -> Cow<'static, str> {
        match self {
            Self::Known(pdu_id) => Cow::Borrowed(pdu_id.name()),
            Self::Unknown(raw) => Cow::Owned(format!("Unknown(0x{raw:02x})")),
        }
    }
}

/// Privacy-safe descriptor of an AVRCP command recorded in inspect.
///
/// Only protocol-level metadata (direction, channel, kind, command type,
/// opcode/PDU name, press/release state, notification event ID) is recorded;
/// raw byte slices and media/player strings are never logged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoggedCommand {
    /// An AV/C passthrough command on the control channel.
    Passthrough { op_id: u8, pressed: bool },
    /// A vendor-dependent AV/C command on the control channel.
    VendorDependent { command_type: AvcCommandType, pdu_id: LoggedPduId },
    /// A `RegisterNotification` vendor-dependent command on the control channel.
    RegisterNotification { event_id: NotificationEventId },
    /// An AVCTP browse channel command.
    Browse { pdu_id: LoggedPduId },
}

impl LoggedCommand {
    /// Decodes a passthrough state-and-operation byte (`state_flag | operation_id`).
    pub fn passthrough_from_byte(byte: u8) -> Self {
        Self::Passthrough {
            op_id: byte & PASSTHROUGH_OPERATION_ID_MASK,
            pressed: byte & PASSTHROUGH_RELEASED_BIT == 0,
        }
    }

    /// Creates a vendor-dependent control-channel command descriptor for a known PDU ID.
    pub fn vendor_dependent(command_type: AvcCommandType, pdu_id: PduId) -> Self {
        Self::VendorDependent { command_type, pdu_id: LoggedPduId::Known(pdu_id) }
    }

    /// Creates a `RegisterNotification` command descriptor.
    pub fn register_notification(event_id: NotificationEventId) -> Self {
        Self::RegisterNotification { event_id }
    }

    /// Creates a browse-channel command descriptor from a raw PDU ID byte.
    pub fn browse_from_raw(raw_pdu_id: u8) -> Self {
        Self::Browse { pdu_id: LoggedPduId::from_raw(raw_pdu_id) }
    }

    /// Returns `false` for high-frequency polling or framing commands that would
    /// quickly evict user-triggered actions from the bounded command list.
    fn should_record(self) -> bool {
        !matches!(
            self,
            // `bt-a2dp` polls `GetPlayStatus` (`Status`) every 2s to track playback progress.
            Self::VendorDependent {
                command_type: AvcCommandType::Status,
                pdu_id: LoggedPduId::Known(PduId::GetPlayStatus),
            }
            // Continuation commands (`Control`) are fragmentation framing rather than distinct
            // actions.
            | Self::VendorDependent {
                command_type: AvcCommandType::Control,
                pdu_id: LoggedPduId::Known(
                    PduId::RequestContinuingResponse | PduId::AbortContinuingResponse,
                ),
            }
            // `EventPlaybackPosChanged` (`Notify`) re-registers periodically during playback.
            | Self::RegisterNotification {
                event_id: NotificationEventId::EventPlaybackPosChanged,
            }
        )
    }

    fn record_to(self, node: &inspect::Node, direction: &'static str, at: fasync::BootInstant) {
        // Record `@time` on the boot timeline to match `inspect_log!` (`target_info` /
        // `controller_info` and `bt-a2dp`'s `recent_player_requests`), passing the executor's
        // `BootInstant` so tests using fake time are deterministic.
        node.record_int("@time", at.into_nanos());
        node.record_string("direction", direction);
        match self {
            Self::Passthrough { op_id, pressed } => {
                let command = match AvcPanelCommand::from_primitive(op_id) {
                    Some(cmd) => format!("{cmd:?}"),
                    None => format!("Unknown(0x{op_id:02x})"),
                };
                node.record_string("channel", "control");
                node.record_string("kind", "passthrough");
                node.record_string("command", command);
                node.record_bool("pressed", pressed);
            }
            Self::VendorDependent { command_type, pdu_id } => {
                node.record_string("channel", "control");
                node.record_string("kind", "vendor_dependent");
                node.record_string("command_type", command_type.name());
                node.record_string("command", pdu_id.name());
            }
            Self::RegisterNotification { event_id } => {
                node.record_string("channel", "control");
                node.record_string("kind", "vendor_dependent");
                node.record_string("command_type", AvcCommandType::Notify.name());
                node.record_string("command", PduId::RegisterNotification.name());
                node.record_string("event_id", event_id.name());
            }
            Self::Browse { pdu_id } => {
                node.record_string("channel", "browse");
                node.record_string("command", pdu_id.name());
            }
        }
    }
}

pub struct RemotePeerInspect {
    peer_id: PeerId,
    // Information about this peer's target and controller services.
    target_info: Option<BoundedListNode>,
    controller_info: Option<BoundedListNode>,
    /// Recent commands sent to this peer, excluding high-frequency polling/framing.
    commands: Option<BoundedListNode>,
    /// The last known connected time.
    last_connected: Option<MonotonicTimeProperty>,
    /// The shared node used to record cumulative metrics about any discovered peer.
    metrics_node: MetricsNode,
    inspect_node: inspect::Node,
}

impl Inspect for &mut RemotePeerInspect {
    fn iattach(self, parent: &inspect::Node, name: impl AsRef<str>) -> Result<(), AttachError> {
        self.inspect_node = parent.create_child(name.as_ref());
        self.inspect_node.record_string("peer_id", self.peer_id.to_string());
        self.target_info = Some(BoundedListNode::new(
            self.inspect_node.create_child("target_info"),
            MAX_FEATURE_SETS,
        ));
        self.controller_info = Some(BoundedListNode::new(
            self.inspect_node.create_child("controller_info"),
            MAX_FEATURE_SETS,
        ));
        self.commands = Some(BoundedListNode::new(
            self.inspect_node.create_child("commands"),
            MAX_RECENT_COMMANDS,
        ));
        Ok(())
    }
}

impl RemotePeerInspect {
    pub fn new(peer_id: PeerId) -> Self {
        Self {
            peer_id,
            target_info: None,
            controller_info: None,
            commands: None,
            last_connected: None,
            metrics_node: MetricsNode::default(),
            inspect_node: inspect::Node::default(),
        }
    }

    pub fn node(&self) -> &inspect::Node {
        &self.inspect_node
    }

    /// Sets this peer's node for metrics collection.
    pub fn set_metrics_node(&mut self, metrics_node: MetricsNode) {
        self.metrics_node = metrics_node;
    }

    pub fn record_target_features(&mut self, service: AvrcpService) {
        if let AvrcpService::Target { features, protocol_version, .. } = service {
            if let Some(desc) = self.target_info.as_mut() {
                inspect_log!(
                    desc,
                    features: format!("{:?}", features),
                    version: format!("{:?}", protocol_version)
                );
            }
            self.metrics_node.target_features(self.peer_id, features);
        }
    }

    pub fn record_controller_features(&mut self, service: AvrcpService) {
        if let AvrcpService::Controller { features, protocol_version, .. } = service {
            if let Some(desc) = self.controller_info.as_mut() {
                inspect_log!(
                    desc,
                    features: format!("{:?}", features),
                    version: format!("{:?}", protocol_version)
                );
            }
            self.metrics_node.controller_features(self.peer_id, features);
        }
    }

    pub fn record_connected(&mut self, at: fasync::MonotonicInstant) {
        if let Some(prop) = &self.last_connected {
            prop.set_at(at.into());
        } else {
            self.last_connected =
                Some(self.inspect_node.create_time_at("last_connected", at.into()));
        }
        self.metrics_node.control_connection();
    }

    /// Records an outgoing command sent to this peer at the boot timestamp `at`.
    /// High-frequency polling/continuation commands (see `LoggedCommand::should_record`)
    /// are omitted to prevent evicting recent actions.
    pub fn record_command_sent(&mut self, command: LoggedCommand, at: fasync::BootInstant) {
        if !command.should_record() {
            return;
        }
        if let Some(commands) = self.commands.as_mut() {
            let _ = commands.add_entry(|node| command.record_to(node, "sent", at));
        }
    }

    pub fn metrics(&self) -> &MetricsNode {
        &self.metrics_node
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_bluetooth::profile::avrcp::{
        AvrcpControllerFeatures, AvrcpProtocolVersion, AvrcpTargetFeatures,
    };

    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fuchsia_bluetooth::profile::Psm;
    use fuchsia_inspect_derive::WithInspect;

    #[test]
    fn remote_peer_inspect_tree() {
        let mut executor = fasync::TestExecutor::new();
        let inspect = inspect::Inspector::default();

        let mut peer_inspect =
            RemotePeerInspect::new(PeerId(1)).with_inspect(inspect.root(), "peer").unwrap();

        // Default inspect tree.
        assert_data_tree!(@executor executor, inspect, root: {
            peer: {
                peer_id: AnyProperty,
                commands: {},
                controller_info: {},
                target_info: {},
            }
        });

        let target_info = AvrcpService::Target {
            features: AvrcpTargetFeatures::PLAYERSETTINGS,
            psm: Psm::new(20),
            protocol_version: AvrcpProtocolVersion(1, 5),
        };
        let controller_info = AvrcpService::Controller {
            features: AvrcpControllerFeatures::CATEGORY1,
            psm: Psm::new(10),
            protocol_version: AvrcpProtocolVersion(1, 6),
        };
        // Setting the opposite feature set has no effect.
        peer_inspect.record_target_features(controller_info);
        peer_inspect.record_controller_features(target_info);
        assert_data_tree!(@executor executor, inspect, root: {
            peer: {
                peer_id: AnyProperty,
                commands: {},
                controller_info: {},
                target_info: {},
            }
        });

        peer_inspect.record_target_features(target_info);
        peer_inspect.record_controller_features(controller_info);
        assert_data_tree!(@executor executor, inspect, root: {
            peer: {
                peer_id: AnyProperty,
                commands: {},
                controller_info: {
                    "0": { "@time": AnyProperty, features: "AvrcpControllerFeatures(CATEGORY1)", version: "1.6" },
                },
                target_info: {
                    "0": { "@time": AnyProperty, features: "AvrcpTargetFeatures(PLAYERSETTINGS)", version: "1.5" },
                },
            }
        });

        let time = fasync::MonotonicInstant::from_nanos(123_456_789);
        peer_inspect.record_connected(time);
        assert_data_tree!(@executor executor, inspect, root: {
            peer: {
                peer_id: AnyProperty,
                commands: {},
                controller_info: contains {},
                target_info: contains {},
                last_connected: AnyProperty,
            }
        });
    }

    #[fuchsia::test]
    fn record_commands_sent_and_eviction() {
        let mut executor = fasync::TestExecutor::new();
        let inspect = inspect::Inspector::default();

        let mut peer_inspect =
            RemotePeerInspect::new(PeerId(1)).with_inspect(inspect.root(), "peer").unwrap();

        peer_inspect.record_command_sent(
            LoggedCommand::passthrough_from_byte(AvcPanelCommand::Play.into_primitive()),
            fasync::BootInstant::from_nanos(100),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::passthrough_from_byte(
                AvcPanelCommand::Play.into_primitive() | PASSTHROUGH_RELEASED_BIT,
            ),
            fasync::BootInstant::from_nanos(200),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::passthrough_from_byte(0x10),
            fasync::BootInstant::from_nanos(300),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(AvcCommandType::Control, PduId::SetAbsoluteVolume),
            fasync::BootInstant::from_nanos(400),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(AvcCommandType::Status, PduId::GetCapabilities),
            fasync::BootInstant::from_nanos(500),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::register_notification(NotificationEventId::EventPlaybackStatusChanged),
            fasync::BootInstant::from_nanos(600),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::browse_from_raw(u8::from(&PduId::GetFolderItems)),
            fasync::BootInstant::from_nanos(700),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::browse_from_raw(0xfe),
            fasync::BootInstant::from_nanos(800),
        );

        // Noisy / framing commands with their standard command types are filtered out.
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(AvcCommandType::Status, PduId::GetPlayStatus),
            fasync::BootInstant::from_nanos(810),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(
                AvcCommandType::Control,
                PduId::RequestContinuingResponse,
            ),
            fasync::BootInstant::from_nanos(820),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(
                AvcCommandType::Control,
                PduId::AbortContinuingResponse,
            ),
            fasync::BootInstant::from_nanos(830),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::register_notification(NotificationEventId::EventPlaybackPosChanged),
            fasync::BootInstant::from_nanos(840),
        );

        assert_data_tree!(@executor executor, inspect, root: {
            peer: contains {
                commands: {
                    "0": {
                        "@time": 100i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: true,
                    },
                    "1": {
                        "@time": 200i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Play",
                        pressed: false,
                    },
                    "2": {
                        "@time": 300i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Unknown(0x10)",
                        pressed: true,
                    },
                    "3": {
                        "@time": 400i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Control",
                        command: "SetAbsoluteVolume",
                    },
                    "4": {
                        "@time": 500i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Status",
                        command: "GetCapabilities",
                    },
                    "5": {
                        "@time": 600i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Notify",
                        command: "RegisterNotification",
                        event_id: "EventPlaybackStatusChanged",
                    },
                    "6": {
                        "@time": 700i64,
                        direction: "sent",
                        channel: "browse",
                        command: "GetFolderItems",
                    },
                    "7": {
                        "@time": 800i64,
                        direction: "sent",
                        channel: "browse",
                        command: "Unknown(0xfe)",
                    },
                },
            }
        });

        // Push 14 more entries (total 22) so capacity (MAX_RECENT_COMMANDS = 20) evicts "0" and
        // "1".
        for idx in 0..14usize {
            let nanos = 900 + (idx as i64) * 100;
            peer_inspect.record_command_sent(
                LoggedCommand::passthrough_from_byte(AvcPanelCommand::Pause.into_primitive()),
                fasync::BootInstant::from_nanos(nanos),
            );
        }

        assert_data_tree!(@executor executor, inspect, root: {
            peer: contains {
                commands: {
                    "2": contains { "@time": 300i64, direction: "sent", command: "Unknown(0x10)" },
                    "3": contains { "@time": 400i64, direction: "sent", command: "SetAbsoluteVolume" },
                    "4": contains { "@time": 500i64, direction: "sent", command: "GetCapabilities" },
                    "5": contains { "@time": 600i64, direction: "sent", command: "RegisterNotification" },
                    "6": contains { "@time": 700i64, direction: "sent", command: "GetFolderItems" },
                    "7": contains { "@time": 800i64, direction: "sent", command: "Unknown(0xfe)" },
                    "8": {
                        "@time": 900i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Pause",
                        pressed: true,
                    },
                    "9": contains { "@time": 1000i64, direction: "sent", command: "Pause" },
                    "10": contains { "@time": 1100i64, direction: "sent", command: "Pause" },
                    "11": contains { "@time": 1200i64, direction: "sent", command: "Pause" },
                    "12": contains { "@time": 1300i64, direction: "sent", command: "Pause" },
                    "13": contains { "@time": 1400i64, direction: "sent", command: "Pause" },
                    "14": contains { "@time": 1500i64, direction: "sent", command: "Pause" },
                    "15": contains { "@time": 1600i64, direction: "sent", command: "Pause" },
                    "16": contains { "@time": 1700i64, direction: "sent", command: "Pause" },
                    "17": contains { "@time": 1800i64, direction: "sent", command: "Pause" },
                    "18": contains { "@time": 1900i64, direction: "sent", command: "Pause" },
                    "19": contains { "@time": 2000i64, direction: "sent", command: "Pause" },
                    "20": contains { "@time": 2100i64, direction: "sent", command: "Pause" },
                    "21": {
                        "@time": 2200i64,
                        direction: "sent",
                        channel: "control",
                        kind: "passthrough",
                        command: "Pause",
                        pressed: true,
                    },
                },
            }
        });
    }

    #[fuchsia::test]
    fn non_standard_command_types_are_not_filtered() {
        let mut executor = fasync::TestExecutor::new();
        let inspect = inspect::Inspector::default();
        let mut peer_inspect =
            RemotePeerInspect::new(PeerId(4)).with_inspect(inspect.root(), "peer").unwrap();

        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(AvcCommandType::Control, PduId::GetPlayStatus),
            fasync::BootInstant::from_nanos(10),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(
                AvcCommandType::Status,
                PduId::RequestContinuingResponse,
            ),
            fasync::BootInstant::from_nanos(20),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(AvcCommandType::Status, PduId::AbortContinuingResponse),
            fasync::BootInstant::from_nanos(30),
        );
        peer_inspect.record_command_sent(
            LoggedCommand::vendor_dependent(AvcCommandType::Control, PduId::RegisterNotification),
            fasync::BootInstant::from_nanos(40),
        );

        assert_data_tree!(@executor executor, inspect, root: {
            peer: contains {
                commands: {
                    "0": {
                        "@time": 10i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Control",
                        command: "GetPlayStatus",
                    },
                    "1": {
                        "@time": 20i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Status",
                        command: "RequestContinuingResponse",
                    },
                    "2": {
                        "@time": 30i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Status",
                        command: "AbortContinuingResponse",
                    },
                    "3": {
                        "@time": 40i64,
                        direction: "sent",
                        channel: "control",
                        kind: "vendor_dependent",
                        command_type: "Control",
                        command: "RegisterNotification",
                    },
                },
            }
        });
    }

    #[fuchsia::test]
    fn record_command_sent_before_attach_is_noop() {
        let mut peer_inspect = RemotePeerInspect::new(PeerId(2));
        peer_inspect.record_command_sent(
            LoggedCommand::passthrough_from_byte(AvcPanelCommand::Play.into_primitive()),
            fasync::BootInstant::from_nanos(42),
        );
    }
}
