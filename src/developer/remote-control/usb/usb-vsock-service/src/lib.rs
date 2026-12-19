// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdf_component::{Driver, DriverContext, DriverError, Node, driver_register};
use fidl::endpoints::create_endpoints;
use fidl_fuchsia_hardware_vsock as vsock;
use fidl_fuchsia_hardware_vsockbridge as vsockbridge;
use fuchsia_async::scope::ScopeStream;
use fuchsia_async::{
    self as fasync, RWHandle, RWHandleSpec, ReadableHandle, Scope, Socket, WritableHandle,
};
use fuchsia_component::server::ServiceFs;
use futures::channel::{mpsc, oneshot};
use futures::future::{Either, select};
use futures::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Stream, StreamExt, TryStreamExt,
};
use log::{debug, error, info, warn};
use std::io::Error;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use usb_vsock::{
    CID_HOST, Connection, ConnectionRequest, DEFAULT_MTU, Header, MAX_MTU, Packet, PacketType,
    ProtocolVersion, SyncMagic, UsbPacketBuilder, VsockPacketIterator,
};
use zx::{SocketOpts, Status, StatusExt};

mod vsock_service;

use vsock_service::VsockService;

struct UsbVsockServiceDriver {
    /// A scope for async tasks running under this driver
    _scope: Scope,
    /// The [`Node`] is our handle to the node we bound to. We need to keep this handle
    /// open to keep the node around.
    _node: Node,
}

driver_register!(UsbVsockServiceDriver);

struct DatagramSocketSpec;

impl RWHandleSpec for DatagramSocketSpec {
    const READABLE_SIGNALS: zx::Signals =
        zx::Signals::SOCKET_READABLE.union(zx::Signals::SOCKET_PEER_WRITE_DISABLED);
    const WRITABLE_SIGNALS: zx::Signals =
        zx::Signals::SOCKET_WRITE_THRESHOLD.union(zx::Signals::SOCKET_WRITE_DISABLED);
}

/// Async wrapper for a Zircon datagram socket that waits on `ZX_SOCKET_WRITE_THRESHOLD` rather
/// than `ZX_SOCKET_WRITABLE`. Zircon keeps `ZX_SOCKET_WRITABLE` asserted whenever any bytes remain
/// free in the socket buffer, even if the next atomic datagram write is larger than the remaining
/// space and returns `ZX_ERR_SHOULD_WAIT`.
struct DatagramSocket(RWHandle<zx::Socket, DatagramSocketSpec>);

impl DatagramSocket {
    fn from_socket(socket: zx::Socket, tx_threshold: usize) -> Self {
        let info = socket.info().expect("failed to query USB socket info");
        assert!(
            info.options.contains(SocketOpts::DATAGRAM),
            "USB socket must be a datagram socket"
        );
        let wrapper = Self(RWHandle::new_with_spec(socket));
        wrapper.set_tx_threshold(tx_threshold);
        wrapper
    }

    fn set_tx_threshold(&self, tx_threshold: usize) {
        let socket = self.0.get_ref();
        let Ok(info) = socket.info() else {
            return;
        };
        if info.tx_buf_max == 0 {
            return;
        }
        let threshold = tx_threshold.min(info.tx_buf_max as usize);
        if let Err(err) = socket.set_tx_threshold(&threshold)
            && err != Status::PEER_CLOSED
        {
            warn!("Failed to set USB socket TX threshold to {threshold}: {err}");
        }
    }

    fn poll_read_ref(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        ready!(self.0.poll_readable(cx)).map_err(StatusExt::into_io_error)?;
        loop {
            match self.0.get_ref().read(buf) {
                Err(Status::SHOULD_WAIT) => {
                    ready!(self.0.need_readable(cx)).map_err(StatusExt::into_io_error)?
                }
                Err(Status::BAD_STATE) | Err(Status::PEER_CLOSED) => return Poll::Ready(Ok(0)),
                res => return Poll::Ready(res.map_err(StatusExt::into_io_error)),
            }
        }
    }

    fn poll_write_ref(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        ready!(self.0.poll_writable(cx)).map_err(StatusExt::into_io_error)?;
        loop {
            match self.0.get_ref().write(buf) {
                Err(Status::SHOULD_WAIT) => {
                    ready!(self.0.need_writable(cx)).map_err(StatusExt::into_io_error)?
                }
                res => return Poll::Ready(res.map_err(StatusExt::into_io_error)),
            }
        }
    }
}

impl AsyncRead for &DatagramSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        self.poll_read_ref(cx, buf)
    }
}

impl AsyncWrite for &DatagramSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.poll_write_ref(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Processes a connection to the underlying USB device through a datagram socket where each
/// packet received or sent corresponds to a USB bulk transfer buffer. It will call the callback
/// with a new link and close the old one whenever a magic reset packet is received from the host.
struct UsbConnection {
    vsock_service: Arc<VsockService<Vec<u8>>>,
    usb_device: vsockbridge::UsbProxy,
    usb_socket: DatagramSocket,
    connection_tx: mpsc::Sender<ConnectionRequest>,
    send_initial_sync: bool,
    device_mtu: usize,
    driver_mtu: usize,
    link_id: u64,
}

impl UsbConnection {
    fn new(
        vsock_service: Arc<VsockService<Vec<u8>>>,
        usb_device: vsockbridge::UsbProxy,
        usb_socket: zx::Socket,
        connection_tx: mpsc::Sender<ConnectionRequest>,
        send_initial_sync: bool,
        device_mtu: usize,
        link_id: u64,
    ) -> Self {
        assert!(
            device_mtu >= DEFAULT_MTU,
            "USB device MTU ({device_mtu}) must be at least DEFAULT_MTU ({DEFAULT_MTU})"
        );
        let device_mtu = device_mtu.min(MAX_MTU);
        let usb_socket = DatagramSocket::from_socket(usb_socket, DEFAULT_MTU);
        Self {
            vsock_service,
            usb_device,
            usb_socket,
            connection_tx,
            send_initial_sync,
            device_mtu,
            driver_mtu: DEFAULT_MTU,
            link_id,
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
        if let Err(err) = (&self.usb_socket).write(&sync_buf[..sync_pkt.size()]).await {
            debug!("Failed to send reset sync packet on usb socket: {err:?}");
        }
    }

    /// Waits for an [`PacketType::Sync`] packet and sends the reply back, and then returns the
    /// negotiated protocol version, device CID, and USB transfer MTU for the connection.
    async fn next_socket(
        &mut self,
        mut found_magic: Option<Vec<u8>>,
    ) -> Option<(ProtocolVersion, u32, usize)> {
        self.usb_socket.set_tx_threshold(DEFAULT_MTU);
        let mut sent_reset_sync = false;
        if self.send_initial_sync && found_magic.is_none() {
            self.send_initial_sync = false;
            self.send_reset_sync().await;
            sent_reset_sync = true;
        }
        let mut data = vec![0u8; self.device_mtu];
        'outer: loop {
            while found_magic.is_none() {
                let mut packets = match read_packet_stream(&mut &self.usb_socket, &mut data).await {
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
                let Some(negotiated) =
                    incoming_magic.negotiate(ProtocolVersion::LATEST, self.device_mtu)
                else {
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

            let negotiated_mtu = outgoing_magic.mtu();
            let outgoing_magic = outgoing_magic.magic();

            if negotiated_mtu != self.driver_mtu {
                match self.usb_device.set_transfer_mtu(self.link_id, negotiated_mtu as u32).await {
                    Ok(Ok(())) => {
                        self.driver_mtu = negotiated_mtu;
                    }
                    Ok(Err(err)) => {
                        warn!(
                            "Failed to set USB transfer MTU to {negotiated_mtu} for link {}: {}",
                            self.link_id,
                            Status::err_from_raw(err)
                        );
                        return None;
                    }
                    Err(err) => {
                        warn!(
                            "FIDL error setting USB transfer MTU to {negotiated_mtu} for link {}: {err:?}",
                            self.link_id
                        );
                        return None;
                    }
                }
            }

            debug!("Read sync packet, sending it back and setting up a new link");
            let mut header = Header::new(PacketType::Sync);
            header.payload_len = (outgoing_magic.len() as u32).into();
            header.device_cid.set(self.vsock_service.current_cid());
            header.host_cid.set(CID_HOST);
            let packet = Packet { header: &header, payload: &outgoing_magic };
            packet.write_to_unchecked(&mut data);
            if let Err(err) = (&self.usb_socket).write(&data[..packet.size()]).await {
                error!("Error writing vsock bridge magic string to the usb socket: {err:?}");
                return None;
            }
            // Now wait for confirmation packet with cid in it
            loop {
                let mut packets = match read_packet_stream(&mut &self.usb_socket, &mut data).await {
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
                            return Some((outgoing_version, device_cid.get(), negotiated_mtu));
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
            let Some((protocol_version, cid, negotiated_mtu)) = self.next_socket(found_magic).await
            else {
                info!("USB socket closed or failed");
                return;
            };
            // reset whether we found the magic string last time around or not.
            found_magic = None;
            info!(
                "Bridge established with CID {cid} (protocol v{protocol_version}, mtu={negotiated_mtu})"
            );
            // we allow `_other_end` to drop because we don't expect any further data on the control
            // socket, as it's currently unused. In the future if we want to have side channel data flow
            // between the host and driver, this is the socket it would go in.
            let connection = Arc::new(Connection::new_with_mtu(
                protocol_version,
                negotiated_mtu,
                None,
                self.connection_tx.clone(),
            ));
            self.vsock_service.set_connection(connection.clone(), cid).await;
            log::trace!("vsock connection set");
            if let Some(synchronized) = synchronized.take() {
                // we only use this for testing really so ignore the result.
                synchronized.send(()).ok();
            }
            {
                self.usb_socket.set_tx_threshold(negotiated_mtu);
                let mut writer = &self.usb_socket;
                let mut reader = &self.usb_socket;
                let usb_socket_writer = usb_socket_writer(negotiated_mtu, &connection, &mut writer);
                let usb_socket_reader = usb_socket_reader(
                    self.device_mtu.max(negotiated_mtu),
                    &mut found_magic,
                    &mut reader,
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

async fn usb_socket_writer(
    mtu: usize,
    connection: &Connection<Vec<u8>, Socket>,
    usb_writer: &mut (impl AsyncWrite + Unpin),
) -> Result<(), Error> {
    let mut builder = UsbPacketBuilder::new(vec![0; mtu]);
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

async fn usb_socket_reader(
    read_buf_size: usize,
    found_magic: &mut Option<Vec<u8>>,
    usb_reader: &mut (impl AsyncRead + Unpin),
    connection: &Connection<Vec<u8>, Socket>,
) -> Result<(), Error> {
    let mut data = vec![0; read_buf_size];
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
    usb_device: vsockbridge::UsbProxy,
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
            let NewLink { socket, mtu, link_id, responder } = req;
            responder.send()?;

            debug!("Received new socket from usb driver (link_id={link_id}, mtu={mtu})");
            if (mtu as usize) < DEFAULT_MTU {
                warn!("Ignoring USB link with invalid MTU {mtu} (must be at least {DEFAULT_MTU})");
                continue;
            }
            let send_initial_sync = std::mem::replace(&mut self.send_initial_sync, false);
            UsbConnection::new(
                vsock_service.clone(),
                self.usb_device.clone(),
                socket,
                self.connection_tx.clone(),
                send_initial_sync,
                mtu as usize,
                link_id,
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
    usb_device: vsockbridge::UsbProxy,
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
        usb_device,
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
                    usb_callback_server_opt = Some((usb_device, usb_callback_server));
                }
                Err(err) => {
                    warn!("Failed to set usb callback ({err:?}), resetting usb device proxy");
                    cached_usb_device = None;
                    fasync::Timer::new(zx::MonotonicInstant::after(zx::Duration::from_millis(10)))
                        .await;
                }
            }
        }

        let (usb_device, usb_callback_server) = usb_callback_server_opt.unwrap();
        run_connection(
            usb_device,
            usb_callback_server.into_stream(),
            request_stream,
            None,
            is_reconnect,
        )
        .await;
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
    use futures::io::{ReadHalf, WriteHalf};
    use log::trace;
    use usb_vsock::CID_ANY;

    use super::*;

    struct EndToEndStats {
        max_h2d: usize,
        max_d2h: usize,
        transfer_mtus: Vec<(u64, u32)>,
    }

    fn spawn_fake_usb_device(
        scope: &Scope,
    ) -> (vsockbridge::UsbProxy, Arc<std::sync::Mutex<Vec<(u64, u32)>>>) {
        let (usb_proxy, mut usb_stream) =
            fidl::endpoints::create_proxy_and_stream::<vsockbridge::UsbMarker>();
        let transfer_mtus = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&transfer_mtus);
        scope.spawn(async move {
            while let Some(Ok(req)) = usb_stream.next().await {
                match req {
                    vsockbridge::UsbRequest::SetTransferMtu { link_id, mtu, responder } => {
                        recorded.lock().unwrap().push((link_id, mtu));
                        let _ = responder.send(Ok(()));
                    }
                    other => panic!("unexpected UsbRequest in test: {other:?}"),
                }
            }
        });
        (usb_proxy, transfer_mtus)
    }

    async fn end_to_end_test(
        device_side: impl AsyncFn(vsock_api::ConnectorProxy),
        host_side: impl AsyncFn(
            Arc<Connection<Vec<u8>, Socket>>,
            u32,
            mpsc::Receiver<ConnectionRequest>,
        ),
    ) {
        let magic = SyncMagic::v3(std::num::NonZeroU32::new(0x12345678).unwrap(), 16384);
        let stats = end_to_end_test_with_version(
            16384,
            None,
            magic,
            ProtocolVersion::V3,
            magic,
            device_side,
            host_side,
        )
        .await;
        assert_eq!(stats.transfer_mtus, vec![(1, 16384)]);
    }

    async fn end_to_end_test_with_version(
        device_mtu: u32,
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
    ) -> EndToEndStats {
        let scope = Scope::new();
        let (usb_proxy, transfer_mtus) = spawn_fake_usb_device(&scope);
        let (vsock_impl_client, vsock_impl_server) = create_endpoints::<vsock::DeviceMarker>();
        let (usb_callback_client, usb_callback_server) =
            create_endpoints::<vsockbridge::CallbackMarker>();
        let (started_tx, started_rx) = oneshot::channel();
        scope.spawn(run_connection(
            usb_proxy,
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
        usb_callback_client.new_link(usb_packet_server, device_mtu, 1).await.unwrap();

        let negotiated_mtu = expected_reply_magic.mtu();
        let (incoming_tx, incoming_rx) = mpsc::channel(1);
        let host_connection =
            Arc::new(Connection::new_with_mtu(expected_version, negotiated_mtu, None, incoming_tx));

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

        let max_host_to_device_datagram = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_h2d = Arc::clone(&max_host_to_device_datagram);
        let writer_connection = host_connection.clone();
        scope.spawn(async move {
            let mut buf = UsbPacketBuilder::new(vec![0; negotiated_mtu]);
            while let Ok(got) = writer_connection.fill_usb_packet(buf).await {
                buf = got;
                let buf = buf.take_usb_packet().unwrap();
                max_h2d.fetch_max(buf.len(), std::sync::atomic::Ordering::Relaxed);
                for packet in VsockPacketIterator::new(buf) {
                    let packet = packet.unwrap();
                    trace!("sending packet {packet:?}");
                }
                let _ = usb_packet_writer.write(buf).await.unwrap();
            }
        });

        let max_device_to_host_datagram = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_d2h = Arc::clone(&max_device_to_host_datagram);
        let reader_connection = host_connection.clone();
        let reader_buf_size = (device_mtu as usize).max(negotiated_mtu);
        scope.spawn(async move {
            let mut buf = vec![0; reader_buf_size];
            while let Ok(bytes) = usb_packet_reader.read(&mut buf).await {
                max_d2h.fetch_max(bytes, std::sync::atomic::Ordering::Relaxed);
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
        EndToEndStats {
            max_h2d: max_host_to_device_datagram.load(std::sync::atomic::Ordering::Relaxed),
            max_d2h: max_device_to_host_datagram.load(std::sync::atomic::Ordering::Relaxed),
            transfer_mtus: transfer_mtus.lock().unwrap().clone(),
        }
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
        device_mtu: u32,
        initial_sync_exchange: Option<(&[u8], &[u8])>,
        incoming_magic: SyncMagic,
        expected_version: ProtocolVersion,
        expected_reply_magic: SyncMagic,
    ) -> EndToEndStats {
        end_to_end_test_with_version(
            device_mtu,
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
        .await
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_downgrade_to_v1() {
        let v1_magic = SyncMagic::v1();
        let stats =
            test_boom_zoom_with_version(32768, None, v1_magic, ProtocolVersion::V1, v1_magic).await;
        assert!(stats.transfer_mtus.is_empty());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_downgrade_to_v2() {
        let v2_magic = SyncMagic::v2(std::num::NonZeroU32::new(0xabcdef01).unwrap());
        let stats =
            test_boom_zoom_with_version(32768, None, v2_magic, ProtocolVersion::V2, v2_magic).await;
        assert!(stats.transfer_mtus.is_empty());
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_downgrade_from_v9999() {
        let v3_magic = SyncMagic::v3(std::num::NonZeroU32::new(0xabcdef01).unwrap(), 65536);
        let expected_reply = SyncMagic::v3(std::num::NonZeroU32::new(0xabcdef01).unwrap(), 16384);
        let reset_magic = SyncMagic::latest_reset().magic();
        let stats = test_boom_zoom_with_version(
            16384,
            Some((b"vsock:9999:12345678", &reset_magic)),
            v3_magic,
            ProtocolVersion::V3,
            expected_reply,
        )
        .await;
        assert_eq!(stats.transfer_mtus, vec![(1, 16384)]);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_v3_caps_mtu_to_device_mtu_and_transfers_multi_page_payload() {
        let host_magic = SyncMagic::v3(std::num::NonZeroU32::new(0x42424242).unwrap(), 65536);
        let expected_reply = SyncMagic::v3(std::num::NonZeroU32::new(0x42424242).unwrap(), 16384);
        let payload: Vec<u8> = (0..(48 * 1024)).map(|i| (i % 251) as u8).collect();
        let device_payload = payload.clone();
        let host_payload = payload.clone();

        let stats = end_to_end_test_with_version(
            16384,
            None,
            host_magic,
            ProtocolVersion::V3,
            expected_reply,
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
                let mut buf = vec![0; device_payload.len()];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(buf, device_payload);
                socket.write_all(&device_payload).await.unwrap();
                assert_eq!(0, socket.read(&mut [0; 4]).await.unwrap());
            },
            async move |host_connection, _device_cid, mut incoming_rx| {
                let incoming = incoming_rx.next().await.unwrap();
                let (socket, other_end) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let _state =
                    host_connection.accept(incoming, Socket::from_socket(other_end)).await.unwrap();
                socket.write_all(&host_payload).await.unwrap();
                let mut buf = vec![0; host_payload.len()];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(buf, host_payload);
            },
        )
        .await;
        assert_eq!(stats.max_h2d, 16384);
        assert_eq!(stats.max_d2h, 16384);
        assert_eq!(stats.transfer_mtus, vec![(1, 16384)]);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_v3_caps_mtu_to_host_mtu_and_transfers_multi_page_payload() {
        let host_magic = SyncMagic::v3(std::num::NonZeroU32::new(0x53535353).unwrap(), 8192);
        let expected_reply = SyncMagic::v3(std::num::NonZeroU32::new(0x53535353).unwrap(), 8192);
        let payload: Vec<u8> = (0..(32 * 1024)).map(|i| ((i * 3) % 251) as u8).collect();
        let device_payload = payload.clone();
        let host_payload = payload.clone();

        let stats = end_to_end_test_with_version(
            32768,
            None,
            host_magic,
            ProtocolVersion::V3,
            expected_reply,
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
                let mut buf = vec![0; device_payload.len()];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(buf, device_payload);
                socket.write_all(&device_payload).await.unwrap();
                assert_eq!(0, socket.read(&mut [0; 4]).await.unwrap());
            },
            async move |host_connection, _device_cid, mut incoming_rx| {
                let incoming = incoming_rx.next().await.unwrap();
                let (socket, other_end) = zx::Socket::create_stream();
                let mut socket = Socket::from_socket(socket);
                let _state =
                    host_connection.accept(incoming, Socket::from_socket(other_end)).await.unwrap();
                socket.write_all(&host_payload).await.unwrap();
                let mut buf = vec![0; host_payload.len()];
                socket.read_exact(&mut buf).await.unwrap();
                assert_eq!(buf, host_payload);
            },
        )
        .await;
        assert_eq!(stats.max_h2d, 8192);
        assert_eq!(stats.max_d2h, 8192);
        assert_eq!(stats.transfer_mtus, vec![(1, 8192)]);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_datagram_socket_waits_on_tx_threshold_without_spinning() {
        const MTU: usize = 32 * 1024;
        let (tx, rx) = zx::Socket::create_datagram();
        let writer = DatagramSocket::from_socket(tx, MTU);
        let payload = vec![0x5Au8; MTU];

        // Fill the socket until free space drops below one full 32 KiB datagram (e.g. 2,016 bytes
        // free after eight 32 KiB writes on a 264,160-byte Zircon datagram socket).
        let mut written_count = 0usize;
        loop {
            let info = writer.0.get_ref().info().unwrap();
            let free = (info.tx_buf_max - info.tx_buf_size) as usize;
            if free < MTU {
                break;
            }
            assert_eq!((&writer).write(&payload).await.unwrap(), MTU);
            written_count += 1;
        }
        assert!(written_count >= 8);

        // Confirm the kernel still has ZX_SOCKET_WRITABLE asserted (non-zero free bytes) while
        // ZX_SOCKET_WRITE_THRESHOLD is deasserted.
        let signals = writer
            .0
            .get_ref()
            .wait_one(
                zx::Signals::SOCKET_WRITABLE | zx::Signals::SOCKET_WRITE_THRESHOLD,
                zx::MonotonicInstant::INFINITE_PAST,
            )
            .unwrap();
        assert!(signals.contains(zx::Signals::SOCKET_WRITABLE));
        assert!(!signals.contains(zx::Signals::SOCKET_WRITE_THRESHOLD));

        // Polling the next 32 KiB write must stall cleanly instead of busy-spinning.
        let mut writer_ref = &writer;
        let mut next_write = pin!(writer_ref.write(&payload));
        assert!(
            fasync::TestExecutor::poll_until_stalled(&mut next_write).await.is_pending(),
            "32 KiB write should stay pending while free space < MTU"
        );

        // Reading one 32 KiB datagram frees enough room to assert SOCKET_WRITE_THRESHOLD.
        let mut drain_buf = vec![0u8; MTU];
        assert_eq!(rx.read(&mut drain_buf).unwrap(), MTU);
        assert_eq!(next_write.await.unwrap(), MTU);
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_callback_handler_rejects_below_default_mtu() {
        let scope = Scope::new();
        let (usb_proxy, _transfer_mtus) = spawn_fake_usb_device(&scope);
        let (vsock_impl_client, vsock_impl_server) = create_endpoints::<vsock::DeviceMarker>();
        let (usb_callback_client, usb_callback_server) =
            create_endpoints::<vsockbridge::CallbackMarker>();
        scope.spawn(run_connection(
            usb_proxy,
            usb_callback_server.into_stream(),
            vsock_impl_server.into_stream(),
            None,
            false,
        ));
        let vsock_impl_client = vsock_impl_client.into_proxy();
        let (cb_client, _cb_server) = create_endpoints();
        vsock_impl_client.start(cb_client).await.unwrap().unwrap();
        let usb_callback_client = usb_callback_client.into_proxy();

        let (bad_peer, bad_server) = zx::Socket::create_datagram();
        usb_callback_client.new_link(bad_server, (DEFAULT_MTU - 1) as u32, 1).await.unwrap();
        let closed =
            fasync::OnSignals::new(&bad_peer, zx::Signals::SOCKET_PEER_CLOSED).await.unwrap();
        assert!(closed.contains(zx::Signals::SOCKET_PEER_CLOSED));
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_second_sync_during_confirmation() {
        let first_magic = SyncMagic::v2(std::num::NonZeroU32::new(0x11111111).unwrap()).magic();
        let second_magic = SyncMagic::v2(std::num::NonZeroU32::new(0x22222222).unwrap());
        let stats = test_boom_zoom_with_version(
            4096,
            Some((&first_magic, &first_magic)),
            second_magic,
            ProtocolVersion::V2,
            second_magic,
        )
        .await;
        assert!(stats.transfer_mtus.is_empty());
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
            other => panic!("unexpected UsbRequest: {other:?}"),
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
            other => panic!("unexpected UsbRequest: {other:?}"),
        };

        start_fut2.await.unwrap().unwrap();

        drop(vsock_client2);
        drop(device_tx);
        serve_fut.await;
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn test_malformed_packet_triggers_reset_sync_and_recovers() {
        let scope = Scope::new();
        let (usb_proxy, _transfer_mtus) = spawn_fake_usb_device(&scope);
        let (vsock_impl_client, vsock_impl_server) = create_endpoints::<vsock::DeviceMarker>();
        let (usb_callback_client, usb_callback_server) =
            create_endpoints::<vsockbridge::CallbackMarker>();
        let (started_tx, started_rx) = oneshot::channel();
        scope.spawn(run_connection(
            usb_proxy,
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
        usb_callback_client.new_link(usb_packet_server, DEFAULT_MTU as u32, 1).await.unwrap();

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

    #[fuchsia::test(allow_stalls = false)]
    async fn test_v3_then_v2_resync_resets_transfer_mtu() {
        let scope = Scope::new();
        let (usb_proxy, transfer_mtus) = spawn_fake_usb_device(&scope);
        let (vsock_impl_client, vsock_impl_server) = create_endpoints::<vsock::DeviceMarker>();
        let (usb_callback_client, usb_callback_server) =
            create_endpoints::<vsockbridge::CallbackMarker>();
        let (started_tx, started_rx) = oneshot::channel();
        scope.spawn(run_connection(
            usb_proxy,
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
        usb_callback_client.new_link(usb_packet_server, 32768, 1).await.unwrap();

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

        // 1. Establish a V3 link with MTU 16384.
        let v3_magic = SyncMagic::v3(std::num::NonZeroU32::new(0x11223344).unwrap(), 16384).magic();
        send_sync(&mut usb_packet_writer, CID_ANY, &v3_magic).await;

        let mut buf = vec![0u8; 32768];
        let reply = read_next_packet(&mut usb_packet_reader, &mut buf).await;
        assert_eq!(reply.header.packet_type, PacketType::Sync);
        assert_eq!(reply.payload, v3_magic);
        assert_eq!(*transfer_mtus.lock().unwrap(), vec![(1, 16384)]);

        send_sync(&mut usb_packet_writer, 300, &v3_magic).await;
        started_rx.await.unwrap();

        // 2. Re-sync as a V2 host on the same link; driver MTU must shrink back to DEFAULT_MTU.
        let v2_magic = SyncMagic::v2(std::num::NonZeroU32::new(0x55667788).unwrap()).magic();
        send_sync(&mut usb_packet_writer, CID_ANY, &v2_magic).await;

        let reply = read_next_packet(&mut usb_packet_reader, &mut buf).await;
        assert_eq!(reply.header.packet_type, PacketType::Sync);
        assert_eq!(reply.payload, v2_magic);
        assert_eq!(*transfer_mtus.lock().unwrap(), vec![(1, 16384), (1, DEFAULT_MTU as u32)]);

        send_sync(&mut usb_packet_writer, 301, &v2_magic).await;
        let _ = fasync::TestExecutor::poll_until_stalled(futures::future::pending::<()>()).await;

        let (incoming_tx, mut incoming_rx) = mpsc::channel(1);
        let host_connection = Arc::new(Connection::new(ProtocolVersion::V2, None, incoming_tx));

        let writer_connection = host_connection.clone();
        scope.spawn(async move {
            let mut pkt_buf = UsbPacketBuilder::new(vec![0; DEFAULT_MTU]);
            while let Ok(got) = writer_connection.fill_usb_packet(pkt_buf).await {
                pkt_buf = got;
                let pkt = pkt_buf.take_usb_packet().unwrap();
                let _ = usb_packet_writer.write(pkt).await.unwrap();
            }
        });

        let reader_connection = host_connection.clone();
        scope.spawn(async move {
            let mut pkt_buf = vec![0; DEFAULT_MTU];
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
                .connect(CID_HOST, 202, vsock_api::ConnectionTransport { data, con })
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

    #[fuchsia::test(allow_stalls = false)]
    async fn test_stale_link_set_transfer_mtu_bad_state_advances_to_next_link() {
        let scope = Scope::new();
        let (usb_proxy, mut usb_stream) =
            fidl::endpoints::create_proxy_and_stream::<vsockbridge::UsbMarker>();
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_server = Arc::clone(&recorded);
        scope.spawn(async move {
            while let Some(Ok(req)) = usb_stream.next().await {
                match req {
                    vsockbridge::UsbRequest::SetTransferMtu { link_id, mtu, responder } => {
                        recorded_server.lock().unwrap().push((link_id, mtu));
                        if link_id == 1 {
                            let _ = responder.send(Err(Status::BAD_STATE.into_raw()));
                        } else {
                            let _ = responder.send(Ok(()));
                        }
                    }
                    other => panic!("unexpected UsbRequest in test: {other:?}"),
                }
            }
        });

        let (vsock_impl_client, vsock_impl_server) = create_endpoints::<vsock::DeviceMarker>();
        let (usb_callback_client, usb_callback_server) =
            create_endpoints::<vsockbridge::CallbackMarker>();
        scope.spawn(run_connection(
            usb_proxy,
            usb_callback_server.into_stream(),
            vsock_impl_server.into_stream(),
            None,
            false,
        ));
        let vsock_impl_client = vsock_impl_client.into_proxy();
        let (cb_client, _cb_server) = create_endpoints();
        vsock_impl_client.start(cb_client).await.unwrap().unwrap();
        let usb_callback_client = usb_callback_client.into_proxy();

        // Deliver Link 1 and queue Link 2 behind it (simulating USB reconfigure before Link 1
        // invokes SetTransferMtu).
        let (socket1_peer, socket1_server) = zx::Socket::create_datagram();
        let (mut reader1, mut writer1) = Socket::from_socket(socket1_peer).split();
        usb_callback_client.new_link(socket1_server, 32768, 1).await.unwrap();

        let (socket2_peer, socket2_server) = zx::Socket::create_datagram();
        let (mut reader2, mut writer2) = Socket::from_socket(socket2_peer).split();
        let link2_fut = usb_callback_client.new_link(socket2_server, 32768, 2);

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

        // Link 1 negotiates V3 (16 KiB); fake driver rejects stale link_id=1 with BAD_STATE so
        // Link 1 closes without replying and UsbCallbackHandler advances to Link 2.
        let v3_magic_1 =
            SyncMagic::v3(std::num::NonZeroU32::new(0x11111111).unwrap(), 16384).magic();
        send_sync(&mut writer1, CID_ANY, &v3_magic_1).await;

        let mut buf = vec![0u8; 4096];
        assert!(read_packet_stream(&mut reader1, &mut buf).await.unwrap().is_none());
        link2_fut.await.unwrap();

        // Link 2 starts with driver_mtu=DEFAULT_MTU, so a V2 sync makes no SetTransferMtu call.
        let v2_magic = SyncMagic::v2(std::num::NonZeroU32::new(0x33333333).unwrap()).magic();
        send_sync(&mut writer2, CID_ANY, &v2_magic).await;
        let reply = read_packet_stream(&mut reader2, &mut buf)
            .await
            .unwrap()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.packet_type, PacketType::Sync);
        assert_eq!(reply.payload, v2_magic);
        assert_eq!(*recorded.lock().unwrap(), vec![(1, 16384)]);

        // Re-syncing Link 2 at V3 (8 KiB) invokes SetTransferMtu with link_id=2.
        let v3_magic_2 =
            SyncMagic::v3(std::num::NonZeroU32::new(0x22222222).unwrap(), 8192).magic();
        send_sync(&mut writer2, CID_ANY, &v3_magic_2).await;
        let reply = read_packet_stream(&mut reader2, &mut buf)
            .await
            .unwrap()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(reply.header.packet_type, PacketType::Sync);
        assert_eq!(reply.payload, v3_magic_2);
        send_sync(&mut writer2, 300, &v3_magic_2).await;
        let _ = fasync::TestExecutor::poll_until_stalled(futures::future::pending::<()>()).await;

        assert_eq!(*recorded.lock().unwrap(), vec![(1, 16384), (2, 8192)]);
    }
}
