// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_bluetooth::types::Channel;
use futures::SinkExt;
use log::{trace, warn};

pub use crate::client::get::GetOperation;
pub use crate::client::put::PutOperation;
use crate::error::Error;
use crate::header::{
    ConnectionIdentifier, Header, HeaderIdentifier, HeaderSet, SingleResponseMode,
};
use crate::operation::{
    MIN_MAX_PACKET_SIZE, OpCode, RequestPacket, ResponseCode, ResponsePacket, SetPathFlags,
};
pub use crate::transport::TransportType;
use crate::transport::{ObexTransport, max_packet_size_from_transport};

/// Implements the OBEX PUT operation.
mod put;

/// Implements the OBEX GET operation.
mod get;

/// An interface for the Single Response Mode (SRM) feature for an OBEX client operation.
pub(crate) trait SrmOperation {
    const OPERATION_TYPE: OpCode;

    /// Returns the current SRM mode.
    fn get_srm(&self) -> SingleResponseMode;

    /// Sets SRM to the provided `mode`.
    fn set_srm(&mut self, mode: SingleResponseMode);

    /// Attempts to enable SRM for the operation by updating the provided `headers` with the SRM
    /// header.
    /// Returns Error if `headers` couldn't be updated with SRM, Ok otherwise.
    fn try_enable_srm(&mut self, headers: &mut HeaderSet) -> Result<(), Error> {
        let requested_srm = headers.try_add_srm(self.get_srm())?;
        self.set_srm(requested_srm);
        trace!(operation:? = Self::OPERATION_TYPE; "Requesting SRM {requested_srm:?}");
        Ok(())
    }

    /// Checks the provided response `headers` for the SRM flag and updates the local SRM state
    /// for the operation.
    fn check_response_for_srm(&mut self, headers: &HeaderSet) {
        let srm_response = match headers.get(&HeaderIdentifier::SingleResponseMode) {
            Some(Header::SingleResponseMode(SingleResponseMode::Unsupported(raw))) => {
                warn!(
                    operation:? = Self::OPERATION_TYPE,
                    srm = raw;
                    "Ignoring unsupported SingleResponseMode header value"
                );
                SingleResponseMode::Disable
            }
            Some(Header::SingleResponseMode(srm)) => *srm,
            _ => {
                // No SRM indication from peer defaults to disabled.
                trace!(operation:? = Self::OPERATION_TYPE; "Response doesn't contain SRM header");
                SingleResponseMode::Disable
            }
        };

        trace!(current_status:? = self.get_srm(), operation:? = Self::OPERATION_TYPE; "Peer responded with {srm_response:?}");
        match (srm_response, self.get_srm()) {
            (SingleResponseMode::Enable, SingleResponseMode::Disable) => {
                warn!("SRM stays disabled");
            }
            (SingleResponseMode::Disable, SingleResponseMode::Enable) => {
                trace!("SRM is disabled");
                self.set_srm(SingleResponseMode::Disable);
            }
            _ => {} // Otherwise, both sides agree on the SRM status.
        }
        trace!(status:? = self.get_srm(), operation:? = Self::OPERATION_TYPE; "SRM status");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
enum ConnectionStatus {
    /// The transport is created but the CONNECT operation has not been completed.
    #[default]
    Initialized,
    /// The CONNECT operation has been completed and the transport is considered connected.
    /// `id` contains the optional identifier for this connection. This is configured during the
    /// CONNECT operation and is a unique value assigned by the remote OBEX server.
    Connected { id: Option<ConnectionIdentifier> },
}

impl ConnectionStatus {
    #[cfg(test)]
    fn connected_no_id() -> Self {
        Self::Connected { id: None }
    }
}

/// The Client role for an OBEX session.
/// Provides an interface for connecting to a remote OBEX server and initiating the operations
/// specified in OBEX 1.5.
#[derive(Debug)]
pub struct ObexClient {
    /// Whether the CONNECT operation has completed.
    connected: ConnectionStatus,
    /// Maximum inbound OBEX packet size in bytes advertised in CONNECT (OBEX v1.5 §3.4.1.4).
    max_rx_packet_size: u16,
    /// Maximum outbound OBEX packet size in bytes. Initialized from the transport and
    /// negotiated with the peer during CONNECT.
    max_tx_packet_size: u16,
    /// The underlying RFCOMM or L2CAP transport for this OBEX session.
    transport: ObexTransport,
}

impl ObexClient {
    pub fn new(channel: Channel, type_: TransportType) -> Self {
        let max_rx_packet_size = max_packet_size_from_transport(channel.max_tx_size());
        let max_tx_packet_size = u16::try_from(channel.max_tx_size()).unwrap_or(u16::MAX);
        let transport = ObexTransport::new(channel, type_);
        Self {
            connected: ConnectionStatus::default(),
            max_rx_packet_size,
            max_tx_packet_size,
            transport,
        }
    }

    pub fn is_transport_connected(&self) -> bool {
        !self.transport.is_closed()
    }

    fn set_connection_status(&mut self, status: ConnectionStatus) {
        self.connected = status;
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.connected, ConnectionStatus::Connected { .. })
    }

    pub fn connection_id(&self) -> Option<ConnectionIdentifier> {
        match self.connected {
            ConnectionStatus::Connected { id } => id,
            _ => None,
        }
    }

    fn set_max_tx_packet_size(&mut self, peer_max_rx_packet_size: u16) {
        self.max_tx_packet_size = std::cmp::min(self.max_tx_packet_size, peer_max_rx_packet_size);
        trace!(peer_max_rx_packet_size; "Max TX packet size set to {}", self.max_tx_packet_size);
    }

    /// Returns the max outbound OBEX packet size in bytes, bounded after CONNECT by both the
    /// local transport TX cap and the peer's advertised RX limit (OBEX v1.5 Section 3.4.1.3).
    pub fn max_tx_packet_size(&self) -> u16 {
        self.max_tx_packet_size
    }

    fn handle_connect_response(
        &mut self,
        response: ResponsePacket,
        is_directed: bool,
    ) -> Result<HeaderSet, Error> {
        let request = OpCode::Connect;
        let response = response.expect_code(request, ResponseCode::Ok)?;

        // Expect the 4 bytes of additional data. We negotiate the max packet length based on what
        // the peer requests. See OBEX 1.5 Section 3.4.1.
        if response.data().len() != request.response_data_length() {
            return Err(Error::response(request, "Invalid CONNECT data"));
        }
        let peer_max_rx_packet_size = u16::from_be_bytes(response.data()[2..4].try_into().unwrap());
        if usize::from(peer_max_rx_packet_size) < MIN_MAX_PACKET_SIZE {
            return Err(Error::response(request, "peer max packet size below minimum"));
        }

        // Check to see if the response headers contain a Connection Identifier. If so, this should
        // be included in all subsequent operations. Directed connections (those specifying a
        // Target header) require a ConnectionId in the CONNECT response per OBEX 1.5
        // Section 2.2.11.
        let headers: HeaderSet = response.into();
        let id = match headers.get(&HeaderIdentifier::ConnectionId) {
            Some(Header::ConnectionId(id)) => {
                trace!(id:? = id; "Found Connection Identifier in CONNECT response");
                Some(*id)
            }
            _ if is_directed => {
                return Err(Error::response(
                    request,
                    "missing ConnectionId in directed CONNECT response",
                ));
            }
            _ => None,
        };
        self.set_max_tx_packet_size(peer_max_rx_packet_size);
        self.set_connection_status(ConnectionStatus::Connected { id });
        Ok(headers)
    }

    /// Initiates a CONNECT request to the remote peer.
    /// Returns the Headers associated with the response on success.
    /// Returns Error if the CONNECT operation could not be completed.
    pub async fn connect(&mut self, headers: HeaderSet) -> Result<HeaderSet, Error> {
        if self.is_connected() {
            return Err(Error::operation(OpCode::Connect, "already connected"));
        }

        let is_directed = headers.contains_header(&HeaderIdentifier::Target);
        let request = RequestPacket::new_connect(self.max_rx_packet_size, headers);
        self.transport.send(request).await?;
        trace!("Successfully made CONNECT request");
        let response = self.transport.receive_response(OpCode::Connect).await?;

        let response_headers = self.handle_connect_response(response, is_directed)?;
        Ok(response_headers)
    }

    /// Initiates a DISCONNECT request to the remote peer.
    /// Returns the Headers associated with the response on success.
    /// Returns Error if the DISCONNECT operation couldn't be completed or was rejected by the peer.
    /// The OBEX Session with the peer is considered terminated, regardless.
    pub async fn disconnect(mut self, mut headers: HeaderSet) -> Result<HeaderSet, Error> {
        let opcode = OpCode::Disconnect;
        if !self.is_connected() {
            return Err(Error::operation(opcode, "session not connected"));
        }
        headers.try_add_connection_id(&self.connection_id())?;
        let request = RequestPacket::new_disconnect(headers);
        trace!("Making outgoing DISCONNECT request: {request:?}");
        self.transport.send(request).await?;
        trace!("Successfully made DISCONNECT request");
        let response = self.transport.receive_response(opcode).await?;
        response.expect_code(opcode, ResponseCode::Ok).map(Into::into)
    }

    /// Initializes a GET Operation to retrieve data from the remote OBEX Server.
    /// Returns a `GetOperation` on success, Error if the new operation couldn't be started.
    pub fn get(&mut self) -> Result<GetOperation<'_>, Error> {
        // A GET can only be initiated after the OBEX session is connected.
        if !self.is_connected() {
            return Err(Error::operation(OpCode::Get, "session not connected"));
        }

        let mut headers = HeaderSet::new();
        headers.try_add_connection_id(&self.connection_id())?;

        Ok(GetOperation::new(headers, &mut self.transport))
    }

    /// Initializes a PUT Operation to write data to the remote OBEX Server.
    /// Returns a `PutOperation` on success, Error if the new operation couldn't be started.
    pub fn put(&mut self) -> Result<PutOperation<'_>, Error> {
        // A PUT can only be initiated after the OBEX session is connected.
        if !self.is_connected() {
            return Err(Error::operation(OpCode::Put, "session not connected"));
        }

        let mut headers = HeaderSet::new();
        headers.try_add_connection_id(&self.connection_id())?;

        Ok(PutOperation::new(headers, &mut self.transport))
    }

    /// Initializes a SETPATH Operation to set the current folder on the remote OBEX Server.
    /// Returns the Headers associated with the response on success.
    /// Returns `Error::NotImplemented` if the remote server does not support SETPATH.
    /// Returns Error for all other errors.
    pub async fn set_path(
        &mut self,
        flags: SetPathFlags,
        mut headers: HeaderSet,
    ) -> Result<HeaderSet, Error> {
        let opcode = OpCode::SetPath;
        // A SETPATH can only be initiated after the OBEX session is connected.
        if !self.is_connected() {
            return Err(Error::operation(opcode, "session not connected"));
        }
        headers.try_add_connection_id(&self.connection_id())?;
        let request = RequestPacket::new_set_path(flags, headers)?;
        trace!("Making outgoing SETPATH request: {request:?}");
        self.transport.send(request).await?;
        trace!("Successfully made SETPATH request");
        let response = self.transport.receive_response(opcode).await?;

        // Per OBEX Section 3.4.6, the server may respond with BadRequest or Forbidden if it does
        // not support the operation.
        if *response.code() == ResponseCode::BadRequest
            || *response.code() == ResponseCode::Forbidden
        {
            return Err(Error::not_implemented(opcode));
        }
        response.expect_code(opcode, ResponseCode::Ok).map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_channel_test_support::{
        Transport, create_test_channels, create_test_channels_with_max_tx,
    };
    use test_case::test_case;

    use assert_matches::assert_matches;
    use async_utils::PollExt;
    use fuchsia_async as fasync;
    use std::pin::pin;

    use crate::transport::test_utils::{expect_code, expect_request_and_reply};

    #[fuchsia::test]
    fn max_packet_size_calculation() {
        // Value in [255, 65535] should be kept.
        let transport_max = 1000;
        assert_eq!(max_packet_size_from_transport(transport_max), 1000);

        // Lower bound should be enforced.
        let transport_max_small = 40;
        assert_eq!(max_packet_size_from_transport(transport_max_small), 255);

        // Upper bound should be enforced.
        let transport_max_large = 700000;
        assert_eq!(max_packet_size_from_transport(transport_max_large), u16::MAX);
    }

    /// Returns a new ObexClient and the remote end of the transport.
    /// If `connected` is set, returns an ObexClient in the connected state, indicating the
    /// completion of the OBEX CONNECT procedure.
    fn new_obex_client(connected: ConnectionStatus, transport: Transport) -> (ObexClient, Channel) {
        let (local, remote) = create_test_channels(transport);
        let mut client = ObexClient::new(local, TransportType::Rfcomm);
        client.set_connection_status(connected);
        (client, remote)
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn client_connect_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut client, mut remote) = new_obex_client(ConnectionStatus::default(), transport);

        assert!(!client.is_connected());
        assert_eq!(client.max_tx_packet_size(), Channel::DEFAULT_MAX_TX as u16);
        assert_eq!(client.connection_id(), None);

        {
            let connect_fut = client.connect(HeaderSet::new());
            let mut connect_fut = pin!(connect_fut);
            exec.run_until_stalled(&mut connect_fut).expect_pending("waiting for response");

            // Expect the Connect request on the remote and reply positively.
            let response_headers =
                HeaderSet::from_headers(vec![Header::ConnectionId(ConnectionIdentifier(1))])
                    .unwrap();
            let response = ResponsePacket::new(
                ResponseCode::Ok,
                vec![0x10, 0x00, 0xff, 0xff], // Version = 1.0, Flags = 0, Max packet = 0xffff
                response_headers.clone(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::Connect),
                response,
            );

            let connect_result = exec
                .run_until_stalled(&mut connect_fut)
                .expect("received response")
                .expect("response is ok");
            assert_eq!(connect_result, response_headers);
        }

        // Should be connected with the outbound max packet size capped by the local transport's
        // TX SDU size when the peer advertises a larger limit (0xffff).
        assert!(client.is_connected());
        assert_eq!(client.max_tx_packet_size(), Channel::DEFAULT_MAX_TX as u16);
        assert_eq!(client.connection_id(), Some(ConnectionIdentifier(1)));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn client_connect_small_transport_caps_tx_and_advertises_min_rx(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (local, mut remote) = create_test_channels_with_max_tx(transport, 127);
        let mut client = ObexClient::new(local, TransportType::Rfcomm);

        assert_eq!(client.max_tx_packet_size(), 127);

        {
            let connect_fut = client.connect(HeaderSet::new());
            let mut connect_fut = pin!(connect_fut);
            exec.run_until_stalled(&mut connect_fut).expect_pending("waiting for response");

            let response = ResponsePacket::new(
                ResponseCode::Ok,
                vec![0x10, 0x00, 0xff, 0xff],
                HeaderSet::new(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                |request: RequestPacket| {
                    assert_eq!(*request.code(), OpCode::Connect);
                    let advertised_rx =
                        u16::from_be_bytes(request.data()[2..4].try_into().unwrap());
                    assert_eq!(advertised_rx, MIN_MAX_PACKET_SIZE as u16);
                },
                response,
            );

            let _ = exec
                .run_until_stalled(&mut connect_fut)
                .expect("received response")
                .expect("response is ok");
        }

        assert!(client.is_connected());
        assert_eq!(client.max_tx_packet_size(), 127);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn client_connect_peer_max_packet_size_below_minimum_is_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut client, mut remote) = new_obex_client(ConnectionStatus::default(), transport);
        let initial_max = client.max_tx_packet_size();

        {
            let connect_fut = client.connect(HeaderSet::new());
            let mut connect_fut = pin!(connect_fut);
            exec.run_until_stalled(&mut connect_fut).expect_pending("waiting for response");

            // Per OBEX 1.5 Section 3.4.1.4, max packet size must be >= 255.
            let response = ResponsePacket::new(
                ResponseCode::Ok,
                vec![0x10, 0x00, 0x00, 0xfe], // Max packet = 254
                HeaderSet::new(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::Connect),
                response,
            );

            let connect_result = exec.run_until_stalled(&mut connect_fut).expect("finished");
            assert_matches!(
                connect_result,
                Err(Error::PeerResponse { operation: OpCode::Connect, .. })
            );
        }

        assert!(!client.is_connected());
        assert_eq!(client.connection_id(), None);
        assert_eq!(client.max_tx_packet_size(), initial_max);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn client_connect_peer_max_packet_size_at_minimum_is_ok(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut client, mut remote) = new_obex_client(ConnectionStatus::default(), transport);

        {
            let connect_fut = client.connect(HeaderSet::new());
            let mut connect_fut = pin!(connect_fut);
            exec.run_until_stalled(&mut connect_fut).expect_pending("waiting for response");

            // Per OBEX 1.5 Section 3.4.1.4, 255 is the minimum valid max packet size.
            let response = ResponsePacket::new(
                ResponseCode::Ok,
                vec![0x10, 0x00, 0x00, 0xff], // Max packet = 255
                HeaderSet::new(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::Connect),
                response,
            );

            let _ = exec
                .run_until_stalled(&mut connect_fut)
                .expect("received response")
                .expect("response is ok");
        }

        assert!(client.is_connected());
        assert_eq!(client.max_tx_packet_size(), MIN_MAX_PACKET_SIZE as u16);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn client_connect_undirected_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut client, mut remote) = new_obex_client(ConnectionStatus::default(), transport);

        assert!(!client.is_connected());
        assert_eq!(client.connection_id(), None);

        {
            let connect_fut = client.connect(HeaderSet::new());
            let mut connect_fut = pin!(connect_fut);
            exec.run_until_stalled(&mut connect_fut).expect_pending("waiting for response");

            // Reply positively with no ConnectionId header (valid for undirected CONNECT).
            let response_headers = HeaderSet::from_header(Header::Description("ok".into()));
            let response = ResponsePacket::new(
                ResponseCode::Ok,
                vec![0x10, 0x00, 0x02, 0x00], // Version = 1.0, Flags = 0, Max packet = 512
                response_headers.clone(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::Connect),
                response,
            );

            let connect_result = exec
                .run_until_stalled(&mut connect_fut)
                .expect("received response")
                .expect("response is ok");
            assert_eq!(connect_result, response_headers);
        }

        // Should be connected without a ConnectionId and able to start subsequent operations.
        assert!(client.is_connected());
        assert_eq!(client.max_tx_packet_size(), 512);
        assert_eq!(client.connection_id(), None);
        let get_op = client.get().expect("can start get after undirected connect");
        drop(get_op);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn client_connect_directed_missing_connection_id_is_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut client, mut remote) = new_obex_client(ConnectionStatus::default(), transport);
        let initial_max = client.max_tx_packet_size();

        {
            let request_headers = HeaderSet::from_header(Header::Target(vec![0xbb, 0x58]));
            let connect_fut = client.connect(request_headers);
            let mut connect_fut = pin!(connect_fut);
            exec.run_until_stalled(&mut connect_fut).expect_pending("waiting for response");

            // Directed CONNECT response missing mandatory ConnectionId must fail.
            let response = ResponsePacket::new(
                ResponseCode::Ok,
                vec![0x10, 0x00, 0x02, 0x00],
                HeaderSet::new(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::Connect),
                response,
            );

            let connect_result = exec.run_until_stalled(&mut connect_fut).expect("finished");
            assert_matches!(
                connect_result,
                Err(Error::PeerResponse { operation: OpCode::Connect, .. })
            );
        }

        assert!(!client.is_connected());
        assert_eq!(client.connection_id(), None);
        assert_eq!(client.max_tx_packet_size(), initial_max);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    async fn multiple_connect_is_error(transport: Transport) {
        let (mut client, _remote) = new_obex_client(ConnectionStatus::connected_no_id(), transport);

        // Trying to connect again is an Error since it can only be done once.
        let result = client.connect(HeaderSet::new()).await;
        assert_matches!(result, Err(Error::OperationError { .. }));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_before_connect_is_error(transport: Transport) {
        let _exec = fasync::TestExecutor::new();
        let (mut client, _remote) = new_obex_client(ConnectionStatus::default(), transport);

        let get_result = client.get();
        assert_matches!(get_result, Err(Error::OperationError { .. }));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn sequential_get_operations_is_ok(transport: Transport) {
        let _exec = fasync::TestExecutor::new();
        let (mut client, _remote) = new_obex_client(ConnectionStatus::connected_no_id(), transport);

        // Creating the first GET operation should succeed.
        let _get_operation1 = client.get().expect("can initialize first get");

        // After the first one "completes" (e.g. no longer held), it's okay to initiate a GET.
        drop(_get_operation1);
        let _get_operation2 = client.get().expect("can initialize second get");
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn disconnect_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (client, mut remote) = new_obex_client(ConnectionStatus::connected_no_id(), transport);

        let headers = HeaderSet::from_header(Header::Description("finished".into()));
        let disconnect_fut = client.disconnect(headers);
        let mut disconnect_fut = pin!(disconnect_fut);
        exec.run_until_stalled(&mut disconnect_fut).expect_pending("waiting for response");

        // Expect the Disconnect request on the remote. The typical response is a positive `Ok`.
        let response_headers = HeaderSet::from_header(Header::Description("accepted".into()));
        let response = ResponsePacket::new(ResponseCode::Ok, vec![], response_headers.clone());
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Disconnect), response);

        let disconnect_result = exec
            .run_until_stalled(&mut disconnect_fut)
            .expect("received response")
            .expect("response is ok");
        assert_eq!(disconnect_result, response_headers);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    async fn disconnect_before_connect_error(transport: Transport) {
        let (client, _remote) = new_obex_client(ConnectionStatus::default(), transport);

        let headers = HeaderSet::from_header(Header::Description("finished".into()));
        let disconnect_result = client.disconnect(headers).await;
        assert_matches!(disconnect_result, Err(Error::OperationError { .. }))
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn disconnect_error_response_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (client, mut remote) = new_obex_client(ConnectionStatus::connected_no_id(), transport);

        let disconnect_fut = client.disconnect(HeaderSet::new());
        let mut disconnect_fut = pin!(disconnect_fut);
        exec.run_until_stalled(&mut disconnect_fut).expect_pending("waiting for response");

        // Expect the Disconnect request on the remote. An Error response still results in
        // disconnection.
        let response_headers = HeaderSet::from_header(Header::Description("accepted".into()));
        let response = ResponsePacket::new(
            ResponseCode::InternalServerError,
            vec![],
            response_headers.clone(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Disconnect), response);

        let disconnect_result =
            exec.run_until_stalled(&mut disconnect_fut).expect("received response");
        assert_matches!(disconnect_result, Err(Error::PeerRejected { .. }));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn setpath_success(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut client, mut remote) =
            new_obex_client(ConnectionStatus::connected_no_id(), transport);

        let headers = HeaderSet::from_header(Header::name("myfolder"));
        let setpath_fut = client.set_path(SetPathFlags::empty(), headers);
        let mut setpath_fut = pin!(setpath_fut);
        exec.run_until_stalled(&mut setpath_fut).expect_pending("waiting for response");

        // Expect the SetPath request on the remote. The typical response is a positive `Ok`.
        let response_headers =
            HeaderSet::from_header(Header::Description("updated current folder".into()));
        let response = ResponsePacket::new(ResponseCode::Ok, vec![], response_headers.clone());
        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::SetPath);
            assert_eq!(request.data(), &[0, 0]);
        };
        expect_request_and_reply(&mut exec, &mut remote, expectation, response);

        let setpath_result = exec
            .run_until_stalled(&mut setpath_fut)
            .expect("received response")
            .expect("response is ok");
        assert_eq!(setpath_result, response_headers);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn setpath_error_response_is_error(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut client, mut remote) =
            new_obex_client(ConnectionStatus::connected_no_id(), transport);

        // Peer doesn't support SetPath.
        {
            let setpath_fut = client.set_path(SetPathFlags::BACKUP, HeaderSet::new());
            let mut setpath_fut = pin!(setpath_fut);
            exec.run_until_stalled(&mut setpath_fut).expect_pending("waiting for response");

            // Expect the SetPath request on the remote - peer doesn't support SetPath.
            let response_headers =
                HeaderSet::from_header(Header::Description("not implemented".into()));
            let response = ResponsePacket::new(ResponseCode::BadRequest, vec![], response_headers);
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::SetPath),
                response,
            );

            let setpath_result =
                exec.run_until_stalled(&mut setpath_fut).expect("received response");
            assert_matches!(setpath_result, Err(Error::NotImplemented { .. }));
        }

        // Peer rejects SetPath.
        let headers = HeaderSet::from_header(Header::name("file"));
        let setpath_fut = client.set_path(SetPathFlags::DONT_CREATE, headers);
        let mut setpath_fut = pin!(setpath_fut);
        exec.run_until_stalled(&mut setpath_fut).expect_pending("waiting for response");

        // Expect the SetPath request on the remote - peer responds with error.
        let response_headers =
            HeaderSet::from_header(Header::Description("not implemented".into()));
        let response =
            ResponsePacket::new(ResponseCode::InternalServerError, vec![], response_headers);
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::SetPath), response);

        let setpath_result = exec.run_until_stalled(&mut setpath_fut).expect("received response");
        assert_matches!(setpath_result, Err(Error::PeerRejected { .. }));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn is_transport_connected(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (client, remote) = new_obex_client(ConnectionStatus::default(), transport);
        assert!(client.is_transport_connected());

        drop(remote);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(!client.is_transport_connected());
    }

    #[fuchsia::test]
    fn client_and_operations_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<ObexClient>();
        assert_send::<GetOperation<'_>>();
        assert_send::<PutOperation<'_>>();
    }
}
