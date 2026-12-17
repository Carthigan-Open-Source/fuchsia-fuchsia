// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Test doubles and packet builders shared by the unit tests of this crate.

use core::cell::RefCell;
use core::task::Poll;
use futures::FutureExt as _;
use sapphire_async::broadcast::{BroadcastCfg, Interest};
use sapphire_async::condition::Condition;
use sapphire_async::pool::{PoolCfg, RcPoolCfg};
use sapphire_async::rpc::RpcCfg;
use sapphire_buffer::{Buffer, BufferPool, RcBufferPool};
use sapphire_collections::deque::Deque;
use sapphire_collections::storage::{ArrayStorage, Global};
use sapphire_collections::vec::StackVec;
use sapphire_emboss::hci_common::{CommandPacket, EventCode, EventHeaderWriter};
use sapphire_emboss::{CheckComplete, CheckOk};
use sapphire_sync::atomic::SingleThreadAtomics;
use sapphire_sync::mutex::raw::SingleThreadMutex;
use std::vec::Vec as StdVec;

use crate::command::{MAX_COMMAND_SIZE, OutgoingCommandPacket};
use crate::events::{EventSubscriber, MAX_EVENT_SIZE, PublishedEventPacket};
use crate::hci::HciCfg;
use crate::transport::{HciRx, HciTx, IncomingHciPacket, TransportError};

/// Number of events the broadcast channel can buffer.
pub const EVENT_QUEUE_DEPTH: usize = 4;
/// Maximum number of simultaneous event subscribers.
pub const MAX_SUBSCRIBERS: usize = 4;
/// Number of event buffers in the [`MockController`]'s event pool. Larger than
/// [`EVENT_QUEUE_DEPTH`] so a full broadcast queue never starves the receive path.
const EVENT_POOL_SIZE: usize = 8;

/// Opcode of HCI_Reset.
pub const RESET_OPCODE: u16 = 0x0C03;
/// Opcode 0x0000, which Command_Complete / Command_Status use to only update the credit count.
pub const NO_OP_OPCODE: u16 = 0x0000;

/// Number of command requests the RPC channel queues.
const RPC_QUEUE_DEPTH: usize = 4;

/// Heap-backed, single-threaded pool configuration.
pub struct TestPoolCfg;

impl PoolCfg for TestPoolCfg {
    type Storage = Global;
    type Mutex = SingleThreadMutex;
}

impl RcPoolCfg for TestPoolCfg {
    type Atomics = SingleThreadAtomics;
}

/// Single-threaded broadcast configuration with room for [`EVENT_QUEUE_DEPTH`] events and
/// [`MAX_SUBSCRIBERS`] subscribers.
pub struct TestBroadcastCfg;

impl BroadcastCfg for TestBroadcastCfg {
    type Buffer = ArrayStorage<EVENT_QUEUE_DEPTH>;
    type SubscriptionStore = ArrayStorage<MAX_SUBSCRIBERS>;
    type Mtx = SingleThreadMutex;
}

/// Single-threaded RPC configuration for the command channel.
pub struct TestRpcCfg;

impl RpcCfg for TestRpcCfg {
    type Mtx = SingleThreadMutex;
    type Chan = ArrayStorage<RPC_QUEUE_DEPTH>;
}

/// [`HciCfg`] that connects an HCI layer to a [`MockController`].
pub struct TestHciCfg;

impl<'buf> HciCfg<'buf> for TestHciCfg {
    type EventBroadcastCfg = TestBroadcastCfg;
    type HciTx = MockTx<'buf>;
    type HciRx = MockRx<'buf>;
    type CommandRpcCfg = TestRpcCfg;
}

/// An event as published by an HCI layer.
pub type TestEventPacket<'buf> = PublishedEventPacket<'buf>;

/// A subscriber to the events published by an HCI layer configured with [`TestHciCfg`].
pub type TestSubscriber<'r, 'buf> = EventSubscriber<'r, 'buf, TestBroadcastCfg>;

/// Pool that command buffers are claimed from.
pub type CommandPool = BufferPool<MAX_COMMAND_SIZE, TestPoolCfg>;

type EventPool = RcBufferPool<MAX_EVENT_SIZE, TestPoolCfg>;

/// A simulated controller that records the packets the host sends and delivers the events the test
/// queues.
pub struct MockController {
    event_pool: EventPool,
    pending_events: Condition<SingleThreadMutex, Deque<StackVec<u8, MAX_EVENT_SIZE>, Global>>,
    sent_packets: RefCell<StdVec<StdVec<u8>>>,
}

impl MockController {
    /// Creates a controller with no queued events and nothing sent.
    pub fn new() -> Self {
        Self {
            event_pool: EventPool::new(EVENT_POOL_SIZE).expect("event pool allocates"),
            pending_events: Condition::new(Deque::default()),
            sent_packets: RefCell::default(),
        }
    }

    /// Returns the host's transport halves connected to this controller.
    pub fn transport(&self) -> (MockTx<'_>, MockRx<'_>) {
        (MockTx { controller: self }, MockRx { controller: self })
    }

    /// Returns the number of events currently waiting in the controller's outbound queue.
    pub fn pending_event_count(&self) -> usize {
        self.pending_events.lock().len()
    }

    /// Queues raw event packet bytes verbatim for delivery to the host.
    pub fn push_raw_event(&self, raw: &[u8]) {
        let mut packet = StackVec::new();
        packet.try_extend(raw).expect("raw event fits in MAX_EVENT_SIZE");
        self.push_event_bytes(packet);
    }

    /// Claims a buffer from this controller's event pool, copies `raw` verbatim into it, and
    /// returns it as a shared [`Buffer`] without going through the transport.
    pub fn raw_event_buffer(&self, raw: &[u8]) -> Buffer<'_> {
        let mut slot = self.event_pool.try_claim().expect("event pool has a free slot");
        slot[..raw.len()].copy_from_slice(raw);
        let mut buf = Buffer::new(slot.share());
        buf.truncate_to(raw.len()).expect("raw event fits in MAX_EVENT_SIZE");
        buf
    }

    /// Queues an event with `event_code` and `payload` for delivery to the host.
    pub fn push_event(&self, event_code: EventCode, payload: &[u8]) {
        self.push_event_bytes(make_event_packet(event_code, payload));
    }

    /// Queues a Command_Complete event for delivery to the host.
    pub fn push_command_complete(&self, credits: u8, opcode: u16, return_params: &[u8]) {
        self.push_event(
            EventCode::COMMAND_COMPLETE,
            &command_complete(credits, opcode, return_params),
        );
    }

    /// Queues an event whose header declares `declared_len` parameter bytes but which carries
    /// only `payload`.
    pub fn push_truncated_event(&self, event_code: EventCode, declared_len: u8, payload: &[u8]) {
        let mut bytes = make_event_packet(event_code, payload);
        bytes[1] = declared_len;
        self.push_event_bytes(bytes);
    }

    fn push_event_bytes(&self, bytes: StackVec<u8, MAX_EVENT_SIZE>) {
        assert!(self.pending_events.lock().push_back(bytes).is_ok(), "event queue has room");
        self.pending_events.notify_one();
    }

    /// Claims a buffer from this controller's event pool, writes an event with `event_code` and
    /// `payload` into it, and returns it as a shared [`Buffer`], without going through the
    /// transport.
    pub fn event_buffer(&self, event_code: EventCode, payload: &[u8]) -> Buffer<'_> {
        self.raw_event_buffer(&make_event_packet(event_code, payload))
    }
}

/// The host's send half of a [`MockController`] transport.
#[derive(Clone)]
pub struct MockTx<'a> {
    controller: &'a MockController,
}

impl HciTx for MockTx<'_> {
    async fn send_packet(&mut self, packet: impl AsRef<[u8]>) -> Result<(), TransportError> {
        self.controller.sent_packets.borrow_mut().push(StdVec::from(packet.as_ref()));
        Ok(())
    }
}

/// The host's receive half of a [`MockController`] transport.
pub struct MockRx<'a> {
    controller: &'a MockController,
}

impl<'a> HciRx<'a> for MockRx<'a> {
    async fn next_packet(&mut self) -> Result<IncomingHciPacket<'a>, TransportError> {
        // Claim the buffer first so that cancelling this future never loses a queued event.
        let mut slot = self.controller.event_pool.claim().await;
        let bytes = self
            .controller
            .pending_events
            .when(|events| events.pop_front().map_or(Poll::Pending, Poll::Ready))
            .await;
        slot[..bytes.len()].copy_from_slice(&bytes);
        let mut buf = Buffer::new(slot.share());
        buf.truncate_to(bytes.len()).expect("packet fits in MAX_EVENT_SIZE");
        Ok(IncomingHciPacket::Event(buf))
    }
}

/// Returns `Interest::Interested` for every event.
pub fn every_event(_: &TestEventPacket<'_>) -> Interest {
    Interest::Interested
}

/// Returns the event code of `event`.
pub fn event_code(event: &TestEventPacket<'_>) -> EventCode {
    event.header().event_code().try_read().expect("known event code")
}

/// Returns the next event of `subscriber`, which must already be published.
pub fn next_event<'buf>(subscriber: &mut TestSubscriber<'_, 'buf>) -> TestEventPacket<'buf> {
    subscriber.next().now_or_never().expect("an event was published")
}

/// Returns the raw bytes of `event`.
pub fn event_bytes(event: TestEventPacket<'_>) -> StdVec<u8> {
    StdVec::from(&event.into_storage()[..])
}

/// Builds an event packet with a valid header for `event_code` and `payload`.
pub fn make_event_packet(event_code: EventCode, payload: &[u8]) -> StackVec<u8, MAX_EVENT_SIZE> {
    let mut header = [0u8; 2];
    let _ = EventHeaderWriter::new(&mut header[..])
        .check_complete()
        .expect("event header buffer is complete")
        .write_event_code(event_code)
        .write_parameter_total_size(u8::try_from(payload.len()).expect("payload fits in an event"));
    let mut packet = StackVec::new();
    packet.try_extend(&header).expect("header fits in MAX_EVENT_SIZE");
    packet.try_extend(payload).expect("payload fits in MAX_EVENT_SIZE");
    packet
}

/// Returns the Command_Complete payload, in wire order.
pub fn command_complete(credits: u8, opcode: u16, return_params: &[u8]) -> StdVec<u8> {
    let [opcode_lo, opcode_hi] = opcode.to_le_bytes();
    let mut payload = StdVec::from([credits, opcode_lo, opcode_hi]);
    payload.extend_from_slice(return_params);
    payload
}

/// Builds a command packet for `opcode` with `params`, in a buffer claimed from `pool`.
pub fn make_command<'p>(
    pool: &'p CommandPool,
    opcode: u16,
    params: &[u8],
) -> OutgoingCommandPacket<'p> {
    let bytes = command_bytes(opcode, params);
    let mut buffer = pool.try_claim().expect("command pool has a free buffer");
    buffer[..bytes.len()].copy_from_slice(&bytes);
    buffer.truncate_to(bytes.len()).expect("command fits in MAX_COMMAND_SIZE");
    CommandPacket::new(buffer).check_ok().unwrap_or_else(|_| panic!("command is valid"))
}

/// Returns the bytes of the command packet for `opcode` with `params`, as sent on the wire.
pub fn command_bytes(opcode: u16, params: &[u8]) -> StdVec<u8> {
    let [opcode_lo, opcode_hi] = opcode.to_le_bytes();
    let params_len = u8::try_from(params.len()).expect("params fit in a command");
    let mut bytes = StdVec::from([opcode_lo, opcode_hi, params_len]);
    bytes.extend_from_slice(params);
    bytes
}
