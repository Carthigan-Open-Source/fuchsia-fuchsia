// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_utils::PollExt;
use bt_rfcomm::frame::mux_commands::MuxCommandMarker;
use bt_rfcomm::frame::{Frame, FrameData, UIHData, UserData};
use bt_rfcomm::{DLCI, Role};
use core::task::{Context, Poll};
use fuchsia_async as fasync;
use futures::channel::mpsc;
use futures::stream::{FusedStream, Stream};
use futures::{Sink, SinkExt, StreamExt, pin_mut};
use packet_encoding::Encodable;
use std::pin::Pin;

use crate::rfcomm::transport::BrEdrChannel;

/// The diagnostics backend used by the RFCOMM Inspect unit tests.
pub mod inspect {
    pub use fuchsia_inspect::{Inspector, Node};
}

/// Error returned by [`FakeChannel`] when the peer endpoint has been closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeChannelError {
    Closed,
}

/// Default maximum TX packet size for [`FakeChannel::create`].
pub const DEFAULT_MAX_TX: usize = 672;

/// In-memory [`BrEdrChannel`] implementation for unit tests.
#[derive(Debug)]
pub struct FakeChannel {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    max_tx_size: usize,
}

impl FakeChannel {
    pub fn create() -> (Self, Self) {
        Self::create_with_max_tx(DEFAULT_MAX_TX)
    }

    pub fn create_with_max_tx(max_tx_size: usize) -> (Self, Self) {
        let (tx1, rx1) = mpsc::unbounded();
        let (tx2, rx2) = mpsc::unbounded();
        (Self { tx: tx1, rx: rx2, max_tx_size }, Self { tx: tx2, rx: rx1, max_tx_size })
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

impl Stream for FakeChannel {
    type Item = Result<Vec<u8>, FakeChannelError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.rx).poll_next(cx).map(|opt| opt.map(Ok))
    }
}

impl FusedStream for FakeChannel {
    fn is_terminated(&self) -> bool {
        self.rx.is_terminated()
    }
}

impl Sink<Vec<u8>> for FakeChannel {
    type Error = FakeChannelError;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if self.tx.is_closed() {
            Poll::Ready(Err(FakeChannelError::Closed))
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn start_send(self: Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
        self.tx.unbounded_send(item).map_err(|_| FakeChannelError::Closed)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.tx.close_channel();
        Poll::Ready(Ok(()))
    }
}

impl BrEdrChannel for FakeChannel {
    type ChannelError = FakeChannelError;
    type Config = ();

    fn max_tx_packet_size(&self) -> usize {
        self.max_tx_size
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Self::ChannelError> {
        self.tx.unbounded_send(bytes.to_vec()).map_err(|_| FakeChannelError::Closed)
    }

    fn config(&self) -> Self::Config {}

    fn create_pair(_config: &Self::Config, max_tx_size: u16) -> (Self, Self) {
        Self::create_with_max_tx(usize::from(max_tx_size))
    }
}

/// Simulates the peer sending an RFCOMM frame over the L2CAP `remote` channel
#[track_caller]
pub fn send_peer_frame<C: BrEdrChannel>(
    exec: &mut fasync::TestExecutor,
    remote: &mut C,
    frame: Frame,
) {
    let mut buf = vec![0; frame.encoded_len()];
    assert!(frame.encode(&mut buf[..]).is_ok());
    let write_fut = remote.send(buf);
    pin_mut!(write_fut);
    match exec.run_until_stalled(&mut write_fut) {
        Poll::Ready(Ok(())) => {}
        x => panic!("Expected write to complete successfully, got {:?}", x),
    }
}

#[track_caller]
fn expect_peer_frame_inner<C: BrEdrChannel>(
    exec: &mut fasync::TestExecutor,
    remote: &mut C,
    credit_based_flow: bool,
) -> Frame {
    let bytes = exec
        .run_until_stalled(&mut remote.next())
        .expect("frame ready")
        .expect("some bytes")
        .expect("ok bytes");
    Frame::parse(Role::Responder, credit_based_flow, &bytes).expect("valid frame")
}

/// Expects a frame to be received by the peer and returns the parsed `Frame`.
#[track_caller]
pub fn expect_peer_frame<C: BrEdrChannel>(
    exec: &mut fasync::TestExecutor,
    remote: &mut C,
) -> Frame {
    expect_peer_frame_inner(exec, remote, /* credit_based_flow= */ false)
}

/// Expects a frame to be received by the peer with credit-based flow control enabled and returns
/// the parsed `Frame`.
#[track_caller]
pub fn expect_peer_frame_with_credits<C: BrEdrChannel>(
    exec: &mut fasync::TestExecutor,
    remote: &mut C,
) -> Frame {
    expect_peer_frame_inner(exec, remote, /* credit_based_flow= */ true)
}

/// Expects a frame to be received by the peer. This expectation does not validate the
/// contents of the data received.
#[track_caller]
pub fn expect_frame_received_by_peer<C: BrEdrChannel>(
    exec: &mut fasync::TestExecutor,
    remote: &mut C,
) {
    let mut remote_fut = Box::pin(remote.next());
    assert!(exec.run_until_stalled(&mut remote_fut).is_ready());
}

pub fn poll_stream<T>(
    exec: &mut fasync::TestExecutor,
    receiver: &mut (impl Stream<Item = T> + Unpin),
) -> Poll<Option<T>> {
    exec.run_until_stalled(&mut receiver.next())
}

#[track_caller]
pub fn expect_ready<T: std::fmt::Debug>(
    exec: &mut fasync::TestExecutor,
    receiver: &mut mpsc::Receiver<T>,
) -> T {
    let mut stream = Box::pin(receiver.next());
    match exec.run_until_stalled(&mut stream) {
        Poll::Ready(Some(item)) => item,
        x => panic!("Expected ready but got {:?}", x),
    }
}

/// Expects the provided `expected` frame data on the `receiver`.
#[track_caller]
pub fn expect_frame(
    exec: &mut fasync::TestExecutor,
    receiver: &mut mpsc::Receiver<Frame>,
    expected: FrameData,
    dlci: Option<DLCI>,
) {
    let frame = expect_ready(exec, receiver);
    assert_eq!(frame.data, expected);
    if let Some(dlci) = dlci {
        assert_eq!(frame.dlci, dlci);
    }
}

#[track_caller]
pub fn assert_user_data_frame(frame: &Frame, expected: UserData, expected_credits: Option<u8>) {
    assert_eq!(frame.data, FrameData::UnnumberedInfoHeaderCheck(UIHData::User(expected)));
    assert_eq!(frame.credits, expected_credits);
}

/// Expects the `expected` UserData with potential `credits` on the `receiver`.
#[track_caller]
pub fn expect_user_data_frame(
    exec: &mut fasync::TestExecutor,
    receiver: &mut mpsc::Receiver<Frame>,
    expected: UserData,
    expected_credits: Option<u8>,
) {
    let frame = expect_ready(exec, receiver);
    assert_user_data_frame(&frame, expected, expected_credits);
}

/// Expects the provided `expected` MuxCommand on the `receiver`.
#[track_caller]
pub fn expect_mux_command(
    exec: &mut fasync::TestExecutor,
    receiver: &mut mpsc::Receiver<Frame>,
    expected: MuxCommandMarker,
) {
    let frame = expect_ready(exec, receiver);
    if let FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(mux_command)) = frame.data {
        assert_eq!(mux_command.params.marker(), expected);
    } else {
        panic!("Expected MuxCommand but got: {:?}", frame.data);
    }
}
