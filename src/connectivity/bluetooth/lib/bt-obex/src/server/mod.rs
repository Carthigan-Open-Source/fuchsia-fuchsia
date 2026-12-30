// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_trait::async_trait;
use bt_channel::Channel;
use futures::future::Future;
use futures::{FutureExt, select_biased};
use log::{info, trace, warn};
use packet_encoding::{Decodable, Encodable};

use crate::error::Error;
use crate::header::{
    ConnectionIdentifier, Header, HeaderIdentifier, HeaderSet, SingleResponseMode,
};
use crate::operation::{
    MIN_MAX_PACKET_SIZE, OpCode, RequestPacket, ResponseCode, ResponsePacket, SetPathFlags,
};
use crate::transport::{ObexTransport, TransportType};

/// Defines an interface for handling OBEX requests. All profiles & services should implement this
/// interface.
mod handler;
pub use handler::{
    GetResponse, ObexOperationError, ObexResult, ObexServerHandler, new_operation_error,
};

/// Implements the OBEX GET operation.
mod get;
use get::GetOperation;

/// Implements the OBEX PUT operation.
mod put;
use put::PutOperation;

/// Represents a request to be handled by the OBEX Server during a multi-step operation.
#[derive(Debug)]
pub enum OperationRequest {
    /// Send a response packet to the remote peer.
    SendPacket(ResponsePacket),
    /// Reject the request with a library-generated reason that can be sent to the peer.
    Reject { code: ResponseCode, description: &'static str },
    /// Request to get informational headers describing a payload from the upper layer application
    /// -- occurs in a GET operation.
    GetApplicationInfo(HeaderSet),
    /// Request to get the payload from the upper layer application -- occurs in a GET operation.
    GetApplicationData(HeaderSet),
    /// Request to give the payload to the upper layer application -- occurs in a PUT operation.
    PutApplicationData(Vec<u8>, HeaderSet),
    /// Request to delete the payload in the upper layer application -- occurs in a PUT operation.
    DeleteApplicationData(HeaderSet),
    /// No action needed.
    None,
}

/// Represents a response from the upper layer application during a multi-step operation.
#[derive(Debug)]
pub enum ApplicationResponse {
    /// The application responded successfully to get GET information request by providing
    /// informational headers.
    GetInfo(HeaderSet),
    /// The application responded successfully to the GET request by providing a [`GetResponse`].
    GetData(GetResponse),
    /// The application responded successfully to the PUT request with optional response headers.
    Put(HeaderSet),
}

impl ApplicationResponse {
    #[cfg(test)]
    fn accept_get(data: Vec<u8>, headers: HeaderSet) -> Result<Self, ObexOperationError> {
        Ok(ApplicationResponse::GetData(GetResponse::data(headers, data)))
    }

    #[cfg(test)]
    fn accept_get_info(headers: HeaderSet) -> Result<Self, ObexOperationError> {
        Ok(ApplicationResponse::GetInfo(headers))
    }

    #[cfg(test)]
    fn accept_put(headers: HeaderSet) -> Result<Self, ObexOperationError> {
        Ok(ApplicationResponse::Put(headers))
    }
}

/// A multi-step OBEX operation (PUT or GET). See OBEX 1.5 Sections 3.4.3 and 3.4.4.
///
/// The server passes each incoming packet to [`Self::handle_peer_request`]. If the operation
/// needs the profile to act, the server calls the profile and passes its result to
/// [`Self::handle_application_result`]. A single profile result can produce several OBEX packets.
#[async_trait]
pub trait ServerOperation: Send {
    /// Returns the current SRM mode of the operation.
    fn srm_status(&self) -> SingleResponseMode;

    /// Checks the provided `headers` for the SRM flag and returns the negotiated SRM mode if
    /// present, None otherwise.
    fn check_headers_for_srm(
        srm_supported_locally: bool,
        headers: &HeaderSet,
    ) -> Option<SingleResponseMode>
    where
        Self: Sized,
    {
        let Some(Header::SingleResponseMode(srm)) =
            headers.get(&HeaderIdentifier::SingleResponseMode)
        else {
            trace!("No SRM header in request");
            return None;
        };

        match *srm {
            SingleResponseMode::Unsupported(raw) => {
                warn!(srm = raw; "Ignoring unsupported SingleResponseMode header value");
                None
            }
            SingleResponseMode::Enable if srm_supported_locally => Some(SingleResponseMode::Enable),
            SingleResponseMode::Enable | SingleResponseMode::Disable => {
                // Either we don't support it locally, or the peer requested to disable it.
                Some(SingleResponseMode::Disable)
            }
        }
    }

    /// Returns true if the operation is complete (e.g. all response packets have been sent).
    fn is_complete(&self) -> bool;

    /// Processes a peer request and returns an `OperationRequest` which is handled by the local
    /// OBEX Server.
    fn handle_peer_request(&mut self, request: RequestPacket) -> Result<OperationRequest, Error>;

    /// Applies the profile's decision to accept or reject the request.
    /// Returns `Ok(Some(packet))` if there is an immediate response packet to send.
    /// Returns `Ok(None)` if response packets will be asynchronously pulled from
    /// [`Self::next_response`] instead.
    /// Returns `Err` if there was an internal operation error.
    fn handle_application_result(
        &mut self,
        result: Result<ApplicationResponse, ObexOperationError>,
    ) -> Result<Option<ResponsePacket>, Error>;

    /// Waits for and builds the next response packet that can be sent without another peer request.
    /// Returns `Ok(Some(packet))` when a packet is ready to send.
    /// Returns `Ok(None)` if the operation is complete or the peer must request the next packet
    /// (e.g., a GET_FINAL when SRM is disabled).
    /// Returns `Err` if there was an internal operation error.
    ///
    /// Dropping the pending future must not lose headers or payload bytes.
    async fn next_response(&mut self) -> Result<Option<ResponsePacket>, Error> {
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum ConnectionStatus {
    /// The transport is created but the CONNECT operation has not been completed.
    #[default]
    Initialized,
    /// The transport is connected and the CONNECT operation has been completed.
    /// `id` contains the optional identifier for this connection. It is typically set when the
    /// OBEX client requests a directed OBEX connection to a specific Service by including the
    /// `Target` header in the CONNECT request.
    Connected { id: Option<ConnectionIdentifier> },
    /// The transport is connected but a DISCONNECT request has been received. The `ObexServer`
    /// will no longer process requests from the remote peer.
    DisconnectReceived,
}

impl ConnectionStatus {
    #[cfg(test)]
    fn connected_no_id() -> Self {
        Self::Connected { id: None }
    }
}

/// Implements the Server role for the OBEX protocol.
/// Provides an interface for receiving and responding to OBEX requests made by a remote OBEX client
/// service. Supports the operations defined in OBEX 1.5.
pub struct ObexServer<C> {
    /// The current connection status of the server.
    connected: ConnectionStatus,
    /// The active OBEX operation. The only two supported multi-step operations are GET and PUT.
    /// This is Some<T> when an operation is in progress, and None otherwise. There can only be one
    /// active multi-step operation. An operation is considered complete when
    /// `ServerOperation::is_complete` returns true.
    /// The active operation is cleaned up lazily when a request to start a new operation is
    /// received, or eagerly when an ABORT request is received.
    active_operation: Option<Box<dyn ServerOperation>>,
    /// The underlying RFCOMM or L2CAP transport for this OBEX session.
    transport: ObexTransport<C>,
    /// The handler provided by the application profile. This handler should implement the
    /// operations defined in OBEX 1.5 and will be used to provide a response to an incoming
    /// request made by the remote OBEX client.
    handler: Box<dyn ObexServerHandler>,
}

impl<C: Channel> ObexServer<C> {
    /// The default Connection Identifier used for directed OBEX connections.
    /// Because a single `ObexServer` services a single transport (L2CAP or RFCOMM), this
    /// identifier does not multiplex anything and is only sent in the CONNECT response.
    /// This value is arbitrarily chosen and will be included in all subsequent requests made by
    /// the remote OBEX Client.
    const DIRECTED_CONNECTION_ID: ConnectionIdentifier = ConnectionIdentifier(1);

    pub fn new(channel: C, type_: TransportType, handler: Box<dyn ObexServerHandler>) -> Self {
        let transport = ObexTransport::new(channel, type_);
        Self { connected: ConnectionStatus::default(), active_operation: None, transport, handler }
    }

    /// Returns `true` if the OBEX connection is currently active (e.g. CONNECT operation done).
    fn is_connected(&self) -> bool {
        matches!(self.connected, ConnectionStatus::Connected { .. })
    }

    fn set_connection_status(&mut self, status: ConnectionStatus) {
        self.connected = status;
    }

    /// Includes a description only if it fits in both the OBEX session and transport limits.
    fn error_response(
        &self,
        code: ResponseCode,
        description: &str,
        is_connect: bool,
    ) -> ResponsePacket {
        let (code, headers) = new_operation_error(code, description);
        let new_response = |headers| {
            if is_connect {
                ResponsePacket::new_connect(code, self.transport.max_rx_packet_size(), headers)
            } else {
                ResponsePacket::new_no_data(code, headers)
            }
        };
        let max_size = usize::from(self.transport.max_tx_packet_size());
        let response = new_response(headers);
        if response.encoded_len() <= max_size {
            return response;
        }
        if is_connect {
            let response = new_response(HeaderSet::new());
            if response.encoded_len() <= max_size {
                return response;
            }
        }
        // Preserve the bare rejection if even the fixed CONNECT fields do not fit.
        ResponsePacket::new_empty(code)
    }

    async fn connect_request(&mut self, request: RequestPacket) -> Result<ResponsePacket, Error> {
        // Parse the additional data first - the data length is already validated during decoding.
        let data = request.data();
        let version = data[0];
        let flags = data[1];
        let peer_max_packet_size = u16::from_be_bytes(data[2..4].try_into().unwrap());
        trace!(version, flags, peer_max_packet_size; "Additional data in CONNECT request");
        if usize::from(peer_max_packet_size) < MIN_MAX_PACKET_SIZE {
            warn!(peer_max_packet_size; "Peer CONNECT max packet size below minimum");
            return Ok(self.error_response(
                ResponseCode::BadRequest,
                "CONNECT max packet size below 255-byte minimum",
                /*is_connect=*/ true,
            ));
        }

        let headers = HeaderSet::from(request);

        // The connection can optionally be considered "directed" if the Client provides a Target
        // UUID identifying the service.
        let id = if headers.contains_header(&HeaderIdentifier::Target) {
            Some(Self::DIRECTED_CONNECTION_ID)
        } else {
            None
        };
        let (code, response_headers) = match self.handler.connect(headers).await {
            Ok(mut headers) => {
                trace!("Application accepted CONNECT request");
                let _ = headers.try_add_connection_id(&id);
                self.transport.cap_max_tx_packet_size(peer_max_packet_size);
                self.set_connection_status(ConnectionStatus::Connected { id });
                (ResponseCode::Ok, headers)
            }
            Err(reject_parameters) => {
                trace!("Application rejected CONNECT request");
                reject_parameters
            }
        };
        let response_packet = ResponsePacket::new_connect(
            code,
            self.transport.max_rx_packet_size(),
            response_headers,
        );
        Ok(response_packet)
    }

    /// Handles a Disconnect request made by the remote OBEX client.
    /// Returns a response packet to be sent to the peer.
    async fn disconnect_request(&mut self, request: RequestPacket) -> ResponsePacket {
        debug_assert!(self.is_connected());
        let headers = HeaderSet::from(request);
        // Release the producer before the profile starts tearing down its resources.
        self.active_operation = None;
        let response_headers = self.handler.disconnect(headers).await;
        let response_packet = ResponsePacket::new_disconnect(response_headers);
        self.set_connection_status(ConnectionStatus::DisconnectReceived);
        response_packet
    }

    /// Handles a SetPath request made by the remote OBEX client.
    /// Returns a response packet to be sent to the peer.
    async fn setpath_request(&mut self, request: RequestPacket) -> ResponsePacket {
        debug_assert!(self.is_connected());
        // Parse the additional data first - the data length is already validated during decoding.
        // Only the `flags` field is used in OBEX 1.5. `constants` is RFA.
        let data = request.data();
        let flags = SetPathFlags::from_bits_truncate(data[0]);
        let backup = flags.contains(SetPathFlags::BACKUP);
        let create = !flags.contains(SetPathFlags::DONT_CREATE);

        let headers = HeaderSet::from(request);
        let (code, response_headers) = match self.handler.set_path(headers, backup, create).await {
            Ok(headers) => {
                trace!("Application accepted SETPATH request");
                (ResponseCode::Ok, headers)
            }
            Err(reject_parameters) => {
                trace!("Application rejected SETPATH request");
                reject_parameters
            }
        };
        ResponsePacket::new_setpath(code, response_headers)
    }

    /// Handles an Abort request made by the remote OBEX client.
    /// Drops any active multi-step operation and replies with `ResponseCode::Ok`.
    /// See OBEX 1.5 Section 3.4.5.
    fn abort_request(&mut self) -> ResponsePacket {
        debug_assert!(self.is_connected());
        if self.active_operation.take().is_some_and(|op| !op.is_complete()) {
            trace!("Aborted active OBEX operation");
        }
        ResponsePacket::new_empty(ResponseCode::Ok)
    }

    /// Potentially initializes a new multi-step operation.
    fn maybe_start_new_operation(&mut self, code: &OpCode) -> Result<(), Error> {
        if self.active_operation.as_ref().is_some_and(|o| !o.is_complete()) {
            return Ok(());
        }

        let op: Box<dyn ServerOperation> = match code {
            OpCode::Get | OpCode::GetFinal => Box::new(GetOperation::new(
                self.transport.max_tx_packet_size(),
                self.transport.srm_supported(),
            )?),
            OpCode::Put | OpCode::PutFinal => {
                Box::new(PutOperation::new(self.transport.srm_supported()))
            }
            _ => unreachable!("only called from `Self::multistep_request`"),
        };
        trace!("Started new operation ({code:?})");
        self.active_operation = Some(op);
        Ok(())
    }

    /// Handles a request made by the remote OBEX client for a potentially multi-step
    /// operation (PUT or GET).
    /// Returns an optional response packet to be sent to the peer on success, Error if the request
    /// can't be handled or is invalid.
    async fn multistep_request(
        &mut self,
        request: RequestPacket,
    ) -> Result<Option<ResponsePacket>, Error> {
        debug_assert!(self.is_connected());
        self.maybe_start_new_operation(request.code())?;
        let operation = self.active_operation.as_mut().expect("just initialized");

        let application_result = match operation.handle_peer_request(request) {
            Ok(OperationRequest::SendPacket(packet)) => return Ok(Some(packet)),
            Ok(OperationRequest::Reject { code, description }) => {
                return Ok(Some(self.error_response(
                    code,
                    description,
                    /*is_connect=*/ false,
                )));
            }
            Ok(OperationRequest::GetApplicationInfo(info_headers)) => {
                self.handler.get_info(info_headers).await.map(|x| ApplicationResponse::GetInfo(x))
            }
            Ok(OperationRequest::GetApplicationData(request_headers)) => {
                self.handler.get_data(request_headers).await.map(ApplicationResponse::GetData)
            }
            Ok(OperationRequest::PutApplicationData(data, request_headers)) => {
                self.handler.put(data, request_headers).await.map(ApplicationResponse::Put)
            }
            Ok(OperationRequest::DeleteApplicationData(request_headers)) => {
                self.handler.delete(request_headers).await.map(ApplicationResponse::Put)
            }
            Ok(OperationRequest::None) => return Ok(None),
            Err(e) => {
                warn!("Internal error in operation: {e:?}");
                return Ok(Some(self.error_response(
                    ResponseCode::InternalServerError,
                    e.description(),
                    /*is_connect=*/ false,
                )));
            }
        };

        operation.handle_application_result(application_result)
    }

    /// Processes a raw data `packet` received from the remote peer acting as an OBEX client.
    /// Returns an optional `ResponsePacket` to be sent to the peer on success, Error if the request
    /// was invalid or couldn't be handled.
    async fn receive_packet(&mut self, packet: Vec<u8>) -> Result<Option<ResponsePacket>, Error> {
        let max_packet_size = self.transport.max_rx_packet_size();
        if packet.len() > usize::from(max_packet_size) {
            warn!(
                "Received packet size ({}) exceeds max_rx_packet_size ({max_packet_size})",
                packet.len()
            );
            let description = format!("Request packet exceeds the {max_packet_size}-byte limit");
            // Read only the opcode to select the response framing, not the oversized payload.
            let is_connect = matches!(RequestPacket::peek_opcode(&packet), Ok(OpCode::Connect));
            return Ok(Some(self.error_response(
                ResponseCode::BadRequest,
                &description,
                is_connect,
            )));
        }

        let decoded = RequestPacket::decode(&packet[..])?;
        trace!(packet:? = decoded; "Received request from OBEX client");
        let code = *decoded.code();
        // Enforce OBEX session establishment before allocating operations or invoking profile
        // handler callbacks for any non-CONNECT request.
        if code != OpCode::Connect && !self.is_connected() {
            warn!(code:?; "Received OBEX request before CONNECT completed");
            return Err(Error::operation(code, "CONNECT not completed"));
        }
        let response = match code {
            OpCode::Connect => self.connect_request(decoded).await?,
            OpCode::Disconnect => self.disconnect_request(decoded).await,
            OpCode::SetPath => self.setpath_request(decoded).await,
            OpCode::Put | OpCode::PutFinal | OpCode::Get | OpCode::GetFinal => {
                return self.multistep_request(decoded).await;
            }
            OpCode::Abort => self.abort_request(),
            OpCode::Action
            | OpCode::ActionFinal
            | OpCode::Session
            | OpCode::Reserved
            | OpCode::ReservedFinal
            | OpCode::User(_) => {
                warn!("Received unsupported OBEX request: {code:?}");
                self.error_response(
                    ResponseCode::NotImplemented,
                    Error::not_implemented(code).description(),
                    /*is_connect=*/ false,
                )
            }
        };
        Ok(Some(response))
    }

    pub fn run(mut self) -> impl Future<Output = Result<(), Error>> {
        async move {
            // A GET_FINAL authorizes one packet, or the entire response with SRM.
            let mut pending_get = None;
            loop {
                // Poll requests first so a pending ABORT wins even when the next SRM
                // response packet is ready to send.
                let bytes = select_biased! {
                    packet = self.transport.next_raw().fuse() => match packet {
                        Some(Ok(bytes)) => bytes,
                        Some(Err(e)) => {
                            warn!("Error reading data from transport: {e:?}");
                            continue;
                        }
                        None => {
                            info!("Peer disconnected transport");
                            return Ok(());
                        }
                    },
                    response = next_response(&mut self.active_operation).fuse() => {
                        let packet = response?;
                        if *packet.code() != ResponseCode::Continue || pending_get != Some(SingleResponseMode::Enable) {
                            pending_get = None;
                        }
                        self.transport.send(packet).await?;
                        continue;
                    }
                };

                let code = RequestPacket::peek_opcode(&bytes);
                if let Some(mode) = pending_get
                    && (bytes.len() > usize::from(self.transport.max_rx_packet_size())
                        || !matches!(code, Ok(OpCode::Abort | OpCode::Disconnect)))
                {
                    warn!("Unexpected request during GET: {code:?}");
                    if mode == SingleResponseMode::Enable {
                        // GOEP 2.1.1 §5.6.1 requires ignoring unexpected GETs. For other
                        // commands, match Android's checkSrmRemoteAbort instead of queuing
                        // them as specified by OBEX 1.5 §3.3.
                        continue;
                    }
                    // Without SRM the peer must wait for this packet. A rejection ends
                    // the operation, so no buffered data can follow it (OBEX 1.5 §3.2).
                    self.active_operation = None;
                    pending_get = None;
                    self.transport
                        .send(ResponsePacket::new_empty(ResponseCode::BadRequest))
                        .await?;
                    continue;
                }
                let response = self.receive_packet(bytes).await?;
                pending_get = if response.is_none() && matches!(code, Ok(OpCode::GetFinal)) {
                    self.active_operation.as_ref().map(|op| op.srm_status())
                } else {
                    None
                };
                if let Some(response) = response {
                    self.transport.send(response).await?;
                }

                // The OBEX Client requested to close the OBEX connection.
                if self.connected == ConnectionStatus::DisconnectReceived {
                    return Ok(());
                }
            }
        }
    }
}

/// Keep the response branch dormant until the peer supplies another request.
async fn next_response(
    operation: &mut Option<Box<dyn ServerOperation>>,
) -> Result<ResponsePacket, Error> {
    if let Some(op) = operation
        && let Some(packet) = op.next_response().await?
    {
        return Ok(packet);
    }
    futures::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_channel_test_support::{
        Transport, create_test_channels, create_test_channels_with_max_tx,
    };
    use test_case::test_case;

    use assert_matches::assert_matches;
    use async_test_helpers::{expect_stream_item, expect_stream_pending};
    use async_utils::PollExt;
    use fuchsia_async as fasync;
    use fuchsia_bluetooth::types::Channel;
    use futures::{SinkExt, StreamExt};
    use std::pin::pin;
    use std::task::Poll;

    use crate::header::header_set::{expect_body, expect_end_of_body};
    use crate::server::handler::test_utils::TestApplicationProfile;
    use crate::transport::test_utils::{expect_response, send_packet};

    /// Returns an ObexServer, a test only object representing an upper layer profile, & the remote
    /// peer's side of the transport.
    fn new_obex_server(
        transport: Transport,
        srm: bool,
    ) -> (ObexServer<Channel>, TestApplicationProfile, Channel) {
        let (local, remote) = create_test_channels(transport);
        let app = TestApplicationProfile::new();
        let type_ = if srm { TransportType::L2cap } else { TransportType::Rfcomm };
        let obex_server = ObexServer::new(local, type_, Box::new(app.clone()));
        (obex_server, app, remote)
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn obex_server_terminates_when_channel_closes(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, _test_app, remote) = new_obex_server(transport, /*srm=*/ false);

        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server still active");

        drop(remote);
        let result = exec.run_until_stalled(&mut server_fut).expect("server finished");
        assert_matches!(result, Ok(_));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn connect_accepted_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let connect_request = RequestPacket::new_connect(500, HeaderSet::new());
        send_packet(&mut exec, &mut remote, connect_request);

        // Expect the ObexServer to receive the request, parse it, ask the application, and reply.
        // Simulate application accepting the request.
        let headers = HeaderSet::from_header(Header::Description("foo".into()));
        test_app.set_response(Ok(headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Expect the remote peer to receive our CONNECT response advertising our local max RX
        // packet size. Our response shouldn't contain a `ConnectionIdentifier` since the request
        // didn't contain a `Target` header.
        let expected_max_rx = (Channel::DEFAULT_MAX_TX as u16).to_be_bytes();
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert_eq!(response.data(), &[0x10, 0, expected_max_rx[0], expected_max_rx[1]]);
            assert!(response.headers().contains_header(&HeaderIdentifier::Description));
            assert!(!response.headers().contains_header(&HeaderIdentifier::ConnectionId));
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Connect);

        // Verify the server actually capped outbound TX to the peer's advertised 500-byte limit
        // (smaller than Channel::DEFAULT_MAX_TX = 672) by fetching a 600-byte payload.
        let payload = vec![0xab; 600];
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), payload));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Continue);
                assert!(response.encoded_len() <= 500);
            },
            OpCode::GetFinal,
        );
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                assert!(response.encoded_len() <= 500);
            },
            OpCode::GetFinal,
        );

        // Verify inbound RX stays uncapped up to the local 672-byte limit by sending a 550-byte
        // PUT request (> peer's 500-byte RX limit).
        let put_payload = vec![0xcd; 544];
        let put_request =
            RequestPacket::new_put_final(HeaderSet::from_header(Header::EndOfBody(put_payload)));
        assert_eq!(put_request.encoded_len(), 550);
        test_app.set_put_response(Ok(HeaderSet::new()));
        send_packet(&mut exec, &mut remote, put_request);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::PutFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn directed_connect_accepted_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let request_headers = HeaderSet::from_header(Header::Target(vec![5, 6]));
        let connect_request = RequestPacket::new_connect(500, request_headers);
        send_packet(&mut exec, &mut remote, connect_request);

        // Expect the ObexServer to receive the request, parse it, ask the application, and reply.
        // Simulate application accepting the request.
        let headers = HeaderSet::from_header(Header::name("foo"));
        test_app.set_response(Ok(headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Expect the remote peer to receive our CONNECT response. Our response should contain a
        // connection identifier because the `request_headers` contains a `Target` header.
        let expected_max_rx = (Channel::DEFAULT_MAX_TX as u16).to_be_bytes();
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert_eq!(response.data(), &[0x10, 0, expected_max_rx[0], expected_max_rx[1]]);
            assert!(response.headers().contains_header(&HeaderIdentifier::Name));
            assert!(response.headers().contains_header(&HeaderIdentifier::ConnectionId));
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Connect);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn connect_rejected_by_app_is_ok(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let connect_request = RequestPacket::new_connect(255, HeaderSet::new());
        send_packet(&mut exec, &mut remote, connect_request);

        // The ObexServer should receive the request and hand it to the profile - profile rejects.
        test_app.set_response(Err((ResponseCode::Forbidden, HeaderSet::new())));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Expect the remote peer to receive our negative CONNECT response.
        let expected_max_rx = (Channel::DEFAULT_MAX_TX as u16).to_be_bytes();
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Forbidden);
            assert_eq!(response.data(), &[0x10, 0, expected_max_rx[0], expected_max_rx[1]]);
            let headers = HeaderSet::from(response);
            assert!(headers.is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Connect);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn connect_peer_max_packet_size_below_minimum_rejected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Per OBEX 1.5 Section 3.4.1.4, max packet size must be >= 255.
        let connect_request = RequestPacket::new_connect(254, HeaderSet::new());
        send_packet(&mut exec, &mut remote, connect_request);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        assert_eq!(test_app.request_count(), 0);
        let expected_max_rx = (Channel::DEFAULT_MAX_TX as u16).to_be_bytes();
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::BadRequest);
            assert_eq!(response.data(), &[0x10, 0, expected_max_rx[0], expected_max_rx[1]]);
            assert_eq!(
                response.headers().get(&HeaderIdentifier::Description),
                Some(&Header::Description("CONNECT max packet size below 255-byte minimum".into()))
            );
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Connect);

        // Server remains unconnected after the rejected CONNECT: a non-CONNECT request is rejected
        // without invoking the application handler.
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let result = exec.run_until_stalled(&mut server_fut).expect("server terminated");
        assert_matches!(result, Err(Error::OperationError { operation: OpCode::GetFinal, .. }));
        assert_eq!(test_app.request_count(), 0);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn invalid_connect_request_is_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, _test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);

        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server still active");

        // Invalid CONNECT request. Missing the 2 byte max packet size field.
        let bytes = [0x80, 0x00, 0x05, 0x00, 0x00];
        let mut fut = remote.send(bytes.to_vec());
        exec.run_until_stalled(&mut fut).expect("can send data").expect("write success");

        let result = exec.run_until_stalled(&mut server_fut).expect("terminate due to error");
        assert_matches!(result, Err(Error::Packet(_)));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn peer_disconnect_request_terminates_server(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        // Set to the Connected state to bypass CONNECT operation.
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let headers = HeaderSet::from_header(Header::Description("done".into()));
        let disconnect_request = RequestPacket::new_disconnect(headers);
        send_packet(&mut exec, &mut remote, disconnect_request);

        // Expect the ObexServer to receive the request, parse it, get response headers from the
        // application, and reply. Because this is a Disconnect request, the server run loop
        // should finish.
        let headers = HeaderSet::from_header(Header::Description("disconnecting".into()));
        test_app.set_response(Ok(headers));
        let result =
            exec.run_until_stalled(&mut server_fut).expect("server terminated from disconnect");
        assert_matches!(result, Ok(_));

        // Expect the remote peer to receive our DISCONNECT response.
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            let headers = HeaderSet::from(response);
            assert!(headers.contains_header(&HeaderIdentifier::Description));
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Disconnect);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn setpath_request_accepted_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        // Set to the Connected state to bypass CONNECT operation.
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let headers = HeaderSet::from_header(Header::name("folder1"));
        let setpath_request =
            RequestPacket::new_set_path(SetPathFlags::all(), headers).expect("valid request");
        send_packet(&mut exec, &mut remote, setpath_request);

        // The ObexServer should receive the request and hand it to the profile - profile accepts.
        test_app.set_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Expect the remote peer to receive our SETPATH response.
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            let headers = HeaderSet::from(response);
            assert!(headers.is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::SetPath);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn setpath_request_rejected_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        // Set to the Connected state to bypass CONNECT operation.
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let setpath_request = RequestPacket::new_set_path(SetPathFlags::BACKUP, HeaderSet::new())
            .expect("valid request");
        send_packet(&mut exec, &mut remote, setpath_request);

        // The ObexServer should receive the request and hand it to the profile - profile rejects.
        test_app.set_response(Err((ResponseCode::Forbidden, HeaderSet::new())));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Expect the remote peer to receive our negative SETPATH response.
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Forbidden);
            let headers = HeaderSet::from(response);
            assert!(headers.is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::SetPath);
    }

    #[test_case(Transport::Socket, OpCode::SetPath ; "socket_setpath")]
    #[test_case(Transport::Fidl, OpCode::SetPath ; "fidl_setpath")]
    #[test_case(Transport::Socket, OpCode::Put ; "socket_put")]
    #[test_case(Transport::Fidl, OpCode::Put ; "fidl_put")]
    #[test_case(Transport::Socket, OpCode::PutFinal ; "socket_put_final")]
    #[test_case(Transport::Fidl, OpCode::PutFinal ; "fidl_put_final")]
    #[test_case(Transport::Socket, OpCode::Get ; "socket_get")]
    #[test_case(Transport::Fidl, OpCode::Get ; "fidl_get")]
    #[test_case(Transport::Socket, OpCode::GetFinal ; "socket_get_final")]
    #[test_case(Transport::Fidl, OpCode::GetFinal ; "fidl_get_final")]
    #[test_case(Transport::Socket, OpCode::Disconnect ; "socket_disconnect")]
    #[test_case(Transport::Fidl, OpCode::Disconnect ; "fidl_disconnect")]
    #[test_case(Transport::Socket, OpCode::Abort ; "socket_abort")]
    #[test_case(Transport::Fidl, OpCode::Abort ; "fidl_abort")]
    #[fuchsia::test]
    fn request_before_connect_is_error(transport: Transport, opcode: OpCode) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Configure the handler to accept if called; it must not be invoked before CONNECT.
        test_app.set_put_response(Ok(HeaderSet::new()));
        test_app.set_delete_response(Ok(HeaderSet::new()));
        test_app.set_response(Ok(HeaderSet::new()));
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), vec![1, 2, 3]));

        let request = match opcode {
            OpCode::SetPath => RequestPacket::new_set_path(SetPathFlags::BACKUP, HeaderSet::new())
                .expect("valid request"),
            OpCode::Put => RequestPacket::new_put(HeaderSet::from_header(Header::name("obj"))),
            OpCode::PutFinal => RequestPacket::new_put_final(
                HeaderSet::from_headers(vec![
                    Header::name("obj"),
                    Header::EndOfBody(vec![1, 2, 3, 4, 5]),
                ])
                .unwrap(),
            ),
            OpCode::Get => RequestPacket::new_get(HeaderSet::from_header(Header::name("obj"))),
            OpCode::GetFinal => {
                RequestPacket::new_get_final(HeaderSet::from_header(Header::name("obj")))
            }
            OpCode::Disconnect => RequestPacket::new_disconnect(HeaderSet::new()),
            OpCode::Abort => RequestPacket::new_abort(HeaderSet::new()),
            other => unreachable!("unexpected test opcode {other:?}"),
        };
        send_packet(&mut exec, &mut remote, request);

        let result = exec
            .run_until_stalled(&mut server_fut)
            .expect("server terminated from pre-connect request");
        assert_matches!(
            result,
            Err(Error::OperationError { operation, .. }) if operation == opcode
        );
        assert_eq!(test_app.request_count(), 0);
        // Server closes the transport without sending a wire response.
        assert_matches!(exec.run_until_stalled(&mut remote.next()), Poll::Ready(None));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn put_request_after_rejected_connect_is_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let connect_request = RequestPacket::new_connect(255, HeaderSet::new());
        send_packet(&mut exec, &mut remote, connect_request);
        test_app.set_response(Err((ResponseCode::Forbidden, HeaderSet::new())));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Forbidden),
            OpCode::Connect,
        );
        assert_eq!(test_app.request_count(), 1);

        test_app.set_put_response(Ok(HeaderSet::new()));
        let headers = HeaderSet::from_headers(vec![
            Header::name("random object"),
            Header::EndOfBody(vec![1, 2, 3, 4, 5]),
        ])
        .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(headers));

        let result = exec
            .run_until_stalled(&mut server_fut)
            .expect("server terminated from put after rejected connect");
        assert_matches!(result, Err(Error::OperationError { operation: OpCode::PutFinal, .. }));
        assert_eq!(test_app.request_count(), 1);
        assert_matches!(exec.run_until_stalled(&mut remote.next()), Poll::Ready(None));
    }

    // Verifies the full connection flow: a rejected CONNECT leaves the server unconnected,
    // a subsequent accepted CONNECT establishes the session, and a following PUT succeeds.
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn put_request_after_accepted_connect_succeeds(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (obex_server, test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // First CONNECT is rejected; server remains active and unconnected.
        send_packet(&mut exec, &mut remote, RequestPacket::new_connect(255, HeaderSet::new()));
        test_app.set_response(Err((ResponseCode::Forbidden, HeaderSet::new())));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Forbidden),
            OpCode::Connect,
        );

        // Retry CONNECT succeeds and unlocks subsequent operations.
        send_packet(&mut exec, &mut remote, RequestPacket::new_connect(255, HeaderSet::new()));
        test_app.set_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::Connect,
        );

        test_app.set_put_response(Ok(HeaderSet::new()));
        let headers = HeaderSet::from_headers(vec![
            Header::name("random object"),
            Header::EndOfBody(vec![1, 2, 3, 4, 5]),
        ])
        .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::PutFinal,
        );
        let (rec_data, _) = test_app.put_data();
        assert_eq!(rec_data, vec![1, 2, 3, 4, 5]);
        assert_eq!(test_app.request_count(), 3);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_request_accepted_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        // Set to the Connected state to bypass CONNECT operation.
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Remote asks for information about the payload. The ObexServer should receive the request
        // and ask the application for the response.
        let get_request1 =
            RequestPacket::new_get(HeaderSet::from_header(Header::name("random object")));
        send_packet(&mut exec, &mut remote, get_request1);
        // Simulate the application responding with the size of the object.
        test_app.set_response(Ok(HeaderSet::from_header(Header::Length(0x10))));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // The remote peer should receive the info response.
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Continue);
            assert!(response.headers().contains_header(&HeaderIdentifier::Length));
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Get);

        // Remote sends a GET_FINAL request indicating that it is ready to receive the data payload.
        let get_request2 = RequestPacket::new_get_final(HeaderSet::new());
        send_packet(&mut exec, &mut remote, get_request2);

        // The ObexServer should receive the request and hand it to the profile. Set the profile
        // handler to return a static buffer.
        let application_response_buf = vec![1, 2, 3, 4, 5, 6];
        let response_headers = HeaderSet::from_header(Header::Description("foo".into()));
        test_app.set_get_response(GetResponse::data(
            response_headers,
            application_response_buf.clone(),
        ));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            let mut headers = HeaderSet::from(response);
            assert!(headers.contains_header(&HeaderIdentifier::Description));
            let received_body = headers.remove_end_of_body().expect("contains body");
            assert_eq!(received_body, application_response_buf);
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::GetFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_request_bodyless_ok_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new_get_final(HeaderSet::from_header(Header::name("listing"))),
        );

        let response_headers = HeaderSet::from_header(Header::Count(42));
        test_app.set_get_response(GetResponse::headers_only(response_headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            let headers = response.headers();
            assert_eq!(headers.get(&HeaderIdentifier::Count), Some(&Header::Count(42)));
            assert!(!headers.contains_header(&HeaderIdentifier::Body));
            assert!(!headers.contains_header(&HeaderIdentifier::EndOfBody));
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::GetFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_request_bodyless_ok_with_srm_enabled_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ true);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let req_headers = HeaderSet::from_headers(vec![
            Header::name("listing"),
            SingleResponseMode::Enable.into(),
        ])
        .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(req_headers));

        let response_headers = HeaderSet::from_header(Header::Count(42));
        test_app.set_get_response(GetResponse::headers_only(response_headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            let headers = response.headers();
            assert_eq!(
                headers.get(&HeaderIdentifier::SingleResponseMode),
                Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
            );
            assert_eq!(headers.get(&HeaderIdentifier::Count), Some(&Header::Count(42)));
            assert!(!headers.contains_header(&HeaderIdentifier::Body));
            assert!(!headers.contains_header(&HeaderIdentifier::EndOfBody));
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::GetFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_request_rejected_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, _test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Send an example GET_FINAL request with a header describing the name of the object.
        let headers = HeaderSet::from_header(Header::name("random object123"));
        let get_request = RequestPacket::new_get_final(headers);
        send_packet(&mut exec, &mut remote, get_request);

        // The ObexServer receives request and hands to application. By default, it rejects the
        // request.
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        // Expect the peer to received the rejection code.
        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::NotImplemented);
            assert!(response.headers().is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::GetFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_request_with_srm_enabled_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ true);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(20); // Set max to something small.
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // First request asks for information & SRM. Server should receive the request, ask the
        // application, and negotiate SRM.
        let headers1 =
            HeaderSet::from_headers(vec![Header::name("a"), SingleResponseMode::Enable.into()])
                .unwrap();
        let get_request1 = RequestPacket::new_get(headers1);
        send_packet(&mut exec, &mut remote, get_request1);
        test_app.set_response(Ok(HeaderSet::from_header(Header::Length(0x20))));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        // Expect the response packet to the peer to negotiate SRM and contain the application
        // response.
        let expectation1 = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Continue);
            let Header::SingleResponseMode(SingleResponseMode::Enable) =
                response.headers().get(&HeaderIdentifier::SingleResponseMode).unwrap()
            else {
                panic!("Expected SRM enable in response");
            };
            assert!(response.headers().contains_header(&HeaderIdentifier::Length));
        };
        expect_response(&mut exec, &mut remote, expectation1, OpCode::Get);
        // At this point, SRM is considered active for the operation.

        // Second (final) request to get the payload.
        let get_request2 = RequestPacket::new_get_final(HeaderSet::new());
        send_packet(&mut exec, &mut remote, get_request2);
        // The ObexServer should receive the request and hand it to the profile. Set the profile
        // handler to return a static buffer that must be split across multiple payloads.
        let application_response_buf = (0..50).collect::<Vec<u8>>();
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), application_response_buf));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Since SRM is enabled, we expect consecutive packets containing the payload - no requests
        // made by the remote in between.
        let expected_bufs = vec![
            (0..14).collect::<Vec<u8>>(),
            (14..28).collect::<Vec<u8>>(),
            (28..42).collect::<Vec<u8>>(),
        ];
        for expected_buf in expected_bufs {
            let expectation = |response: ResponsePacket| {
                assert_eq!(*response.code(), ResponseCode::Continue);
                expect_body(response.headers(), expected_buf);
            };
            expect_response(&mut exec, &mut remote, expectation, OpCode::Get);
        }

        // Final packet has remaining bytes and operation is complete.
        let final_expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            expect_end_of_body(response.headers(), (42..50).collect::<Vec<u8>>());
        };
        expect_response(&mut exec, &mut remote, final_expectation, OpCode::GetFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn put_request_accepted_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        // Set to the Connected state to bypass CONNECT operation.
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let headers = HeaderSet::from_headers(vec![
            Header::name("random object"),
            Header::EndOfBody(vec![1, 2, 3, 4, 5]),
        ])
        .unwrap();
        let put_request = RequestPacket::new_put_final(headers);
        send_packet(&mut exec, &mut remote, put_request);

        // The ObexServer should receive the request and hand it to the profile. Profile accepts.
        test_app.set_put_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        // Verify profile received correct data.
        let (rec_data, rec_headers) = test_app.put_data();
        assert_eq!(rec_data, vec![1, 2, 3, 4, 5]);
        assert!(rec_headers.contains_header(&HeaderIdentifier::Name));

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert!(response.headers().is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::PutFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn put_request_returns_response_headers_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let headers =
            HeaderSet::from_headers(vec![Header::name("outbox"), Header::EndOfBody(vec![1, 2, 3])])
                .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(headers));

        test_app.set_put_response(Ok(HeaderSet::from_header(Header::name("0123456789ABCDEF"))));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert_eq!(
                response.headers().get(&HeaderIdentifier::Name),
                Some(&Header::name("0123456789ABCDEF"))
            );
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::PutFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn delete_request_returns_response_headers_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new_put_final(HeaderSet::from_header(Header::name("foo.txt"))),
        );

        test_app
            .set_delete_response(Ok(HeaderSet::from_header(Header::Description("deleted".into()))));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        assert_eq!(test_app.delete_headers(), HeaderSet::from_header(Header::name("foo.txt")));

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert_eq!(
                response.headers().get(&HeaderIdentifier::Description),
                Some(&Header::Description("deleted".into()))
            );
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::PutFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn put_request_with_srm_enabled_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ true);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // First request asks to enable SRM and provides some info.
        let headers1 = HeaderSet::from_headers(vec![
            Header::name("my file"),
            SingleResponseMode::Enable.into(),
        ])
        .unwrap();
        let put_request1 = RequestPacket::new_put(headers1);
        send_packet(&mut exec, &mut remote, put_request1);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        // Expect the Obex Server to positively respond, and enable SRM. Subsequent requests won't
        // receive a response.
        let expectation1 = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Continue);
            let Header::SingleResponseMode(SingleResponseMode::Enable) =
                response.headers().get(&HeaderIdentifier::SingleResponseMode).unwrap()
            else {
                panic!("Expected SRM enable in response");
            };
        };
        expect_response(&mut exec, &mut remote, expectation1, OpCode::Put);

        // Next request sends over some data. Don't expect any response on the remote.
        let headers2 = HeaderSet::from_header(Header::Body(vec![1, 2, 3, 4, 5]));
        let put_request2 = RequestPacket::new_put(headers2);
        send_packet(&mut exec, &mut remote, put_request2);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_stream_pending(&mut exec, &mut remote);

        // Next (final) request sends over some data. Expect a response since this is the final
        // packet.
        let headers3 = HeaderSet::from_header(Header::EndOfBody(vec![6, 7, 8, 9, 10]));
        let put_request3 = RequestPacket::new_put_final(headers3);
        send_packet(&mut exec, &mut remote, put_request3);

        // The entire request is complete and the Obex Server should hand it to the application.
        // Verify profile received correct data.
        test_app.set_put_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        let (rec_data, rec_headers) = test_app.put_data();
        assert_eq!(rec_data, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert!(rec_headers.contains_header(&HeaderIdentifier::Name));

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert!(response.headers().is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::PutFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn delete_request_accepted_by_app_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let headers = HeaderSet::from_header(Header::name("foo.txt"));
        let put_request = RequestPacket::new_put_final(headers);
        send_packet(&mut exec, &mut remote, put_request);

        // The ObexServer should receive the request and hand it to the profile. Profile accepts.
        test_app.set_delete_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        assert_eq!(test_app.delete_headers(), HeaderSet::from_header(Header::name("foo.txt")));

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert!(response.headers().is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::PutFinal);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn invalid_multistep_request_has_description(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, _test_app, mut remote) = new_obex_server(transport, /*srm=*/ false);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        let mut server = pin!(server.run());

        // A GET cannot interrupt an active PUT or discard its staged headers.
        let initial_headers =
            HeaderSet::from_headers(vec![Header::name("original"), Header::Target(vec![1])])
                .unwrap();
        let requests = [
            (RequestPacket::new_put(initial_headers), ResponseCode::Continue, None),
            (
                RequestPacket::new_get_final(HeaderSet::new()),
                ResponseCode::InternalServerError,
                Some("Request is invalid for the current operation"),
            ),
            (
                RequestPacket::new_put(HeaderSet::from_header(Header::name("conflicting"))),
                ResponseCode::InternalServerError,
                Some("Conflicting values for the same header"),
            ),
            (
                RequestPacket::new_put(HeaderSet::from_header(Header::ConnectionId(
                    ConnectionIdentifier(1),
                ))),
                ResponseCode::InternalServerError,
                Some("Incompatible request headers"),
            ),
        ];
        for (request, code, description) in requests {
            let opcode = *request.code();
            send_packet(&mut exec, &mut remote, request);
            let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
            expect_response(
                &mut exec,
                &mut remote,
                |response| {
                    assert_eq!(*response.code(), code);
                    let description = description.map(|text| Header::Description(text.into()));
                    assert_eq!(
                        response.headers().get(&HeaderIdentifier::Description),
                        description.as_ref()
                    );
                },
                opcode,
            );
        }
    }

    // The PUT request fits this limit, but the error description does not.
    const SMALL_PACKET_LIMIT: u16 = 16;

    #[test_case(Transport::Socket, Channel::DEFAULT_MAX_TX, None, true ; "description_fits")]
    #[test_case(Transport::Fidl, Channel::DEFAULT_MAX_TX, Some(SMALL_PACKET_LIMIT), false ; "peer_limit")]
    #[test_case(Transport::Fidl, SMALL_PACKET_LIMIT as usize, None, false ; "transport_limit")]
    #[fuchsia::test]
    fn oversized_put_rejection_respects_packet_limits(
        transport: Transport,
        max_tx_size: usize,
        peer_max_packet_size: Option<u16>,
        include_description: bool,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let (local, mut remote) = create_test_channels_with_max_tx(transport, max_tx_size);
        let app = TestApplicationProfile::new();
        let mut server = ObexServer::new(local, TransportType::Rfcomm, Box::new(app));
        server.set_connection_status(ConnectionStatus::connected_no_id());
        if let Some(peer_max_packet_size) = peer_max_packet_size {
            server.transport.cap_max_tx_packet_size(peer_max_packet_size);
        }
        let mut server = pin!(server.run());

        let length = (crate::operation::MAX_OBJECT_SIZE + 1).try_into().unwrap();
        let request = RequestPacket::new_put(HeaderSet::from_header(Header::Length(length)));
        send_packet(&mut exec, &mut remote, request);
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::RequestedEntityTooLarge);
                if include_description {
                    assert_eq!(
                        response.headers().get(&HeaderIdentifier::Description),
                        Some(&Header::Description("PUT object exceeds the maximum size".into()))
                    );
                } else {
                    assert!(response.headers().is_empty());
                }
            },
            OpCode::Put,
        );
    }

    const STANDARD_PACKET_LIMIT: u16 = crate::operation::MIN_MAX_PACKET_SIZE as u16;
    const BARE_PACKET_LIMIT: u16 = ResponsePacket::MIN_PACKET_SIZE as u16;
    // At this limit the description would fit without the four fixed CONNECT fields.
    const CONNECT_FIELDS_ONLY_LIMIT: u16 = 90;

    #[test_case(Transport::Socket, OpCode::Put, STANDARD_PACKET_LIMIT ; "socket_put")]
    #[test_case(Transport::Fidl, OpCode::Put, STANDARD_PACKET_LIMIT ; "fidl_put")]
    #[test_case(Transport::Fidl, OpCode::Connect, STANDARD_PACKET_LIMIT ; "connect_description_fits")]
    #[test_case(Transport::Fidl, OpCode::Connect, CONNECT_FIELDS_ONLY_LIMIT ; "connect_fields_only")]
    #[test_case(Transport::Fidl, OpCode::Connect, BARE_PACKET_LIMIT ; "bare_connect_rejection")]
    #[fuchsia::test]
    fn receive_packet_exceeds_max_packet_size_rejected(
        transport: Transport,
        opcode: OpCode,
        max_packet_size: u16,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, _test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.set_max_rx_packet_size(STANDARD_PACKET_LIMIT);
        obex_server.transport.cap_max_tx_packet_size(max_packet_size);
        let mut server = pin!(obex_server.run());
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");

        const OVERSIZED_PACKET_LEN: u16 = 300;
        let mut oversized_buf = vec![0; usize::from(OVERSIZED_PACKET_LEN)];
        oversized_buf[0] = (&opcode).into();
        oversized_buf[1..3].copy_from_slice(&OVERSIZED_PACKET_LEN.to_be_bytes());
        let mut fut = remote.send(oversized_buf);
        exec.run_until_stalled(&mut fut).expect("write to channel success").expect("write success");
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");

        let raw = expect_stream_item(&mut exec, &mut remote).expect("response");
        if max_packet_size == BARE_PACKET_LIMIT {
            let code: u8 = (&ResponseCode::BadRequest).into();
            assert_eq!(raw, [code, 0, BARE_PACKET_LIMIT as u8]);
            return;
        }

        let response = ResponsePacket::decode(&raw, opcode).expect("decodable rejection");
        assert_eq!(*response.code(), ResponseCode::BadRequest);
        if opcode == OpCode::Connect {
            let fixed_fields = ResponsePacket::new_connect(
                ResponseCode::BadRequest,
                STANDARD_PACKET_LIMIT,
                HeaderSet::new(),
            );
            assert_eq!(response.data(), fixed_fields.data());
        }
        let description = (max_packet_size == STANDARD_PACKET_LIMIT)
            .then(|| Header::Description("Request packet exceeds the 255-byte limit".into()));
        assert_eq!(response.headers().get(&HeaderIdentifier::Description), description.as_ref());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn abort_without_active_operation_succeeds(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, _test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // ABORT request with no active operation should succeed without panic.
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server still active");

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Ok);
            assert!(response.headers().is_empty());
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Abort);

        // ABORT carrying optional headers should also succeed without panic.
        let abort_headers = HeaderSet::from_header(Header::Description("cancelling".into()));
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(abort_headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server still active");
        expect_response(&mut exec, &mut remote, expectation, OpCode::Abort);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn abort_active_put_discards_operation(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Start a multi-packet PUT with headers and body data.
        let put_headers =
            HeaderSet::from_headers(vec![Header::name("aborted.txt"), Header::Body(vec![1, 2, 3])])
                .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put(put_headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Continue),
            OpCode::Put,
        );

        // Abort the active PUT.
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                assert!(response.headers().is_empty());
            },
            OpCode::Abort,
        );

        // A new PUT should start fresh without any staged headers or body from the aborted PUT.
        let fresh_headers =
            HeaderSet::from_headers(vec![Header::name("fresh.txt"), Header::EndOfBody(vec![4, 5])])
                .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(fresh_headers));
        test_app.set_put_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let (rec_data, rec_headers) = test_app.put_data();
        assert_eq!(rec_data, vec![4, 5]);
        assert_eq!(rec_headers.get(&HeaderIdentifier::Name), Some(&Header::name("fresh.txt")));
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::PutFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn abort_active_get_discards_operation(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(20);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Start a multi-packet GET whose payload does not fit in one response packet.
        let get_request = RequestPacket::new_get_final(HeaderSet::from_header(Header::name("a")));
        send_packet(&mut exec, &mut remote, get_request);
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), (0..30).collect()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Continue);
                expect_body(response.headers(), (0..14).collect::<Vec<u8>>());
            },
            OpCode::GetFinal,
        );

        // Abort the in-progress GET before fetching the remaining chunks.
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                assert!(response.headers().is_empty());
            },
            OpCode::Abort,
        );

        // A subsequent PUT succeeds because the GET operation was dropped.
        let put_request =
            RequestPacket::new_put_final(HeaderSet::from_header(Header::EndOfBody(vec![9, 9])));
        send_packet(&mut exec, &mut remote, put_request);
        test_app.set_put_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::PutFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn unsupported_requests_return_not_implemented(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, _test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let unsupported_opcodes = [
            OpCode::Action,
            OpCode::ActionFinal,
            OpCode::Session,
            OpCode::Reserved,
            OpCode::ReservedFinal,
            OpCode::User(0x10),
            OpCode::User(0x9f),
        ];
        for opcode in unsupported_opcodes {
            send_packet(
                &mut exec,
                &mut remote,
                RequestPacket::new(opcode, vec![], HeaderSet::new()),
            );
            let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server still active");
            expect_response(
                &mut exec,
                &mut remote,
                |response| {
                    assert_eq!(
                        *response.code(),
                        ResponseCode::NotImplemented,
                        "expected NotImplemented for {opcode:?}"
                    );
                    assert_eq!(
                        response.headers().get(&HeaderIdentifier::Description),
                        Some(&Header::Description(
                            Error::not_implemented(opcode).description().into()
                        )),
                        "expected error description for {opcode:?}"
                    );
                },
                opcode,
            );
        }
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn abort_active_srm_put_discards_operation(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ true);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Start a PUT with SRM enabled.
        let headers1 = HeaderSet::from_headers(vec![
            Header::name("aborted_srm.txt"),
            SingleResponseMode::Enable.into(),
        ])
        .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put(headers1));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Continue),
            OpCode::Put,
        );

        // Intermediate PUT body packet receives no response because SRM is active.
        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new_put(HeaderSet::from_header(Header::Body(vec![1, 2, 3]))),
        );
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_stream_pending(&mut exec, &mut remote);

        // ABORT must not be suppressed by SRM and must reply Ok.
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                assert!(response.headers().is_empty());
            },
            OpCode::Abort,
        );

        // A subsequent PUT starts fresh without any staged data from the aborted SRM PUT.
        let fresh_headers =
            HeaderSet::from_headers(vec![Header::name("fresh.txt"), Header::EndOfBody(vec![7, 8])])
                .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(fresh_headers));
        test_app.set_put_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let (rec_data, rec_headers) = test_app.put_data();
        assert_eq!(rec_data, vec![7, 8]);
        assert_eq!(rec_headers.get(&HeaderIdentifier::Name), Some(&Header::name("fresh.txt")));
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::PutFinal,
        );

        // ABORT after a completed operation (lazy cleanup state) should still reply Ok.
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                assert!(response.headers().is_empty());
            },
            OpCode::Abort,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn unsupported_request_preserves_active_put(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // Start a multi-packet PUT.
        let put_headers =
            HeaderSet::from_headers(vec![Header::name("keep.txt"), Header::Body(vec![1, 2, 3])])
                .unwrap();
        send_packet(&mut exec, &mut remote, RequestPacket::new_put(put_headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Continue),
            OpCode::Put,
        );

        // An unsupported opcode should be rejected without discarding the active PUT.
        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new(OpCode::Action, vec![], HeaderSet::new()),
        );
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::NotImplemented),
            OpCode::Action,
        );

        // Completing the PUT should deliver both the original headers/body and the final chunk.
        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new_put_final(HeaderSet::from_header(Header::EndOfBody(vec![4, 5]))),
        );
        test_app.set_put_response(Ok(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let (rec_data, rec_headers) = test_app.put_data();
        assert_eq!(rec_data, vec![1, 2, 3, 4, 5]);
        assert_eq!(rec_headers.get(&HeaderIdentifier::Name), Some(&Header::name("keep.txt")));
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::PutFinal,
        );
    }

    #[fuchsia::test]
    fn get_request_ignores_invalid_srm_header_and_disables_srm() {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(Transport::Socket, /*srm=*/ true);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(20);
        let server_fut = obex_server.run();
        let mut server_fut = pin!(server_fut);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // GET (0x03) carrying Name("a") and invalid SRM (0x97 0x02).
        let raw_request =
            vec![0x03, 0x00, 0x0c, 0x01, 0x00, 0x07, 0x00, 0x61, 0x00, 0x00, 0x97, 0x02];
        let mut send_fut = remote.send(raw_request);
        exec.run_until_stalled(&mut send_fut).expect("sent").expect("send ok");
        test_app.set_response(Ok(HeaderSet::from_header(Header::Length(0x20))));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let expectation = |response: ResponsePacket| {
            assert_eq!(*response.code(), ResponseCode::Continue);
            assert!(!response.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
            assert!(response.headers().contains_header(&HeaderIdentifier::Length));
        };
        expect_response(&mut exec, &mut remote, expectation, OpCode::Get);

        // Because invalid SRM was ignored (disabled), GetFinal must wait for a second GetFinal
        // rather than streaming the remaining chunk automatically.
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), (0..20).collect()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Continue);
                expect_body(response.headers(), (0..14).collect());
            },
            OpCode::GetFinal,
        );
        expect_stream_pending(&mut exec, &mut remote);

        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                expect_end_of_body(response.headers(), (14..20).collect());
            },
            OpCode::GetFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn streaming_get_non_srm_pulls_lazily_per_get_final(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(20); // 17 max_headers_size -> 14 max body bytes/packet.
        let mut server_fut = pin!(obex_server.run());
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        // A zero-capacity channel gives the sender one slot until the server reads it.
        let (mut tx, rx) = futures::channel::mpsc::channel(0);
        test_app.set_get_response(GetResponse::stream(HeaderSet::new(), rx));

        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new_get_final(HeaderSet::from_header(Header::name("a"))),
        );
        // Server is waiting on the producer stream for enough bytes to frame packet 1.
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("waiting on stream");
        expect_stream_pending(&mut exec, &mut remote);

        // Sending 15 bytes (> 14) allows packet 1 (Body 0..14) to be emitted immediately.
        tx.try_send(Ok((0..15).collect())).expect("send chunk 1");
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Continue);
                expect_body(response.headers(), (0..14).collect());
            },
            OpCode::GetFinal,
        );

        // Without another GET_FINAL, the server must not pull the second chunk.
        tx.try_send(Ok((15..20).collect())).expect("send chunk 2");
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        assert!(tx.try_send(Ok(vec![])).unwrap_err().is_full());
        drop(tx);
        expect_stream_pending(&mut exec, &mut remote);

        // Next GET_FINAL pulls the final chunk and completes the operation.
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                expect_end_of_body(response.headers(), (14..20).collect());
            },
            OpCode::GetFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn streaming_get_srm_emits_packet_1_before_stream_completes(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ true);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(20); // 17 max_headers_size; packet 1 has SRM (2B) -> 12B body.
        let mut server_fut = pin!(obex_server.run());
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let (tx, rx) = futures::channel::mpsc::unbounded();
        test_app.set_get_response(GetResponse::stream(HeaderSet::new(), rx));

        let req_headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(req_headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("waiting on stream");

        // Feed just enough bytes for packet 1 (> 12) while keeping `tx` open.
        tx.unbounded_send(Ok((0..13).collect())).expect("send chunk 1");
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("waiting on chunk 2");

        // Packet 1 is already sent to the peer (immediate TTFB) before chunk 2 is produced.
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Continue);
                assert_eq!(
                    response.headers().get(&HeaderIdentifier::SingleResponseMode),
                    Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
                );
                expect_body(response.headers(), (0..12).collect());
            },
            OpCode::GetFinal,
        );
        expect_stream_pending(&mut exec, &mut remote);

        // Produce final chunk and close stream; SRM sends packet 2 without another peer request.
        tx.unbounded_send(Ok((13..20).collect())).expect("send chunk 2");
        drop(tx);
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                expect_end_of_body(response.headers(), (12..20).collect());
            },
            OpCode::GetFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn streaming_get_mid_transfer_error_terminates_and_allows_next_op(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(64);
        let mut server_fut = pin!(obex_server.run());
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let stream = futures::stream::iter([
            Ok(vec![0xAA; 60]),
            Err(new_operation_error(ResponseCode::ServiceUnavailable, "io err")),
        ]);
        test_app.set_get_response(GetResponse::stream(HeaderSet::new(), stream));

        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Continue),
            OpCode::GetFinal,
        );

        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::ServiceUnavailable);
                assert_eq!(
                    response.headers().get(&HeaderIdentifier::Description),
                    Some(&Header::Description("io err".into()))
                );
            },
            OpCode::GetFinal,
        );

        // Operation terminated cleanly; a subsequent GET succeeds.
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), vec![1, 2, 3]));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                expect_end_of_body(response.headers(), vec![1, 2, 3]);
            },
            OpCode::GetFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn streaming_get_srm_mid_transfer_error_terminates_and_allows_next_op(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ true);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(64);
        let mut server_fut = pin!(obex_server.run());
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let stream = futures::stream::iter([
            Ok(vec![0xAA; 60]),
            Err(new_operation_error(ResponseCode::ServiceUnavailable, "io err")),
        ]);
        test_app.set_get_response(GetResponse::stream(HeaderSet::new(), stream));

        let req_headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(req_headers));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Continue),
            OpCode::GetFinal,
        );
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::ServiceUnavailable);
                assert_eq!(
                    response.headers().get(&HeaderIdentifier::Description),
                    Some(&Header::Description("io err".into()))
                );
            },
            OpCode::GetFinal,
        );

        // Operation terminated cleanly; a subsequent GET succeeds.
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), vec![1, 2, 3]));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                expect_end_of_body(response.headers(), vec![1, 2, 3]);
            },
            OpCode::GetFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn streaming_get_invalid_opcode_terminates_active_stream(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut obex_server, test_app, mut remote) =
            new_obex_server(transport, /*srm=*/ false);
        obex_server.set_connection_status(ConnectionStatus::connected_no_id());
        obex_server.transport.cap_max_tx_packet_size(20);
        let mut server_fut = pin!(obex_server.run());
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");

        let (tx, rx) = futures::channel::mpsc::unbounded();
        tx.unbounded_send(Ok((0..20).collect())).expect("send chunk");
        test_app.set_get_response(GetResponse::stream(HeaderSet::new(), rx));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Continue);
                expect_body(response.headers(), (0..14).collect());
            },
            OpCode::GetFinal,
        );
        assert!(!tx.is_closed());

        // Sending PUT mid-GET returns InternalServerError and terminates the active stream per
        // OBEX v1.5 Sections 3.2 and 3.4.4.
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        assert!(tx.is_closed(), "invalid opcode failure must drop the active GET stream");
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::InternalServerError),
            OpCode::PutFinal,
        );

        // A subsequent GET_FINAL starts a fresh GET operation rather than draining stale chunks.
        test_app.set_get_response(GetResponse::data(HeaderSet::new(), vec![42, 43]));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server_fut).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                expect_end_of_body(response.headers(), vec![42, 43]);
            },
            OpCode::GetFinal,
        );
    }
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn oversized_request_ends_pending_get(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, false);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        server.transport.set_max_rx_packet_size(20);
        let mut server = pin!(server.run());
        let sender = start_streaming_get(
            &mut exec,
            &mut server,
            &app,
            &mut remote,
            SingleResponseMode::Disable,
        );
        // Send an oversized ABORT (which would otherwise preempt the GET) so the max_packet_size
        // check is exercised directly.
        let oversized = HeaderSet::from_header(Header::Description("oversized".into()));
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(oversized));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |packet| assert_eq!(*packet.code(), ResponseCode::BadRequest),
            OpCode::Abort,
        );
        assert!(sender.is_closed());

        app.set_get_response(GetResponse::data(HeaderSet::new(), vec![42]));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |packet| {
                assert_eq!(*packet.code(), ResponseCode::Ok);
                expect_end_of_body(packet.headers(), vec![42]);
            },
            OpCode::GetFinal,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn unexpected_request_ends_pending_get(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, false);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        let mut server = pin!(server.run());
        let sender = start_streaming_get(
            &mut exec,
            &mut server,
            &app,
            &mut remote,
            SingleResponseMode::Disable,
        );
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |packet| assert_eq!(*packet.code(), ResponseCode::BadRequest),
            OpCode::PutFinal,
        );
        assert!(sender.is_closed());

        app.set_get_response(GetResponse::data(HeaderSet::new(), vec![42]));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |packet| {
                assert_eq!(*packet.code(), ResponseCode::Ok);
                expect_end_of_body(packet.headers(), vec![42]);
            },
            OpCode::GetFinal,
        );
    }

    /// Starts a GET operation with a payload that is provided by the returned sender. The server is
    /// waiting for the first chunk.
    fn start_streaming_get(
        exec: &mut fasync::TestExecutor,
        server: &mut (impl Future<Output = Result<(), Error>> + Unpin),
        app: &TestApplicationProfile,
        remote: &mut Channel,
        srm: SingleResponseMode,
    ) -> futures::channel::mpsc::UnboundedSender<crate::server::handler::ObexResult<Vec<u8>>> {
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        app.set_get_response(GetResponse::stream(HeaderSet::new(), receiver));
        let request = RequestPacket::new_get_final(HeaderSet::from_header(srm.into()));
        send_packet(exec, remote, request);
        let _ = exec.run_until_stalled(server).expect_pending("waiting for data");
        expect_stream_pending(exec, remote);
        assert!(!sender.is_closed());
        sender
    }

    #[test_case(Transport::Socket, SingleResponseMode::Disable ; "socket")]
    #[test_case(Transport::Fidl, SingleResponseMode::Disable ; "fidl")]
    #[test_case(Transport::Socket, SingleResponseMode::Enable ; "socket_srm")]
    #[test_case(Transport::Fidl, SingleResponseMode::Enable ; "fidl_srm")]
    #[fuchsia::test]
    fn abort_while_waiting_for_get_data(transport: Transport, srm: SingleResponseMode) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, /*srm=*/ true);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        let mut server = pin!(server.run());
        let sender = start_streaming_get(&mut exec, &mut server, &app, &mut remote, srm);

        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        assert!(sender.is_closed());
        expect_response(
            &mut exec,
            &mut remote,
            |response| assert_eq!(*response.code(), ResponseCode::Ok),
            OpCode::Abort,
        );
        expect_stream_pending(&mut exec, &mut remote);
    }

    #[test_case(Transport::Socket, SingleResponseMode::Disable ; "socket")]
    #[test_case(Transport::Fidl, SingleResponseMode::Disable ; "fidl")]
    #[test_case(Transport::Socket, SingleResponseMode::Enable ; "socket_srm")]
    #[test_case(Transport::Fidl, SingleResponseMode::Enable ; "fidl_srm")]
    #[fuchsia::test]
    fn channel_closed_while_waiting_for_get_data(transport: Transport, srm: SingleResponseMode) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, /*srm=*/ true);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        let mut server = pin!(server.run());
        let sender = start_streaming_get(&mut exec, &mut server, &app, &mut remote, srm);

        drop(remote);
        let result = exec.run_until_stalled(&mut server).expect("server terminated");
        assert_matches!(result, Ok(()));
        assert!(sender.is_closed());
    }

    #[test_case(Transport::Socket, SingleResponseMode::Disable ; "socket")]
    #[test_case(Transport::Fidl, SingleResponseMode::Disable ; "fidl")]
    #[test_case(Transport::Socket, SingleResponseMode::Enable ; "socket_srm")]
    #[test_case(Transport::Fidl, SingleResponseMode::Enable ; "fidl_srm")]
    #[fuchsia::test]
    fn disconnect_while_waiting_for_get_data(transport: Transport, srm: SingleResponseMode) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, /*srm=*/ true);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        let mut server = pin!(server.run());
        let sender = start_streaming_get(&mut exec, &mut server, &app, &mut remote, srm);
        let unblock_disconnect = app.block_disconnect();
        send_packet(&mut exec, &mut remote, RequestPacket::new_disconnect(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("waiting on disconnect");
        // The active GET stream is dropped before `handler.disconnect` completes.
        assert!(sender.is_closed());
        let _ = unblock_disconnect.send(());
        assert_matches!(exec.run_until_stalled(&mut server), Poll::Ready(Ok(())));
        expect_response(
            &mut exec,
            &mut remote,
            |packet| assert_eq!(*packet.code(), ResponseCode::Ok),
            OpCode::Disconnect,
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn abort_stops_srm_get_with_available_data(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, /*srm=*/ true);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        server.transport.cap_max_tx_packet_size(20);
        let mut server = pin!(server.run());

        // The ABORT is received before any of the available data is sent.
        app.set_get_response(GetResponse::data(HeaderSet::new(), vec![1; 100]));
        let headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(headers));
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        assert_eq!(app.request_count(), 1);
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                assert!(response.headers().is_empty());
            },
            OpCode::Abort,
        );
        expect_stream_pending(&mut exec, &mut remote);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn unrelated_requests_during_srm_get_are_ignored(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, /*srm=*/ true);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        let mut server = pin!(server.run());
        let srm = SingleResponseMode::Enable;
        let sender = start_streaming_get(&mut exec, &mut server, &app, &mut remote, srm);

        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(HeaderSet::new()));
        send_packet(
            &mut exec,
            &mut remote,
            RequestPacket::new_set_path(SetPathFlags::all(), HeaderSet::new()).unwrap(),
        );
        send_packet(&mut exec, &mut remote, RequestPacket::new_get(HeaderSet::new()));
        send_packet(&mut exec, &mut remote, RequestPacket::new_get_final(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        expect_stream_pending(&mut exec, &mut remote);

        // The original operation completes normally.
        sender.unbounded_send(Ok(vec![1, 2, 3])).expect("can send");
        drop(sender);
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        expect_response(
            &mut exec,
            &mut remote,
            |response| {
                assert_eq!(*response.code(), ResponseCode::Ok);
                expect_end_of_body(response.headers(), vec![1, 2, 3]);
            },
            OpCode::GetFinal,
        );
        expect_stream_pending(&mut exec, &mut remote);
        assert_eq!(app.request_count(), 1);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn abort_mid_srm_get_after_unrelated_request(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut server, app, mut remote) = new_obex_server(transport, true);
        server.set_connection_status(ConnectionStatus::connected_no_id());
        server.transport.cap_max_tx_packet_size(20);
        let mut server = pin!(server.run());
        let sender = start_streaming_get(
            &mut exec,
            &mut server,
            &app,
            &mut remote,
            SingleResponseMode::Enable,
        );
        sender.unbounded_send(Ok(vec![1; 13])).unwrap();
        let _ = exec.run_until_stalled(&mut server).expect_pending("waiting for data");
        expect_response(
            &mut exec,
            &mut remote,
            |packet| {
                assert_eq!(*packet.code(), ResponseCode::Continue);
                expect_body(packet.headers(), vec![1; 12]);
            },
            OpCode::GetFinal,
        );

        // An unrelated request must not prevent ABORT from reaching the active GET.
        send_packet(&mut exec, &mut remote, RequestPacket::new_put_final(HeaderSet::new()));
        send_packet(&mut exec, &mut remote, RequestPacket::new_abort(HeaderSet::new()));
        let _ = exec.run_until_stalled(&mut server).expect_pending("server active");
        assert!(sender.is_closed());
        expect_response(
            &mut exec,
            &mut remote,
            |packet| {
                assert_eq!(*packet.code(), ResponseCode::Ok);
                assert!(packet.headers().is_empty());
            },
            OpCode::Abort,
        );
        expect_stream_pending(&mut exec, &mut remote);
        assert_eq!(app.request_count(), 1);
    }
}
