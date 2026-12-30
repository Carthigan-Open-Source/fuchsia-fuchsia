// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_trait::async_trait;
use futures::stream::{BoxStream, StreamExt};
use log::{trace, warn};
use packet_encoding::Encodable;
use std::collections::VecDeque;
use std::fmt;

use crate::error::Error;
use crate::header::{Header, HeaderIdentifier, HeaderSet, SingleResponseMode};
use crate::operation::{OpCode, RequestPacket, ResponseCode, ResponsePacket};
use crate::server::handler::{GetResponse, ObexOperationError, ObexResult};
use crate::server::{ApplicationResponse, OperationRequest, ServerOperation};

/// The state of a [`GetResponseStream`].
enum StreamState {
    /// The response has no payload; only the initial informational headers will be sent.
    HeadersOnly(HeaderSet),
    /// The response has a streaming payload.
    Streaming {
        /// Informational headers provided by the application. Moved into the first packet, then
        /// empty for the rest of the response.
        headers: HeaderSet,
        /// The chunks of the payload.
        body: BoxStream<'static, ObexResult<Vec<u8>>>,
        /// Payload bytes received from `body` but not yet sent.
        buf: VecDeque<u8>,
    },
    /// The final packet has been emitted.
    Terminated,
}

impl fmt::Debug for StreamState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeadersOnly(headers) => f.debug_tuple("HeadersOnly").field(headers).finish(),
            Self::Streaming { headers, buf, .. } => f
                .debug_struct("Streaming")
                .field("headers", headers)
                .field("buffered_bytes", &buf.len())
                .finish_non_exhaustive(),
            Self::Terminated => write!(f, "Terminated"),
        }
    }
}

/// An active stream of response data in a GET request.
#[derive(Debug)]
struct GetResponseStream {
    /// The maximum number of bytes that can be allocated to headers in a packet. This includes
    /// informational headers and data headers.
    max_headers_size: usize,
    state: StreamState,
}

impl GetResponseStream {
    /// Returns Error if a packet of `max_headers_size` can't fit the headers of the `response`.
    fn new(max_headers_size: u16, response: GetResponse) -> Result<Self, Error> {
        let GetResponse { headers, body } = response;
        let max_headers_size = usize::from(max_headers_size);
        if headers.encoded_len() > max_headers_size {
            warn!("Too many headers in GET");
            // TODO(https://fxbug.dev/42082648): It's probably reasonable to support this case by
            // splitting the headers across multiple responses.
            return Err(Error::operation(OpCode::Get, "too many headers"));
        }
        // A packet must fit at least a Body/EndOfBody header with one byte of data.
        if body.is_some() && max_headers_size <= Header::BODY_PREFIX_LENGTH_BYTES {
            return Err(Error::operation(OpCode::Get, "max_headers_size too small"));
        }
        let state = match body {
            Some(body) => StreamState::Streaming { headers, body, buf: VecDeque::new() },
            None => StreamState::HeadersOnly(headers),
        };
        Ok(Self { max_headers_size, state })
    }

    fn is_terminated(&self) -> bool {
        matches!(self.state, StreamState::Terminated)
    }

    /// Builds and returns the next response packet.
    /// Returns `Ok(Some(packet))` for each packet in the response, and `Ok(None)` once the final
    /// packet has been emitted.
    /// Returns `Err` if there was an internal packet-building error.
    ///
    /// This is cancel-safe: no headers or data are lost if the returned future is dropped.
    async fn next_packet(&mut self) -> Result<Option<ResponsePacket>, Error> {
        let (headers, body, buf) = match &mut self.state {
            StreamState::Terminated => return Ok(None),
            StreamState::HeadersOnly(headers) => {
                let headers = std::mem::take(headers);
                self.state = StreamState::Terminated;
                return Ok(Some(ResponsePacket::new_get(ResponseCode::Ok, headers)));
            }
            StreamState::Streaming { headers, body, buf } => (headers, body, buf),
        };

        let Some(max_data_size) = (self.max_headers_size - headers.encoded_len())
            .checked_sub(Header::BODY_PREFIX_LENGTH_BYTES)
        else {
            // No space for any data alongside the informational headers. Start the payload in the
            // next packet.
            let headers = std::mem::take(headers);
            return Ok(Some(ResponsePacket::new_get(ResponseCode::Continue, headers)));
        };
        let has_more = match fill_buffer(body, buf, max_data_size).await {
            // Only an empty EndOfBody fits when the prefix uses all remaining space.
            Ok(true) if max_data_size == 0 => {
                let headers = std::mem::take(headers);
                return Ok(Some(ResponsePacket::new_get(ResponseCode::Continue, headers)));
            }
            Ok(has_more) => has_more,
            Err((code, _)) if code == ResponseCode::Continue || code.is_success() => {
                // A producer error must neither request another packet nor report success (1xx/2xx).
                self.state = StreamState::Terminated;
                return Ok(Some(ResponsePacket::new_empty(ResponseCode::InternalServerError)));
            }
            Err((code, err_headers)) => {
                trace!("Application ended GET response with error: {code:?}");
                self.state = StreamState::Terminated;
                // `headers` may contain SRM, which can't be sent in a failure response. See GOEP
                // v2.1.1 Section 5.6.1 (GET response table, C2).
                if err_headers.encoded_len() > self.max_headers_size {
                    warn!("Too many headers in GET error response. Sending {code:?} only");
                    return Ok(Some(ResponsePacket::new_empty(code)));
                }
                return Ok(Some(ResponsePacket::new_get(code, err_headers)));
            }
        };

        // The final packet uses EndOfBody instead of Body. See OBEX 1.5 Section 2.2.9.
        let mut headers = std::mem::take(headers);
        let (code, data) = if has_more {
            (ResponseCode::Continue, Header::Body(buf.drain(..max_data_size).collect()))
        } else {
            let remaining = std::mem::take(buf).into();
            self.state = StreamState::Terminated;
            (ResponseCode::Ok, Header::EndOfBody(remaining))
        };
        headers.add(data)?;
        Ok(Some(ResponsePacket::new_get(code, headers)))
    }
}

/// Reads from `body` until `buf` has more than `size` bytes or the payload ends.
/// Returns true if `buf` has more than `size` bytes.
async fn fill_buffer(
    body: &mut BoxStream<'static, ObexResult<Vec<u8>>>,
    buf: &mut VecDeque<u8>,
    size: usize,
) -> ObexResult<bool> {
    while buf.len() <= size {
        match body.next().await {
            // Reuse the allocation of the chunk when possible, as it may be the entire payload.
            Some(Ok(chunk)) if buf.is_empty() => *buf = chunk.into(),
            Some(Ok(chunk)) => buf.extend(chunk),
            Some(Err(e)) => return Err(e),
            None => return Ok(false),
        }
    }
    Ok(true)
}

/// The current state of the GET operation.
#[derive(Debug)]
enum State {
    /// The request phase of the operation in which the remote OBEX client sends informational
    /// headers describing the payload. This can be spread out over multiple packets.
    /// `headers` contain staged informational headers to be relayed to the upper application
    /// profile.
    Request { headers: HeaderSet },
    /// The peer sent GET_FINAL. Wait for the profile to accept or reject the request.
    RequestPhaseComplete,
    /// The profile application has accepted the GET request.
    /// The response phase of the operation in which the local OBEX server sends the payload over
    /// potentially multiple packets.
    /// `can_send` is true if the next packet can be sent without another request from the peer.
    Response { stream: GetResponseStream, can_send: bool },
    /// The response phase of the operation is complete (all data packets have been relayed). The
    /// entire GET operation is considered complete.
    Complete,
}

/// The current SRM status for the GET operation.
enum SrmState {
    /// SRM has not been negotiated yet.
    /// `srm_supported` is true if SRM is supported locally.
    NotNegotiated { srm_supported: bool },
    /// SRM is currently negotiating and will be finalized in the next response packet
    /// (sending `SRM=Enable` if accepted, or omitting the SRM header when declining).
    Negotiating { negotiated_srm: SingleResponseMode },
    /// SRM has been negotiated. If `srm` is `SingleResponseMode::Enable`, then SRM is considered
    /// active for the duration of this GET operation.
    Negotiated { srm: SingleResponseMode },
}

/// Represents an in-progress GET operation.
pub(super) struct GetOperation {
    /// The maximum number of bytes that can be allocated to headers in the GetOperation. This
    /// includes informational headers and data headers.
    max_headers_size: u16,
    /// The current SRM status for this operation.
    /// SRM may not necessarily be negotiated during a GET operation in which case is defaulted
    /// to disabled.
    srm_state: SrmState,
    /// Current state of the GET operation.
    state: State,
}

impl GetOperation {
    /// `max_packet_size` is the max number of bytes that can fit in a single packet.
    /// Returns `Error::PacketTooLarge` if `max_packet_size` cannot fit the minimum response header.
    pub(super) fn new(max_packet_size: u16, srm_supported: bool) -> Result<Self, Error> {
        let max_headers_size = max_packet_size
            .checked_sub(ResponsePacket::MIN_PACKET_SIZE as u16)
            .ok_or_else(|| {
                Error::packet_too_large(
                    ResponsePacket::MIN_PACKET_SIZE,
                    usize::from(max_packet_size),
                )
            })?;
        Ok(Self {
            max_headers_size,
            srm_state: SrmState::NotNegotiated { srm_supported },
            state: State::Request { headers: HeaderSet::new() },
        })
    }

    #[cfg(test)]
    fn new_at_state(max_packet_size: u16, state: State) -> Self {
        let max_headers_size =
            max_packet_size.checked_sub(ResponsePacket::MIN_PACKET_SIZE as u16).expect("valid max");
        Self {
            max_headers_size,
            srm_state: SrmState::NotNegotiated { srm_supported: false },
            state,
        }
    }

    /// Finalizes any in-progress SRM negotiation and updates `headers` if needed.
    fn maybe_add_srm_header(&mut self, headers: &mut HeaderSet) -> Result<(), Error> {
        if let SrmState::Negotiating { negotiated_srm } = self.srm_state {
            // Per GOEP v2.1.1 Section 4.6 and OBEX v1.5 Section 2.2.23, omit the SRM header when
            // declining SRM.
            if negotiated_srm == SingleResponseMode::Enable {
                headers.add(negotiated_srm.into())?;
            }
            self.srm_state = SrmState::Negotiated { srm: negotiated_srm };
        }
        Ok(())
    }
}

#[async_trait]
impl ServerOperation for GetOperation {
    fn srm_status(&self) -> SingleResponseMode {
        // Defaults to disabled if SRM has not been negotiated.
        match self.srm_state {
            SrmState::NotNegotiated { .. } | SrmState::Negotiating { .. } => {
                SingleResponseMode::Disable
            }
            SrmState::Negotiated { srm } => srm,
        }
    }

    fn is_complete(&self) -> bool {
        matches!(self.state, State::Complete)
    }

    fn handle_peer_request(&mut self, request: RequestPacket) -> Result<OperationRequest, Error> {
        let code = *request.code();
        let srm_enabled = self.srm_status() == SingleResponseMode::Enable;
        match &mut self.state {
            State::Request { headers } if code == OpCode::Get => {
                let request_headers = HeaderSet::from(request);
                // The response to the `request` depends on the current SRM status.
                // If SRM is enabled, then no response is needed.
                // If SRM is disabled or is being negotiated, then we expect to reply with the
                // application's response headers.
                // If SRM hasn't been negotiated yet, we check to see if the peer requests it
                // and finalize negotiation in the next response (including `SRM=Enable` when
                // accepted, or omitting the SRM header when declining).
                match self.srm_state {
                    SrmState::Negotiated { srm: SingleResponseMode::Enable } => {
                        // Stage the request headers to be given to the application.
                        headers.try_append(request_headers)?;
                        return Ok(OperationRequest::None);
                    }
                    SrmState::Negotiated {
                        srm: SingleResponseMode::Disable | SingleResponseMode::Unsupported(_),
                    }
                    | SrmState::Negotiating { .. } => {}
                    SrmState::NotNegotiated { srm_supported } => {
                        // SRM hasn't been negotiated. Check if the peer is requesting it.
                        if let Some(negotiated_srm) =
                            Self::check_headers_for_srm(srm_supported, &request_headers)
                        {
                            // The peer is requesting to update the SRM status. Finalize negotiation
                            // in the next response packet (include `SRM=Enable` if accepted, or
                            // omit the SRM header if declined).
                            self.srm_state = SrmState::Negotiating { negotiated_srm };
                        }
                    }
                };
                Ok(OperationRequest::GetApplicationInfo(request_headers))
            }
            State::Request { headers } if code == OpCode::GetFinal => {
                headers.try_append(HeaderSet::from(request))?;
                // Update the current SRM status if it hasn't been negotiated yet.
                if let SrmState::NotNegotiated { srm_supported } = self.srm_state {
                    if let Some(negotiated_srm) =
                        Self::check_headers_for_srm(srm_supported, &headers)
                    {
                        // The peer is requesting to update the SRM status. Finalize negotiation in
                        // the next response packet (include `SRM=Enable` if accepted, or omit the
                        // SRM header if declined).
                        self.srm_state = SrmState::Negotiating { negotiated_srm };
                    }
                }

                let request_headers = std::mem::replace(headers, HeaderSet::new());
                // This is the final request packet. All request headers have been received and we
                // are ready to get the payload from the application.
                self.state = State::RequestPhaseComplete;
                Ok(OperationRequest::GetApplicationData(request_headers))
            }
            State::Response { can_send, .. } if code == OpCode::GetFinal => {
                *can_send = true;
                Ok(OperationRequest::None)
            }
            State::Response { .. } if code == OpCode::Get && srm_enabled => {
                // Per GOEP v2.1.1 Section 5.6.1, ignore unexpected GET requests while SRM is enabled.
                Ok(OperationRequest::None)
            }
            State::Response { .. } => {
                // The failure response ends the operation. See OBEX 1.5 Section 3.2.
                self.state = State::Complete;
                Err(Error::operation(OpCode::Get, "received invalid request"))
            }
            _ => Err(Error::operation(OpCode::Get, "received invalid request")),
        }
    }

    fn handle_application_result(
        &mut self,
        result: Result<ApplicationResponse, ObexOperationError>,
    ) -> Result<Option<ResponsePacket>, Error> {
        let response = match result {
            Ok(response) => response,
            Err((code, response_headers)) => {
                trace!("Application rejected GET request: {code:?}");
                self.state = State::Complete;
                return Ok(Some(ResponsePacket::new_get(code, response_headers)));
            }
        };

        match response {
            ApplicationResponse::GetInfo(mut response_headers) => {
                if !matches!(self.state, State::Request { .. }) {
                    return Err(Error::operation(OpCode::Get, "GetInfo response in invalid state"));
                }
                self.maybe_add_srm_header(&mut response_headers)?;
                Ok(Some(ResponsePacket::new_get(ResponseCode::Continue, response_headers)))
            }
            ApplicationResponse::GetData(mut response) => {
                if !matches!(self.state, State::RequestPhaseComplete) {
                    return Err(Error::operation(
                        OpCode::Get,
                        "Get response before request phase complete",
                    ));
                }
                if response.headers.contains_header(&HeaderIdentifier::Body)
                    || response.headers.contains_header(&HeaderIdentifier::EndOfBody)
                {
                    return Err(Error::operation(
                        OpCode::Get,
                        "GET response headers cannot contain Body or EndOfBody",
                    ));
                }

                // Merge any negotiated SRM=Enable header into packet 1 so that its encoded length is
                // accounted for and non-body headers stay in the initial response per MAP v1.4.2
                // Section 6.3.2.
                self.maybe_add_srm_header(&mut response.headers)?;
                let stream = GetResponseStream::new(self.max_headers_size, response)?;
                self.state = State::Response { stream, can_send: true };
                Ok(None)
            }
            ApplicationResponse::Put(_) => {
                Err(Error::operation(OpCode::Get, "invalid application response to GET request"))
            }
        }
    }

    async fn next_response(&mut self) -> Result<Option<ResponsePacket>, Error> {
        let srm_enabled = self.srm_status() == SingleResponseMode::Enable;
        let State::Response { stream, can_send: can_send @ true } = &mut self.state else {
            return Ok(None);
        };

        let Some(packet) = stream.next_packet().await? else {
            self.state = State::Complete;
            return Ok(None);
        };
        // Without SRM, the peer must request each packet with a GET_FINAL.
        *can_send = srm_enabled;
        if stream.is_terminated() {
            self.state = State::Complete;
        }
        Ok(Some(packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use futures::channel::mpsc;
    use futures::{FutureExt, stream};

    use crate::header::header_set::{expect_body, expect_end_of_body};
    use crate::server::handler::new_operation_error;

    fn bytes(start_idx: usize, end_idx: usize) -> Vec<u8> {
        // NOTE: In practice this can result in unexpected behavior if `start_idx` and `end_idx`
        // are too large.
        let s = start_idx as u8;
        let e = end_idx as u8;
        (s..e).collect::<Vec<u8>>()
    }

    /// Accepts the GET request with the provided `response`.
    #[track_caller]
    fn accept(operation: &mut GetOperation, response: GetResponse) {
        let packet = operation
            .handle_application_result(Ok(ApplicationResponse::GetData(response)))
            .expect("valid response");
        assert!(packet.is_none());
    }

    /// Returns the next response packet, requesting it with a GET_FINAL if needed.
    async fn next_packet(operation: &mut GetOperation) -> ResponsePacket {
        if let Some(packet) = operation.next_response().await.expect("valid packet") {
            return packet;
        }
        let request = RequestPacket::new_get_final(HeaderSet::new());
        assert_matches!(operation.handle_peer_request(request), Ok(OperationRequest::None));
        operation.next_response().await.expect("valid packet").expect("has packet")
    }

    async fn collect_responses(operation: &mut GetOperation) -> Vec<ResponsePacket> {
        let mut packets = Vec::new();
        while !operation.is_complete() {
            let packet = operation
                .next_response()
                .await
                .expect("valid packet")
                .expect("response packet without peer request");
            packets.push(packet);
        }
        packets
    }

    async fn collect_packets(max_headers_size: u16, response: GetResponse) -> Vec<ResponsePacket> {
        let mut stream = GetResponseStream::new(max_headers_size, response).expect("valid");
        let mut packets = Vec::new();
        while let Some(packet) = stream.next_packet().await.expect("valid packet") {
            packets.push(packet);
        }
        assert!(stream.is_terminated());
        assert_matches!(stream.next_packet().await, Ok(None));
        packets
    }

    /// Expects a packet with only informational headers, before the start of the payload.
    #[track_caller]
    fn expect_headers_only_continue(packet: &ResponsePacket) {
        assert_eq!(*packet.code(), ResponseCode::Continue);
        assert!(packet.headers().contains_header(&HeaderIdentifier::Who));
        assert!(!packet.headers().contains_header(&HeaderIdentifier::Body));
        assert!(!packet.headers().contains_header(&HeaderIdentifier::EndOfBody));
    }

    #[fuchsia::test]
    async fn single_packet_get_operation() {
        let max_packet_size = 50;
        let mut operation = GetOperation::new(max_packet_size, false).expect("valid max");
        assert!(!operation.is_complete());

        // First (and final) request with informational headers.
        let headers = HeaderSet::from_header(Header::name("default"));
        let request = RequestPacket::new_get_final(headers);
        let response1 = operation.handle_peer_request(request).expect("valid request");
        assert_matches!(response1,
            OperationRequest::GetApplicationData(headers)
            if headers.contains_header(&HeaderIdentifier::Name)
        );

        // Application provides the payload. Since the entire payload can fit in a single packet,
        // we expect the operation to be complete after it is returned.
        accept(&mut operation, GetResponse::data(HeaderSet::new(), bytes(0, 25)));
        assert_eq!(operation.srm_status(), SingleResponseMode::Disable);
        let response2 = next_packet(&mut operation).await;
        assert_eq!(*response2.code(), ResponseCode::Ok);
        expect_end_of_body(response2.headers(), bytes(0, 25));
        assert!(operation.is_complete());
    }

    #[fuchsia::test]
    async fn single_packet_bodyless_get_operation() {
        let max_packet_size = 50;
        let mut operation = GetOperation::new(max_packet_size, false).expect("valid max");

        let request = RequestPacket::new_get_final(HeaderSet::from_header(Header::name("default")));
        let response1 = operation.handle_peer_request(request).expect("valid request");
        assert_matches!(response1, OperationRequest::GetApplicationData(_));

        let response_headers = HeaderSet::from_header(Header::Count(7));
        accept(&mut operation, GetResponse::headers_only(response_headers));
        let response2 = next_packet(&mut operation).await;
        assert_eq!(*response2.code(), ResponseCode::Ok);
        assert_eq!(response2.headers().get(&HeaderIdentifier::Count), Some(&Header::Count(7)));
        assert!(!response2.headers().contains_header(&HeaderIdentifier::Body));
        assert!(!response2.headers().contains_header(&HeaderIdentifier::EndOfBody));
        assert!(operation.is_complete());
    }

    #[fuchsia::test]
    async fn multi_packet_get_operation() {
        let max_packet_size = 50;
        let mut operation = GetOperation::new(max_packet_size, false).expect("valid max");
        assert!(!operation.is_complete());

        // First request provides informational headers. Expect to ask the application for a
        // response.
        let headers1 = HeaderSet::from_header(Header::name("foo"));
        let request1 = RequestPacket::new_get(headers1);
        let response1 = operation.handle_peer_request(request1).expect("valid request");
        assert_matches!(response1, OperationRequest::GetApplicationInfo(headers) if headers.contains_header(&HeaderIdentifier::Name));

        // Application responds with a header - expect to handle it and return a single outgoing
        // packet to be sent to the peer.
        let info_headers = HeaderSet::from_header(Header::Description("ok".into()));
        let response2 = operation
            .handle_application_result(ApplicationResponse::accept_get_info(info_headers))
            .expect("valid request")
            .expect("immediate response");
        assert_eq!(*response2.code(), ResponseCode::Continue);
        assert!(response2.headers().contains_header(&HeaderIdentifier::Description));

        // Peer sends a final request with more informational headers. Expect to ask the profile
        // application for the user data payload. The received informational headers should also be
        // relayed.
        let headers3 = HeaderSet::from_header(Header::Type("text/x-vCard".into()));
        let request3 = RequestPacket::new_get_final(headers3);
        let response3 = operation.handle_peer_request(request3).expect("valid request");
        assert_matches!(response3,
            OperationRequest::GetApplicationData(headers)
            if headers.contains_header(&HeaderIdentifier::Type)
        );

        // After providing the payload, we expect the first response packet to contain the
        // response headers and the first chunk of the payload since it cannot entirely fit in
        // `max_packet_size`.
        // The `response_headers` has an encoded size of 33 bytes. This leaves 17 bytes for the
        // first chunk of user data, of which 6 bytes are allocated to the prefix.
        let payload = bytes(0, 200);
        let response_headers = HeaderSet::from_header(Header::Description("random payload".into()));
        accept(&mut operation, GetResponse::data(response_headers, payload));
        assert_eq!(operation.srm_status(), SingleResponseMode::Disable);

        let first = next_packet(&mut operation).await;
        assert_eq!(*first.code(), ResponseCode::Continue);
        expect_body(first.headers(), bytes(0, 11));

        // Peer will keep asking for payload until finished.
        // Each data chunk will be 44 bytes long (max 50 - 6 byte prefix)
        let expected_bytes =
            vec![bytes(11, 55), bytes(55, 99), bytes(99, 143), bytes(143, 187), bytes(187, 200)];
        for (i, expected) in expected_bytes.into_iter().enumerate() {
            let expected_code = if i == 4 { ResponseCode::Ok } else { ResponseCode::Continue };
            let packet = next_packet(&mut operation).await;
            assert_eq!(*packet.code(), expected_code);
            if expected_code == ResponseCode::Ok {
                expect_end_of_body(packet.headers(), expected);
            } else {
                expect_body(packet.headers(), expected);
            }
        }
        assert!(operation.is_complete());
    }

    #[fuchsia::test]
    async fn multi_packet_get_operation_srm_enabled() {
        let max_packet_size = 50;
        let mut operation = GetOperation::new(max_packet_size, true).expect("valid max");
        assert!(!operation.is_complete());
        assert_eq!(operation.srm_status(), SingleResponseMode::Disable);

        // First request provides a Name and SRM enable request. Expect to ask application and
        // eventually reply positively to negotiate SRM.
        let headers1 =
            HeaderSet::from_headers(vec![Header::name("foo"), SingleResponseMode::Enable.into()])
                .unwrap();
        let request1 = RequestPacket::new_get(headers1);
        let response1 = operation.handle_peer_request(request1).expect("valid request");
        assert_matches!(response1, OperationRequest::GetApplicationInfo(headers) if headers.contains_header(&HeaderIdentifier::Name));

        // Application responds with a header - expect to return a single outgoing packet to be sent
        // to the peer which contains the SRM header.
        let info_headers = HeaderSet::from_header(Header::Description("ok".into()));
        let response2 = operation
            .handle_application_result(ApplicationResponse::accept_get_info(info_headers))
            .expect("valid request")
            .expect("immediate response");
        assert_eq!(*response2.code(), ResponseCode::Continue);
        assert!(response2.headers().contains_header(&HeaderIdentifier::Description));
        assert!(response2.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
        // SRM should be enabled now.
        assert_eq!(operation.srm_status(), SingleResponseMode::Enable);

        // Second (non-final) request from the peer. Don't expect an immediate response since SRM is
        // active.
        let headers3 = HeaderSet::from_header(Header::Description("random payload".into()));
        let request3 = RequestPacket::new_get(headers3);
        let response3 = operation.handle_peer_request(request3).expect("valid request");
        assert_matches!(response3, OperationRequest::None);

        // Third and final request provides a Type header - the request phase is considered complete
        // Expect to ask the profile application for the user data payload with the previous two
        // headers.
        let headers4 = HeaderSet::from_header(Header::Type("text/x-vCard".into()));
        let request4 = RequestPacket::new_get_final(headers4);
        let response4 = operation.handle_peer_request(request4).expect("valid request");
        assert_matches!(response4,
            OperationRequest::GetApplicationData(headers)
            if headers.contains_header(&HeaderIdentifier::Type)
            && headers.contains_header(&HeaderIdentifier::Description)
        );

        // After getting the payload from the application, we expect to send _all_ of the packets
        // subsequently, since SRM is enabled. We expect 4 packets in total due to `max_packet_size`
        // limitations.
        let payload = bytes(0, 100);
        let response_headers = HeaderSet::from_header(Header::Description("random payload".into()));
        accept(&mut operation, GetResponse::data(response_headers, payload));
        assert_eq!(operation.srm_status(), SingleResponseMode::Enable);

        let response_packets = collect_responses(&mut operation).await;
        assert_eq!(response_packets.len(), 4);
        // First packet is special as it contains informational headers & data. `response_headers`
        // takes up 39 bytes when encoded, so only 11 bytes of user data can fit in the packet.
        assert_eq!(*response_packets[0].code(), ResponseCode::Continue);
        expect_body(response_packets[0].headers(), bytes(0, 11));

        // Each subsequent data chunk will be 44 bytes long (max 50 - 3 bytes for response prefix
        // - 3 bytes for header prefix).
        let expected_bytes = [bytes(11, 55), bytes(55, 99), bytes(99, 100)];
        for (i, expected) in expected_bytes.into_iter().enumerate() {
            // Skip the first packet since it's validated outside of the loop.
            let idx = i + 1;
            // Last packet has a code of `Ok`.
            let expected_code = if idx == 3 { ResponseCode::Ok } else { ResponseCode::Continue };
            assert_eq!(*response_packets[idx].code(), expected_code);
            if expected_code == ResponseCode::Ok {
                expect_end_of_body(response_packets[idx].headers(), expected);
            } else {
                expect_body(response_packets[idx].headers(), expected);
            }
        }

        // The operation is considered complete after this.
        assert!(operation.is_complete());
    }

    // While unusual, it's valid for the peer to request SRM on the GetFinal packet. We should
    // handle this and send the remaining data chunks after the first response.
    #[fuchsia::test]
    async fn srm_enable_request_during_get_final_success() {
        let max_packet_size = 50;
        let mut operation = GetOperation::new(max_packet_size, true).expect("valid max");

        // First (and final) request contains a SRM enable request. Expect to get the data from
        // the application and respond.

        let headers1 = HeaderSet::from_header(SingleResponseMode::Enable.into());
        let request1 = RequestPacket::new_get_final(headers1);
        let response1 = operation.handle_peer_request(request1).expect("valid request");
        assert_matches!(response1, OperationRequest::GetApplicationData(_));

        // SRM=Enable and informational headers are merged directly into the first packet.
        let payload = bytes(0, 90);
        let response_headers = HeaderSet::from_header(Header::Description("random payload".into()));
        accept(&mut operation, GetResponse::data(response_headers, payload));
        assert_eq!(operation.srm_status(), SingleResponseMode::Enable);

        let response_packets = collect_responses(&mut operation).await;
        assert_eq!(response_packets.len(), 3);
        assert_eq!(*response_packets[0].code(), ResponseCode::Continue);
        assert_eq!(
            response_packets[0].headers().get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        assert!(response_packets[0].headers().contains_header(&HeaderIdentifier::Description));

        // Packet 0 carries Description (33 bytes), SRM=Enable (2 bytes), and 3-byte Body prefix,
        // leaving 47 - 38 = 9 bytes in packet 0, 44 bytes in packet 1, and 37 bytes in packet 2.
        expect_body(response_packets[0].headers(), bytes(0, 9));
        assert_eq!(*response_packets[1].code(), ResponseCode::Continue);
        expect_body(response_packets[1].headers(), bytes(9, 53));
        assert_eq!(*response_packets[2].code(), ResponseCode::Ok);
        expect_end_of_body(response_packets[2].headers(), bytes(53, 90));
    }

    #[fuchsia::test]
    async fn srm_enable_request_during_single_packet_and_bodyless_get_final_success() {
        // Single-packet response completes in one Ok packet with SRM=Enable, headers, and EndOfBody.
        let mut op = GetOperation::new(100, true).expect("valid max");
        let req =
            RequestPacket::new_get_final(HeaderSet::from_header(SingleResponseMode::Enable.into()));
        assert_matches!(op.handle_peer_request(req), Ok(OperationRequest::GetApplicationData(_)));
        accept(
            &mut op,
            GetResponse::data(
                HeaderSet::from_header(Header::Description("info".into())),
                vec![1, 2, 3],
            ),
        );
        assert_eq!(op.srm_status(), SingleResponseMode::Enable);
        let packets = collect_responses(&mut op).await;
        assert_eq!(packets.len(), 1);
        assert_eq!(*packets[0].code(), ResponseCode::Ok);
        assert_eq!(
            packets[0].headers().get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        assert!(packets[0].headers().contains_header(&HeaderIdentifier::Description));
        expect_end_of_body(packets[0].headers(), vec![1, 2, 3]);

        // Bodyless response completes in one Ok packet with SRM=Enable + headers and no EndOfBody.
        let mut op_empty = GetOperation::new(100, true).expect("valid max");
        let req_empty =
            RequestPacket::new_get_final(HeaderSet::from_header(SingleResponseMode::Enable.into()));
        assert_matches!(
            op_empty.handle_peer_request(req_empty),
            Ok(OperationRequest::GetApplicationData(_))
        );
        accept(
            &mut op_empty,
            GetResponse::headers_only(HeaderSet::from_header(Header::Description("info".into()))),
        );
        assert_eq!(op_empty.srm_status(), SingleResponseMode::Enable);
        let packets_empty = collect_responses(&mut op_empty).await;
        assert_eq!(packets_empty.len(), 1);
        assert_eq!(*packets_empty[0].code(), ResponseCode::Ok);
        assert_eq!(
            packets_empty[0].headers().get(&HeaderIdentifier::SingleResponseMode),
            Some(&Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        assert!(packets_empty[0].headers().contains_header(&HeaderIdentifier::Description));
        assert!(!packets_empty[0].headers().contains_header(&HeaderIdentifier::Body));
        assert!(!packets_empty[0].headers().contains_header(&HeaderIdentifier::EndOfBody));
    }

    #[fuchsia::test]
    async fn srm_disable_request_during_get_final_success() {
        let max_packet_size = 50;
        let mut operation = GetOperation::new(max_packet_size, false).expect("valid max");

        // First (and final) request contains a SRM enable request. Expect to get the data from
        // the application and respond.
        let headers1 = HeaderSet::from_header(SingleResponseMode::Enable.into());
        let request1 = RequestPacket::new_get_final(headers1);
        let response1 = operation.handle_peer_request(request1).expect("valid request");
        assert_matches!(response1, OperationRequest::GetApplicationData(_));
        assert!(!operation.is_complete());

        // When SRM is declined, omit the SRM header and immediately send the first data packet.
        accept(&mut operation, GetResponse::data(HeaderSet::new(), bytes(0, 90)));
        assert_eq!(operation.srm_status(), SingleResponseMode::Disable);

        let first = next_packet(&mut operation).await;
        assert_eq!(*first.code(), ResponseCode::Continue);
        assert!(!first.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
        expect_body(first.headers(), bytes(0, 44));

        // Because SRM is disabled, the peer issues GETFINAL requests for the remaining chunks.

        let second = next_packet(&mut operation).await;
        assert_eq!(*second.code(), ResponseCode::Continue);
        expect_body(second.headers(), bytes(44, 88));

        let third = next_packet(&mut operation).await;
        assert_eq!(*third.code(), ResponseCode::Ok);
        expect_end_of_body(third.headers(), bytes(88, 90));
        assert!(operation.is_complete());
    }

    #[fuchsia::test]
    async fn srm_disable_request_during_get_final_preserves_response_headers() {
        let max_packet_size = 50;
        let mut operation = GetOperation::new(max_packet_size, false).expect("valid max");

        let headers1 = HeaderSet::from_header(SingleResponseMode::Enable.into());
        let request1 = RequestPacket::new_get_final(headers1);
        let _ = operation.handle_peer_request(request1).expect("valid request");

        // Declining SRM omits the SRM header and places informational headers + first body chunk
        // in packet 0 (47 - 29 - 3 = 15 bytes).
        let response_headers = HeaderSet::from_header(Header::Description("payload info".into()));
        accept(&mut operation, GetResponse::data(response_headers, bytes(0, 30)));
        assert_eq!(operation.srm_status(), SingleResponseMode::Disable);

        let packet1 = next_packet(&mut operation).await;
        assert_eq!(*packet1.code(), ResponseCode::Continue);
        assert!(!packet1.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
        assert_eq!(
            packet1.headers().get(&HeaderIdentifier::Description),
            Some(&Header::Description("payload info".into()))
        );
        expect_body(packet1.headers(), bytes(0, 15));
        assert!(!operation.is_complete());

        let packet2 = next_packet(&mut operation).await;
        assert_eq!(*packet2.code(), ResponseCode::Ok);
        assert!(!packet2.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
        assert!(!packet2.headers().contains_header(&HeaderIdentifier::Description));
        expect_end_of_body(packet2.headers(), bytes(15, 30));
        assert!(operation.is_complete());
    }

    #[fuchsia::test]
    async fn srm_declined_during_bodyless_and_multi_packet_get_omits_srm_header() {
        // 1. Single-packet bodyless GET_FINAL where SRM is declined locally or disabled by peer.
        for (srm_supported, peer_srm) in
            [(false, SingleResponseMode::Enable), (true, SingleResponseMode::Disable)]
        {
            let mut op = GetOperation::new(50, srm_supported).expect("valid max");
            let req = RequestPacket::new_get_final(HeaderSet::from_header(peer_srm.into()));
            assert_matches!(
                op.handle_peer_request(req),
                Ok(OperationRequest::GetApplicationData(_))
            );
            accept(&mut op, GetResponse::headers_only(HeaderSet::from_header(Header::Count(7))));
            assert_eq!(op.srm_status(), SingleResponseMode::Disable);
            let packets = collect_responses(&mut op).await;
            assert_eq!(packets.len(), 1);
            assert_eq!(*packets[0].code(), ResponseCode::Ok);
            assert_eq!(packets[0].headers().get(&HeaderIdentifier::Count), Some(&Header::Count(7)));
            assert!(!packets[0].headers().contains_header(&HeaderIdentifier::SingleResponseMode));
            assert!(!packets[0].headers().contains_header(&HeaderIdentifier::Body));
            assert!(!packets[0].headers().contains_header(&HeaderIdentifier::EndOfBody));
        }

        // 2. Multi-packet GET [SRM=Enable] -> GET_FINAL with bodyless response when SRM unsupported.
        let mut op_multi = GetOperation::new(50, false).expect("valid max");
        assert_matches!(
            op_multi.handle_peer_request(RequestPacket::new_get(HeaderSet::from_header(
                SingleResponseMode::Enable.into()
            ))),
            Ok(OperationRequest::GetApplicationInfo(_))
        );
        let info_packet = op_multi
            .handle_application_result(ApplicationResponse::accept_get_info(HeaderSet::new()))
            .expect("valid info")
            .expect("immediate response");
        assert_eq!(*info_packet.code(), ResponseCode::Continue);
        assert!(!info_packet.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
        assert_matches!(
            op_multi.handle_peer_request(RequestPacket::new_get_final(HeaderSet::new())),
            Ok(OperationRequest::GetApplicationData(_))
        );
        accept(&mut op_multi, GetResponse::headers_only(HeaderSet::from_header(Header::Count(3))));
        let final_packets = collect_responses(&mut op_multi).await;
        assert_eq!(final_packets.len(), 1);
        assert_eq!(*final_packets[0].code(), ResponseCode::Ok);
        assert_eq!(
            final_packets[0].headers().get(&HeaderIdentifier::Count),
            Some(&Header::Count(3))
        );
        assert!(!final_packets[0].headers().contains_header(&HeaderIdentifier::Body));
        assert!(!final_packets[0].headers().contains_header(&HeaderIdentifier::EndOfBody));
    }

    #[fuchsia::test]
    fn application_rejects_request_success() {
        let mut operation = GetOperation::new_at_state(10, State::RequestPhaseComplete);
        let headers = HeaderSet::from_header(Header::Description("not allowed today".into()));
        let response = operation
            .handle_application_result(Err((ResponseCode::Forbidden, headers)))
            .expect("rejection is ok")
            .expect("immediate response");
        assert_eq!(*response.code(), ResponseCode::Forbidden);
        assert!(response.headers().contains_header(&HeaderIdentifier::Description));
        assert!(operation.is_complete());
    }

    #[fuchsia::test]
    fn handle_application_result_error() {
        let max_packet_size = 15;
        // Receiving the application data response before the request phase is complete is an Error.
        let mut operation = GetOperation::new(max_packet_size, false).expect("valid max");
        assert_matches!(
            operation.handle_application_result(Ok(ApplicationResponse::GetData(
                GetResponse::data(HeaderSet::new(), vec![1, 2, 3])
            ))),
            Err(Error::OperationError { .. })
        );

        // Receiving the application info response after the request phase is complete is an Error.
        let mut operation = GetOperation::new_at_state(10, State::RequestPhaseComplete);
        assert_matches!(
            operation
                .handle_application_result(ApplicationResponse::accept_get_info(HeaderSet::new())),
            Err(Error::OperationError { .. })
        );
    }

    #[fuchsia::test]
    fn application_response_with_body_or_end_of_body_headers_is_error() {
        for body_header in [Header::Body(vec![1]), Header::EndOfBody(vec![1])] {
            let headers = HeaderSet::from_header(body_header);
            let responses = [
                GetResponse::data(headers.clone(), vec![2]),
                GetResponse::headers_only(headers.clone()),
                GetResponse::stream(headers, stream::iter([Ok(vec![2])])),
            ];
            for response in responses {
                let mut operation = GetOperation::new_at_state(50, State::RequestPhaseComplete);
                assert_matches!(
                    operation.handle_application_result(Ok(ApplicationResponse::GetData(response))),
                    Err(Error::OperationError { .. })
                );
            }
        }
    }

    #[fuchsia::test]
    fn non_get_request_is_error() {
        let mut operation = GetOperation::new(50, false).expect("valid max");
        let random_request1 = RequestPacket::new_put(HeaderSet::new());
        assert_matches!(
            operation.handle_peer_request(random_request1),
            Err(Error::OperationError { .. })
        );

        let random_request2 = RequestPacket::new_disconnect(HeaderSet::new());
        assert_matches!(
            operation.handle_peer_request(random_request2),
            Err(Error::OperationError { .. })
        );
    }

    #[fuchsia::test]
    fn get_request_invalid_state_is_error() {
        let random_headers = HeaderSet::from_header(Header::name("foo"));

        // Receiving another GET request while we are waiting for the application to accept is an
        // Error.
        let mut operation1 = GetOperation::new_at_state(10, State::RequestPhaseComplete);
        let request1 = RequestPacket::new_get(random_headers.clone());
        assert_matches!(
            operation1.handle_peer_request(request1),
            Err(Error::OperationError { .. })
        );

        // Receiving a GET request when the operation is complete is an Error.
        let mut operation2 = GetOperation::new_at_state(10, State::Complete);
        let request2 = RequestPacket::new_get(random_headers);
        assert_matches!(
            operation2.handle_peer_request(request2),
            Err(Error::OperationError { .. })
        );
    }

    #[fuchsia::test]
    fn invalid_response_stream_size_is_error() {
        // Each packet must fit more than the 3-byte prefix of a Body/EndOfBody header.
        for max_headers_size in [0, 2, 3] {
            let response = GetResponse::data(HeaderSet::new(), vec![1]);
            assert_matches!(
                GetResponseStream::new(max_headers_size, response),
                Err(Error::OperationError { .. })
            );
        }

        // The informational headers must fit in the first packet, with or without a payload.
        let large_headers = HeaderSet::from_header(Header::Who(vec![1; 20]));
        for response in [
            GetResponse::headers_only(large_headers.clone()),
            GetResponse::data(large_headers, vec![1]),
        ] {
            assert_matches!(
                GetResponseStream::new(10, response),
                Err(Error::OperationError { .. })
            );
        }
    }

    #[fuchsia::test]
    async fn empty_payload_sends_empty_end_of_body() {
        for response in [
            GetResponse::data(HeaderSet::new(), vec![]),
            GetResponse::stream(HeaderSet::new(), stream::empty()),
            GetResponse::stream(HeaderSet::new(), stream::iter([Ok(vec![]), Ok(vec![])])),
        ] {
            let packets = collect_packets(50, response).await;
            assert_eq!(packets.len(), 1);
            assert_eq!(*packets[0].code(), ResponseCode::Ok);
            expect_end_of_body(packets[0].headers(), vec![]);
        }
    }

    #[fuchsia::test]
    async fn payload_starts_in_second_packet_when_headers_fill_first() {
        // The headers leave 2 or 3 bytes in the first packet, neither of which fits any data.
        for who in [vec![1, 2, 3, 4, 5], vec![1, 2, 3, 4]] {
            let headers = HeaderSet::from_header(Header::Who(who));

            let response = GetResponse::data(headers.clone(), bytes(0, 10));
            let packets = collect_packets(10, response).await;
            assert_eq!(packets.len(), 3);
            expect_headers_only_continue(&packets[0]);
            assert_eq!(*packets[1].code(), ResponseCode::Continue);
            expect_body(packets[1].headers(), bytes(0, 7));
            assert_eq!(*packets[2].code(), ResponseCode::Ok);
            expect_end_of_body(packets[2].headers(), bytes(7, 10));

            // Three bytes fit an empty EndOfBody, but two do not.
            let fits = headers.encoded_len() == 7;
            let packets = collect_packets(10, GetResponse::data(headers, vec![])).await;
            assert_eq!(packets.len(), if fits { 1 } else { 2 });
            if !fits {
                expect_headers_only_continue(&packets[0]);
            }
            let last = packets.last().unwrap();
            assert_eq!(*last.code(), ResponseCode::Ok);
            expect_end_of_body(last.headers(), vec![]);
        }
    }

    #[fuchsia::test]
    async fn stream_error_cannot_continue_or_complete_get_successfully() {
        for code in [
            ResponseCode::Continue,
            ResponseCode::Ok,
            ResponseCode::Created,
            ResponseCode::PartialContent,
        ] {
            let mut op = GetOperation::new_at_state(50, State::RequestPhaseComplete);
            let chunks = stream::iter([Err((code, HeaderSet::new())), Ok(vec![1])]);
            accept(&mut op, GetResponse::stream(HeaderSet::new(), chunks));
            let packet = next_packet(&mut op).await;
            assert_eq!(*packet.code(), ResponseCode::InternalServerError);
            assert!(op.is_complete());
        }
    }

    #[fuchsia::test]
    async fn chunk_sizes_do_not_affect_packets() {
        // Each packet fits 7 bytes of data. Chunks are merged and split to fill each packet, and the
        // payload ends exactly at a packet boundary.
        let chunks = [
            Ok(vec![]),
            Ok(bytes(0, 3)),
            Ok(vec![]),
            Ok(bytes(3, 6)),
            Ok(bytes(6, 18)),
            Ok(bytes(18, 21)),
        ];
        for response in [
            GetResponse::stream(HeaderSet::new(), stream::iter(chunks)),
            GetResponse::data(HeaderSet::new(), bytes(0, 21)),
        ] {
            let packets = collect_packets(10, response).await;
            assert_eq!(packets.len(), 3);
            assert_eq!(*packets[0].code(), ResponseCode::Continue);
            expect_body(packets[0].headers(), bytes(0, 7));
            assert_eq!(*packets[1].code(), ResponseCode::Continue);
            expect_body(packets[1].headers(), bytes(7, 14));
            assert_eq!(*packets[2].code(), ResponseCode::Ok);
            expect_end_of_body(packets[2].headers(), bytes(14, 21));
        }
    }

    #[fuchsia::test]
    async fn cancelled_next_packet_does_not_lose_data() {
        let (sender, receiver) = mpsc::unbounded();
        let headers = HeaderSet::from_header(Header::Count(1));
        let mut stream =
            GetResponseStream::new(50, GetResponse::stream(headers, receiver)).expect("valid");

        // Drop the future after it has received some of the payload.
        sender.unbounded_send(Ok(bytes(0, 5))).expect("can send");
        assert_matches!(stream.next_packet().now_or_never(), None);

        sender.unbounded_send(Ok(bytes(5, 10))).expect("can send");
        drop(sender);
        let packet = stream.next_packet().await.expect("valid packet").expect("has packet");
        assert_eq!(*packet.code(), ResponseCode::Ok);
        assert!(stream.is_terminated());
        assert_matches!(stream.next_packet().await, Ok(None));
        assert_eq!(packet.headers().get(&HeaderIdentifier::Count), Some(&Header::Count(1)));
        expect_end_of_body(packet.headers(), bytes(0, 10));
    }

    #[fuchsia::test]
    async fn streaming_error_on_packet_1_omits_srm_header() {
        // Per GOEP v2.1.1 Section 5.6.1 (GET response table, C2), SRM=Enable must not be sent in a failure
        // response.
        let mut op = GetOperation::new(50, true).expect("valid max");
        let req =
            RequestPacket::new_get_final(HeaderSet::from_header(SingleResponseMode::Enable.into()));
        assert_matches!(op.handle_peer_request(req), Ok(OperationRequest::GetApplicationData(_)));

        let err_stream = stream::iter([Err(new_operation_error(
            ResponseCode::ServiceUnavailable,
            "provider down",
        ))]);
        accept(&mut op, GetResponse::stream(HeaderSet::from_header(Header::Count(1)), err_stream));
        let packet = next_packet(&mut op).await;
        assert_eq!(*packet.code(), ResponseCode::ServiceUnavailable);
        assert!(!packet.headers().contains_header(&HeaderIdentifier::SingleResponseMode));
        assert!(!packet.headers().contains_header(&HeaderIdentifier::Count));
        assert_eq!(
            packet.headers().get(&HeaderIdentifier::Description),
            Some(&Header::Description("provider down".into()))
        );
        assert!(op.is_complete());
    }

    #[fuchsia::test]
    async fn oversized_error_headers_are_omitted() {
        let chunks = [
            Ok(bytes(0, 8)),
            Err(new_operation_error(ResponseCode::InternalServerError, "read failed")),
        ];
        let response = GetResponse::stream(HeaderSet::new(), stream::iter(chunks));
        let packets = collect_packets(10, response).await;
        assert_eq!(packets.len(), 2);
        assert_eq!(*packets[0].code(), ResponseCode::Continue);
        expect_body(packets[0].headers(), bytes(0, 7));
        assert_eq!(*packets[1].code(), ResponseCode::InternalServerError);
        assert!(packets[1].headers().is_empty());
    }

    #[fuchsia::test]
    async fn next_response_is_paced_by_srm() {
        for srm in [SingleResponseMode::Disable, SingleResponseMode::Enable] {
            let mut operation = GetOperation::new(13, true).expect("valid max");
            // Nothing to send before the application accepts the request.
            assert_matches!(operation.next_response().await, Ok(None));
            let request = RequestPacket::new_get_final(HeaderSet::from_header(srm.into()));
            assert_matches!(
                operation.handle_peer_request(request),
                Ok(OperationRequest::GetApplicationData(_))
            );
            assert_matches!(operation.next_response().await, Ok(None));

            accept(&mut operation, GetResponse::data(HeaderSet::new(), bytes(0, 10)));
            assert_matches!(operation.next_response().await, Ok(Some(_)));
            assert!(!operation.is_complete());
            if srm == SingleResponseMode::Disable {
                // The next packet is only available after the peer requests it.
                assert_matches!(operation.next_response().await, Ok(None));
                let request = RequestPacket::new_get_final(HeaderSet::new());
                assert_matches!(operation.handle_peer_request(request), Ok(OperationRequest::None));
            }
            assert_matches!(operation.next_response().await, Ok(Some(_)));
            assert!(operation.is_complete());
            assert_matches!(operation.next_response().await, Ok(None));
        }
    }

    #[fuchsia::test]
    async fn non_get_final_request_in_response_phase_ends_operation() {
        let mut operation = GetOperation::new_at_state(13, State::RequestPhaseComplete);
        accept(&mut operation, GetResponse::data(HeaderSet::new(), bytes(0, 10)));
        assert_matches!(operation.next_response().await, Ok(Some(_)));

        let request = RequestPacket::new_get(HeaderSet::new());
        assert_matches!(operation.handle_peer_request(request), Err(Error::OperationError { .. }));
        assert!(operation.is_complete());
        assert_matches!(operation.next_response().await, Ok(None));
    }

    #[fuchsia::test]
    async fn unexpected_get_request_in_srm_response_phase_is_ignored() {
        let mut operation = GetOperation::new(13, true).expect("valid max");
        let request =
            RequestPacket::new_get_final(HeaderSet::from_header(SingleResponseMode::Enable.into()));
        assert_matches!(
            operation.handle_peer_request(request),
            Ok(OperationRequest::GetApplicationData(_))
        );
        accept(&mut operation, GetResponse::data(HeaderSet::new(), bytes(0, 10)));
        assert_matches!(operation.next_response().await, Ok(Some(_)));
        assert!(!operation.is_complete());

        // Unexpected non-final GET during SRM response phase is ignored per GOEP v2.1.1 §5.6.1.
        assert_matches!(
            operation.handle_peer_request(RequestPacket::new_get(HeaderSet::new())),
            Ok(OperationRequest::None)
        );
        assert!(!operation.is_complete());
        let final_packet = operation.next_response().await.expect("valid").expect("has packet");
        assert_eq!(*final_packet.code(), ResponseCode::Ok);
        assert!(operation.is_complete());
    }

    #[fuchsia::test]
    fn get_operation_new_below_min_packet_size_is_error() {
        assert_matches!(
            GetOperation::new(2, false).err(),
            Some(Error::PacketTooLarge { size: ResponsePacket::MIN_PACKET_SIZE, max: 2 })
        );
        assert!(GetOperation::new(ResponsePacket::MIN_PACKET_SIZE as u16, false).is_ok());
    }
}
