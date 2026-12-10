// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, format_err};
use bt_rfcomm::ServerChannel;
use bt_rfcomm::frame::mux_commands::RlsError;
use detachable_map::{DetachableMap, DetachableWeak};
use fuchsia_bluetooth::types::PeerId;
use futures::FutureExt;
use futures::future::FusedFuture;
use futures::lock::Mutex;
use log::{debug, info, trace};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::rfcomm::diagnostics::Diagnostics;
use crate::rfcomm::inspect::{ChannelRegistrationInspect, ClientsInspect, RfcommServerInspect};
use crate::rfcomm::session::{OutboundChannelFn, Session, SessionRunner};
use crate::rfcomm::transport::BrEdrChannel;
use crate::rfcomm::types::{Error as RfcommError, SecurityRequirements};

/// Callback invoked to deliver an inbound RFCOMM channel opened by a remote peer.
///
/// Returning `Err` rejects the incoming DLC. The callback runs synchronously while holding
/// `Clients`' lock, so implementations must not block or re-enter `RfcommServer`.
pub type InboundChannelFn<C> =
    Box<dyn Fn(PeerId, ServerChannel, C) -> Result<(), RfcommError> + Send + Sync>;

/// An RFCOMM client that is registered with the RFCOMM server.
struct RegisteredClient<C, D: Diagnostics> {
    /// Callback used to relay inbound RFCOMM channels to the client.
    inbound_channel_fn: InboundChannelFn<C>,
    /// The security requirements associated with the client's registration.
    security_requirements: SecurityRequirements,
    /// The inspect entry for this registration.
    _inspect: ChannelRegistrationInspect<D>,
}

/// Manages the current clients of the RFCOMM server. Provides an API for registering,
/// unregistering, and relaying RFCOMM channels to clients.
pub struct Clients<C, D: Diagnostics> {
    inner: Arc<Mutex<ClientsInner<C, D>>>,
}

impl<C, D: Diagnostics> Clone for Clients<C, D> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

pub struct ClientsInner<C, D: Diagnostics> {
    /// The currently registered clients. Each registered client is identified by a unique
    /// ServerChannel and can be inspected.
    channel_receivers: HashMap<ServerChannel, RegisteredClient<C, D>>,
    /// The inspect node for the set of clients.
    inspect: ClientsInspect<D>,
}

impl<C, D: Diagnostics> Clients<C, D> {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ClientsInner {
                channel_receivers: HashMap::new(),
                inspect: ClientsInspect::default(),
            })),
        }
    }

    /// Records the registered clients in `inspect`.
    fn attach_inspect(&self, inspect: ClientsInspect<D>) {
        if let Some(mut inner) = self.inner.try_lock() {
            inner.inspect = inspect;
        }
    }

    /// Returns the number of available spaces for clients that can be registered.
    async fn available_space(&self) -> usize {
        let inner = self.inner.lock().await;
        ServerChannel::all().filter(|sc| !inner.channel_receivers.contains_key(&sc)).count()
    }

    /// Removes the client that has registered `server_channel`.
    async fn remove(&self, server_channel: &ServerChannel) {
        let _ = self.inner.lock().await.channel_receivers.remove(server_channel);
    }

    /// Clears all the registered clients.
    async fn clear(&self) {
        self.inner.lock().await.channel_receivers.clear();
    }

    /// Reserves the next available ServerChannel for a client. Incoming peer connections are
    /// delivered to `inbound_channel_fn`.
    ///
    /// If allocated, returns the ServerChannel assigned to the client, None otherwise.
    pub async fn new_client(
        &self,
        inbound_channel_fn: InboundChannelFn<C>,
        security_requirements: SecurityRequirements,
    ) -> Option<ServerChannel> {
        let mut inner = self.inner.lock().await;
        let new_channel =
            ServerChannel::all().find(|sc| !inner.channel_receivers.contains_key(&sc));
        new_channel.map(|channel| {
            trace!(server_channel:% = channel; "Reserving RFCOMM channel");
            let tagged_client = RegisteredClient {
                inbound_channel_fn,
                security_requirements,
                _inspect: inner.inspect.register_channel(channel),
            };
            let _ = inner.channel_receivers.insert(channel, tagged_client);
            channel
        })
    }

    /// Delivers the `channel` to the client that has registered the `server_channel`.
    /// Returns an error if delivery fails, if there is no such client, or if `session_security`
    /// does not satisfy the client's registered security requirements.
    pub async fn deliver_channel(
        &self,
        peer_id: PeerId,
        server_channel: ServerChannel,
        channel: C,
        session_security: SecurityRequirements,
    ) -> Result<(), RfcommError> {
        trace!(peer_id:%, server_channel:%; "Delivering RFCOMM channel to client");
        let inner = self.inner.lock().await;
        let client = inner
            .channel_receivers
            .get(&server_channel)
            .ok_or_else(|| RfcommError::from(format_err!("{server_channel:?} not registered")))?;
        if !session_security.satisfies(&client.security_requirements) {
            return Err(format_err!(
                "Session security {:?} does not satisfy requirements {:?} for {server_channel:?}",
                session_security,
                client.security_requirements
            )
            .into());
        }
        (client.inbound_channel_fn)(peer_id, server_channel, channel)
    }
}

/// A `Future` that drives an active RFCOMM session in [`RfcommServer`].
///
/// Resolves when the session terminates and removes the peer's session entry from `RfcommServer`.
/// Dropping `SessionFuture` early detaches and tears down the session immediately.
#[must_use = "SessionFuture must be polled to drive the RFCOMM session"]
pub struct SessionFuture {
    runner: SessionRunner,
    /// Removes the peer's session entry from `RfcommServer`. Boxed so that `SessionFuture` is not
    /// generic over the server's `BrEdrChannel` or `Diagnostics` types.
    detach_session: Option<Box<dyn FnOnce() + Send>>,
}

impl SessionFuture {
    fn new<C: BrEdrChannel, D: Diagnostics>(
        runner: SessionRunner,
        session: DetachableWeak<PeerId, Session<C, D>>,
    ) -> Self {
        Self { runner, detach_session: Some(Box::new(move || session.detach())) }
    }
}

impl std::fmt::Debug for SessionFuture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionFuture").field("active", &self.detach_session.is_some()).finish()
    }
}

impl Future for SessionFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let res = self.runner.poll_unpin(cx);
        if res.is_ready()
            && let Some(detach) = self.detach_session.take()
        {
            detach();
        }
        res
    }
}

impl FusedFuture for SessionFuture {
    fn is_terminated(&self) -> bool {
        self.detach_session.is_none()
    }
}

impl Drop for SessionFuture {
    fn drop(&mut self) {
        if let Some(detach) = self.detach_session.take() {
            detach();
        }
    }
}

/// The RfcommServer handles connection requests from profiles clients and remote peers.
pub struct RfcommServer<C: BrEdrChannel, D: Diagnostics> {
    /// The currently registered profile clients of the RFCOMM server.
    clients: Clients<C, D>,

    /// Active sessions between us and a remote peer. Each Session will multiplex
    /// RFCOMM connections over a single L2CAP channel.
    /// There can only be one session per remote peer. See RFCOMM Section 5.2.
    sessions: DetachableMap<PeerId, Session<C, D>>,

    /// Inspect node for Sessions to attach to.
    inspect: RfcommServerInspect<D>,
}

impl<C: BrEdrChannel, D: Diagnostics> RfcommServer<C, D> {
    pub fn new() -> Self {
        Self {
            clients: Clients::new(),
            sessions: DetachableMap::new(),
            inspect: RfcommServerInspect::default(),
        }
    }

    /// Records the state of this server under `parent` as `name`.
    pub fn attach_inspect(&mut self, parent: &D, name: &str) {
        self.inspect = RfcommServerInspect::new(parent, name);
        self.clients.attach_inspect(self.inspect.create_clients_inspect());
    }

    /// Returns true if a session identified by `id` exists and is currently
    /// active.
    /// An RFCOMM Session is active if there is a currently running processing task.
    pub fn is_active_session(&mut self, id: &PeerId) -> bool {
        self.sessions.get(id).is_some_and(|session| session.upgrade().is_some())
    }

    /// Returns the number of available server channels in this server.
    pub async fn available_server_channels(&self) -> usize {
        self.clients.available_space().await
    }

    /// De-allocates the server `channels` provided.
    pub async fn free_server_channels(&mut self, channels: &HashSet<ServerChannel>) {
        for sc in channels {
            self.clients.remove(sc).await;
        }
    }

    /// De-allocates all the server channels in this server.
    pub async fn free_all_server_channels(&mut self) {
        self.clients.clear().await;
    }

    /// Reserves the next available ServerChannel for a client. Incoming peer connections are
    /// delivered to `inbound_channel_fn`.
    ///
    /// Returns the allocated ServerChannel.
    pub async fn allocate_server_channel(
        &mut self,
        inbound_channel_fn: InboundChannelFn<C>,
        security_requirements: SecurityRequirements,
    ) -> Option<ServerChannel> {
        self.clients.new_client(inbound_channel_fn, security_requirements).await
    }

    /// Opens an RFCOMM channel specified by `server_channel` with the remote peer, delivering
    /// the result to `channel_request_fn`.
    ///
    /// Returns an error if there is no session established with the peer.
    pub async fn open_rfcomm_channel(
        &mut self,
        peer_id: PeerId,
        server_channel: ServerChannel,
        channel_request_fn: OutboundChannelFn<C>,
    ) -> Result<(), Error> {
        trace!(peer_id:%, server_channel:%; "Opening RFCOMM channel");

        match self.sessions.get(&peer_id).and_then(|s| s.upgrade()) {
            None => {
                // Peer either disconnected or doesn't exist.
                let _ = channel_request_fn(Err(RfcommError::Failed));
                Err(format_err!("Invalid peer ID {peer_id}"))
            }
            Some(session) => {
                session.open_rfcomm_channel(server_channel, channel_request_fn).await;
                Ok(())
            }
        }
    }

    /// Handles the establishment of a new L2CAP connection.
    ///
    /// Creates and stores a new RFCOMM Session for the provided `l2cap` channel, returning a
    /// [`SessionFuture`] that cleans up the session entry upon termination or drop.
    /// Returns Error if an active session already exists for the peer `id`.
    pub fn new_l2cap_connection(
        &mut self,
        peer_id: PeerId,
        l2cap: C,
        security_requirements: SecurityRequirements,
    ) -> Result<SessionFuture, Error> {
        if self.is_active_session(&peer_id) {
            return Err(format_err!("RFCOMM Session already exists with peer {peer_id}"));
        }
        info!(peer_id:%, max_tx:% = l2cap.max_tx_packet_size(); "Handling new L2CAP connection for the RFCOMM PSM");

        // Create a new RFCOMM Session with the provided `channel_opened_callback` which will be
        // called anytime an RFCOMM channel is created. Opened RFCOMM channels will be delivered
        // to the `clients` of the `RfcommServer`.
        let clients = self.clients.clone();
        let channel_opened_callback = Box::new(move |server_channel, channel| {
            let peer_id = peer_id;
            let clients = clients.clone();
            async move {
                clients
                    .deliver_channel(peer_id, server_channel, channel, security_requirements)
                    .await
            }
            .boxed()
        });
        let (session, runner) = Session::create(peer_id, l2cap, channel_opened_callback);
        session.attach_inspect(self.inspect.create_session_inspect(peer_id));
        if self.sessions.insert(peer_id, session).is_some() {
            debug!(peer_id:%; "Overwriting existing RFCOMM session");
        }

        let detached_session = self.sessions.get(&peer_id).expect("just inserted");
        Ok(SessionFuture::new(runner, detached_session))
    }

    /// Requests to close the active RFCOMM session with `peer_id`.
    /// Returns an error if there is no active session with the peer.
    pub async fn disconnect_session(&self, peer_id: PeerId) -> Result<(), RfcommError> {
        let session = self
            .sessions
            .get(&peer_id)
            .and_then(|s| s.upgrade())
            .ok_or(RfcommError::NoActiveSession)?;
        session.close().await;
        Ok(())
    }

    /// Sends a Remote Line Status command for `server_channel` on the active session with
    /// `peer_id`.
    /// Returns an error if there is no active session with the peer.
    pub async fn send_remote_line_status(
        &self,
        peer_id: PeerId,
        server_channel: ServerChannel,
        status: Option<RlsError>,
    ) -> Result<(), RfcommError> {
        let session = self
            .sessions
            .get(&peer_id)
            .and_then(|s| s.upgrade())
            .ok_or(RfcommError::NoActiveSession)?;
        session.send_remote_line_status(server_channel, status).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use async_utils::PollExt;
    use bt_channel_test_support::{
        Transport, create_test_channels, create_test_channels_with_max_tx,
    };
    use bt_rfcomm::frame::mux_commands::*;
    use bt_rfcomm::frame::*;
    use bt_rfcomm::{DLCI, Role};
    use diagnostics_assertions::assert_data_tree;
    use fuchsia_async as fasync;
    use fuchsia_bluetooth::types::Channel;
    use futures::channel::{mpsc, oneshot};
    use futures::task::Poll;
    use futures::{SinkExt, StreamExt};
    use std::pin::pin;
    use test_case::test_case;

    use crate::rfcomm::test_util::{
        expect_frame_received_by_peer, expect_peer_frame, inspect, send_peer_frame,
    };

    fn inbound_channel_relay()
    -> (InboundChannelFn<Channel>, mpsc::UnboundedReceiver<(PeerId, ServerChannel, Channel)>) {
        let (tx, rx) = mpsc::unbounded();
        let f = Box::new(move |peer_id, server_channel, channel| {
            tx.unbounded_send((peer_id, server_channel, channel))
                .map_err(|e| RfcommError::from(format_err!("{e:?}")))
        });
        (f, rx)
    }

    fn setup_rfcomm_manager() -> (fasync::TestExecutor, RfcommServer<Channel, ()>) {
        let exec = fasync::TestExecutor::new();
        let rfcomm = RfcommServer::new();
        (exec, rfcomm)
    }

    #[fuchsia::test]
    async fn test_allocate_server_channel() {
        let mut rfcomm = RfcommServer::<Channel, ()>::new();

        let expected_free_channels = ServerChannel::all().count();
        assert_eq!(rfcomm.available_server_channels().await, expected_free_channels);

        // Allocating a server channel should be OK.
        let first_channel = rfcomm
            .allocate_server_channel(Box::new(|_, _, _| Ok(())), SecurityRequirements::default())
            .await
            .expect("should allocate");

        // Allocate the remaining n-1 channels.
        let mut n = expected_free_channels - 1;
        while n > 0 {
            assert!(
                rfcomm
                    .allocate_server_channel(
                        Box::new(|_, _, _| Ok(())),
                        SecurityRequirements::default(),
                    )
                    .await
                    .is_some()
            );
            n -= 1;
        }

        // Allocating another should fail.
        assert_eq!(rfcomm.available_server_channels().await, 0);
        assert!(
            rfcomm
                .allocate_server_channel(
                    Box::new(|_, _, _| Ok(())),
                    SecurityRequirements::default(),
                )
                .await
                .is_none()
        );

        // De-allocating should work.
        let single_channel = vec![first_channel].into_iter().collect();
        rfcomm.free_server_channels(&single_channel).await;

        // We should be able to allocate another now that space has freed.
        assert!(
            rfcomm
                .allocate_server_channel(
                    Box::new(|_, _, _| Ok(())),
                    SecurityRequirements::default(),
                )
                .await
                .is_some()
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_new_l2cap_connection(transport: Transport) {
        let (mut exec, mut rfcomm) = setup_rfcomm_manager();

        let id = PeerId(123);
        let (mut remote, channel) = create_test_channels(transport);
        let mut session_fut = rfcomm
            .new_l2cap_connection(id, channel, SecurityRequirements::default())
            .expect("new connection should succeed");

        // The Session should still be active.
        assert!(rfcomm.is_active_session(&id));
        exec.run_until_stalled(&mut session_fut).expect_pending("session should be active");
        assert!(!session_fut.is_terminated());

        // Simulate peer sending RFCOMM data to the session - should be OK.
        let buf = [0x00, 0x00, 0x00];
        let mut write_fut = remote.send(buf.to_vec());
        exec.run_until_stalled(&mut write_fut)
            .expect("should be ready")
            .expect("write should succeed");

        // Remote peer disconnects - drive the background processing task to detect disconnection.
        drop(remote);
        exec.run_until_stalled(&mut session_fut).expect("session future should finish");
        assert!(session_fut.is_terminated());

        // The session should be inactive now.
        assert!(!rfcomm.is_active_session(&id));
        // Checking again is OK.
        assert!(!rfcomm.is_active_session(&id));
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_new_rfcomm_channel_is_relayed_to_client(transport: Transport) {
        let (mut exec, mut rfcomm) = setup_rfcomm_manager();

        // Profile-client reserves a server channel.
        let (deliver_fn, mut delivered_channels) = inbound_channel_relay();
        let first_channel = {
            let fut = rfcomm.allocate_server_channel(deliver_fn, SecurityRequirements::default());
            let mut fut = pin!(fut);
            match exec.run_until_stalled(&mut fut) {
                Poll::Ready(Some(sc)) => sc,
                x => panic!("Expected server channel but got {:?}", x),
            }
        };

        let profile_client_fut = delivered_channels.next();
        let mut profile_client_fut = pin!(profile_client_fut);
        exec.run_until_stalled(&mut profile_client_fut)
            .expect_pending("waiting for connection request");

        // Start up a session with remote peer.
        let id = PeerId(1);
        let (local, mut remote) = create_test_channels(transport);
        let mut session_fut = rfcomm
            .new_l2cap_connection(id, local, SecurityRequirements::default())
            .expect("new connection should succeed");
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");
        assert!(rfcomm.is_active_session(&id));

        // Remote peer requests to start up session multiplexer.
        let sabm = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, sabm);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");
        // Expect to send a positive response to the peer.
        expect_frame_received_by_peer(&mut exec, &mut remote);

        // Remote peer requests to open an RFCOMM channel.
        let user_dlci = first_channel.to_dlci(Role::Responder).unwrap();
        let user_sabm = Frame::make_sabm_command(Role::Initiator, user_dlci);
        send_peer_frame(&mut exec, &mut remote, user_sabm);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");
        // Expect to send a positive response to the peer.
        expect_frame_received_by_peer(&mut exec, &mut remote);

        // The Session should open a new RFCOMM channel for the provided `user_dlci`, and
        // the Channel should be relayed to the profile client.
        assert_matches!(
            exec.run_until_stalled(&mut profile_client_fut),
            Poll::Ready(Some((peer_id, server_channel, _)))
                if peer_id == id && server_channel == first_channel
        );
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_register_and_deliver_inbound_channel_to_clients(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        exec.run_singlethreaded(async move {
            let clients = Clients::<Channel, ()>::new();

            // Initial capacity is the range of all valid Server Channels (1..30).
            let mut expected_space = 30;
            assert_eq!(clients.available_space().await, expected_space);

            // Attempting to deliver an inbound channel for an unregistered ServerChannel should be
            // an error.
            let random_server_channel = ServerChannel::try_from(10).unwrap();
            let (local, _remote) = create_test_channels(transport);
            assert!(
                clients
                    .deliver_channel(
                        PeerId(1),
                        random_server_channel,
                        local,
                        SecurityRequirements::default(),
                    )
                    .await
                    .is_err()
            );

            // Registering a new client should be OK.
            let (deliver_fn, rx) = inbound_channel_relay();
            let server_channel =
                clients.new_client(deliver_fn, SecurityRequirements::default()).await.unwrap();
            expected_space -= 1;
            assert_eq!(clients.available_space().await, expected_space);

            // Delivering channel to registered client should be OK.
            let (local, _remote) = create_test_channels(transport);
            assert!(
                clients
                    .deliver_channel(
                        PeerId(1),
                        server_channel,
                        local,
                        SecurityRequirements::default(),
                    )
                    .await
                    .is_ok()
            );

            // Client disconnects - delivering a new channel should fail.
            drop(rx);
            let (local, _remote) = create_test_channels(transport);
            assert!(
                clients
                    .deliver_channel(
                        PeerId(1),
                        server_channel,
                        local,
                        SecurityRequirements::default(),
                    )
                    .await
                    .is_err()
            );

            // Registering a client with security requirements enforces session security on delivery.
            let (deliver_sec, mut sec_rx) = inbound_channel_relay();
            let reqs = SecurityRequirements {
                authentication_required: true,
                secure_connections_required: true,
            };
            let sec_channel = clients.new_client(deliver_sec, reqs).await.unwrap();
            let (local, _remote) = create_test_channels(transport);
            assert!(
                clients
                    .deliver_channel(
                        PeerId(1),
                        sec_channel,
                        local,
                        SecurityRequirements::default(),
                    )
                    .await
                    .is_err()
            );
            assert!(sec_rx.next().now_or_never().is_none());

            let (local, _remote) = create_test_channels(transport);
            assert!(clients.deliver_channel(PeerId(1), sec_channel, local, reqs).await.is_ok());
            assert_matches!(
                sec_rx.next().await,
                Some((PeerId(1), ch, _)) if ch == sec_channel
            );
        })
    }

    #[fuchsia::test]
    async fn clients_inspect_tree() {
        let inspect = inspect::Inspector::default();
        let clients = Clients::<(), _>::new();
        clients.attach_inspect(ClientsInspect::new(inspect.root(), "advertised_channels"));

        // Default inspect tree.
        assert_data_tree!(inspect, root: {
            advertised_channels: {
            }
        });

        // New client is ok.
        let ch_number1 = clients
            .new_client(Box::new(|_, _, _| Ok(())), SecurityRequirements::default())
            .await
            .expect("valid client");
        let ch_number_raw1 = u8::from(ch_number1) as u64;
        assert_data_tree!(inspect, root: {
            advertised_channels: {
                channel_number0: ch_number_raw1,
            }
        });

        // Multiple clients is ok.
        let ch_number2 = clients
            .new_client(Box::new(|_, _, _| Ok(())), SecurityRequirements::default())
            .await
            .expect("valid client");
        let ch_number_raw2 = u8::from(ch_number2) as u64;
        assert_data_tree!(inspect, root: {
            advertised_channels: {
                channel_number0: ch_number_raw1,
                channel_number1: ch_number_raw2,
            }
        });

        // Removing a client should result in an updated inspect tree.
        clients.remove(&ch_number1).await;
        assert_data_tree!(inspect, root: {
            advertised_channels: {
                channel_number1: ch_number_raw2,
            }
        });
    }

    /// Returns a `OutboundChannelFn` and a `oneshot::Receiver` that resolves with the requested
    /// channel or error.
    fn make_channel_request()
    -> (OutboundChannelFn<Channel>, oneshot::Receiver<Result<Channel, RfcommError>>) {
        let (tx, rx) = oneshot::channel();
        let f =
            Box::new(move |res| tx.send(res).map_err(|e| RfcommError::from(format_err!("{e:?}"))));
        (f, rx)
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_request_outbound_connection_succeeds(transport: Transport) {
        let (mut exec, mut rfcomm) = setup_rfcomm_manager();

        // Start up a session with remote peer.
        let id = PeerId(1);
        let local_max_packet_size: usize = 700;
        let (local, mut remote) =
            create_test_channels_with_max_tx(transport, local_max_packet_size);
        let mut session_fut = rfcomm
            .new_l2cap_connection(id, local, SecurityRequirements::default())
            .expect("new connection should succeed");
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");

        // Simulate a client connect request.
        let (channel_request_fn, mut connect_request_fut) = make_channel_request();
        exec.run_until_stalled(&mut connect_request_fut).expect_pending("waiting for channel");
        // We expect the open channel request to be OK - still awaiting the channel.
        let server_channel = ServerChannel::try_from(9).unwrap();
        let expected_dlci = server_channel.to_dlci(Role::Responder).unwrap();
        let mut outbound_fut =
            Box::pin(rfcomm.open_rfcomm_channel(id, server_channel, channel_request_fn));
        assert_matches!(exec.run_until_stalled(&mut outbound_fut), Poll::Ready(Ok(_)));
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");
        exec.run_until_stalled(&mut connect_request_fut).expect_pending("waiting for channel");

        // Expect to send a frame to the peer - SABM for mux startup.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // Simulate peer responding positively.
        let ua = Frame::make_ua_response(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, ua);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");

        // Expect to send a frame to peer - parameter negotiation.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // Simulate peer responding positively with a larger max packet size.
        let data = MuxCommand {
            params: MuxCommandParams::ParameterNegotiation(ParameterNegotiationParams {
                dlci: expected_dlci,
                credit_based_flow_handshake: CreditBasedFlowHandshake::SupportedResponse,
                priority: 12,
                max_frame_size: 900,
                initial_credits: 1,
            }),
            command_response: CommandResponse::Response,
        };
        let pn_response = Frame::make_mux_command(Role::Responder, data);
        send_peer_frame(&mut exec, &mut remote, pn_response);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");

        // Expect to send a frame to peer - SABM for channel opening.
        expect_frame_received_by_peer(&mut exec, &mut remote);
        // Simulate peer responding positively.
        let ua = Frame::make_ua_response(Role::Responder, expected_dlci);
        send_peer_frame(&mut exec, &mut remote, ua);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");

        // The channel should be established and relayed to the client that requested it.
        let channel_held_by_client = match exec.run_until_stalled(&mut connect_request_fut) {
            Poll::Ready(Ok(Ok(c))) => c,
            x => panic!("Expected future ready with channel, got: {x:?}"),
        };
        // The reported max TX should be our preferred max TX since ours is smaller. Less 6 bytes
        // for the RFCOMM header.
        let expected_rfcomm_max_tx = local_max_packet_size - 6;
        assert_eq!(channel_held_by_client.max_tx_packet_size(), expected_rfcomm_max_tx);
    }

    #[fuchsia::test]
    fn test_request_outbound_connection_invalid_peer() {
        let (mut exec, mut rfcomm) = setup_rfcomm_manager();

        // Simulate a client connect request.
        let random_id = PeerId(41);
        let (channel_request_fn, mut connect_request_fut) = make_channel_request();
        exec.run_until_stalled(&mut connect_request_fut).expect_pending("waiting for channel");

        // We expect the open channel request to fail.
        let server_channel = ServerChannel::try_from(8).unwrap();
        let mut outbound_fut =
            Box::pin(rfcomm.open_rfcomm_channel(random_id, server_channel, channel_request_fn));
        assert_matches!(exec.run_until_stalled(&mut outbound_fut), Poll::Ready(Err(_)));
        // Responder should be notified of failure.
        assert_matches!(exec.run_until_stalled(&mut connect_request_fut), Poll::Ready(Ok(Err(_))));
    }
    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn test_server_inspect_hierarchy(transport: Transport) {
        let mut exec = fasync::TestExecutor::new();
        let inspect = inspect::Inspector::default();
        let mut rfcomm = RfcommServer::new();
        rfcomm.attach_inspect(inspect.root(), "rfcomm_server");

        // Start up a session with remote peer.
        let id = PeerId(1);
        let (local, _remote) = create_test_channels(transport);
        let _session_fut = rfcomm
            .new_l2cap_connection(id, local, SecurityRequirements::default())
            .expect("new connection should succeed");

        assert_data_tree!(@executor exec, inspect, root: {
            rfcomm_server: {
                peers: {
                    "0000000000000001": contains {
                        connected: "Connected",
                    },
                },
                advertised_channels: contains {},
            }
        });
    }

    #[test_case(Transport::Socket ; "socket")]
    #[test_case(Transport::Fidl ; "fidl")]
    #[fuchsia::test]
    fn dropping_session_future_detaches_and_closes_session(transport: Transport) {
        let (mut exec, mut rfcomm) = setup_rfcomm_manager();

        let id = PeerId(1);
        let (local, remote) = create_test_channels(transport);
        let session_fut = rfcomm
            .new_l2cap_connection(id, local, SecurityRequirements::default())
            .expect("new connection should succeed");
        assert!(rfcomm.is_active_session(&id));

        let mut remote_closed = pin!(remote.closed());
        exec.run_until_stalled(&mut remote_closed).expect_pending("session active");

        // Dropping `SessionFuture` detaches the session from `RfcommServer` and closes L2CAP.
        drop(session_fut);
        assert!(!rfcomm.is_active_session(&id));
        let _ = exec.run_until_stalled(&mut remote_closed).expect("L2CAP channel closed on drop");

        // Peer can reconnect cleanly after the previous `SessionFuture` was dropped.
        let (local2, _remote2) = create_test_channels(transport);
        let _session_fut2 = rfcomm
            .new_l2cap_connection(id, local2, SecurityRequirements::default())
            .expect("reconnection should succeed");
        assert!(rfcomm.is_active_session(&id));
    }

    #[fuchsia::test]
    fn test_disconnect_session_no_active_session() {
        let (mut exec, rfcomm) = setup_rfcomm_manager();
        let mut disconnect_fut = pin!(rfcomm.disconnect_session(PeerId(1)));
        assert_matches!(
            exec.run_until_stalled(&mut disconnect_fut),
            Poll::Ready(Err(RfcommError::NoActiveSession))
        );
    }

    #[fuchsia::test]
    fn test_disconnect_session() {
        let (mut exec, mut rfcomm) = setup_rfcomm_manager();
        let id = PeerId(1);

        // Start a session and establish the session multiplexer.
        let (local, mut remote) = create_test_channels(Transport::Socket);
        let mut session_fut = rfcomm
            .new_l2cap_connection(id, local, SecurityRequirements::default())
            .expect("new connection should succeed");
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");

        let sabm = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, sabm);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");
        let ua = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(ua.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(ua.data, FrameData::UnnumberedAcknowledgement);

        // Requesting disconnect sends DISC(0) to the remote peer.
        let mut disconnect_fut = pin!(rfcomm.disconnect_session(id));
        assert_matches!(exec.run_until_stalled(&mut disconnect_fut), Poll::Ready(Ok(())));
        exec.run_until_stalled(&mut session_fut).expect_pending("session awaits DISC ack");

        let disc = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(disc.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(disc.data, FrameData::Disconnect);
    }

    #[fuchsia::test]
    fn test_send_remote_line_status_no_active_session() {
        let (mut exec, rfcomm) = setup_rfcomm_manager();
        let server_channel = ServerChannel::try_from(1).unwrap();
        let mut rls_fut = pin!(rfcomm.send_remote_line_status(
            PeerId(1),
            server_channel,
            Some(RlsError::Overrun)
        ));
        assert_matches!(
            exec.run_until_stalled(&mut rls_fut),
            Poll::Ready(Err(RfcommError::NoActiveSession))
        );
    }

    #[fuchsia::test]
    fn test_send_remote_line_status() {
        let (mut exec, mut rfcomm) = setup_rfcomm_manager();
        let id = PeerId(1);

        // Allocate a server channel for an inbound DLC.
        let (deliver_fn, mut delivered_channels) = inbound_channel_relay();
        let server_channel = {
            let mut fut =
                pin!(rfcomm.allocate_server_channel(deliver_fn, SecurityRequirements::default()));
            exec.run_until_stalled(&mut fut).expect("ready").expect("server channel")
        };

        // Start a session, establish the multiplexer, and open the DLC.
        let (local, mut remote) = create_test_channels(Transport::Socket);
        let mut session_fut = rfcomm
            .new_l2cap_connection(id, local, SecurityRequirements::default())
            .expect("new connection should succeed");
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");

        let mux_sabm = Frame::make_sabm_command(Role::Unassigned, DLCI::MUX_CONTROL_DLCI);
        send_peer_frame(&mut exec, &mut remote, mux_sabm);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");
        let mux_ua = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(mux_ua.data, FrameData::UnnumberedAcknowledgement);

        let user_dlci = server_channel.to_dlci(Role::Responder).unwrap();
        let user_sabm = Frame::make_sabm_command(Role::Initiator, user_dlci);
        send_peer_frame(&mut exec, &mut remote, user_sabm);
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");
        let user_ua = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(user_ua.dlci, user_dlci);
        assert_eq!(user_ua.data, FrameData::UnnumberedAcknowledgement);
        // Drain the ModemStatus command sent after establishing the DLC.
        let msc = expect_peer_frame(&mut exec, &mut remote);
        assert_matches!(
            msc.data,
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::ModemStatus(_),
                ..
            }))
        );
        let _delivered_channel = assert_matches!(
            exec.run_until_stalled(&mut delivered_channels.next()),
            Poll::Ready(Some((_, _, c))) => c
        );

        // Sending RLS on an active session sends an RLS mux command on DLCI(0).
        let mut rls_fut =
            pin!(rfcomm.send_remote_line_status(id, server_channel, Some(RlsError::Overrun)));
        assert_matches!(exec.run_until_stalled(&mut rls_fut), Poll::Ready(Ok(())));
        exec.run_until_stalled(&mut session_fut).expect_pending("session active");

        let rls_frame = expect_peer_frame(&mut exec, &mut remote);
        assert_eq!(rls_frame.dlci, DLCI::MUX_CONTROL_DLCI);
        assert_eq!(
            rls_frame.data,
            FrameData::UnnumberedInfoHeaderCheck(UIHData::Mux(MuxCommand {
                params: MuxCommandParams::RemoteLineStatus(RemoteLineStatusParams::new(
                    user_dlci,
                    Some(RlsError::Overrun),
                )),
                command_response: CommandResponse::Command,
            }))
        );
    }
}
