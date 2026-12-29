// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_channel::Channel;
use log::trace;

use crate::client::SrmOperation;
use crate::error::{Error, PacketError};
use crate::header::{Header, HeaderIdentifier, HeaderSet, SingleResponseMode, SrmpState};
use crate::operation::{OpCode, RequestPacket, ResponseCode, ResponsePacket};
use crate::transport::ObexTransport;

/// Represents an in-progress GET Operation.
///
/// Example Usage:
/// ```
/// let mut obex_client = ObexClient::new(..);
/// let mut get_operation = obex_client.get()?;
/// // Optionally make request for information about the payload.
/// let initial_headers: HeaderSet = ...;
/// let received_headers = get_operation.get_information(initial_headers).await?;
/// // Process `received_headers` and make a subsequent request for more information.
/// let additional_headers: HeaderSet = ...;
/// let additional_received_headers = get_operation.get_information(additional_headers).await?;
/// // Make the "final" request to get data.
/// let (body, response_headers) = get_operation.get_data(HeaderSet::new()).await?;
/// // Process `body` and `response_headers` - `get_operation` is consumed and the operation is
/// // assumed to be complete.
/// ```
#[must_use]
#[derive(Debug)]
pub struct GetOperation<'a, C> {
    /// The L2CAP or RFCOMM connection to the remote peer.
    transport: &'a mut ObexTransport<C>,
    /// The initial set of headers used in the GET operation. This is Some<T> when `is_started` is
    /// false, and None when `is_started` is true.
    headers: Option<HeaderSet>,
    /// Whether the operation is in-progress or not - one or more GET requests have been made.
    is_started: bool,
    /// The status of SRM for this operation. By default, SRM will be enabled if the transport
    /// supports it. However, it may be disabled if the peer requests to disable it.
    srm: SingleResponseMode,
    /// Tracks whether this client kept SRMP `Wait` (0x01) active in its previous outgoing GET /
    /// GET_FINAL request packet.
    local_srmp: SrmpState,
    /// Tracks whether the peer server requested a wait via SRMP `Wait` (0x01) in its previous
    /// `Continue` response packet.
    peer_srmp: SrmpState,
}

impl<'a, C: Channel> GetOperation<'a, C> {
    pub(crate) fn new(headers: HeaderSet, transport: &'a mut ObexTransport<C>) -> Self {
        let srm = transport.srm_supported().into();
        Self {
            transport,
            headers: Some(headers),
            is_started: false,
            srm,
            local_srmp: SrmpState::default(),
            peer_srmp: SrmpState::default(),
        }
    }

    fn set_started(&mut self) {
        let _ = self.headers.take().unwrap();
        self.is_started = true;
    }

    /// Merges `application_headers` with any initial headers (when not started), applies the SRM
    /// header when starting on an SRM-capable transport, and validates/computes the updated
    /// `local_srmp` state without mutating `self` on error.
    fn prepare_outgoing_headers(
        &self,
        op: OpCode,
        mut application_headers: HeaderSet,
    ) -> Result<(HeaderSet, SingleResponseMode, SrmpState), Error> {
        let mut next_srm = self.srm;
        if !self.is_started {
            if let Some(initial) = &self.headers {
                application_headers.try_append(initial.clone())?;
            }
            // Try to enable SRM since this is the first packet of the operation.
            next_srm = application_headers.try_add_srm(self.srm)?;
            trace!(operation:? = op; "Requesting SRM {next_srm:?}");
        }
        let mut next_local_srmp = self.local_srmp;
        next_local_srmp.update_for_send(op, next_srm, application_headers.srmp())?;
        Ok((application_headers, next_srm, next_local_srmp))
    }

    /// Processes the `response` to a GET request and returns the set of headers on success, Error
    /// otherwise.
    fn handle_get_response(response: ResponsePacket) -> Result<HeaderSet, Error> {
        response.expect_code(OpCode::Get, ResponseCode::Continue).map(Into::into)
    }

    /// Processes the `response` to a GETFINAL request and returns a flag indicating the
    /// terminal user data payload, responder headers, and the user data payload.
    fn handle_get_final_response(
        response: ResponsePacket,
    ) -> Result<(bool, HeaderSet, Vec<u8>), Error> {
        // If the response code is OK then this is the final packet of the GET request.
        if *response.code() == ResponseCode::Ok {
            let mut headers = HeaderSet::from(response);
            // OK responses may omit EndOfBody, but must not contain a Body header.
            if headers.contains_header(&HeaderIdentifier::Body) {
                return Err(
                    PacketError::data("unexpected body header in final GET response").into()
                );
            }
            let body = headers.remove_end_of_body().unwrap_or_default();
            return Ok((true, headers, body));
        }

        // Otherwise, a Continue means there are more packets left.
        let mut headers =
            response.expect_code(OpCode::GetFinal, ResponseCode::Continue).map(HeaderSet::from)?;
        // Continue responses may omit Body, but must not contain an EndOfBody header.
        if headers.contains_header(&HeaderIdentifier::EndOfBody) {
            return Err(PacketError::data(
                "unexpected end of body header in non-final GET response",
            )
            .into());
        }
        let body = headers.remove_body().unwrap_or_default();
        Ok((false, headers, body))
    }

    /// Merges informational headers from a response packet into `dst`.
    fn merge_response_headers(dst: &mut HeaderSet, mut src: HeaderSet) -> Result<(), Error> {
        // Strip per-packet SRM control headers; they are not informational and may vary across
        // packets.
        let _ = src.remove(&HeaderIdentifier::SingleResponseMode);
        let _ = src.remove(&HeaderIdentifier::SingleResponseModeParameters);
        // Concatenate ApplicationParameters TLVs split across multi-packet responses.
        if let Some(Header::ApplicationParameters(src_params)) =
            src.remove(&HeaderIdentifier::ApplicationParameters)
        {
            let merged = match dst.remove(&HeaderIdentifier::ApplicationParameters) {
                Some(Header::ApplicationParameters(mut dst_params)) => {
                    dst_params.append(src_params);
                    dst_params
                }
                _ => src_params,
            };
            dst.add(Header::ApplicationParameters(merged))?;
        }
        dst.try_append(src)
    }

    /// Request information about the payload.
    /// Returns the informational headers from the peer response on success, Error otherwise.
    ///
    /// Only one such request can be outstanding at a time. `headers` must be nonempty. If no
    /// additional information is needed, use `GetOperation::get_data` instead.
    ///
    /// When SRM is enabled, a response is awaited only on the initial request or while the peer
    /// keeps `SingleResponseModeParameters::Wait` active in consecutive `Continue` responses.
    /// Otherwise this method returns an empty `HeaderSet` immediately after sending the request.
    pub async fn get_information(&mut self, headers: HeaderSet) -> Result<HeaderSet, Error> {
        let (headers, next_srm, next_local_srmp) =
            self.prepare_outgoing_headers(OpCode::Get, headers)?;

        // For non-final requests, we expect at least one informational header to be sent.
        if headers.is_empty() {
            return Err(Error::operation(OpCode::Get, "missing headers"));
        }

        let is_first_request = !self.is_started;
        let expect_response = is_first_request
            || self.get_srm() != SingleResponseMode::Enable
            || self.peer_srmp.is_waiting();

        let request = RequestPacket::new_get(headers);
        trace!(request:?; "Making outgoing GET request");
        self.transport.send(request).await?;
        trace!("Successfully made GET request");
        self.srm = next_srm;
        self.local_srmp = next_local_srmp;
        if is_first_request {
            self.set_started();
        }

        let response_headers = if expect_response {
            let response = self.transport.receive_response(OpCode::Get).await?;
            let response_headers = Self::handle_get_response(response)?;
            if is_first_request {
                self.check_response_for_srm(&response_headers);
                if self.srm != SingleResponseMode::Enable {
                    self.local_srmp.mark_inactive();
                }
            }
            self.peer_srmp.update_from_peer(self.srm, response_headers.srmp());
            response_headers
        } else {
            HeaderSet::new()
        };
        Ok(response_headers)
    }

    /// Request the user data payload from the remote OBEX server.
    /// Returns the byte payload and any informational response headers on success, Error otherwise.
    ///
    /// If `headers` includes `SingleResponseModeParameters::Wait` while SRM is enabled (and SRMP
    /// was not omitted in a preceding `get_information` call), the client pauses after receiving
    /// the first non-final response packet and sends a subsequent empty `GET_FINAL` request to
    /// clear the local wait. While the peer server continues to include
    /// `SingleResponseModeParameters::Wait` in consecutive `Continue` responses under SRM, the
    /// client keeps sending empty `GET_FINAL` requests until the server omits it and resumes
    /// streaming.
    ///
    /// The GET operation is considered complete after this.
    pub async fn get_data(mut self, headers: HeaderSet) -> Result<(Vec<u8>, HeaderSet), Error> {
        let (headers, next_srm, next_local_srmp) =
            self.prepare_outgoing_headers(OpCode::GetFinal, headers)?;
        self.srm = next_srm;
        self.local_srmp = next_local_srmp;

        let mut request = RequestPacket::new_get_final(headers);
        let mut first_request = true;
        let mut body = vec![];
        let mut all_headers = HeaderSet::new();
        loop {
            // Always send the initial `GetFinal` request. Send subsequent `GetFinal` requests when
            // SRM is disabled or when either side paused SRM via SRMP `Wait`.
            if first_request
                || self.srm != SingleResponseMode::Enable
                || self.local_srmp.is_waiting()
                || self.peer_srmp.is_waiting()
            {
                trace!(request:?; "Making outgoing GET final request");
                self.transport.send(request.clone()).await?;
                trace!("Successfully made GET final request");
                if !first_request {
                    // Subsequent auto-generated GetFinal packets omit SRMP Wait so the server
                    // resumes streaming remaining response packets under SRM.
                    self.local_srmp.mark_inactive();
                }
                // All subsequent GetFinal requests will not contain any headers.
                request = RequestPacket::new_get_final(HeaderSet::new());
                first_request = false;
            }
            let response = self.transport.receive_response(OpCode::GetFinal).await?;
            let (final_packet, response_headers, mut response_body) =
                Self::handle_get_final_response(response)?;

            // Check to see if peer wants SRM for this single-packet request.
            if !self.is_started {
                self.check_response_for_srm(&response_headers);
                if self.srm != SingleResponseMode::Enable {
                    self.local_srmp.mark_inactive();
                }
                self.set_started();
            }
            self.peer_srmp.update_from_peer(self.srm, response_headers.srmp());

            Self::merge_response_headers(&mut all_headers, response_headers)?;
            body.append(&mut response_body);

            if final_packet {
                trace!("Found terminal GET final packet");
                break;
            }
        }
        Ok((body, all_headers))
    }

    /// Request to terminate a multi-packet GET request early.
    /// Returns the informational headers from the peer response on success, Error otherwise.
    /// If Error is returned, there are no guarantees about the synchronization between the local
    /// OBEX client and remote OBEX server.
    pub async fn terminate(self, headers: HeaderSet) -> Result<HeaderSet, Error> {
        let opcode = OpCode::Abort;
        if !self.is_started {
            return Err(Error::operation(opcode, "can't abort when not started"));
        }

        let request = RequestPacket::new_abort(headers);
        trace!(request:?; "Making outgoing {opcode:?} request");
        self.transport.send(request).await?;
        trace!("Successfully made {opcode:?} request");
        let response = self.transport.receive_response(opcode).await?;
        response.expect_code(opcode, ResponseCode::Ok).map(Into::into)
    }
}

impl<C> SrmOperation for GetOperation<'_, C> {
    const OPERATION_TYPE: OpCode = OpCode::Get;

    fn get_srm(&self) -> SingleResponseMode {
        self.srm
    }

    fn set_srm(&mut self, mode: SingleResponseMode) {
        self.srm = mode;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_channel_test_support::Transport;
    use test_case::test_case;

    use assert_matches::assert_matches;
    use async_test_helpers::expect_stream_pending;
    use async_utils::PollExt;
    use fuchsia_async as fasync;
    use fuchsia_bluetooth::types::Channel;
    use futures::SinkExt;
    use std::pin::pin;

    use crate::header::SingleResponseModeParameters;
    use crate::transport::test_utils::{
        expect_code, expect_request, expect_request_and_reply, new_transport, reply,
    };

    fn setup_get_operation<C: bt_channel::Channel>(
        transport: &mut ObexTransport<C>,
        initial: HeaderSet,
    ) -> GetOperation<'_, C> {
        GetOperation::new(initial, transport)
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn get_operation(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) = new_transport(transport, /* srm_supported */ false);
        let mut operation = setup_get_operation(&mut transport, HeaderSet::new());
        assert!(!operation.is_started);

        // The initial GET request should succeed and return the set of Headers specified by the
        // peer.
        {
            let info_headers = HeaderSet::from_header(Header::name("text"));
            let info_fut = operation.get_information(info_headers);
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for peer response");
            let response_headers = HeaderSet::from_header(Header::name("bar"));
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers);
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Get);
                let headers = HeaderSet::from(request);
                assert!(headers.contains_header(&HeaderIdentifier::Name));
            };
            expect_request_and_reply(&mut exec, &mut remote, expectation, response);
            let received_headers = exec
                .run_until_stalled(&mut info_fut)
                .expect("response received")
                .expect("valid response");
            assert!(received_headers.contains_header(&HeaderIdentifier::Name));
        }
        assert!(operation.is_started);

        // A subsequent request for more information should return the set of additional Headers
        // specified by the peer.
        {
            let info_headers = HeaderSet::from_header(Header::Type("file".into()));
            let info_fut = operation.get_information(info_headers);
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for peer response");
            let response_headers = HeaderSet::from_header(Header::Description("big file".into()));
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers);
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let received_headers = exec
                .run_until_stalled(&mut info_fut)
                .expect("response received")
                .expect("valid response");
            assert!(received_headers.contains_header(&HeaderIdentifier::Description));
        }

        // The multi-packet user payload should be returned at the end of the operation. Because
        // the operation is taken by value, it is considered complete after this step and resources
        // are freed.
        let data_fut = operation.get_data(HeaderSet::new());
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for peer response");
        let response_headers1 = HeaderSet::from_header(Header::Body(vec![1, 2, 3]));
        let response1 = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers1);
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut)
            .expect_pending("waiting for additional peer responses");
        // The OK response code indicates the last user data packet.
        let response_headers2 = HeaderSet::from_header(Header::EndOfBody(vec![4, 5, 6]));
        let response2 = ResponsePacket::new_no_data(ResponseCode::Ok, response_headers2);
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response2);
        // All user data packets are received and the concatenated data object is returned.
        let (user_data, response_headers) = exec
            .run_until_stalled(&mut data_fut)
            .expect("received all responses")
            .expect("valid user data");
        assert_eq!(user_data, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(response_headers, HeaderSet::new());
    }

    #[fuchsia::test]
    fn get_operation_terminate_success() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let initial = HeaderSet::from_header(Header::name("foo"));
        let mut operation = setup_get_operation(&mut transport, initial);

        // Start the GET operation.
        operation.set_started();

        // Terminating early is OK. It should consume the operation and be considered complete.
        let headers = HeaderSet::from_header(Header::name("terminated"));
        let terminate_fut = operation.terminate(headers);
        let mut terminate_fut = pin!(terminate_fut);
        let _ =
            exec.run_until_stalled(&mut terminate_fut).expect_pending("waiting for peer response");
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new());
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Abort), response);
    }

    #[fuchsia::test]
    fn get_operation_srm() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_get_operation(&mut transport, HeaderSet::new());

        // Making the initial GET request should automatically try to include SRM. Peer responds
        // positively to SRM, so it is enabled hereafter.
        {
            let info_headers = HeaderSet::from_header(Header::name("foo"));
            let info_fut = operation.get_information(info_headers);
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for peer response");
            let response_headers = HeaderSet::from_headers(vec![
                Header::name("bar"),
                SingleResponseMode::Enable.into(),
            ])
            .unwrap();
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers);
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Get);
                let headers = HeaderSet::from(request);
                assert!(headers.contains_header(&HeaderIdentifier::Name));
                assert!(headers.contains_header(&HeaderIdentifier::SingleResponseMode));
            };
            expect_request_and_reply(&mut exec, &mut remote, expectation, response);
            let _received_headers = exec
                .run_until_stalled(&mut info_fut)
                .expect("response received")
                .expect("valid response");
        }
        assert!(operation.is_started);
        assert_eq!(operation.srm, SingleResponseMode::Enable);

        // A subsequent request with additional headers should resolve immediately as SRM is
        // enabled.
        // Any peer response headers will only be returned after the GetFinal request.
        {
            let info_headers = HeaderSet::from_header(Header::Type("file".into()));
            let info_fut = operation.get_information(info_headers);
            let mut info_fut = pin!(info_fut);
            let received_headers = exec
                .run_until_stalled(&mut info_fut)
                .expect("ready without peer response")
                .expect("successful request");
            assert_eq!(received_headers, HeaderSet::new());
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Get);
                let headers = HeaderSet::from(request);
                assert!(headers.contains_header(&HeaderIdentifier::Type));
                assert!(!headers.contains_header(&HeaderIdentifier::SingleResponseMode));
            };
            expect_request(&mut exec, &mut remote, expectation);
        }

        // The 3-packet user payload should be returned at the end of the operation. Because
        // SRM is enabled, only one GetFinal request is issued.
        let data_fut = operation.get_data(HeaderSet::new());
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for peer response");
        let response_headers1 = HeaderSet::from_header(Header::Body(vec![1, 2, 3]));
        let response1 = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers1);
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut)
            .expect_pending("waiting for additional peer responses");
        // The peer will keep sending responses until the user payload has been completely sent.
        let response_headers2 = HeaderSet::from_header(Header::Body(vec![4, 5, 6]));
        let response2 = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers2);
        expect_stream_pending(&mut exec, &mut remote);
        reply(&mut exec, &mut remote, response2);
        // Final user data packet.
        let response_headers3 = HeaderSet::from_header(Header::EndOfBody(vec![7, 8, 9]));
        let response3 = ResponsePacket::new_no_data(ResponseCode::Ok, response_headers3);
        expect_stream_pending(&mut exec, &mut remote);
        reply(&mut exec, &mut remote, response3);
        // All user data packets are received and the concatenated data object is returned.
        let (user_data, response_headers) = exec
            .run_until_stalled(&mut data_fut)
            .expect("received all responses")
            .expect("valid user data");
        assert_eq!(user_data, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(response_headers, HeaderSet::new());
    }

    #[fuchsia::test]
    fn client_disable_srm_mid_get_is_ignored() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = GetOperation::new(HeaderSet::new(), &mut transport);
        // Bypass start and enable SRM.
        operation.set_started();
        assert_eq!(operation.srm, SingleResponseMode::Enable);

        // A subsequent request with additional headers disabling SRM should not result in SRM
        // being disabled.
        {
            let info_headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
            let info_fut = operation.get_information(info_headers);
            let mut info_fut = pin!(info_fut);
            let received_headers = exec
                .run_until_stalled(&mut info_fut)
                .expect("ready without peer response")
                .expect("successful request");
            assert_eq!(received_headers, HeaderSet::new());
            expect_request(&mut exec, &mut remote, expect_code(OpCode::Get));
        }
        assert_eq!(operation.srm, SingleResponseMode::Enable);
    }

    #[fuchsia::test]
    fn get_operation_information_error() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let initial = HeaderSet::from_header(Header::name("foo"));
        let mut operation = setup_get_operation(&mut transport, initial);

        // Set started.
        operation.set_started();

        // Trying to get additional information without providing any headers is an Error.
        let get_info_fut = operation.get_information(HeaderSet::new());
        let mut get_info_fut = pin!(get_info_fut);
        let get_info_result =
            exec.run_until_stalled(&mut get_info_fut).expect("resolves with error");
        assert_matches!(get_info_result, Err(Error::OperationError { .. }));
    }

    #[fuchsia::test]
    fn get_operation_data_before_start_is_ok() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let initial = HeaderSet::from_header(Header::name("foo"));
        let operation = setup_get_operation(&mut transport, initial);

        // Trying to get the user data directly is OK.
        let get_data_fut = operation.get_data(HeaderSet::new());
        let mut get_data_fut = pin!(get_data_fut);
        exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for peer response");
        let response_headers = HeaderSet::from_header(Header::EndOfBody(vec![1, 2, 3]));
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, response_headers);
        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            let headers = HeaderSet::from(request);
            assert!(headers.contains_header(&HeaderIdentifier::Name));
        };
        expect_request_and_reply(&mut exec, &mut remote, expectation, response);
        let (user_data, response_headers) = exec
            .run_until_stalled(&mut get_data_fut)
            .expect("received all responses")
            .expect("valid user data");
        assert_eq!(user_data, vec![1, 2, 3]);
        assert_eq!(response_headers, HeaderSet::new());
    }

    #[fuchsia::test]
    fn get_operation_data_before_start_with_srm_is_ok() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        // Trying to get the user data directly is OK.
        let get_data_fut = operation.get_data(HeaderSet::new());
        let mut get_data_fut = pin!(get_data_fut);
        exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for peer response");
        let response_headers1 = HeaderSet::from_headers(vec![
            Header::Body(vec![1, 1]),
            Header::SingleResponseMode(SingleResponseMode::Enable.into()),
        ])
        .unwrap();
        let response1 = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers1);
        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            let headers = HeaderSet::from(request);
            assert!(headers.contains_header(&HeaderIdentifier::SingleResponseMode));
        };
        expect_request_and_reply(&mut exec, &mut remote, expectation, response1);
        exec.run_until_stalled(&mut get_data_fut)
            .expect_pending("waiting for additional peer responses");

        // The peer will keep sending responses until the user payload has been completely sent.
        let response_headers2 = HeaderSet::from_header(Header::Body(vec![2, 2]));
        let response2 = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers2);
        expect_stream_pending(&mut exec, &mut remote);
        reply(&mut exec, &mut remote, response2);

        // Final user data packet.
        let response_headers3 = HeaderSet::from_header(Header::EndOfBody(vec![3, 3]));
        let response3 = ResponsePacket::new_no_data(ResponseCode::Ok, response_headers3);
        expect_stream_pending(&mut exec, &mut remote);
        reply(&mut exec, &mut remote, response3);
        // All user data packets are received and the concatenated data object is returned.
        let (user_data, response_headers) = exec
            .run_until_stalled(&mut get_data_fut)
            .expect("received all responses")
            .expect("valid user data");
        assert_eq!(user_data, vec![1, 1, 2, 2, 3, 3]);
        assert_eq!(response_headers, HeaderSet::new());
    }

    #[fuchsia::test]
    fn get_operation_data_peer_disconnect_is_error() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let initial = HeaderSet::from_header(Header::name("foo"));
        let mut operation = setup_get_operation(&mut transport, initial);
        // Bypass initial SRM setup by marking this operation as started.
        operation.set_started();

        // Before the client can get the user data, the peer disconnects.
        drop(remote);
        let get_data_fut = operation.get_data(HeaderSet::new());
        let mut get_data_fut = pin!(get_data_fut);
        let get_data_result =
            exec.run_until_stalled(&mut get_data_fut).expect("resolves with error");
        assert_matches!(get_data_result, Err(Error::IOError(_)));
    }

    #[fuchsia::test]
    async fn get_operation_terminate_before_start_error() {
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let initial = HeaderSet::from_header(Header::name("bar"));
        let operation = setup_get_operation(&mut transport, initial);

        // The GET operation is not in progress yet so trying to terminate will fail.
        let terminate_result = operation.terminate(HeaderSet::new()).await;
        assert_matches!(terminate_result, Err(Error::OperationError { .. }));
    }

    #[fuchsia::test]
    fn handle_get_response_success() {
        let headers = HeaderSet::from_header(Header::name("foo"));
        let response = ResponsePacket::new_no_data(ResponseCode::Continue, headers.clone());
        let result =
            GetOperation::<Channel>::handle_get_response(response).expect("valid response");
        assert_eq!(result, headers);
    }

    #[fuchsia::test]
    fn handle_get_response_error() {
        let headers = HeaderSet::from_header(Header::name("foo"));
        // Expect the Continue, not Ok.
        let response1 = ResponsePacket::new_no_data(ResponseCode::Ok, headers.clone());
        assert_matches!(
            GetOperation::<Channel>::handle_get_response(response1),
            Err(Error::PeerRejected { .. })
        );

        // Expect the Continue, not anything else.
        let response1 = ResponsePacket::new_no_data(ResponseCode::NotFound, headers);
        assert_matches!(
            GetOperation::<Channel>::handle_get_response(response1),
            Err(Error::PeerRejected { .. })
        );
    }

    #[fuchsia::test]
    fn handle_get_final_response_success() {
        let headers = HeaderSet::from_header(Header::EndOfBody(vec![1, 2]));
        let response1 = ResponsePacket::new_no_data(ResponseCode::Ok, headers);
        let result1 =
            GetOperation::<Channel>::handle_get_final_response(response1).expect("valid response");
        assert_eq!(result1, (true, HeaderSet::new(), vec![1, 2]));

        let headers = HeaderSet::from_header(Header::Body(vec![1, 3, 5]));
        let response2 = ResponsePacket::new_no_data(ResponseCode::Continue, headers);
        let result2 =
            GetOperation::<Channel>::handle_get_final_response(response2).expect("valid response");
        assert_eq!(result2, (false, HeaderSet::new(), vec![1, 3, 5]));

        // Final Ok without EndOfBody is valid (e.g. MaxListCount = 0) and preserves headers.
        let app_params = Header::ApplicationParameters(vec![(0x12, vec![0x00, 0x05])].into());
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(app_params.clone()),
        );
        let result3 =
            GetOperation::<Channel>::handle_get_final_response(response3).expect("valid response");
        assert_eq!(result3, (true, HeaderSet::from_header(app_params.clone()), vec![]));

        // Non-final Continue without Body is valid (e.g. headers-only intermediate response) and
        // preserves headers.
        let response4 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(app_params.clone()),
        );
        let result4 =
            GetOperation::<Channel>::handle_get_final_response(response4).expect("valid response");
        assert_eq!(result4, (false, HeaderSet::from_header(app_params), vec![]));
    }

    #[fuchsia::test]
    fn get_final_response_error() {
        // A non-success error code is an Error.
        let headers = HeaderSet::from_header(Header::EndOfBody(vec![1, 2]));
        let response1 = ResponsePacket::new_no_data(ResponseCode::Forbidden, headers);
        assert_matches!(
            GetOperation::<Channel>::handle_get_final_response(response1),
            Err(Error::PeerRejected { .. })
        );

        // Final Ok with Body instead of EndOfBody is an Error.
        let headers2 = HeaderSet::from_header(Header::Body(vec![1, 2]));
        let response2 = ResponsePacket::new_no_data(ResponseCode::Ok, headers2);
        assert_matches!(
            GetOperation::<Channel>::handle_get_final_response(response2),
            Err(Error::Packet(PacketError::Data(_)))
        );

        // Non-final Continue with EndOfBody instead of Body is an Error.
        let headers3 = HeaderSet::from_header(Header::EndOfBody(vec![1, 2]));
        let response3 = ResponsePacket::new_no_data(ResponseCode::Continue, headers3);
        assert_matches!(
            GetOperation::<Channel>::handle_get_final_response(response3),
            Err(Error::Packet(PacketError::Data(_)))
        );
    }
    #[fuchsia::test]
    fn get_data_ignores_invalid_srm_header_and_disables_srm() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let get_data_fut = operation.get_data(HeaderSet::new());
        let mut get_data_fut = pin!(get_data_fut);
        exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response 1");

        expect_request(&mut exec, &mut remote, expect_code(OpCode::GetFinal));
        // Continue (0x90) carrying invalid SRM (0x97 0x02) and Body [1, 2].
        let raw_response = vec![0x90, 0x00, 0x0a, 0x97, 0x02, 0x48, 0x00, 0x05, 0x01, 0x02];
        let mut send_fut = remote.send(raw_response);
        exec.run_until_stalled(&mut send_fut).expect("sent").expect("send ok");
        exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response 2");

        // Invalid SRM is ignored, so SRM is treated as disabled and client sends another GetFinal.
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![3, 4])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response2);

        let (user_data, response_headers) =
            exec.run_until_stalled(&mut get_data_fut).expect("complete").expect("valid response");
        assert_eq!(user_data, vec![1, 2, 3, 4]);
        assert_eq!(response_headers, HeaderSet::new());
    }

    #[fuchsia::test]
    fn get_data_returns_app_params_empty_body_and_merges_multipart_app_params() {
        // Single-packet empty-body GET Ok (e.g., MaxListCount = 0).
        {
            let mut exec = fasync::TestExecutor::new();
            let (mut transport, mut remote) =
                new_transport(Transport::Socket, /* srm_supported */ false);
            let operation = setup_get_operation(&mut transport, HeaderSet::new());

            let get_data_fut = operation.get_data(HeaderSet::new());
            let mut get_data_fut = pin!(get_data_fut);
            exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response");

            let app_params = Header::ApplicationParameters(vec![(0x11, vec![0x00, 0x04])].into());
            let response = ResponsePacket::new_no_data(
                ResponseCode::Ok,
                HeaderSet::from_header(app_params.clone()),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::GetFinal),
                response,
            );

            let (user_data, response_headers) = exec
                .run_until_stalled(&mut get_data_fut)
                .expect("complete")
                .expect("valid response");
            assert!(user_data.is_empty());
            assert_eq!(response_headers, HeaderSet::from_header(app_params));
        }

        // Multi-packet GET with ApplicationParameters split across packets.
        {
            let mut exec = fasync::TestExecutor::new();
            let (mut transport, mut remote) =
                new_transport(Transport::Socket, /* srm_supported */ false);
            let operation = setup_get_operation(&mut transport, HeaderSet::new());

            let get_data_fut = operation.get_data(HeaderSet::new());
            let mut get_data_fut = pin!(get_data_fut);
            exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response 1");

            let response1 = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_headers(vec![
                    Header::ApplicationParameters(vec![(0x0d, vec![1])].into()),
                    Header::Body(vec![10, 20]),
                ])
                .unwrap(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::GetFinal),
                response1,
            );
            exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response 2");

            let response2 = ResponsePacket::new_no_data(
                ResponseCode::Ok,
                HeaderSet::from_headers(vec![
                    Header::ApplicationParameters(vec![(0x12, vec![0x00, 0x02])].into()),
                    Header::EndOfBody(vec![30, 40]),
                ])
                .unwrap(),
            );
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expect_code(OpCode::GetFinal),
                response2,
            );

            let (user_data, response_headers) = exec
                .run_until_stalled(&mut get_data_fut)
                .expect("complete")
                .expect("valid response");
            assert_eq!(user_data, vec![10, 20, 30, 40]);
            assert_eq!(
                response_headers,
                HeaderSet::from_header(Header::ApplicationParameters(
                    vec![(0x0d, vec![1]), (0x12, vec![0x00, 0x02])].into()
                ))
            );
        }
    }

    #[fuchsia::test]
    fn get_data_srm_ignores_unexpected_srm_on_subsequent_packet() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let get_data_fut = operation.get_data(HeaderSet::new());
        let mut get_data_fut = pin!(get_data_fut);
        exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response 1");

        // Packet 1: SRM=Enable, Body.
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                Header::Body(vec![1, 2]),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response 2");

        // Packet 2: Unexpected SRM=Disable must be ignored instead of triggering AlreadyExists.
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Disable.into(),
                Header::Body(vec![3, 4]),
            ])
            .unwrap(),
        );
        expect_stream_pending(&mut exec, &mut remote);
        reply(&mut exec, &mut remote, response2);
        exec.run_until_stalled(&mut get_data_fut).expect_pending("waiting for response 3");

        // Packet 3: SRM streaming completes normally.
        expect_stream_pending(&mut exec, &mut remote);
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![5, 6])),
        );
        reply(&mut exec, &mut remote, response3);

        let (user_data, response_headers) =
            exec.run_until_stalled(&mut get_data_fut).expect("complete").expect("valid response");
        assert_eq!(user_data, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(response_headers, HeaderSet::new());
    }

    #[fuchsia::test]
    fn handle_get_final_response_bodyless_continue_is_ok() {
        let srm_headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        let response1 = ResponsePacket::new_no_data(ResponseCode::Continue, srm_headers.clone());
        let result1 =
            GetOperation::<Channel>::handle_get_final_response(response1).expect("valid response");
        assert_eq!(result1, (false, srm_headers, vec![]));

        let srmp_headers = HeaderSet::from_headers(vec![
            SingleResponseMode::Enable.into(),
            SingleResponseModeParameters::Wait.into(),
        ])
        .unwrap();
        let response2 = ResponsePacket::new_no_data(ResponseCode::Continue, srmp_headers.clone());
        let result2 =
            GetOperation::<Channel>::handle_get_final_response(response2).expect("valid response");
        assert_eq!(result2, (false, srmp_headers, vec![]));

        // Non-body informational header-only Continue (e.g., server packet when Body won't fit).
        let info_headers = HeaderSet::from_header(Header::Description("metadata".into()));
        let response3 = ResponsePacket::new_no_data(ResponseCode::Continue, info_headers.clone());
        let result3 =
            GetOperation::<Channel>::handle_get_final_response(response3).expect("valid response");
        assert_eq!(result3, (false, info_headers, vec![]));

        // Bare Continue (no headers) is accepted unconditionally per OBEX 1.5 Sections 2.1, 3.4.4.
        let response4 = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
        let result4 =
            GetOperation::<Channel>::handle_get_final_response(response4).expect("valid response");
        assert_eq!(result4, (false, HeaderSet::new(), vec![]));

        // Unsupported SRMP-only Continue is accepted; unrecognized/unsupported SRMP is ignored.
        let unsupported_headers =
            HeaderSet::from_header(SingleResponseModeParameters::Unsupported(0x00).into());
        let response5 =
            ResponsePacket::new_no_data(ResponseCode::Continue, unsupported_headers.clone());
        let result5 =
            GetOperation::<Channel>::handle_get_final_response(response5).expect("valid response");
        assert_eq!(result5, (false, unsupported_headers, vec![]));
    }

    #[fuchsia::test]
    fn get_data_clears_peer_srmp_wait_with_bodyless_continue() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let data_fut = operation.get_data(HeaderSet::new());
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");

        // Server starts with Continue(SRM=Enable, SRMP=Wait) (no Body).
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                SingleResponseModeParameters::Wait.into(),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        // Because the server paused SRM with SRMP Wait, the client sends an empty GET_FINAL.
        // Server clears wait with a bare Continue(empty HeaderSet).
        let expect_empty_get_final = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            assert!(request.headers().is_empty());
        };
        let response2 = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
        expect_request_and_reply(&mut exec, &mut remote, expect_empty_get_final, response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 3");

        // Wait is cleared so the server streams the terminal EndOfBody payload without another
        // GET_FINAL.
        expect_stream_pending(&mut exec, &mut remote);
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![9, 8, 7])),
        );
        reply(&mut exec, &mut remote, response3);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![9, 8, 7]);
    }

    #[fuchsia::test]
    fn get_data_clears_peer_srmp_wait_with_unsupported_srmp_and_resumes_srm() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let data_fut = operation.get_data(HeaderSet::new());
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");

        // Server starts with Continue(SRM=Enable, SRMP=Wait).
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                SingleResponseModeParameters::Wait.into(),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        // Client sends empty GET_FINAL while server is waiting. Server replies
        // Continue(SRMP=Unsupported(0x00)), which is accepted and transitions peer_srmp from
        // Waiting -> Inactive.
        let expect_empty_get_final = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            assert!(request.headers().is_empty());
        };
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(SingleResponseModeParameters::Unsupported(0x00).into()),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_empty_get_final, response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 3");

        // SRM resumes without another GET_FINAL, and a bare Continue while peer_srmp is Inactive
        // is still accepted.
        expect_stream_pending(&mut exec, &mut remote);
        let response3 = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
        reply(&mut exec, &mut remote, response3);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 4");

        expect_stream_pending(&mut exec, &mut remote);
        let response4 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![4, 5])),
        );
        reply(&mut exec, &mut remote, response4);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![4, 5]);
    }

    #[fuchsia::test]
    fn get_data_peer_srmp_consecutive_waits_then_streams() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let data_fut = operation.get_data(HeaderSet::new());
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");

        // Initial GET_FINAL requests SRM; server enables SRM and pauses with SRMP Wait.
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                SingleResponseModeParameters::Wait.into(),
                Header::Body(vec![1, 2]),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        // Client sends empty GET_FINAL; server keeps SRM paused with a second consecutive SRMP
        // Wait.
        let expect_empty_get_final = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            assert!(request.headers().is_empty());
        };
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseModeParameters::Wait.into(),
                Header::Body(vec![3, 4]),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_empty_get_final, response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 3");

        // Client sends another empty GET_FINAL; server omits SRMP to resume SRM streaming.
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![5, 6])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_empty_get_final, response3);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for streamed Continue");

        // Server streams remaining packets without further GET_FINAL requests.
        expect_stream_pending(&mut exec, &mut remote);
        let response4 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![7, 8])),
        );
        reply(&mut exec, &mut remote, response4);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for streamed Ok");

        expect_stream_pending(&mut exec, &mut remote);
        let response5 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![9, 10])),
        );
        reply(&mut exec, &mut remote, response5);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    }

    #[fuchsia::test]
    fn get_data_peer_srmp_wait_outlasts_local_srmp_wait() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        // Client initiates GET_FINAL with SRMP Wait; server also responds with SRMP Wait.
        let data_fut =
            operation.get_data(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");

        let expect_initial = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            assert_eq!(
                request.headers().get(&HeaderIdentifier::SingleResponseMode),
                Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
            );
            assert_eq!(request.headers().srmp(), Some(SingleResponseModeParameters::Wait));
        };
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                SingleResponseModeParameters::Wait.into(),
                Header::Body(vec![1, 2]),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_initial, response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        // Client clears local wait with an empty GET_FINAL, while server repeats SRMP Wait.
        let expect_empty_get_final = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            assert!(request.headers().is_empty());
        };
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseModeParameters::Wait.into(),
                Header::Body(vec![3, 4]),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_empty_get_final, response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 3");

        // Local wait is now Inactive, but server wait is still active so the client must send
        // another empty GET_FINAL. Server omits SRMP to resume streaming.
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![5, 6])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_empty_get_final, response3);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for streamed Ok");

        expect_stream_pending(&mut exec, &mut remote);
        let response4 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![7, 8])),
        );
        reply(&mut exec, &mut remote, response4);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[fuchsia::test]
    fn get_data_bare_continue_declines_srm() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let data_fut = operation.get_data(HeaderSet::new());
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");

        // Server declines SRM by returning a bare Continue (omitting SRM and Body headers).
        let response1 = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        // With SRM disabled, the client sends GET_FINAL for each remaining packet.
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![1, 2])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 3");

        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![3, 4])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response3);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![1, 2, 3, 4]);
    }

    #[fuchsia::test]
    fn get_information_peer_srmp_consecutive_waits_then_clears() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_get_operation(&mut transport, HeaderSet::new());

        // Initial GET request with SRM enabled; server responds Continue(SRM=Enable, SRMP=Wait).
        {
            let info_fut = operation.get_information(HeaderSet::from_header(Header::name("a")));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for initial response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_headers(vec![
                    SingleResponseMode::Enable.into(),
                    SingleResponseModeParameters::Wait.into(),
                    Header::Description("setup1".into()),
                ])
                .unwrap(),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let received = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
            assert_eq!(received.srmp(), Some(SingleResponseModeParameters::Wait));
            assert!(received.contains_header(&HeaderIdentifier::Description));
        }
        assert!(operation.peer_srmp.is_waiting());

        // Second GET awaits a Continue response; server keeps waiting with another SRMP=Wait.
        {
            let info_fut =
                operation.get_information(HeaderSet::from_header(Header::Type("foo".into())));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for 2nd response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_header(SingleResponseModeParameters::Wait.into()),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let received = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
            assert_eq!(received.srmp(), Some(SingleResponseModeParameters::Wait));
        }
        assert!(operation.peer_srmp.is_waiting());

        // Third GET awaits a Continue response; server omits SRMP to end the wait.
        {
            let info_fut = operation.get_information(HeaderSet::from_header(Header::Count(1)));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for 3rd response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_header(Header::Length(100)),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let received = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
            assert!(received.contains_header(&HeaderIdentifier::Length));
        }
        assert_eq!(operation.peer_srmp, SrmpState::Inactive);

        // Fourth GET proceeds unacknowledged (no response awaited).
        {
            let info_fut = operation.get_information(HeaderSet::from_header(Header::Length(5)));
            let mut info_fut = pin!(info_fut);
            let received = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
            assert_eq!(received, HeaderSet::new());
            expect_request(&mut exec, &mut remote, expect_code(OpCode::Get));
        }
    }

    #[test_case(0x00 ; "additional_request")]
    #[test_case(0x02 ; "additional_request_wait")]
    #[test_case(0xff ; "reserved")]
    #[fuchsia::test]
    fn get_information_unsupported_peer_srmp_is_ignored(raw_srmp: u8) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_get_operation(&mut transport, HeaderSet::new());

        {
            let info_fut = operation.get_information(HeaderSet::from_header(Header::name("a")));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_headers(vec![
                    SingleResponseMode::Enable.into(),
                    SingleResponseModeParameters::Unsupported(raw_srmp).into(),
                ])
                .unwrap(),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let _ = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
        }
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        assert_eq!(operation.peer_srmp, SrmpState::Inactive);

        // Subsequent request does not wait for a response.
        {
            let info_fut =
                operation.get_information(HeaderSet::from_header(Header::Type("foo".into())));
            let mut info_fut = pin!(info_fut);
            let received = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
            assert_eq!(received, HeaderSet::new());
            expect_request(&mut exec, &mut remote, expect_code(OpCode::Get));
        }
    }

    #[fuchsia::test]
    fn get_data_first_packet_with_srmp_wait_and_body() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let headers = HeaderSet::from_header(SingleResponseModeParameters::Wait.into());
        let data_fut = operation.get_data(headers);
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for first response");

        // First GET_FINAL carries both SRM Enable and SRMP Wait.
        let expectation1 = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            let headers = HeaderSet::from(request);
            assert_eq!(
                headers.get(&HeaderIdentifier::SingleResponseMode),
                Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
            );
            assert_eq!(headers.srmp(), Some(SingleResponseModeParameters::Wait));
        };
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                Header::Body(vec![1, 2]),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expectation1, response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for second response");

        // Because the first GET_FINAL carried SRMP Wait, the client sends one empty GET_FINAL
        // (without SRMP) to release the server wait.
        let expectation2 = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            let headers = HeaderSet::from(request);
            assert!(headers.is_empty());
        };
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![3, 4])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expectation2, response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for streamed Ok response");

        // No further GET_FINAL should be sent; the server streams the terminal response.
        expect_stream_pending(&mut exec, &mut remote);
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![5, 6])),
        );
        reply(&mut exec, &mut remote, response3);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![1, 2, 3, 4, 5, 6]);
    }

    #[fuchsia::test]
    fn get_data_first_packet_with_srmp_wait_and_srm_only_continue() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let data_fut =
            operation.get_data(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for negotiation response");

        // Server responds with an SRM-only negotiation Continue (no Body header).
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(SingleResponseMode::Enable.into()),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting after SRM negotiation");

        // Client sends one empty GET_FINAL to clear SRMP Wait.
        let expectation2 = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::GetFinal);
            assert!(request.headers().is_empty());
        };
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![10, 20])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expectation2, response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for EndOfBody");

        expect_stream_pending(&mut exec, &mut remote);
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![30, 40])),
        );
        reply(&mut exec, &mut remote, response3);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![10, 20, 30, 40]);
    }

    #[fuchsia::test]
    fn get_data_first_packet_with_srmp_wait_single_ok_response() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let data_fut =
            operation.get_data(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response");

        let response = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                Header::EndOfBody(vec![7, 8, 9]),
            ])
            .unwrap(),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![7, 8, 9]);
        // No extra GET_FINAL request was sent.
        expect_stream_pending(&mut exec, &mut remote);
    }

    #[fuchsia::test]
    fn get_information_consecutive_local_srmp_wait_into_get_data() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_get_operation(&mut transport, HeaderSet::new());

        // First GET carries only SRMP Wait (and auto-added SRM Enable).
        // Server also responds with SRMP Wait (simultaneous client+server wait).
        {
            let info_fut = operation
                .get_information(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for first response");
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Get);
                assert!(request.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
                assert_eq!(request.headers().srmp(), Some(SingleResponseModeParameters::Wait));
            };
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_headers(vec![
                    SingleResponseMode::Enable.into(),
                    SingleResponseModeParameters::Wait.into(),
                ])
                .unwrap(),
            );
            expect_request_and_reply(&mut exec, &mut remote, expectation, response);
            let _ = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
        }
        assert!(operation.local_srmp.is_waiting());
        assert!(operation.peer_srmp.is_waiting());

        // Second GET repeats SRMP Wait; peer responds without SRMP Wait, clearing peer wait.
        {
            let info_fut = operation
                .get_information(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting for peer response");
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let _ = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
        }
        assert!(operation.local_srmp.is_waiting());
        assert!(!operation.peer_srmp.is_waiting());

        // get_data repeats SRMP Wait, so it must send a second empty GET_FINAL after response 1.
        let data_fut =
            operation.get_data(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![1])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![2])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 3");

        expect_stream_pending(&mut exec, &mut remote);
        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![3])),
        );
        reply(&mut exec, &mut remote, response3);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![1, 2, 3]);
    }

    #[fuchsia::test]
    fn get_information_srmp_wait_then_get_data_omits_srmp() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_get_operation(&mut transport, HeaderSet::new());

        // First GET carries SRMP Wait.
        {
            let info_fut = operation
                .get_information(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_header(SingleResponseMode::Enable.into()),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let _ = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
        }
        assert!(operation.local_srmp.is_waiting());

        // get_data omits SRMP Wait, so only ONE GET_FINAL packet should be sent.
        let data_fut = operation.get_data(HeaderSet::new());
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![1, 2])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        expect_stream_pending(&mut exec, &mut remote);
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![3, 4])),
        );
        reply(&mut exec, &mut remote, response2);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![1, 2, 3, 4]);
    }

    #[fuchsia::test]
    fn get_data_srmp_wait_when_peer_disables_srm() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_get_operation(&mut transport, HeaderSet::new());

        let data_fut =
            operation.get_data(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
        let mut data_fut = pin!(data_fut);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 1");

        // Peer rejects SRM (Continue with SRM=Disable, no Body).
        let response1 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(SingleResponseMode::Disable.into()),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response1);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 2");

        // With SRM disabled, client must request every remaining packet with GET_FINAL.
        let response2 = ResponsePacket::new_no_data(
            ResponseCode::Continue,
            HeaderSet::from_header(Header::Body(vec![1, 2])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response2);
        exec.run_until_stalled(&mut data_fut).expect_pending("waiting for response 3");

        let response3 = ResponsePacket::new_no_data(
            ResponseCode::Ok,
            HeaderSet::from_header(Header::EndOfBody(vec![3, 4])),
        );
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::GetFinal), response3);
        let (data, _) = exec.run_until_stalled(&mut data_fut).expect("ready").expect("ok");
        assert_eq!(data, vec![1, 2, 3, 4]);
    }

    #[fuchsia::test]
    fn get_operation_late_srmp_is_error() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_get_operation(&mut transport, HeaderSet::new());

        // First GET omits SRMP.
        {
            let info_fut = operation.get_information(HeaderSet::from_header(Header::name("foo")));
            let mut info_fut = pin!(info_fut);
            exec.run_until_stalled(&mut info_fut).expect_pending("waiting");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_header(SingleResponseMode::Enable.into()),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Get), response);
            let _ = exec.run_until_stalled(&mut info_fut).expect("ready").expect("ok");
        }
        assert_eq!(operation.local_srmp, SrmpState::Inactive);

        // Sending SRMP Wait on subsequent GET is rejected.
        {
            let info_fut = operation
                .get_information(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
            let mut info_fut = pin!(info_fut);
            let result = exec.run_until_stalled(&mut info_fut).expect("immediate error");
            assert_matches!(result, Err(Error::OperationError { operation: OpCode::Get, .. }));
        }

        // Sending SRMP Wait on GET_FINAL after omitting it is also rejected.
        let data_fut =
            operation.get_data(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()));
        let mut data_fut = pin!(data_fut);
        let result = exec.run_until_stalled(&mut data_fut).expect("immediate error");
        assert_matches!(result, Err(Error::OperationError { operation: OpCode::GetFinal, .. }));
    }

    #[fuchsia::test]
    async fn get_operation_srmp_validation_errors_preserve_state() {
        // RFCOMM transport does not support SRM -> SRMP Wait rejected with SrmNotSupported.
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let initial = HeaderSet::from_header(Header::name("keep_me"));
        let mut operation = setup_get_operation(&mut transport, initial.clone());
        let res = operation
            .get_information(HeaderSet::from_header(SingleResponseModeParameters::Wait.into()))
            .await;
        assert_matches!(res, Err(Error::SrmNotSupported));
        assert!(!operation.is_started);
        assert_eq!(operation.headers, Some(initial));
        assert_eq!(operation.local_srmp, SrmpState::Initial);

        // L2CAP with SRM explicitly disabled + SRMP Wait -> rejected without mutating state.
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let initial = HeaderSet::from_header(Header::name("keep_me"));
        let mut operation = setup_get_operation(&mut transport, initial.clone());
        let headers = HeaderSet::from_headers(vec![
            SingleResponseMode::Disable.into(),
            SingleResponseModeParameters::Wait.into(),
        ])
        .unwrap();
        assert_matches!(operation.get_information(headers).await, Err(Error::SrmNotSupported));
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        assert_eq!(operation.headers, Some(initial.clone()));
        assert_eq!(operation.local_srmp, SrmpState::Initial);

        // Unsupported outgoing SRMP values are rejected with OperationError.
        for raw in [0x00, 0x02, 0xff] {
            let headers =
                HeaderSet::from_header(SingleResponseModeParameters::Unsupported(raw).into());
            assert_matches!(
                operation.get_information(headers).await,
                Err(Error::OperationError { operation: OpCode::Get, .. })
            );
            assert_eq!(operation.headers, Some(initial.clone()));
            assert_eq!(operation.local_srmp, SrmpState::Initial);
        }
    }
}
