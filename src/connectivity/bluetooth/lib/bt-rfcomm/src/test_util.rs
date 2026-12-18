// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub use bt_channel_test_utils::{FakeChannel, FakeChannelError};
use futures::channel::mpsc;
use futures::future::Either;
use futures::stream::Stream;
use futures::{SinkExt, StreamExt};
use packet_encoding::Encodable;
use std::future::Future;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};

use crate::frame::mux_commands::MuxCommandMarker;
use crate::frame::{Frame, FrameData, UIHData, UserData};
use crate::{DLCI, Role};

/// The diagnostics backend used by the RFCOMM Inspect unit tests.
#[cfg(target_os = "fuchsia")]
pub mod inspect {
    pub use fuchsia_inspect::{Inspector, Node};
}

/// Extension trait for [`Poll`] providing test assertions without depending on `async_utils`.
// TODO(https://fxbug.dev/594839655): Converge on a shared platform-agnostic PollExt crate.
pub trait PollExt<T> {
    /// Returns the value contained in `Poll::Ready` or panics with `msg`.
    fn expect(self, msg: &str) -> T;

    /// Panics with `msg` if `self` is `Poll::Ready`.
    fn expect_pending(&self, msg: &str);
}

impl<T> PollExt<T> for Poll<T> {
    #[inline]
    #[track_caller]
    fn expect(self, msg: &str) -> T {
        match self {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("{msg}"),
        }
    }

    #[inline]
    #[track_caller]
    fn expect_pending(&self, msg: &str) {
        if self.is_ready() {
            panic!("{msg}");
        }
    }
}

/// Polls `fut` repeatedly as long as it wakes itself synchronously, returning `Poll::Ready`
/// if it completes or `Poll::Pending` once it stalls.
pub fn run_until_stalled<F: Future + Unpin>(fut: &mut F) -> Poll<F::Output> {
    let (waker, count) = futures_test::task::new_count_waker();
    let mut cx = Context::from_waker(&waker);
    loop {
        let before = count.get();
        match Pin::new(&mut *fut).poll(&mut cx) {
            Poll::Ready(out) => return Poll::Ready(out),
            Poll::Pending if count.get() == before => return Poll::Pending,
            Poll::Pending => {}
        }
    }
}

/// Polls `fut` until it stalls and returns its output, panicking if it does not complete.
#[track_caller]
pub fn run_ready<F: Future>(fut: F) -> F::Output {
    run_until_stalled(&mut pin!(fut)).expect("future should complete without stalling")
}

/// Polls `background_fut` and `result_fut` cooperatively until `result_fut` completes, returning
/// its output along with the uncompleted `background_fut`.
///
/// Panics if `background_fut` completes first or if both futures stall before `result_fut`
/// completes.
#[track_caller]
pub fn run_while<BackgroundFut, ResultFut, Out>(
    background_fut: BackgroundFut,
    result_fut: ResultFut,
) -> (Out, BackgroundFut)
where
    BackgroundFut: Future + Unpin,
    ResultFut: Future<Output = Out>,
{
    let result_fut = pin!(result_fut);
    let mut select_fut = futures::future::select(background_fut, result_fut);
    match run_until_stalled(&mut select_fut) {
        Poll::Ready(Either::Right(r)) => r,
        Poll::Ready(Either::Left(_)) => panic!("Background future finished"),
        Poll::Pending => panic!("Result future stalled before completing"),
    }
}

/// Simulates the peer sending an RFCOMM frame over the L2CAP `remote` channel
#[track_caller]
pub fn send_peer_frame(remote: &mut FakeChannel, frame: Frame) {
    let mut buf = vec![0; frame.encoded_len()];
    assert!(frame.encode(&mut buf[..]).is_ok());
    let mut write_fut = pin!(remote.send(buf));
    match run_until_stalled(&mut write_fut) {
        Poll::Ready(Ok(())) => {}
        x => panic!("Expected write to complete successfully, got {:?}", x),
    }
}

/// Expects a frame to be received by the peer and returns the parsed `Frame`.
#[track_caller]
pub fn expect_peer_frame(remote: &mut FakeChannel) -> Frame {
    let bytes = run_until_stalled(&mut remote.next())
        .expect("frame ready")
        .expect("some bytes")
        .expect("ok bytes");
    Frame::parse(Role::Responder, /* credit_based_flow= */ false, &bytes).expect("valid frame")
}

/// Expects a frame to be received by the peer. This expectation does not validate the
/// contents of the data received.
#[track_caller]
pub fn expect_frame_received_by_peer(remote: &mut FakeChannel) {
    let _ = run_until_stalled(&mut remote.next())
        .expect("frame ready")
        .expect("some bytes")
        .expect("ok bytes");
}

pub fn poll_stream<T>(receiver: &mut (impl Stream<Item = T> + Unpin)) -> Poll<Option<T>> {
    run_until_stalled(&mut receiver.next())
}

#[track_caller]
pub fn expect_ready<T: std::fmt::Debug>(receiver: &mut mpsc::Receiver<T>) -> T {
    match run_until_stalled(&mut receiver.next()) {
        Poll::Ready(Some(item)) => item,
        x => panic!("Expected ready but got {:?}", x),
    }
}

/// Expects the provided `expected` frame data on the `receiver`.
#[track_caller]
pub fn expect_frame(receiver: &mut mpsc::Receiver<Frame>, expected: FrameData, dlci: Option<DLCI>) {
    let frame = expect_ready(receiver);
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
    receiver: &mut mpsc::Receiver<Frame>,
    expected: UserData,
    expected_credits: Option<u8>,
) {
    let frame = expect_ready(receiver);
    assert_user_data_frame(&frame, expected, expected_credits);
}

/// Expects the provided `expected` MuxCommand on the `receiver`.
#[track_caller]
pub fn expect_mux_command(receiver: &mut mpsc::Receiver<Frame>, expected: MuxCommandMarker) {
    let frame = expect_ready(receiver);
    if let FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(mux_command)) = frame.data {
        assert_eq!(mux_command.params.marker(), expected);
    } else {
        panic!("Expected MuxCommand but got: {:?}", frame.data);
    }
}
