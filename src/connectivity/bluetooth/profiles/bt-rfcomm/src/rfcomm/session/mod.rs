// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::format_err;
use bt_rfcomm::frame::mux_commands::*;
use bt_rfcomm::frame::{CommandResponse, Frame, FrameData, FrameParseError, UIHData, UserData};
use bt_rfcomm::{DLCI, Role, ServerChannel, max_packet_size_from_l2cap_mtu};
use fidl_fuchsia_bluetooth::ErrorCode;
use fuchsia_bluetooth::types::PeerId;
use futures::channel::mpsc;
use futures::future::{AbortHandle, BoxFuture, Fuse, FusedFuture, abortable, pending, poll_fn};
use futures::lock::Mutex;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, SinkExt, StreamExt, select};
use log::{error, info, trace, warn};
use packet_encoding::Encodable;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};

/// RFCOMM channels used to communicate with profile clients.
pub(super) mod channel;

/// The multiplexer that manages RFCOMM channels for this session.
pub(super) mod multiplexer;

use self::channel::{ChannelRunner, FlowControlledData};
use self::multiplexer::{DlcNegotiationParameters, SessionMultiplexer, SessionParameters};
use crate::rfcomm::diagnostics::Diagnostics;
use crate::rfcomm::inspect::SessionInspect;
use crate::rfcomm::transport::BrEdrChannel;
use crate::rfcomm::types::Error;

/// A function used to relay an opened inbound RFCOMM channel to a local client.
pub(super) type ChannelOpenedFn<C> =
    Box<dyn Fn(ServerChannel, C) -> BoxFuture<'static, Result<(), anyhow::Error>> + Send + Sync>;

/// Callback invoked with the result of an outbound RFCOMM channel request initiated by a local
/// client.
///
/// Returning `Err` closes the local DLC. The callback runs synchronously while holding the session
/// lock, so implementations must not block or call back into `RfcommServer` or `Session`.
pub type OutboundChannelFn<C> =
    Box<dyn FnOnce(Result<C, ErrorCode>) -> Result<(), anyhow::Error> + Send + Sync>;

/// Maintains the set of outstanding frames that have been sent to the remote peer.
/// Provides an API for inserting and removing sent Frames that expect a response.
struct OutstandingFrames {
    /// Outstanding command frames that have been sent to the remote peer and are awaiting
    /// responses. These are non-UIH frames. Per GSM 7.10 5.4.4.1, there shall only be one
    /// such outstanding command frame per DLCI.
    commands: HashMap<DLCI, Frame>,

    /// Outstanding mux command frames that have been sent to the remote peer and are awaiting
    /// responses. Per RFCOMM 5.5, there can be multiple outstanding mux command frames
    /// awaiting responses. However, there can only be one of each type per DLCI. Some
    /// MuxCommands are associated with a DLCI - we uniquely identify such a command by it's
    /// optional DLCI and command type. See the `mux_commands` mod for more details.
    mux_commands: HashMap<MuxCommandIdentifier, MuxCommand>,
}

impl OutstandingFrames {
    pub fn new() -> Self {
        Self { commands: HashMap::new(), mux_commands: HashMap::new() }
    }

    /// Potentially registers a new `frame` with the `OutstandingFrames` manager. Returns
    /// true if the frame requires a response and is registered, false if no response
    /// is needed, or an error if the frame was unable to be processed.
    pub fn register_frame(&mut self, frame: &Frame) -> Result<bool, Error> {
        // We don't care about Response frames as we don't expect a response for them.
        if frame.command_response == CommandResponse::Response {
            return Ok(false);
        }

        // MuxCommands are a special case. Namely, there cannot be multiple outstanding
        // MuxCommands of the same type on the same DLCI. Our implementation will not
        // attempt to send duplicate MuxCommands.
        if let FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(data)) = &frame.data {
            return match self.mux_commands.entry(data.identifier()) {
                Entry::Occupied(_) => Err(Error::Other(format_err!("MuxCommand outstanding"))),
                Entry::Vacant(entry) => {
                    let _ = entry.insert(data.clone());
                    Ok(true)
                }
            };
        }

        // There can be multiple outstanding user data frames as no response is required.
        if let FrameData::UnnumberedInfoHeaderCheck(UIHData::User(_)) = &frame.data {
            return Ok(false);
        }

        // Otherwise, it's a non-UIH frame. We only care about frames that require a
        // response (i.e Command frames with the P bit set).
        // See GSM 5.4.4.1 and 5.4.4.2 for the exact interpretation of the poll_final bit.
        if frame.poll_final {
            if self.commands.contains_key(&frame.dlci) {
                // There can only be one outstanding command frame with P/F = 1 per
                // DLCI.
                return Err(Error::Other(format_err!("Command Frame outstanding")));
            }
            let _ = self.commands.insert(frame.dlci, frame.clone());
            return Ok(true);
        }
        Ok(false)
    }

    /// Returns true if there is an outstanding command frame for the provided `dlci`.
    pub fn has_command(&self, dlci: &DLCI) -> bool {
        self.commands.contains_key(dlci)
    }

    /// Attempts to find and remove the outstanding command frame associated with
    /// the provided `dlci`. Returns None if no such frame exists.
    pub fn remove_frame(&mut self, dlci: &DLCI) -> Option<Frame> {
        self.commands.remove(dlci)
    }

    /// Attempts to find and remove the outstanding MuxCommand associated with the
    /// provided `key`. Returns None if no such MuxCommand exists.
    pub fn remove_mux_command(&mut self, key: &MuxCommandIdentifier) -> Option<MuxCommand> {
        self.mux_commands.remove(key)
    }
}

/// The session-level event produced by handling an incoming RFCOMM frame.
#[derive(Debug)]
enum SessionEvent {
    /// The frame was handled normally and the session should keep running.
    Continue,
    /// A new data link connection (DLC) was established and its [`ChannelRunner`] should be
    /// driven concurrently with the session.
    NewDLC(ChannelRunner),
    /// The RFCOMM multiplexer control channel was disconnected and the session should shut down.
    Terminate,
}

/// Internal state machine for an RFCOMM [`Session`].
///
/// Parses and handles incoming RFCOMM frames, maintains multiplexer state and role, and
/// multiplexes opened RFCOMM channels. Outgoing frames are sent via `outgoing_frame_sender`.
struct SessionInner<C: BrEdrChannel, D: Diagnostics> {
    /// The session multiplexer that manages the current state of the session and any opened
    /// RFCOMM channels.
    multiplexer: SessionMultiplexer<C, D>,
    /// Outstanding frames that have been sent to the remote peer and are awaiting responses.
    outstanding_frames: OutstandingFrames,
    /// Open channel requests that are waiting for either multiplexer startup, parameter
    /// negotiation, or channel establishment to complete.
    pending_channels: HashMap<ServerChannel, OutboundChannelFn<C>>,
    /// Sender used to relay outgoing frames to be sent to the remote peer.
    outgoing_frame_sender: mpsc::Sender<Frame>,
    /// The channel opened callback that is called anytime a new RFCOMM channel is opened. The
    /// `SessionInner` will relay the client end of the channel to this closure.
    channel_opened_fn: ChannelOpenedFn<C>,
    /// The inspect node for this object.
    inspect: SessionInspect<D>,
}

impl<C: BrEdrChannel, D: Diagnostics> SessionInner<C, D> {
    /// Creates and returns an RFCOMM `SessionInner` that represents a Session between this device
    /// and a remote peer.
    /// `max_packet_size` is the maximum RFCOMM packet size that can be sent over the underlying
    /// L2CAP transport.
    /// `outgoing_frame_sender` is used to relay RFCOMM frames to be sent to the remote peer.
    /// `channel_opened_fn` is used by the `SessionInner` to relay peer-opened RFCOMM channels to
    /// local clients.
    pub fn create(
        max_packet_size: u16,
        outgoing_frame_sender: mpsc::Sender<Frame>,
        channel_opened_fn: ChannelOpenedFn<C>,
        channel_config: C::Config,
    ) -> Self {
        Self {
            multiplexer: SessionMultiplexer::create(max_packet_size, channel_config),
            outstanding_frames: OutstandingFrames::new(),
            pending_channels: HashMap::new(),
            outgoing_frame_sender,
            channel_opened_fn,
            inspect: SessionInspect::default(),
        }
    }

    /// Records the state of this session and its multiplexer in `inspect`.
    fn attach_inspect(&mut self, inspect: SessionInspect<D>) {
        self.inspect = inspect;
        self.attach_multiplexer_inspect();
    }

    /// Records the state of the multiplexer under this session's inspect node.
    fn attach_multiplexer_inspect(&mut self) {
        let max_packet_size = self.multiplexer.default_max_packet_size();
        self.multiplexer.attach_inspect(self.inspect.create_multiplexer_inspect(max_packet_size));
    }

    /// Resets the multiplexer to its initial state and gives it a fresh inspect node under this
    /// session.
    fn reset_multiplexer(&mut self) {
        self.multiplexer.reset();
        self.attach_multiplexer_inspect();
    }

    fn multiplexer(&mut self) -> &mut SessionMultiplexer<C, D> {
        &mut self.multiplexer
    }

    fn role(&self) -> Role {
        self.multiplexer.role()
    }

    /// Returns true if credit-based flow control is enabled for this session.
    fn credit_based_flow(&self) -> bool {
        self.multiplexer.credit_based_flow()
    }

    #[cfg(test)]
    fn session_parameters(&self) -> SessionParameters {
        self.multiplexer.parameters()
    }

    #[cfg(test)]
    fn session_parameters_negotiated(&self) -> bool {
        self.multiplexer.parameters_negotiated()
    }

    /// Establishes the SessionChannel for the provided `dlci`, relays the application end to the
    /// local client, and returns its [`ChannelRunner`] on success.
    async fn establish_session_channel(&mut self, dlci: DLCI) -> Option<ChannelRunner> {
        let server_channel = dlci.try_into().unwrap();
        let user_data_sender = self.outgoing_frame_sender.clone();
        match self.multiplexer().establish_session_channel(dlci, user_data_sender) {
            Ok((channel, runner)) => {
                let result = if dlci.initiator(self.role()).expect("should be valid") {
                    self.relay_outbound_channel_result_to_client(server_channel, Ok(channel))
                } else {
                    self.relay_inbound_channel_to_client(server_channel, channel).await
                };
                if let Err(e) = result {
                    warn!("Couldn't relay channel to client: {e:?}");
                    // Close the local end of the RFCOMM channel.
                    let _ = self.multiplexer().close_session_channel(&dlci);
                    return None;
                }
                trace!(server_channel:%, dlci:%; "Established RFCOMM channel");
                Some(runner)
            }
            Err(e) => {
                warn!(server_channel:%; "Couldn't establish DLCI {dlci:?}: {e:?}");
                None
            }
        }
    }

    /// Processes the pending open channel request for the provided `server_channel`.
    async fn process_channel_pending_parameter_negotiation(
        &mut self,
        server_channel: ServerChannel,
    ) -> Result<(), Error> {
        if !self.multiplexer().started() {
            return Err(Error::MultiplexerNotStarted);
        }

        if let Some(channel_open_fn) = self.pending_channels.remove(&server_channel) {
            if let Err(e) = self.open_remote_channel(server_channel, channel_open_fn).await {
                warn!(server_channel:%; "Error opening remote channel: {e:?}");
            }
        }
        Ok(())
    }

    /// Processes all of the pending open channel requests that are waiting for multiplexer startup
    /// to complete.
    async fn process_channels_pending_startup(&mut self) -> Result<(), Error> {
        if !self.multiplexer().started() {
            return Err(Error::MultiplexerNotStarted);
        }

        let outstanding_channels = std::mem::take(&mut self.pending_channels);
        for (server_channel, channel_open_fn) in outstanding_channels {
            trace!(server_channel:%; "Processing RFCOMM open channel request.");
            if let Err(e) = self.open_remote_channel(server_channel, channel_open_fn).await {
                warn!(server_channel:%; "Error opening remote channel: {e:?}");
            }
        }
        Ok(())
    }

    /// Cancels all pending channel requests that are waiting for multiplexer startup,
    /// parameter negotiation, or establishment to complete.
    fn cancel_pending_channels(&mut self) {
        let outstanding_requests = std::mem::take(&mut self.pending_channels);
        for (_, callback) in outstanding_requests {
            // Result of the callback irrelevant as it means there is an issue with the client.
            let _ = callback(Err(ErrorCode::Canceled));
        }
    }

    /// Handles a parameter negotiation command/response for the Session and specified DLC.
    /// Returns the negotiated max frame size and initial remote credits (if applicable).
    fn handle_parameter_negotiation(
        &mut self,
        params: &ParameterNegotiationParams,
    ) -> DlcNegotiationParameters {
        // Update the session-specific parameters.
        let _ = self.multiplexer().negotiate_session_parameters(SessionParameters {
            credit_based_flow: params.credit_based_flow(),
        });

        // Update the channel-specific parameters.
        self.multiplexer().negotiate_channel_parameters(
            params.dlci,
            DlcNegotiationParameters {
                max_frame_size: params.max_frame_size,
                initial_credits: params.initial_credits,
            },
        )
    }

    /// Relays the outbound `channel_result` for the provided `server_channel` to the local client
    /// who requested it. Returns an error if delivery fails or if there is no such client.
    fn relay_outbound_channel_result_to_client(
        &mut self,
        server_channel: ServerChannel,
        channel_result: Result<C, ErrorCode>,
    ) -> Result<(), Error> {
        if let Some(callback) = self.pending_channels.remove(&server_channel) {
            return callback(channel_result).map_err(|e| Error::Other(format_err!("{e:?}").into()));
        }
        Err(Error::Other(format_err!("No outstanding client for: {server_channel:?}").into()))
    }

    /// Relays the inbound `channel` opened for the provided `server_channel` to the local clients
    /// of the session. Returns the status of the delivery.
    async fn relay_inbound_channel_to_client(
        &self,
        server_channel: ServerChannel,
        channel: C,
    ) -> Result<(), Error> {
        (self.channel_opened_fn)(server_channel, channel)
            .await
            .map_err(|e| format_err!("{e:?}").into())
    }

    /// Attempts to initiate multiplexer startup by sending an SABM command over the
    /// Mux Control DLCI.
    async fn start_multiplexer(&mut self) -> Result<(), Error> {
        if let Err(e) = self.multiplexer().begin_startup() {
            warn!(role:? = self.role(); "Multiplexer already started");
            return Err(e);
        }

        // Send the SABM command to initiate mux startup with the remote peer.
        self.send_sabm_command(DLCI::MUX_CONTROL_DLCI).await;
        Ok(())
    }

    /// Attempts to initiate the parameter negotiation (PN) procedure as defined in RFCOMM 5.5.3
    /// for the given `dlci`.
    async fn start_parameter_negotiation(&mut self, dlci: DLCI) -> Result<(), Error> {
        if !self.multiplexer().started() {
            warn!(role:? = self.role(); "ParameterNegotiation request before multiplexer startup");
            return Err(Error::MultiplexerNotStarted);
        }

        // We always ask to use our default preferred packet size. This can be negotiated in the
        // peer's response.
        let max_packet_size = self.multiplexer().default_max_packet_size();
        let pn_params = ParameterNegotiationParams::default_command(dlci, max_packet_size);
        let pn_command = MuxCommand {
            params: MuxCommandParams::ParameterNegotiation(pn_params),
            command_response: CommandResponse::Command,
        };
        let pn_frame = Frame::make_mux_command(self.role(), pn_command);
        self.send_frame(pn_frame).await;
        Ok(())
    }

    /// Cancels parameter negotiation for the provided `dlci`. The `dlci` should be a valid
    /// user DLCI.
    fn cancel_parameter_negotiation(&mut self, dlci: DLCI) {
        if !dlci.is_user() {
            return;
        }

        // Notify the client of the canceled request.
        let _ = self.relay_outbound_channel_result_to_client(
            dlci.try_into().unwrap(),
            Err(ErrorCode::Canceled),
        );
    }

    /// Attempts to open an RFCOMM channel for the provided `server_channel`. The result
    /// of the operation is relayed using the `channel_request_fn`.
    pub async fn open_remote_channel(
        &mut self,
        server_channel: ServerChannel,
        channel_request_fn: OutboundChannelFn<C>,
    ) -> Result<(), Error> {
        // Fail immediately if the session runner has finished or been dropped so we don't park the
        // callback in `pending_channels` with no active runner to send frames or cancel it.
        if self.outgoing_frame_sender.is_closed() {
            let _ = channel_request_fn(Err(ErrorCode::Failed));
            return Err(Error::Other(format_err!("Session is closed").into()));
        }

        // There can only be one outstanding request per `server_channel`.
        if self.pending_channels.contains_key(&server_channel) {
            let _ = channel_request_fn(Err(ErrorCode::Failed));
            return Err(Error::Other(format_err!("Request in progress").into()));
        }

        // If the multiplexer has not started yet, save the open channel request and
        // attempt to start the multiplexer.
        if !self.multiplexer().started() {
            let _ = self.pending_channels.insert(server_channel, channel_request_fn);

            // Only attempt to start the multiplexer if we're not already negotiating.
            if self.multiplexer().role() == Role::Unassigned {
                self.start_multiplexer().await?;
            }
            return Ok(());
        }

        // When opening a remote channel, the DLCI is formed by taking the ServerChannel
        // and the opposite of our role. See RFCOMM 5.4.
        let dlci = server_channel.to_dlci(self.role().opposite_role())?;

        // If a command (e.g. DISC) is still outstanding for this DLCI, reject the request so we
        // don't send another P=1 frame before the peer acknowledges it (GSM 07.10 Section 5.4.4.1).
        if self.outstanding_frames.has_command(&dlci) {
            let _ = channel_request_fn(Err(ErrorCode::Failed));
            return Err(Error::Other(format_err!("Command frame outstanding for {dlci:?}").into()));
        }

        // If the DLC parameters have not been negotiated yet, save the open channel
        // request and attempt to negotiate the parameters. Per RFCOMM 5.5.3, PN should occur
        // at least once before creation of the first DLC. This implementation chooses to do
        // PN before the creation of every DLC.
        if !self.multiplexer().dlc_parameters_negotiated(&dlci) {
            let _ = self.pending_channels.insert(server_channel, channel_request_fn);
            self.start_parameter_negotiation(dlci).await?;
            return Ok(());
        }

        if self.multiplexer().dlci_established(&dlci) {
            let _ = channel_request_fn(Err(ErrorCode::Canceled));
            return Err(Error::ChannelAlreadyEstablished(dlci));
        }

        // Otherwise, save the pending channel request and send the SABM Command to begin
        // channel establishment.
        let _ = self.pending_channels.insert(server_channel, channel_request_fn);
        self.send_sabm_command(dlci).await;
        Ok(())
    }

    /// Attempts to close the established RFCOMM Session with the remote peer by sending
    /// the Disconnect command.
    pub async fn close(&mut self) -> Result<(), Error> {
        // There's nothing to close if the Session Multiplexer has not been started.
        if !self.multiplexer().started() {
            return Err(Error::MultiplexerNotStarted);
        }

        // Send the disconnect command to the peer. The session will shut down when we receive
        // the acknowledgement from the peer (either UA or DM response).
        self.send_disc_command(DLCI::MUX_CONTROL_DLCI).await;
        Ok(())
    }

    /// Attempts to send a Remote Line `status` update to the remote peer. The status is associated
    /// with the established RFCOMM channel identified by the provided `server_channel` number.
    ///
    /// Returns Error if the multiplexer hasn't started or if there is no such established channel.
    pub async fn send_remote_line_status(
        &mut self,
        server_channel: ServerChannel,
        status: Option<RlsError>,
    ) -> Result<(), Error> {
        // It's invalid to report the line status if the multiplexer has not started.
        if !self.multiplexer().started() {
            return Err(Error::MultiplexerNotStarted);
        }

        // The RLS command refers to the status of a local channel. Therefore, the DLCI is formed
        // by taking the channel number and _our_ role.
        let dlci = server_channel.to_dlci(self.role())?;

        // Updating the line status is only valid if the DLCI has been established.
        if !self.multiplexer().dlci_established(&dlci) {
            return Err(Error::ChannelNotEstablished(dlci));
        }

        self.send_remote_line_status_command(dlci, status).await;
        Ok(())
    }

    /// Handles an SABM command over the given `dlci` and sends a response frame to the remote peer.
    ///
    /// There are two important cases:
    /// 1) Mux Control DLCI - indicates request to start up the session multiplexer.
    /// 2) User DLCI - indicates request to establish up an RFCOMM channel over the provided `dlci`.
    ///
    /// Returns [`SessionEvent::NewDLC`] if a user DLC was established, or
    /// [`SessionEvent::Continue`] otherwise.
    async fn handle_sabm_command(&mut self, dlci: DLCI) -> SessionEvent {
        trace!(dlci:%; "Handling SABM");
        if dlci.is_mux_control() {
            match &self.role() {
                Role::Unassigned => {
                    // Remote device has requested to start up the multiplexer, respond positively
                    // and assume the Responder role.
                    match self.multiplexer().start(Role::Responder) {
                        Ok(_) => {
                            self.send_ua_response(dlci).await;
                            let _ = self.process_channels_pending_startup().await;
                        }
                        Err(e) => {
                            warn!("Mux startup failed: {e:?}");
                            self.send_dm_response(dlci).await;
                        }
                    }
                }
                Role::Negotiating => {
                    // We're currently negotiating the multiplexer role. We should send a DM, and
                    // attempt to restart the multiplexer after a random interval. See RFCOMM 5.2.1
                    self.send_dm_response(dlci).await
                    // TODO(https://fxbug.dev/42140184): We can improve this by restarting the multiplexer.
                }
                _role => {
                    // Remote device incorrectly trying to start up the multiplexer when it has
                    // already started. This is invalid - send a DM to respond negatively.
                    warn!("Received SABM when multiplexer already started");
                    self.send_dm_response(dlci).await;
                }
            }
            return SessionEvent::Continue;
        }

        // Otherwise, it's a request to open a user channel. Attempt to establish the session
        // channel for the given DLCI. If this fails, reply with a DM response for the `dlci`.
        match dlci.validate(self.role()) {
            Err(e) => {
                warn!("Received SABM with invalid DLCI: {e:?}");
                self.send_dm_response(dlci).await;
                SessionEvent::Continue
            }
            Ok(_) => {
                if let Some(runner) = self.establish_session_channel(dlci).await {
                    self.send_ua_response(dlci).await;
                    // After positively acknowledging the established channel. Report our
                    // current modem signals to indicate we are ready.
                    self.send_modem_status_command(dlci).await;
                    SessionEvent::NewDLC(runner)
                } else {
                    self.send_dm_response(dlci).await;
                    SessionEvent::Continue
                }
            }
        }
    }

    /// Handles a multiplexer command over the Mux Control DLCI. Potentially sends a response
    /// frame to the remote peer. Returns an error if the `mux_command` couldn't be handled.
    async fn handle_mux_command(&mut self, mux_command: &MuxCommand) -> Result<(), Error> {
        trace!("Handling: {:?}", mux_command);

        // For responses, validate the received response and finish the operation.
        if mux_command.command_response == CommandResponse::Response {
            let Some(_sent_command) =
                self.outstanding_frames.remove_mux_command(&mux_command.identifier())
            else {
                warn!("Received unexpected response: {:?}", mux_command);
                return Err(Error::Other(format_err!("Unexpected response").into()));
            };
            return match &mux_command.params {
                MuxCommandParams::ParameterNegotiation(pn_response) => {
                    // Finish parameter negotiation based on remote peer's response.
                    let _ = self.handle_parameter_negotiation(&pn_response);
                    // Process the open channel request for the DLCI. The DLCI is guaranteed
                    // to be a valid user DLCI since we initiated the PN.
                    let server_channel = pn_response.dlci.try_into().unwrap();
                    self.process_channel_pending_parameter_negotiation(server_channel).await?;
                    Ok(())
                }
                MuxCommandParams::ModemStatus(_) | MuxCommandParams::RemoteLineStatus(_) => Ok(()),
                params => {
                    // We don't send any other mux commands. All other responses are unexpected and
                    // unhandled.
                    warn!("Received unexpected {params:?} response. Ignoring");
                    Err(Error::Other(format_err!("Unexpected response").into()))
                }
            };
        }

        let mux_response = match &mux_command.params {
            MuxCommandParams::ParameterNegotiation(pn_command) => {
                if !pn_command.dlci.is_user() {
                    warn!("Received PN command over invalid DLCI: {:?}", pn_command.dlci);
                    self.send_dm_response(pn_command.dlci).await;
                    return Ok(());
                }

                // Update the session and channel specific parameters.
                let dlci_established = self.multiplexer().dlci_established(&pn_command.dlci);
                let session_channel_parameters = self.handle_parameter_negotiation(&pn_command);

                // Reply back with the negotiated parameters as a response - most parameters are
                // simply echoed.
                // Session-wide parameters: Credit-based flow control mode can be negotiated.
                // DLC-specific parameters: Max packet size & initial credit count.
                let mut pn_response = pn_command.clone();
                let updated_session_parameters = self.multiplexer().parameters();
                // Per RFCOMM 1.2 Section 5.5.3, on an already-open DLC CL1-CL4 must be 0
                // (`Unsupported`) and no credits are issued because initial credits cannot be set
                // more than once per DLC activation.
                pn_response.credit_based_flow_handshake =
                    if !dlci_established && updated_session_parameters.credit_based_flow {
                        CreditBasedFlowHandshake::SupportedResponse
                    } else {
                        CreditBasedFlowHandshake::Unsupported
                    };
                pn_response.max_frame_size = session_channel_parameters.max_frame_size;
                pn_response.initial_credits = session_channel_parameters.initial_credits;
                MuxCommandParams::ParameterNegotiation(pn_response)
            }
            MuxCommandParams::RemotePortNegotiation(command) => {
                MuxCommandParams::RemotePortNegotiation(command.response())
            }
            command => {
                // All other Mux Commands can be echoed back.
                command.clone()
            }
        };
        let response =
            MuxCommand { params: mux_response, command_response: CommandResponse::Response };
        self.send_frame(Frame::make_mux_command(self.role(), response)).await;
        Ok(())
    }

    /// Handles a Disconnect command over the provided `dlci`. Returns [`SessionEvent::Terminate`]
    /// if the multiplexer control channel was disconnected, or [`SessionEvent::Continue`]
    /// otherwise.
    async fn handle_disconnect_command(&mut self, dlci: DLCI) -> SessionEvent {
        trace!(dlci:%; "Received Disconnect");

        let event = if dlci.is_user() {
            let pn_identifier =
                MuxCommandIdentifier(Some(dlci), MuxCommandMarker::ParameterNegotiation);
            // Peer rejected our request to negotiate parameters for the `dlci`. Cancel the
            // PN and respond positively. See RFCOMM 5.5.3.
            if self.outstanding_frames.remove_mux_command(&pn_identifier).is_some() {
                self.cancel_parameter_negotiation(dlci);
                self.send_ua_response(dlci).await;
                return SessionEvent::Continue;
            }

            // Otherwise, it's a request to close the DLC.
            if !self.multiplexer().close_session_channel(&dlci) {
                warn!(dlci:%; "Received Disc command for unopened DLCI");
                self.send_dm_response(dlci).await;
                return SessionEvent::Continue;
            }
            SessionEvent::Continue
        } else {
            // Disconnect over the Mux Control DLCI; we should terminate the session.
            SessionEvent::Terminate
        };
        // The default response for Disconnect is a UA. See RFCOMM 5.2.2 and GSM 7.10 Section 5.3.4.
        self.send_ua_response(dlci).await;
        event
    }

    /// Handles a received user `user_data` payload with optional `credits` and routes to the RFCOMM
    /// channel specified by `dlci`.
    ///
    /// If routing fails, sends a DM response over the provided `dlci`.
    async fn handle_user_data(&mut self, dlci: DLCI, user_data: UserData, credits: Option<u8>) {
        // In general, UserData frames do not need to be acknowledged.
        if let Err(e) = self
            .multiplexer()
            .receive_user_data(dlci, FlowControlledData { user_data, credits })
            .await
        {
            // If there was an error sending the user data for any reason, we reply with
            // a DM to indicate failure.
            warn!("Couldn't relay user data: {e:?}");
            self.send_dm_response(dlci).await;
        }
    }

    /// Handles an UnnumberedAcknowledgement response over the provided `dlci`.
    async fn handle_ua_response(&mut self, dlci: DLCI) -> SessionEvent {
        match self.outstanding_frames.remove_frame(&dlci).map(|frame| frame.data) {
            Some(FrameData::SetAsynchronousBalancedMode) if dlci.is_mux_control() => {
                // If we are not negotiating anymore, mux startup was either canceled
                // or completed. No need to do anything.
                if self.role() != Role::Negotiating {
                    trace!(role:? = self.role();
                        "Received response when mux startup was either canceled or completed",
                    );
                    return SessionEvent::Continue;
                }
                // Otherwise, assume the initiator role and complete startup. Starting should never
                // fail because we are guaranteed to be in the Negotiating role.
                self.multiplexer().start(Role::Initiator).unwrap();
                // Process any pending channels awaiting startup.
                let _ = self.process_channels_pending_startup().await;
            }
            Some(FrameData::SetAsynchronousBalancedMode) => {
                // Positive acknowledgement to open a remote channel on a user DLCI.
                if let Some(runner) = self.establish_session_channel(dlci).await {
                    // After successfully opening the RFCOMM channel, report our
                    // current Modem signals to indicate readiness.
                    self.send_modem_status_command(dlci).await;
                    return SessionEvent::NewDLC(runner);
                } else {
                    // The peer has already accepted the SABM with UA. However, local establishment
                    // failed, send a DISC to close the DLC on the peer.
                    self.send_disc_command(dlci).await;
                }
            }
            Some(FrameData::Disconnect) if dlci.is_mux_control() => {
                info!("Received UA response to Disconnect of RFCOMM Session. Shutting down...");
                return SessionEvent::Terminate;
            }
            Some(FrameData::Disconnect) => {
                trace!(dlci:%; "Received UA response to Disconnect of user DLCI");
            }
            // It's possible that we have received a UA response to an individual SessionChannel's
            // Disconnect request. In this case, there is no further action needed as the individual
            // channel has been closed. This is handled gracefully and logged.
            Some(_) | None => warn!("Received unexpected UA response over DLCI: {:?}", dlci),
        }
        SessionEvent::Continue
    }

    /// Handles a DisconnectedMode response over the provided `dlci`. Returns
    /// [`SessionEvent::Terminate`] if the session should shut down, or [`SessionEvent::Continue`]
    /// otherwise.
    async fn handle_dm_response(&mut self, dlci: DLCI) -> SessionEvent {
        // See GSM 7.10 Section 5.5.3 for the usage of the DM response.
        match self.outstanding_frames.remove_frame(&dlci).map(|frame| frame.data) {
            Some(FrameData::SetAsynchronousBalancedMode) if dlci.is_mux_control() => {
                // Peer rejected our request to start the Session multiplexer - reset and
                // let the peer retry.
                self.reset_multiplexer();
            }
            Some(FrameData::SetAsynchronousBalancedMode) => {
                // Peer rejected our request to open a user DLC - close the DLC, notify the client
                // of failure, and let the peer retry.
                let _ = self.multiplexer().close_session_channel(&dlci);
                let _ = self.relay_outbound_channel_result_to_client(
                    dlci.try_into().unwrap(),
                    Err(ErrorCode::Canceled),
                );
            }
            Some(FrameData::Disconnect) if dlci.is_mux_control() => {
                // A negative response to a Disconnect command typically means the peer is in
                // a different logical state than us. This is fatal, and we should shut down
                // the RFCOMM session.
                info!("Received DM response to Disconnect of RFCOMM Session. Shutting down...");
                return SessionEvent::Terminate;
            }
            Some(FrameData::Disconnect) => {
                trace!(dlci:%; "Received DM response to Disconnect of user DLCI");
            }
            Some(frame_data) => warn!("Unexpected DM for {:?}", frame_data),
            None => {
                let pn_identifier =
                    MuxCommandIdentifier(Some(dlci), MuxCommandMarker::ParameterNegotiation);
                // Special case: Peer rejected our request to negotiate parameters for the `dlci`.
                // See RFCOMM 5.5.3. Cancel the PN.
                if self.outstanding_frames.remove_mux_command(&pn_identifier).is_some() {
                    self.cancel_parameter_negotiation(dlci);
                }
                // Otherwise, it's possible that we have received a DM response to an individual
                // SessionChannel's Disconnect request. There is no action needed as the channel
                // is closed.
            }
        }
        SessionEvent::Continue
    }

    /// Handles an incoming Frame received from the peer. Returns the resulting
    /// [`SessionEvent`], or an error if the frame was unable to be handled.
    async fn handle_frame(&mut self, frame: Frame) -> Result<SessionEvent, Error> {
        let (dlci, credits) = (frame.dlci, frame.credits);
        match frame.data {
            FrameData::SetAsynchronousBalancedMode => Ok(self.handle_sabm_command(dlci).await),
            FrameData::UnnumberedAcknowledgement => Ok(self.handle_ua_response(dlci).await),
            FrameData::DisconnectedMode => Ok(self.handle_dm_response(dlci).await),
            FrameData::Disconnect => Ok(self.handle_disconnect_command(dlci).await),
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(data)) => {
                self.handle_mux_command(&data).await?;
                Ok(SessionEvent::Continue)
            }
            FrameData::UnnumberedInfoHeaderCheck(UIHData::User(data)) => {
                self.handle_user_data(dlci, data, credits).await;
                Ok(SessionEvent::Continue)
            }
        }
    }

    /// Handles the error case when parsing a frame and sends an optional response frame if
    /// needed.
    async fn handle_frame_parse_error(&mut self, e: FrameParseError) {
        warn!("Error parsing frame: {e:?}");
        // Currently, the only frame parsing error that requires a response is the MuxCommand
        // parsing error.
        let FrameParseError::UnsupportedMuxCommandType(val) = e else {
            return;
        };
        let non_supported_response = Frame::make_mux_command(
            self.role(),
            MuxCommand {
                params: MuxCommandParams::NonSupported(NonSupportedCommandParams {
                    cr_bit: true,
                    non_supported_command: val,
                }),
                command_response: CommandResponse::Response,
            },
        );
        self.send_frame(non_supported_response).await;
    }

    /// Sends a RLS command for the provided `dlci`.
    async fn send_remote_line_status_command(&mut self, dlci: DLCI, status: Option<RlsError>) {
        let mux_command = MuxCommand {
            params: MuxCommandParams::RemoteLineStatus(RemoteLineStatusParams::new(dlci, status)),
            command_response: CommandResponse::Command,
        };
        self.send_frame(Frame::make_mux_command(self.role(), mux_command)).await;
    }

    /// Sends a Modem Status command for the provided `dlci`.
    async fn send_modem_status_command(&mut self, dlci: DLCI) {
        let mux_command = MuxCommand {
            params: MuxCommandParams::ModemStatus(ModemStatusParams::default(dlci)),
            command_response: CommandResponse::Command,
        };
        self.send_frame(Frame::make_mux_command(self.role(), mux_command)).await;
    }

    /// Sends an SABM command over the provided `dlci`.
    async fn send_sabm_command(&mut self, dlci: DLCI) {
        self.send_frame(Frame::make_sabm_command(self.role(), dlci)).await
    }

    /// Sends a UA response over the provided `dlci`.
    async fn send_ua_response(&mut self, dlci: DLCI) {
        self.send_frame(Frame::make_ua_response(self.role(), dlci)).await
    }

    /// Sends a DM response over the provided `dlci`.
    async fn send_dm_response(&mut self, dlci: DLCI) {
        self.send_frame(Frame::make_dm_response(self.role(), dlci)).await
    }

    /// Sends a Disc command over the provided `dlci`.
    async fn send_disc_command(&mut self, dlci: DLCI) {
        self.send_frame(Frame::make_disc_command(self.role(), dlci)).await
    }

    /// Sends the `frame` to the remote peer using the `outgoing_frame_sender`.
    async fn send_frame(&mut self, frame: Frame) {
        // Potentially save the frame-to-be-sent in the OutstandingFrames manager. This
        // bookkeeping step will allow us to easily match received responses to our sent
        // commands.
        if let Err(e) = self.outstanding_frames.register_frame(&frame) {
            warn!("Couldn't send frame: {e:?}");
            return;
        }

        // Result of this send doesn't matter since failure indicates peer disconnection.
        let _ = self.outgoing_frame_sender.send(frame).await;
    }

    /// Parses and handles a single incoming RFCOMM frame from the specified `bytes`.
    async fn process_incoming_frame(inner: &Mutex<Self>, bytes: Vec<u8>) -> SessionEvent {
        let mut w_inner = inner.lock().await;
        match Frame::parse(w_inner.role().opposite_role(), w_inner.credit_based_flow(), &bytes) {
            Ok(f) => {
                trace!("Parsed frame from peer: {f:?}");
                match w_inner.handle_frame(f).await {
                    Ok(event) => return event,
                    Err(e) => warn!("Error handling RFCOMM frame: {e:?}"),
                }
            }
            Err(e) => {
                w_inner.handle_frame_parse_error(e).await;
            }
        }
        SessionEvent::Continue
    }

    /// Runs the data processing task for this RFCOMM Session, processing incoming frames from
    /// `data_receiver` concurrently with established DLC [`ChannelRunner`]s.
    ///
    /// The lifetime of this task is tied to the `data_receiver`.
    pub async fn run(inner: Arc<Mutex<Self>>, data_receiver: mpsc::Receiver<Vec<u8>>) {
        let mut channel_runners = FuturesUnordered::new();
        let mut incoming_frames =
            pin!(data_receiver.then(|bytes| Self::process_incoming_frame(&inner, bytes)));
        loop {
            select! {
                event = incoming_frames.next() => match event {
                    Some(SessionEvent::NewDLC(runner)) => channel_runners.push(runner),
                    Some(SessionEvent::Continue) => {}
                    Some(SessionEvent::Terminate) | None => break,
                },
                () = channel_runners.select_next_some() => {},
            }
        }
        // Either the peer disconnected or the session was explicitly closed; tear down any
        // active DLC runners and clean up session state.
        drop(channel_runners);
        let mut w_inner = inner.lock().await;
        w_inner.cancel_pending_channels();
        w_inner.inspect.disconnect();
        w_inner.outgoing_frame_sender.close_channel();
    }
}

/// The maximum number of concurrent frames that can be accepted by this Session.
/// This value is chosen arbitrarily, and is not defined in the GSM or RFCOMM specifications.
/// This value is chosen as a number significantly more than the expected number of RFCOMM frames in
/// a single transaction (typically, we expect to receive 1-2 RFCOMM frames from a remote device
/// before responding).
const MAX_CONCURRENT_FRAMES: usize = 100;

/// Handle for an active [`Runner`].
///
/// Tracks whether the associated [`Runner`] is still running and aborts it on drop so its next
/// poll resolves immediately.
pub(super) struct RunnerHandle {
    abort_handle: AbortHandle,
    active: Weak<()>,
}

impl RunnerHandle {
    /// Returns true if the associated [`Runner`] is still active.
    pub(super) fn is_active(&self) -> bool {
        self.active.strong_count() > 0
    }
}

impl Drop for RunnerHandle {
    fn drop(&mut self) {
        self.abort_handle.abort();
    }
}

/// An abortable, fused future that drives an async task to completion.
///
/// Must be polled to completion for the task to make progress. Dropping its associated
/// [`RunnerHandle`] causes the next poll to resolve immediately; dropping the runner stops
/// execution immediately.
#[must_use = "Runner must be polled to drive the task"]
pub struct Runner {
    fut: Fuse<BoxFuture<'static, ()>>,
}

impl Runner {
    pub(super) fn new(fut: impl Future<Output = ()> + Send + 'static) -> (Self, RunnerHandle) {
        let active = Arc::new(());
        let active_token = Arc::downgrade(&active);
        let (abortable_fut, abort_handle) = abortable(async move {
            let _active = active;
            fut.await;
        });
        let fut = abortable_fut.map(|_| ()).boxed().fuse();
        (Self { fut }, RunnerHandle { abort_handle, active: active_token })
    }
}

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runner").field("terminated", &self.fut.is_terminated()).finish()
    }
}

impl Future for Runner {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.fut.poll_unpin(cx)
    }
}

impl FusedFuture for Runner {
    fn is_terminated(&self) -> bool {
        self.fut.is_terminated()
    }
}

/// Drives an active RFCOMM [`Session`], handling L2CAP I/O, session control frames, and open
/// channels.
///
/// Must be polled to completion for the session to make progress. Dropping the [`Session`] cancels
/// this runner so its next poll closes the L2CAP channel and any open RFCOMM channels. Dropping
/// this runner stops processing and closes the L2CAP channel immediately.
pub type SessionRunner = Runner;

/// An RFCOMM Session that multiplexes multiple channels over a single L2CAP channel.
///
/// A `Session` is driven by the [`SessionRunner`] returned alongside it from [`Session::create`],
/// which processes incoming bytes from the remote peer and forwards outgoing frames. Dropping
/// `Session` signals its [`SessionRunner`] to abort on its next poll. The session's inner state
/// is released once the runner resolves or is dropped.
pub struct Session<C: BrEdrChannel, D: Diagnostics> {
    /// Aborts the associated [`SessionRunner`] when this session is dropped.
    _runner_handle: RunnerHandle,
    inner: Arc<Mutex<SessionInner<C, D>>>,
}

impl<C: BrEdrChannel, D: Diagnostics> std::fmt::Debug for Session<C, D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl<C: BrEdrChannel, D: Diagnostics> Session<C, D> {
    /// Creates a new RFCOMM Session with peer over the `l2cap_channel`. Opened RFCOMM channels
    /// will be relayed using the `channel_opened_callback`.
    ///
    /// Returns the `Session` handle and its [`SessionRunner`], which must be polled to drive the
    /// session. Dropping `Session` aborts the returned [`SessionRunner`] so its next poll resolves.
    pub fn create(
        id: PeerId,
        l2cap_channel: C,
        channel_opened_callback: ChannelOpenedFn<C>,
    ) -> (Self, SessionRunner) {
        // The `session_inner` drives the state machine for an RFCOMM session. It receives incoming
        // RFCOMM packets and sends outgoing packets (intended for the remote peer) via the
        // `frames_to_peer_sender`.
        let (frames_to_peer_sender, frame_receiver) = mpsc::channel(MAX_CONCURRENT_FRAMES);
        let l2cap_mtu = u16::try_from(l2cap_channel.max_tx_packet_size()).unwrap_or(u16::MAX);
        let max_rfcomm_packet_size = max_packet_size_from_l2cap_mtu(l2cap_mtu);
        let channel_config = l2cap_channel.config();
        info!(
            "Creating RFCOMM Session (ID: {id:?}) over L2CAP channel with backend {channel_config:?}"
        );
        let session_inner = Arc::new(Mutex::new(SessionInner::create(
            max_rfcomm_packet_size,
            frames_to_peer_sender,
            channel_opened_callback,
            channel_config,
        )));
        let (runner, runner_handle) = SessionRunner::new(Self::session_task(
            id,
            l2cap_channel,
            session_inner.clone(),
            frame_receiver,
        ));
        (Self { _runner_handle: runner_handle, inner: session_inner }, runner)
    }

    /// Records the state of this session in `inspect`.
    pub fn attach_inspect(&self, inspect: SessionInspect<D>) {
        if let Some(mut inner) = self.inner.try_lock() {
            inner.attach_inspect(inspect);
        }
    }

    /// Processing task that drives the work for an RFCOMM Session with a peer.
    ///
    /// 1) Drives the RFCOMM SessionInner task - this task is responsible for
    ///    RFCOMM related functionality: parsing & handling frames, modifying internal state, and
    ///    multiplexing RFCOMM channels (including driving established DLC [`ChannelRunner`]s).
    ///    Any outgoing frames intended for the peer will be sent to the `frame_receiver`.
    /// 2) Drives the peer processing task which handles incoming packets from the `l2cap` channel.
    ///    This task will relay these received packets to the `session_inner`. The task also
    ///    receives packets from the `frame_receiver` and sends them to the remote peer.
    ///
    /// The lifetime of this task is tied to the provided `l2cap` channel. When the remote peer
    /// disconnects, the `l2cap` channel will close, and therefore the task will terminate.
    async fn session_task(
        peer_id: PeerId,
        l2cap: C,
        session_inner: Arc<Mutex<SessionInner<C, D>>>,
        frame_receiver: mpsc::Receiver<Frame>,
    ) {
        // `Session::peer_processing_task()` uses this mpsc::channel to relay data received from the
        // peer to the `session_inner`.
        let (data_sender, data_from_peer_receiver) = mpsc::channel(MAX_CONCURRENT_FRAMES);

        // Business logic of the RFCOMM session - parsing and handling frames, modifying the state
        // of the session, and multiplexing RFCOMM channels.
        let session_inner_task = SessionInner::run(session_inner, data_from_peer_receiver);
        // Processes packets of data to/from the remote peer.
        let peer_processing_task = Self::peer_processing_task(l2cap, frame_receiver, data_sender);

        // If the `peer_processing_task` terminates first, then the peer disconnected unexpectedly.
        // In this case, we expect the `session_inner_task` will clean up and terminate.
        // If the `session_inner_task` terminates first then a Disconnect frame was received (in
        // either direction). In this case, the finishing of the `session_inner_task` will result
        // in the `peer_processing_task` to close.
        let _ = futures::future::join(session_inner_task, peer_processing_task).await;

        info!(peer_id:%; "Session with peer ended");
    }

    /// Processes incoming data from the `l2cap_channel` connected to the remote peer and
    /// relays it using the `data_sender`.
    /// Processes frames-to-be-sent from the `pending_writes` queue and sends them to the
    /// remote peer.
    async fn peer_processing_task(
        mut l2cap_channel: C,
        mut pending_writes: mpsc::Receiver<Frame>,
        mut data_sender: mpsc::Sender<Vec<u8>>,
    ) {
        loop {
            // Wait for `data_sender` capacity before reading from `l2cap_channel` so that
            // backpressure on `data_sender` pauses reads without blocking `pending_writes`.
            let next_incoming = async {
                if poll_fn(|cx| data_sender.poll_ready(cx)).await.is_err() {
                    // An error from `poll_ready` indicates `data_sender` is closed (`SessionInner`
                    // finished); stop reading so `pending_writes` drains and exits.
                    pending::<()>().await;
                }
                l2cap_channel.next().await
            };
            select! {
                incoming_bytes = next_incoming.fuse() => {
                    match incoming_bytes {
                        Some(Ok(bytes)) => {
                            trace!("Received packet from peer: {:?}", bytes);
                            if data_sender.start_send(bytes).is_err() {
                                warn!("Couldn't send bytes to RFCOMM Session task");
                            }
                        }
                        Some(Err(e)) => {
                            error!("Error reading bytes from l2cap channel: {e:?}");
                        }
                        None => {
                            info!("Peer closed L2CAP connection, exiting");
                            return;
                        }
                    }
                }
                frame_to_be_written = pending_writes.next() => {
                    let Some(frame) = frame_to_be_written else {
                        // The SessionInner task finished and closed its end of the channel.
                        // This means a Disconnect frame was received (in either direction), and
                        // we can terminate.
                        trace!("SessionInner task finished -- closing toplevel task.");
                        return;
                    };
                    trace!("Sending frame to peer: {frame:?}");
                    let mut buf = vec![0; frame.encoded_len()];
                    if let Err(e) = frame.encode(&mut buf[..]) {
                        warn!("Couldn't encode frame: {e:?}");
                        continue;
                    }
                    trace!("Sending packet to peer: {buf:?}");
                    // The result of this send is irrelevant as failure would indicate that the peer
                    // has disconnected.
                    let _ = l2cap_channel.write(&buf);
                }
                complete => { return; }
            }
        }
    }

    /// A test-only hook to initiate multiplexer startup without needing to request
    /// to open a specific RFCOMM channel.
    #[cfg(test)]
    async fn initiate_multiplexer_startup(&self) {
        let mut w_inner = self.inner.lock().await;
        if let Err(e) = w_inner.start_multiplexer().await {
            warn!("Couldn't start session multiplexer: {:?}", e);
        }
    }

    /// Requests to open a new RFCOMM channel for the provided `server_channel`.
    pub async fn open_rfcomm_channel(
        &self,
        server_channel: ServerChannel,
        channel_request_cb: OutboundChannelFn<C>,
    ) {
        let mut w_inner = self.inner.lock().await;
        if let Err(e) = w_inner.open_remote_channel(server_channel, channel_request_cb).await {
            warn!(server_channel:%; "Couldn't open RFCOMM channel: {e:?}");
        }
    }

    /// Request to close the RFCOMM session.
    pub async fn close(&self) {
        let mut w_inner = self.inner.lock().await;
        if let Err(e) = w_inner.close().await {
            warn!("Couldn't close RFCOMM session: {e:?}");
        }
    }

    /// Request to send an RLS frame to the remote peer.
    pub async fn send_remote_line_status(
        &self,
        server_channel: ServerChannel,
        status: Option<RlsError>,
    ) {
        let mut w_inner = self.inner.lock().await;
        if let Err(e) = w_inner.send_remote_line_status(server_channel, status).await {
            warn!("Couldn't send remote line status: {e:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use async_utils::PollExt;
    use bt_channel_test_support::{
        Transport, create_test_channels, create_test_channels_with_max_tx,
    };
    use diagnostics_assertions::assert_data_tree;
    use fuchsia_async as fasync;
    use fuchsia_bluetooth::types::{Channel, ConnectionBackendType};
    use futures::channel::oneshot;
    use futures::task::Poll;
    use futures::{Future, SinkExt};
    use test_case::test_case;

    use crate::rfcomm::session::multiplexer::ParameterNegotiationState;
    use crate::rfcomm::test_util::*;

    /// Makes a DLC PN frame with arbitrary command parameters.
    /// `command_response` indicates whether the frame should be a command or response.
    /// `dlci` is the DLCI being negotiated.
    /// `credit_flow` indicates whether credit-based flow control should be set or not.
    /// `max_frame_size` indicates the max frame size to use for the PN.
    /// `credits`: indicates the number of credits to issue.
    fn make_dlc_pn_frame_with_credits(
        command_response: CommandResponse,
        dlci: DLCI,
        credit_flow: bool,
        max_frame_size: u16,
        initial_credits: u8,
    ) -> Frame {
        let credit_based_flow_handshake = match (credit_flow, command_response) {
            (false, _) => CreditBasedFlowHandshake::Unsupported,
            (true, CommandResponse::Command) => CreditBasedFlowHandshake::SupportedRequest,
            (true, CommandResponse::Response) => CreditBasedFlowHandshake::SupportedResponse,
        };
        let pn_command = MuxCommand {
            params: MuxCommandParams::ParameterNegotiation(ParameterNegotiationParams {
                dlci,
                credit_based_flow_handshake,
                priority: 12,
                max_frame_size,
                initial_credits,
            }),
            command_response,
        };
        Frame {
            role: Role::Initiator,
            dlci: DLCI::MUX_CONTROL_DLCI,
            data: FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(pn_command)),
            poll_final: false,
            command_response,
            credits: None,
        }
    }

    fn make_dlc_pn_frame(
        command_response: CommandResponse,
        dlci: DLCI,
        credit_flow: bool,
        max_frame_size: u16,
    ) -> Frame {
        make_dlc_pn_frame_with_credits(
            command_response,
            dlci,
            credit_flow,
            max_frame_size,
            DEFAULT_INITIAL_CREDITS,
        )
    }

    const MAX_PACKET_SIZE_FOR_TEST: u16 = 800;
    const PEER_MAX_PACKET_SIZE: u16 = 100;
    /// Creates and returns the SessionInner processing task. Uses a channel_opened_fn that
    /// indiscriminately accepts all opened RFCOMM channels.
    fn setup_session_task(transport: Transport) -> (impl Future<Output = ()>, Channel) {
        let (remote, local) =
            create_test_channels_with_max_tx(transport, MAX_PACKET_SIZE_FOR_TEST.into());
        let channel_opened_fn = Box::new(|_server_channel, _channel| async { Ok(()) }.boxed());
        let (frame_sender, frame_receiver) = mpsc::channel(0);
        let backend_type = local.connection_type();
        let session_inner = Arc::new(Mutex::new(SessionInner::create(
            local.max_tx_size() as u16,
            frame_sender,
            channel_opened_fn,
            backend_type,
        )));
        let session_fut =
            Session::<Channel, ()>::session_task(PeerId(1), local, session_inner, frame_receiver);

        (session_fut, remote)
    }

    /// Creates a ChannelOpenedFn that relays inbound RFCOMM channels using the `channel_sender`.
    /// Tests should use the returned Receiver to assert on the delivery of opened RFCOMM channels.
    fn create_inbound_relay()
    -> (ChannelOpenedFn<Channel>, mpsc::Receiver<Result<Channel, ErrorCode>>) {
        let (channel_sender, channel_receiver) = mpsc::channel(0);
        let f = Box::new(move |_server_channel, channel| {
            let mut sender = channel_sender.clone();
            async move {
                assert!(sender.send(Ok(channel)).await.is_ok());
                Ok(())
            }
            .boxed()
        });
        (f, channel_receiver)
    }

    /// Creates a OutboundChannelFn that relays outbound RFCOMM channels using the `channel_sender`.
    /// Tests should use the returned Receiver to assert on delivery of outbound channels.
    fn create_outbound_relay()
    -> (OutboundChannelFn<Channel>, mpsc::Receiver<Result<Channel, ErrorCode>>) {
        let (channel_sender, channel_receiver) = mpsc::channel(0);
        let f = Box::new(move |channel: Result<Channel, ErrorCode>| {
            let mut sender = channel_sender.clone();
            assert!(sender.try_send(channel).is_ok());
            Ok(())
        });
        (f, channel_receiver)
    }

    /// Creates and returns 1) A SessionInner 2) A stream of outgoing frames to be sent to the
    /// remote peer. Use this to validate SessionInner behavior and 3) A stream of opened RFCOMM
    /// channels. Use this to validate channel establishment.
    fn setup_session() -> (
        SessionInner<Channel, ()>,
        mpsc::Receiver<Frame>,
        mpsc::Receiver<Result<Channel, ErrorCode>>,
    ) {
        let (channel_opened_fn, channel_receiver) = create_inbound_relay();
        let (outgoing_frame_sender, outgoing_frames) = mpsc::channel(0);
        let session = SessionInner::create(
            MAX_PACKET_SIZE_FOR_TEST,
            outgoing_frame_sender,
            channel_opened_fn,
            ConnectionBackendType::Socket,
        );
        (session, outgoing_frames, channel_receiver)
    }

    /// Handles the provided `frame` and expects the `expected` frame data to be sent to
    /// the provided `outgoing_frames` receiver.
    #[track_caller]
    fn handle_and_expect_frame(
        exec: &mut fasync::TestExecutor,
        session: &mut SessionInner<Channel, ()>,
        outgoing_frames: &mut mpsc::Receiver<Frame>,
        frame: Frame,
        expected: FrameData,
    ) {
        let mut handle_fut = Box::pin(session.handle_frame(frame));
        exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for outgoing frame");
        expect_frame(exec, outgoing_frames, expected, None);
        assert!(exec.run_until_stalled(&mut handle_fut).is_ready());
    }

    /// Expects and returns the `channel` from the provided `receiver`.
    #[track_caller]
    fn expect_channel(
        exec: &mut fasync::TestExecutor,
        receiver: &mut mpsc::Receiver<Result<Channel, ErrorCode>>,
    ) -> Channel {
        let mut channel_fut = Box::pin(receiver.next());
        match exec.run_until_stalled(&mut channel_fut) {
            Poll::Ready(Some(Ok(channel))) => channel,
            x => panic!("Expected a channel but got {:?}", x),
        }
    }

    /// Expects a cancellation Error over the provided `receiver`.
    #[track_caller]
    fn expect_channel_error(
        exec: &mut fasync::TestExecutor,
        receiver: &mut mpsc::Receiver<Result<Channel, ErrorCode>>,
        expected_error: ErrorCode,
    ) {
        let mut channel_fut = Box::pin(receiver.next());
        match exec.run_until_stalled(&mut channel_fut) {
            Poll::Ready(Some(Err(e))) => assert_eq!(e, expected_error),
            x => panic!("Expected ready error but got {:?}", x),
        }
    }

    #[fuchsia::test]
    fn test_outstanding_frame_manager() {
        let mut outstanding_frames = OutstandingFrames::new();

        // Always sets poll_final = true, and therefore requires a response.
        let sabm_command = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        assert_matches!(outstanding_frames.register_frame(&sabm_command), Ok(true));
        // Inserting the same frame on the same DLCI should be rejected since
        // there is already one outstanding.
        assert_matches!(outstanding_frames.register_frame(&sabm_command), Err(_));

        // Inserting same type of frame, but different DLCI is OK.
        let user_sabm = Frame::make_sabm_command(Role::Initiator, DLCI::try_from(3).unwrap());
        assert_matches!(outstanding_frames.register_frame(&user_sabm), Ok(true));

        // Response frames shouldn't be registered.
        let ua_response = Frame::make_ua_response(Role::Responder, DLCI::MUX_CONTROL_DLCI);
        assert_matches!(outstanding_frames.register_frame(&ua_response), Ok(false));

        // Random DLCI - no frame should exist.
        let random_dlci = DLCI::try_from(8).unwrap();
        assert_eq!(outstanding_frames.remove_frame(&random_dlci), None);
        // SABM command should be retrievable.
        assert_eq!(outstanding_frames.remove_frame(&DLCI::MUX_CONTROL_DLCI), Some(sabm_command));

        // User data frames shouldn't ever be registered as they require no response. In particular,
        // the `poll_final` bit is redefined for UserData frames.
        let user_data = Frame::make_user_data_frame(
            Role::Initiator,
            random_dlci,
            UserData::empty(),
            Some(10), // Random amount of credits
        );
        assert_matches!(outstanding_frames.register_frame(&user_data), Ok(false));

        // Two different MuxCommands on the same DLCI is OK.
        let data = MuxCommand {
            params: MuxCommandParams::FlowControlOff(FlowControlParams {}),
            command_response: CommandResponse::Command,
        };
        let mux_command = Frame::make_mux_command(Role::Initiator, data);
        assert_matches!(outstanding_frames.register_frame(&mux_command), Ok(true));
        let data2 = MuxCommand {
            params: MuxCommandParams::FlowControlOn(FlowControlParams {}),
            command_response: CommandResponse::Command,
        };
        let mux_command2 = Frame::make_mux_command(Role::Initiator, data2.clone());
        assert_matches!(outstanding_frames.register_frame(&mux_command2), Ok(true));
        // Removing MuxCommand is OK.
        assert_eq!(outstanding_frames.remove_mux_command(&data2.identifier()), Some(data2));

        // Same MuxCommand but on different DLCIs is OK.
        let user_dlci1 = DLCI::try_from(10).unwrap();
        let data1 = MuxCommand {
            params: MuxCommandParams::ParameterNegotiation(
                ParameterNegotiationParams::default_command(user_dlci1, MAX_PACKET_SIZE_FOR_TEST),
            ),
            command_response: CommandResponse::Command,
        };
        let mux_command1 = Frame::make_mux_command(Role::Initiator, data1);
        assert_matches!(outstanding_frames.register_frame(&mux_command1), Ok(true));
        let user_dlci2 = DLCI::try_from(15).unwrap();
        let data2 = MuxCommand {
            params: MuxCommandParams::ParameterNegotiation(
                ParameterNegotiationParams::default_command(user_dlci2, MAX_PACKET_SIZE_FOR_TEST),
            ),
            command_response: CommandResponse::Command,
        };
        let mux_command2 = Frame::make_mux_command(Role::Initiator, data2);
        assert_matches!(outstanding_frames.register_frame(&mux_command2), Ok(true));
    }

    #[fuchsia::test]
    fn test_session_inner_inspect() {
        let mut exec = fasync::TestExecutor::new();
        let inspect = inspect::Inspector::default();

        // Setup SessionInner with inspect.
        let (data_sender, data_receiver) = mpsc::channel(0);
        let (channel_opened_fn, _inbound_channels) = create_inbound_relay();
        let (outgoing_frame_sender, _outgoing_frames) = mpsc::channel(0);
        let mut inner = SessionInner::create(
            MAX_PACKET_SIZE_FOR_TEST,
            outgoing_frame_sender,
            channel_opened_fn,
            ConnectionBackendType::Socket,
        );
        inner.attach_inspect(SessionInspect::new(inspect.root(), "session_test"));
        let session = Arc::new(Mutex::new(inner));
        // Default inspect tree.
        assert_data_tree!(@executor exec, inspect, root: {
            session_test: contains {
                connected: "Connected",
            },
        });

        // Run the Session task.
        let mut session_task = Box::pin(SessionInner::run(session.clone(), data_receiver));
        exec.run_until_stalled(&mut session_task)
            .expect_pending("shouldn't be done while data_sender is live");

        // Simulate peer disconnection.
        drop(data_sender);
        exec.run_until_stalled(&mut session_task).expect("session task should finish");
        // Inspect when Session is not active.
        assert_data_tree!(@executor exec, inspect, root: {
            session_test: contains {
                connected: "Disconnected",
            }
        });
    }

    #[fuchsia::test]
    fn test_session_inner_dm_during_mux_startup_reattaches_inspect() {
        let mut exec = fasync::TestExecutor::new();
        let inspect = inspect::Inspector::default();

        let (channel_opened_fn, _inbound_channels) = create_inbound_relay();
        let (outgoing_frame_sender, mut outgoing_frames) = mpsc::channel(0);
        let mut session = SessionInner::create(
            MAX_PACKET_SIZE_FOR_TEST,
            outgoing_frame_sender,
            channel_opened_fn,
            ConnectionBackendType::Socket,
        );
        session.attach_inspect(SessionInspect::new(inspect.root(), "session_test"));

        // Start multiplexer startup (transitions role to Negotiating).
        {
            let mut start_mux_fut = Box::pin(session.start_multiplexer());
            exec.run_until_stalled(&mut start_mux_fut).expect_pending("waiting for outgoing SABM");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::SetAsynchronousBalancedMode,
                Some(DLCI::MUX_CONTROL_DLCI),
            );
            assert_matches!(exec.run_until_stalled(&mut start_mux_fut), Poll::Ready(Ok(())));
        }
        assert_data_tree!(@executor exec, inspect, root: {
            session_test: {
                connected: "Connected",
                multiplexer: {
                    role: "Negotiating",
                    default_max_packet_size: u64::from(MAX_PACKET_SIZE_FOR_TEST),
                },
            },
        });

        // Peer responds negatively with DM(0) during startup, resetting the multiplexer.
        {
            let mut handle_fut =
                Box::pin(session.handle_frame(Frame::make_dm_response(
                    Role::Unassigned,
                    DLCI::MUX_CONTROL_DLCI,
                )));
            assert!(exec.run_until_stalled(&mut handle_fut).is_ready());
        }
        // Multiplexer inspect node must remain attached and reflect the reset state.
        assert_data_tree!(@executor exec, inspect, root: {
            session_test: {
                connected: "Connected",
                multiplexer: {
                    role: "Unassigned",
                    default_max_packet_size: u64::from(MAX_PACKET_SIZE_FOR_TEST),
                },
            },
        });

        // Subsequent multiplexer updates must still be recorded under the re-attached node.
        {
            let mut handle_fut =
                Box::pin(session.handle_frame(Frame::make_sabm_command(
                    Role::Unassigned,
                    DLCI::MUX_CONTROL_DLCI,
                )));
            exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for outgoing UA");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::UnnumberedAcknowledgement,
                Some(DLCI::MUX_CONTROL_DLCI),
            );
            assert!(exec.run_until_stalled(&mut handle_fut).is_ready());
        }
        assert_data_tree!(@executor exec, inspect, root: {
            session_test: {
                connected: "Connected",
                multiplexer: {
                    role: "Responder",
                    default_max_packet_size: u64::from(MAX_PACKET_SIZE_FOR_TEST),
                },
            },
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_register_l2cap_channel(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (processing_fut, remote) = setup_session_task(transport);
        let mut processing_fut = pin!(processing_fut);
        exec.run_until_stalled(&mut processing_fut)
            .expect_pending("shouldn't be done while remote is live");

        drop(remote);
        exec.run_until_stalled(&mut processing_fut).expect("should be done");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_receiving_data_is_ok(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (processing_fut, mut remote) = setup_session_task(transport);
        let mut processing_fut = pin!(processing_fut);
        exec.run_until_stalled(&mut processing_fut)
            .expect_pending("shouldn't be done while remote is live");

        // Remote sends us some data. Even though this is an invalid Frame,
        // the `processing_fut` should still be OK.
        let frame_bytes = vec![0x03, 0x3F, 0x01, 0x1C];
        let mut write_fut = remote.send(frame_bytes);
        exec.run_until_stalled(&mut write_fut)
            .expect("should be ready")
            .expect("write should succeed");

        exec.run_until_stalled(&mut processing_fut)
            .expect_pending("shouldn't be done while remote is live");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_peer_disconnection_completes_session_runner(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let id = PeerId(992);
        let (remote, local) = create_test_channels(transport);
        let channel_opened_fn = Box::new(|_server_channel, _channel| async { Ok(()) }.boxed());
        let (_session, mut session_runner) =
            Session::<Channel, ()>::create(id, local, channel_opened_fn);

        // Session should still be active.
        exec.run_until_stalled(&mut session_runner)
            .expect_pending("shouldn't be done while remote is live");
        assert!(!session_runner.is_terminated());

        // Peer disconnects - the session runner should resolve.
        drop(remote);
        exec.run_until_stalled(&mut session_runner).expect("session runner should finish");
        assert!(session_runner.is_terminated());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn dropping_session_aborts_session_runner(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (local, remote) = create_test_channels(transport);
        let channel_opened_fn = Box::new(|_server_channel, _channel| async { Ok(()) }.boxed());
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(1), local, channel_opened_fn);

        let mut remote_closed = pin!(remote.closed());
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");
        exec.run_until_stalled(&mut remote_closed).expect_pending("L2CAP open");

        // Dropping `Session` aborts `SessionRunner`, and its next poll resolves and closes L2CAP.
        drop(session);
        exec.run_until_stalled(&mut session_runner).expect("session runner aborted on drop");
        assert!(session_runner.is_terminated());
        let _ = exec.run_until_stalled(&mut remote_closed).expect("L2CAP closed on drop");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn dropping_session_runner_closes_l2cap_without_hanging_session_calls(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (local, mut remote) = create_test_channels(transport);
        let channel_opened_fn = Box::new(|_server_channel, _channel| async { Ok(()) }.boxed());
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(1), local, channel_opened_fn);

        // Drive the session and start the multiplexer so `session.close()` exercises sending
        // `DISC(0)` onto the closed outgoing frame channel after the runner is dropped.
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");
        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI),
        );
        exec.run_until_stalled(&mut session_runner).expect_pending("session active after SABM");
        expect_frame_received_by_peer(&mut exec, &mut remote);

        let mut remote_closed = pin!(remote.closed());
        exec.run_until_stalled(&mut remote_closed).expect_pending("L2CAP open");

        // Dropping `SessionRunner` closes L2CAP immediately; subsequent `Session` calls complete
        // without blocking and channel open requests resolve with an error.
        drop(session_runner);
        let _ = exec.run_until_stalled(&mut remote_closed).expect("L2CAP closed on runner drop");

        let mut close_fut = pin!(session.close());
        exec.run_until_stalled(&mut close_fut).expect("close should not hang");

        let (outbound_fn, mut outbound_channels) = create_outbound_relay();
        let mut open_fut =
            pin!(session.open_rfcomm_channel(ServerChannel::try_from(2).unwrap(), outbound_fn));
        exec.run_until_stalled(&mut open_fut).expect("open_rfcomm_channel should not hang");
        expect_channel_error(&mut exec, &mut outbound_channels, ErrorCode::Failed);
    }

    #[fuchsia::test]
    fn test_receiving_user_sabm_before_mux_startup_is_rejected() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        assert_eq!(session.role(), Role::Unassigned);

        // Expect a DM response due to user DLCI SABM before Mux DLCI SABM.
        let sabm = Frame::make_sabm_command(Role::Initiator, DLCI::try_from(3).unwrap());
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            sabm,
            FrameData::DisconnectedMode,
        );
    }

    #[fuchsia::test]
    fn test_receiving_mux_sabm_starts_multiplexer_with_ua_response() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();

        // Remote sends us an SABM command - expect a positive UA response.
        let sabm = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            sabm,
            FrameData::UnnumberedAcknowledgement,
        );

        // The multiplexer for this session should be started and assume the Responder role.
        assert!(session.multiplexer().started());
        assert_eq!(session.role(), Role::Responder);
    }

    #[fuchsia::test]
    fn test_receiving_mux_sabm_after_mux_startup_is_rejected() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Remote sends us a SABM command on the Mux Control DLCI after the multiplexer has
        // already started. We expect to reject this with a DM response.
        let sabm = Frame::make_sabm_command(Role::Initiator, DLCI::MUX_CONTROL_DLCI);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            sabm,
            FrameData::DisconnectedMode,
        );
    }

    #[fuchsia::test]
    fn receiving_multiple_pn_commands_results_in_set_parameters() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        assert!(!session.session_parameters_negotiated());
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Remote initiates DLC PN over a random user DLCI with no credit flow control.
        let random_dlci = DLCI::try_from(3).unwrap();
        let pn = make_dlc_pn_frame_with_credits(
            CommandResponse::Command,
            random_dlci,
            false,
            1000,
            /*initial_credits= */ 0,
        );
        // Expect to choose the smaller packet size.
        let expected_response = make_dlc_pn_frame_with_credits(
            CommandResponse::Response,
            random_dlci,
            false,
            MAX_PACKET_SIZE_FOR_TEST, // MAX_PACKET_SIZE_FOR_TEST < 1000
            /*initial_credits= */ 0,
        );
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            pn,
            expected_response.data,
        );

        // The global session parameters should be set.
        let expected_parameters = SessionParameters { credit_based_flow: false };
        assert_eq!(session.session_parameters(), expected_parameters);

        // Multiple DLC PN requests before a DLC is established can update per-DLC MTU, but
        // session-wide credit_based_flow stays locked to the first PN (RFCOMM 1.2 Section 6.5.1).
        let pn2 =
            make_dlc_pn_frame(CommandResponse::Command, random_dlci, true, PEER_MAX_PACKET_SIZE);
        // Expect to choose the smaller packet size while keeping credit-based flow disabled.
        let expected_response = make_dlc_pn_frame_with_credits(
            CommandResponse::Response,
            random_dlci,
            false,
            PEER_MAX_PACKET_SIZE,
            /*initial_credits=*/ 0,
        );
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            pn2,
            expected_response.data,
        );

        // The global session parameters should remain locked to the first PN.
        let expected_parameters = SessionParameters { credit_based_flow: false };
        assert_eq!(session.session_parameters(), expected_parameters);
    }

    /// Verifies that the max frame size parameter is negotiated per DLC, but the session-wide
    /// credit flow control parameter cannot change.
    #[fuchsia::test]
    fn pn_after_dlc_established() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Remote peer initiates DLC PN over a random DLCI - expect to reply with a PN.
        let user_dlci = DLCI::try_from(4).unwrap();
        let pn = make_dlc_pn_frame(CommandResponse::Command, user_dlci, true, 100);
        let expected_response = make_dlc_pn_frame(CommandResponse::Response, user_dlci, true, 100);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            pn,
            expected_response.data,
        );

        // The global session parameters should be set.
        let expected_parameters = SessionParameters { credit_based_flow: true };
        assert_eq!(session.session_parameters(), expected_parameters);

        // Remote peer sends SABM over a user DLCI - this will establish the DLCI.
        let user_sabm = Frame::make_sabm_command(Role::Initiator, user_dlci);
        let (_channel, _runner) = {
            let mut handle_fut = Box::pin(session.handle_frame(user_sabm));
            exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for channel delivery");
            // We expect a channel to be delivered from the`channel_opened_fn`.
            let c = expect_channel(&mut exec, &mut channel_receiver);
            exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for outgoing frame");
            // We expect to respond to the peer with a positive UA for the established DLC.
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::UnnumberedAcknowledgement,
                Some(user_dlci),
            );
            exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for modem status");
            // We then expect to send our current Modem Signals to the peer.
            expect_mux_command(&mut exec, &mut outgoing_frames, MuxCommandMarker::ModemStatus);
            let runner = assert_matches!(
                exec.run_until_stalled(&mut handle_fut),
                Poll::Ready(Ok(SessionEvent::NewDLC(r))) => r
            );
            (c, runner)
        };

        // There should be an established DLC.
        assert!(session.multiplexer().any_dlc_established());

        // Remote sends a new PN for a different channel and attempts to update the session
        // parameters.
        let user_dlci2 = DLCI::try_from(14).unwrap();
        let pn2 = make_dlc_pn_frame(CommandResponse::Command, user_dlci2, false, 600);
        // We should accept the new frame size (600 < MAX_PACKET_SIZE_FOR_TEST) but credit flow
        // control should remain on.
        let expected_response2 =
            make_dlc_pn_frame(CommandResponse::Response, user_dlci2, true, 600);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            pn2,
            expected_response2.data,
        );

        // The global session parameters should not be updated since the first DLC has
        // already been established.
        assert_eq!(session.session_parameters(), expected_parameters);
    }

    #[fuchsia::test]
    fn test_establish_dlci_request_relays_channel_to_channel_open_fn() {
        let mut exec = fasync::TestExecutor::new();

        // Create and start a SessionInner that relays any opened RFCOMM channels.
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Remote peer sends SABM over a user DLCI - we expect to reply with a UA response.
        let random_dlci = 8;
        let user_dlci = DLCI::try_from(random_dlci).unwrap();
        let user_sabm = Frame::make_sabm_command(Role::Initiator, user_dlci);
        {
            let mut handle_fut = Box::pin(session.handle_frame(user_sabm));
            exec.run_until_stalled(&mut handle_fut).expect_pending("should wait for channel");
            // We expect a channel to be delivered from the`channel_opened_fn`.
            let _c = expect_channel(&mut exec, &mut channel_receiver);
            // Continue to run the `handle_frame` to process the result of the channel delivery.
            exec.run_until_stalled(&mut handle_fut)
                .expect_pending("should wait for outgoing frame");
            // We expect to respond with a positive UA response.
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::UnnumberedAcknowledgement,
                Some(user_dlci),
            );
            exec.run_until_stalled(&mut handle_fut).expect_pending("should wait for modem status");
            // After positively responding, we expect to send our current Modem Signals to indicate
            // readiness.
            expect_mux_command(&mut exec, &mut outgoing_frames, MuxCommandMarker::ModemStatus);
            let _ = exec.run_until_stalled(&mut handle_fut).expect("finished handling frame");
        }
    }

    #[fuchsia::test]
    fn test_no_registered_clients_rejects_establish_dlci_request() {
        let mut exec = fasync::TestExecutor::new();

        // Create the session - set the channel_send_fn to unanimously reject
        // channels, to simulate failure.
        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        session.channel_opened_fn =
            Box::new(|_, _channel| async { Err(format_err!("Always rejecting")) }.boxed());
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Remote peer sends SABM over a user DLCI - this should be rejected with a
        // DM response frame because channel delivery failed.
        let user_dlci = DLCI::try_from(6).unwrap();
        let user_sabm = Frame::make_sabm_command(Role::Initiator, user_dlci);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            user_sabm,
            FrameData::DisconnectedMode,
        );
    }

    #[fuchsia::test]
    fn received_user_data_is_relayed_to_and_from_profile_client() {
        let mut exec = fasync::TestExecutor::new();

        // Create and start a SessionInner that relays any opened RFCOMM channels.
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Establish a user DLCI with an adequate amount of credits - the RFCOMM channel should
        // be delivered to the channel receiver.
        let user_dlci = DLCI::try_from(8).unwrap();
        let _ = session.multiplexer().negotiate_channel_parameters(
            user_dlci,
            DlcNegotiationParameters { max_frame_size: 1000, initial_credits: 7 },
        );
        let (mut profile_client_channel, mut channel_runner) = {
            let mut establish_fut = Box::pin(session.establish_session_channel(user_dlci));
            exec.run_until_stalled(&mut establish_fut).expect_pending("should wait for channel");
            let channel = expect_channel(&mut exec, &mut channel_receiver);
            let runner = exec
                .run_until_stalled(&mut establish_fut)
                .expect("should finish establishing")
                .expect("runner returned");
            (channel, runner)
        };

        // Remote peer sends us user data.
        let pattern = vec![0x00, 0x01, 0x02];
        {
            let user_data_frame = Frame::make_user_data_frame(
                Role::Initiator,
                user_dlci,
                UserData { information: pattern.clone() },
                Some(2), // Remote gives us some more local credits.
            );
            let mut handle_fut = Box::pin(session.handle_frame(user_data_frame));
            assert!(exec.run_until_stalled(&mut handle_fut).is_ready());
            exec.run_until_stalled(&mut channel_runner).expect_pending("runner active");

            // User data should be forwarded to the profile client channel.
            match exec.run_until_stalled(&mut profile_client_channel.next()) {
                Poll::Ready(Some(Ok(buf))) => {
                    assert_eq!(buf, pattern);
                }
                x => panic!("Expected user data but got {:?}", x),
            }

            // Because the remote credit count is sufficiently above the LOW_CREDIT_WATER_MARK, we
            // don't expect any outgoing credit refresh frame.
            poll_stream(&mut exec, &mut outgoing_frames).expect_pending("shouldn't have frames");
        }

        // Profile client responds with it's own data.
        let response = vec![0x09, 0x08, 0x07, 0x06];
        let mut write_fut = profile_client_channel.send(response.clone());
        exec.run_until_stalled(&mut write_fut)
            .expect("should be ready")
            .expect("write should succeed");
        exec.run_until_stalled(&mut channel_runner).expect_pending("runner active");
        // The data should be processed by the SessionChannel, packed as a user data frame, and sent
        // as an outgoing frame.
        expect_user_data_frame(
            &mut exec,
            &mut outgoing_frames,
            UserData { information: response },
            None, // Remote has sufficient credits (6)
        );
    }

    #[fuchsia::test]
    fn test_receiving_invalid_mux_command_results_in_non_supported_command() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        let unsupported_command = 0xff;
        let mut handle_fut = Box::pin(session.handle_frame_parse_error(
            FrameParseError::UnsupportedMuxCommandType(unsupported_command),
        ));
        exec.run_until_stalled(&mut handle_fut).expect_pending("should wait for outgoing frame");

        // We expect an NSC Frame response.
        let expected = FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
            params: MuxCommandParams::NonSupported(NonSupportedCommandParams {
                cr_bit: true,
                non_supported_command: unsupported_command,
            }),
            command_response: CommandResponse::Response,
        }));
        expect_frame(&mut exec, &mut outgoing_frames, expected, None);
        assert!(exec.run_until_stalled(&mut handle_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_disconnect_over_user_dlci_closes_session_channel() {
        let mut exec = fasync::TestExecutor::new();

        // Create and start a SessionInner that relays any opened RFCOMM channel.
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Establish a random user DLCI.
        let user_dlci = DLCI::try_from(6).unwrap();
        let (client_channel, mut channel_runner) = {
            let mut establish_fut = Box::pin(session.establish_session_channel(user_dlci));
            exec.run_until_stalled(&mut establish_fut).expect_pending("should wait for channel");
            let c = expect_channel(&mut exec, &mut channel_receiver);
            let runner = exec
                .run_until_stalled(&mut establish_fut)
                .expect("should finish establishing")
                .expect("runner returned");
            (c, runner)
        };
        assert!(session.multiplexer().any_dlc_established());

        // Receive a disconnect command - should close the channel for the provided DLCI and
        // respond with UA.
        let disc = Frame::make_disc_command(Role::Initiator, user_dlci);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            disc.clone(),
            FrameData::UnnumberedAcknowledgement,
        );
        assert!(!session.multiplexer().dlci_established(&user_dlci));
        exec.run_until_stalled(&mut channel_runner).expect("runner aborted on peer DISC");
        let mut client_closed = pin!(client_channel.closed());
        let _ = exec.run_until_stalled(&mut client_closed).expect("client channel closed");

        // Receiving a disconnect again on the already-closed DLCI should result in a DM response.
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            disc,
            FrameData::DisconnectedMode,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_disconnect_over_mux_control_closes_session(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (session_fut, mut remote) = setup_session_task(transport);
        let mut session_fut = pin!(session_fut);
        exec.run_until_stalled(&mut session_fut)
            .expect_pending("shouldn't be done while remote is live");

        {
            let remote_closed_fut = remote.closed();
            let mut remote_closed_fut = pin!(remote_closed_fut);
            exec.run_until_stalled(&mut remote_closed_fut)
                .expect_pending("shouldn't be done while remote is live");
        }

        // Remote sends SABM to start up session multiplexer.
        let sabm = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, sabm);
        exec.run_until_stalled(&mut session_fut)
            .expect_pending("shouldn't be done while remote is live");
        // Expect the outgoing acknowledgement for the SABM.
        expect_frame_received_by_peer(&mut exec, &mut remote);

        // Remote sends us a disconnect frame over the Mux Control DLCI.
        let disconnect = Frame::make_disc_command(Role::Initiator, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, disconnect);
        // Once we process the disconnect, the session should terminate.
        let _ = exec.run_until_stalled(&mut session_fut).expect("Session is done now");
        // Expect the outgoing acknowledgement for the disconnect.
        expect_frame_received_by_peer(&mut exec, &mut remote);

        // Remote should be closed, since the session has terminated.
        {
            let remote_closed_fut = remote.closed();
            let mut remote_closed_fut = pin!(remote_closed_fut);
            let _ = exec
                .run_until_stalled(&mut remote_closed_fut)
                .expect("L2CAP channel should be closed now");
        }
    }

    #[fuchsia::test]
    fn test_start_multiplexer() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        assert!(!session.multiplexer().started());

        // Initiate multiplexer startup - we expect to send a SABM frame.
        {
            let mut start_mux_fut = Box::pin(session.start_multiplexer());
            exec.run_until_stalled(&mut start_mux_fut)
                .expect_pending("should wait for outgoing frame");
            // The outgoing frame should be an SABM.
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::SetAsynchronousBalancedMode,
                Some(DLCI::MUX_CONTROL_DLCI),
            );
            assert_matches!(exec.run_until_stalled(&mut start_mux_fut), Poll::Ready(Ok(_)));
        }

        // Attempting to start the multiplexer while it's already starting should fail.
        {
            let mut start_mux_fut = Box::pin(session.start_multiplexer());
            assert_matches!(exec.run_until_stalled(&mut start_mux_fut), Poll::Ready(Err(_)));
        }

        // Simulate peer responding positively with a UA - this should complete startup.
        {
            let mut handle_fut =
                Box::pin(session.handle_frame(Frame::make_ua_response(
                    Role::Unassigned,
                    DLCI::MUX_CONTROL_DLCI,
                )));
            assert!(exec.run_until_stalled(&mut handle_fut).is_ready());
        }
        // Multiplexer startup should finish with the initiator role.
        assert!(session.multiplexer().started());
        assert_eq!(session.role(), Role::Initiator);
    }

    #[fuchsia::test]
    fn test_peer_rejects_multiplexer_startup() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        assert!(!session.multiplexer().started());
        // Initiate multiplexer startup - we expect to send a SABM frame.
        {
            let mut start_mux_fut = Box::pin(session.start_multiplexer());
            exec.run_until_stalled(&mut start_mux_fut)
                .expect_pending("should wait for outgoing frame");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::SetAsynchronousBalancedMode,
                Some(DLCI::MUX_CONTROL_DLCI),
            );
            assert_matches!(exec.run_until_stalled(&mut start_mux_fut), Poll::Ready(Ok(_)));
        }
        // Simulate peer responding negatively with a DM - this should cancel startup.
        {
            let mut handle_fut =
                Box::pin(session.handle_frame(Frame::make_dm_response(
                    Role::Unassigned,
                    DLCI::MUX_CONTROL_DLCI,
                )));
            assert!(exec.run_until_stalled(&mut handle_fut).is_ready());
        }
        // The multiplexer should not be started and should still be Unassigned.
        assert!(!session.multiplexer().started());
        assert_eq!(session.role(), Role::Unassigned);
    }

    #[fuchsia::test]
    fn test_initiating_parameter_negotiation_expects_response() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();

        // Attempting to negotiate parameters before mux startup should fail.
        assert!(!session.multiplexer().started());
        let user_dlci = DLCI::try_from(3).unwrap();
        {
            let mut pn_fut = Box::pin(session.start_parameter_negotiation(user_dlci));
            assert_matches!(exec.run_until_stalled(&mut pn_fut), Poll::Ready(Err(_)));
        }

        assert!(session.multiplexer().start(Role::Initiator).is_ok());
        // Initiating PN should be OK now. Upon receiving response, the session parameters
        // should get set.
        {
            let mut pn_fut = Box::pin(session.start_parameter_negotiation(user_dlci));
            exec.run_until_stalled(&mut pn_fut).expect_pending("should wait for outgoing frame");
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut pn_fut), Poll::Ready(Ok(_)));
        }
        // Simulate peer responding positively - the parameters should be negotiated.
        {
            let mut handle_fut = Box::pin(session.handle_frame(make_dlc_pn_frame(
                CommandResponse::Response,
                user_dlci,
                true,                 // Peer supports credit-based flow control.
                PEER_MAX_PACKET_SIZE, // Peer supports max-frame-size of 100.
            )));
            assert_matches!(exec.run_until_stalled(&mut handle_fut), Poll::Ready(Ok(_)));
        }
        assert!(session.multiplexer().parameters_negotiated());
        let expected_parameters = SessionParameters { credit_based_flow: true };
        assert_eq!(session.multiplexer().parameters(), expected_parameters);
    }

    #[fuchsia::test]
    fn test_peer_rejects_parameter_negotiation_with_dm() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();
        let (outbound_fn, mut outbound_channels) = create_outbound_relay();
        assert!(session.multiplexer().start(Role::Initiator).is_ok());

        // Request to open a channel - should initiate parameter negotiation.
        let server_channel = ServerChannel::try_from(13).unwrap();
        let user_dlci = server_channel.to_dlci(Role::Responder).unwrap();
        {
            let mut open_fut = Box::pin(session.open_remote_channel(server_channel, outbound_fn));
            exec.run_until_stalled(&mut open_fut).expect_pending("should wait for outgoing frame");
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(_)));
        }
        // Simulate peer responding negatively with a DM response.
        {
            let mut handle_fut =
                Box::pin(session.handle_frame(Frame::make_dm_response(Role::Responder, user_dlci)));
            assert_matches!(exec.run_until_stalled(&mut handle_fut), Poll::Ready(Ok(_)));
        }
        // The session-wide parameters should not be negotiated.
        assert_matches!(
            session.multiplexer().parameter_negotiation_state(),
            ParameterNegotiationState::NotNegotiated
        );
        // Client should be notified of cancellation.
        expect_channel_error(&mut exec, &mut outbound_channels, ErrorCode::Canceled);
    }

    #[fuchsia::test]
    fn test_peer_rejects_parameter_negotiation_with_disc() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, mut outgoing_frames, _inbound_channels) = setup_session();
        let (outbound_fn, mut outbound_channels) = create_outbound_relay();
        assert!(session.multiplexer().start(Role::Initiator).is_ok());

        // Request to open a channel - should initiate parameter negotiation.
        let server_channel = ServerChannel::try_from(13).unwrap();
        let user_dlci = server_channel.to_dlci(Role::Responder).unwrap();
        {
            let mut open_fut = Box::pin(session.open_remote_channel(server_channel, outbound_fn));
            exec.run_until_stalled(&mut open_fut).expect_pending("should wait for outgoing frame");
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(_)));
        }
        // Simulate peer responding negatively with a Disconnect command - we expect to positively
        // reply with a UA.
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            Frame::make_disc_command(Role::Responder, user_dlci),
            FrameData::UnnumberedAcknowledgement,
        );
        // The session-wide parameters should not be negotiated.
        assert_matches!(
            session.multiplexer().parameter_negotiation_state(),
            ParameterNegotiationState::NotNegotiated
        );
        // Client should be notified of cancellation.
        expect_channel_error(&mut exec, &mut outbound_channels, ErrorCode::Canceled);
    }

    #[fuchsia::test]
    fn test_open_channel_request_establishes_channel_after_mux_startup_and_pn() {
        let mut exec = fasync::TestExecutor::new();

        // Create and start a SessionInner that relays any opened RFCOMM channels.
        let (mut session, mut outgoing_frames, _inbound_channels) = setup_session();
        let (outbound_fn, mut outbound_channels) = create_outbound_relay();

        // Initiate an open RFCOMM channel request with a random valid ServerChannel.
        let server_channel = ServerChannel::try_from(5).unwrap();
        {
            let mut open_fut = Box::pin(session.open_remote_channel(server_channel, outbound_fn));
            exec.run_until_stalled(&mut open_fut).expect_pending("should wait for outgoing frame");
            // Since the multiplexer has not started, we first expect to send an SABM over the
            // MUX Control DLCI to the remote peer.
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::SetAsynchronousBalancedMode,
                Some(DLCI::MUX_CONTROL_DLCI),
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(_)));
        }
        {
            // Simulate peer responding positively with a UA.
            let mut handle_fut = Box::pin(
                session
                    .handle_frame(Frame::make_ua_response(Role::Responder, DLCI::MUX_CONTROL_DLCI)),
            );
            exec.run_until_stalled(&mut handle_fut)
                .expect_pending("should wait for outgoing frame");
            // We then expect the session to initiate a Parameter Negotiation request since
            // the session has not negotiated parameters.
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut handle_fut), Poll::Ready(Ok(_)));
        }

        let expected_dlci = server_channel.to_dlci(Role::Responder).unwrap();
        {
            // Simulate the peer's positive response to the DLC PN request. We then expect an
            // outgoing SABM command to establish the user channel.
            handle_and_expect_frame(
                &mut exec,
                &mut session,
                &mut outgoing_frames,
                make_dlc_pn_frame(
                    CommandResponse::Response,
                    expected_dlci,
                    true,                 // Peer supports credit-based flow control.
                    PEER_MAX_PACKET_SIZE, // Peer supports max frame size of 100.
                ),
                FrameData::SetAsynchronousBalancedMode, // Outgoing SABM.
            );
        }

        let _runner = {
            // Remote peer replies positively to the open channel request.
            let mut handle_fut = Box::pin(
                session.handle_frame(Frame::make_ua_response(Role::Responder, expected_dlci)),
            );
            exec.run_until_stalled(&mut handle_fut).expect_pending("should wait for channel");
            // We then expect to open a local RFCOMM channel to be relayed to a profile client. The
            // max TX of the delivered RFCOMM channel should be the negotiated smaller packet size.
            let channel = expect_channel(&mut exec, &mut outbound_channels);
            assert_eq!(channel.max_tx_size(), PEER_MAX_PACKET_SIZE as usize);
            exec.run_until_stalled(&mut handle_fut)
                .expect_pending("should wait for outgoing frame");
            // Upon successful channel delivery, we expect an outgoing ModemStatus frame to
            // be sent.
            expect_mux_command(&mut exec, &mut outgoing_frames, MuxCommandMarker::ModemStatus);
            assert_matches!(
                exec.run_until_stalled(&mut handle_fut),
                Poll::Ready(Ok(SessionEvent::NewDLC(r))) => r
            )
        };

        // The DLCI should be established.
        assert!(session.multiplexer().dlci_established(&expected_dlci));
    }

    #[fuchsia::test]
    fn test_open_channel_request_rejected_by_peer() {
        let mut exec = fasync::TestExecutor::new();

        // Start SessionInner - don't expect any relayed channels.
        let (mut session, mut outgoing_frames, _inbound_channels) = setup_session();
        let (outbound_fn, mut outbound_channels) = create_outbound_relay();
        session.channel_opened_fn =
            Box::new(|_, _channel| async { panic!("Don't expect channels!") }.boxed());
        assert!(session.multiplexer().start(Role::Initiator).is_ok());

        let server_channel = ServerChannel::try_from(5).unwrap();
        let expected_dlci = server_channel.to_dlci(Role::Responder).unwrap();
        // Simulate PN finishing ahead of time so that we can directly test the rejection case.
        let _ = session.handle_parameter_negotiation(&ParameterNegotiationParams::default_command(
            expected_dlci,
            MAX_PACKET_SIZE_FOR_TEST,
        ));
        // Initiate an open RFCOMM channel request with a random valid ServerChannel. Expect
        // an outgoing SABM.
        {
            let mut open_fut = Box::pin(session.open_remote_channel(server_channel, outbound_fn));
            exec.run_until_stalled(&mut open_fut).expect_pending("should wait for outgoing frame");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::SetAsynchronousBalancedMode,
                Some(expected_dlci),
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(_)));
        }
        {
            // Simulate peer responding negatively with a DM.
            let mut handle_fut = Box::pin(
                session.handle_frame(Frame::make_dm_response(Role::Responder, expected_dlci)),
            );
            assert_matches!(exec.run_until_stalled(&mut handle_fut), Poll::Ready(Ok(_)));
        }
        // The DLCI should not be established due to peer rejection - client should be notified.
        assert!(!session.multiplexer().dlci_established(&expected_dlci));
        expect_channel_error(&mut exec, &mut outbound_channels, ErrorCode::Canceled);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_cancellation_during_open_channel_notifies_client(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (mut remote, local) = create_test_channels(transport);
        let (channel_open_fn, _inbound_channels) = create_inbound_relay();
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(42), local, channel_open_fn);
        let (outbound_fn, mut outbound_channels) = create_outbound_relay();

        // Local profile client requests to open an RFCOMM channel.
        let server_channel = ServerChannel::try_from(2).unwrap();
        {
            let mut open_fut = Box::pin(session.open_rfcomm_channel(server_channel, outbound_fn));
            assert!(exec.run_until_stalled(&mut open_fut).is_ready());
        }
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // Remote should receive an RFCOMM frame to start up the multiplexer.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // Remote responds positively.
        let ua = Frame::make_ua_response(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, ua);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // Remote should receive an RFCOMM frame to negotiate parameters.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // Remote disconnects - drive the session runner to completion.
        drop(remote);
        exec.run_until_stalled(&mut session_runner).expect("session runner should finish");
        // Client should be notified of cancellation.
        expect_channel_error(&mut exec, &mut outbound_channels, ErrorCode::Canceled);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn session_close_request_before_mux_startup_is_no_op(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (remote, local) = create_test_channels(transport);
        let (channel_open_fn, _inbound_channels) = create_inbound_relay();
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(52), local, channel_open_fn);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // Some local client (via the RfcommTest API) requests to close the RFCOMM session.
        {
            let mut close_fut = Box::pin(session.close());
            assert!(exec.run_until_stalled(&mut close_fut).is_ready());
        }
        exec.run_until_stalled(&mut session_runner).expect_pending("session still active");

        // Because the RFCOMM session hasn't been established yet, the close request is a
        // no-op. The underlying L2CAP channel should still be open.
        let mut channel_closed_fut = Box::pin(remote.closed());
        exec.run_until_stalled(&mut channel_closed_fut)
            .expect_pending("shouldn't be done while session active");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn session_close_request_results_in_disconnect_frame_to_peer(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (mut remote, local) = create_test_channels(transport);
        let (channel_open_fn, _inbound_channels) = create_inbound_relay();
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(52), local, channel_open_fn);

        // Manually start the multiplexer.
        {
            let mut start_fut = Box::pin(session.initiate_multiplexer_startup());
            assert!(exec.run_until_stalled(&mut start_fut).is_ready());
        }
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // Expect outgoing SABM and simulate peer positive response.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        let ua = Frame::make_ua_response(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, ua);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // Some client (presumably via the RfcommTest API) requests to close the RFCOMM session.
        {
            let mut close_fut = Box::pin(session.close());
            assert!(exec.run_until_stalled(&mut close_fut).is_ready());
        }
        exec.run_until_stalled(&mut session_runner).expect_pending("session waiting for UA");

        // Remote should receive an RFCOMM frame to Disconnect.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        {
            // The session (and therefore L2CAP channel) should only close after the
            // peer acknowledges.
            let mut channel_closed_fut = Box::pin(remote.closed());
            exec.run_until_stalled(&mut channel_closed_fut)
                .expect_pending("shouldn't finish while session active");
        }
        // Remote responds positively.
        let ua = Frame::make_ua_response(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, ua);
        exec.run_until_stalled(&mut session_runner).expect("session runner should finish");

        // At this point, the L2CAP channel should be closed.
        let mut channel_closed_fut = Box::pin(remote.closed());
        assert!(exec.run_until_stalled(&mut channel_closed_fut).is_ready());
    }

    #[fuchsia::test]
    fn test_open_multiple_channels_establishes_channels_after_acknowledgement() {
        let mut exec = fasync::TestExecutor::new();

        // Create and start a SessionInner that relays any opened RFCOMM channels.
        let (mut session, mut outgoing_frames, _inbound_channels) = setup_session();
        let (outbound_fn, _outbound_channels1) = create_outbound_relay();
        let (outbound_fn2, _outbound_channels2) = create_outbound_relay();

        // The session multiplexer has started.
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Initiate an open RFCOMM channel request with a random valid ServerChannel.
        let server_channel = ServerChannel::try_from(5).unwrap();
        let expected_dlci = server_channel.to_dlci(Role::Initiator).unwrap();
        {
            let mut open_fut = Box::pin(session.open_remote_channel(server_channel, outbound_fn));
            exec.run_until_stalled(&mut open_fut).expect_pending("should wait for outgoing frame");
            // We expect the session to initiate a Parameter Negotiation request (UIH Frame),
            // for the DLCI. We do this for every DLC.
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(_)));
        }

        // Before the peer responds, we get another request to open a different RFCOMM channel.
        let server_channel2 = ServerChannel::try_from(9).unwrap();
        let expected_dlci2 = server_channel2.to_dlci(Role::Initiator).unwrap();
        {
            // We expect the session to initiate a Parameter Negotiation request (UIH Frame),
            // for the DLCI. We do this for every DLC.
            let mut open_fut = Box::pin(session.open_remote_channel(server_channel2, outbound_fn2));
            exec.run_until_stalled(&mut open_fut).expect_pending("should wait for outgoing frame");
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(_)));
        }

        // Simulate the peer's positive response to the first DLC PN request. We expect an
        // outgoing SABM.
        let pn_frame = make_dlc_pn_frame(
            CommandResponse::Response,
            expected_dlci,
            true, // Supports credit-based flow control.
            100,  // Supports max frame size of 100.
        );
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            pn_frame,
            FrameData::SetAsynchronousBalancedMode,
        );
        // Simulate the peer's positive response to the second DLC PN request. We expect an
        // outgoing SABM.
        let pn_frame = make_dlc_pn_frame(
            CommandResponse::Response,
            expected_dlci2,
            true, // Supports credit-based flow control.
            105,  // Supports max frame size of 105.
        );
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            pn_frame,
            FrameData::SetAsynchronousBalancedMode,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_open_rfcomm_channel_relays_channel_to_callback(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let l2cap_max_packet_size = 500;
        let (mut remote, local) =
            create_test_channels_with_max_tx(transport, l2cap_max_packet_size);
        let (channel_open_fn, _inbound_channels) = create_inbound_relay();
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(321), local, channel_open_fn);
        let (outbound_fn, mut outbound_channels) = create_outbound_relay();

        // 1. Simulate local profile client requesting to open an RFCOMM channel.
        let server_channel = ServerChannel::try_from(2).unwrap();
        let expected_dlci = server_channel.to_dlci(Role::Responder).unwrap();
        {
            let mut open_fut = Box::pin(session.open_rfcomm_channel(server_channel, outbound_fn));
            assert!(exec.run_until_stalled(&mut open_fut).is_ready());
        }
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // 2. Remote should receive an RFCOMM frame to start up the multiplexer.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // 3. Remote responds positively.
        let ua = Frame::make_ua_response(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, ua);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // 4. Remote should receive an RFCOMM frame to negotiate parameters.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // 5. Remote responds positively with a large max packet size.
        let pn_response = make_dlc_pn_frame(CommandResponse::Response, expected_dlci, true, 1000);
        send_peer_frame(&mut exec, &mut remote, pn_response);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // 6. Remote should receive an RFCOMM frame to establish the `expected_dlci`.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // 7. Remote responds positively.
        let ua = Frame::make_ua_response(Role::Responder, expected_dlci);
        send_peer_frame(&mut exec, &mut remote, ua);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        // Mux startup, Parameter negotiation, and channel establishment are complete.
        // The RFCOMM
        // channel should be ready and relayed to the client - with our preferred packet size less
        // RFCOMM header bytes since ours is smaller.
        let channel = expect_channel(&mut exec, &mut outbound_channels);
        assert_eq!(channel.max_tx_size(), l2cap_max_packet_size - 6);

        // Client trying to connect again on the same channel should fail immediately.
        let (outbound_fn2, mut outbound_channels2) = create_outbound_relay();
        let mut open_fut = Box::pin(session.open_rfcomm_channel(server_channel, outbound_fn2));
        assert!(exec.run_until_stalled(&mut open_fut).is_ready());
        expect_channel_error(&mut exec, &mut outbound_channels2, ErrorCode::Canceled);
    }

    #[fuchsia::test]
    fn test_open_same_rfcomm_channel_fails() {
        let mut exec = fasync::TestExecutor::new();

        // Create and start a SessionInner that relays any opened RFCOMM channels.
        let (mut session, mut outgoing_frames, _inbound_channels) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());
        let (outbound_fn, mut outbound_channels1) = create_outbound_relay();
        let (outbound_fn2, mut outbound_channels2) = create_outbound_relay();

        // Initiate an open RFCOMM channel request.
        let server_channel = ServerChannel::try_from(5).unwrap();
        {
            let mut open_fut = Box::pin(session.open_remote_channel(server_channel, outbound_fn));
            exec.run_until_stalled(&mut open_fut).expect_pending("should wait for outgoing frame");
            // Expect to initiate PN.
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(_)));
        }
        // Before peer responds, client tries to request to open the same channel - failure.
        let mut open_fut = Box::pin(session.open_remote_channel(server_channel, outbound_fn2));
        assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Err(_)));
        // Client should be notified that the second request failed.
        expect_channel_error(&mut exec, &mut outbound_channels2, ErrorCode::Failed);
        // First request should still be alive - nothing relayed.
        poll_stream(&mut exec, &mut outbound_channels1).expect_pending("nothing relayed")
    }

    #[fuchsia::test]
    fn send_rls_before_mux_startup_returns_error() {
        let mut exec = fasync::TestExecutor::new();

        let (mut session, _outgoing_frames, _inbound_channels) = setup_session();

        // Initiate an RLS update command.
        let server_channel = ServerChannel::try_from(3).unwrap();
        let mut rls_fut = Box::pin(session.send_remote_line_status(server_channel, None));
        match exec.run_until_stalled(&mut rls_fut) {
            Poll::Ready(Err(Error::MultiplexerNotStarted)) => {}
            x => panic!("Expected ready with error but got: {:?}", x),
        }
    }

    #[fuchsia::test]
    fn send_rls_before_channel_establishment_returns_error() {
        let mut exec = fasync::TestExecutor::new();

        let our_role = Role::Responder;
        let (mut session, _outgoing_frames, _inbound_channels) = setup_session();
        assert!(session.multiplexer().start(our_role).is_ok());

        // Initiate an RLS update for some channel that has not been established.
        let server_channel = ServerChannel::try_from(3).expect("should be valid server channel");
        let expected_dlci = server_channel.to_dlci(our_role).expect("should be valid dlci");

        let mut rls_fut = Box::pin(session.send_remote_line_status(server_channel, None));
        match exec.run_until_stalled(&mut rls_fut) {
            Poll::Ready(Err(Error::ChannelNotEstablished(dlci))) => {
                assert_eq!(dlci, expected_dlci);
            }
            x => panic!("Expected ready with error but got: {:?}", x),
        }
    }

    #[fuchsia::test]
    fn rls_command_received_by_peer() {
        let mut exec = fasync::TestExecutor::new();

        let our_role = Role::Responder;
        let remote_peer_role = our_role.opposite_role();
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(our_role).is_ok());

        // Remote peer wants to open an RFCOMM channel for some service provided by this device.
        let server_channel_number =
            ServerChannel::try_from(2).expect("valid server channel number");
        let expected_dlci = server_channel_number.to_dlci(our_role).expect("valid DLCI");

        let user_sabm = Frame::make_sabm_command(remote_peer_role, expected_dlci);
        let (_rfcomm_channel, _runner) = {
            let mut handle_fut = Box::pin(session.handle_frame(user_sabm));
            exec.run_until_stalled(&mut handle_fut).expect_pending("should wait for channel");
            // We expect a channel to be delivered to the local client (e.g to the `channel_receiver`).
            let _c = expect_channel(&mut exec, &mut channel_receiver);
            // After successfully delivering the channel to a local client, we expect to notify the peer with
            // a positive UA response.
            exec.run_until_stalled(&mut handle_fut)
                .expect_pending("should wait for outgoing frame");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::UnnumberedAcknowledgement,
                Some(expected_dlci),
            );

            // After positively responding, we expect to send our current Modem Signals to indicate
            // readiness.
            exec.run_until_stalled(&mut handle_fut)
                .expect_pending("should wait for outgoing frame");
            expect_mux_command(&mut exec, &mut outgoing_frames, MuxCommandMarker::ModemStatus);
            let runner = assert_matches!(
                exec.run_until_stalled(&mut handle_fut),
                Poll::Ready(Ok(SessionEvent::NewDLC(r))) => r
            );
            (_c, runner)
        };

        // An RFCOMM channel at `expected_dlci` has been established. Sending an RLS update to the peer
        // should succeed.
        let error_status = Some(RlsError::Overrun);
        {
            let mut rls_fut =
                Box::pin(session.send_remote_line_status(server_channel_number, error_status));
            exec.run_until_stalled(&mut rls_fut).expect_pending("should wait for outgoing frame");
            expect_mux_command(&mut exec, &mut outgoing_frames, MuxCommandMarker::RemoteLineStatus);
            assert_matches!(exec.run_until_stalled(&mut rls_fut), Poll::Ready(Ok(_)));
        }

        // Peer would typically respond by echoing the RLS - nothing to be done thereafter.
        let mux_command = MuxCommand {
            params: MuxCommandParams::RemoteLineStatus(RemoteLineStatusParams::new(
                expected_dlci,
                error_status,
            )),
            command_response: CommandResponse::Response,
        };
        let peer_rls = Frame::make_mux_command(remote_peer_role, mux_command);
        {
            let mut handle_fut = Box::pin(session.handle_frame(peer_rls));
            assert_matches!(
                exec.run_until_stalled(&mut handle_fut),
                Poll::Ready(Ok(SessionEvent::Continue))
            );
        }
    }

    #[fuchsia::test]
    fn multiplexer_startup_collision() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, _rfcomm_channels) = setup_session();

        // Initiate local multiplexer startup, which transitions the session to `Negotiating`
        // and sends an SABM command on DLCI 0.
        let mut start_mux_fut = Box::pin(session.start_multiplexer());
        exec.run_until_stalled(&mut start_mux_fut).expect_pending("should wait for outgoing frame");

        expect_frame(
            &mut exec,
            &mut outgoing_frames,
            FrameData::SetAsynchronousBalancedMode,
            Some(DLCI::MUX_CONTROL_DLCI),
        );
        assert_matches!(exec.run_until_stalled(&mut start_mux_fut), Poll::Ready(Ok(_)));
        drop(start_mux_fut);

        assert_eq!(session.role(), Role::Negotiating);

        // Simulate a collision: the peer sends its own SABM on DLCI 0 before we receive the UA
        // response to our SABM. We must reject the peer's attempt with a Disconnected Mode (DM)
        // response while maintaining our `Negotiating` state.
        let peer_sabm = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            peer_sabm,
            FrameData::DisconnectedMode,
        );
        assert_eq!(session.role(), Role::Negotiating);

        // The peer resolves the collision on its end and rejects our startup attempt with a DM.
        // Upon receiving this rejection, we must reset the multiplexer to the `Unassigned` state.
        let peer_dm = Frame::make_dm_response(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        let mut handle_fut = Box::pin(session.handle_frame(peer_dm));
        assert_matches!(
            exec.run_until_stalled(&mut handle_fut),
            Poll::Ready(Ok(SessionEvent::Continue))
        );
        drop(handle_fut);

        assert_eq!(session.role(), Role::Unassigned);
        assert!(!session.multiplexer().started());
    }

    #[fuchsia::test]
    fn local_channel_disconnect_receives_ua() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        let user_dlci = DLCI::try_from(8).unwrap();
        let _ = session.multiplexer().negotiate_channel_parameters(
            user_dlci,
            DlcNegotiationParameters { max_frame_size: 1000, initial_credits: 7 },
        );
        let (profile_client_channel, mut channel_runner) = {
            let mut establish_fut = Box::pin(session.establish_session_channel(user_dlci));
            exec.run_until_stalled(&mut establish_fut).expect_pending("should wait for channel");
            let channel = expect_channel(&mut exec, &mut channel_receiver);
            let runner = exec
                .run_until_stalled(&mut establish_fut)
                .expect("should finish establishing")
                .expect("runner returned");
            (channel, runner)
        };
        assert!(session.multiplexer().dlci_established(&user_dlci));

        // When the local application drops its channel endpoint, the channel runner must
        // initiate disconnection by transmitting a DISC frame to the peer.
        drop(profile_client_channel);
        exec.run_until_stalled(&mut channel_runner).expect_pending("waiting to send DISC");
        expect_frame(&mut exec, &mut outgoing_frames, FrameData::Disconnect, Some(user_dlci));
        exec.run_until_stalled(&mut channel_runner).expect("runner finishes after sending DISC");

        // Receiving an Unnumbered Acknowledgement (UA) response from the peer confirms
        // the disconnection, and the channel should no longer be considered established.
        let peer_ua = Frame::make_ua_response(Role::Initiator, user_dlci);
        let mut handle_fut = Box::pin(session.handle_frame(peer_ua));
        assert_matches!(
            exec.run_until_stalled(&mut handle_fut),
            Poll::Ready(Ok(SessionEvent::Continue))
        );
        drop(handle_fut);

        assert!(!session.multiplexer().dlci_established(&user_dlci));
    }

    #[fuchsia::test]
    fn local_channel_disconnect_receives_dm() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        let user_dlci = DLCI::try_from(8).unwrap();
        let _ = session.multiplexer().negotiate_channel_parameters(
            user_dlci,
            DlcNegotiationParameters { max_frame_size: 1000, initial_credits: 7 },
        );
        let (profile_client_channel, mut channel_runner) = {
            let mut establish_fut = Box::pin(session.establish_session_channel(user_dlci));
            exec.run_until_stalled(&mut establish_fut).expect_pending("should wait for channel");
            let channel = expect_channel(&mut exec, &mut channel_receiver);
            let runner = exec
                .run_until_stalled(&mut establish_fut)
                .expect("should finish establishing")
                .expect("runner returned");
            (channel, runner)
        };
        assert!(session.multiplexer().dlci_established(&user_dlci));

        // Local client drops the channel, triggering a DISC frame.
        drop(profile_client_channel);
        exec.run_until_stalled(&mut channel_runner).expect_pending("waiting to send DISC");
        expect_frame(&mut exec, &mut outgoing_frames, FrameData::Disconnect, Some(user_dlci));
        exec.run_until_stalled(&mut channel_runner).expect("runner finishes after sending DISC");

        // If the peer responds with Disconnected Mode (DM) instead of UA (indicating it was
        // already disconnected or rejected the command), we handle it gracefully and close
        // the local channel representation.
        let peer_dm = Frame::make_dm_response(Role::Initiator, user_dlci);
        let mut handle_fut = Box::pin(session.handle_frame(peer_dm));
        assert_matches!(
            exec.run_until_stalled(&mut handle_fut),
            Poll::Ready(Ok(SessionEvent::Continue))
        );
        drop(handle_fut);

        assert!(!session.multiplexer().dlci_established(&user_dlci));
    }

    #[fuchsia::test]
    fn user_data_on_unestablished_channel() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, _channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Perform parameter negotiation for a DLCI, which registers the channel configuration
        // but does not establish the data path (requires SABM/UA handshake).
        let user_dlci = DLCI::try_from(8).unwrap();
        let pn_command = ParameterNegotiationParams::default_command(user_dlci, 100);
        let _ = session.handle_parameter_negotiation(&pn_command);
        assert!(!session.multiplexer().dlci_established(&user_dlci));

        // Injecting user data on this unestablished channel must fail. The session should
        // reject the data and respond to the peer with a DM frame.
        let user_data = Frame::make_user_data_frame(
            Role::Initiator,
            user_dlci,
            UserData { information: vec![1, 2, 3] },
            None,
        );
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            user_data,
            FrameData::DisconnectedMode,
        );
        assert!(!session.multiplexer().dlci_established(&user_dlci));
    }

    #[fuchsia::test]
    fn unexpected_mux_response() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, _outgoing_frames, _channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        // Inject a multiplexer response (e.g. PN response) that does not match any outstanding
        // request from our side. This must be treated as a protocol error, but should not
        // bring down the entire multiplexer session.
        let user_dlci = DLCI::try_from(8).unwrap();
        let pn_response = make_dlc_pn_frame(CommandResponse::Response, user_dlci, true, 100);

        let mut handle_fut = Box::pin(session.handle_frame(pn_response));
        assert_matches!(exec.run_until_stalled(&mut handle_fut), Poll::Ready(Err(_)));
        drop(handle_fut);

        assert!(session.multiplexer().started());
    }

    #[fuchsia::test]
    fn repeat_pn_on_established_dlc_echoes_active_mtu_and_zero_credits() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, mut channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        let user_dlci = DLCI::try_from(8).unwrap();

        // Initial PN negotiates MTU 500 and grants DEFAULT_INITIAL_CREDITS.
        let initial_pn = make_dlc_pn_frame(CommandResponse::Command, user_dlci, true, 500);
        let expected_initial_resp =
            make_dlc_pn_frame(CommandResponse::Response, user_dlci, true, 500);
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            initial_pn,
            expected_initial_resp.data,
        );

        // Establish the DLC via SABM and keep the local channel alive.
        let user_sabm = Frame::make_sabm_command(Role::Initiator, user_dlci);
        let (_local_channel, _runner) = {
            let mut handle_fut = Box::pin(session.handle_frame(user_sabm));
            exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for channel delivery");
            let c = expect_channel(&mut exec, &mut channel_receiver);
            exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for UA");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::UnnumberedAcknowledgement,
                Some(user_dlci),
            );
            exec.run_until_stalled(&mut handle_fut).expect_pending("waiting for MSC");
            expect_mux_command(&mut exec, &mut outgoing_frames, MuxCommandMarker::ModemStatus);
            let runner = assert_matches!(
                exec.run_until_stalled(&mut handle_fut),
                Poll::Ready(Ok(SessionEvent::NewDLC(r))) => r
            );
            (c, runner)
        };
        assert!(session.multiplexer().dlci_established(&user_dlci));

        // Repeat PN on the already-established DLC must echo the active MTU (500) with CL = 0x0
        // (`Unsupported`) and 0 credits, regardless of whether the peer sends CL = 0x0 (per
        // RFCOMM 1.2 Section 5.5.3) or CL = 0xF.
        let expected_repeat_resp =
            make_dlc_pn_frame_with_credits(CommandResponse::Response, user_dlci, false, 500, 0);
        for peer_credit_flow in [false, true] {
            let repeat_pn =
                make_dlc_pn_frame(CommandResponse::Command, user_dlci, peer_credit_flow, 200);
            handle_and_expect_frame(
                &mut exec,
                &mut session,
                &mut outgoing_frames,
                repeat_pn,
                expected_repeat_resp.data.clone(),
            );
        }
    }

    #[fuchsia::test]
    fn role_collision_retry_processes_pending_outbound_channels() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, _channel_receiver) = setup_session();

        // Local client requests an outbound channel, triggering SABM(0).
        let server_channel = ServerChannel::try_from(5).unwrap();
        {
            let mut open_fut =
                Box::pin(session.open_remote_channel(server_channel, Box::new(|_| Ok(()))));
            exec.run_until_stalled(&mut open_fut).expect_pending("waiting for SABM(0)");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::SetAsynchronousBalancedMode,
                Some(DLCI::MUX_CONTROL_DLCI),
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(())));
        }
        assert_eq!(session.role(), Role::Negotiating);

        // Role collision: peer also sends SABM(0), so we reply DM(0).
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI),
            FrameData::DisconnectedMode,
        );

        // Peer replies DM(0) to our SABM(0), resetting our role to Unassigned.
        {
            let mut dm_fut =
                Box::pin(session.handle_frame(Frame::make_dm_response(
                    Role::Unassigned,
                    DLCI::MUX_CONTROL_DLCI,
                )));
            assert_matches!(
                exec.run_until_stalled(&mut dm_fut),
                Poll::Ready(Ok(SessionEvent::Continue))
            );
        }
        assert_eq!(session.role(), Role::Unassigned);

        // Peer retries SABM(0). We accept as Responder (UA(0)) and must process the pending
        // outbound channel request by sending PN for it.
        {
            let mut sabm_fut =
                Box::pin(session.handle_frame(Frame::make_sabm_command(
                    Role::Unassigned,
                    DLCI::MUX_CONTROL_DLCI,
                )));
            exec.run_until_stalled(&mut sabm_fut).expect_pending("waiting for UA(0)");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::UnnumberedAcknowledgement,
                Some(DLCI::MUX_CONTROL_DLCI),
            );
            exec.run_until_stalled(&mut sabm_fut).expect_pending("waiting for pending channel PN");
            let pn_frame = exec
                .run_until_stalled(&mut outgoing_frames.next())
                .expect("PN frame ready")
                .expect("PN frame");
            let expected_dlci = server_channel.to_dlci(Role::Initiator).unwrap();
            assert_matches!(
                pn_frame.data,
                FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                    params: MuxCommandParams::ParameterNegotiation(pn),
                    command_response: CommandResponse::Command,
                })) if pn.dlci == expected_dlci
            );
            assert_matches!(
                exec.run_until_stalled(&mut sabm_fut),
                Poll::Ready(Ok(SessionEvent::Continue))
            );
        }
        assert_eq!(session.role(), Role::Responder);
    }

    #[test_case(Frame::make_ua_response; "ua")]
    #[test_case(Frame::make_dm_response; "dm")]
    #[fuchsia::test]
    fn cancelled_outbound_open_sends_disc_on_ua(make_disc_response: fn(Role, DLCI) -> Frame) {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, _channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Initiator).is_ok());

        let server_channel = ServerChannel::try_from(5).unwrap();
        let dlci = server_channel.to_dlci(Role::Responder).unwrap();

        // Pre-negotiate channel parameters so open_remote_channel sends SABM directly.
        let _ = session
            .handle_parameter_negotiation(&ParameterNegotiationParams::default_command(dlci, 100));

        // Simulate a client whose receiver was dropped/cancelled while SABM is in flight.
        {
            let mut open_fut = Box::pin(session.open_remote_channel(
                server_channel,
                Box::new(|_| Err(format_err!("client cancelled"))),
            ));
            exec.run_until_stalled(&mut open_fut).expect_pending("waiting for SABM");
            expect_frame(
                &mut exec,
                &mut outgoing_frames,
                FrameData::SetAsynchronousBalancedMode,
                Some(dlci),
            );
            assert_matches!(exec.run_until_stalled(&mut open_fut), Poll::Ready(Ok(())));
        }

        // Peer responds with UA(dlci). Since delivering the channel to the cancelled client
        // fails, we must send DISC(dlci) so the DLC is not leaked on the peer.
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            Frame::make_ua_response(Role::Responder, dlci),
            FrameData::Disconnect,
        );
        assert!(!session.multiplexer().dlci_established(&dlci));

        // Reopening the same ServerChannel while DISC(dlci) is still outstanding must be rejected
        // immediately without sending PN/SABM or stranding pending_channels (GSM 07.10 5.4.4.1).
        {
            let (result_tx, mut result_rx) = oneshot::channel();
            let mut reopen_fut = Box::pin(session.open_remote_channel(
                server_channel,
                Box::new(move |res| {
                    let _ = result_tx.send(res);
                    Ok(())
                }),
            ));
            assert_matches!(exec.run_until_stalled(&mut reopen_fut), Poll::Ready(Err(_)));
            assert_matches!(
                exec.run_until_stalled(&mut result_rx),
                Poll::Ready(Ok(Err(ErrorCode::Failed)))
            );
        }
        exec.run_until_stalled(&mut outgoing_frames.next())
            .expect_pending("must not send PN/SABM while DISC is outstanding");

        // Once the peer acknowledges DISC(dlci) with UA(dlci) or DM(dlci), reopening the same
        // ServerChannel succeeds and initiates fresh PN negotiation.
        {
            let mut resp_fut =
                Box::pin(session.handle_frame(make_disc_response(Role::Responder, dlci)));
            assert_matches!(
                exec.run_until_stalled(&mut resp_fut),
                Poll::Ready(Ok(SessionEvent::Continue))
            );
        }
        {
            let mut reopen_fut =
                Box::pin(session.open_remote_channel(server_channel, Box::new(|_| Ok(()))));
            exec.run_until_stalled(&mut reopen_fut).expect_pending("waiting for PN");
            expect_mux_command(
                &mut exec,
                &mut outgoing_frames,
                MuxCommandMarker::ParameterNegotiation,
            );
            assert_matches!(exec.run_until_stalled(&mut reopen_fut), Poll::Ready(Ok(())));
        }
    }

    #[fuchsia::test]
    fn mux_control_command_echo() {
        let mut exec = fasync::TestExecutor::new();
        let (mut session, mut outgoing_frames, _channel_receiver) = setup_session();
        assert!(session.multiplexer().start(Role::Responder).is_ok());

        let user_dlci = DLCI::try_from(8).unwrap();

        // Verify that incoming multiplexer control commands are correctly echoed back to the
        // peer as response frames.

        // Remote Port Negotiation (RPN)
        let rpn_params = RemotePortNegotiationParams { dlci: user_dlci, port_values: None };
        let rpn_command = Frame::make_mux_command(
            Role::Initiator,
            MuxCommand {
                params: MuxCommandParams::RemotePortNegotiation(rpn_params.clone()),
                command_response: CommandResponse::Command,
            },
        );
        let expected_rpn_response =
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::RemotePortNegotiation(rpn_params.response()),
                command_response: CommandResponse::Response,
            }));
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            rpn_command,
            expected_rpn_response,
        );

        // Test Command
        let test_params = TestCommandParams { test_pattern: vec![1, 3, 5, 7] };
        let test_command = Frame::make_mux_command(
            Role::Initiator,
            MuxCommand {
                params: MuxCommandParams::Test(test_params.clone()),
                command_response: CommandResponse::Command,
            },
        );
        let expected_test_response =
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::Test(test_params),
                command_response: CommandResponse::Response,
            }));
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            test_command,
            expected_test_response,
        );

        // Flow Control Off (FCOFF)
        let fcoff_command = Frame::make_mux_command(
            Role::Initiator,
            MuxCommand {
                params: MuxCommandParams::FlowControlOff(FlowControlParams {}),
                command_response: CommandResponse::Command,
            },
        );
        let expected_fcoff_response =
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::FlowControlOff(FlowControlParams {}),
                command_response: CommandResponse::Response,
            }));
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            fcoff_command,
            expected_fcoff_response,
        );

        // Flow Control On (FCON)
        let fcon_command = Frame::make_mux_command(
            Role::Initiator,
            MuxCommand {
                params: MuxCommandParams::FlowControlOn(FlowControlParams {}),
                command_response: CommandResponse::Command,
            },
        );
        let expected_fcon_response =
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::FlowControlOn(FlowControlParams {}),
                command_response: CommandResponse::Response,
            }));
        handle_and_expect_frame(
            &mut exec,
            &mut session,
            &mut outgoing_frames,
            fcon_command,
            expected_fcon_response,
        );
    }

    #[track_caller]
    fn send_raw_bytes(exec: &mut fasync::TestExecutor, remote: &mut Channel, bytes: Vec<u8>) {
        let mut write_fut = pin!(remote.send(bytes));
        exec.run_until_stalled(&mut write_fut)
            .expect("write should complete")
            .expect("write should succeed");
    }

    #[track_caller]
    fn expect_peer_frame_with_role(
        exec: &mut fasync::TestExecutor,
        remote: &mut Channel,
        sender_role: Role,
    ) -> Frame {
        let bytes = exec
            .run_until_stalled(&mut remote.next())
            .expect("frame ready")
            .expect("some bytes")
            .expect("ok bytes");
        Frame::parse(sender_role, /* credit_based_flow= */ false, &bytes).expect("valid frame")
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn inbound_malformed_four_byte_uih_frame_does_not_crash_session(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (local, mut remote) = create_test_channels(transport);
        let (channel_open_fn, _inbound_channels) = create_inbound_relay();
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(1), local, channel_open_fn);

        exec.run_until_stalled(&mut session_runner)
            .expect_pending("session should remain active while remote is live");

        // Peer initiates multiplexer startup with raw SABM(0), transitioning Session to
        // Role::Responder where credit_based_flow() defaults to true.
        send_raw_bytes(&mut exec, &mut remote, vec![0x03, 0x3F, 0x01, 0x1C]);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active after SABM");
        let ua = expect_peer_frame_with_role(&mut exec, &mut remote, Role::Responder);
        assert_eq!(ua.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(ua.data, FrameData::UnnumberedAcknowledgement);
        {
            let mut lock_fut = pin!(session.inner.lock());
            let inner = exec.run_until_stalled(&mut lock_fut).expect("session lock ready");
            assert_eq!(inner.role(), Role::Responder);
            assert!(inner.credit_based_flow());
        }

        // Peer sends crafted 4-byte 2-octet-length UIH frames with P/F=1 on user DLCIs.
        // Previously this triggered an OOB panic in Frame::parse when reading the credit octet.
        for malformed in [
            vec![0x08, 0xFF, 0x00, 0x00],
            vec![0x0B, 0xFF, 0x00, 0x00],
            vec![0xF7, 0xFF, 0xFE, 0xFF],
        ] {
            send_raw_bytes(&mut exec, &mut remote, malformed);
            exec.run_until_stalled(&mut session_runner)
                .expect_pending("session must stay alive after malformed 4-byte UIH frame");
            exec.run_until_stalled(&mut remote.next())
                .expect_pending("no response should be sent for BufferTooSmall parse error");
        }

        // Verify the session remains healthy and responsive to subsequent valid frames.
        let test_params = TestCommandParams { test_pattern: vec![0xDE, 0xAD, 0xBE, 0xEF] };
        let test_cmd = Frame::make_mux_command(
            Role::Initiator,
            MuxCommand {
                params: MuxCommandParams::Test(test_params.clone()),
                command_response: CommandResponse::Command,
            },
        );
        send_peer_frame(&mut exec, &mut remote, test_cmd);
        exec.run_until_stalled(&mut session_runner)
            .expect_pending("session should still be active after Test command");
        let response = expect_peer_frame_with_role(&mut exec, &mut remote, Role::Responder);
        assert_eq!(
            response.data,
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::Test(test_params),
                command_response: CommandResponse::Response,
            }))
        );

        // Peer cleanly terminates the session with DISC(0).
        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_disc_command(Role::Initiator, DLCI::MUX_CONTROL_DLCI),
        );
        exec.run_until_stalled(&mut session_runner)
            .expect("session should terminate cleanly after DISC(0)");
        if matches!(transport, Transport::Socket) {
            // `peer_processing_task` uses synchronous `Channel::write` on sockets, whereas
            // `FidlClientConnection::write` flushes asynchronously and may be cancelled when
            // `peer_processing_task` drops `l2cap_channel` upon exiting.
            let disc_ua = expect_peer_frame_with_role(&mut exec, &mut remote, Role::Responder);
            assert_eq!(disc_ua.dlci, DLCI::MUX_CONTROL_DLCI);
            assert_eq!(disc_ua.data, FrameData::UnnumberedAcknowledgement);
        }
        let mut remote_closed_fut = pin!(remote.closed());
        let _ = exec
            .run_until_stalled(&mut remote_closed_fut)
            .expect("L2CAP channel should be closed after DISC(0)");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn outbound_malformed_four_byte_uih_frame_does_not_crash_session(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();

        let (local, mut remote) = create_test_channels(transport);
        let (channel_open_fn, _inbound_channels) = create_inbound_relay();
        let (session, mut session_runner) =
            Session::<Channel, ()>::create(PeerId(2), local, channel_open_fn);

        exec.run_until_stalled(&mut session_runner)
            .expect_pending("session should remain active while remote is live");

        // Local initiates multiplexer startup with SABM(0).
        {
            let mut start_fut = pin!(session.initiate_multiplexer_startup());
            exec.run_until_stalled(&mut start_fut).expect("startup initiation should complete");
        }
        exec.run_until_stalled(&mut session_runner).expect_pending("session active after SABM");
        let sabm = expect_peer_frame_with_role(&mut exec, &mut remote, Role::Unassigned);
        assert_eq!(sabm.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(sabm.data, FrameData::SetAsynchronousBalancedMode);

        // Peer responds with raw UA(0), transitioning Session to Role::Initiator where
        // credit_based_flow() defaults to true.
        send_raw_bytes(&mut exec, &mut remote, vec![0x03, 0x73, 0x01, 0xD7]);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active after UA");
        {
            let mut lock_fut = pin!(session.inner.lock());
            let inner = exec.run_until_stalled(&mut lock_fut).expect("session lock ready");
            assert_eq!(inner.role(), Role::Initiator);
            assert!(inner.credit_based_flow());
        }

        // Peer sends crafted 4-byte 2-octet-length UIH frames with P/F=1 on user DLCIs.
        for malformed in [
            vec![0x08, 0xFF, 0x00, 0x00],
            vec![0x0B, 0xFF, 0x00, 0x00],
            vec![0xF7, 0xFF, 0xFE, 0xFF],
        ] {
            send_raw_bytes(&mut exec, &mut remote, malformed);
            exec.run_until_stalled(&mut session_runner)
                .expect_pending("session must stay alive after malformed 4-byte UIH frame");
            exec.run_until_stalled(&mut remote.next())
                .expect_pending("no response should be sent for BufferTooSmall parse error");
        }

        // Verify the session remains healthy and responsive to subsequent valid frames.
        let test_params = TestCommandParams { test_pattern: vec![0xCA, 0xFE, 0xBA, 0xBE] };
        let test_cmd = Frame::make_mux_command(
            Role::Responder,
            MuxCommand {
                params: MuxCommandParams::Test(test_params.clone()),
                command_response: CommandResponse::Command,
            },
        );
        send_peer_frame(&mut exec, &mut remote, test_cmd);
        exec.run_until_stalled(&mut session_runner)
            .expect_pending("session should still be active after Test command");
        let response = expect_peer_frame_with_role(&mut exec, &mut remote, Role::Initiator);
        assert_eq!(
            response.data,
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::Test(test_params),
                command_response: CommandResponse::Response,
            }))
        );

        // Peer cleanly terminates the session with DISC(0).
        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_disc_command(Role::Responder, DLCI::MUX_CONTROL_DLCI),
        );
        exec.run_until_stalled(&mut session_runner)
            .expect("session should terminate cleanly after DISC(0)");
        if matches!(transport, Transport::Socket) {
            // `peer_processing_task` uses synchronous `Channel::write` on sockets, whereas
            // `FidlClientConnection::write` flushes asynchronously and may be cancelled when
            // `peer_processing_task` drops `l2cap_channel` upon exiting.
            let disc_ua = expect_peer_frame_with_role(&mut exec, &mut remote, Role::Initiator);
            assert_eq!(disc_ua.dlci, DLCI::MUX_CONTROL_DLCI);
            assert_eq!(disc_ua.data, FrameData::UnnumberedAcknowledgement);
        }
        let mut remote_closed_fut = pin!(remote.closed());
        let _ = exec
            .run_until_stalled(&mut remote_closed_fut)
            .expect("L2CAP channel should be closed after DISC(0)");
    }

    /// Creates a `Session` over `transport` and completes peer-initiated multiplexer startup.
    fn setup_started_session(
        exec: &mut fasync::TestExecutor,
        transport: Transport,
    ) -> (Session<Channel, ()>, SessionRunner, Channel, mpsc::Receiver<Result<Channel, ErrorCode>>)
    {
        let (local, mut remote) = create_test_channels(transport);
        let (channel_open_fn, inbound_channels) = create_inbound_relay();
        let (session, mut session_runner) = Session::create(PeerId(1), local, channel_open_fn);

        // Start the multiplexer as Responder.
        send_peer_frame(
            exec,
            &mut remote,
            Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI),
        );
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");
        let ua = expect_peer_frame(exec, &mut remote);
        assert_eq!(ua.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(ua.data, FrameData::UnnumberedAcknowledgement);

        (session, session_runner, remote, inbound_channels)
    }

    fn encode_mux_test_command(test_pattern: Vec<u8>) -> Vec<u8> {
        let frame = Frame::make_mux_command(
            Role::Initiator,
            MuxCommand {
                params: MuxCommandParams::Test(TestCommandParams { test_pattern }),
                command_response: CommandResponse::Command,
            },
        );
        let mut bytes = vec![0; frame.encoded_len()];
        frame.encode(&mut bytes[..]).expect("frame should encode");
        bytes
    }

    /// Verifies that the session remains responsive and terminates cleanly after a burst of peer
    /// frames that each require a response.
    #[fuchsia::test]
    fn session_handles_peer_frame_burst() {
        const BURSTS: usize = 20;
        const FRAMES_PER_BURST: usize = 5000;

        let mut exec = fasync::TestExecutor::new();
        let (session, mut session_runner, mut remote, _inbound_channels) =
            setup_started_session(&mut exec, Transport::Socket);
        let test_command_bytes = encode_mux_test_command(vec![0x00]);

        for burst in 0..BURSTS {
            for _ in 0..FRAMES_PER_BURST {
                let _ = remote.write(&test_command_bytes).expect("burst should fit in socket");
            }
            exec.run_until_stalled(&mut session_runner)
                .expect_pending("session should remain active while remote is live");

            while exec.run_until_stalled(&mut remote.next()).is_ready() {}

            let _ = remote.write(&test_command_bytes).expect("probe frame should fit in socket");
            exec.run_until_stalled(&mut session_runner)
                .expect_pending("session should remain active while remote is live");
            assert!(
                exec.run_until_stalled(&mut remote.next()).is_ready(),
                "session failed to respond to probe frame at burst {burst}"
            );
        }

        let mut open_fut = pin!(session.open_rfcomm_channel(
            ServerChannel::try_from(1).expect("valid server channel"),
            Box::new(|_| Ok(())),
        ));
        exec.run_until_stalled(&mut open_fut).expect("open_rfcomm_channel should complete");

        drop(remote);
        exec.run_until_stalled(&mut session_runner)
            .expect("session should terminate after peer drop");
    }

    /// Verifies that a burst exceeding `MAX_CONCURRENT_FRAMES` preserves FIFO ordering with no
    /// dropped or duplicated responses.
    #[fuchsia::test]
    fn session_preserves_frame_order_under_burst() {
        const FRAME_COUNT: usize = MAX_CONCURRENT_FRAMES * 2;

        let mut exec = fasync::TestExecutor::new();
        let (_session, mut session_runner, mut remote, _inbound_channels) =
            setup_started_session(&mut exec, Transport::Socket);

        for i in 0..FRAME_COUNT {
            let bytes = encode_mux_test_command(vec![i as u8]);
            let _ = remote.write(&bytes).expect("frame should fit in socket");
        }
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        for i in 0..FRAME_COUNT {
            let response = expect_peer_frame(&mut exec, &mut remote);
            assert_eq!(
                response.data,
                FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                    params: MuxCommandParams::Test(TestCommandParams {
                        test_pattern: vec![i as u8]
                    }),
                    command_response: CommandResponse::Response,
                }))
            );
        }
        exec.run_until_stalled(&mut remote.next()).expect_pending("no extra responses expected");
    }

    /// Verifies that receiving `DISC(0)` during a peer frame burst still terminates the session
    /// cleanly even if additional frames are queued behind it.
    #[fuchsia::test]
    fn session_closes_cleanly_on_disc_during_burst() {
        let mut exec = fasync::TestExecutor::new();
        let (_session, mut session_runner, mut remote, _inbound_channels) =
            setup_started_session(&mut exec, Transport::Socket);
        let test_command_bytes = encode_mux_test_command(vec![0x00]);

        for _ in 0..(MAX_CONCURRENT_FRAMES * 2) {
            let _ = remote.write(&test_command_bytes).expect("frame should fit in socket");
        }
        let disc = Frame::make_disc_command(Role::Initiator, DLCI::MUX_CONTROL_DLCI);
        let mut disc_bytes = vec![0; disc.encoded_len()];
        disc.encode(&mut disc_bytes[..]).expect("DISC should encode");
        let _ = remote.write(&disc_bytes).expect("DISC should fit in socket");
        for _ in 0..MAX_CONCURRENT_FRAMES {
            let _ = remote.write(&test_command_bytes).expect("trailing frame should fit in socket");
        }

        exec.run_until_stalled(&mut session_runner)
            .expect("session should terminate cleanly on DISC(0)");

        let mut last_frame = None;
        while let Poll::Ready(Some(Ok(bytes))) = exec.run_until_stalled(&mut remote.next()) {
            last_frame = Some(Frame::parse(Role::Responder, false, &bytes).expect("valid frame"));
        }
        let disc_ua = last_frame.expect("peer should receive UA(0)");
        assert_eq!(disc_ua.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(disc_ua.data, FrameData::UnnumberedAcknowledgement);

        let mut remote_closed_fut = pin!(remote.closed());
        let _ = exec
            .run_until_stalled(&mut remote_closed_fut)
            .expect("L2CAP channel should be closed after DISC(0)");
    }

    /// Negotiates parameters and establishes an inbound user DLC on `user_dlci` for an already
    /// started session.
    fn establish_inbound_dlc(
        exec: &mut fasync::TestExecutor,
        session_runner: &mut SessionRunner,
        remote: &mut Channel,
        inbound_channels: &mut mpsc::Receiver<Result<Channel, ErrorCode>>,
        user_dlci: DLCI,
    ) -> Channel {
        send_peer_frame(
            exec,
            remote,
            make_dlc_pn_frame(CommandResponse::Command, user_dlci, true, 100),
        );
        exec.run_until_stalled(session_runner).expect_pending("session active");
        let _pn_resp = expect_peer_frame(exec, remote);

        send_peer_frame(exec, remote, Frame::make_sabm_command(Role::Initiator, user_dlci));
        exec.run_until_stalled(session_runner).expect_pending("session waiting on relay");
        let client_channel = expect_channel(exec, inbound_channels);
        exec.run_until_stalled(session_runner).expect_pending("session active");
        let dlc_ua = expect_peer_frame(exec, remote);
        assert_eq!(dlc_ua.dlci, user_dlci);
        assert_eq!(dlc_ua.data, FrameData::UnnumberedAcknowledgement);
        let _msc = expect_peer_frame(exec, remote);

        client_channel
    }

    /// Creates a `Session` over `transport`, completes peer-initiated multiplexer startup, and
    /// establishes an inbound user DLC on `user_dlci`.
    fn setup_session_with_inbound_dlc(
        exec: &mut fasync::TestExecutor,
        transport: Transport,
        user_dlci: DLCI,
    ) -> (Session<Channel, ()>, SessionRunner, Channel, Channel) {
        let (session, mut session_runner, mut remote, mut inbound_channels) =
            setup_started_session(exec, transport);
        let client_channel = establish_inbound_dlc(
            exec,
            &mut session_runner,
            &mut remote,
            &mut inbound_channels,
            user_dlci,
        );
        (session, session_runner, remote, client_channel)
    }

    /// Verifies that `SessionRunner` drives established DLC [`ChannelRunner`]s concurrently for
    /// bidirectional user data and tears them down cleanly when the session ends via `DISC(0)`.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn session_drives_dlc_data_and_closes_dlcs_on_session_disc(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let user_dlci = DLCI::try_from(8).unwrap();
        let (_session, mut session_runner, mut remote, mut client_channel) =
            setup_session_with_inbound_dlc(&mut exec, transport, user_dlci);

        // Peer -> client user data is driven by `SessionRunner`.
        let rx_payload = vec![0x01, 0x02, 0x03];
        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_user_data_frame(
                Role::Initiator,
                user_dlci,
                UserData { information: rx_payload.clone() },
                Some(2),
            ),
        );
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");
        let received = exec
            .run_until_stalled(&mut client_channel.next())
            .expect("client data ready")
            .expect("some bytes")
            .expect("ok bytes");
        assert_eq!(received, rx_payload);

        // Client -> peer user data is driven by `SessionRunner`.
        let tx_payload = vec![0x09, 0x08, 0x07, 0x06];
        let mut send_fut = pin!(client_channel.send(tx_payload.clone()));
        exec.run_until_stalled(&mut send_fut).expect("client send ready").expect("client send ok");
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");
        let outgoing_bytes = exec
            .run_until_stalled(&mut remote.next())
            .expect("peer frame ready")
            .expect("some bytes")
            .expect("ok bytes");
        let outgoing_frame =
            Frame::parse(Role::Responder, /* credit_based_flow= */ true, &outgoing_bytes)
                .expect("valid user data frame");
        assert_eq!(outgoing_frame.dlci, user_dlci);
        assert_user_data_frame(&outgoing_frame, UserData { information: tx_payload }, None);

        // Peer sends DISC(0) while the DLC is still open. `SessionRunner` must terminate cleanly,
        // flush UA(0), close L2CAP, and drop the DLC runner so the local client channel closes.
        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_disc_command(Role::Initiator, DLCI::MUX_CONTROL_DLCI),
        );
        exec.run_until_stalled(&mut session_runner)
            .expect("session should terminate on DISC(0) with open DLC");
        if matches!(transport, Transport::Socket) {
            let disc_ua = expect_peer_frame(&mut exec, &mut remote);
            assert_eq!(disc_ua.dlci, DLCI::MUX_CONTROL_DLCI);
            assert_eq!(disc_ua.data, FrameData::UnnumberedAcknowledgement);
        }
        let mut remote_closed_fut = pin!(remote.closed());
        let _ = exec.run_until_stalled(&mut remote_closed_fut).expect("L2CAP channel closed");
        let mut client_closed_fut = pin!(client_channel.closed());
        let _ = exec.run_until_stalled(&mut client_closed_fut).expect("DLC client channel closed");
    }

    /// Verifies that peer `DISC` on a user DLCI aborts only that DLC's runner, closes its local
    /// client channel without emitting a spurious `DISC`, and keeps the session alive.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn session_closes_single_dlc_on_peer_disc_without_closing_session(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let user_dlci = DLCI::try_from(8).unwrap();
        let (_session, mut session_runner, mut remote, client_channel) =
            setup_session_with_inbound_dlc(&mut exec, transport, user_dlci);

        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_disc_command(Role::Initiator, user_dlci),
        );
        exec.run_until_stalled(&mut session_runner).expect_pending("session stays active");

        let ua = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(ua.dlci, user_dlci);
        assert_eq!(ua.data, FrameData::UnnumberedAcknowledgement);
        // Aborting the DLC runner must not emit a spurious DISC frame back to the peer.
        exec.run_until_stalled(&mut remote.next()).expect_pending("no spurious DISC");

        let mut client_closed = pin!(client_channel.closed());
        let _ = exec.run_until_stalled(&mut client_closed).expect("DLC client channel closed");

        // The session remains responsive to subsequent control frames.
        let test_params = TestCommandParams { test_pattern: vec![0xAA, 0xBB] };
        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_mux_command(
                Role::Initiator,
                MuxCommand {
                    params: MuxCommandParams::Test(test_params.clone()),
                    command_response: CommandResponse::Command,
                },
            ),
        );
        exec.run_until_stalled(&mut session_runner).expect_pending("session stays active");
        let resp = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(
            resp.data,
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::Test(test_params),
                command_response: CommandResponse::Response,
            }))
        );
    }

    /// Verifies that dropping the local client channel emits `DISC` over L2CAP while keeping the
    /// session active.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn session_sends_disc_when_local_dlc_closes_without_closing_session(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let user_dlci = DLCI::try_from(8).unwrap();
        let (session, mut session_runner, mut remote, client_channel) =
            setup_session_with_inbound_dlc(&mut exec, transport, user_dlci);

        drop(client_channel);
        exec.run_until_stalled(&mut session_runner).expect_pending("session stays active");

        let disc = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(disc.dlci, user_dlci);
        assert_eq!(disc.data, FrameData::Disconnect);

        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_ua_response(Role::Initiator, user_dlci),
        );
        exec.run_until_stalled(&mut session_runner).expect_pending("session stays active");

        let mut lock_fut = pin!(session.inner.lock());
        let mut inner = exec.run_until_stalled(&mut lock_fut).expect("session lock ready");
        assert!(!inner.multiplexer().dlci_established(&user_dlci));
    }

    /// Verifies that dropping `Session` aborts `SessionRunner` and closes both L2CAP and open DLC
    /// client channels, and dropping `SessionRunner` directly closes both immediately.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn dropping_session_or_runner_closes_open_dlc_channels(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let user_dlci = DLCI::try_from(8).unwrap();

        // Case 1: Dropping `Session` aborts `SessionRunner` and closes open DLC channels on poll.
        let (session, mut session_runner, remote, client_channel) =
            setup_session_with_inbound_dlc(&mut exec, transport, user_dlci);
        drop(session);
        exec.run_until_stalled(&mut session_runner).expect("session runner aborted");
        let mut remote_closed = pin!(remote.closed());
        let _ = exec.run_until_stalled(&mut remote_closed).expect("L2CAP closed on session drop");
        let mut client_closed = pin!(client_channel.closed());
        let _ = exec.run_until_stalled(&mut client_closed).expect("DLC closed on session drop");

        // Case 2: Dropping `SessionRunner` closes L2CAP and open DLC channels immediately.
        let (_session, session_runner, remote, client_channel) =
            setup_session_with_inbound_dlc(&mut exec, transport, user_dlci);
        drop(session_runner);
        let mut remote_closed = pin!(remote.closed());
        let _ = exec.run_until_stalled(&mut remote_closed).expect("L2CAP closed on runner drop");
        let mut client_closed = pin!(client_channel.closed());
        let _ = exec.run_until_stalled(&mut client_closed).expect("DLC closed on runner drop");
    }

    /// Verifies that `SessionRunner` drives multiple concurrent DLCs independently: data flows on
    /// both DLCs, and closing one DLC does not disrupt the other.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn session_drives_multiple_concurrent_dlcs(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (dlci1, dlci2) = (DLCI::try_from(8).unwrap(), DLCI::try_from(10).unwrap());
        let (_session, mut session_runner, mut remote, mut inbound_channels) =
            setup_started_session(&mut exec, transport);
        let mut dlc1 = establish_inbound_dlc(
            &mut exec,
            &mut session_runner,
            &mut remote,
            &mut inbound_channels,
            dlci1,
        );
        let mut dlc2 = establish_inbound_dlc(
            &mut exec,
            &mut session_runner,
            &mut remote,
            &mut inbound_channels,
            dlci2,
        );

        // Relay data on both DLCs concurrently (RX on DLC 1, TX on DLC 2).
        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_user_data_frame(
                Role::Initiator,
                dlci1,
                UserData { information: vec![0x11, 0x22] },
                Some(2),
            ),
        );
        let mut send_dlc2 = pin!(dlc2.send(vec![0x33, 0x44]));
        exec.run_until_stalled(&mut send_dlc2).expect("dlc2 send ready").expect("dlc2 send ok");
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        let rx1 = exec
            .run_until_stalled(&mut dlc1.next())
            .expect("dlc1 rx ready")
            .expect("some")
            .expect("ok");
        assert_eq!(rx1, vec![0x11, 0x22]);
        let tx2_bytes = exec
            .run_until_stalled(&mut remote.next())
            .expect("dlc2 tx ready")
            .expect("some")
            .expect("ok");
        let tx2 = Frame::parse(Role::Responder, true, &tx2_bytes).expect("valid UIH frame");
        assert_eq!(tx2.dlci, dlci2);
        assert_user_data_frame(&tx2, UserData { information: vec![0x33, 0x44] }, None);

        // Close DLC 2 locally; peer receives DISC(dlci2) and DLC 1 keeps relaying in both
        // directions.
        drop(dlc2);
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");
        let disc2 = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(disc2.dlci, dlci2);
        assert_eq!(disc2.data, FrameData::Disconnect);

        send_peer_frame(
            &mut exec,
            &mut remote,
            Frame::make_user_data_frame(
                Role::Initiator,
                dlci1,
                UserData { information: vec![0x55] },
                None,
            ),
        );
        let mut send_dlc1 = pin!(dlc1.send(vec![0x66]));
        exec.run_until_stalled(&mut send_dlc1).expect("dlc1 send ready").expect("dlc1 send ok");
        exec.run_until_stalled(&mut session_runner).expect_pending("session active");

        let rx1_after = exec
            .run_until_stalled(&mut dlc1.next())
            .expect("dlc1 rx ready")
            .expect("some")
            .expect("ok");
        assert_eq!(rx1_after, vec![0x55]);
        let tx1_bytes = exec
            .run_until_stalled(&mut remote.next())
            .expect("dlc1 tx ready")
            .expect("some")
            .expect("ok");
        let tx1 = Frame::parse(Role::Responder, true, &tx1_bytes).expect("valid UIH frame");
        assert_eq!(tx1.dlci, dlci1);
        assert_user_data_frame(&tx1, UserData { information: vec![0x66] }, None);
    }

    /// Minimal in-memory `BrEdrChannel` implementation used to verify that `Session` is
    /// independent of `fuchsia_bluetooth::types::Channel`.
    struct TestChannel {
        tx: mpsc::UnboundedSender<Vec<u8>>,
        rx: mpsc::UnboundedReceiver<Vec<u8>>,
        max_tx: usize,
    }

    impl futures::Stream for TestChannel {
        type Item = Result<Vec<u8>, mpsc::TrySendError<Vec<u8>>>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.rx).poll_next(cx).map(|opt| opt.map(Ok))
        }
    }

    impl futures::Sink<Vec<u8>> for TestChannel {
        type Error = mpsc::TrySendError<Vec<u8>>;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
            self.tx.unbounded_send(item)
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.tx.close_channel();
            Poll::Ready(Ok(()))
        }
    }

    impl BrEdrChannel for TestChannel {
        type ChannelError = mpsc::TrySendError<Vec<u8>>;
        type Config = ();

        fn max_tx_packet_size(&self) -> usize {
            self.max_tx
        }

        fn write(&mut self, bytes: &[u8]) -> Result<(), Self::ChannelError> {
            self.tx.unbounded_send(bytes.to_vec())
        }

        fn config(&self) -> Self::Config {}

        fn create_pair(_config: &Self::Config, max_tx_size: u16) -> (Self, Self) {
            let (tx1, rx1) = mpsc::unbounded();
            let (tx2, rx2) = mpsc::unbounded();
            let max_tx = usize::from(max_tx_size);
            (Self { tx: tx1, rx: rx2, max_tx }, Self { tx: tx2, rx: rx1, max_tx })
        }
    }

    #[fuchsia::test]
    fn session_works_with_custom_bredr_channel() {
        let mut exec = fasync::TestExecutor::new();
        let (local, mut remote) = TestChannel::create_pair(&(), MAX_PACKET_SIZE_FOR_TEST);
        let channel_opened_fn: ChannelOpenedFn<TestChannel> =
            Box::new(|_sc, _ch| async { Ok(()) }.boxed());
        let (_session, mut runner) =
            Session::<TestChannel, ()>::create(PeerId(1), local, channel_opened_fn);
        exec.run_until_stalled(&mut runner).expect_pending("session active");

        // Send SABM(0) on the custom channel and expect UA(0) back.
        let sabm = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        let mut buf = vec![0; sabm.encoded_len()];
        sabm.encode(&mut buf[..]).expect("SABM encodes");
        remote.write(&buf).expect("write succeeds");
        exec.run_until_stalled(&mut runner).expect_pending("session active");

        let resp_bytes = exec
            .run_until_stalled(&mut remote.next())
            .expect("response ready")
            .expect("some")
            .expect("ok");
        let resp = Frame::parse(Role::Responder, false, &resp_bytes).expect("valid frame");
        assert_eq!(resp.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(resp.data, FrameData::UnnumberedAcknowledgement);
    }
}
