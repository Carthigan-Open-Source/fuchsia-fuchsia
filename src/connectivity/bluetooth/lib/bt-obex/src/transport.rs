// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bt_channel::Channel;
use futures::{SinkExt, StreamExt};
use log::{info, trace};
use packet_encoding::Encodable;

use crate::error::{Error, PacketError};
use crate::operation::{MAX_PACKET_SIZE, MIN_MAX_PACKET_SIZE, OpCode, ResponsePacket};

/// Returns the maximum packet size that will be used for the OBEX session.
/// `transport_max` is the maximum size that the underlying transport (e.g. L2CAP, RFCOMM) supports.
fn max_packet_size_from_transport(transport_max: usize) -> u16 {
    let bounded = transport_max.clamp(MIN_MAX_PACKET_SIZE, MAX_PACKET_SIZE);
    bounded.try_into().expect("bounded by u16 max")
}

/// The underlying communication protocol used for the OBEX transport.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum TransportType {
    L2cap,
    Rfcomm,
}

impl TransportType {
    pub fn srm_supported(&self) -> bool {
        match &self {
            // Per GOEP Section 7.1, SRM can be used with the L2CAP transport.
            Self::L2cap => true,
            // Neither the OBEX nor GOEP specifications explicitly state that SRM cannot be used
            // with the RFCOMM transport. However, all qualification tests and spec language
            // suggest that SRM is to be used only on the L2CAP transport.
            Self::Rfcomm => false,
        }
    }
}

/// Holds the underlying RFCOMM or L2CAP transport for an OBEX session.
#[derive(Debug)]
pub(crate) struct ObexTransport<C> {
    /// The L2CAP or RFCOMM connection to the remote peer.
    channel: C,
    /// The type of transport used in the OBEX connection.
    type_: TransportType,
    /// Maximum inbound OBEX packet size in bytes advertised in CONNECT (OBEX v1.5 §3.4.1.4).
    max_rx_packet_size: u16,
    /// Maximum outbound OBEX packet size in bytes. Initialized from the underlying channel's TX
    /// cap and bounded by the peer's advertised max packet size during CONNECT.
    max_tx_packet_size: u16,
}

impl<C: Channel> ObexTransport<C> {
    pub(crate) fn new(channel: C, type_: TransportType) -> Self {
        let transport_max_tx = channel.max_tx_packet_size();
        let max_rx_packet_size = max_packet_size_from_transport(transport_max_tx);
        let max_tx_packet_size = u16::try_from(transport_max_tx).unwrap_or(u16::MAX);
        Self { channel, type_, max_rx_packet_size, max_tx_packet_size }
    }

    /// Returns true if this transport supports the Single Response Mode (SRM) feature.
    pub(crate) fn srm_supported(&self) -> bool {
        self.type_.srm_supported()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.channel.is_closed()
    }

    pub(crate) fn max_rx_packet_size(&self) -> u16 {
        self.max_rx_packet_size
    }

    pub(crate) fn max_tx_packet_size(&self) -> u16 {
        self.max_tx_packet_size
    }

    /// Bounds the outbound packet limit to `min(channel_max_tx, peer_max_rx_packet_size)` without
    /// changing the local RX limit (OBEX v1.5 Section 3.4.1.3).
    pub(crate) fn cap_max_tx_packet_size(&mut self, peer_max_rx_packet_size: u16) {
        let transport_max_tx = u16::try_from(self.channel.max_tx_packet_size()).unwrap_or(u16::MAX);
        self.max_tx_packet_size = transport_max_tx.min(peer_max_rx_packet_size);
        trace!(peer_max_rx_packet_size; "Max TX packet size set to {}", self.max_tx_packet_size);
    }

    #[cfg(test)]
    pub(crate) fn set_max_rx_packet_size(&mut self, max_rx_packet_size: u16) {
        self.max_rx_packet_size = max_rx_packet_size;
    }

    /// Encodes and sends an OBEX packet over the underlying channel.
    /// Returns `Error::PacketTooLarge` if the encoded packet exceeds `max_tx_packet_size`.
    pub(crate) async fn send(
        &mut self,
        data: impl Encodable<Error = PacketError>,
    ) -> Result<(), Error> {
        let len = data.encoded_len();
        let max_tx = usize::from(self.max_tx_packet_size);
        if len > max_tx {
            return Err(Error::packet_too_large(len, max_tx));
        }
        let mut buf = vec![0; len];
        data.encode(&mut buf[..])?;
        self.channel.send(buf).await.map_err(Error::io)
    }

    /// Receives the next raw OBEX packet from the underlying channel.
    /// Returns `None` if the channel has been closed.
    pub(crate) async fn next_raw(&mut self) -> Option<Result<Vec<u8>, Error>> {
        if self.channel.is_terminated() {
            return None;
        }
        self.channel.next().await.map(|res| res.map_err(Error::io))
    }

    /// Attempts to receive and parse an OBEX response packet from the `channel`.
    /// Returns the parsed packet on success, Error otherwise.
    pub(crate) async fn receive_response(&mut self, code: OpCode) -> Result<ResponsePacket, Error> {
        match self.next_raw().await {
            Some(Ok(raw_data)) => {
                let decoded = ResponsePacket::decode(&raw_data[..], code)?;
                trace!("Received response: {decoded:?}");
                Ok(decoded)
            }
            Some(Err(e)) => Err(e),
            None => {
                info!("OBEX transport closed");
                Err(Error::PeerDisconnected)
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use super::*;
    use bt_channel_test_support::{Transport, create_test_channels};
    use fuchsia_bluetooth::types::Channel as FuchsiaChannel;

    use async_test_helpers::expect_stream_item;
    use fuchsia_async as fasync;
    use packet_encoding::Decodable;
    use std::task::Poll;

    use crate::operation::RequestPacket;

    /// Set `srm_supported` to true to build a transport that supports the OBEX SRM feature.
    pub(crate) fn new_transport(
        transport: Transport,
        srm_supported: bool,
    ) -> (ObexTransport<FuchsiaChannel>, FuchsiaChannel) {
        let (local, remote) = create_test_channels(transport);
        let type_ = if srm_supported { TransportType::L2cap } else { TransportType::Rfcomm };
        (ObexTransport::new(local, type_), remote)
    }

    #[derive(Clone)]
    pub struct TestPacket(pub u8);

    impl Encodable for TestPacket {
        type Error = PacketError;
        fn encoded_len(&self) -> usize {
            1
        }
        fn encode(&self, buf: &mut [u8]) -> Result<(), Self::Error> {
            buf[0] = self.0;
            Ok(())
        }
    }

    impl Decodable for TestPacket {
        type Error = PacketError;
        fn decode(buf: &[u8]) -> Result<Self, Self::Error> {
            Ok(TestPacket(buf[0]))
        }
    }

    #[track_caller]
    fn assert_write_initiated(res: Poll<Result<(), zx::Status>>) {
        match res {
            Poll::Ready(Err(e)) => panic!("Write failed: {:?}", e),
            _ => {}
        }
    }

    #[track_caller]
    pub fn reply(
        exec: &mut fasync::TestExecutor,
        channel: &mut FuchsiaChannel,
        response: ResponsePacket,
    ) {
        let mut response_buf = vec![0; response.encoded_len()];
        response.encode(&mut response_buf[..]).expect("can encode response");
        let mut fut = channel.send(response_buf.to_vec());
        assert_write_initiated(exec.run_until_stalled(&mut fut));
    }

    #[track_caller]
    pub fn send_packet<T>(exec: &mut fasync::TestExecutor, channel: &mut FuchsiaChannel, packet: T)
    where
        T: Encodable,
        <T as Encodable>::Error: std::fmt::Debug,
    {
        let mut buf = vec![0; packet.encoded_len()];
        packet.encode(&mut buf[..]).expect("can encode packet");
        let mut fut = channel.send(buf.to_vec());
        assert_write_initiated(exec.run_until_stalled(&mut fut));
    }

    #[track_caller]
    pub fn expect_request<F>(
        exec: &mut fasync::TestExecutor,
        channel: &mut FuchsiaChannel,
        expectation: F,
    ) where
        F: FnOnce(RequestPacket),
    {
        let request_raw = expect_stream_item(exec, channel).expect("request");
        let request = RequestPacket::decode(&request_raw[..]).expect("can decode request");
        expectation(request);
    }

    #[track_caller]
    pub fn expect_response<F>(
        exec: &mut fasync::TestExecutor,
        channel: &mut FuchsiaChannel,
        expectation: F,
        opcode: OpCode,
    ) where
        F: FnOnce(ResponsePacket),
    {
        let request_raw = expect_stream_item(exec, channel).expect("request");
        let request = ResponsePacket::decode(&request_raw[..], opcode).expect("can decode request");
        expectation(request);
    }

    /// Expects a request packet on the `channel` and validates the contents with the provided
    /// `expectation`. Sends a `response` back on the channel.
    #[track_caller]
    pub fn expect_request_and_reply<F>(
        exec: &mut fasync::TestExecutor,
        channel: &mut FuchsiaChannel,
        expectation: F,
        response: ResponsePacket,
    ) where
        F: FnOnce(RequestPacket),
    {
        expect_request(exec, channel, expectation);
        reply(exec, channel, response)
    }

    pub fn expect_code(code: OpCode) -> impl FnOnce(RequestPacket) {
        let f = move |request: RequestPacket| {
            assert_eq!(*request.code(), code);
        };
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_channel_test_support::Transport;
    use test_case::test_case;

    use assert_matches::assert_matches;

    use async_utils::PollExt;
    use fuchsia_async as fasync;
    use std::pin::{Pin, pin};
    use std::task::{Context, Poll};

    use crate::header::{Header, HeaderSet};
    use crate::operation::{RequestPacket, ResponseCode};
    use crate::transport::test_utils::{
        TestPacket, expect_code, expect_request_and_reply, new_transport,
    };

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn send_and_receive(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (mut transport, mut remote) = new_transport(transport, /* srm_supported */ false);

        // Local makes a request
        let request = RequestPacket::new_connect(100, HeaderSet::new());
        {
            let mut send_fut = pin!(transport.send(request));
            exec.run_until_stalled(&mut send_fut)
                .expect("send result ready")
                .expect("can send request");
        }
        // Remote end should receive it - send an example response back.
        let peer_response =
            ResponsePacket::new(ResponseCode::Ok, vec![0x10, 0x00, 0x00, 0xff], HeaderSet::new());
        expect_request_and_reply(
            &mut exec,
            &mut remote,
            expect_code(OpCode::Connect),
            peer_response,
        );
        // Expect it on the ObexTransport
        let receive_fut = transport.receive_response(OpCode::Connect);
        let mut receive_fut = pin!(receive_fut);
        let received_response = exec
            .run_until_stalled(&mut receive_fut)
            .expect("stream item from response")
            .expect("valid response");
        assert_eq!(*received_response.code(), ResponseCode::Ok);
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    async fn send_while_channel_closed_is_error(transport: Transport) {
        let (mut transport, remote) = new_transport(transport, /* srm_supported */ false);
        drop(remote);

        let data = TestPacket(10);
        let send_result = transport.send(data.clone()).await;
        assert_matches!(send_result, Err(Error::IOError(_)));
        // Trying again is still an Error.
        let send_result = transport.send(data.clone()).await;
        assert_matches!(send_result, Err(Error::IOError(_)));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn is_transport_closed(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let (transport, remote) = new_transport(transport, /* srm_supported */ false);
        assert!(!transport.is_closed());

        drop(remote);
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        assert!(transport.is_closed());
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    async fn receive_while_channel_closed_is_error(transport: Transport) {
        let (mut transport, remote) = new_transport(transport, /* srm_supported */ false);
        drop(remote);

        let receive_result = transport.receive_response(OpCode::Connect).await;
        assert_matches!(receive_result, Err(Error::PeerDisconnected));
        // Trying again is handled gracefully - still an Error.
        let receive_result = transport.receive_response(OpCode::Connect).await;
        assert_matches!(receive_result, Err(Error::PeerDisconnected));
    }

    #[fuchsia::test]
    async fn custom_channel_errors_map_to_io_error() {
        #[derive(Debug)]
        struct CustomError;
        impl std::fmt::Display for CustomError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "custom io error")
            }
        }
        impl std::error::Error for CustomError {}

        struct FailingChannel;
        impl futures::stream::Stream for FailingChannel {
            type Item = Result<Vec<u8>, CustomError>;
            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Ready(Some(Err(CustomError)))
            }
        }
        impl futures::stream::FusedStream for FailingChannel {
            fn is_terminated(&self) -> bool {
                false
            }
        }
        impl futures::sink::Sink<Vec<u8>> for FailingChannel {
            type Error = CustomError;
            fn poll_ready(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Err(CustomError))
            }
            fn start_send(self: Pin<&mut Self>, _item: Vec<u8>) -> Result<(), Self::Error> {
                Err(CustomError)
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Err(CustomError))
            }
            fn poll_close(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
        }
        impl Channel for FailingChannel {
            type ChannelError = CustomError;
            fn max_tx_packet_size(&self) -> usize {
                MIN_MAX_PACKET_SIZE
            }
            fn write(&self, _bytes: &[u8]) -> Result<(), Self::ChannelError> {
                Err(CustomError)
            }
            fn is_closed(&self) -> bool {
                false
            }
            fn closed(
                &self,
            ) -> impl std::future::Future<Output = Result<(), Self::ChannelError>> + Send + 'static
            {
                futures::future::pending()
            }
        }

        let mut transport = ObexTransport::new(FailingChannel, TransportType::L2cap);
        assert_matches!(transport.next_raw().await, Some(Err(Error::IOError(_))));
        assert_matches!(transport.receive_response(OpCode::Connect).await, Err(Error::IOError(_)));
        assert_matches!(transport.send(TestPacket(1)).await, Err(Error::IOError(_)));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    async fn next_raw_reads_packet_and_none_when_closed(transport: Transport) {
        let (mut transport, mut remote) = new_transport(transport, /* srm_supported */ false);

        remote.send(vec![0x01, 0x02, 0x03]).await.expect("send raw bytes");
        assert_matches!(transport.next_raw().await, Some(Ok(bytes)) if bytes == vec![0x01, 0x02, 0x03]);

        drop(remote);
        assert_matches!(transport.next_raw().await, None);
        // Polling again after termination still yields None cleanly.
        assert_matches!(transport.next_raw().await, None);
    }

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

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    async fn send_exceeds_max_tx_packet_size_is_error(transport: Transport) {
        let (mut transport, _remote) = new_transport(transport, /* srm_supported */ false);
        transport.cap_max_tx_packet_size(255);

        let large_header = Header::Description("A".repeat(300).into());
        let request = RequestPacket::new_put(HeaderSet::from_header(large_header));
        assert_matches!(
            transport.send(request).await,
            Err(Error::PacketTooLarge { size: 608, max: 255 })
        );
    }

    #[fuchsia::test]
    async fn packet_size_limits_initialized_and_bounded_by_channel() {
        let (local, _remote) =
            bt_channel_test_support::create_test_channels_with_max_tx(Transport::Fidl, 127);
        let mut transport = ObexTransport::new(local, TransportType::Rfcomm);
        // RX limit clamps up to MIN_MAX_PACKET_SIZE; TX limit preserves the raw channel cap.
        assert_eq!(transport.max_rx_packet_size(), MIN_MAX_PACKET_SIZE as u16);
        assert_eq!(transport.max_tx_packet_size(), 127);

        // Capping TX does not raise above channel TX or alter RX.
        transport.cap_max_tx_packet_size(500);
        assert_eq!(transport.max_rx_packet_size(), MIN_MAX_PACKET_SIZE as u16);
        assert_eq!(transport.max_tx_packet_size(), 127);

        transport.cap_max_tx_packet_size(100);
        assert_eq!(transport.max_rx_packet_size(), MIN_MAX_PACKET_SIZE as u16);
        assert_eq!(transport.max_tx_packet_size(), 100);

        // A subsequent CONNECT retry with a larger peer limit is still bounded only by the
        // channel TX cap, not poisoned by an earlier smaller limit.
        transport.cap_max_tx_packet_size(120);
        assert_eq!(transport.max_rx_packet_size(), MIN_MAX_PACKET_SIZE as u16);
        assert_eq!(transport.max_tx_packet_size(), 120);

        // Channel TX > u16::MAX saturates at u16::MAX.
        let (local, _remote) = bt_channel_test_support::create_test_channels_with_max_tx(
            Transport::Fidl,
            usize::from(u16::MAX) + 100,
        );
        let transport = ObexTransport::new(local, TransportType::L2cap);
        assert_eq!(transport.max_rx_packet_size(), u16::MAX);
        assert_eq!(transport.max_tx_packet_size(), u16::MAX);
    }
}
