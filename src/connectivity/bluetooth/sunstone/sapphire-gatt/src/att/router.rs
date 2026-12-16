// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::att::bearer::{AttReceiver, BearerRecvError, BearerRx};
use crate::att::l2cap::L2CapChannelRx;
use crate::att::pdu::{Opcode, Packet};
use core::fmt;
use core::mem::MaybeUninit;
use sapphire_async::mutex::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use sapphire_async::notification::Notification;
use sapphire_sync::mutex::Mutex;
use sapphire_sync::mutex::raw::{RawMutex, SingleThreadMutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteFilter {
    Responses,
    Requests,
    ServerEvents,
    Confirmations,
}

impl RouteFilter {
    /// Returns the `RouteFilter` responsible for handling `opcode`, or `None` if no route handles
    /// it.
    pub fn for_opcode(opcode: Opcode) -> Option<Self> {
        match opcode {
            Opcode::ATT_ERROR_RSP
            | Opcode::ATT_EXCHANGE_MTU_RSP
            | Opcode::ATT_FIND_INFORMATION_RSP
            | Opcode::ATT_FIND_BY_TYPE_VALUE_RSP
            | Opcode::ATT_READ_BY_TYPE_RSP
            | Opcode::ATT_READ_RSP
            | Opcode::ATT_READ_BLOB_RSP
            | Opcode::ATT_READ_BY_GROUP_TYPE_RSP
            | Opcode::ATT_WRITE_RSP
            | Opcode::ATT_PREPARE_WRITE_RSP
            | Opcode::ATT_EXECUTE_WRITE_RSP => Some(RouteFilter::Responses),
            Opcode::ATT_EXCHANGE_MTU_REQ
            | Opcode::ATT_FIND_INFORMATION_REQ
            | Opcode::ATT_FIND_BY_TYPE_VALUE_REQ
            | Opcode::ATT_READ_BY_TYPE_REQ
            | Opcode::ATT_READ_REQ
            | Opcode::ATT_READ_BLOB_REQ
            | Opcode::ATT_READ_MULTIPLE_REQ
            | Opcode::ATT_READ_BY_GROUP_TYPE_REQ
            | Opcode::ATT_WRITE_REQ
            | Opcode::ATT_WRITE_CMD
            | Opcode::ATT_PREPARE_WRITE_REQ
            | Opcode::ATT_EXECUTE_WRITE_REQ
            | Opcode::ATT_READ_MULTIPLE_VARIABLE_REQ => Some(RouteFilter::Requests),
            Opcode::ATT_HANDLE_VALUE_NTF | Opcode::ATT_HANDLE_VALUE_IND => {
                Some(RouteFilter::ServerEvents)
            }
            Opcode::ATT_HANDLE_VALUE_CFM => Some(RouteFilter::Confirmations),
            Opcode::ATT_READ_MULTIPLE_RSP
            | Opcode::ATT_READ_MULTIPLE_VARIABLE_RSP
            | Opcode::ATT_MULTIPLE_HANDLE_VALUE_NTF
            | Opcode::ATT_SIGNED_WRITE_CMD => None,
        }
    }

    pub fn matches(&self, opcode: Opcode) -> bool {
        Self::for_opcode(opcode) == Some(*self)
    }
}

const ROUTE_COUNT: usize = 4;

fn route_index(filter: RouteFilter) -> usize {
    match filter {
        RouteFilter::Responses => 0,
        RouteFilter::Requests => 1,
        RouteFilter::ServerEvents => 2,
        RouteFilter::Confirmations => 3,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RouteStatus {
    #[default]
    Unclaimed,
    Active,
    Retired,
}

#[derive(Debug, Clone, Copy, Default)]
struct RouteState([RouteStatus; ROUTE_COUNT]);

impl RouteState {
    fn claim(&mut self, filter: RouteFilter) -> bool {
        let status = &mut self.0[route_index(filter)];
        if *status != RouteStatus::Unclaimed {
            return false;
        }
        *status = RouteStatus::Active;
        true
    }

    fn retire(&mut self, filter: RouteFilter) {
        self.0[route_index(filter)] = RouteStatus::Retired;
    }

    fn is_active(&self, filter: RouteFilter) -> bool {
        self.0[route_index(filter)] == RouteStatus::Active
    }
}

/// A statically-dispatched, RPC-less demultiplexer that allows a Client, Server, and
/// NotificationStream to safely share and poll a single physical L2CapChannelRx link.
pub struct BearerRouter<Rx, Mtx = SingleThreadMutex> {
    routes: Mutex<Mtx, RouteState>,
    bearer_rx: AsyncMutex<Mtx, BearerRx<Rx>>,
    route_notifier: Notification<Mtx>,
}

impl<Rx, Mtx> fmt::Debug for BearerRouter<Rx, Mtx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BearerRouter").finish_non_exhaustive()
    }
}

impl<Rx, Mtx: RawMutex> BearerRouter<Rx, Mtx> {
    fn retire_route(&self, filter: RouteFilter) {
        {
            let mut routes = self.routes.lock();
            routes.retire(filter);
        }
        // Any task that observed `is_active` before this update held `routes` until linking into
        // `route_notifier`, so notifying now cannot race and drop its wakeup.
        self.route_notifier.notify_all();
    }
}

impl<Rx: L2CapChannelRx, Mtx: RawMutex> BearerRouter<Rx, Mtx> {
    pub fn new(bearer_rx: Rx) -> Self {
        Self {
            routes: Mutex::new(RouteState::default()),
            bearer_rx: AsyncMutex::new(BearerRx::new(bearer_rx)),
            route_notifier: Notification::new(),
        }
    }

    /// Claims exclusive delivery for packets matching `filter`.
    ///
    /// Callers should claim all desired routes during setup before polling any handle. Once
    /// receiving begins, any packet whose route has no active handle (unclaimed, retired, or
    /// unrouted opcodes) is discarded rather than staged so it does not block other handles.
    /// Returns `None` if `filter` was already claimed, even if its [`BearerRxHandle`] has since
    /// been dropped (dropping a handle permanently retires the route).
    pub fn route_to(&self, filter: RouteFilter) -> Option<BearerRxHandle<'_, Rx, Mtx>> {
        let mut routes = self.routes.lock();
        routes.claim(filter).then(|| BearerRxHandle::new(self, filter))
    }

    /// Updates the MTU on the shared underlying `BearerRx`.
    pub fn set_mtu(&self, mtu: u16) {
        if let Some(mut bearer) = self.bearer_rx.try_lock() {
            bearer.set_mtu(mtu);
        }
    }
}

#[derive(Debug)]
pub struct BearerRxHandle<'a, Rx, Mtx: RawMutex = SingleThreadMutex> {
    router: &'a BearerRouter<Rx, Mtx>,
    filter: RouteFilter,
}

impl<'a, Rx, Mtx: RawMutex> BearerRxHandle<'a, Rx, Mtx> {
    fn new(router: &'a BearerRouter<Rx, Mtx>, filter: RouteFilter) -> Self {
        Self { router, filter }
    }
}

impl<Rx, Mtx: RawMutex> Drop for BearerRxHandle<'_, Rx, Mtx> {
    fn drop(&mut self) {
        self.router.retire_route(self.filter);
    }
}

impl<'a, Rx: L2CapChannelRx, Mtx: RawMutex> BearerRxHandle<'a, Rx, Mtx> {
    /// Updates the negotiated ATT MTU boundary on the underlying bearer.
    pub fn set_mtu(&self, mtu: u16) {
        self.router.set_mtu(mtu);
    }

    /// Acquires the shared `BearerRx` lock once a staged packet matches this handle's
    /// `RouteFilter`.
    ///
    /// Skips non-fatal malformed SDUs already cleared by `stage_next_sdu()`, discards staged
    /// packets with no active route, and wakes other waiting handles before returning fatal
    /// errors such as `LinkClosed`.
    async fn lock_matching_packet(
        &self,
    ) -> Result<AsyncMutexGuard<'a, Mtx, BearerRx<Rx>>, BearerRecvError> {
        let mut lock = self.router.bearer_rx.lock().await;
        loop {
            let opcode = match lock.peek_opcode().await {
                Ok(opcode) if self.filter.matches(opcode) => return Ok(lock),
                Ok(opcode) => opcode,
                Err(e) if e.is_fatal() => {
                    drop(lock);
                    self.router.route_notifier.notify_all();
                    return Err(e);
                }
                // `stage_next_sdu()` already consumed and cleared the malformed SDU.
                Err(_) => continue,
            };

            // The staged packet does not match this handle's filter; check whether another active
            // route owns it.
            let routes = self.router.routes.lock();
            // TODO(https://fxbug.dev/592742766): Unsolicited packets targeting an active but idle
            // route (such as `Responses` or `Confirmations` between transactions) remain staged
            // and head-of-line block other routes until that handle polls or drops.
            if RouteFilter::for_opcode(opcode).is_some_and(|target| routes.is_active(target)) {
                // Leave the packet staged for its active owner and sleep until a handle consumes
                // it, drops (`retire_route`), or the link closes. Do not call `notify_all()`
                // here, or multiple waiters will livelock on an idle route's packet.
                //
                // Hold both guards until `wait_and` links this waiter (the closure runs
                // synchronously on first poll before yielding, so `routes` is never held across
                // suspension):
                // - `routes`: prevents a lost wakeup if the owner drops via `retire_route`.
                // - `lock`: prevents a lost wakeup if the owner consumes the packet and notifies
                //   before this waiter is linked.
                lock = {
                    self.router
                        .route_notifier
                        .wait_and(move || {
                            drop(routes);
                            drop(lock);
                        })
                        .await;
                    self.router.bearer_rx.lock().await
                };
            } else {
                // No active handle owns this opcode (unrouted, unclaimed, or retired); discard the
                // staged packet and keep `lock` to read the next SDU.
                drop(routes);
                lock.discard_staged_packet();
            }
        }
    }

    /// Awaits the next packet matching this handle's `RouteFilter`.
    pub async fn next_packet<'b>(
        &mut self,
        buf: &'b mut [MaybeUninit<u8>],
    ) -> Result<&'b mut Packet, BearerRecvError> {
        let mut lock = self.lock_matching_packet().await?;
        let packet_res = lock.next_packet(buf).await;
        drop(lock);
        self.router.route_notifier.notify_all();
        packet_res
    }

    /// Awaits the next packet matching this handle's `RouteFilter`, passes it to `f`, and
    /// consumes it without copying into a caller buffer.
    pub async fn with_next_packet<T>(
        &mut self,
        f: impl FnOnce(&Packet) -> T,
    ) -> Result<T, BearerRecvError> {
        let mut lock = self.lock_matching_packet().await?;
        let res = lock.with_next_packet(f).await;
        drop(lock);
        self.router.route_notifier.notify_all();
        res
    }
}

impl<'a, Rx: L2CapChannelRx, Mtx: RawMutex> AttReceiver for BearerRxHandle<'a, Rx, Mtx> {
    async fn next_packet<'b>(
        &mut self,
        buf: &'b mut [MaybeUninit<u8>],
    ) -> Result<&'b mut Packet, BearerRecvError> {
        self.next_packet(buf).await
    }
    fn set_mtu(&mut self, mtu: u16) {
        BearerRxHandle::set_mtu(self, mtu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::att::bearer::{BearerTx, MAX_SUPPORTED_MTU};
    use crate::att::client::ServerEventStream;
    use crate::att::l2cap::mock::setup_mock_channel;
    use crate::att::l2cap::{L2CapChannelTx, L2CapRecvError};
    use crate::att::pdu::{ATT_HANDLE_VALUE_NTF_HEADER_SIZE, ATT_READ_REQ_SIZE};
    use sapphire_async::executor::BoundedExecutor;
    use sapphire_async::testing::TestExecutor;
    use sapphire_emboss::att::{
        AttHandleValueNtfHeaderWriter, AttHeader, AttReadReq, AttReadReqWriter,
    };
    use sapphire_emboss::{CheckComplete, CheckOk, InfallibleRead};
    use zerocopy::{IntoBytes, TryFromBytes};

    #[test]
    fn test_router_notifications() {
        let (app_channel, server_tx, _server_rx) = setup_mock_channel();
        let mut bearer_tx = BearerTx::new(server_tx);
        let router = BearerRouter::<_>::new(app_channel.receiver);

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let mut event_stream =
                ServerEventStream::new(&router, BearerTx::new(app_channel.sender))
                    .expect("server event stream created");

            let _sender_handle = executor.spawn(async move {
                for i in 0..4u16 {
                    let mut tx_buf = [0u8; 64];
                    let _ = AttHandleValueNtfHeaderWriter::new(
                        &mut tx_buf[..ATT_HANDLE_VALUE_NTF_HEADER_SIZE],
                    )
                    .check_complete()
                    .unwrap()
                    .write_attribute_opcode(Opcode::ATT_HANDLE_VALUE_NTF)
                    .write_attribute_handle(i + 1);
                    tx_buf[ATT_HANDLE_VALUE_NTF_HEADER_SIZE..ATT_HANDLE_VALUE_NTF_HEADER_SIZE + 2]
                        .copy_from_slice(&[0xAA, 0xBB]);
                    let tx_packet =
                        Packet::try_ref_from_bytes(&tx_buf[..ATT_HANDLE_VALUE_NTF_HEADER_SIZE + 2])
                            .unwrap();
                    let _ = bearer_tx.send(tx_packet).await;
                }
                futures::future::pending::<()>().await;
            });

            executor.run_until_stalled();

            let test_listener = executor.spawn(async move {
                let mut rx_buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];

                let ntf1 = event_stream.next(&mut rx_buf).await.unwrap();
                assert_eq!(ntf1.handle().get(), 1);

                let ntf2 = event_stream.next(&mut rx_buf).await.unwrap();
                assert_eq!(ntf2.handle().get(), 2);

                let ntf3 = event_stream.next(&mut rx_buf).await.unwrap();
                assert_eq!(ntf3.handle().get(), 3);

                let ntf4 = event_stream.next(&mut rx_buf).await.unwrap();
                assert_eq!(ntf4.handle().get(), 4);
            });

            executor.run_until_stalled();
            assert!(test_listener.is_finished());
        });
    }

    #[test]
    fn test_router_buffer_too_small_repush() {
        let (app_channel, server_tx, _server_rx) = setup_mock_channel();
        let mut bearer_tx = BearerTx::new(server_tx);
        let router = BearerRouter::<_>::new(app_channel.receiver);

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let notification_rx_handle = router.route_to(RouteFilter::ServerEvents).unwrap();

            let _sender_handle = executor.spawn(async move {
                let mut tx_buf = [0u8; 64];
                let _ = AttHandleValueNtfHeaderWriter::new(
                    &mut tx_buf[..ATT_HANDLE_VALUE_NTF_HEADER_SIZE],
                )
                .check_complete()
                .unwrap()
                .write_attribute_opcode(Opcode::ATT_HANDLE_VALUE_NTF)
                .write_attribute_handle(0x0001);
                tx_buf[ATT_HANDLE_VALUE_NTF_HEADER_SIZE..ATT_HANDLE_VALUE_NTF_HEADER_SIZE + 4]
                    .copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
                let tx_packet =
                    Packet::try_ref_from_bytes(&tx_buf[..ATT_HANDLE_VALUE_NTF_HEADER_SIZE + 4])
                        .unwrap();
                let _ = bearer_tx.send(tx_packet).await;
                futures::future::pending::<()>().await;
            });

            executor.run_until_stalled();

            let test_listener = executor.spawn(async move {
                let mut small_rx_buf = [MaybeUninit::uninit(); 3];
                let mut large_rx_buf = [MaybeUninit::uninit(); 64];

                let mut notification_rx_handle = notification_rx_handle;
                let res = notification_rx_handle.next_packet(&mut small_rx_buf).await;
                assert!(matches!(res, Err(BearerRecvError::BufferTooSmall)));

                let p = notification_rx_handle.next_packet(&mut large_rx_buf).await.unwrap();
                assert_eq!(p.opcode, Opcode::ATT_HANDLE_VALUE_NTF.into());
            });

            executor.run_until_stalled();
            assert!(test_listener.is_finished());
        });
    }

    #[test]
    fn test_router_server_request_inbox() {
        let (app_channel, _server_tx, server_rx) = setup_mock_channel();
        let mut client_tx_bearer = BearerTx::new(app_channel.sender);
        let router = BearerRouter::<_>::new(server_rx);

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let mut server_rx_handle = router.route_to(RouteFilter::Requests).unwrap();

            let sender_handle = executor.spawn(async move {
                let mut buf = [0u8; ATT_READ_REQ_SIZE];
                let _ = AttReadReqWriter::new(&mut buf[..])
                    .check_complete()
                    .unwrap()
                    .write_attribute_opcode(Opcode::ATT_READ_REQ)
                    .write_attribute_handle(0x0001);
                let tx_packet = Packet::try_ref_from_bytes(&buf[..]).unwrap();
                let _ = client_tx_bearer.send(tx_packet).await;
            });

            let test_server_listener = executor.spawn(async move {
                let mut rx_buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                let p = server_rx_handle.next_packet(&mut rx_buf).await.unwrap();
                assert_eq!(p.opcode, Opcode::ATT_READ_REQ.into());
                let req = AttReadReq::new(p.as_bytes()).check_ok().unwrap();
                assert_eq!(req.attribute_handle().read(), 0x0001);
            });

            executor.run_until_stalled();
            assert!(sender_handle.is_finished());
            assert!(test_server_listener.is_finished());
        });
    }

    #[test]
    fn test_router_route_to_duplicate_returns_none() {
        let (app_channel, _server_tx, _server_rx) = setup_mock_channel();
        let router = BearerRouter::<_>::new(app_channel.receiver);
        assert!(router.route_to(RouteFilter::Responses).is_some());
        assert!(router.route_to(RouteFilter::Responses).is_none());
        assert!(router.route_to(RouteFilter::Requests).is_some());
        assert!(router.route_to(RouteFilter::Requests).is_none());
        assert!(router.route_to(RouteFilter::ServerEvents).is_some());
        assert!(router.route_to(RouteFilter::ServerEvents).is_none());
        assert!(router.route_to(RouteFilter::Confirmations).is_some());
        assert!(router.route_to(RouteFilter::Confirmations).is_none());
    }

    /// Tests that a routed receiver reports a closed link instead of spinning forever.
    #[test]
    fn test_router_next_packet_returns_after_link_closed() {
        struct ClosedOnceRx {
            recv_calls: usize,
        }

        impl L2CapChannelRx for ClosedOnceRx {
            async fn recv<'a>(
                &mut self,
                _buffer: &'a mut [MaybeUninit<u8>],
            ) -> Result<&'a mut [u8], L2CapRecvError> {
                self.recv_calls += 1;
                assert_eq!(
                    self.recv_calls, 1,
                    "single waiter polled closed L2CapChannelRx again after LinkClosed"
                );
                Err(L2CapRecvError::LinkClosed)
            }
        }

        let router = BearerRouter::<_>::new(ClosedOnceRx { recv_calls: 0 });

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let mut rx_handle = router.route_to(RouteFilter::ServerEvents).unwrap();
            let test_listener = executor.spawn(async move {
                let mut rx_buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                let res = rx_handle.next_packet(&mut rx_buf).await;
                assert!(matches!(res, Err(BearerRecvError::LinkClosed)));
            });

            executor.run_until_stalled();
            assert!(test_listener.is_finished());
        });
    }

    /// Tests that `with_next_packet` and multiple concurrent waiters all observe `LinkClosed`.
    #[test]
    fn test_router_multiple_waiters_and_with_next_packet_return_after_link_closed() {
        let (app_channel, server_tx, _server_rx) = setup_mock_channel();
        let router = BearerRouter::<_>::new(app_channel.receiver);

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let mut events_handle = router.route_to(RouteFilter::ServerEvents).unwrap();
            let mut cfm_handle = router.route_to(RouteFilter::Confirmations).unwrap();

            let events_listener = executor.spawn(async move {
                let mut rx_buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                let res = events_handle.next_packet(&mut rx_buf).await;
                assert!(matches!(res, Err(BearerRecvError::LinkClosed)));
            });

            let cfm_listener = executor.spawn(async move {
                let res = cfm_handle.with_next_packet(|_| ()).await;
                assert!(matches!(res, Err(BearerRecvError::LinkClosed)));
            });

            executor.run_until_stalled();
            assert!(!events_listener.is_finished());
            assert!(!cfm_listener.is_finished());

            drop(server_tx);

            executor.run_until_stalled();
            assert!(events_listener.is_finished());
            assert!(cfm_listener.is_finished());
        });
    }

    /// Tests that `lock_matching_packet` skips malformed SDUs and delivers the next valid packet.
    #[test]
    fn test_router_skips_malformed_sdu() {
        let (app_channel, mut server_tx, _server_rx) = setup_mock_channel();
        let router = BearerRouter::<_>::new(app_channel.receiver);

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let mut requests_handle = router.route_to(RouteFilter::Requests).unwrap();

            let sender_handle = executor.spawn(async move {
                // Send malformed SDUs (empty packet and invalid opcode) before a valid request.
                server_tx.send(&[]).await.expect("send succeeds");
                server_tx.send(&[0xff, 0x01, 0x02]).await.expect("send succeeds");

                let mut req_buf = [0u8; ATT_READ_REQ_SIZE];
                let _ = AttReadReqWriter::new(&mut req_buf)
                    .check_complete()
                    .unwrap()
                    .write_attribute_opcode(Opcode::ATT_READ_REQ)
                    .write_attribute_handle(0x0042);
                server_tx.send(&req_buf).await.expect("send succeeds");
            });

            let receiver_handle = executor.spawn(async move {
                let mut rx_buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                let p = requests_handle.next_packet(&mut rx_buf).await.unwrap();
                assert_eq!(p.opcode, Opcode::ATT_READ_REQ.into());
                let req = AttReadReq::new(p.as_bytes()).check_ok().unwrap();
                assert_eq!(req.attribute_handle().read(), 0x0042);
            });

            executor.run_until_stalled();
            assert!(sender_handle.is_finished());
            assert!(receiver_handle.is_finished());
        });
    }

    async fn send_raw_packet<Tx: L2CapChannelTx>(tx: &mut BearerTx<Tx>, bytes: &[u8]) {
        tx.send(Packet::try_ref_from_bytes(bytes).unwrap()).await.unwrap();
    }

    /// Tests that unimplemented request opcodes route to `RouteFilter::Requests` (so an active
    /// server can reply with `Request Not Supported`), while `ATT_SIGNED_WRITE_CMD` is unrouted.
    #[test]
    fn test_route_filter_for_opcode() {
        assert_eq!(
            RouteFilter::for_opcode(Opcode::ATT_READ_MULTIPLE_REQ),
            Some(RouteFilter::Requests)
        );
        assert_eq!(
            RouteFilter::for_opcode(Opcode::ATT_READ_MULTIPLE_VARIABLE_REQ),
            Some(RouteFilter::Requests)
        );
        assert_eq!(RouteFilter::for_opcode(Opcode::ATT_SIGNED_WRITE_CMD), None);
    }

    /// Tests that multiple concurrent waiters block without livelocking on a packet owned by an
    /// active idle route, and unblock once that handle consumes it.
    #[test]
    fn test_router_idle_route_blocks_without_livelock() {
        let (app_channel, server_tx, _server_rx) = setup_mock_channel();
        let mut bearer_tx = BearerTx::new(server_tx);
        let router = BearerRouter::<_>::new(app_channel.receiver);

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let mut events = router.route_to(RouteFilter::ServerEvents).unwrap();
            let mut responses = router.route_to(RouteFilter::Responses).unwrap();
            let mut confirmations = router.route_to(RouteFilter::Confirmations).unwrap();

            let events_task = executor.spawn(async move {
                let mut buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                assert_eq!(
                    events.next_packet(&mut buf).await.unwrap().opcode,
                    Opcode::ATT_HANDLE_VALUE_NTF.into()
                );
            });
            let responses_task = executor.spawn(async move {
                let mut buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                assert_eq!(
                    responses.next_packet(&mut buf).await.unwrap().opcode,
                    Opcode::ATT_READ_RSP.into()
                );
            });

            let _sender = executor.spawn(async move {
                send_raw_packet(&mut bearer_tx, &[u8::from(Opcode::ATT_HANDLE_VALUE_CFM)]).await;
                send_raw_packet(
                    &mut bearer_tx,
                    &[u8::from(Opcode::ATT_HANDLE_VALUE_NTF), 0x01, 0x00, 0xAA],
                )
                .await;
                send_raw_packet(&mut bearer_tx, &[u8::from(Opcode::ATT_READ_RSP), 0x42]).await;
                futures::future::pending::<()>().await;
            });

            executor.run_until_stalled();
            assert!(!events_task.is_finished());
            assert!(!responses_task.is_finished());

            let cfm_task = executor.spawn(async move {
                confirmations
                    .with_next_packet(|p| assert_eq!(p.opcode, Opcode::ATT_HANDLE_VALUE_CFM.into()))
                    .await
                    .unwrap();
            });

            executor.run_until_stalled();
            assert!(cfm_task.is_finished());
            assert!(events_task.is_finished());
            assert!(responses_task.is_finished());
        });
    }

    /// Tests that dropping a `BearerRxHandle` permanently retires the route and unblocks waiters.
    #[test]
    fn test_router_retired_route_unblocks_waiting_handles() {
        let (app_channel, server_tx, _server_rx) = setup_mock_channel();
        let mut bearer_tx = BearerTx::new(server_tx);
        let router = BearerRouter::<_>::new(app_channel.receiver);

        BoundedExecutor::new(TestExecutor::new(), |executor| {
            let req_handle = router.route_to(RouteFilter::Requests).unwrap();
            let mut events = router.route_to(RouteFilter::ServerEvents).unwrap();

            let _sender = executor.spawn(async move {
                send_raw_packet(&mut bearer_tx, &[u8::from(Opcode::ATT_READ_REQ), 0x01, 0x00])
                    .await;
                send_raw_packet(
                    &mut bearer_tx,
                    &[u8::from(Opcode::ATT_HANDLE_VALUE_NTF), 0x01, 0x00, 0xAA],
                )
                .await;
                futures::future::pending::<()>().await;
            });

            let events_task = executor.spawn(async move {
                let mut buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                assert_eq!(
                    events.next_packet(&mut buf).await.unwrap().opcode,
                    Opcode::ATT_HANDLE_VALUE_NTF.into()
                );
            });

            executor.run_until_stalled();
            assert!(!events_task.is_finished());

            assert!(router.route_to(RouteFilter::Requests).is_none());
            drop(req_handle);
            assert!(router.route_to(RouteFilter::Requests).is_none());

            executor.run_until_stalled();
            assert!(events_task.is_finished());
        });
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        /// Collects every byte value recognized as a valid ATT opcode by Emboss.
        fn valid_opcodes() -> Vec<Opcode> {
            (0..=u8::MAX)
                .filter_map(|b| AttHeader::new(&[b]).attribute_opcode().try_read().ok())
                .collect()
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(100))]

            /// For any subset of active routes and any sequence of valid ATT opcodes, packets for
            /// active routes are delivered in FIFO order while unclaimed and unrouted opcodes are
            /// discarded without blocking or livelocking.
            #[test]
            fn test_router_delivers_active_and_discards_unrouted(
                active in any::<[bool; ROUTE_COUNT]>(),
                // Capped at 12 so all packets fit in `MockL2CapMpscCfg`'s 16-slot queue.
                opcodes in prop::collection::vec(proptest::sample::select(valid_opcodes()), 1..=12),
            ) {
                let (app_channel, server_tx, _server_rx) = setup_mock_channel();
                let mut bearer_tx = BearerTx::new(server_tx);
                let router = BearerRouter::<_>::new(app_channel.receiver);

                let routes = [
                    RouteFilter::Responses,
                    RouteFilter::Requests,
                    RouteFilter::ServerEvents,
                    RouteFilter::Confirmations,
                ];
                // Partition the stream into expected `(opcode, seq)` deliveries per active route;
                // packets for unclaimed routes or unrouted opcodes should be discarded.
                let mut expected: [Vec<(u8, u8)>; ROUTE_COUNT] = Default::default();
                for (seq, &op) in opcodes.iter().enumerate() {
                    if let Some(target) = RouteFilter::for_opcode(op) {
                        let idx = route_index(target);
                        if active[idx] {
                            expected[idx].push((u8::from(op), seq as u8));
                        }
                    }
                }

                BoundedExecutor::new(TestExecutor::new(), |executor| {
                    // Claim each active route and spawn a receiver verifying FIFO delivery.
                    let mut listeners = Vec::new();
                    for (idx, filter) in routes.into_iter().enumerate() {
                        if !active[idx] {
                            continue;
                        }
                        let mut handle = router.route_to(filter).unwrap();
                        let route_expected = std::mem::take(&mut expected[idx]);
                        let has_expected = !route_expected.is_empty();

                        let task = executor.spawn(async move {
                            let mut buf = [MaybeUninit::uninit(); MAX_SUPPORTED_MTU];
                            if route_expected.is_empty() {
                                // Still poll so routes with no matching packets exercise
                                // concurrent parked waiters on `route_notifier`.
                                let _ = handle.next_packet(&mut buf).await;
                            } else {
                                for (exp_op, exp_seq) in route_expected {
                                    let p = handle.next_packet(&mut buf).await.unwrap();
                                    assert_eq!((p.opcode, p.data[0]), (exp_op, exp_seq));
                                }
                            }
                        });
                        listeners.push((task, has_expected));
                    }

                    // Tag each packet with its index as a 1-byte payload to check exact FIFO
                    // ordering, then hold the sender open so parked waiters don't see `LinkClosed`.
                    let _sender = executor.spawn(async move {
                        for (seq, op) in opcodes.into_iter().enumerate() {
                            send_raw_packet(&mut bearer_tx, &[u8::from(op), seq as u8]).await;
                        }
                        futures::future::pending::<()>().await;
                    });

                    // Active routes with matching packets must finish; routes with none must
                    // remain parked without livelocking or receiving another route's packet.
                    executor.run_until_stalled();
                    for (task, has_expected) in listeners {
                        assert_eq!(task.is_finished(), has_expected);
                    }
                });
            }
        }
    }
}
