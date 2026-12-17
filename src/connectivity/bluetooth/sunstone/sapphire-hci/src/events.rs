// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Validation and filtered fan-out of inbound HCI event packets.
//!
//! `EventRouter` validates each inbound [`Buffer`] against the 2-octet HCI Event packet header and
//! `Parameter_Total_Length` defined in Bluetooth Core Specification v6.2, Vol 4, Part E,
//! Section 5.4.4, then publishes a shared [`PublishedEventPacket`] to every [`EventSubscriber`]
//! whose filter expresses [`Interest::Interested`]. Queued events are never evicted; when a slow
//! subscriber fills the broadcast queue, routing awaits free space so backpressure reaches the
//! transport.
//!
//! # Examples
//!
//! ```
//! use core::pin::pin;
//! use core::task::{Context, Poll, Waker};
//! use sapphire_async::broadcast::Interest;
//! use sapphire_buffer::Buffer;
//! use sapphire_emboss::hci_common::EventCode;
//! use sapphire_hci::hci::HciResources;
//! use sapphire_hci::transport::IncomingHciPacket;
//! # use sapphire_async::broadcast::BroadcastCfg;
//! # use sapphire_async::rpc::RpcCfg;
//! # use sapphire_collections::storage::ArrayStorage;
//! # use sapphire_hci::hci::HciCfg;
//! # use sapphire_hci::transport::{HciRx, HciTx, TransportError};
//! # use sapphire_sync::mutex::raw::SingleThreadMutex;
//! # struct BcCfg;
//! # impl BroadcastCfg for BcCfg {
//! #     type Buffer = ArrayStorage<2>;
//! #     type SubscriptionStore = ArrayStorage<2>;
//! #     type Mtx = SingleThreadMutex;
//! # }
//! # struct CmdRpcCfg;
//! # impl RpcCfg for CmdRpcCfg {
//! #     type Mtx = SingleThreadMutex;
//! #     type Chan = ArrayStorage<2>;
//! # }
//! # #[derive(Clone)]
//! # struct DummyTx;
//! # impl HciTx for DummyTx {
//! #     async fn send_packet(&mut self, _: impl AsRef<[u8]>) -> Result<(), TransportError> {
//! #         Ok(())
//! #     }
//! # }
//! # struct OneEventRx<'a>(Option<IncomingHciPacket<'a>>);
//! # impl<'a> HciRx<'a> for OneEventRx<'a> {
//! #     async fn next_packet(&mut self) -> Result<IncomingHciPacket<'a>, TransportError> {
//! #         match self.0.take() {
//! #             Some(pkt) => Ok(pkt),
//! #             None => core::future::pending().await,
//! #         }
//! #     }
//! # }
//! # struct Cfg;
//! # impl<'buf> HciCfg<'buf> for Cfg {
//! #     type EventBroadcastCfg = BcCfg;
//! #     type HciTx = DummyTx;
//! #     type HciRx = OneEventRx<'buf>;
//! #     type CommandRpcCfg = CmdRpcCfg;
//! # }
//! # fn main() { assert!(example().is_some()); }
//! # fn example() -> Option<()> {
//!
//! let raw = [u8::from(EventCode::INQUIRY_COMPLETE), 1, 0];
//! let event = Buffer::from(&raw[..]);
//!
//! let mut resources = HciResources::<Cfg>::new();
//! let (runner, handle) = resources.split();
//! let mut sub = handle.events.subscribe(|_| Interest::Interested)?;
//!
//! let mut cx = Context::from_waker(Waker::noop());
//! let mut run_fut = pin!(runner.run(DummyTx, OneEventRx(Some(IncomingHciPacket::Event(event)))));
//! assert!(run_fut.as_mut().poll(&mut cx).is_pending());
//!
//! assert!(matches!(
//!     pin!(sub.next()).poll(&mut cx),
//!     Poll::Ready(evt)
//!         if evt.header().event_code().try_read() == Ok(EventCode::INQUIRY_COMPLETE),
//! ));
//! # Some(())
//! # }
//! ```

use sapphire_async::broadcast::{
    BroadcastCfg, FilteredBroadcastChannel, FilteredSubscriber, Interest,
};
use sapphire_buffer::Buffer;
use sapphire_emboss::hci_common::{EventPacket, event_header, event_packet};
use sapphire_emboss::{CheckOk, OkState};

use crate::hci::HciError;

/// Maximum size of an HCI event packet.
pub use event_packet::MAX_SIZE_IN_BYTES as MAX_EVENT_SIZE;

/// Validated HCI event packet backed by a shared, read-only [`Buffer`].
///
/// Cloning a `PublishedEventPacket` shares the underlying buffer across subscribers without copying
/// packet bytes.
pub type PublishedEventPacket<'buf> = EventPacket<Buffer<'buf>, OkState>;

/// Validates received HCI events and broadcasts them to the subscribers whose filter accepts them.
pub(crate) struct EventRouter<'buf, BCfg: BroadcastCfg> {
    channel: FilteredBroadcastChannel<PublishedEventPacket<'buf>, BCfg>,
}

impl<'buf, BCfg: BroadcastCfg> Default for EventRouter<'buf, BCfg>
where
    FilteredBroadcastChannel<PublishedEventPacket<'buf>, BCfg>: Default,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<'buf, BCfg: BroadcastCfg> EventRouter<'buf, BCfg> {
    /// Creates an event router with no subscribers and no queued events.
    pub(crate) fn new() -> Self
    where
        FilteredBroadcastChannel<PublishedEventPacket<'buf>, BCfg>: Default,
    {
        Self { channel: FilteredBroadcastChannel::new() }
    }

    /// Subscribes to the events accepted by `filter`.
    ///
    /// Returns `None` if the router has no room for another subscriber.
    pub(crate) fn subscribe(
        &self,
        filter: fn(&PublishedEventPacket<'buf>) -> Interest,
    ) -> Option<EventSubscriber<'_, 'buf, BCfg>> {
        Some(EventSubscriber { subscriber: self.channel.subscribe(filter)? })
    }

    /// Validates the event in `buf` and broadcasts it to every interested subscriber, waiting if
    /// the event queue is full.
    ///
    /// Per Bluetooth Core Specification v6.2, Vol 4, Part E, Section 5.4.4, the packet buffer must
    /// equal the 2-octet header plus `Parameter_Total_Length` octets, while unrecognized
    /// `Event_Code` values remain valid and pass through for uninterested subscribers to ignore.
    pub(crate) async fn route_event(&self, buf: Buffer<'buf>) -> Result<(), HciError> {
        let total_len = buf.len();
        let event = EventPacket::new(buf).check_ok().map_err(|_| HciError::ControllerError)?;
        let param_len = event
            .header()
            .parameter_total_size()
            .try_read()
            .map_err(|_| HciError::ControllerError)?;
        let expected_len = event_header::SIZE_IN_BYTES + usize::from(param_len);
        if total_len != expected_len {
            return Err(HciError::ControllerError);
        }
        self.channel.publish(event).await;
        Ok(())
    }
}

/// Receives the events accepted by its filter.
pub struct EventSubscriber<'r, 'buf, BCfg: BroadcastCfg> {
    subscriber: FilteredSubscriber<'r, PublishedEventPacket<'buf>, BCfg>,
}

impl<'r, 'buf, BCfg: BroadcastCfg> EventSubscriber<'r, 'buf, BCfg> {
    /// Waits for and returns the next event accepted by this subscriber's filter.
    ///
    /// # Examples
    ///
    /// ```
    /// use core::pin::pin;
    /// use core::task::{Context, Poll, Waker};
    /// use sapphire_async::broadcast::Interest;
    /// use sapphire_emboss::hci_common::EventCode;
    /// # use sapphire_async::broadcast::BroadcastCfg;
    /// # use sapphire_async::rpc::RpcCfg;
    /// # use sapphire_buffer::Buffer;
    /// # use sapphire_collections::storage::ArrayStorage;
    /// # use sapphire_hci::hci::{HciCfg, HciResources};
    /// # use sapphire_hci::transport::{HciRx, HciTx, IncomingHciPacket, TransportError};
    /// # use sapphire_sync::mutex::raw::SingleThreadMutex;
    /// # struct BcCfg;
    /// # impl BroadcastCfg for BcCfg {
    /// #     type Buffer = ArrayStorage<2>;
    /// #     type SubscriptionStore = ArrayStorage<2>;
    /// #     type Mtx = SingleThreadMutex;
    /// # }
    /// # struct CmdRpcCfg;
    /// # impl RpcCfg for CmdRpcCfg {
    /// #     type Mtx = SingleThreadMutex;
    /// #     type Chan = ArrayStorage<2>;
    /// # }
    /// # #[derive(Clone)]
    /// # struct DummyTx;
    /// # impl HciTx for DummyTx {
    /// #     async fn send_packet(&mut self, _: impl AsRef<[u8]>) -> Result<(), TransportError> {
    /// #         Ok(())
    /// #     }
    /// # }
    /// # struct OneEventRx<'a>(Option<IncomingHciPacket<'a>>);
    /// # impl<'a> HciRx<'a> for OneEventRx<'a> {
    /// #     async fn next_packet(&mut self) -> Result<IncomingHciPacket<'a>, TransportError> {
    /// #         match self.0.take() {
    /// #             Some(pkt) => Ok(pkt),
    /// #             None => core::future::pending().await,
    /// #         }
    /// #     }
    /// # }
    /// # struct Cfg;
    /// # impl<'buf> HciCfg<'buf> for Cfg {
    /// #     type EventBroadcastCfg = BcCfg;
    /// #     type HciTx = DummyTx;
    /// #     type HciRx = OneEventRx<'buf>;
    /// #     type CommandRpcCfg = CmdRpcCfg;
    /// # }
    /// # fn main() { assert!(example().is_some()); }
    /// # fn example() -> Option<()> {
    /// # let raw = [u8::from(EventCode::INQUIRY_COMPLETE), 1, 0];
    /// # let event = Buffer::from(&raw[..]);
    /// # let mut resources = HciResources::<Cfg>::new();
    /// # let (runner, handle) = resources.split();
    ///
    /// let mut sub = handle.events.subscribe(|_| Interest::Interested)?;
    /// let mut cx = Context::from_waker(Waker::noop());
    /// # let mut run_fut =
    /// #     pin!(runner.run(DummyTx, OneEventRx(Some(IncomingHciPacket::Event(event)))));
    /// # assert!(run_fut.as_mut().poll(&mut cx).is_pending());
    ///
    /// assert!(matches!(
    ///     pin!(sub.next()).poll(&mut cx),
    ///     Poll::Ready(evt)
    ///         if evt.header().event_code().try_read() == Ok(EventCode::INQUIRY_COMPLETE),
    /// ));
    /// # Some(())
    /// # }
    /// ```
    pub async fn next(&mut self) -> PublishedEventPacket<'buf> {
        // `EventRouter` publishes with `publish`, which waits when the queue is full instead of
        // evicting queued events.
        self.subscriber.next().await.expect("the event router never evicts events")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use futures::FutureExt as _;
    use sapphire_emboss::hci_common::EventCode;
    use std::vec::Vec as StdVec;

    type TestRouter<'buf> = EventRouter<'buf, TestBroadcastCfg>;

    fn only_hardware_errors(event: &TestEventPacket<'_>) -> Interest {
        match event.header().event_code().try_read() {
            Ok(EventCode::HARDWARE_ERROR) => Interest::Interested,
            _ => Interest::Uninterested,
        }
    }

    /// Routes an event with `event_code` and `payload` through `router` and asserts that it does
    /// not block.
    fn route<'buf>(
        controller: &'buf MockController,
        router: &TestRouter<'buf>,
        event_code: EventCode,
        payload: &[u8],
    ) {
        router
            .route_event(controller.event_buffer(event_code, payload))
            .now_or_never()
            .expect("event queue has room")
            .expect("event is valid");
    }

    #[test]
    fn subscribers_receive_events_accepted_by_their_filter() {
        let controller = MockController::new();
        let router = TestRouter::new();
        let mut filtered = router.subscribe(only_hardware_errors).unwrap();
        let mut unfiltered = router.subscribe(every_event).unwrap();

        route(&controller, &router, EventCode::INQUIRY_COMPLETE, &[0]);
        route(&controller, &router, EventCode::HARDWARE_ERROR, &[1]);

        let event = next_event(&mut filtered);
        assert_eq!(event_code(&event), EventCode::HARDWARE_ERROR);
        assert!(filtered.next().now_or_never().is_none(), "no other event passes the filter");

        let event = next_event(&mut unfiltered);
        assert_eq!(event_code(&event), EventCode::INQUIRY_COMPLETE);
        let event = next_event(&mut unfiltered);
        assert_eq!(event_code(&event), EventCode::HARDWARE_ERROR);
    }

    #[test]
    fn subscribe_fails_when_router_is_full() {
        let router = TestRouter::new();
        let subscribers: StdVec<_> =
            (0..MAX_SUBSCRIBERS).map(|_| router.subscribe(every_event).unwrap()).collect();

        assert!(router.subscribe(every_event).is_none());

        drop(subscribers);
        assert!(router.subscribe(every_event).is_some());
    }

    #[test]
    fn route_event_rejects_short_headers_and_trailing_bytes() {
        let controller = MockController::new();
        let router = TestRouter::new();
        let _subscriber = router.subscribe(every_event).unwrap();

        // Empty 0-byte buffer is shorter than the 2-byte HCI event header.
        let res = router.route_event(controller.raw_event_buffer(&[])).now_or_never().unwrap();
        assert!(matches!(res, Err(HciError::ControllerError)));

        // 1-byte buffer is shorter than the 2-byte HCI event header.
        let res = router
            .route_event(controller.raw_event_buffer(&[u8::from(EventCode::HARDWARE_ERROR)]))
            .now_or_never()
            .unwrap();
        assert!(matches!(res, Err(HciError::ControllerError)));

        // Declared parameter length 2 with only 1 payload byte fails as truncated.
        let res = router
            .route_event(controller.raw_event_buffer(&[u8::from(EventCode::HARDWARE_ERROR), 2, 1]))
            .now_or_never()
            .unwrap();
        assert!(matches!(res, Err(HciError::ControllerError)));

        // Declared parameter length 1 with 2 payload bytes fails due to trailing byte.
        let res = router
            .route_event(controller.raw_event_buffer(&[
                u8::from(EventCode::HARDWARE_ERROR),
                1,
                0xAA,
                0xBB,
            ]))
            .now_or_never()
            .unwrap();
        assert!(matches!(res, Err(HciError::ControllerError)));
    }

    #[test]
    fn route_event_accepts_unknown_event_codes() {
        let controller = MockController::new();
        let router = TestRouter::new();
        let mut filtered = router.subscribe(only_hardware_errors).unwrap();
        let mut all = router.subscribe(every_event).unwrap();

        // Event code 0xFE is reserved for specification development and 0xAB is unassigned.
        router
            .route_event(controller.raw_event_buffer(&[0xFE, 2, 0x11, 0x22]))
            .now_or_never()
            .unwrap()
            .expect("reserved 0xFE event code with matching length is valid");
        router
            .route_event(controller.raw_event_buffer(&[0xAB, 0]))
            .now_or_never()
            .unwrap()
            .expect("unassigned event code with matching length is valid");

        assert!(filtered.next().now_or_never().is_none());
        assert_eq!(event_bytes(next_event(&mut all)), &[0xFE, 2, 0x11, 0x22]);
        assert_eq!(event_bytes(next_event(&mut all)), &[0xAB, 0]);
    }
}
