// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use async_utils::PollExt;
use bt_channel_test_support::{Transport, create_test_channels};
use core::task::Poll;
use fuchsia_async as fasync;
use futures::{Future, SinkExt, StreamExt};
use std::result;
use test_case::test_case;
use zx::{self as zx};

use super::*;

pub(crate) fn setup_peer(transport_mode: Transport) -> (Peer, Channel) {
    let (signaling, remote) = create_test_channels(transport_mode);

    let peer = Peer::new(remote);
    (peer, signaling)
}

fn setup_stream_test(
    transport_mode: Transport,
) -> (fasync::TestExecutor, CommandStream, Peer, Channel) {
    let exec = fasync::TestExecutor::new();
    let (peer, remote) = setup_peer(transport_mode);
    let stream = peer.take_command_stream();
    (exec, stream, peer, remote)
}

#[track_caller]
pub(crate) fn recv_remote(
    exec: &mut fasync::TestExecutor,
    remote: &mut Channel,
) -> result::Result<Vec<u8>, zx::Status> {
    let mut fut = remote.next();
    match exec.run_until_stalled(&mut fut) {
        Poll::Ready(Some(res)) => res,
        Poll::Ready(None) => Err(zx::Status::PEER_CLOSED),
        Poll::Pending => Err(zx::Status::SHOULD_WAIT),
    }
}

pub(crate) fn expect_remote_recv(
    exec: &mut fasync::TestExecutor,
    expected: &[u8],
    remote: &mut Channel,
) {
    let r = recv_remote(exec, remote);
    assert!(r.is_ok());
    let response = r.unwrap();
    if expected.len() != response.len() {
        panic!("received wrong length\nexpected: {:?}\nreceived: {:?}", expected, response);
    }
    assert_eq!(expected, &response[0..expected.len()]);
}

fn next_request(stream: &mut CommandStream, exec: &mut fasync::TestExecutor) -> Command {
    let mut fut = stream.next();
    let complete = exec.run_until_stalled(&mut fut);

    match complete {
        Poll::Ready(Some(Ok(r))) => r,
        _ => panic!("should have a request"),
    }
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn closes_socket_when_dropped(transport_mode: Transport) {
    let mut exec = fasync::TestExecutor::new();
    let (control, mut peer_chan) = create_test_channels(transport_mode);

    {
        let peer = Peer::new(control);
        let mut _stream = peer.take_command_stream();
    }

    let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

    let mut send_fut = peer_chan.send(vec![0; 1]);
    let write_res = exec.run_until_stalled(&mut send_fut);
    assert!(matches!(write_res, Poll::Ready(Err(_))));
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn socket_open_when_stream_open(transport_mode: Transport) {
    let mut exec = fasync::TestExecutor::new();
    let (control, mut peer_chan) = create_test_channels(transport_mode);

    {
        let mut _stream;
        {
            let peer = Peer::new(control);
            _stream = peer.take_command_stream();
        }

        // Writing to the sock from the other end should pass.
        exec.run_until_stalled(&mut peer_chan.send(vec![0; 1]))
            .expect("signaling write")
            .expect("write successful");
    }

    let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

    // Writing to the sock from the other end should fail.
    let mut send_fut = peer_chan.send(vec![0; 1]);
    let write_res = exec.run_until_stalled(&mut send_fut);
    assert!(matches!(write_res, Poll::Ready(Err(_))));
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
#[should_panic(expected = "Command stream has already been taken")]
fn can_only_take_stream_once(transport_mode: Transport) {
    let mut _exec = fasync::TestExecutor::new();
    let (control, _) = create_test_channels(transport_mode);

    let peer = Peer::new(control);
    let mut _stream = peer.take_command_stream();
    let mut _stream2 = peer.take_command_stream();
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn closed_peer_ends_request_stream(transport_mode: Transport) {
    let (mut exec, mut stream, _peer, remote) = setup_stream_test(transport_mode);
    drop(remote);
    assert!(exec.run_until_stalled(&mut stream.next()).expect("ready").is_none());
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn send_command_receive_response(transport_mode: Transport) {
    let (mut exec, _stream, peer, mut socket) = setup_stream_test(transport_mode);

    // sending random payload.
    let mut command_stream =
        peer.send_command(&[22, 33, 44, 55]).expect("Unable to get command stream");

    // Assuming we got assigned TxLabel(0) here. This might be flaky.
    // Sending random payload.
    expect_remote_recv(
        &mut exec,
        &[
            0x00, // TxLabel 0, Single 0, Command 0, Ipid 0,
            0x11, // AV PROFILE
            0x0e, // AV PROFILE
            22, 33, 44, 55, // Random payload should match above
        ],
        &mut socket,
    );

    let mut response_fut = command_stream.next();
    let stream_ret: Poll<Option<Result<Packet>>> = exec.run_until_stalled(&mut response_fut);
    assert!(stream_ret.is_pending());
    exec.run_until_stalled(&mut socket.send(vec![
        0x02, // TxLabel 0, Single 0, Response 1, Ipid 0,
        0x11, // AV PROFILE
        0x0e, // AV PROFILE
        66, 77, 88, 99, // Random Payload
    ]))
    .expect("signaling write")
    .expect("write successful"); // Response accept packet

    let stream_ret: Poll<Option<Result<Packet>>> = exec.run_until_stalled(&mut response_fut);
    assert!(stream_ret.is_ready());
    if let Poll::Ready(Some(Ok(packet))) = stream_ret {
        // Random Payload should match what we expected
        assert_eq!(&[66, 77, 88, 99], packet.body());
        assert!(packet.header().is_single());
        assert!(packet.header().is_type(&MessageType::Response));
        assert_eq!(&TxLabel::try_from(0).unwrap(), packet.header().label());
    } else {
        panic!("Invalid stream result");
    }
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn receive_command_send_response(transport_mode: Transport) {
    let (mut exec, mut stream, _peer, mut socket) = setup_stream_test(transport_mode);
    let notif_command_packet = &[
        0x00, // TxLabel 0, Single 0, Command 0, Ipid 0,
        0x11, // AV PROFILE
        0x0e, // AV PROFILE
        0x03, // command: Notify
        0x48, // panel subunit_type 9 (<< 3), subunit_id 0
        0x00, // op code: VendorDependent
        0x00, 0x19, 0x58, // bit sig company id
        // vendor specific payload (register notification for volume change)
        0x31, // register notification Pdu_ID
        0x00, // reserved/packet type
        0x00, 0x05, // parameter len
        0x0D, // Event ID
        0x00, 0x00, 0x00, 0x00, // Playback interval
    ];
    exec.run_until_stalled(&mut socket.send(notif_command_packet.to_vec()))
        .expect("signaling write")
        .expect("write successful");
    let command = next_request(&mut stream, &mut exec);
    assert!(command.header().is_type(&MessageType::Command));
    assert!(command.header().is_single());
    assert_eq!(
        // body should match the same payload above
        &[
            0x03, // command: Notify
            0x48, // panel subunit_type 9 (<< 3), subunit_id 0
            0x00, // op code: VendorDependent
            0x00, 0x19, 0x58, // bit sig company id
            // vendor specific payload (register notification for volume change)
            0x31, // register notification Pdu_ID
            0x00, // reserved/packet type
            0x00, 0x05, // parameter len
            0x0D, // Event ID
            0x00, 0x00, 0x00, 0x00, // Playback interval
        ],
        command.body()
    );
    assert!(
        command
            .send_response(&[
                0x08, // response: NotImplemented
                0x48, // panel subunit_type 9 (<< 3), subunit_id 0
                0x00, // op code: VendorDependent
                0x00, 0x19, 0x58, // bit sig company id
            ],)
            .is_ok()
    );
    expect_remote_recv(
        &mut exec,
        &[
            0x02, // TxLabel 0, Single 0, Response 1, Ipid 0,
            0x11, // AV PROFILE
            0x0e, // AV PROFILE
            0x08, // response: NotImplemented
            0x48, // panel subunit_type 9 (<< 3), subunit_id 0
            0x00, // op code: VendorDependent
            0x00, 0x19, 0x58, // bit sig company id
        ],
        &mut socket,
    );
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn receive_command_too_short_is_dropped(transport_mode: Transport) {
    let (mut exec, mut stream, _peer, mut socket) = setup_stream_test(transport_mode);
    let notif_command_packet = &[
        // No payload. Only a command
        0x00, // TxLabel 0, Single 0, Command 0, Ipid 0,
        0x11, // AV PROFILE
        0x0e, // AV PROFILE
    ];
    exec.run_until_stalled(&mut socket.send(notif_command_packet.to_vec()))
        .expect("signaling write")
        .expect("write successful");

    let mut fut = stream.next();
    let complete = exec.run_until_stalled(&mut fut);
    assert!(complete.is_pending());
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn receive_invalid_is_dropped(transport_mode: Transport) {
    let (mut exec, mut stream, _peer, mut socket) = setup_stream_test(transport_mode);
    let notif_command_packet = &[0];
    exec.run_until_stalled(&mut socket.send(notif_command_packet.to_vec()))
        .expect("signaling write")
        .expect("write successful");

    let mut fut = stream.next();
    let complete = exec.run_until_stalled(&mut fut);
    assert!(complete.is_pending());
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn invalid_profile_id_response(transport_mode: Transport) {
    let (mut exec, mut stream, _peer, mut socket) = setup_stream_test(transport_mode);
    let notif_command_packet = &[
        // command for wrong profile id
        0x03, // TxLabel 0, Single 0, Response 1, Ipid 1,
        0x11, 0x00, // random profile ID
        3, 72, 0, // random payload
    ];
    exec.run_until_stalled(&mut socket.send(notif_command_packet.to_vec()))
        .expect("write to channel success")
        .expect("write successful");

    let mut fut = stream.next();
    let complete = exec.run_until_stalled(&mut fut); // wake and pump.
    assert!(complete.is_pending());

    expect_remote_recv(
        &mut exec,
        &[
            // Ipid bit should be set.
            0x03, // TxLabel 0, Single 0, Response 1, Ipid 1,
            0x11, 0x00, // random profile ID same as above
        ],
        &mut socket,
    ); // receive invalid profile response
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn tx_labels_allocated_round_robin_and_late_response_ignored(transport_mode: Transport) {
    let (mut exec, _stream, peer, mut socket) = setup_stream_test(transport_mode);

    // Send first command (TxLabel 0) and drop it to simulate timeout/cancellation.
    let cmd1 = peer.send_command(&[0xAA]).expect("send cmd1");
    expect_remote_recv(&mut exec, &[0x00, 0x11, 0x0e, 0xAA], &mut socket);
    drop(cmd1);

    // Next command must advance to TxLabel 1 rather than immediately reusing TxLabel 0.
    let mut cmd2 = peer.send_command(&[0xBB]).expect("send cmd2");
    expect_remote_recv(&mut exec, &[0x10, 0x11, 0x0e, 0xBB], &mut socket);

    // A late response for TxLabel 0 must be dropped, not delivered to cmd2.
    exec.run_until_stalled(&mut socket.send(vec![0x02, 0x11, 0x0e, 0x01]))
        .expect("write")
        .expect("write ok");
    let mut resp_fut = cmd2.next();
    assert!(exec.run_until_stalled(&mut resp_fut).is_pending());

    // The actual response for TxLabel 1 is delivered to cmd2.
    exec.run_until_stalled(&mut socket.send(vec![0x12, 0x11, 0x0e, 0x02]))
        .expect("write")
        .expect("write ok");
    let Poll::Ready(Some(Ok(packet))) = exec.run_until_stalled(&mut resp_fut) else {
        panic!("expected response packet for TxLabel 1");
    };
    assert_eq!(packet.header().label(), &TxLabel::try_from(1).unwrap());
    assert_eq!(packet.body(), &[0x02]);
}

#[fuchsia::test]
fn response_waiters_round_robin_skips_active_and_exhausts() {
    let mut waiters = ResponseWaiters::default();

    // Allocate all 16 labels in order 0..=15.
    let labels: Vec<TxLabel> =
        (0..TxLabel::NUM_LABELS).map(|_| waiters.try_add().unwrap()).collect();
    for (i, label) in labels.iter().enumerate() {
        assert_eq!(usize::from(label), i);
    }

    // 17th allocation fails while all 16 are active.
    assert_eq!(waiters.try_add(), Err(Error::OutOfTransactionLabels));

    // Free labels 0, 5, and 12; next allocations should wrap and skip occupied slots.
    assert!(waiters.remove(&labels[5]).is_some());
    assert!(waiters.remove(&labels[12]).is_some());
    assert!(waiters.remove(&labels[0]).is_some());

    // next_label is 0, so we allocate 0, then 5, then 12, then exhaust again.
    assert_eq!(waiters.try_add().unwrap(), labels[0]);
    assert_eq!(waiters.try_add().unwrap(), labels[5]);
    assert_eq!(waiters.try_add().unwrap(), labels[12]);
    assert_eq!(waiters.try_add(), Err(Error::OutOfTransactionLabels));

    // Freeing label 5 when next_label is 13 wraps past 15 and picks 5.
    assert!(waiters.remove(&labels[5]).is_some());
    assert_eq!(waiters.try_add().unwrap(), labels[5]);
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn send_command_write_error_releases_tx_label(transport_mode: Transport) {
    let (mut exec, _stream, peer, socket) = setup_stream_test(transport_mode);

    // Close the remote end so sending fails with a write error.
    drop(socket);
    let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());

    assert!(matches!(peer.send_command(&[0xAA]), Err(Error::PeerWrite(_))));
    assert_eq!(peer.inner.response_waiters.lock().iter().count(), 0);
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn concurrent_commands_receive_out_of_order_responses(transport_mode: Transport) {
    let (mut exec, _stream, peer, mut socket) = setup_stream_test(transport_mode);

    let mut cmd1 = peer.send_command(&[0xAA]).expect("send cmd1");
    expect_remote_recv(&mut exec, &[0x00, 0x11, 0x0e, 0xAA], &mut socket);

    let mut cmd2 = peer.send_command(&[0xBB]).expect("send cmd2");
    expect_remote_recv(&mut exec, &[0x10, 0x11, 0x0e, 0xBB], &mut socket);

    let mut resp1_fut = cmd1.next();
    let mut resp2_fut = cmd2.next();
    assert!(exec.run_until_stalled(&mut resp1_fut).is_pending());
    assert!(exec.run_until_stalled(&mut resp2_fut).is_pending());

    // Peer responds to cmd2 (TxLabel 1) before cmd1 (TxLabel 0).
    exec.run_until_stalled(&mut socket.send(vec![0x12, 0x11, 0x0e, 0x02]))
        .expect("write")
        .expect("write ok");
    assert!(exec.run_until_stalled(&mut resp1_fut).is_pending());
    let Poll::Ready(Some(Ok(packet2))) = exec.run_until_stalled(&mut resp2_fut) else {
        panic!("expected response packet for TxLabel 1");
    };
    assert_eq!(packet2.header().label(), &TxLabel::try_from(1).unwrap());
    assert_eq!(packet2.body(), &[0x02]);

    // Peer then responds to cmd1 (TxLabel 0).
    exec.run_until_stalled(&mut socket.send(vec![0x02, 0x11, 0x0e, 0x01]))
        .expect("write")
        .expect("write ok");
    let Poll::Ready(Some(Ok(packet1))) = exec.run_until_stalled(&mut resp1_fut) else {
        panic!("expected response packet for TxLabel 0");
    };
    assert_eq!(packet1.header().label(), &TxLabel::try_from(0).unwrap());
    assert_eq!(packet1.body(), &[0x01]);
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn paused_command_stream_does_not_starve_response_waiter(transport_mode: Transport) {
    let (mut exec, mut stream, peer, mut socket) = setup_stream_test(transport_mode);

    let mut cmd = peer.send_command(&[0xAA]).expect("send cmd");
    expect_remote_recv(&mut exec, &[0x00, 0x11, 0x0e, 0xAA], &mut socket);

    // Drive the response waiter on its own task so it registers its waker.
    let mut resp_task = fasync::Task::local(async move { cmd.next().await });
    assert!(exec.run_until_stalled(&mut resp_task).is_pending());

    // Poll CommandStream once with a separate waker, then pause it without dropping.
    let mut stream_fut = stream.next();
    let mut noop_cx = Context::from_waker(Waker::noop());
    assert!(Pin::new(&mut stream_fut).poll(&mut noop_cx).is_pending());

    // Send the response for TxLabel 0. The response task must still be woken.
    exec.run_until_stalled(&mut socket.send(vec![0x02, 0x11, 0x0e, 0x99]))
        .expect("write")
        .expect("write ok");
    let Poll::Ready(Some(Ok(packet))) = exec.run_until_stalled(&mut resp_task) else {
        panic!("expected response task to be woken and receive packet");
    };
    assert_eq!(packet.header().label(), &TxLabel::try_from(0).unwrap());
    assert_eq!(packet.body(), &[0x99]);
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn paused_response_waiter_does_not_starve_command_stream(transport_mode: Transport) {
    let (mut exec, mut stream, peer, mut socket) = setup_stream_test(transport_mode);

    let mut cmd = peer.send_command(&[0xAA]).expect("send cmd");
    expect_remote_recv(&mut exec, &[0x00, 0x11, 0x0e, 0xAA], &mut socket);

    // Drive CommandStream on its own task so it registers its waker.
    let mut cmd_stream_task = fasync::Task::local(async move { stream.next().await });
    assert!(exec.run_until_stalled(&mut cmd_stream_task).is_pending());

    // Poll CommandResponseStream once with a separate waker, then pause it without dropping.
    let mut resp_fut = cmd.next();
    let mut noop_cx = Context::from_waker(Waker::noop());
    assert!(Pin::new(&mut resp_fut).poll(&mut noop_cx).is_pending());

    // Send an incoming command from the remote peer. CommandStream must still be woken.
    exec.run_until_stalled(&mut socket.send(vec![0x00, 0x11, 0x0e, 0x42]))
        .expect("write")
        .expect("write ok");
    let Poll::Ready(Some(Ok(command))) = exec.run_until_stalled(&mut cmd_stream_task) else {
        panic!("expected command stream task to be woken and receive command");
    };
    assert_eq!(command.body(), &[0x42]);
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn peer_disconnect_wakes_all_waiting_streams(transport_mode: Transport) {
    let (mut exec, mut stream, peer, mut socket) = setup_stream_test(transport_mode);

    let mut cmd = peer.send_command(&[0xAA]).expect("send cmd");
    expect_remote_recv(&mut exec, &[0x00, 0x11, 0x0e, 0xAA], &mut socket);

    let mut resp_task = fasync::Task::local(async move { cmd.next().await });
    let mut cmd_stream_task = fasync::Task::local(async move { stream.next().await });
    assert!(exec.run_until_stalled(&mut resp_task).is_pending());
    assert!(exec.run_until_stalled(&mut cmd_stream_task).is_pending());

    drop(socket);
    assert!(matches!(exec.run_until_stalled(&mut resp_task), Poll::Ready(None)));
    assert!(matches!(exec.run_until_stalled(&mut cmd_stream_task), Poll::Ready(None)));
}

#[test_case(Transport::Socket ; "socket")]
#[test_case(Transport::Fidl ; "fidl")]
#[fuchsia::test]
fn incoming_requests_bounded_and_cleared_on_drop(transport_mode: Transport) {
    let mut exec = fasync::TestExecutor::new();
    let (peer, mut socket) = setup_peer(transport_mode);

    // Send an outgoing command so we can pump recv_all via its response stream.
    let mut cmd = peer.send_command(&[0xAA]).expect("send cmd");
    expect_remote_recv(&mut exec, &[0x00, 0x11, 0x0e, 0xAA], &mut socket);

    // An incoming command arriving before take_command_stream() is buffered and delivered once
    // the stream is taken.
    exec.run_until_stalled(&mut socket.send(vec![0x00, 0x11, 0x0e, 0x01]))
        .expect("write")
        .expect("write ok");
    assert!(exec.run_until_stalled(&mut cmd.next()).is_pending());
    let mut stream = peer.take_command_stream();
    assert_eq!(next_request(&mut stream, &mut exec).body(), &[0x01]);

    // Incoming commands are buffered up to TxLabel::NUM_LABELS in FIFO order; excess is dropped.
    for i in 0..(TxLabel::NUM_LABELS + 5) {
        let header = ((i % TxLabel::NUM_LABELS) as u8) << 4;
        exec.run_until_stalled(&mut socket.send(vec![header, 0x11, 0x0e, i as u8]))
            .expect("write")
            .expect("write ok");
    }
    assert!(exec.run_until_stalled(&mut cmd.next()).is_pending());
    assert_eq!(peer.inner.incoming_requests.lock().queue.len(), TxLabel::NUM_LABELS);

    // Draining one command yields the oldest entry and frees a slot for a new command.
    let first = next_request(&mut stream, &mut exec);
    assert_eq!(first.body(), &[0]);
    exec.run_until_stalled(&mut socket.send(vec![0x00, 0x11, 0x0e, 0xFF]))
        .expect("write")
        .expect("write ok");
    assert!(exec.run_until_stalled(&mut cmd.next()).is_pending());
    assert_eq!(peer.inner.incoming_requests.lock().queue.len(), TxLabel::NUM_LABELS);

    // Dropping CommandStream clears any buffered requests.
    drop(stream);
    assert!(peer.inner.incoming_requests.lock().queue.is_empty());
}

#[fuchsia::test]
fn command_queue_push_returns_waker_until_full() {
    let mut queue = CommandQueue::default();
    queue.listener = CommandListener::Some(Waker::noop().clone());
    let make_packet = |b| Packet {
        header: Header::new(
            TxLabel::try_from(0).unwrap(),
            AV_REMOTE_PROFILE.clone(),
            MessageType::Command,
            false,
        ),
        body: vec![b],
    };

    for i in 0..TxLabel::NUM_LABELS {
        assert!(queue.push(make_packet(i as u8)).is_some());
    }
    // Once full, push drops the packet and does not return a waker.
    assert!(queue.push(make_packet(0xFF)).is_none());
    assert_eq!(queue.queue.len(), TxLabel::NUM_LABELS);

    queue.clear();
    assert!(matches!(queue.listener, CommandListener::None));
    assert!(queue.queue.is_empty());
    assert!(queue.push(make_packet(0x01)).is_none());
}
