// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdf_component::{Driver, DriverContext, DriverError, Node, driver_register};
use fidl::endpoints::create_endpoints;
use fidl_fuchsia_hardware_vsock as vsock;
use fidl_fuchsia_hardware_vsockbridge as vsockbridge;
use fuchsia_async::scope::ScopeStream;
use fuchsia_async::{self as fasync, Scope, Socket};
use fuchsia_component::server::ServiceFs;
use futures::channel::{mpsc, oneshot};
use futures::future::{Either, select};
use futures::io::{ReadHalf, WriteHalf};
use futures::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Stream, StreamExt, TryStreamExt,
};
use log::{debug, error, info, warn};
use std::io::Error;
use std::pin::pin;
use std::sync::Arc;
use usb_vsock::{
    CID_HOST, Connection, ConnectionRequest, Header, Packet, PacketType, ProtocolVersion,
    SyncMagic, UsbPacketBuilder, VsockPacketIterator,
};
use zx::{SocketOpts, Status};

mod vsock_service;

use vsock_service::VsockService;

static MTU: usize = 1024;

struct UsbVsockServiceDriver {
    /// A scope for async tasks running under this driver
    _scope: Scope,
    /// The [`Node`] is our handle to the node we bound to. We need to keep this handle
    /// open to keep the node around.
    _node: Node,
}

driver_register!(UsbVsockServiceDriver);

/// Processes a connection to the underlying USB device through a datagram socket where each
/// packet received or sent corresponds to a USB bulk transfer buffer. It will call the callback
/// with a new link and close the old one whenever a magic reset packet is received from the host.
struct UsbConnection {
    vsock_service: Arc<VsockService<Vec<u8>>>,
    usb_socket_reader: ReadHalf<Socket>,
    usb_socket_writer: WriteHalf<Socket>,
    connection_tx: mpsc::Sender<ConnectionRequest>,
    send_initial_sync: bool,
}

impl UsbConnection {
    fn new(
        vsock_service: Arc<VsockService<Vec<u8>>>,
        usb_socket: zx::Socket,
        connection_tx: mpsc::Sender<ConnectionRequest>,
        send_initial_sync: bool,
    ) -> Self {
        assert!(
            usb_socket.info().unwrap().options.contains(SocketOpts::DATAGRAM),
            "USB socket must be a datagram socket"
        );
        let (usb_socket_reader, usb_socket_writer) = Socket::from_socket(usb_socket).split();
        Self {
            vsock_service,
            usb_socket_reader,
            usb_socket_writer,
            connection_tx,
            send_initial_sync,
        }
    }

    async fn send_reset_sync(&mut self) {
        let outgoing_magic = SyncMagic::latest_reset().magic();
        let mut header = Header::new(PacketType::Sync);
        header.payload_len = (outgoing_magic.len() as u32).into();
        header.device_cid.set(self.vsock_service.current_cid());
        header.host_cid.set(CID_HOST);
        let sync_pkt = Packet { header: &header, payload: &outgoing_magic };
        let mut sync_buf = [0u8; 64];
        sync_pkt.write_to_unchecked(&mut sync_buf);
        if let Err(err) = self.usb_socket_writer.write(&sync_buf[..sync_pkt.size()]).await {
            debug!("Failed to send reset sync packet on usb socket: {err:?}");
        }
    }

    /// Waits for an [`PacketType::Sync`] packet and sends the reply back, and then returns the
    /// negotiated device CID for the connection as well as the negotiated protocol version.
    async fn next_socket(
        &mut self,
        mut found_magic: Option<Vec<u8>>,
    ) -> Option<(ProtocolVersion, u32)> {
        let mut sent_reset_sync = false;
        if self.send_initial_sync && found_magic.is_none() {
            self.send_initial_sync = false;
            self.send_reset_sync().await;
            sent_reset_sync = true;
        }
        let mut data = [0; MTU];
        'outer: loop {
            while found_magic.is_none() {
                let mut packets =
                    match read_packet_stream(&mut self.usb_socket_reader, &mut data).await {
                        Ok(None) => {
                            debug!("Usb socket closed");
                            return None;
                        }
                        Err(err) => {
                            error!("Unexpected error on usb socket: {err}");
                            return None;
                        }
                        Ok(Some(packets)) => packets,
                    };

                while let Some(packet) = packets.next() {
                    // note: we will deliberately warn and ignore for any vsock packets in the same
                    // usb packet as a sync packet, regardless of whether they were before or after.
                    match packet {
                        Ok(Packet {
                            header: Header { packet_type: PacketType::Sync, .. },
                            payload,
                        }) => {
                            found_magic = Some(payload.to_owned());
                        }
                        Ok(packet) => {
                            if !sent_reset_sync {
                                debug!(
                                    "Got unexpected packet of type {:?} and length {} while waiting for sync packet; sending Sync to reset host link.",
                                    packet.header.packet_type, packet.header.payload_len
                                );
                                self.send_reset_sync().await;
                                sent_reset_sync = true;
                            } else {
                                debug!(
                                    "Ignoring unexpected packet of type {:?} and length {} while waiting for sync packet.",
                                    packet.header.packet_type, packet.header.payload_len
                                );
                            }
                        }
                        Err(err) => {
                            debug!(
                                "Got invalid vsock packet while waiting for sync packet: {err:?}"
                            );
                        }
                    }
                }
            }
            let magic = found_magic
                .take()
                .expect("read loop should not terminate until sync packet is read");

            let (outgoing_version, outgoing_magic) = if let Some(incoming_magic) =
                SyncMagic::from_magic(&magic)
            {
                if incoming_magic.is_reset() {
                    debug!("Received reset sync packet while waiting for sync; ignoring.");
                    continue 'outer;
                }
                let Some(negotiated) = incoming_magic.negotiate(ProtocolVersion::LATEST) else {
                    // Guard for future versions where negotiation may fail.
                    error!(
                        "Could not negotiate protocol version: driver has {}, host wants {incoming_magic}",
                        ProtocolVersion::LATEST
                    );
                    return None;
                };

                negotiated
            } else {
                warn!(
                    "Did not recognize protocol magic {magic:?}. Sending reset sync for version {}",
                    ProtocolVersion::LATEST
                );
                self.send_reset_sync().await;
                sent_reset_sync = true;
                continue 'outer;
            };

            let outgoing_magic = outgoing_magic.magic();

            debug!("Read sync packet, sending it back and setting up a new link");
            let mut header = Header::new(PacketType::Sync);
            header.payload_len = (outgoing_magic.len() as u32).into();
            header.device_cid.set(self.vsock_service.current_cid());
            header.host_cid.set(CID_HOST);
            let packet = Packet { header: &header, payload: &outgoing_magic };
            packet.write_to_unchecked(&mut data);
            if let Err(err) = self.usb_socket_writer.write(&data[..packet.size()]).await {
                error!("Error writing vsock bridge magic string to the usb socket: {err:?}");
                return None;
            }
            // Now wait for confirmation packet with cid in it
            loop {
                let mut packets =
                    match read_packet_stream(&mut self.usb_socket_reader, &mut data).await {
                        Ok(None) => {
                            debug!("Usb socket closed");
                            return None;
                        }
                        Err(err) => {
                            error!("Unexpected error on usb socket: {err}");
                            return None;
                        }
                        Ok(Some(packets)) => packets,
                    };

                while let Some(packet) = packets.next() {
                    // note: we will deliberately warn and ignore for any vsock packets in the same
                    // usb packet as a sync packet, regardless of whether they were before or after.
                    match packet {
                        Ok(Packet {
                            header: Header { packet_type: PacketType::Sync, device_cid, .. },
                            payload,
                        }) => {
                            if SyncMagic::from_magic(payload).is_some_and(|m| m.is_reset()) {
                                debug!(
                                    "Received reset sync packet while waiting for confirmation; restarting sync."
                                );
                                continue 'outer;
                            }
                            if payload != outgoing_magic {
                                debug!(
                                    "Received non-matching sync packet {payload:?} while waiting for confirmation; treating as new sync."
                                );
                                found_magic = Some(payload.to_owned());
                                continue 'outer;
                            }
                            return Some((outgoing_version, device_cid.get()));
                        }
                        Ok(packet) => {
                            debug!(
                                "Got unexpected packet of type {:?} and length {} while waiting for sync packet. Ignoring.",
                                packet.header.packet_type, packet.header.payload_len
                            );
                        }
                        Err(err) => {
                            debug!(
                                "Got invalid vsock packet while waiting for sync packet: {err:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    async fn run(mut self, mut synchronized: Option<oneshot::Sender<()>>) {
        let mut found_magic = None;
        loop {
            let Some((protocol_version, cid)) = self.next_socket(found_magic).await else {
                info!("USB socket closed or failed");
                return;
            };
            // reset whether we found the magic string last time around or not.
            found_magic = None;
            info!("Bridge established with CID {cid}");
            // we allow `_other_end` to drop because we don't expect any further data on the control
            // socket, as it's currently unused. In the future if we want to have side channel data flow
            // between the host and driver, this is the socket it would go in.
            let connection =
                Arc::new(Connection::new(protocol_version, None, self.connection_tx.clone()));
            self.vsock_service.set_connection(connection.clone(), cid).await;
            log::trace!("vsock connection set");
            if let Some(synchronized) = synchronized.take() {
                // we only use this for testing really so ignore the result.
                synchronized.send(()).ok();
            }
            {
                let usb_socket_writer =
                    usb_socket_writer::<MTU>(&connection, &mut self.usb_socket_writer);
                let usb_socket_reader = usb_socket_reader::<MTU>(
                    &mut found_magic,
                    &mut self.usb_socket_reader,
                    &connection,
                );
                let client_socket_copy = pin!(usb_socket_writer);
                let usb_socket_copy = pin!(usb_socket_reader);
                match select(client_socket_copy, usb_socket_copy).await {
                    Either::Left((Err(err), _)) => {
                        warn!("Error on client to usb socket transfer: {err:?}");
                    }
                    Either::Left((Ok(_), _)) => {
                        debug!("client to usb socket closed normally");
                    }
                    Either::Right((Err(err), _)) => {
                        warn!("Error on usb to client socket transfer: {err:?}");
                        self.send_initial_sync = true;
                    }
                    Either::Right((Ok(_), _)) => {
                        info!("usb to client socket closed normally");
                    }
                }
            }
            connection.shutdown();
            self.vsock_service.clear_connection();
        }
    }
}

async fn read_packet_stream<'a>(
    reader: &mut (impl AsyncRead + Unpin),
    mut buffer: &'a mut [u8],
) -> Result<Option<VsockPacketIterator<'a>>, std::io::Error> {
    let size = reader.read(&mut buffer).await?;
    if size == 0 {
        return Ok(None);
    }
    Ok(Some(VsockPacketIterator::new(&buffer[0..size])))
}

async fn usb_socket_writer<const MTU: usize>(
    connection: &Connection<Vec<u8>, Socket>,
    usb_writer: &mut (impl AsyncWrite + Unpin),
) -> Result<(), Error> {
    let mut builder = UsbPacketBuilder::new(vec![0; MTU]);
    while let Ok(got) = connection.fill_usb_packet(builder).await {
        builder = got;
        let buf = builder.take_usb_packet().unwrap();
        assert_eq!(
            buf.len(),
            usb_writer.write(buf).await?,
            "datagram socket sent incomplete packet"
        );
    }

    Ok(())
}

async fn usb_socket_reader<const MTU: usize>(
    found_magic: &mut Option<Vec<u8>>,
    usb_reader: &mut (impl AsyncRead + Unpin),
    connection: &Connection<Vec<u8>, Socket>,
) -> Result<(), Error> {
    let mut data = [0; MTU];
    loop {
        let Some(mut packets) = read_packet_stream(usb_reader, &mut data).await? else {
            break;
        };
        while let Some(packet) = packets.next() {
            match packet {
                Ok(Packet { header: Header { packet_type: PacketType::Sync, .. }, payload }) => {
                    debug!("Found sync packet, ending stream");
                    *found_magic = Some(payload.to_owned());
                    return Ok(());
                }
                Ok(packet) => connection.handle_vsock_packet(packet).await?,
                Err(err) => {
                    warn!(
                        "Failed to parse vsock packet, going back to waiting for sync packet: {err:?}"
                    );
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

/// Processes a stream of device connections from the parent driver, and for each one initiates a
/// [`UsbConnection`] process to handle individual connections to the host process.
struct UsbCallbackHandler {
    usb_callback_server: vsockbridge::CallbackRequestStream,
    connection_tx: mpsc::Sender<ConnectionRequest>,
    send_initial_sync: bool,
}

impl UsbCallbackHandler {
    async fn run(
        mut self,
        vsock_service: Arc<VsockService<Vec<u8>>>,
        mut synchronized: Option<oneshot::Sender<()>>,
    ) -> Result<(), fidl::Error> {
        use vsockbridge::CallbackRequest::*;
        while let Some(req) = self.usb_callback_server.try_next().await? {
            let NewLink { socket, responder } = req;
            responder.send()?;

            debug!("Received new socket from usb driver");
            let send_initial_sync = std::mem::replace(&mut self.send_initial_sync, false);
            UsbConnection::new(
                vsock_service.clone(),
                socket,
                self.connection_tx.clone(),
                send_initial_sync,
            )
            .run(synchronized.take())
            .await;
        }
        Ok(())
    }
}

impl Driver for UsbVsockServiceDriver {
    const NAME: &str = "usb-vsock-service";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let node = context.take_node()?;
        let scope = Scope::new_with_name(Self::NAME);
        let mut outgoing = ServiceFs::new();

        info!("Offering a vsock service in the outgoing directory");
        outgoing.dir("svc").add_fidl_service_instance("default", move |i| {
            let vsock::ServiceRequest::Device(request_stream) = i;
            request_stream
        });

        context.serve_outgoing(&mut outgoing)?;

        let incoming = Arc::new(context.incoming);
        scope.spawn(async move {
            serve_requests(outgoing, move || {
                let incoming = Arc::clone(&incoming);
                async move { get_usb_device(&incoming) }
            })
            .await;
        });

        Ok(Self { _scope: scope, _node: node })
    }

    async fn stop(self) {}
}

async fn run_connection(
    usb_callback_server: vsockbridge::CallbackRequestStream,
    mut request_stream: vsock::DeviceRequestStream,
    synchronized: Option<oneshot::Sender<()>>,
    send_initial_sync: bool,
) {
    debug!("Waiting for start message on vsock implementation service");
    let (connection_tx, incoming_connections) = mpsc::channel(1);
    let svc = match VsockService::wait_for_start(incoming_connections, &mut request_stream).await {
        Ok(svc) => svc,
        Err(err) => {
            error!("Error while waiting for start message from vsock client: {err:?}");
            return;
        }
    };
    debug!(
        "Received start message on vsock implementation service, waiting for usb socket handles"
    );

    let svc = Arc::new(svc);
    let (mut scopes_stream, scopes) = ScopeStream::new_with_name("usb-vsock-connection".to_owned());

    let usb_callback_handler = UsbCallbackHandler {
        usb_callback_server,
        connection_tx: connection_tx.clone(),
        send_initial_sync,
    };
    let usb_svc = svc.clone();
    scopes.push(async move {
        if let Err(err) = usb_callback_handler.run(usb_svc, synchronized).await {
            error!("Error while waiting for usb device callbacks: {err:?}");
        }
    });
    scopes.push(async move {
        if let Err(err) = svc.run(request_stream).await {
            error!("Error while servicing vsock client: {err:?}");
        }
    });
    // wait for either to finish and then wait for a new client instead.
    scopes_stream.next().await;
}

async fn serve_requests<F, Fut>(
    mut request_streams: impl Stream<Item = vsock::DeviceRequestStream> + Unpin,
    mut get_usb_device: F,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<vsockbridge::UsbProxy, Status>>,
{
    let mut cached_usb_device: Option<vsockbridge::UsbProxy> = None;
    let mut is_reconnect = false;
    while let Some(request_stream) = request_streams.next().await {
        let mut usb_callback_server_opt = None;

        while usb_callback_server_opt.is_none() {
            let usb_device = match cached_usb_device.as_ref() {
                Some(device) => device.clone(),
                None => match get_usb_device().await {
                    Ok(device) => {
                        cached_usb_device = Some(device.clone());
                        device
                    }
                    Err(err) => {
                        warn!("Usb device service unavailable ({err:?}), waiting to retry...");
                        fasync::Timer::new(zx::MonotonicInstant::after(zx::Duration::from_millis(
                            10,
                        )))
                        .await;
                        continue;
                    }
                },
            };

            let (usb_callback, usb_callback_server) = create_endpoints();
            match usb_device.set_callback(usb_callback).await {
                Ok(()) => {
                    usb_callback_server_opt = Some(usb_callback_server);
                }
                Err(err) => {
                    warn!("Failed to set usb callback ({err:?}), resetting usb device proxy");
                    cached_usb_device = None;
                    fasync::Timer::new(zx::MonotonicInstant::after(zx::Duration::from_millis(10)))
                        .await;
                }
            }
        }

        let usb_callback_server = usb_callback_server_opt.unwrap();
        run_connection(usb_callback_server.into_stream(), request_stream, None, is_reconnect).await;
        is_reconnect = true;
    }
}

fn get_usb_device(incoming: &fdf_component::Incoming) -> Result<vsockbridge::UsbProxy, Status> {
    let service_proxy = incoming.service_marker(vsockbridge::UsbServiceMarker).connect()?;

    service_proxy.connect_to_device().map_err(|err| {
        error!("Error connecting to usb device proxy: {err}");
        Status::INTERNAL
    })
}

#[cfg(test)]
mod tests {
    use fidl::endpoints::create_endpoints;
    use fidl_fuchsia_vsock as vsock_api;
    use futures::SinkExt;
    use futures::future::join;
    use log::trace;
    use usb_vsock::CID_ANY;

    use super::*;

    async fn end_to_end_test(
        device_side: impl AsyncFn(vsock_api::ConnectorProxy),
        host_side: impl AsyncFn(
            Arc<Connection<Vec<u8>, Socket>>,
            u32,
            mpsc::Receiver<ConnectionRequest>,
        ),
    ) {
        let magic = SyncMagic::v2(std::num::NonZeroU32::new(0x12345678).unwrap());
        end_to_end_test_with_version(
            None,
            magic,
            ProtocolVersion::V2,
            magic,
            device_side,
            host_side,
        )
        .await;
    }

    async fn end_to_end_test_with_version(
        initial_sync_exchange: Option<(&[u8], &[u8])>,
        incoming_magic: SyncMagic,
        expected_version: ProtocolVersion,
        expected_reply_magic: SyncMagic,
        device_side: impl AsyncFn(vsock_api::ConnectorProxy),
        host_side: impl AsyncFn(
            Arc<Connection<Vec<u8>, Socket>>,
            u32,
            mpsc::Receiver<ConnectionRequest>,
        ),
    ) {
        let scope = Scope::new();
        let (vsock_impl_client, vsock_impl_server) = create_endpoints::<vsock::DeviceMarker>();
        let (usb_callback_client, usb_callback_server) =
            create_endpoints::<vsockbridge::CallbackMarker>();
        let (started_tx, started_rx) = oneshot::channel();
        scope.spawn(run_connection(
            usb_callback_server.into_stream(),
            vsock_impl_server.into_stream(),
            Some(started_tx),
            false,
        ));
        let usb_callback_client = usb_callback_client.into_proxy();

        let (vsock_api_service, vsock_api_future) =
            vsock_service_lib::Vsock::new(Some(vsock_impl_client.into_proxy()), None)
                .await
                .unwrap();
        scope.spawn_local(async move {
            vsock_api_future.await.unwrap();
        });

        let (vsock_api_client, vsock_api_server) = create_endpoints::<vsock_api::ConnectorMarker>();
        scope.spawn_local(vsock_api_service.run_client_connection(vsock_api_server.into_stream()));
        let vsock_api_client = vsock_api_client.into_proxy();

        let (usb_packet_socket, usb_packet_server) = zx::Socket::create_datagram();
        let (mut usb_packet_reader, mut usb_packet_writer) =
            Socket::from_socket(usb_packet_socket).split();
        usb_callback_client.new_link(usb_packet_server).await.unwrap();

        let (incoming_tx, incoming_rx) = mpsc::channel(1);
        let host_connection = Arc::new(Connection::new(expected_version, None, incoming_tx));

        if let Some((first_payload, expected_first_reply)) = initial_sync_exchange {
            let header = &mut Header::new(PacketType::Sync);
            header.host_cid.set(CID_HOST);
            header.device_cid.set(CID_ANY);
            header.payload_len.set(first_payload.len() as u32);
            let sync_packet = Packet { header, payload: first_payload };
            let mut buf = [0; 1024];
            sync_packet.write_to_unchecked(&mut buf);
            assert_eq!(
                sync_packet.size(),
                usb_packet_writer.write(&buf[..sync_packet.size()]).await.unwrap()
            );

            let mut buf = vec![0; 4096];
            let packet = read_packet_stream(&mut usb_packet_reader, &mut buf)
                .await
                .unwrap()
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(packet.header.packet_type, PacketType::Sync);
            assert_eq!(packet.payload, expected_first_reply);
            assert_eq!(packet.header.device_cid.get(), 3);
            assert_eq!(packet.header.host_cid.get(), CID_HOST);
        }

        // send the initial sync packet with
        let header = &mut Header::new(PacketType::Sync);
        let payload = incoming_magic.magic();
        header.host_cid.set(CID_HOST);
        header.device_cid.set(CID_ANY);
        header.payload_len.set(payload.len() as u32);
        let sync_packet = Packet { header, payload: &payload };
        let mut buf = [0; 1024];
        sync_packet.write_to_unchecked(&mut buf);
        assert_eq!(
            sync_packet.size(),
            usb_packet_writer.write(&buf[..sync_packet.size()]).await.unwrap()
        );

        // receive sync reply directly (no echoes)
        let mut buf = vec![0; 4096];
        let packet = read_packet_stream(&mut usb_packet_reader, &mut buf)
            .await
            .unwrap()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        trace!("received packet {packet:?}");
        assert_eq!(packet.header.packet_type, PacketType::Sync);
        assert_eq!(packet.payload, expected_reply_magic.magic());
        assert_eq!(packet.header.device_cid.get(), 3);
        assert_eq!(packet.header.host_cid.get(), CID_HOST);

        // send back a different cid just to make sure that works
        let device_cid = 300;
        let header = &mut Header::new(PacketType::Sync);
        let payload = expected_reply_magic.magic();
        header.host_cid.set(CID_HOST);
        header.device_cid.set(device_cid);
        header.payload_len.set(payload.len() as u32);
        let sync_packet = Packet { header, payload: &payload };
        let mut buf = [0; 1024];
        sync_packet.write_to_unchecked(&mut buf);
        assert_eq!(
            sync_packet.size(),
            usb_packet_writer.write(&buf[..sync_packet.size()]).await.unwrap()
        );

        started_rx.await.unwrap();

        let writer_connection = host_connection.clone();
        scope.spawn(async move {
            let mut buf = UsbPacketBuilder::new(vec![0; 4096]);
            while let Ok(got) = writer_connection.fill_usb_packet(buf).await {
                buf = got;
                let buf = buf.take_usb_packet().unwrap();
                for packet in VsockPacketIterator::new(buf) {
                    let packet = packet.unwrap();
                    trace!("sending packet {packet:?}");
                }
                let _ = usb_packet_writer.write(buf).await.unwrap();
            }
        });

        let reader_connection = host_connection.clone();
        scope.spawn(async move {
            let mut buf = vec![0; 4096];
            while let Ok(bytes) = usb_packet_reader.read(&mut buf).await {
                for packet in VsockPacketIterator::new(&buf[..bytes]) {
                    let packet = packet.unwrap();
                    trace!("received packet {packet:?}");
                    reader_connection.handle_vsock_packet(packet).await.unwrap();
                }
            }
        });

        let device = device_side(vsock_api_client);
        let host = host_side(host_connection, device_cid, incoming_rx);
        join(device, host).await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_device_to_host_connection() {
        end_to_end_test(
            async move |vsock_api_client| {
                let (socket, data) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let (_con, con) = create_endpoints();
                vsock_api_client
                    .connect(CID_HOST, 200, vsock_api::ConnectionTransport { data, con })
                    .await
                    .unwrap()
                    .map_err(Status::err_from_raw)
                    .unwrap();
                let mut buf = [0; 4];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"boom");
                socket.write_all(b"zoom").await.unwrap();
                assert_eq!(0, socket.read(&mut buf).await.unwrap());
                trace!("vsock api fin");
            },
            async move |host_connection, _device_cid, mut incoming_rx| {
                let incoming = incoming_rx.next().await.unwrap();
                trace!("{incoming:?}");
                let (socket, other_end) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let _state =
                    host_connection.accept(incoming, Socket::from_socket(other_end)).await.unwrap();
                socket.write_all(b"boom").await.unwrap();
                let mut buf = [0; 4];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"zoom");
                trace!("host fin");
            },
        )
        .await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_host_to_device_connection() {
        end_to_end_test(
            async move |vsock_api_client| {
                let (other_end, acceptor) = create_endpoints::<vsock_api::AcceptorMarker>();
                let mut acceptor = acceptor.into_stream();
                vsock_api_client.listen(200, other_end).await.unwrap().unwrap();
                let vsock_api::AcceptorRequest::Accept { addr, responder } =
                    acceptor.next().await.unwrap().unwrap();
                assert_eq!(
                    addr,
                    vsock::Addr { local_port: 200, remote_cid: CID_HOST, remote_port: 9000 }
                );

                let (socket, data) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let (_con, con) = create_endpoints();
                responder.send(Some(vsock_api::ConnectionTransport { data, con })).unwrap();

                let mut buf = [0; 4];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"boom");
                socket.write_all(b"zoom").await.unwrap();
                assert_eq!(0, socket.read(&mut buf).await.unwrap());
                trace!("vsock api fin");
            },
            async move |host_connection, device_cid, _incoming_rx| {
                let (socket, other_end) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let _state = host_connection
                    .connect(
                        usb_vsock::Address {
                            host_cid: CID_HOST,
                            host_port: 9000,
                            device_cid,
                            device_port: 200,
                        },
                        Socket::from_socket(other_end),
                    )
                    .await
                    .unwrap();

                socket.write_all(b"boom").await.unwrap();
                let mut buf = [0; 4];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"zoom");
                trace!("host fin");
            },
        )
        .await;
    }

    async fn test_boom_zoom_with_version(
        initial_sync_exchange: Option<(&[u8], &[u8])>,
        incoming_magic: SyncMagic,
        expected_version: ProtocolVersion,
        expected_reply_magic: SyncMagic,
    ) {
        end_to_end_test_with_version(
            initial_sync_exchange,
            incoming_magic,
            expected_version,
            expected_reply_magic,
            async move |vsock_api_client| {
                let (socket, data) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let (_con, con) = create_endpoints();
                vsock_api_client
                    .connect(CID_HOST, 200, vsock_api::ConnectionTransport { data, con })
                    .await
                    .unwrap()
                    .map_err(Status::err_from_raw)
                    .unwrap();
                let mut buf = [0; 4];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"boom");
                socket.write_all(b"zoom").await.unwrap();
                assert_eq!(0, socket.read(&mut buf).await.unwrap());
            },
            async move |host_connection, _device_cid, mut incoming_rx| {
                let incoming = incoming_rx.next().await.unwrap();
                let (socket, other_end) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let _state =
                    host_connection.accept(incoming, Socket::from_socket(other_end)).await.unwrap();
                socket.write_all(b"boom").await.unwrap();
                let mut buf = [0; 4];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"zoom");
            },
        )
        .await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_downgrade_to_v1() {
        let v1_magic = SyncMagic::v1();
        test_boom_zoom_with_version(None, v1_magic, ProtocolVersion::V1, v1_magic).await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_downgrade_from_v9999() {
        let v2_magic = SyncMagic::v2(std::num::NonZeroU32::new(0xabcdef01).unwrap());
        let reset_magic = SyncMagic::latest_reset().magic();
        test_boom_zoom_with_version(
            Some((b"vsock:9999:12345678", &reset_magic)),
            v2_magic,
            ProtocolVersion::V2,
            v2_magic,
        )
        .await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_second_sync_during_confirmation() {
        let first_magic = SyncMagic::v2(std::num::NonZeroU32::new(0x11111111).unwrap()).magic();
        let second_magic = SyncMagic::v2(std::num::NonZeroU32::new(0x22222222).unwrap());
        test_boom_zoom_with_version(
            Some((&first_magic, &first_magic)),
            second_magic,
            ProtocolVersion::V2,
            second_magic,
        )
        .await;
    }

    #[fuchsia::test]
    async fn test_serve_requests_reconnects_after_usb_device_disconnect() {
        let (mut device_tx, device_rx) = mpsc::channel(2);

        let (usb_proxy1, mut usb_stream1) =
            fidl::endpoints::create_proxy_and_stream::<vsockbridge::UsbMarker>();
        let (usb_proxy2, mut usb_stream2) =
            fidl::endpoints::create_proxy_and_stream::<vsockbridge::UsbMarker>();

        let mut device_proxies = vec![usb_proxy2, usb_proxy1];
        let get_device = move || {
            let proxy = device_proxies.pop().ok_or(Status::NOT_CONNECTED);
            async move { proxy }
        };

        let serve_fut = fasync::Task::spawn(serve_requests(device_rx, get_device));

        // 1. Send first vsock connection request.
        let (vsock_client1, vsock_server1) =
            fidl::endpoints::create_endpoints::<vsock::DeviceMarker>();
        device_tx.send(vsock_server1.into_stream()).await.unwrap();

        let vsock_client1 = vsock_client1.into_proxy();
        let (cb_client1, _cb_server1) = fidl::endpoints::create_endpoints();
        let start_fut1 = vsock_client1.start(cb_client1);

        // usb_stream1 receives SetCallback.
        let callback1 = match usb_stream1.next().await.unwrap().unwrap() {
            vsockbridge::UsbRequest::SetCallback { callback, responder } => {
                responder.send().unwrap();
                callback.into_proxy()
            }
        };

        start_fut1.await.unwrap().unwrap();

        // Complete first vsock connection by dropping vsock_client1.
        drop(vsock_client1);

        // Simulate USB device unbind / role-switch to host mode by dropping usb_stream1 and callback1.
        drop(usb_stream1);
        drop(callback1);

        // 2. Send second vsock connection request while the previous USB device channel is closed.
        let (vsock_client2, vsock_server2) =
            fidl::endpoints::create_endpoints::<vsock::DeviceMarker>();
        device_tx.send(vsock_server2.into_stream()).await.unwrap();

        let vsock_client2 = vsock_client2.into_proxy();
        let (cb_client2, _cb_server2) = fidl::endpoints::create_endpoints();
        let start_fut2 = vsock_client2.start(cb_client2);

        // In the unpatched code, serve_requests uses the stale usb_proxy1 and panics with
        // .expect("usb device service went away"), so usb_stream2 never receives SetCallback.
        // In the patched code, it reconnects to usb_proxy2 and usb_stream2 receives SetCallback.
        let _callback2 = match usb_stream2.next().await.unwrap().unwrap() {
            vsockbridge::UsbRequest::SetCallback { callback, responder } => {
                responder.send().unwrap();
                callback.into_proxy()
            }
        };

        start_fut2.await.unwrap().unwrap();

        drop(vsock_client2);
        drop(device_tx);
        serve_fut.await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_malformed_packet_triggers_reset_sync_and_recovers() {
        let scope = Scope::new();
        let (vsock_impl_client, vsock_impl_server) = create_endpoints::<vsock::DeviceMarker>();
        let (usb_callback_client, usb_callback_server) =
            create_endpoints::<vsockbridge::CallbackMarker>();
        let (started_tx, started_rx) = oneshot::channel();
        scope.spawn(run_connection(
            usb_callback_server.into_stream(),
            vsock_impl_server.into_stream(),
            Some(started_tx),
            false,
        ));
        let usb_callback_client = usb_callback_client.into_proxy();

        let (vsock_api_service, vsock_api_future) =
            vsock_service_lib::Vsock::new(Some(vsock_impl_client.into_proxy()), None)
                .await
                .unwrap();
        scope.spawn_local(async move {
            vsock_api_future.await.unwrap();
        });

        let (vsock_api_client, vsock_api_server) = create_endpoints::<vsock_api::ConnectorMarker>();
        scope.spawn_local(vsock_api_service.run_client_connection(vsock_api_server.into_stream()));
        let vsock_api_client = vsock_api_client.into_proxy();

        let (usb_packet_socket, usb_packet_server) = zx::Socket::create_datagram();
        let (mut usb_packet_reader, mut usb_packet_writer) =
            Socket::from_socket(usb_packet_socket).split();
        usb_callback_client.new_link(usb_packet_server).await.unwrap();

        async fn send_sync(writer: &mut WriteHalf<Socket>, device_cid: u32, magic: &[u8]) {
            let header = &mut Header::new(PacketType::Sync);
            header.host_cid.set(CID_HOST);
            header.device_cid.set(device_cid);
            header.payload_len.set(magic.len() as u32);
            let sync_packet = Packet { header, payload: magic };
            let mut buf = [0u8; 1024];
            sync_packet.write_to_unchecked(&mut buf);
            assert_eq!(sync_packet.size(), writer.write(&buf[..sync_packet.size()]).await.unwrap());
        }

        async fn read_next_packet<'a>(
            reader: &mut ReadHalf<Socket>,
            buf: &'a mut [u8],
        ) -> Packet<'a> {
            read_packet_stream(reader, buf).await.unwrap().unwrap().next().unwrap().unwrap()
        }

        // 1. Establish initial V2 link with CID 300.
        let magic1 = SyncMagic::v2(std::num::NonZeroU32::new(0x12345678).unwrap()).magic();
        send_sync(&mut usb_packet_writer, CID_ANY, &magic1).await;

        let mut buf = vec![0u8; 4096];
        let packet = read_next_packet(&mut usb_packet_reader, &mut buf).await;
        assert_eq!(packet.header.packet_type, PacketType::Sync);
        assert_eq!(packet.payload, magic1);

        send_sync(&mut usb_packet_writer, 300, &magic1).await;
        started_rx.await.unwrap();

        // 2. Open an active device-to-host vsock connection so we can verify it is torn down.
        let (connected_tx, connected_rx) = oneshot::channel();
        let (closed_tx, closed_rx) = oneshot::channel();
        let device_client = vsock_api_client.clone();
        scope.spawn(async move {
            let (socket, data) = zx::Socket::create_stream();
            let mut socket = Socket::from_socket(socket);
            let (_con, con) = create_endpoints();
            device_client
                .connect(CID_HOST, 200, vsock_api::ConnectionTransport { data, con })
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            let _ = connected_tx.send(());
            let mut read_buf = [0u8; 16];
            let n = socket.read(&mut read_buf).await.unwrap();
            let _ = closed_tx.send(n);
        });

        let connect_pkt = read_next_packet(&mut usb_packet_reader, &mut buf).await;
        assert_eq!(connect_pkt.header.packet_type, PacketType::Connect);
        let mut accept_header = Header::new(PacketType::Accept);
        accept_header.host_cid = connect_pkt.header.host_cid;
        accept_header.host_port = connect_pkt.header.host_port;
        accept_header.device_cid = connect_pkt.header.device_cid;
        accept_header.device_port = connect_pkt.header.device_port;
        let accept_pkt = Packet { header: &accept_header, payload: &[] };
        let mut accept_buf = [0u8; 64];
        accept_pkt.write_to_unchecked(&mut accept_buf);
        assert_eq!(
            accept_pkt.size(),
            usb_packet_writer.write(&accept_buf[..accept_pkt.size()]).await.unwrap()
        );
        connected_rx.await.unwrap();

        // 3. Inject a malformed (truncated) USB datagram whose header claims payload_len = 1000.
        let mut bad_header = Header::new(PacketType::Data);
        bad_header.host_cid = connect_pkt.header.host_cid;
        bad_header.host_port = connect_pkt.header.host_port;
        bad_header.device_cid = connect_pkt.header.device_cid;
        bad_header.device_port = connect_pkt.header.device_port;
        bad_header.payload_len.set(1000);
        let bad_payload = vec![0xabu8; 1000];
        let bad_pkt = Packet { header: &bad_header, payload: &bad_payload };
        let mut bad_buf = vec![0u8; 2048];
        bad_pkt.write_to_unchecked(&mut bad_buf);
        assert_eq!(64, usb_packet_writer.write(&bad_buf[..64]).await.unwrap());

        // 4. Device must abort the broken session, send a reset Sync, and reset active streams.
        let reset_pkt = read_next_packet(&mut usb_packet_reader, &mut buf).await;
        assert_eq!(reset_pkt.header.packet_type, PacketType::Sync);
        assert_eq!(reset_pkt.payload, SyncMagic::latest_reset().magic());
        assert_eq!(reset_pkt.header.device_cid.get(), 300);
        assert_eq!(reset_pkt.header.host_cid.get(), CID_HOST);

        assert_eq!(closed_rx.await.unwrap(), 0);

        // 5. Re-sync with a new V2 nonce and verify a fresh vsock connection succeeds.
        let magic2 = SyncMagic::v2(std::num::NonZeroU32::new(0x87654321).unwrap()).magic();
        send_sync(&mut usb_packet_writer, CID_ANY, &magic2).await;

        let reply_pkt = read_next_packet(&mut usb_packet_reader, &mut buf).await;
        assert_eq!(reply_pkt.header.packet_type, PacketType::Sync);
        assert_eq!(reply_pkt.payload, magic2);
        assert_eq!(reply_pkt.header.device_cid.get(), 300);

        let new_device_cid = 301;
        send_sync(&mut usb_packet_writer, new_device_cid, &magic2).await;
        let _ = fasync::TestExecutor::poll_until_stalled(futures::future::pending::<()>()).await;

        let (incoming_tx, mut incoming_rx) = mpsc::channel(1);
        let host_connection = Arc::new(Connection::new(ProtocolVersion::V2, None, incoming_tx));

        let writer_connection = host_connection.clone();
        scope.spawn(async move {
            let mut pkt_buf = UsbPacketBuilder::new(vec![0; 4096]);
            while let Ok(got) = writer_connection.fill_usb_packet(pkt_buf).await {
                pkt_buf = got;
                let pkt = pkt_buf.take_usb_packet().unwrap();
                let _ = usb_packet_writer.write(pkt).await.unwrap();
            }
        });

        let reader_connection = host_connection.clone();
        scope.spawn(async move {
            let mut pkt_buf = vec![0; 4096];
            while let Ok(bytes) = usb_packet_reader.read(&mut pkt_buf).await {
                if bytes == 0 {
                    break;
                }
                for packet in VsockPacketIterator::new(&pkt_buf[..bytes]) {
                    reader_connection.handle_vsock_packet(packet.unwrap()).await.unwrap();
                }
            }
        });

        let device = async move {
            let (socket, data) = zx::Socket::create_stream();
            let mut socket = Socket::from_socket(socket);
            let (_con, con) = create_endpoints();
            vsock_api_client
                .connect(CID_HOST, 201, vsock_api::ConnectionTransport { data, con })
                .await
                .unwrap()
                .map_err(Status::err_from_raw)
                .unwrap();
            let mut data_buf = [0; 4];
            socket.read_exact(&mut data_buf).await.unwrap();
            assert_eq!(&data_buf, b"boom");
            socket.write_all(b"zoom").await.unwrap();
            assert_eq!(0, socket.read(&mut data_buf).await.unwrap());
        };
        let host = async move {
            let incoming = incoming_rx.next().await.unwrap();
            let (socket, other_end) = zx::Socket::create_stream();
            let mut socket = Socket::from_socket(socket);
            let _state =
                host_connection.accept(incoming, Socket::from_socket(other_end)).await.unwrap();
            socket.write_all(b"boom").await.unwrap();
            let mut data_buf = [0; 4];
            socket.read_exact(&mut data_buf).await.unwrap();
            assert_eq!(&data_buf, b"zoom");
        };
        join(device, host).await;
    }
}
