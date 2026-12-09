// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_rfcomm::{DLCI, Role, ServerChannel};
use fuchsia_bluetooth::types::PeerId;

use crate::rfcomm::diagnostics::{DataStream, Diagnostics, StringProperty, UintProperty};
use crate::rfcomm::session::channel::{Credits, FlowControlMode};
use crate::rfcomm::session::multiplexer::SessionParameters;

pub(crate) const FLOW_CONTROLLER: &str = "flow_controller";
pub(crate) const CREDIT_FLOW_CONTROL: &str = "Credit-Based";
const NO_FLOW_CONTROL: &str = "None";

/// Helper function that fulfills the role of the `Display` trait for the `Role` type.
fn role_to_display_str(role: Role) -> &'static str {
    match role {
        Role::Unassigned => "Unassigned",
        Role::Negotiating => "Negotiating",
        Role::Responder => "Responder",
        Role::Initiator => "Initiator",
    }
}

/// Sets `prop` to `value`, creating it under `node` if it doesn't exist yet.
fn set_or_create_uint<D: Diagnostics>(
    prop: &mut Option<D::Uint>,
    node: &D,
    name: &str,
    value: u64,
) {
    match prop {
        Some(prop) => prop.set(value),
        None => *prop = Some(node.create_uint(name, value)),
    }
}

/// Inspect state for the flow controller of an RFCOMM channel, recorded in a [`Diagnostics`]
/// scope. Tracks the credits and the data transferred in each direction.
pub struct FlowControllerInspect<D: Diagnostics> {
    /// Local and remote credit counts. Only present for credit-based flow control.
    credits: Option<(D::Uint, D::Uint)>,
    /// Tracks the data received from the remote peer.
    inbound: Option<D::DataStream>,
    /// Tracks the data sent to the remote peer.
    outbound: Option<D::DataStream>,
    _diagnostics: D,
}

impl<D: Diagnostics> FlowControllerInspect<D> {
    pub fn new(parent: &D, name: &str, flow_control: FlowControlMode) -> Self {
        let diagnostics = parent.create_child(name);
        let credits = match flow_control {
            FlowControlMode::None => {
                diagnostics.record_string("controller_type", "simple");
                None
            }
            FlowControlMode::CreditBased(credits) => {
                diagnostics.record_string("controller_type", "credit_flow");
                Some((
                    diagnostics.create_uint("local_credits", credits.local() as u64),
                    diagnostics.create_uint("remote_credits", credits.remote() as u64),
                ))
            }
        };
        let inbound = Some(diagnostics.create_data_stream("inbound_stream"));
        let outbound = Some(diagnostics.create_data_stream("outbound_stream"));
        Self { credits, inbound, outbound, _diagnostics: diagnostics }
    }

    pub fn set_credits(&mut self, credits: Credits) {
        if let Some((local, remote)) = &self.credits {
            local.set(credits.local() as u64);
            remote.set(credits.remote() as u64);
        }
    }

    pub fn record_inbound_transfer(&mut self, bytes: usize) {
        if let Some(inbound) = &mut self.inbound {
            inbound.record_transferred(bytes);
        }
    }

    pub fn record_outbound_transfer(&mut self, bytes: usize) {
        if let Some(outbound) = &mut self.outbound {
            outbound.record_transferred(bytes);
        }
    }
}

/// The default value is not attached to any parent and records nothing.
impl<D: Diagnostics> Default for FlowControllerInspect<D> {
    fn default() -> Self {
        Self { credits: None, inbound: None, outbound: None, _diagnostics: D::default() }
    }
}

impl<D: Diagnostics> std::fmt::Debug for FlowControllerInspect<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowControllerInspect").finish_non_exhaustive()
    }
}

/// Inspect state for an RFCOMM DLC channel, recorded in a [`Diagnostics`] scope.
pub struct SessionChannelInspect<D: Diagnostics> {
    /// The initial local credit amount (if applicable).
    initial_local_credits: Option<D::Uint>,
    /// The initial remote credit amount (if applicable).
    initial_remote_credits: Option<D::Uint>,
    /// The negotiated maximum frame size for this channel.
    max_packet_size: Option<D::Uint>,
    diagnostics: D,
}

impl<D: Diagnostics> SessionChannelInspect<D> {
    pub fn new(parent: &D, name: &str, dlci: DLCI) -> Self {
        let diagnostics = parent.create_child(name);
        diagnostics.record_uint("dlci", u8::from(dlci) as u64);
        let server_channel = ServerChannel::try_from(dlci).map_or(0, u8::from);
        diagnostics.record_uint("server_channel", server_channel as u64);
        Self {
            initial_local_credits: None,
            initial_remote_credits: None,
            max_packet_size: None,
            diagnostics,
        }
    }

    pub fn set_parameters(&mut self, size: u16, flow_control: FlowControlMode) {
        set_or_create_uint(
            &mut self.max_packet_size,
            &self.diagnostics,
            "max_packet_size",
            size as u64,
        );
        match flow_control {
            FlowControlMode::CreditBased(credits) => {
                set_or_create_uint(
                    &mut self.initial_local_credits,
                    &self.diagnostics,
                    "initial_local_credits",
                    credits.local() as u64,
                );
                set_or_create_uint(
                    &mut self.initial_remote_credits,
                    &self.diagnostics,
                    "initial_remote_credits",
                    credits.remote() as u64,
                );
            }
            FlowControlMode::None => {
                self.initial_local_credits = None;
                self.initial_remote_credits = None;
            }
        }
    }

    /// Creates the inspect node for the flow controller of this channel.
    pub fn create_flow_controller_inspect(
        &self,
        flow_control: FlowControlMode,
    ) -> FlowControllerInspect<D> {
        FlowControllerInspect::new(&self.diagnostics, FLOW_CONTROLLER, flow_control)
    }
}

/// The default value is not attached to any parent and records nothing.
impl<D: Diagnostics> Default for SessionChannelInspect<D> {
    fn default() -> Self {
        Self::new(&D::default(), "", DLCI::MUX_CONTROL_DLCI)
    }
}

impl<D: Diagnostics> std::fmt::Debug for SessionChannelInspect<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionChannelInspect").finish_non_exhaustive()
    }
}

/// Inspect state for the multiplexer of an RFCOMM session, recorded in a [`Diagnostics`] scope.
pub struct SessionMultiplexerInspect<D: Diagnostics> {
    /// The current role of the multiplexer.
    role: D::Str,
    /// The flow control parameter of the multiplexer. Present once negotiated.
    flow_control: Option<D::Str>,
    diagnostics: D,
}

impl<D: Diagnostics> SessionMultiplexerInspect<D> {
    pub fn new(parent: &D, name: &str, default_max_packet_size: u16) -> Self {
        let diagnostics = parent.create_child(name);
        let role = diagnostics.create_string("role", role_to_display_str(Role::Unassigned));
        diagnostics.record_uint("default_max_packet_size", default_max_packet_size as u64);
        Self { role, flow_control: None, diagnostics }
    }

    /// Set the role in inspect. This should only be called when the role changes.
    pub fn set_role(&mut self, role: Role) {
        self.role.set(role_to_display_str(role));
    }

    pub fn set_session_parameters(&mut self, parameters: SessionParameters) {
        let flow_control =
            if parameters.credit_based_flow { CREDIT_FLOW_CONTROL } else { NO_FLOW_CONTROL };
        match &self.flow_control {
            Some(prop) => prop.set(flow_control),
            None => {
                self.flow_control =
                    Some(self.diagnostics.create_string("flow_control", flow_control))
            }
        }
    }

    /// Creates a uniquely named inspect node for the channel with `dlci`.
    pub fn create_channel_inspect(&self, dlci: DLCI) -> SessionChannelInspect<D> {
        SessionChannelInspect::new(&self.diagnostics, &D::unique_name("channel_"), dlci)
    }
}

/// The default value is not attached to any parent and records nothing.
impl<D: Diagnostics> Default for SessionMultiplexerInspect<D> {
    fn default() -> Self {
        Self::new(&D::default(), "", 0)
    }
}

impl<D: Diagnostics> std::fmt::Debug for SessionMultiplexerInspect<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionMultiplexerInspect").finish_non_exhaustive()
    }
}

/// Inspect state for an RFCOMM session with a peer, recorded in a [`Diagnostics`] scope.
pub struct SessionInspect<D: Diagnostics> {
    /// Whether the Session is currently connected to a peer.
    connected: D::Str,
    diagnostics: D,
}

impl<D: Diagnostics> SessionInspect<D> {
    pub fn new(parent: &D, name: &str) -> Self {
        let diagnostics = parent.create_child(name);
        let connected = diagnostics.create_string("connected", "Connected");
        Self { connected, diagnostics }
    }

    /// Creates the inspect node for the multiplexer of this session.
    pub fn create_multiplexer_inspect(
        &self,
        default_max_packet_size: u16,
    ) -> SessionMultiplexerInspect<D> {
        SessionMultiplexerInspect::new(&self.diagnostics, "multiplexer", default_max_packet_size)
    }

    pub fn disconnect(&mut self) {
        self.connected.set("Disconnected");
    }
}

/// The default value is not attached to any parent and records nothing.
impl<D: Diagnostics> Default for SessionInspect<D> {
    fn default() -> Self {
        Self::new(&D::default(), "")
    }
}

impl<D: Diagnostics> std::fmt::Debug for SessionInspect<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInspect").finish_non_exhaustive()
    }
}

/// Inspect state for the RFCOMM server, under which peer sessions and advertised channels are
/// recorded.
pub struct RfcommServerInspect<D: Diagnostics> {
    /// The sessions with each connected peer.
    peers: D,
    diagnostics: D,
}

impl<D: Diagnostics> RfcommServerInspect<D> {
    pub fn new(parent: &D, name: &str) -> Self {
        let diagnostics = parent.create_child(name);
        let peers = diagnostics.create_child("peers");
        Self { peers, diagnostics }
    }

    /// Creates the inspect node for the RFCOMM server channels registered by clients.
    pub fn create_clients_inspect(&self) -> ClientsInspect<D> {
        ClientsInspect::new(&self.diagnostics, "advertised_channels")
    }

    /// Creates the inspect node for the session with `peer_id`.
    pub fn create_session_inspect(&self, peer_id: PeerId) -> SessionInspect<D> {
        SessionInspect::new(&self.peers, &peer_id.to_string())
    }
}

/// The default value is not attached to any parent and records nothing.
impl<D: Diagnostics> Default for RfcommServerInspect<D> {
    fn default() -> Self {
        Self::new(&D::default(), "")
    }
}

impl<D: Diagnostics> std::fmt::Debug for RfcommServerInspect<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RfcommServerInspect").finish_non_exhaustive()
    }
}

/// Inspect state for the RFCOMM server channels that clients have registered.
pub struct ClientsInspect<D: Diagnostics> {
    diagnostics: D,
}

impl<D: Diagnostics> ClientsInspect<D> {
    pub fn new(parent: &D, name: &str) -> Self {
        Self { diagnostics: parent.create_child(name) }
    }

    /// Records a registration for `channel`. The entry is removed when the returned value is
    /// dropped.
    pub fn register_channel(&self, channel: ServerChannel) -> ChannelRegistrationInspect<D> {
        let channel_number = self
            .diagnostics
            .create_uint(&D::unique_name("channel_number"), u8::from(channel) as u64);
        ChannelRegistrationInspect { _channel_number: channel_number }
    }
}

/// The default value is not attached to any parent and records nothing.
impl<D: Diagnostics> Default for ClientsInspect<D> {
    fn default() -> Self {
        Self::new(&D::default(), "")
    }
}

impl<D: Diagnostics> std::fmt::Debug for ClientsInspect<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientsInspect").finish_non_exhaustive()
    }
}

/// Inspect entry for one registered RFCOMM server channel. It is removed when dropped.
pub struct ChannelRegistrationInspect<D: Diagnostics> {
    _channel_number: D::Uint,
}

impl<D: Diagnostics> std::fmt::Debug for ChannelRegistrationInspect<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelRegistrationInspect").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use diagnostics_assertions::assert_data_tree;

    use crate::rfcomm::test_util::inspect;

    #[fuchsia::test]
    async fn session_inspect_tree() {
        let inspect = inspect::Inspector::default();

        let mut session_inspect = SessionInspect::new(inspect.root(), "session");

        // Default inspect tree.
        assert_data_tree!(inspect, root: {
            session: {
                connected: "Connected",
            }
        });

        // Inspect when disconnected.
        session_inspect.disconnect();
        assert_data_tree!(inspect, root: {
            session: {
                connected: "Disconnected",
            }
        });
    }

    #[fuchsia::test]
    async fn session_multiplexer_inspect_tree() {
        let inspect = inspect::Inspector::default();

        let mut multiplexer = SessionMultiplexerInspect::new(inspect.root(), "multiplexer", 99);

        // Default inspect tree.
        assert_data_tree!(inspect, root: {
            multiplexer: {
                role: "Unassigned",
                default_max_packet_size: 99u64,
            }
        });

        // Inspect with a different role and parameters.
        let parameters = SessionParameters { credit_based_flow: true };
        multiplexer.set_role(Role::Initiator);
        multiplexer.set_session_parameters(parameters);
        assert_data_tree!(inspect, root: {
            multiplexer: {
                role: "Initiator",
                flow_control: CREDIT_FLOW_CONTROL,
                default_max_packet_size: 99u64,
            }
        });
    }

    #[fuchsia::test]
    async fn session_channel_inspect_tree() {
        let inspect = inspect::Inspector::default();

        // The multiplexer control channel has no server channel.
        let channel = SessionChannelInspect::new(inspect.root(), "channel", DLCI::MUX_CONTROL_DLCI);
        assert_data_tree!(inspect, root: {
            channel: {
                dlci: 0u64,
                server_channel: 0u64,
            }
        });
        drop(channel);

        // Inspect with a DLCI.
        let mut channel =
            SessionChannelInspect::new(inspect.root(), "channel", DLCI::try_from(8).unwrap());
        assert_data_tree!(inspect, root: {
            channel: {
                dlci: 8u64,
                server_channel: 4u64,
            }
        });

        // Parameters are set with credit flow control.
        channel.set_parameters(1024, FlowControlMode::CreditBased(Credits::new(10, 19)));
        assert_data_tree!(inspect, root: {
            channel: {
                dlci: 8u64,
                server_channel: 4u64,
                initial_local_credits: 10u64,
                initial_remote_credits: 19u64,
                max_packet_size: 1024u64,
            }
        });

        // Parameters are changed with no flow control, don't expect credits in the updated tree
        channel.set_parameters(500, FlowControlMode::None);
        assert_data_tree!(inspect, root: {
            channel: {
                dlci: 8u64,
                server_channel: 4u64,
                max_packet_size: 500u64,
            }
        });
    }

    #[test]
    fn flow_controller_inspect_default_is_noop() {
        // Default must not create Fuchsia data streams or require an active executor.
        let mut fc = FlowControllerInspect::<inspect::Node>::default();
        fc.set_credits(Credits::new(1, 2));
        fc.record_inbound_transfer(10);
        fc.record_outbound_transfer(20);
    }
}
