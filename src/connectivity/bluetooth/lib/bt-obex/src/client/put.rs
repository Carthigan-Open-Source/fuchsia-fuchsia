// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_channel::Channel;
use futures::SinkExt;
use log::trace;
use packet_encoding::Encodable;

use crate::client::SrmOperation;
use crate::error::Error;
use crate::header::{Header, HeaderIdentifier, HeaderSet, SingleResponseMode, SrmpState};
use crate::operation::{OpCode, RequestPacket, ResponseCode};
use crate::transport::ObexTransport;

/// Represents the status of the PUT operation.
#[derive(Debug)]
enum Status {
    /// First write call has not been completed yet.
    /// Holds the initial headers that need to be included in the
    /// first write call.
    NotStarted(HeaderSet),
    /// First write has been completed and the operation is ongoing.
    Started,
}

/// Represents an in-progress PUT Operation.
/// Defined in OBEX 1.5 Section 3.4.3. Both `write` and `write_final` automatically chunk payloads
/// within the negotiated max TX packet size.
///
/// Example Usage:
/// ```
/// let mut obex_client = ObexClient::new(..);
/// let mut put_operation = obex_client.put()?;
/// let user_data: Vec<u8> = vec![];
/// for user_data_chunk in user_data.chunks(50) {
///   let received_headers = put_operation.write(&user_data_chunk[..], HeaderSet::new()).await?;
/// }
/// // `PutOperation::write_final` must be called before it is dropped. An empty payload is OK,
/// // or `write_final` may be called directly with the full payload for a one-shot PUT.
/// let final_headers = put_operation.write_final(&[], HeaderSet::new()).await?;
/// // PUT operation is complete and `put_operation` is consumed.
/// ```
#[must_use]
#[derive(Debug)]
pub struct PutOperation<'a, C> {
    /// The L2CAP or RFCOMM connection to the remote peer.
    transport: &'a mut ObexTransport<C>,
    /// Status of the operation.
    status: Status,
    /// Maximum outbound OBEX packet size in bytes.
    max_tx_packet_size: u16,
    /// The status of SRM for this operation. By default, SRM will be enabled if the transport
    /// supports it. However, it may be disabled if the peer requests to disable it.
    srm: SingleResponseMode,
    /// Tracks whether the peer server requested a wait via SRMP `Wait` (0x01) in its previous
    /// `Continue` response.
    peer_srmp: SrmpState,
}

impl<'a, C: Channel> PutOperation<'a, C> {
    pub(crate) fn new(
        headers: HeaderSet,
        transport: &'a mut ObexTransport<C>,
        max_tx_packet_size: u16,
    ) -> Self {
        let srm = transport.srm_supported().into();
        Self {
            transport,
            status: Status::NotStarted(headers),
            max_tx_packet_size,
            srm,
            peer_srmp: SrmpState::default(),
        }
    }

    /// Returns true by checking whether the initial headers were taken
    /// out for the first put operation.
    fn is_started(&self) -> bool {
        match self.status {
            Status::NotStarted(_) => false,
            Status::Started => true,
        }
    }

    /// Sets the operation as started.
    fn set_started(&mut self) -> Result<(), Error> {
        match std::mem::replace(&mut self.status, Status::Started) {
            Status::NotStarted(_) => Ok(()),
            Status::Started => {
                Err(Error::other("Attempted to start a PUT operation that was already started"))
            }
        }
    }

    /// Validates and merges initial headers without mutating operation state, optionally
    /// computing and adding the initial SRM header.
    fn prepare_request_headers(
        &self,
        mut headers: HeaderSet,
        enable_srm: bool,
    ) -> Result<(HeaderSet, Option<SingleResponseMode>), Error> {
        Self::validate_headers(&headers)?;
        let mut requested_srm = None;
        if let Status::NotStarted(initial_headers) = &self.status {
            Self::validate_headers(initial_headers)?;
            if !initial_headers.is_empty() {
                let mut combined = initial_headers.clone();
                combined.try_append(headers)?;
                headers = combined;
            }
            if enable_srm {
                let srm = headers.try_add_srm(self.get_srm())?;
                trace!(operation:? = Self::OPERATION_TYPE; "Requesting SRM {srm:?}");
                requested_srm = Some(srm);
            }
        }
        Ok((headers, requested_srm))
    }

    /// Returns Error if the `headers` contain non-informational OBEX Headers or disallowed SRMP
    /// headers. Per GOEP v2.1.1 Section 4.6.2, SRMP headers shall not be sent in PUT requests.
    fn validate_headers(headers: &HeaderSet) -> Result<(), Error> {
        if headers.contains_header(&HeaderIdentifier::Body) {
            return Err(Error::operation(OpCode::Put, "info headers can't contain body"));
        }
        if headers.contains_header(&HeaderIdentifier::EndOfBody) {
            return Err(Error::operation(OpCode::Put, "info headers can't contain end of body"));
        }
        if headers.contains_header(&HeaderIdentifier::SingleResponseModeParameters) {
            return Err(Error::operation(OpCode::Put, "SRMP headers cannot be sent in PUT"));
        }
        Ok(())
    }

    /// Attempts to initiate a PUT operation with the `final_` bit set.
    /// Returns the peer response headers on success (empty when sent unacknowledged under active
    /// SRM), Error otherwise.
    async fn do_put(
        &mut self,
        final_: bool,
        headers: HeaderSet,
        requested_srm: Option<SingleResponseMode>,
    ) -> Result<HeaderSet, Error> {
        let is_first_request = !self.is_started();
        // Expect a response if this is the final PUT request, the initial packet (before SRM is
        // negotiated), SRM is disabled, or the peer requested a wait via SRMP `Wait` (0x01).
        let expect_response = final_
            || is_first_request
            || self.get_srm() != SingleResponseMode::Enable
            || self.peer_srmp.is_waiting();
        let (opcode, request, expected_response_code) = if final_ {
            (OpCode::PutFinal, RequestPacket::new_put_final(headers), ResponseCode::Ok)
        } else {
            (OpCode::Put, RequestPacket::new_put(headers), ResponseCode::Continue)
        };
        let max_tx_packet_size = usize::from(self.max_tx_packet_size);
        if request.encoded_len() > max_tx_packet_size {
            return Err(Error::packet_too_large(request.encoded_len(), max_tx_packet_size));
        }
        trace!("Making outgoing PUT request: {request:?}");
        self.transport.send(request).await?;
        trace!("Successfully made PUT request");
        if is_first_request {
            if let Some(srm) = requested_srm {
                self.set_srm(srm);
            }
            self.set_started()?;
        }
        if !expect_response {
            return Ok(HeaderSet::new());
        }
        let response = self.transport.receive_response(opcode).await?;
        let response_headers: HeaderSet =
            response.expect_code(opcode, expected_response_code).map(Into::into)?;
        if !final_ {
            if is_first_request {
                self.check_response_for_srm(&response_headers);
            }
            self.peer_srmp.update_from_peer(self.get_srm(), response_headers.srmp());
        }
        Ok(response_headers)
    }

    /// Writes `data` and `headers`, chunking across PUT packets within `max_tx_packet_size`.
    /// When `final_` is true, the last packet is sent as PUT_FINAL with an EndOfBody header.
    async fn write_chunked(
        &mut self,
        data: &[u8],
        headers: HeaderSet,
        final_: bool,
    ) -> Result<HeaderSet, Error> {
        let (mut headers, requested_srm) = self.prepare_request_headers(headers, true)?;

        let max_packet = usize::from(self.max_tx_packet_size);
        let packet_base = RequestPacket::MIN_PACKET_SIZE + headers.encoded_len();
        if packet_base > max_packet {
            return Err(Error::packet_too_large(packet_base, max_packet));
        }

        let remaining = max_packet - packet_base;
        if remaining >= Header::BODY_PREFIX_LENGTH_BYTES + data.len() {
            let body =
                if final_ { Header::EndOfBody(data.to_vec()) } else { Header::Body(data.to_vec()) };
            headers.add(body)?;
            return self.do_put(final_, headers, requested_srm).await;
        }

        if !final_ && data.is_empty() {
            return self.do_put(false, headers, requested_srm).await;
        }

        let max_chunk = max_packet
            .checked_sub(RequestPacket::MIN_PACKET_SIZE + Header::BODY_PREFIX_LENGTH_BYTES)
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                Error::packet_too_large(
                    RequestPacket::MIN_PACKET_SIZE + Header::BODY_PREFIX_LENGTH_BYTES + 1,
                    max_packet,
                )
            })?;

        let mut offset = if remaining <= Header::BODY_PREFIX_LENGTH_BYTES {
            let _ = self.do_put(false, headers, requested_srm).await?;
            0
        } else {
            let first_chunk_len = remaining - Header::BODY_PREFIX_LENGTH_BYTES;
            headers.add(Header::Body(data[..first_chunk_len].to_vec()))?;
            let _ = self.do_put(false, headers, requested_srm).await?;
            first_chunk_len
        };

        while data.len() - offset > max_chunk {
            let next = offset + max_chunk;
            let chunk_headers = HeaderSet::from_header(Header::Body(data[offset..next].to_vec()));
            let _ = self.do_put(false, chunk_headers, None).await?;
            offset = next;
        }

        let last_body = if final_ {
            Header::EndOfBody(data[offset..].to_vec())
        } else {
            Header::Body(data[offset..].to_vec())
        };
        self.do_put(final_, HeaderSet::from_header(last_body), None).await
    }

    /// Attempts to delete an object from the remote OBEX server specified by the provided
    /// `headers`.
    /// Returns the informational headers from the peer response on success, Error otherwise.
    pub async fn delete(mut self, headers: HeaderSet) -> Result<HeaderSet, Error> {
        let (headers, requested_srm) = self.prepare_request_headers(headers, false)?;
        // No Body or EndOfBody Headers are included in a delete request.
        // See OBEX 1.5 Section 3.4.3.6.
        self.do_put(true, headers, requested_srm).await
    }

    /// Attempts to write `data` and `headers` to the remote OBEX server, automatically chunking
    /// payloads exceeding the negotiated max TX packet size across non-final PUT packets.
    /// When split across multiple packets, headers from intermediate `Continue` responses are
    /// dropped and only the last packet's response headers are returned.
    /// When Single Response Mode (SRM) is enabled, intermediate non-final packets still await
    /// `Continue` responses while the peer keeps `SingleResponseModeParameters::Wait` active. Once
    /// cleared, non-final writes do not wait for a response and return an empty `HeaderSet`. Only
    /// the final write request (`Self::write_final`) awaits the terminal response afterwards.
    /// Returns `Error::PacketTooLarge` if `headers` (combined with any initial/SRM headers) exceed
    /// the negotiated max TX packet size or the max TX size cannot fit a chunk, and
    /// `Error::OperationError` if `headers` contain `Body`, `EndOfBody`, or
    /// `SingleResponseModeParameters`.
    pub async fn write(&mut self, data: &[u8], headers: HeaderSet) -> Result<HeaderSet, Error> {
        self.write_chunked(data, headers, false).await
    }

    /// Writes the final `data` and `headers` to the remote OBEX server, completing the PUT operation.
    /// May be called directly without prior `write` calls; payloads exceeding the negotiated max TX
    /// packet size are automatically split across non-final PUT packets and a trailing PUT_FINAL packet.
    /// When split across multiple packets, headers from intermediate `Continue` responses are
    /// dropped and only the final response's informational headers are returned on success.
    /// Returns `Error::PacketTooLarge` if `headers` (combined with any initial/SRM headers) exceed
    /// the negotiated max TX packet size or the max TX size cannot fit a chunk, and
    /// `Error::OperationError` if `headers` contain `Body`, `EndOfBody`, or
    /// `SingleResponseModeParameters`.
    /// This must be called before the `PutOperation` object is dropped.
    pub async fn write_final(
        mut self,
        data: &[u8],
        headers: HeaderSet,
    ) -> Result<HeaderSet, Error> {
        self.write_chunked(data, headers, true).await
    }

    /// Request to terminate a multi-packet PUT request early.
    /// Returns the informational headers from the peer response on success, Error otherwise.
    /// If Error is returned, there are no guarantees about the synchronization between the local
    /// OBEX client and remote OBEX server.
    pub async fn terminate(self, headers: HeaderSet) -> Result<HeaderSet, Error> {
        let opcode = OpCode::Abort;
        if !self.is_started() {
            return Err(Error::operation(opcode, "can't abort PUT that hasn't started"));
        }
        let request = RequestPacket::new_abort(headers);
        let max_tx_packet_size = usize::from(self.max_tx_packet_size);
        if request.encoded_len() > max_tx_packet_size {
            return Err(Error::packet_too_large(request.encoded_len(), max_tx_packet_size));
        }
        trace!(request:?; "Making outgoing {opcode:?} request");
        self.transport.send(request).await?;
        trace!("Successfully made {opcode:?} request");
        let response = self.transport.receive_response(opcode).await?;
        response.expect_code(opcode, ResponseCode::Ok).map(Into::into)
    }
}

impl<C> SrmOperation for PutOperation<'_, C> {
    const OPERATION_TYPE: OpCode = OpCode::Put;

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
    use fuchsia_bluetooth::types::Channel as FuchsiaChannel;
    use futures::StreamExt;
    use packet_encoding::Decodable;
    use std::pin::{Pin, pin};
    use std::task::Poll;

    use crate::header::{ConnectionIdentifier, SingleResponseModeParameters};
    use crate::operation::ResponsePacket;
    use crate::transport::test_utils::{
        expect_code, expect_request, expect_request_and_reply, new_transport, reply,
    };

    fn next_request(
        exec: &mut fasync::TestExecutor,
        remote: &mut FuchsiaChannel,
    ) -> Option<RequestPacket> {
        match exec.run_until_stalled(&mut remote.next()) {
            Poll::Ready(Some(Ok(bytes))) => {
                Some(RequestPacket::decode(&bytes[..]).expect("valid request packet"))
            }
            Poll::Ready(other) => panic!("unexpected remote stream item: {other:?}"),
            Poll::Pending => None,
        }
    }

    #[track_caller]
    fn drain_chunked_put_final(
        exec: &mut fasync::TestExecutor,
        remote: &mut FuchsiaChannel,
        put_fut: &mut Pin<&mut impl futures::Future<Output = Result<HeaderSet, Error>>>,
        max_packet_size: u16,
        srm_active: bool,
        ok_headers: HeaderSet,
    ) -> (usize, Vec<u8>, HeaderSet) {
        let mut put_packets = 0usize;
        let mut reassembled = Vec::new();
        let mut saw_final = false;
        loop {
            let poll = exec.run_until_stalled(put_fut);
            let mut made_progress = false;
            while let Some(packet) = next_request(exec, remote) {
                made_progress = true;
                assert!(packet.encoded_len() <= usize::from(max_packet_size));
                if !srm_active {
                    expect_stream_pending(exec, remote);
                }
                let code = *packet.code();
                let mut headers = HeaderSet::from(packet);
                match code {
                    OpCode::Put => {
                        put_packets += 1;
                        reassembled.extend(headers.remove_body().expect("Body on PUT"));
                        if !srm_active {
                            reply(
                                exec,
                                remote,
                                ResponsePacket::new_no_data(
                                    ResponseCode::Continue,
                                    HeaderSet::new(),
                                ),
                            );
                        }
                    }
                    OpCode::PutFinal => {
                        assert!(!saw_final, "received duplicate PUT_FINAL packet");
                        saw_final = true;
                        expect_stream_pending(exec, remote);
                        reassembled
                            .extend(headers.remove_end_of_body().expect("EndOfBody on PUT_FINAL"));
                        reply(
                            exec,
                            remote,
                            ResponsePacket::new_no_data(ResponseCode::Ok, ok_headers.clone()),
                        );
                    }
                    other => panic!("unexpected opcode {other:?}"),
                }
            }
            if let Poll::Ready(res) = poll {
                assert!(saw_final, "expected PUT_FINAL packet");
                return (put_packets, reassembled, res.expect("write_final ok"));
            }
            assert!(made_progress, "PUT future stalled without sending next packet");
        }
    }

    fn setup_put_operation<C: Channel>(
        transport: &mut ObexTransport<C>,
        initial_headers: Vec<Header>,
    ) -> PutOperation<'_, C> {
        setup_put_operation_with_max_size(
            transport,
            initial_headers,
            FuchsiaChannel::DEFAULT_MAX_TX as u16,
        )
    }

    fn setup_put_operation_with_max_size<C: Channel>(
        transport: &mut ObexTransport<C>,
        initial_headers: Vec<Header>,
        max_packet_size: u16,
    ) -> PutOperation<'_, C> {
        PutOperation::new(
            HeaderSet::from_headers(initial_headers).unwrap(),
            transport,
            max_packet_size,
        )
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn put_operation_single_chunk_is_ok(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) = new_transport(transport, /* srm_supported */ false);
        let operation = setup_put_operation(
            &mut transport,
            vec![Header::ConnectionId(0x1u32.try_into().unwrap())],
        );

        let payload = vec![5, 6, 7, 8, 9];
        let headers =
            HeaderSet::from_headers(vec![Header::Type("file".into()), Header::name("foobar.txt")])
                .unwrap();
        let put_fut = operation.write_final(&payload[..], headers);
        let mut put_fut = pin!(put_fut);
        let _ = exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new());
        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::PutFinal);
            let headers = HeaderSet::from(request);
            assert!(headers.contains_header(&HeaderIdentifier::ConnectionId));
            assert!(!headers.contains_header(&HeaderIdentifier::Body));
            assert!(headers.contains_headers(&vec![
                HeaderIdentifier::EndOfBody,
                HeaderIdentifier::Type,
                HeaderIdentifier::Name
            ]));
        };
        expect_request_and_reply(&mut exec, &mut remote, expectation, response);
        let _received_headers = exec
            .run_until_stalled(&mut put_fut)
            .expect("response received")
            .expect("valid response");
    }

    #[fuchsia::test]
    fn put_operation_multiple_chunks_is_ok() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        let payload: Vec<u8> = (1..100).collect();
        for chunk in payload.chunks(20) {
            let put_fut = operation.write(&chunk[..], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            let _ = exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Put);
                let headers = HeaderSet::from(request);
                assert!(headers.contains_header(&HeaderIdentifier::Body));
            };
            expect_request_and_reply(&mut exec, &mut remote, expectation, response);
            let _received_headers = exec
                .run_until_stalled(&mut put_fut)
                .expect("response received")
                .expect("valid response");
        }

        // Can send final response that is empty to complete the operation.
        let put_final_fut = operation.write_final(&[], HeaderSet::new());
        let mut put_final_fut = pin!(put_final_fut);
        let _ = exec.run_until_stalled(&mut put_final_fut).expect_pending("waiting for response");
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new());
        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::PutFinal);
            let headers = HeaderSet::from(request);
            assert!(headers.contains_header(&HeaderIdentifier::EndOfBody));
        };
        expect_request_and_reply(&mut exec, &mut remote, expectation, response);
        let _ = exec
            .run_until_stalled(&mut put_final_fut)
            .expect("response received")
            .expect("valid response");
    }

    #[fuchsia::test]
    fn put_operation_delete_is_ok() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let operation = setup_put_operation(&mut transport, vec![]);

        let headers = HeaderSet::from_headers(vec![
            Header::Description("deleting file".into()),
            Header::name("foobar.txt"),
        ])
        .unwrap();
        let put_fut = operation.delete(headers);
        let mut put_fut = pin!(put_fut);
        let _ = exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new());
        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::PutFinal);
            let headers = HeaderSet::from(request);
            assert!(!headers.contains_header(&HeaderIdentifier::Body));
            assert!(!headers.contains_header(&HeaderIdentifier::EndOfBody));
        };
        expect_request_and_reply(&mut exec, &mut remote, expectation, response);
        let _ = exec
            .run_until_stalled(&mut put_fut)
            .expect("response received")
            .expect("valid response");
    }

    #[fuchsia::test]
    fn put_operation_terminate_success() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        // Write the first chunk of data to "start" the operation.
        {
            let put_fut = operation.write(&[1, 2, 3, 4, 5], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            let _ = exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let _received_headers = exec
                .run_until_stalled(&mut put_fut)
                .expect("response received")
                .expect("valid response");
        }

        // Terminating early should be Ok - peer acknowledges.
        let terminate_fut = operation.terminate(HeaderSet::new());
        let mut terminate_fut = pin!(terminate_fut);
        let _ = exec.run_until_stalled(&mut terminate_fut).expect_pending("waiting for response");
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new());
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Abort), response);
        let _received_headers = exec
            .run_until_stalled(&mut terminate_fut)
            .expect("response received")
            .expect("valid response");
    }

    #[fuchsia::test]
    async fn put_with_body_header_is_error() {
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        let payload = vec![1, 2, 3];
        // The payload should only be included as an argument. All other headers must be
        // informational.
        let body_headers = HeaderSet::from_headers(vec![
            Header::Body(payload.clone()),
            Header::name("foobar.txt"),
        ])
        .unwrap();
        let result = operation.write(&payload[..], body_headers.clone()).await;
        assert_matches!(result, Err(Error::OperationError { .. }));

        // EndOfBody header is also an Error.
        let eob_headers = HeaderSet::from_headers(vec![
            Header::EndOfBody(payload.clone()),
            Header::name("foobar1.txt"),
        ])
        .unwrap();
        let result = operation.write(&payload[..], eob_headers.clone()).await;
        assert_matches!(result, Err(Error::OperationError { .. }));
    }

    #[fuchsia::test]
    async fn delete_with_body_header_is_error() {
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);

        let payload = vec![1, 2, 3];
        // Body shouldn't be included in delete.
        let operation = setup_put_operation(&mut transport, vec![]);
        let body_headers = HeaderSet::from_headers(vec![
            Header::Body(payload.clone()),
            Header::name("foobar.txt"),
        ])
        .unwrap();
        let result = operation.delete(body_headers).await;
        assert_matches!(result, Err(Error::OperationError { .. }));

        // EndOfBody shouldn't be included in delete.
        let operation = setup_put_operation(&mut transport, vec![]);
        let eob_headers = HeaderSet::from_headers(vec![
            Header::EndOfBody(payload.clone()),
            Header::name("foobar1.txt"),
        ])
        .unwrap();
        let result = operation.delete(eob_headers).await;
        assert_matches!(result, Err(Error::OperationError { .. }));
    }

    #[fuchsia::test]
    async fn put_operation_terminate_before_start_error() {
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let operation = setup_put_operation(&mut transport, vec![]);

        // Trying to terminate early doesn't work as the operation has not started.
        let headers = HeaderSet::from_header(Header::Description("terminating test".into()));
        let terminate_result = operation.terminate(headers).await;
        assert_matches!(terminate_result, Err(Error::OperationError { .. }));
    }

    #[fuchsia::test]
    fn put_operation_srm_enabled_is_ok() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        {
            let first_buf = [1, 2, 3];
            // Even though the input headers are empty, we should prefer to enable SRM.
            let put_fut = operation.write(&first_buf[..], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            let _ = exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");

            // Expect the outgoing request with the SRM Header. Peer responds positively with a SRM
            // Enable response.
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Put);
                let headers = HeaderSet::from(request);
                assert!(headers.contains_header(&HeaderIdentifier::Body));
                assert!(headers.contains_header(&HeaderIdentifier::SingleResponseMode));
            };
            let response_headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers);
            expect_request_and_reply(&mut exec, &mut remote, expectation, response);
            let _received_headers = exec
                .run_until_stalled(&mut put_fut)
                .expect("response received")
                .expect("valid response");
        }
        // At this point SRM is enabled for the duration of the operation.
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        // Second write doesn't require a response.
        {
            let second_buf = [4, 5, 6];
            let put_fut2 = operation.write(&second_buf[..], HeaderSet::new());
            let mut put_fut2 = pin!(put_fut2);
            let _ = exec
                .run_until_stalled(&mut put_fut2)
                .expect("ready without peer response")
                .expect("success");
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Put);
                let headers = HeaderSet::from(request);
                assert!(headers.contains_header(&HeaderIdentifier::Body));
                assert!(!headers.contains_header(&HeaderIdentifier::SingleResponseMode));
            };
            expect_request(&mut exec, &mut remote, expectation);
        }

        // Only the final write request will result in a response.
        let put_final_fut = operation.write_final(&[], HeaderSet::new());
        let mut put_final_fut = pin!(put_final_fut);
        let _ = exec.run_until_stalled(&mut put_final_fut).expect_pending("waiting for response");
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new());
        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::PutFinal);
            let headers = HeaderSet::from(request);
            assert!(headers.contains_header(&HeaderIdentifier::EndOfBody));
        };
        expect_request_and_reply(&mut exec, &mut remote, expectation, response);
        let _ = exec
            .run_until_stalled(&mut put_final_fut)
            .expect("response received")
            .expect("valid response");
    }

    #[fuchsia::test]
    fn client_disable_srm_mid_operation_is_ignored() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);
        // Pretend first write happened already by manually setting the operation as started.
        if let Status::NotStarted(_) = &mut operation.status {
            let _ = operation.set_started().unwrap();
        } else {
            panic!("At this point operation not started");
        };
        // SRM is enabled for the duration of the operation.
        assert_eq!(operation.srm, SingleResponseMode::Enable);

        // Client tries to disable SRM in a subsequent write attempt. Ignored.
        {
            let headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
            let put_fut = operation.write(&[], headers);
            let mut put_fut = pin!(put_fut);
            let _ = exec
                .run_until_stalled(&mut put_fut)
                .expect("ready without peer response")
                .expect("success");
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Put);
            };
            expect_request(&mut exec, &mut remote, expectation);
        }
        // SRM is still enabled.
        assert_eq!(operation.srm, SingleResponseMode::Enable);
    }

    #[fuchsia::test]
    fn application_select_srm_success() {
        let _exec = fasync::TestExecutor::new();
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let operation = setup_put_operation(&mut transport, vec![]);
        assert_eq!(operation.srm, SingleResponseMode::Disable);
        // The application requesting to disable SRM when it isn't supported is OK.
        let headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
        let (prepared, requested_srm) =
            operation.prepare_request_headers(headers, true).expect("valid");
        assert_eq!(requested_srm, Some(SingleResponseMode::Disable));
        assert_eq!(
            prepared.get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Disable))
        );
        assert_eq!(operation.srm, SingleResponseMode::Disable);

        // The application requesting to disable SRM when it is supported is OK.
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_put_operation(&mut transport, vec![]);
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        let headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
        let (prepared, requested_srm) =
            operation.prepare_request_headers(headers, true).expect("valid");
        assert_eq!(requested_srm, Some(SingleResponseMode::Disable));
        assert_eq!(
            prepared.get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Disable))
        );
        assert_eq!(operation.srm, SingleResponseMode::Enable);

        // The application requesting to enable SRM when it is supported is OK.
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let operation = setup_put_operation(&mut transport, vec![]);
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        let headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        let (prepared, requested_srm) =
            operation.prepare_request_headers(headers, true).expect("valid");
        assert_eq!(requested_srm, Some(SingleResponseMode::Enable));
        assert_eq!(
            prepared.get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        assert_eq!(operation.srm, SingleResponseMode::Enable);
    }

    #[fuchsia::test]
    fn application_enable_srm_when_not_supported_is_error() {
        let _exec = fasync::TestExecutor::new();
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let operation = setup_put_operation(&mut transport, vec![]);
        assert_eq!(operation.srm, SingleResponseMode::Disable);
        let headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        assert_matches!(
            operation.prepare_request_headers(headers, true),
            Err(Error::SrmNotSupported)
        );
        assert_eq!(operation.srm, SingleResponseMode::Disable);
    }

    #[fuchsia::test]
    fn peer_srm_response() {
        let _exec = fasync::TestExecutor::new();
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let mut operation = setup_put_operation(&mut transport, vec![]);
        // An enable response from the peer when SRM is disabled locally should not enable SRM.
        let headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        operation.check_response_for_srm(&headers);
        assert_eq!(operation.srm, SingleResponseMode::Disable);
        // A disable response from the peer when SRM is disabled locally is a no-op.
        let headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
        operation.check_response_for_srm(&headers);
        assert_eq!(operation.srm, SingleResponseMode::Disable);

        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);
        // An enable response from the peer when SRM is enable is a no-op.
        let headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        operation.check_response_for_srm(&headers);
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        // A disable response from the peer when SRM is enabled should disable SRM.
        let headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
        operation.check_response_for_srm(&headers);
        assert_eq!(operation.srm, SingleResponseMode::Disable);

        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);
        // A response with no SRM header should be treated like a disable request.
        operation.check_response_for_srm(&HeaderSet::new());
        assert_eq!(operation.srm, SingleResponseMode::Disable);

        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);
        // An unsupported SRM header value should be ignored and disable SRM.
        let headers = HeaderSet::from_header(SingleResponseMode::Unsupported(0x02).into());
        operation.check_response_for_srm(&headers);
        assert_eq!(operation.srm, SingleResponseMode::Disable);
    }

    #[fuchsia::test]
    fn put_with_connection_id_already_set_is_error() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        // The initial operation contains a ConnectionId header which was negotiated during CONNECT.
        let mut operation = setup_put_operation(
            &mut transport,
            vec![Header::ConnectionId(ConnectionIdentifier(5))],
        );

        let write_headers = HeaderSet::from_header(Header::ConnectionId(ConnectionIdentifier(10)));
        let write_fut = operation.write(&[1, 2, 3], write_headers);
        let mut write_fut = pin!(write_fut);
        let result = exec.run_until_stalled(&mut write_fut).expect("finished with error");
        assert_matches!(result, Err(Error::AlreadyExists(_)));
    }

    #[fuchsia::test]
    fn put_operation_srmp_wait_once_and_clears() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        // First write requests SRM; peer responds with SRM Enable + SRMP Wait.
        {
            let put_fut = operation.write(&[1, 2], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for initial response");
            let response_headers = HeaderSet::from_headers(vec![
                SingleResponseMode::Enable.into(),
                SingleResponseModeParameters::Wait.into(),
                Header::Description("setup".into()),
            ])
            .unwrap();
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers);
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let received = exec
                .run_until_stalled(&mut put_fut)
                .expect("response received")
                .expect("valid response");
            assert_eq!(received.srmp(), Some(SingleResponseModeParameters::Wait));
            assert!(received.contains_header(&HeaderIdentifier::Description));
        }
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        assert!(operation.peer_srmp.is_waiting());

        // Second write must await a Continue response because the peer requested SRMP Wait.
        // Peer omits SRMP this time, clearing the wait.
        {
            let put_fut = operation.write(&[3, 4], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for peer wait response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_header(Header::Description("ready".into())),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let received = exec
                .run_until_stalled(&mut put_fut)
                .expect("response received")
                .expect("valid response");
            assert!(received.contains_header(&HeaderIdentifier::Description));
        }
        assert!(!operation.peer_srmp.is_waiting());
        assert_eq!(operation.peer_srmp, SrmpState::Inactive);

        // Third write must proceed without waiting for a response (unacknowledged SRM).
        {
            let put_fut = operation.write(&[5, 6], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            let received = exec
                .run_until_stalled(&mut put_fut)
                .expect("ready without response")
                .expect("success");
            assert_eq!(received, HeaderSet::new());
            expect_request(&mut exec, &mut remote, expect_code(OpCode::Put));
        }

        // Final write always awaits Ok.
        let put_final_fut = operation.write_final(&[7, 8], HeaderSet::new());
        let mut put_final_fut = pin!(put_final_fut);
        exec.run_until_stalled(&mut put_final_fut).expect_pending("waiting for final response");
        let response = ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new());
        expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::PutFinal), response);
        let _ = exec
            .run_until_stalled(&mut put_final_fut)
            .expect("response received")
            .expect("valid response");
    }

    #[fuchsia::test]
    fn put_operation_srmp_consecutive_waits_then_clears() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        // Initial response: SRM Enable + SRMP Wait.
        {
            let put_fut = operation.write(&[1], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_headers(vec![
                    SingleResponseMode::Enable.into(),
                    SingleResponseModeParameters::Wait.into(),
                ])
                .unwrap(),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let _ = exec.run_until_stalled(&mut put_fut).expect("ready").expect("ok");
        }
        assert!(operation.peer_srmp.is_waiting());

        // Second response: another SRMP Wait.
        {
            let put_fut = operation.write(&[2], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for 2nd response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_header(SingleResponseModeParameters::Wait.into()),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let _ = exec.run_until_stalled(&mut put_fut).expect("ready").expect("ok");
        }
        assert!(operation.peer_srmp.is_waiting());

        // Third response: omits SRMP Wait.
        {
            let put_fut = operation.write(&[3], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for 3rd response");
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new());
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let _ = exec.run_until_stalled(&mut put_fut).expect("ready").expect("ok");
        }
        assert!(!operation.peer_srmp.is_waiting());

        // Fourth write succeeds unacknowledged.
        {
            let put_fut = operation.write(&[4], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            let received = exec.run_until_stalled(&mut put_fut).expect("ready").expect("ok");
            assert_eq!(received, HeaderSet::new());
            expect_request(&mut exec, &mut remote, expect_code(OpCode::Put));
        }
    }

    #[test_case(0x00 ; "additional_request")]
    #[test_case(0x02 ; "additional_request_wait")]
    #[test_case(0xff ; "reserved")]
    #[fuchsia::test]
    fn put_operation_unsupported_peer_srmp_is_ignored(raw_srmp: u8) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        // Peer replies with SRM Enable and an unsupported SRMP value.
        {
            let put_fut = operation.write(&[1, 2], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");
            let response = ResponsePacket::new_no_data(
                ResponseCode::Continue,
                HeaderSet::from_headers(vec![
                    SingleResponseMode::Enable.into(),
                    SingleResponseModeParameters::Unsupported(raw_srmp).into(),
                ])
                .unwrap(),
            );
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let _ = exec.run_until_stalled(&mut put_fut).expect("ready").expect("ok");
        }
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        assert_eq!(operation.peer_srmp, SrmpState::Inactive);

        // Next write proceeds unacknowledged since the unsupported SRMP value was ignored.
        {
            let put_fut = operation.write(&[3, 4], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            let received = exec.run_until_stalled(&mut put_fut).expect("ready").expect("ok");
            assert_eq!(received, HeaderSet::new());
            expect_request(&mut exec, &mut remote, expect_code(OpCode::Put));
        }
    }

    #[test_case(Some(SingleResponseMode::Disable) ; "srm_disabled")]
    #[test_case(None ; "srm_omitted")]
    #[fuchsia::test]
    fn put_operation_peer_srmp_when_srm_disabled_is_ignored(peer_srm: Option<SingleResponseMode>) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let mut operation = setup_put_operation(&mut transport, vec![]);

        {
            let put_fut = operation.write(&[1, 2], HeaderSet::new());
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");
            let mut response_headers =
                HeaderSet::from_header(SingleResponseModeParameters::Wait.into());
            if let Some(srm) = peer_srm {
                response_headers.add(srm.into()).unwrap();
            }
            let response = ResponsePacket::new_no_data(ResponseCode::Continue, response_headers);
            expect_request_and_reply(&mut exec, &mut remote, expect_code(OpCode::Put), response);
            let _ = exec.run_until_stalled(&mut put_fut).expect("ready").expect("ok");
        }
        assert_eq!(operation.srm, SingleResponseMode::Disable);
        assert_eq!(operation.peer_srmp, SrmpState::Inactive);
    }

    #[fuchsia::test]
    async fn put_with_outgoing_srmp_header_is_error() {
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let srmp_headers = HeaderSet::from_header(SingleResponseModeParameters::Wait.into());

        // `write` rejects outgoing SRMP headers.
        let mut operation = setup_put_operation(&mut transport, vec![]);
        assert_matches!(
            operation.write(&[1, 2], srmp_headers.clone()).await,
            Err(Error::OperationError { operation: OpCode::Put, .. })
        );
        // `write_final` rejects outgoing SRMP headers.
        assert_matches!(
            operation.write_final(&[1, 2], srmp_headers.clone()).await,
            Err(Error::OperationError { operation: OpCode::Put, .. })
        );

        // `delete` rejects outgoing SRMP headers.
        let operation = setup_put_operation(&mut transport, vec![]);
        assert_matches!(
            operation.delete(srmp_headers).await,
            Err(Error::OperationError { operation: OpCode::Put, .. })
        );

        // Initial headers containing SRMP are also rejected on write/write_final/delete.
        let mut operation =
            setup_put_operation(&mut transport, vec![SingleResponseModeParameters::Wait.into()]);
        assert_matches!(
            operation.write(&[1, 2], HeaderSet::new()).await,
            Err(Error::OperationError { operation: OpCode::Put, .. })
        );
        assert_matches!(
            operation.write_final(&[1, 2], HeaderSet::new()).await,
            Err(Error::OperationError { operation: OpCode::Put, .. })
        );

        let operation =
            setup_put_operation(&mut transport, vec![SingleResponseModeParameters::Wait.into()]);
        assert_matches!(
            operation.delete(HeaderSet::new()).await,
            Err(Error::OperationError { operation: OpCode::Put, .. })
        );
    }

    #[test_case(true ; "l2cap_srm_enabled")]
    #[test_case(false ; "rfcomm_srm_disabled")]
    #[fuchsia::test]
    fn put_write_final_enables_srm_on_first_packet(srm_supported: bool) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) = new_transport(Transport::Socket, srm_supported);
        let operation = setup_put_operation(&mut transport, vec![]);

        let put_fut = operation.write_final(&[1, 2, 3], HeaderSet::new());
        let mut put_fut = pin!(put_fut);
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for response");

        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::PutFinal);
            let headers = HeaderSet::from(request);
            let expected_srm =
                srm_supported.then_some(&Header::SingleResponseMode(SingleResponseMode::Enable));
            assert_eq!(headers.get(&HeaderIdentifier::SingleResponseMode), expected_srm);
            assert!(headers.contains_header(&HeaderIdentifier::EndOfBody));
        };
        expect_request_and_reply(
            &mut exec,
            &mut remote,
            expectation,
            ResponsePacket::new_no_data(ResponseCode::Ok, HeaderSet::new()),
        );
        let _ = exec.run_until_stalled(&mut put_fut).expect("complete").expect("ok");
    }

    #[fuchsia::test]
    fn put_write_final_single_packet_and_empty_payload() {
        // Exact single-packet fit with SRM enabled and Name response header.
        {
            let mut exec = fasync::TestExecutor::new();
            let (mut transport, mut remote) =
                new_transport(Transport::Socket, /* srm_supported */ true);
            let headers = HeaderSet::from_header(Header::name("msg"));
            let payload = b"hello!";
            let exact_max = RequestPacket::MIN_PACKET_SIZE
                + headers.encoded_len()
                + Header::SingleResponseMode(SingleResponseMode::Enable).encoded_len()
                + Header::BODY_PREFIX_LENGTH_BYTES
                + payload.len();
            let operation =
                setup_put_operation_with_max_size(&mut transport, vec![], exact_max as u16);

            let put_fut = operation.write_final(payload, headers);
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for Ok");

            let resp_headers = HeaderSet::from_header(Header::name("handle123"));
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::PutFinal);
                assert_eq!(request.encoded_len(), exact_max);
                let mut req_headers = HeaderSet::from(request);
                assert_eq!(req_headers.remove_end_of_body().unwrap(), payload);
            };
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expectation,
                ResponsePacket::new_no_data(ResponseCode::Ok, resp_headers.clone()),
            );
            let received = exec.run_until_stalled(&mut put_fut).expect("complete").expect("ok");
            assert_eq!(received, resp_headers);
        }

        // Empty payload still sends EndOfBody (not DELETE).
        {
            let mut exec = fasync::TestExecutor::new();
            let (mut transport, mut remote) =
                new_transport(Transport::Socket, /* srm_supported */ false);
            let operation = setup_put_operation(&mut transport, vec![]);

            let put_fut = operation.write_final(&[], HeaderSet::from_header(Header::name("empty")));
            let mut put_fut = pin!(put_fut);
            exec.run_until_stalled(&mut put_fut).expect_pending("waiting for Ok");

            let resp_headers = HeaderSet::from_header(Header::name("empty_ok"));
            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::PutFinal);
                let mut req_headers = HeaderSet::from(request);
                assert_eq!(req_headers.remove_end_of_body().unwrap(), Vec::<u8>::new());
            };
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expectation,
                ResponsePacket::new_no_data(ResponseCode::Ok, resp_headers.clone()),
            );
            let received = exec.run_until_stalled(&mut put_fut).expect("complete").expect("ok");
            assert_eq!(received, resp_headers);
        }
    }

    #[test_case(false ; "non_srm")]
    #[test_case(true ; "srm")]
    #[fuchsia::test]
    fn put_write_final_chunks_multi_packet_respecting_max_packet_size(srm_supported: bool) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) = new_transport(Transport::Socket, srm_supported);
        let max_packet_size: u16 = 45;
        let operation = setup_put_operation_with_max_size(
            &mut transport,
            vec![Header::ConnectionId(ConnectionIdentifier(7))],
            max_packet_size,
        );

        let headers =
            HeaderSet::from_headers(vec![Header::Type("x-bt/message".into()), Header::name("m1")])
                .unwrap();
        let payload: Vec<u8> = (0u8..55).collect();

        let put_fut = operation.write_final(&payload, headers);
        let mut put_fut = pin!(put_fut);
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for packet 1 response");

        let mut reassembled = Vec::new();
        let mut put_packets = 0usize;
        // Packet 1: initial PUT (has headers + Type + Name + ConnectionId + optional SRM).
        let mut packet1 = None;
        expect_request(&mut exec, &mut remote, |req| {
            packet1 = Some(req);
        });
        let packet1 = packet1.expect("packet 1");
        assert_eq!(*packet1.code(), OpCode::Put);
        assert!(packet1.encoded_len() <= usize::from(max_packet_size));
        put_packets += 1;
        let mut req1_headers = HeaderSet::from(packet1);
        assert!(req1_headers.contains_header(&HeaderIdentifier::ConnectionId));
        if let Some(chunk) = req1_headers.remove_body() {
            reassembled.extend(chunk);
        }
        let mut continue_headers = HeaderSet::new();
        if srm_supported {
            continue_headers.add(SingleResponseMode::Enable.into()).unwrap();
        }
        reply(
            &mut exec,
            &mut remote,
            ResponsePacket::new_no_data(ResponseCode::Continue, continue_headers),
        );

        let (trailing_puts, trailing_bytes, final_headers) = drain_chunked_put_final(
            &mut exec,
            &mut remote,
            &mut put_fut,
            max_packet_size,
            srm_supported,
            HeaderSet::from_header(Header::name("done")),
        );
        put_packets += trailing_puts;
        reassembled.extend(trailing_bytes);
        assert_eq!(final_headers, HeaderSet::from_header(Header::name("done")));

        assert!(put_packets >= 2, "expected multi-packet PUT sequence, got {put_packets}");
        assert_eq!(reassembled, payload);
    }

    #[test_case(false ; "non_srm")]
    #[test_case(true ; "srm")]
    #[fuchsia::test]
    fn put_write_chunks_multi_packet_then_write_final(srm_supported: bool) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) = new_transport(Transport::Socket, srm_supported);
        let max_packet_size: u16 = 30;
        let mut operation =
            setup_put_operation_with_max_size(&mut transport, vec![], max_packet_size);

        let first_part: Vec<u8> = (0u8..50).collect();
        let final_part: Vec<u8> = (50u8..95).collect();
        let mut reassembled = Vec::new();
        let mut put_packets = 0usize;

        // First call: write() auto-chunks `first_part` into multiple non-final PUT packets.
        {
            let write_fut = operation.write(&first_part, HeaderSet::from_header(Header::name("a")));
            let mut write_fut = pin!(write_fut);
            exec.run_until_stalled(&mut write_fut).expect_pending("waiting for packet 1 Continue");

            let mut packet1 = None;
            expect_request(&mut exec, &mut remote, |req| {
                packet1 = Some(req);
            });
            let packet1 = packet1.expect("packet 1");
            assert_eq!(*packet1.code(), OpCode::Put);
            assert!(packet1.encoded_len() <= usize::from(max_packet_size));
            put_packets += 1;
            let mut req1_headers = HeaderSet::from(packet1);
            reassembled.extend(req1_headers.remove_body().expect("Body on packet 1"));

            let mut continue_headers = HeaderSet::new();
            if srm_supported {
                continue_headers.add(SingleResponseMode::Enable.into()).unwrap();
            }
            reply(
                &mut exec,
                &mut remote,
                ResponsePacket::new_no_data(ResponseCode::Continue, continue_headers),
            );

            loop {
                let poll = exec.run_until_stalled(&mut write_fut);
                let mut made_progress = false;
                while let Some(packet) = next_request(&mut exec, &mut remote) {
                    made_progress = true;
                    assert_eq!(*packet.code(), OpCode::Put);
                    assert!(packet.encoded_len() <= usize::from(max_packet_size));
                    if !srm_supported {
                        expect_stream_pending(&mut exec, &mut remote);
                    }
                    put_packets += 1;
                    let mut headers = HeaderSet::from(packet);
                    reassembled.extend(headers.remove_body().expect("Body on chunk"));
                    if !srm_supported {
                        reply(
                            &mut exec,
                            &mut remote,
                            ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new()),
                        );
                    }
                }
                if let Poll::Ready(res) = poll {
                    let _ = res.expect("chunked write ok");
                    break;
                }
                assert!(made_progress, "write future stalled without sending next packet");
            }
        }
        assert!(put_packets >= 2, "expected write() to chunk into >=2 PUT packets");

        // Second call: write_final() auto-chunks `final_part` and ends with PUT_FINAL.
        {
            let put_final_fut = operation.write_final(&final_part, HeaderSet::new());
            let mut put_final_fut = pin!(put_final_fut);
            let (final_put_packets, final_bytes, final_headers) = drain_chunked_put_final(
                &mut exec,
                &mut remote,
                &mut put_final_fut,
                max_packet_size,
                srm_supported,
                HeaderSet::from_header(Header::name("ok")),
            );
            assert_eq!(final_headers, HeaderSet::from_header(Header::name("ok")));
            assert!(final_put_packets >= 1, "expected write_final() to emit >=1 PUT chunk");
            reassembled.extend(final_bytes);
        }

        let mut expected = first_part;
        expected.extend(final_part);
        assert_eq!(reassembled, expected);
    }

    #[test_case(&[1, 2, 3], Header::BODY_PREFIX_LENGTH_BYTES, false ; "exact_overhead_non_empty_no_srm")]
    #[test_case(&[], 2, false ; "insufficient_room_empty_payload_no_srm")]
    #[test_case(&[1; 20], Header::BODY_PREFIX_LENGTH_BYTES, true ; "exact_overhead_multi_chunk_with_srm")]
    #[fuchsia::test]
    fn put_write_final_headers_only_first_packet_when_no_room_for_body(
        payload: &[u8],
        extra_bytes: usize,
        srm_supported: bool,
    ) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) = new_transport(Transport::Socket, srm_supported);
        let headers = HeaderSet::from_header(Header::name("abc"));
        let srm_len = if srm_supported {
            Header::SingleResponseMode(SingleResponseMode::Enable).encoded_len()
        } else {
            0
        };
        let max_packet_size =
            (RequestPacket::MIN_PACKET_SIZE + headers.encoded_len() + srm_len + extra_bytes) as u16;
        let operation = setup_put_operation_with_max_size(&mut transport, vec![], max_packet_size);

        let put_fut = operation.write_final(payload, headers);
        let mut put_fut = pin!(put_fut);
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for packet 1 response");

        let expectation1 = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::Put);
            assert!(request.encoded_len() <= usize::from(max_packet_size));
            let headers = HeaderSet::from(request);
            assert!(!headers.contains_header(&HeaderIdentifier::Body));
            assert!(headers.contains_header(&HeaderIdentifier::Name));
            let expected_srm =
                srm_supported.then_some(&Header::SingleResponseMode(SingleResponseMode::Enable));
            assert_eq!(headers.get(&HeaderIdentifier::SingleResponseMode), expected_srm);
        };
        let mut continue_headers = HeaderSet::new();
        if srm_supported {
            continue_headers.add(SingleResponseMode::Enable.into()).unwrap();
        }
        expect_request_and_reply(
            &mut exec,
            &mut remote,
            expectation1,
            ResponsePacket::new_no_data(ResponseCode::Continue, continue_headers),
        );

        let (mid_puts, reassembled, _) = drain_chunked_put_final(
            &mut exec,
            &mut remote,
            &mut put_fut,
            max_packet_size,
            srm_supported,
            HeaderSet::new(),
        );
        if srm_supported {
            assert!(mid_puts >= 1, "expected streamed middle PUT chunks after SRM negotiation");
        }
        assert_eq!(reassembled, payload);
    }

    #[fuchsia::test]
    fn put_write_empty_payload_with_tight_headers_sends_single_headers_only_packet() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let headers = HeaderSet::from_header(Header::name("abc"));
        let max_packet_size = (RequestPacket::MIN_PACKET_SIZE + headers.encoded_len() + 2) as u16;
        let mut operation =
            setup_put_operation_with_max_size(&mut transport, vec![], max_packet_size);

        let write_fut = operation.write(&[], headers);
        let mut write_fut = pin!(write_fut);
        exec.run_until_stalled(&mut write_fut).expect_pending("waiting for Continue");

        let expectation = |request: RequestPacket| {
            assert_eq!(*request.code(), OpCode::Put);
            assert!(request.encoded_len() <= usize::from(max_packet_size));
            let headers = HeaderSet::from(request);
            assert!(!headers.contains_header(&HeaderIdentifier::Body));
            assert!(headers.contains_header(&HeaderIdentifier::Name));
        };
        expect_request_and_reply(
            &mut exec,
            &mut remote,
            expectation,
            ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new()),
        );
        let _ = exec.run_until_stalled(&mut write_fut).expect("complete").expect("ok");
        expect_stream_pending(&mut exec, &mut remote);
    }

    #[fuchsia::test]
    async fn put_headers_exceed_max_packet_size_is_error() {
        let (mut transport, _remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        let headers = HeaderSet::from_header(Header::name("too_large_header"));
        let too_small = (RequestPacket::MIN_PACKET_SIZE + headers.encoded_len() - 1) as u16;

        let mut operation = setup_put_operation_with_max_size(&mut transport, vec![], too_small);
        assert_matches!(
            operation.write(&[1, 2, 3], headers.clone()).await,
            Err(Error::PacketTooLarge { .. })
        );
        drop(operation);

        let operation = setup_put_operation_with_max_size(&mut transport, vec![], too_small);
        assert_matches!(
            operation.write_final(&[1, 2, 3], headers.clone()).await,
            Err(Error::PacketTooLarge { .. })
        );

        let operation = setup_put_operation_with_max_size(&mut transport, vec![], too_small);
        assert_matches!(operation.delete(headers.clone()).await, Err(Error::PacketTooLarge { .. }));

        let mut operation = setup_put_operation_with_max_size(&mut transport, vec![], too_small);
        operation.status = Status::Started;
        assert_matches!(operation.terminate(headers).await, Err(Error::PacketTooLarge { .. }));

        // max_packet_size <= RequestPacket::MIN_PACKET_SIZE + Header::BODY_PREFIX_LENGTH_BYTES when
        // multi-packet is required is also an error.
        let operation = setup_put_operation_with_max_size(&mut transport, vec![], 6);
        assert_matches!(
            operation.write_final(&[1], HeaderSet::new()).await,
            Err(Error::PacketTooLarge { .. })
        );
    }

    #[fuchsia::test]
    fn put_write_retry_after_packet_too_large_preserves_srm_support() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let big_headers = HeaderSet::from_headers(vec![
            Header::name("too_large_header"),
            SingleResponseMode::Disable.into(),
        ])
        .unwrap();
        // Big enough for a retry with `HeaderSet::new()` + SRM, too small for `big_headers`.
        let max_packet_size =
            (RequestPacket::MIN_PACKET_SIZE + big_headers.encoded_len() - 1) as u16;
        let mut operation =
            setup_put_operation_with_max_size(&mut transport, vec![], max_packet_size);

        {
            let write_fut = operation.write(&[1, 2, 3], big_headers);
            let mut write_fut = pin!(write_fut);
            let res = exec.run_until_stalled(&mut write_fut).expect("finished with error");
            assert_matches!(res, Err(Error::PacketTooLarge { .. }));
        }
        assert_eq!(operation.srm, SingleResponseMode::Enable);
        assert!(!operation.is_started());
        expect_stream_pending(&mut exec, &mut remote);

        {
            let write_fut = operation.write(&[1, 2, 3], HeaderSet::new());
            let mut write_fut = pin!(write_fut);
            exec.run_until_stalled(&mut write_fut).expect_pending("waiting for Continue");

            let expectation = |request: RequestPacket| {
                assert_eq!(*request.code(), OpCode::Put);
                let headers = HeaderSet::from(request);
                assert_eq!(
                    headers.get(&HeaderIdentifier::SingleResponseMode),
                    Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
                );
            };
            expect_request_and_reply(
                &mut exec,
                &mut remote,
                expectation,
                ResponsePacket::new_no_data(
                    ResponseCode::Continue,
                    HeaderSet::from_header(SingleResponseMode::Enable.into()),
                ),
            );
            let _ = exec.run_until_stalled(&mut write_fut).expect("complete").expect("ok");
        }
        assert_eq!(operation.srm, SingleResponseMode::Enable);
    }

    #[fuchsia::test]
    fn put_write_final_chunks_when_l2cap_peer_omits_srm_waits_per_chunk() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let max_packet_size: u16 = 25;
        let operation = setup_put_operation_with_max_size(&mut transport, vec![], max_packet_size);
        let payload: Vec<u8> = (0u8..45).collect();

        let put_fut = operation.write_final(&payload, HeaderSet::new());
        let mut put_fut = pin!(put_fut);
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for packet 1 Continue");

        let mut reassembled = Vec::new();
        let packet1 = next_request(&mut exec, &mut remote).expect("packet 1");
        expect_stream_pending(&mut exec, &mut remote);
        assert_eq!(*packet1.code(), OpCode::Put);
        assert!(packet1.encoded_len() <= usize::from(max_packet_size));
        let mut req1_headers = HeaderSet::from(packet1);
        assert_eq!(
            req1_headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        reassembled.extend(req1_headers.remove_body().expect("Body on packet 1"));

        // Peer omits SRM header in Continue, disabling SRM for the operation.
        reply(
            &mut exec,
            &mut remote,
            ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new()),
        );

        let (mid_put_packets, trailing_bytes, final_headers) = drain_chunked_put_final(
            &mut exec,
            &mut remote,
            &mut put_fut,
            max_packet_size,
            /* srm_active */ false,
            HeaderSet::from_header(Header::name("done")),
        );
        assert_eq!(final_headers, HeaderSet::from_header(Header::name("done")));
        reassembled.extend(trailing_bytes);

        assert!(mid_put_packets >= 1, "expected at least one middle PUT packet");
        assert_eq!(reassembled, payload);
    }

    #[fuchsia::test]
    fn put_write_final_stops_sending_when_peer_rejects_middle_chunk() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ false);
        // max_packet_size=20 -> 3 header bytes + 3 body-header bytes = 14 bytes payload per chunk.
        let max_packet_size: u16 = 20;
        let operation = setup_put_operation_with_max_size(&mut transport, vec![], max_packet_size);
        let payload: Vec<u8> = (0u8..40).collect();

        let put_fut = operation.write_final(&payload, HeaderSet::new());
        let mut put_fut = pin!(put_fut);
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for packet 1 Continue");

        expect_request_and_reply(
            &mut exec,
            &mut remote,
            expect_code(OpCode::Put),
            ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new()),
        );
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for packet 2 Continue");

        expect_request_and_reply(
            &mut exec,
            &mut remote,
            expect_code(OpCode::Put),
            ResponsePacket::new_no_data(ResponseCode::Forbidden, HeaderSet::new()),
        );
        let result = exec.run_until_stalled(&mut put_fut).expect("finished with error");
        assert_matches!(
            result,
            Err(Error::PeerRejected { operation: OpCode::Put, response: ResponseCode::Forbidden })
        );
        expect_stream_pending(&mut exec, &mut remote);
    }

    #[fuchsia::test]
    fn put_write_final_chunked_respects_peer_srmp_wait_before_streaming() {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) =
            new_transport(Transport::Socket, /* srm_supported */ true);
        let max_packet_size: u16 = 25;
        let operation = setup_put_operation_with_max_size(&mut transport, vec![], max_packet_size);
        let payload: Vec<u8> = (0u8..60).collect();

        let put_fut = operation.write_final(&payload, HeaderSet::new());
        let mut put_fut = pin!(put_fut);
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for packet 1 Continue");

        let mut reassembled = Vec::new();
        let packet1 = next_request(&mut exec, &mut remote).expect("packet 1");
        expect_stream_pending(&mut exec, &mut remote);
        assert_eq!(*packet1.code(), OpCode::Put);
        assert!(packet1.encoded_len() <= usize::from(max_packet_size));
        let mut req1_headers = HeaderSet::from(packet1);
        assert_eq!(
            req1_headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        reassembled.extend(req1_headers.remove_body().expect("Body on packet 1"));

        // Peer enables SRM but requests Wait via SRMP, so the next chunk must still await Continue.
        let packet1_resp = HeaderSet::from_headers(vec![
            SingleResponseMode::Enable.into(),
            SingleResponseModeParameters::Wait.into(),
        ])
        .unwrap();
        reply(
            &mut exec,
            &mut remote,
            ResponsePacket::new_no_data(ResponseCode::Continue, packet1_resp),
        );

        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for packet 2 Continue");
        let packet2 = next_request(&mut exec, &mut remote).expect("packet 2");
        expect_stream_pending(&mut exec, &mut remote);
        assert_eq!(*packet2.code(), OpCode::Put);
        assert!(packet2.encoded_len() <= usize::from(max_packet_size));
        reassembled.extend(HeaderSet::from(packet2).remove_body().expect("Body on packet 2"));

        // Peer clears SRMP Wait in Packet 2's Continue; remaining chunks + PUT_FINAL stream unacked.
        reply(
            &mut exec,
            &mut remote,
            ResponsePacket::new_no_data(ResponseCode::Continue, HeaderSet::new()),
        );
        exec.run_until_stalled(&mut put_fut).expect_pending("waiting for final Ok");

        let mut unacked_mid_puts = 0usize;
        let mut saw_final = false;
        while let Some(packet) = next_request(&mut exec, &mut remote) {
            assert!(packet.encoded_len() <= usize::from(max_packet_size));
            let code = *packet.code();
            let mut headers = HeaderSet::from(packet);
            match code {
                OpCode::Put => {
                    unacked_mid_puts += 1;
                    reassembled.extend(headers.remove_body().expect("Body on streamed PUT"));
                }
                OpCode::PutFinal => {
                    assert!(!saw_final);
                    saw_final = true;
                    reassembled
                        .extend(headers.remove_end_of_body().expect("EndOfBody on PUT_FINAL"));
                }
                other => panic!("unexpected opcode {other:?}"),
            }
        }
        assert!(unacked_mid_puts >= 1, "expected at least one streamed middle PUT packet");
        assert!(saw_final, "expected streamed PUT_FINAL packet");

        reply(
            &mut exec,
            &mut remote,
            ResponsePacket::new_no_data(
                ResponseCode::Ok,
                HeaderSet::from_header(Header::name("done")),
            ),
        );
        let final_headers = exec.run_until_stalled(&mut put_fut).expect("complete").expect("ok");
        assert_eq!(final_headers, HeaderSet::from_header(Header::name("done")));
        assert_eq!(reassembled, payload);
    }
}
