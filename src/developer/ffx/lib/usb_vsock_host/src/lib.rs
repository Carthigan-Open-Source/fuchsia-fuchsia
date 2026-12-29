// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use dml_usb_constants::usb;
use fuchsia_async::{self as fasync, DurationExt};
use futures::channel::{mpsc, oneshot};
use futures::future::{AbortHandle, Abortable, Either, select};
use futures::{AsyncRead, AsyncReadExt, AsyncWrite, FutureExt, SinkExt, Stream, StreamExt};
use std::collections::HashMap;
use std::iter::IntoIterator;
use std::num::NonZero;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use thiserror::Error;
use usb_vsock::{
    Address, CID_ANY, CID_HOST, CID_LOOPBACK, DEFAULT_MTU, Header, MAX_MTU, Packet, PacketType,
    ProtocolVersion, SyncMagic, UsbPacketBuilder, VsockPacketIterator,
};

/// How long to wait for the USB protocol to synchronize.
const MAGIC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long to wait to re-add a USB device if it breaks.
const FAIL_RETRY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Initial backoff delay when retrying a USB interface scan while the same
/// device node remains present (for example, during a virtual disconnect where
/// Linux sysfs `authorized` is toggled to 0 and later restored to 1).
const SCAN_RETRY_INITIAL_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);

/// Maximum backoff delay between USB interface scan retries.
const SCAN_RETRY_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

/// Factor by which scan retry backoff grows after each transient failure.
const SCAN_RETRY_BACKOFF_MULTIPLIER: u32 = 2;

/// Maximum USB transfer MTU proposed by the host during protocol V3 handshake.
const HOST_MAX_MTU: usize = MAX_MTU;

/// Range from which we allocate random ports when making a connection.
/// Deliberately non-inclusive as (u32)-1 is a reserved value in the VSOCK spec.
const RANDOM_PORT_RANGE: std::ops::Range<u32> = 32768..u32::MAX;

/// How many URBs to allocate for each device we communicate with.
const URB_POOL_SIZE: usize = 32;

/// Returns whether a USB interface scan error may be transient while the same
/// device node remains present on disk.
fn is_retryable_scan_error(err: &usb_rs::Error) -> bool {
    match err {
        usb_rs::Error::InterfaceNotFound => true,
        usb_rs::Error::IOError(io_err) => matches!(
            io_err.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

/// Scans `device` for the Fuchsia USB VSOCK bridge interface.
fn scan_vsock_interface(device: &usb_rs::DeviceHandle) -> Result<usb_rs::Interface, usb_rs::Error> {
    device.scan_interfaces(URB_POOL_SIZE, |device, interface| {
        let subclass_match = u32::from(device.vendor) == usb::VID::GOOGLE
            && u32::from(interface.class) == usb::CLASS::VENDOR_SPECIFIC
            && u32::from(interface.subclass) == usb::GOOGLE_SUBCLASS::VSOCK_BRIDGE;
        let protocol_match = u32::from(interface.protocol) == usb::GOOGLE_PROTOCOL::VSOCK_BRIDGE;
        subclass_match && protocol_match
    })
}

/// Tracks bounded-backoff retry state when re-scanning a previously connected
/// USB VSOCK device whose underlying device node remains present (for example,
/// during a Linux sysfs `authorized` `1 -> 0 -> 1` toggle, where the devnode
/// path is not unlinked or recreated so `inotify`-based discovery emits no new
/// `Added` event).
#[derive(Debug)]
struct ScanRetry<Id> {
    device_name: String,
    initial_device_node_id: Id,
    backoff: std::time::Duration,
    logged_warn: bool,
}

impl<Id: PartialEq> ScanRetry<Id> {
    fn new(device_name: String, initial_device_node_id: Id) -> Self {
        Self {
            device_name,
            initial_device_node_id,
            backoff: SCAN_RETRY_INITIAL_BACKOFF,
            logged_warn: false,
        }
    }

    /// Returns `true` if `current_device_node_id` still matches the originally
    /// connected device node.
    fn should_attempt_scan(&self, current_device_node_id: Option<Id>) -> bool {
        if current_device_node_id.as_ref() == Some(&self.initial_device_node_id) {
            true
        } else {
            log::debug!(
                device = self.device_name.as_str();
                "USB device node disappeared or changed; stopping reconnect retries"
            );
            false
        }
    }

    /// Logs recovery if a prior scan attempt failed.
    fn record_success(&self) {
        if self.logged_warn {
            log::info!(
                device = self.device_name.as_str();
                "USB device scan recovered after transient disconnect"
            );
        }
    }

    /// Handles a failed scan attempt, returning the delay to wait before the
    /// next retry or `None` if retries should stop.
    fn next_retry_delay(
        &mut self,
        err: &usb_rs::Error,
        current_device_node_id: Option<Id>,
    ) -> Option<std::time::Duration> {
        if !is_retryable_scan_error(err) {
            log::warn!(
                device = self.device_name.as_str(),
                error:? = err;
                "Error scanning USB device"
            );
            return None;
        }
        if current_device_node_id.as_ref() != Some(&self.initial_device_node_id) {
            log::debug!(
                device = self.device_name.as_str(),
                error:? = err;
                "USB device node disappeared or changed after scan error; stopping retries"
            );
            return None;
        }

        let delay = self.backoff;
        if !self.logged_warn {
            log::warn!(
                device = self.device_name.as_str(),
                error:? = err;
                "Error scanning USB device; device node still present, will retry"
            );
            self.logged_warn = true;
        } else if delay < SCAN_RETRY_MAX_BACKOFF {
            log::debug!(
                device = self.device_name.as_str(),
                error:? = err,
                retry_in:? = delay;
                "Retrying USB device scan"
            );
        } else {
            log::trace!(
                device = self.device_name.as_str(),
                error:? = err,
                retry_in:? = delay;
                "Retrying USB device scan"
            );
        }
        self.backoff =
            self.backoff.saturating_mul(SCAN_RETRY_BACKOFF_MULTIPLIER).min(SCAN_RETRY_MAX_BACKOFF);
        Some(delay)
    }
}

/// Repeatedly tries to re-scan a previously connected USB VSOCK device while
/// the host is still alive and the underlying device node identity is
/// unchanged. Blocking devfs syscalls are offloaded via `fasync::unblock`.
async fn retry_scan_interface<S>(
    weak_host: &Weak<UsbVsockHost<S>>,
    device: &Arc<usb_rs::DeviceHandle>,
    initial_device_node_id: usb_rs::DeviceNodeId,
) -> Option<usb_rs::Interface> {
    let mut retry = ScanRetry::new(device.debug_name(), initial_device_node_id);

    loop {
        if weak_host.strong_count() == 0 {
            return None;
        }

        let probe_device = Arc::clone(device);
        let probe = fasync::unblock(move || {
            let pre_node_id = probe_device.device_node_id();
            if pre_node_id != Some(initial_device_node_id) {
                return Err(pre_node_id);
            }
            let result = scan_vsock_interface(&probe_device);
            let post_node_id = match &result {
                Ok(interface) => interface.device_node_id(),
                Err(_) => probe_device.device_node_id(),
            };
            Ok((result, post_node_id))
        })
        .await;

        match probe {
            Err(pre_node_id) => {
                let _ = retry.should_attempt_scan(pre_node_id);
                return None;
            }
            Ok((Ok(interface), post_node_id)) => {
                if !retry.should_attempt_scan(post_node_id) {
                    return None;
                }
                retry.record_success();
                return Some(interface);
            }
            Ok((Err(err), post_node_id)) => {
                let delay = retry.next_retry_delay(&err, post_node_id)?;
                fasync::Timer::new(delay.after_now()).await;
            }
        }
    }
}

/// Watches the usb devfs for new devices. If `allow_serials` is non-empty, only
/// devices with a serial number in the list will be detected.
async fn listen_for_usb_devices<S: AsyncRead + AsyncWrite + Send + 'static>(
    host: Weak<UsbVsockHost<S>>,
    allow_serials: Vec<String>,
) -> Result<(), usb_rs::Error> {
    log::info!("Listening for USB devices");
    let mut stream = usb_rs::wait_for_devices(true, false)?;
    while let Some(device) = stream.next().await.transpose()? {
        let usb_rs::DeviceEvent::Added(device) = device else {
            continue;
        };

        let Some(host) = host.upgrade() else {
            log::debug!("USB listening task observed host disappeared");
            return Ok(());
        };

        if !allow_serials.is_empty()
            && allow_serials.iter().all(|x| Some(x) != device.serial().as_ref())
        {
            continue;
        }

        host.add_device(device);
    }

    log::warn!("USB listening stopped unexpectedly");
    Ok(())
}

/// Errors that can occur while exchanging magic packets when bringing up a USB VSOCK connection.
#[derive(Debug, Error)]
enum SyncError {
    #[error("Could not write to endpoint while synchronizing: {0}")]
    Send(usb_rs::Error),
    #[error("Could not read from endpoint while synchronizing: {0}")]
    Recv(usb_rs::Error),
    #[error("Timed out waiting for driver to synchronize")]
    TimedOut,
}

/// Creates a new magic packet with raw magic bytes.
fn sync_packet_raw(magic: &[u8]) -> Vec<u8> {
    let header = &mut Header::new(PacketType::Sync);
    header.payload_len = (magic.len() as u32).into();
    header.host_cid = CID_HOST.into();
    header.host_port = 0.into();
    header.device_cid = CID_ANY.into();
    header.device_port = 0.into();
    let packet = Packet { header, payload: magic };
    let mut packet_storage = vec![0; header.packet_size()];
    packet.write_to_unchecked(&mut packet_storage);
    packet_storage
}

/// Creates a new magic packet used to synchronize a USB VSOCK connection.
fn sync_packet(magic: SyncMagic) -> Vec<u8> {
    sync_packet_raw(&magic.magic())
}

/// Creates a new magic packet used to finish synchronizing a USB VSOCK connection.
fn sync_ack_packet(cid: u32, magic: SyncMagic) -> Vec<u8> {
    let magic = magic.magic();
    let header = &mut Header::new(PacketType::Sync);
    header.payload_len = (magic.len() as u32).into();
    header.host_cid = CID_HOST.into();
    header.host_port = 0.into();
    header.device_cid = cid.into();
    header.device_port = 0.into();
    let packet = Packet { header, payload: &magic };
    let mut packet_storage = vec![0; header.packet_size()];
    packet.write_to_unchecked(&mut packet_storage);
    packet_storage
}

/// Creates a new magic packet used to synchronize a USB VSOCK connection.
fn echo_reply_packet(address: &Address, payload: &[u8]) -> Vec<u8> {
    let header = &mut Header::new(PacketType::EchoReply);
    header.set_address(address);
    header.payload_len = (payload.len() as u32).into();
    let packet = Packet { header, payload: payload };
    let mut packet_storage = vec![0; header.packet_size()];
    packet.write_to_unchecked(&mut packet_storage);
    packet_storage
}

/// Information we got about the connection after the magic exchange.
struct ConnectionInfo {
    protocol_version: ProtocolVersion,
    sync_magic: SyncMagic,
    requested_cid: u32,
    mtu: usize,
}

trait SyncTransport {
    async fn write_sync(&self, data: &[u8]) -> Result<(), usb_rs::Error>;
    async fn read_sync(&self, buf: &mut [u8]) -> Result<usize, usb_rs::Error>;
}

impl SyncTransport for (&usb_rs::BulkOutEndpoint, &usb_rs::BulkInEndpoint) {
    async fn write_sync(&self, data: &[u8]) -> Result<(), usb_rs::Error> {
        self.0.write(data, usb_rs::ZeroPacket::Send).await
    }

    async fn read_sync(&self, buf: &mut [u8]) -> Result<usize, usb_rs::Error> {
        self.1.read(buf).await
    }
}

fn random_nonce() -> NonZero<u32> {
    loop {
        if let Some(nonce) = NonZero::new(rand::random()) {
            return nonce;
        }
    }
}

/// Wait on a USB port for the magic packet indicating the start of our USB
/// VSOCK protocol.
async fn wait_for_magic(
    debug_name: &str,
    out_ep: &usb_rs::BulkOutEndpoint,
    in_ep: &usb_rs::BulkInEndpoint,
) -> Result<ConnectionInfo, SyncError> {
    let sent_magic = SyncMagic::latest(random_nonce(), HOST_MAX_MTU as u32);
    wait_for_magic_inner(debug_name, &(out_ep, in_ep), &sync_packet(sent_magic), sent_magic).await
}

async fn wait_for_magic_inner(
    debug_name: &str,
    transport: &impl SyncTransport,
    initial_packet: &[u8],
    mut sent_magic: SyncMagic,
) -> Result<ConnectionInfo, SyncError> {
    let mut magic_timer = fasync::Timer::new(MAGIC_TIMEOUT);
    let mut buf = vec![0u8; sent_magic.mtu()];
    let mut current_version = sent_magic.version();
    transport.write_sync(initial_packet).await.map_err(SyncError::Send)?;
    loop {
        let size = {
            log::trace!(device:? = debug_name; "Reading from in endpoint for magic string");
            let read_fut = transport.read_sync(&mut buf);
            let read_fut = pin!(read_fut);
            match select(read_fut, &mut magic_timer).await {
                Either::Left((got, _)) => got.map_err(SyncError::Recv)?,
                Either::Right((_, fut)) => {
                    if let Some(got) = fut.now_or_never() {
                        got.map_err(SyncError::Recv)?
                    } else {
                        return Err(SyncError::TimedOut);
                    }
                }
            }
        };
        let buf = &buf[..size];

        let mut packets = VsockPacketIterator::new(&buf);
        while let Some(packet) = packets.next() {
            let Ok(packet) = packet else {
                log::warn!(device:? = debug_name; "Packet failed to parse, ignoring.");
                break;
            };
            match packet.header.packet_type {
                PacketType::Sync => {
                    if let Some(reply_magic) = SyncMagic::from_magic(packet.payload) {
                        if reply_magic.is_reset() {
                            let target_version = reply_magic.version();
                            // Guard against a target requesting a higher version than we offered.
                            if target_version <= current_version {
                                log::info!(
                                    device:? = debug_name;
                                    "Target requested sync reset to protocol version {target_version}"
                                );
                                current_version = target_version;
                                sent_magic = match current_version {
                                    ProtocolVersion::V3 => {
                                        SyncMagic::v3(random_nonce(), HOST_MAX_MTU as u32)
                                    }
                                    _ => SyncMagic::v2(random_nonce()),
                                };
                                transport
                                    .write_sync(&sync_packet(sent_magic))
                                    .await
                                    .map_err(SyncError::Send)?;
                            } else {
                                log::warn!(
                                    device:? = debug_name;
                                    "Received reset sync for unsupported version {reply_magic}, ignoring."
                                );
                            }
                            continue;
                        }
                        if reply_magic.version() == ProtocolVersion::V3
                            && sent_magic.version() == ProtocolVersion::V3
                            && reply_magic.nonce() == sent_magic.nonce()
                        {
                            if reply_magic.mtu() <= sent_magic.mtu() {
                                return Ok(ConnectionInfo {
                                    protocol_version: ProtocolVersion::V3,
                                    sync_magic: reply_magic,
                                    requested_cid: packet.header.device_cid.get(),
                                    mtu: reply_magic.mtu(),
                                });
                            }
                            log::warn!(
                                device:? = debug_name;
                                "Target replied with MTU {} exceeding host limit {}, ignoring.",
                                reply_magic.mtu(),
                                sent_magic.mtu()
                            );
                            continue;
                        }
                        if reply_magic == sent_magic {
                            return Ok(ConnectionInfo {
                                protocol_version: current_version,
                                sync_magic: reply_magic,
                                requested_cid: packet.header.device_cid.get(),
                                mtu: reply_magic.mtu(),
                            });
                        }
                        let protocol_version = reply_magic.version();
                        let valid_downgrade = protocol_version < current_version
                            && (matches!(
                                protocol_version,
                                ProtocolVersion::V0 | ProtocolVersion::V1
                            ) || (protocol_version == ProtocolVersion::V2
                                && reply_magic.nonce() == sent_magic.nonce()));
                        if valid_downgrade {
                            log::info!(
                                device:? = debug_name;
                                "Target requested downgrade to protocol version {protocol_version}"
                            );
                            return Ok(ConnectionInfo {
                                protocol_version,
                                sync_magic: reply_magic,
                                requested_cid: packet.header.device_cid.get(),
                                mtu: DEFAULT_MTU,
                            });
                        }
                        log::warn!(
                            device:? = debug_name;
                            "Received sync packet with unexpected version or non-matching nonce: {reply_magic}, ignoring."
                        );
                    } else {
                        log::warn!(
                            device:? = debug_name;
                            "Invalid USB magic string (len = {}) received, ignoring.",
                            packet.header.payload_len
                        );
                    }
                }
                PacketType::Echo => {
                    log::debug!(
                        device:? = debug_name;
                        "received echo packet while waiting for sync, responding."
                    );
                    transport
                        .write_sync(&echo_reply_packet(
                            &Address::from(packet.header),
                            packet.payload,
                        ))
                        .await
                        .map_err(SyncError::Send)?;
                }
                ty => {
                    log::warn!(
                        device:? = debug_name;
                        "Unexpected packet type '{ty:?}' waiting for packet synchronization, ignoring."
                    );
                }
            }
        }
    }
}

/// Chooses whether to request a trailing zero-length packet for an outbound USB bulk transfer.
///
/// When protocol V3 negotiated an MTU strictly below [`HOST_MAX_MTU`], the negotiated MTU equals
/// the target endpoint's bulk OUT request size, so a full-MTU transfer completes the target
/// transfer without a trailing zero-length packet.
fn tx_zero_packet(
    protocol_version: ProtocolVersion,
    mtu: usize,
    packet_len: usize,
) -> usb_rs::ZeroPacket {
    if protocol_version >= ProtocolVersion::V3 && mtu < HOST_MAX_MTU && packet_len == mtu {
        usb_rs::ZeroPacket::DoNotSend
    } else {
        usb_rs::ZeroPacket::Send
    }
}

/// Errors which cause `run_usb_link` to fail.
#[derive(Debug, Error)]
enum LinkError {
    #[error(transparent)]
    SyncError(#[from] SyncError),
    #[error("In endpoint missing")]
    InMissing,
    #[error("Out endpoint missing")]
    OutMissing,
    #[error("Could not write to endpoint: {0}")]
    Send(usb_rs::Error),
    #[error("Could not read from endpoint: {0}")]
    Recv(usb_rs::Error),
    #[error("Error decoding packet: {0}")]
    PacketDecode(std::io::Error),
    #[error("Error handling packet: {0}")]
    PacketHandle(std::io::Error),
}

/// Handles sending packets from `usb_vsock::Connection` over the USB device,
/// and giving received packets from the USB device to the same connection.
async fn run_usb_link<S: AsyncRead + AsyncWrite + Send + 'static>(
    host: Weak<UsbVsockHost<S>>,
    debug_name: String,
    serial: Option<String>,
    interface: usb_rs::Interface,
    cid_out: &mut Option<u32>,
) -> Result<(), LinkError> {
    log::info!("Setting up USB link for {debug_name}");
    let debug_name = debug_name.as_str();

    let mut in_ep = None;
    let mut out_ep = None;

    for endpoint in interface.endpoints() {
        match endpoint {
            usb_rs::Endpoint::BulkIn(endpoint) => {
                if in_ep.is_some() {
                    log::warn!(device:? = debug_name; "Multiple bulk in endpoints on interface");
                } else {
                    in_ep = Some(endpoint)
                }
            }
            usb_rs::Endpoint::BulkOut(endpoint) => {
                if out_ep.is_some() {
                    log::warn!(device:? = debug_name; "Multiple bulk out endpoints on interface");
                } else {
                    out_ep = Some(endpoint)
                }
            }
            _ => (),
        }
    }

    let in_ep = in_ep.ok_or(LinkError::InMissing)?;
    let out_ep = out_ep.ok_or(LinkError::OutMissing)?;

    let ConnectionInfo { protocol_version, sync_magic, requested_cid, mtu } =
        wait_for_magic(debug_name, &out_ep, &in_ep).await?;

    let (conn_state, incoming_requests) =
        ConnectionState::new(protocol_version, mtu, serial.clone());
    let connection = Arc::clone(&conn_state.connection);
    let cid = if let Some(host) = host.upgrade() {
        let cid = {
            let mut inner = host.inner.lock().unwrap();
            let cid = if requested_cid > CID_HOST
                && requested_cid != CID_ANY
                && !inner.conns.contains_key(&requested_cid)
            {
                requested_cid
            } else {
                host.next_cid.fetch_add(1, Ordering::Relaxed)
            };

            inner.conns.insert(cid, conn_state);
            *cid_out = Some(cid);
            cid
        };

        host.add_incoming_request_handler(cid, incoming_requests);

        let mut sender = host.event_sender.clone();
        host.scope.spawn(async move {
            let _ = sender.send(UsbVsockHostEvent::AddedCid { cid, serial: serial.clone() }).await;
        });

        log::info!(
            "USB link established for {debug_name} now usb:cid:{cid} (protocol v{protocol_version}, mtu={mtu})"
        );
        cid
    } else {
        log::warn!(device:? = debug_name; "Host object disappeared before connection established");
        return Ok(());
    };

    let debug_name = format!("usb:cid:{cid} ({debug_name})");

    out_ep
        .write(&sync_ack_packet(cid, sync_magic), usb_rs::ZeroPacket::Send)
        .await
        .map_err(SyncError::Send)?;

    let tx_conn = connection.clone();
    let tx = async move {
        let (tx_err_sender, tx_errs) = mpsc::unbounded();

        let tx_main = pin!(async {
            let mut builder = UsbPacketBuilder::new(vec![0u8; mtu]);
            while let Ok(got) = tx_conn.fill_usb_packet(builder).await {
                builder = got;
                let packet = builder.take_usb_packet().unwrap();
                let zero_packet = tx_zero_packet(protocol_version, mtu, packet.len());
                let err_fut =
                    out_ep.write_defer_wait(packet, zero_packet).await.map_err(LinkError::Send)?;
                if tx_err_sender.unbounded_send(err_fut).is_err() {
                    break;
                }
            }
            Ok(())
        });

        let mut tx_errs = pin!(tx_errs.filter_map(|x| async move { x.await.err() }));
        let tx_errs = tx_errs.next();

        match select(tx_main, tx_errs).await {
            Either::Left((main_result, _)) => main_result,
            Either::Right((Some(tx_error), _)) => Err(LinkError::Send(tx_error)),
            Either::Right((None, tx_main)) => tx_main.await,
        }
    };
    let rx_conn = connection.clone();
    let rx = async move {
        let mut stream = in_ep.to_stream(mtu, URB_POOL_SIZE / 2);
        while let Some(res) = stream.next().await {
            let data = res.map_err(LinkError::Recv)?;

            if data.is_empty() {
                continue;
            }

            let mut packets = VsockPacketIterator::new(&data);
            while let Some(packet) = packets.next() {
                rx_conn
                    .handle_vsock_packet(packet.map_err(LinkError::PacketDecode)?)
                    .await
                    .map_err(LinkError::PacketHandle)?;
            }
        }
        Ok(())
    };

    let tx = pin!(tx);
    let rx = pin!(rx);
    match select(tx, rx).await {
        Either::Left((e, _)) => {
            if let Result::<(), LinkError>::Err(e) = e {
                log::warn!(usb_device:? = debug_name; "Transmit failed: {:?}", e);
                Err(e)
            } else {
                log::debug!(usb_device:? = debug_name; "Transmit closed");
                Ok(())
            }
        }
        Either::Right((e, _)) => {
            if let Result::<(), LinkError>::Err(e) = e {
                log::warn!(usb_device:? = debug_name; "Receive failed: {:?}", e);
                Err(e)
            } else {
                log::debug!(usb_device:? = debug_name; "Receive closed");
                Ok(())
            }
        }
    }
}

/// State of a local port.
#[derive(Clone)]
enum PortState<S> {
    /// This port is reserved. Usually means this is the near side of a
    /// connection that was established to some device via `connect()`.
    Reserved,

    /// We are listening on this port. Incoming connections are delivered via
    /// the sender.
    Listening(mpsc::Sender<IncomingConnection<S>>),
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> PortState<S> {
    /// Tries to listen on this port at the given CID. The `port` argument is
    /// for error reporting and should name the port this `PortState` is
    /// associated with.
    fn add_listener(
        &mut self,
        port: u32,
        sender: mpsc::Sender<IncomingConnection<S>>,
    ) -> Result<(), ListenError> {
        match self {
            PortState::Reserved => Err(ListenError::PortInUse(port)),
            PortState::Listening(l) => {
                if l.is_closed() {
                    *l = sender;
                    Ok(())
                } else {
                    Err(ListenError::PortInUse(port))
                }
            }
        }
    }
}

/// Holds a connection to a single USB device.
struct ConnectionState<S> {
    connection: Arc<usb_vsock::Connection<Vec<u8>, S>>,
    serial: Option<String>,
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> ConnectionState<S> {
    /// Create a new connection state.
    fn new(
        protocol_version: ProtocolVersion,
        mtu: usize,
        serial: Option<String>,
    ) -> (Self, mpsc::Receiver<usb_vsock::ConnectionRequest>) {
        let (incoming_requests_tx, incoming_requests) = mpsc::channel(1);
        let connection = Arc::new(usb_vsock::Connection::new_with_mtu(
            protocol_version,
            mtu,
            None,
            incoming_requests_tx,
        ));

        (ConnectionState { connection: Arc::clone(&connection), serial }, incoming_requests)
    }
}

impl<S> Drop for ConnectionState<S> {
    fn drop(&mut self) {
        self.connection.shutdown();
    }
}

/// Errors returned from operations on [`UsbVsockHost`]
#[derive(Debug, Error)]
pub enum UsbVsockError {
    #[error("No target found with cid {0}")]
    NotFound(u32),
    #[error("Port {0} already in use")]
    PortInUse(u32),
    #[error("Connection failed")]
    ConnectFailed(std::io::Error),
    #[error("Accepting connection failed")]
    AcceptFailed(std::io::Error),
    #[error("Port number was too large")]
    PortOutOfRange,
}

/// Errors returned from [`UsbVsockHost::connect`]
#[derive(Debug, Error)]
pub enum ConnectError {
    #[error("No target found with cid {0}")]
    NotFound(u32),
    #[error("Port {0} already in use")]
    PortInUse(u32),
    #[error("Connection failed")]
    Failed(std::io::Error),
    #[error("Port number was too large")]
    PortOutOfRange,
}

/// Errors returned from [`UsbVsockHost::listen`]
#[derive(Debug, Error)]
pub enum ListenError {
    #[error("No target found with cid {0}")]
    NotFound(u32),
    #[error("Port {0} already in use")]
    PortInUse(u32),
}

/// Lock-protected fields of `UsbVsockHost`.
struct UsbVsockHostInner<S> {
    conns: HashMap<u32, ConnectionState<S>>,
    port_states: HashMap<u32, PortState<S>>,
}

/// Events coming from the `UsbVsockHost` indicating the appearance and
/// disappearance of CIDs.
#[derive(Clone, PartialEq, Eq)]
pub enum UsbVsockHostEvent {
    AddedCid { cid: u32, serial: Option<String> },
    RemovedCid(u32),
}

/// Represents a connection that has been established and just needs a socket to
/// start servicing.
pub enum ReadyConnect<S> {
    Normal(usb_vsock::ReadyConnect<Vec<u8>, S>),
    Loopback(oneshot::Sender<S>),
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> ReadyConnect<S> {
    /// Begin servicing this accepted connection with the given socket.
    pub async fn finish_connect(self, socket: S) {
        match self {
            ReadyConnect::Normal(ready_connect) => ready_connect.finish_connect(socket).await,
            ReadyConnect::Loopback(sender) => {
                if sender.send(socket).is_err() {
                    log::warn!("Accepted connection task disappeared before servicing");
                }
            }
        }
    }
}

/// Represents an incoming connection on a port we are listening on.
pub struct IncomingConnection<S> {
    address: Address,
    acceptor: oneshot::Sender<oneshot::Sender<std::io::Result<ReadyConnect<S>>>>,
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> IncomingConnection<S> {
    /// Address the connector is using.
    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Accept the connection. Data will be sent over the provided socket.
    pub async fn accept(self, socket: S) -> Result<(), UsbVsockError> {
        Ok(self.accept_late().await?.finish_connect(socket).await)
    }

    /// Accept the connection. The returned `ReadyConnect` can be used to provide a socket for data.
    pub async fn accept_late(self) -> Result<ReadyConnect<S>, UsbVsockError> {
        let (sender, receiver) = futures::channel::oneshot::channel();
        self.acceptor
            .send(sender)
            .map_err(|_| UsbVsockError::AcceptFailed(std::io::Error::other("Driver gone")))?;
        receiver
            .await
            .map_err(|_| UsbVsockError::AcceptFailed(std::io::Error::other("Driver gone")))?
            .map_err(UsbVsockError::AcceptFailed)
    }
}

/// Information about an active connection to a device.
#[derive(Clone)]
pub struct ActiveDevice {
    pub cid: u32,
    pub serial: Option<String>,
}

enum DoConnectResult<S> {
    Connect(Arc<usb_vsock::Connection<Vec<u8>, S>>, usb_vsock::Address),
    Loopback(ReadyConnect<S>),
}

/// A container for connections to USB devices that is responsible for assigning
/// them CIDs and routing connections based on those CIDs.
pub struct UsbVsockHost<S> {
    scope: fasync::Scope,
    inner: Mutex<UsbVsockHostInner<S>>,
    next_cid: AtomicU32,
    event_sender: mpsc::Sender<UsbVsockHostEvent>,
    port_close_sender: mpsc::Sender<u32>,
}

impl<S> std::fmt::Debug for UsbVsockHost<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsbVsockHost").finish()
    }
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> UsbVsockHost<S> {
    /// Async task that cleans up randomly-allocated ports.
    async fn port_reaper(weak_self: Weak<Self>, mut close_ports: mpsc::Receiver<u32>) {
        while let Some(port) = close_ports.next().await {
            let Some(this) = weak_self.upgrade() else {
                break;
            };

            match this.inner.lock().unwrap().port_states.remove(&port) {
                Some(PortState::Reserved) => (),
                Some(PortState::Listening(_)) => panic!("Reaped listening port state!"),
                None => log::warn!(port; "Reaped port state that didn't exist"),
            }
        }
    }

    /// Create a new USB VSOCK host.  If `allow_serials` is non-empty, only
    /// devices with a serial number in the list will be detected.
    pub fn new(
        paths: impl IntoIterator<Item: AsRef<Path>>,
        discover: bool,
        events: mpsc::Sender<UsbVsockHostEvent>,
        allow_serials: Vec<String>,
    ) -> Arc<Self> {
        let (tx, rx) = futures::channel::oneshot::channel();
        let (port_close_sender, close_ports) = mpsc::channel(1);
        let ret = Arc::new_cyclic(|weak_self| {
            let ret = UsbVsockHost {
                scope: fasync::Scope::new(),
                inner: Mutex::new(UsbVsockHostInner {
                    conns: HashMap::new(),
                    port_states: HashMap::new(),
                }),
                next_cid: AtomicU32::new(3),
                event_sender: events,
                port_close_sender,
            };

            if discover {
                let weak_self = weak_self.clone();
                ret.scope.spawn(async move {
                    // Make sure we're out of Arc::new_cyclic before this future gets polled.
                    let _ = rx.await;
                    if let Err(e) = listen_for_usb_devices(weak_self, allow_serials).await {
                        log::warn!(error:? = e; "USB listening encountered an unexpected error");
                    }
                });
            }

            ret.scope.spawn(Self::port_reaper(weak_self.clone(), close_ports));

            ret
        });

        for path in paths {
            ret.add_path(path);
        }

        let _ = tx.send(());
        ret
    }

    /// Get all CIDs for currently-existing connections.
    pub fn active_devices(&self) -> Vec<ActiveDevice> {
        self.inner
            .lock()
            .unwrap()
            .conns
            .iter()
            .map(|(cid, conn)| ActiveDevice { cid: *cid, serial: conn.serial.clone() })
            .collect()
    }

    /// Connect to a new USB device by device path and assign it a CID. Returns
    /// `true` if the device was added successfully. `false` could just indicate
    /// the device wasn't a USB VSOCK device, so it's a normal event, not an
    /// error, hence a bool not a Result.
    pub fn add_path(self: &Arc<Self>, path: impl AsRef<Path>) -> bool {
        self.add_device(usb_rs::DeviceHandle::from_path(path))
    }

    /// Allocate a new port on the host (cid 2) to be used as the local end of a
    /// connection the host initiates.
    fn alloc_port(&self) -> u32 {
        loop {
            let random_port = rand::random_range(RANDOM_PORT_RANGE);

            if let std::collections::hash_map::Entry::Vacant(entry) =
                self.inner.lock().unwrap().port_states.entry(random_port)
            {
                entry.insert(PortState::Reserved);
                return random_port;
            }
        }
    }

    /// Common implementation of [`UsbVsockHost::connect`] and [`UsbVsockHost::connect_late`].
    async fn do_connect(
        &self,
        cid: NonZero<u32>,
        port: u32,
    ) -> Result<DoConnectResult<S>, ConnectError> {
        if port == u32::MAX {
            return Err(ConnectError::PortOutOfRange);
        }

        let cid = cid.get();

        if cid == CID_LOOPBACK || cid == CID_HOST {
            let mut state = self
                .inner
                .lock()
                .unwrap()
                .port_states
                .get(&port)
                .and_then(|state| match state {
                    PortState::Listening(l) => Some(l),
                    PortState::Reserved => None,
                })
                .filter(|x| !x.is_closed())
                .cloned()
                .ok_or_else(|| {
                    ConnectError::Failed(std::io::Error::other(format!(
                        "No listeners on looback port {port:?}"
                    )))
                })?;

            let host_port = self.alloc_port();
            let (acceptor, receiver) = oneshot::channel();
            let incoming = IncomingConnection {
                address: usb_vsock::Address {
                    device_cid: cid,
                    host_cid: CID_HOST,
                    device_port: port,
                    host_port,
                },
                acceptor,
            };
            state.send(incoming).await.expect("Sender closed unexpectedly");

            let Ok(sender) = receiver.await else {
                let _ = self.port_close_sender.clone().send(host_port).await;
                return Err(ConnectError::Failed(std::io::Error::other(format!(
                    "Listener rejected incoming loopback connection"
                ))));
            };

            let (sender_b, receiver_b) = oneshot::channel::<S>();
            let mut port_close_sender = self.port_close_sender.clone();

            self.scope.spawn(async move {
                let got = receiver_b.await;

                match got {
                    Ok(b) => {
                        let (sender_a, receiver_a) = oneshot::channel();
                        let _ = sender.send(Ok(ReadyConnect::Loopback(sender_a)));

                        if let Ok(a) = receiver_a.await {
                            let (a_rx, mut a_tx) = a.split();
                            let (b_rx, mut b_tx) = b.split();
                            let a_rx = futures::io::BufReader::new(a_rx);
                            let b_rx = futures::io::BufReader::new(b_rx);
                            let a_b = futures::io::copy_buf(a_rx, &mut b_tx);
                            let b_a = futures::io::copy_buf(b_rx, &mut a_tx);
                            let _ = futures::future::join(a_b, b_a).await;
                        }
                    }
                    Err(_) => {
                        let _ = sender.send(Err(std::io::Error::other(format!(
                            "Loopback connection hung up early"
                        ))));
                    }
                }
                let _ = port_close_sender.send(host_port).await;
            });

            return Ok(DoConnectResult::Loopback(ReadyConnect::<S>::Loopback(sender_b)));
        }

        let Some(conn) =
            self.inner.lock().unwrap().conns.get_mut(&cid).map(|x| Arc::clone(&x.connection))
        else {
            return Err(ConnectError::NotFound(cid));
        };

        let host_port = self.alloc_port();

        return Ok(DoConnectResult::Connect(
            conn,
            usb_vsock::Address {
                device_cid: cid,
                host_cid: CID_HOST,
                device_port: port,
                host_port,
            },
        ));
    }

    /// Start a task that waits for a connection to close then cleans up the
    /// associated port.
    fn spawn_port_cleanup(&self, host_port: u32, state: usb_vsock::ConnectionState) {
        let mut port_close_sender = self.port_close_sender.clone();
        self.scope.spawn(async move {
            let _ = state.wait_for_close().await;
            if port_close_sender.send(host_port).await.is_err() {
                log::warn!("Port close task went missing");
            }
        });
    }

    /// Connect a new socket to a target with the given CID and port.
    pub async fn connect(
        &self,
        cid: NonZero<u32>,
        port: u32,
        socket: S,
    ) -> Result<(), ConnectError> {
        match self.do_connect(cid, port).await? {
            DoConnectResult::Connect(conn, addr) => {
                let host_port = addr.host_port;
                let state = conn.connect(addr, socket).await.map_err(ConnectError::Failed);
                if state.is_err() {
                    let _ = self.port_close_sender.clone().send(host_port).await;
                }
                self.spawn_port_cleanup(host_port, state?);
            }
            DoConnectResult::Loopback(ready) => {
                ready.finish_connect(socket).await;
            }
        }
        Ok(())
    }

    /// Connect a new socket to a target with the given CID and port, but don't
    /// give the data socket. Instead return a [`ReadyConnect`] which can be
    /// used to provide the socket later.
    pub async fn connect_late(
        &self,
        cid: NonZero<u32>,
        port: u32,
    ) -> Result<ReadyConnect<S>, ConnectError> {
        match self.do_connect(cid, port).await? {
            DoConnectResult::Connect(conn, addr) => {
                let host_port = addr.host_port;
                let got = conn.connect_late(addr).await.map_err(ConnectError::Failed);
                if got.is_err() {
                    let _ = self.port_close_sender.clone().send(host_port).await;
                }
                let (ready, state) = got?;
                self.spawn_port_cleanup(host_port, state);
                Ok(ReadyConnect::Normal(ready))
            }
            DoConnectResult::Loopback(ready) => Ok(ready),
        }
    }

    /// Listen for connections to the host (cid 2) on the given port.
    pub fn listen(
        &self,
        port: u32,
    ) -> Result<impl Stream<Item = IncomingConnection<S>> + 'static, ListenError> {
        let mut inner = self.inner.lock().unwrap();

        let (sender, receiver) = mpsc::channel(1);

        match inner.port_states.entry(port) {
            std::collections::hash_map::Entry::Vacant(port_state) => {
                port_state.insert(PortState::Listening(sender));
            }
            std::collections::hash_map::Entry::Occupied(mut port_state) => {
                port_state.get_mut().add_listener(port, sender)?;
            }
        }

        Ok(receiver)
    }

    /// Establish a connection with a USB device and assign it a CID. Returns
    /// true if the device was added (see `add_path`).
    fn add_device(self: &Arc<Self>, device: usb_rs::DeviceHandle) -> bool {
        let interface = match scan_vsock_interface(&device) {
            Ok(dev) => dev,
            Err(usb_rs::Error::InterfaceNotFound) => {
                return false;
            }
            Err(e) => {
                log::warn!(device = device.debug_name().as_str(), error:? = e;
                               "Error scanning USB device");
                return false;
            }
        };

        let initial_device_node_id = interface.device_node_id();
        let weak_this = Arc::downgrade(self);
        self.scope.spawn(Self::run_device_loop(
            weak_this,
            Arc::new(device),
            interface,
            initial_device_node_id,
        ));

        true
    }

    /// Runs the USB VSOCK link for a discovered device, cleaning up its CID on
    /// disconnect and re-scanning with backoff while the same device node
    /// remains present on disk.
    async fn run_device_loop(
        weak_this: Weak<Self>,
        device: Arc<usb_rs::DeviceHandle>,
        mut interface: usb_rs::Interface,
        initial_device_node_id: Option<usb_rs::DeviceNodeId>,
    ) {
        loop {
            // This timer will expire N seconds after the instant it was
            // created. If it's not used until N or more seconds after its
            // creation, it will return immediately on await.
            let retry_timer = fasync::Timer::new(FAIL_RETRY_TIMEOUT.after_now());
            let mut cid = None;
            if let Err(e) = run_usb_link(
                weak_this.clone(),
                device.debug_name(),
                device.serial(),
                interface,
                &mut cid,
            )
            .await
            {
                log::warn!("USB link terminated with error: {:?}", e)
            } else {
                log::info!("Shut down USB link for {}", device.debug_name())
            }

            let Some(this) = weak_this.upgrade() else {
                break;
            };
            if let Some(cid) = cid {
                this.remove_device(cid);
            }
            std::mem::drop(this);

            let Some(initial_device_node_id) = initial_device_node_id else {
                break;
            };

            retry_timer.await;

            let Some(next_interface) =
                retry_scan_interface(&weak_this, &device, initial_device_node_id).await
            else {
                break;
            };
            interface = next_interface;
        }
    }

    /// Remove a device by CID from the connected devices list and shut down all
    /// related connections.
    fn remove_device(&self, cid: u32) {
        let mut inner = self.inner.lock().unwrap();
        let Some(got) = inner.conns.remove(&cid) else {
            return;
        };
        std::mem::drop(got);

        let mut sender = self.event_sender.clone();
        self.scope.spawn(async move {
            let _ = sender.send(UsbVsockHostEvent::RemovedCid(cid)).await;
        });
    }

    /// Set up incoming requests for a given connection to be handled correctly.
    fn add_incoming_request_handler(
        self: &Arc<Self>,
        cid: u32,
        mut incoming_requests: mpsc::Receiver<usb_vsock::ConnectionRequest>,
    ) {
        let weak_this = Arc::downgrade(self);
        self.scope.spawn(async move {
            while let Some(incoming) = incoming_requests.next().await {
                let Some(this) = weak_this.upgrade() else {
                    log::debug!("Host disappeared before incoming request task terminated");
                    break;
                };

                let (accept_channel, connection) = {
                    let mut inner = this.inner.lock().unwrap();
                    let Some(state) = inner.conns.get_mut(&cid) else {
                        log::debug!("Connection state removed before request task terminated");
                        break;
                    };
                    let connection = Arc::clone(&state.connection);

                    let usb_vsock::Address { device_cid, host_cid, device_port: _, host_port } =
                        *incoming.address();

                    let accept_channel = if host_cid != CID_HOST {
                        log::warn!("USB device usb:cid:{cid} tried to connect to non-host cid {host_cid}");
                        None
                    } else if device_cid != cid {
                        log::warn!("USB device usb:cid:{cid} tried to relay a connection from {device_cid}");
                        None
                    } else {
                        let ret = if let Some(PortState::Listening(ch)) = inner.port_states.get(&host_port) &&
                        !ch.is_closed() {
                            Some(ch.clone())
                        } else {
                            None
                        };
                        if ret.is_none() {
                            log::debug!("USB device usb:cid:{cid} tried to connect to closed port {host_port}");
                        }
                        ret
                    };

                    (accept_channel, connection)
                };

                if let Some(mut accept_channel) = accept_channel {
                    let (sender, receiver) = oneshot::channel();
                    if let Err(_) = accept_channel.send(IncomingConnection {acceptor: sender, address: *incoming.address() }).await {
                        log::warn!(cid; "Listener disappeared while accepting connection");
                    } else if let Ok(responder) = receiver.await {
                        let address = incoming.address().clone();
                        if let Err(_) = responder.send(connection.accept_late(incoming).await.map(|x| ReadyConnect::Normal(x.0))) {
                            log::warn!(cid; "Accepting connection request failed");
                            let _: Result<_, _> = connection.reset(&address).await;
                        }
                        continue;
                    } else {
                        log::debug!(cid; "Listener rejected incoming connection");
                    }
                }

                if let Err(e) = connection.reject(incoming).await {
                    log::warn!(cid, error:? = e; "Rejecting connection request failed");
                }
            }
        });
    }

    /// Create a new USB VSOCK host for testing. Guaranteed not to try to touch
    /// the machine's actual USB devices.
    pub fn new_for_test(event_sender: mpsc::Sender<UsbVsockHostEvent>) -> Arc<Self> {
        let (port_close_sender, close_ports) = mpsc::channel(1);
        let ret = Arc::new(UsbVsockHost {
            scope: fasync::Scope::new(),
            inner: Mutex::new(UsbVsockHostInner {
                conns: HashMap::new(),
                port_states: HashMap::new(),
            }),
            next_cid: AtomicU32::new(3),
            event_sender,
            port_close_sender,
        });
        let weak_self = Arc::downgrade(&ret);
        ret.scope.spawn(Self::port_reaper(weak_self, close_ports));
        ret
    }

    /// Add a new test connection to this host.
    pub fn add_connection_for_test(
        self: &Arc<Self>,
        connection: Arc<usb_vsock::Connection<Vec<u8>, S>>,
        incoming_requests: mpsc::Receiver<usb_vsock::ConnectionRequest>,
        serial: Option<String>,
    ) -> u32 {
        let cid = self.next_cid.fetch_add(1, Ordering::Relaxed);
        let success = self
            .inner
            .lock()
            .unwrap()
            .conns
            .insert(cid, ConnectionState { connection, serial: serial.clone() })
            .is_none();
        assert!(success);
        self.add_incoming_request_handler(cid, incoming_requests);
        let mut sender = self.event_sender.clone();
        self.scope.spawn(async move {
            let _ = sender.send(UsbVsockHostEvent::AddedCid { cid, serial }).await;
        });
        cid
    }
}

/// Collection of values related to a UsbVsockHost that has been set up for testing.
pub struct TestHost<S: AsyncRead + AsyncWrite + Send + 'static> {
    pub host: Arc<UsbVsockHost<S>>,
    pub event_receiver: mpsc::Receiver<UsbVsockHostEvent>,
}

/// Collection of values related to a test connection.
pub struct TestConnection<S: AsyncRead + AsyncWrite + Send + 'static> {
    pub cid: u32,
    pub connection: Arc<usb_vsock::Connection<Vec<u8>, S>>,
    pub serial: String,
    pub incoming_requests: mpsc::Receiver<usb_vsock::ConnectionRequest>,
    pub abort_transfer: (AbortHandle, AbortHandle),
    pub scope: fasync::Scope,
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> TestConnection<S> {
    /// Creates a new host with one connected CID inside of it, and also a raw
    /// usb_vsock connection which is the other end of that connection
    /// (representing the target perspective).
    pub fn new() -> (TestHost<S>, TestConnection<S>) {
        let (a_incoming_requests_tx, a_incoming_requests) = mpsc::channel(1);
        let a = Arc::new(usb_vsock::Connection::new(
            ProtocolVersion::LATEST,
            None,
            a_incoming_requests_tx,
        ));

        let (b_incoming_requests_tx, b_incoming_requests) = mpsc::channel(1);
        let b = Arc::new(usb_vsock::Connection::new(
            ProtocolVersion::LATEST,
            None,
            b_incoming_requests_tx,
        ));

        let scope = fasync::Scope::new();
        let (abort_a, abort_a_reg) = AbortHandle::new_pair();
        let (abort_b, abort_b_reg) = AbortHandle::new_pair();
        for (from, to, abort_reg) in [
            (Arc::clone(&a), Arc::clone(&b), abort_a_reg),
            (Arc::clone(&b), Arc::clone(&a), abort_b_reg),
        ] {
            scope.spawn(
                Abortable::new(
                    async move {
                        let mut builder = UsbPacketBuilder::new(vec![0u8; DEFAULT_MTU]);
                        while let Ok(got) = from.fill_usb_packet(builder).await {
                            builder = got;
                            let packets =
                                VsockPacketIterator::new(builder.take_usb_packet().unwrap());
                            for packet in packets {
                                to.handle_vsock_packet(packet.unwrap()).await.unwrap();
                            }
                        }
                    },
                    abort_reg,
                )
                .map(std::mem::drop),
            );
        }

        let serial = format!("{:x}", rand::random::<u64>());
        let (event_sender, event_receiver) = mpsc::channel(1);
        let host = UsbVsockHost::new_for_test(event_sender);
        let cid = host.add_connection_for_test(a, a_incoming_requests, Some(serial.clone()));

        (
            TestHost { host, event_receiver },
            TestConnection {
                cid,
                connection: b,
                serial,
                incoming_requests: b_incoming_requests,
                abort_transfer: (abort_a, abort_b),
                scope,
            },
        )
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use futures::{AsyncReadExt, AsyncWriteExt};

    #[fuchsia::test]
    async fn test_connect() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid,
                connection,
                serial: _,
                mut incoming_requests,
                abort_transfer: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let (mut a, other_end) = usb_vsock::MpscTransport::pair();
        let connect_task = {
            let host = Arc::clone(&host);
            fasync::Task::spawn(async move {
                host.connect(cid.try_into().unwrap(), 1234, other_end).await
            })
        };

        let incoming = incoming_requests.next().await.unwrap();

        let addr = incoming.address();

        assert_eq!(cid, addr.device_cid);
        assert_eq!(CID_HOST, addr.host_cid);
        assert_eq!(1234, addr.device_port);

        let (mut b, other_end) = usb_vsock::MpscTransport::pair();
        let _state = connection.accept(incoming, other_end).await.unwrap();
        connect_task.await.unwrap();

        const TEST_STR_1: &[u8] = b"Y'all seem disenchanted with my whimsical diversions.";
        const TEST_STR_2: &[u8] = b"Why were we programmed to get bored anyway?";

        a.write_all(TEST_STR_1).await.unwrap();
        b.write_all(TEST_STR_2).await.unwrap();

        let mut buf = vec![0u8; TEST_STR_2.len()];
        a.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, TEST_STR_2);

        let mut buf = vec![0u8; TEST_STR_1.len()];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, TEST_STR_1);

        std::mem::drop(b);
        let Err(e) = a.read_exact(&mut buf).await else { panic!() };

        assert_eq!(std::io::ErrorKind::UnexpectedEof, e.kind());
    }

    #[fuchsia::test]
    async fn test_listen() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid,
                connection,
                serial: _,
                incoming_requests: _,
                abort_transfer: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let connection = Arc::new(connection);

        for port_offset in 0..2 {
            let (mut a, other_end) = usb_vsock::MpscTransport::pair();
            let mut listener = host.listen(1234).unwrap();
            let connection_clone = Arc::clone(&connection);
            let connect_task = fasync::Task::spawn(async move {
                connection_clone
                    .connect(
                        usb_vsock::Address {
                            device_cid: cid,
                            host_cid: 2,
                            device_port: 16384 + port_offset,
                            host_port: 1234,
                        },
                        other_end,
                    )
                    .await
            });

            let (mut b, other_end) = usb_vsock::MpscTransport::pair();
            let _state = listener.next().await.unwrap().accept(other_end).await.unwrap();
            let _remote_state = connect_task.await.unwrap();

            const TEST_STR_1: &[u8] = b"Y'all seem disenchanted with my whimsical diversions.";
            const TEST_STR_2: &[u8] = b"Why were we programmed to get bored anyway?";

            a.write_all(TEST_STR_1).await.unwrap();
            b.write_all(TEST_STR_2).await.unwrap();

            let mut buf = vec![0u8; TEST_STR_2.len()];
            a.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, TEST_STR_2);

            let mut buf = vec![0u8; TEST_STR_1.len()];
            b.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, TEST_STR_1);
        }
    }

    #[fuchsia::test]
    async fn test_connect_bad_cid() {
        let (event_sender, _unused) = mpsc::channel(1);
        let host = UsbVsockHost::new_for_test(event_sender);
        let (sock, _) = usb_vsock::MpscTransport::pair();
        let Err(ConnectError::NotFound(got_cid)) =
            host.connect(3.try_into().unwrap(), 1234, sock).await
        else {
            panic!()
        };

        assert_eq!(3, got_cid);
    }

    #[fuchsia::test]
    async fn test_connect_bad_port() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid,
                connection: _c,
                serial: _,
                incoming_requests: _,
                abort_transfer: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();
        let (sock, _) = usb_vsock::MpscTransport::pair();
        let Err(ConnectError::PortOutOfRange) =
            host.connect(cid.try_into().unwrap(), u32::MAX, sock).await
        else {
            panic!()
        };
    }

    #[fuchsia::test]
    async fn test_connect_rejection() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid,
                connection,
                serial: _,
                abort_transfer: _,
                mut incoming_requests,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();
        let (sock, _) = usb_vsock::MpscTransport::pair();
        let connect_task = {
            let host = Arc::clone(&host);
            fasync::Task::spawn(
                async move { host.connect(cid.try_into().unwrap(), 1234, sock).await },
            )
        };

        let req = incoming_requests.next().await.unwrap();
        connection.reject(req).await.unwrap();

        let Err(ConnectError::Failed(_)) = connect_task.await else {
            panic!();
        };
    }

    #[fuchsia::test]
    async fn test_refuse_connection() {
        let (
            TestHost { host: _host, event_receiver: _ },
            TestConnection {
                cid,
                connection,
                serial: _,
                abort_transfer: _,
                incoming_requests: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();
        let (socket, _) = usb_vsock::MpscTransport::pair();
        let Err(_) = connection
            .connect(
                usb_vsock::Address {
                    device_cid: cid,
                    host_cid: 2,
                    device_port: 1234,
                    host_port: 1234,
                },
                socket,
            )
            .await
        else {
            panic!();
        };
    }

    #[fuchsia::test]
    async fn test_reject_weird_cid() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid,
                connection,
                serial: _,
                abort_transfer: _,
                incoming_requests: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let (socket, _) = usb_vsock::MpscTransport::pair();
        let _listener = host.listen(1234).unwrap();
        let Err(_) = connection
            .connect(
                usb_vsock::Address {
                    device_cid: cid,
                    host_cid: 60,
                    device_port: 16384,
                    host_port: 1234,
                },
                socket,
            )
            .await
        else {
            panic!();
        };
    }

    #[fuchsia::test]
    async fn test_reject_from_weird_cid() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid: _,
                connection,
                serial: _,
                abort_transfer: _,
                incoming_requests: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let (socket, _) = usb_vsock::MpscTransport::pair();
        let _listener = host.listen(1234).unwrap();
        let Err(_) = connection
            .connect(
                usb_vsock::Address {
                    device_cid: 60,
                    host_cid: 2,
                    device_port: 16384,
                    host_port: 1234,
                },
                socket,
            )
            .await
        else {
            panic!();
        };
    }

    #[allow(clippy::unused_async)]
    #[fuchsia::test]
    async fn test_double_listen() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid: _,
                connection: _connection,
                serial: _,
                abort_transfer: _,
                incoming_requests: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let _listener = host.listen(1234).unwrap();
        let Err(ListenError::PortInUse(port)) = host.listen(1234) else {
            panic!();
        };
        assert_eq!(1234, port);
    }

    #[fuchsia::test]
    async fn test_connect_then_listen() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid,
                connection,
                serial: _,
                abort_transfer: _,
                mut incoming_requests,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let (socket, _a) = usb_vsock::MpscTransport::pair();
        let connect_host = Arc::clone(&host);
        let connect_task = fasync::Task::spawn(async move {
            connect_host.connect(cid.try_into().unwrap(), 1234, socket).await
        });

        let request = incoming_requests.next().await.unwrap();
        let usb_vsock::Address { device_cid: _, host_cid: _, device_port: _, host_port } =
            *request.address();

        let (socket, b) = usb_vsock::MpscTransport::pair();
        let _remote_state = connection.accept(request, socket).await.unwrap();
        connect_task.await.unwrap();
        let Err(ListenError::PortInUse(port)) = host.listen(host_port) else {
            panic!();
        };
        assert_eq!(host_port, port);
        std::mem::drop(b);
        loop {
            // Ports are reaped in the background, so we need to give the
            // executor a little time to do it.
            fasync::Timer::new(std::time::Duration::from_millis(100)).await;
            if host.listen(host_port).is_ok() {
                return;
            }
        }
    }

    #[fuchsia::test]
    async fn test_connect_then_drop_cid() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid,
                connection,
                serial: _,
                abort_transfer: (abort_a, abort_b),
                mut incoming_requests,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let (mut a, other_end) = usb_vsock::MpscTransport::pair();
        let connect_task = {
            let host = Arc::clone(&host);
            fasync::Task::spawn(async move {
                host.connect(cid.try_into().unwrap(), 1234, other_end).await
            })
        };

        let incoming = incoming_requests.next().await.unwrap();

        let addr = incoming.address();

        assert_eq!(cid, addr.device_cid);
        assert_eq!(2, addr.host_cid);
        assert_eq!(1234, addr.device_port);

        let (mut b, other_end) = usb_vsock::MpscTransport::pair();
        let _state = connection.accept(incoming, other_end).await.unwrap();
        connect_task.await.unwrap();
        std::mem::drop(connection);

        const TEST_STR_1: &[u8] = b"Y'all seem disenchanted with my whimsical diversions.";

        a.write_all(TEST_STR_1).await.unwrap();

        let mut buf = vec![0u8; TEST_STR_1.len()];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, TEST_STR_1);

        host.remove_device(cid);
        abort_a.abort();
        abort_b.abort();

        let Err(e) = b.read_exact(&mut buf).await else {
            panic!();
        };

        assert_eq!(std::io::ErrorKind::UnexpectedEof, e.kind());

        let Err(e) = a.read_exact(&mut buf).await else {
            panic!();
        };

        assert_eq!(std::io::ErrorKind::UnexpectedEof, e.kind());

        let (_unused, other_end) = usb_vsock::MpscTransport::pair();
        let Err(ConnectError::NotFound(got_cid)) =
            host.connect(cid.try_into().unwrap(), 1234, other_end).await
        else {
            panic!();
        };

        assert_eq!(cid, got_cid);
    }

    #[allow(clippy::unused_async)]
    #[fuchsia::test]
    async fn test_listen_drop_listen() {
        let (
            TestHost { host, event_receiver: _ },
            TestConnection {
                cid: _,
                connection: _connection,
                serial: _,
                abort_transfer: _,
                incoming_requests: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let listener = host.listen(1234).unwrap();
        std::mem::drop(listener);
        let _listener = host.listen(1234).unwrap();
    }

    #[fuchsia::test]
    async fn test_events() {
        let (
            TestHost { host, mut event_receiver },
            TestConnection {
                cid,
                connection: _connection,
                serial,
                abort_transfer: _,
                incoming_requests: _,
                scope: _scope,
            },
        ) = TestConnection::<usb_vsock::MpscTransport>::new();

        let Some(UsbVsockHostEvent::AddedCid { cid: got_cid, serial: got_serial }) =
            event_receiver.next().await
        else {
            panic!();
        };

        assert_eq!(cid, got_cid);
        assert_eq!(Some(serial), got_serial);

        host.remove_device(cid);

        let Some(UsbVsockHostEvent::RemovedCid(got_cid)) = event_receiver.next().await else {
            panic!();
        };

        assert_eq!(cid, got_cid);
    }

    async fn test_loopback_for_cid(cid: u32) {
        const TEST_PORT: u32 = 202;
        let (event_sender, _receiver) = mpsc::channel(0);
        let host = UsbVsockHost::<usb_vsock::MpscTransport>::new_for_test(event_sender);

        let mut incoming_requests = host.listen(TEST_PORT).unwrap();
        let (a, other_end) = usb_vsock::MpscTransport::pair();

        let connect_task = {
            let host = Arc::clone(&host);
            fasync::Task::spawn(async move {
                host.connect(cid.try_into().unwrap(), TEST_PORT, other_end).await
            })
        };

        let incoming = incoming_requests.next().await.unwrap();

        let addr = incoming.address();

        assert_eq!(cid, addr.device_cid);
        assert_eq!(CID_HOST, addr.host_cid);
        assert_eq!(TEST_PORT, addr.device_port);

        let (b, other_end) = usb_vsock::MpscTransport::pair();
        incoming.accept(other_end).await.unwrap();
        connect_task.await.unwrap();

        let a_fut = async move {
            let mut a = a;

            a.write_all(b"Punch me in the throat.").await.unwrap();

            let mut buf = [0u8; 4];

            a.read_exact(&mut buf).await.unwrap();
            assert_eq!(b"Why?", &buf);

            a.write_all(b"'Cuz we're friends.").await.unwrap();
        };

        let b_fut = async move {
            let mut b = b;

            let mut buf = [0u8; 23];

            b.read_exact(&mut buf).await.unwrap();
            assert_eq!(b"Punch me in the throat.", &buf);

            b.write_all(b"Why?").await.unwrap();
        };

        futures::future::join(a_fut, b_fut).await;
    }

    #[fuchsia::test]
    async fn test_loopback() {
        test_loopback_for_cid(CID_LOOPBACK).await;
    }

    #[fuchsia::test]
    async fn test_host_cid_loopback() {
        test_loopback_for_cid(CID_HOST).await;
    }

    #[fuchsia::test]
    async fn test_sync_packet_generation() {
        let magic = SyncMagic::v2(NonZero::new(0xabcdef01).unwrap());
        let raw = sync_packet(magic);
        let mut it = VsockPacketIterator::new(&raw);
        let packet = it.next().unwrap().unwrap();
        assert_eq!(packet.header.packet_type, PacketType::Sync);
        assert_eq!(packet.header.host_cid.get(), CID_HOST);
        assert_eq!(packet.header.device_cid.get(), CID_ANY);
        assert_eq!(packet.payload, b"vsock:2:abcdef01");
        assert_eq!(SyncMagic::from_magic(packet.payload), Some(magic));
    }

    #[fuchsia::test]
    async fn test_sync_ack_packet_downgrade() {
        let ack_v2 = sync_ack_packet(42, SyncMagic::v2(NonZero::new(0x1234).unwrap()));
        let mut it = VsockPacketIterator::new(&ack_v2);
        let packet = it.next().unwrap().unwrap();
        assert_eq!(packet.header.packet_type, PacketType::Sync);
        assert_eq!(packet.header.device_cid.get(), 42);
        assert_eq!(packet.payload, b"vsock:2:1234");

        let ack_v1 = sync_ack_packet(42, SyncMagic::v1());
        let mut it = VsockPacketIterator::new(&ack_v1);
        let packet = it.next().unwrap().unwrap();
        assert_eq!(packet.header.packet_type, PacketType::Sync);
        assert_eq!(packet.header.device_cid.get(), 42);
        assert_eq!(packet.payload, b"vsock:1");
    }

    struct MockSyncTransport {
        tx: mpsc::UnboundedSender<Vec<u8>>,
        rx: futures::lock::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    }

    impl SyncTransport for MockSyncTransport {
        async fn write_sync(&self, data: &[u8]) -> Result<(), usb_rs::Error> {
            self.tx.unbounded_send(data.to_vec()).unwrap();
            Ok(())
        }

        async fn read_sync(&self, buf: &mut [u8]) -> Result<usize, usb_rs::Error> {
            let data = self.rx.lock().await.next().await.unwrap();
            buf[..data.len()].copy_from_slice(&data);
            Ok(data.len())
        }
    }

    fn target_sync_reply(cid: u32, payload: &[u8]) -> Vec<u8> {
        let header = &mut Header::new(PacketType::Sync);
        header.payload_len = (payload.len() as u32).into();
        header.host_cid = CID_HOST.into();
        header.device_cid = cid.into();
        let packet = Packet { header, payload };
        let mut out = vec![0; header.packet_size()];
        packet.write_to_unchecked(&mut out);
        out
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_reset_and_downgrade_from_v9999() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            // 1. Receive fake v9999 sync from host.
            let first = host_to_target_rx.next().await.unwrap();
            let pkt = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            assert_eq!(pkt.header.packet_type, PacketType::Sync);
            assert_eq!(pkt.payload, b"vsock:9999:12345678");

            // 2. Target doesn't recognize v9999; send reset sync for V2 (nonce 0).
            target_to_host_tx
                .unbounded_send(target_sync_reply(3, &SyncMagic::v2_reset().magic()))
                .unwrap();

            // 3. Host should reset and send a fresh V2 sync with a non-zero nonce.
            let second = host_to_target_rx.next().await.unwrap();
            let pkt2 = VsockPacketIterator::new(&second).next().unwrap().unwrap();
            assert_eq!(pkt2.header.packet_type, PacketType::Sync);
            let magic2 = SyncMagic::from_magic(pkt2.payload).unwrap();
            assert_eq!(magic2.version(), ProtocolVersion::V2);
            assert!(magic2.nonce().is_some());
            assert!(!magic2.is_reset());

            // 4. Target echoes the new V2 magic back.
            target_to_host_tx.unbounded_send(target_sync_reply(3, pkt2.payload)).unwrap();
            magic2
        });

        let dummy_magic = SyncMagic::v2(random_nonce());
        let info = wait_for_magic_inner(
            "test",
            &transport,
            &sync_packet_raw(b"vsock:9999:12345678"),
            dummy_magic,
        )
        .await
        .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V2);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.requested_cid, 3);
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_reset_at_v2() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            let first = host_to_target_rx.next().await.unwrap();
            let pkt1 = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            let magic1 = SyncMagic::from_magic(pkt1.payload).unwrap();
            assert_eq!(magic1.version(), ProtocolVersion::V2);
            assert!(magic1.nonce().is_some());

            // Target sends a reset sync (nonce 0).
            target_to_host_tx
                .unbounded_send(target_sync_reply(3, &SyncMagic::v2_reset().magic()))
                .unwrap();

            // Host must reset and send a fresh non-zero nonce.
            let second = host_to_target_rx.next().await.unwrap();
            let pkt2 = VsockPacketIterator::new(&second).next().unwrap().unwrap();
            let magic2 = SyncMagic::from_magic(pkt2.payload).unwrap();
            assert_eq!(magic2.version(), ProtocolVersion::V2);
            assert!(magic2.nonce().is_some());
            assert!(!magic2.is_reset());

            target_to_host_tx.unbounded_send(target_sync_reply(3, pkt2.payload)).unwrap();
            magic2
        });

        let initial_magic = SyncMagic::v2(random_nonce());
        let info =
            wait_for_magic_inner("test", &transport, &sync_packet(initial_magic), initial_magic)
                .await
                .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V2);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.requested_cid, 3);
        assert_eq!(info.mtu, DEFAULT_MTU);
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_v3_mtu_negotiation() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            let first = host_to_target_rx.next().await.unwrap();
            let pkt = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            let host_magic = SyncMagic::from_magic(pkt.payload).unwrap();
            assert_eq!(host_magic.version(), ProtocolVersion::V3);
            assert_eq!(host_magic.mtu(), HOST_MAX_MTU);

            // Target caps MTU to 32768 and preserves the host's nonce.
            let (_, reply_magic) = host_magic.negotiate(ProtocolVersion::V3, 32768).unwrap();
            target_to_host_tx.unbounded_send(target_sync_reply(7, &reply_magic.magic())).unwrap();
            reply_magic
        });

        let initial_magic = SyncMagic::latest(random_nonce(), HOST_MAX_MTU as u32);
        let info =
            wait_for_magic_inner("test", &transport, &sync_packet(initial_magic), initial_magic)
                .await
                .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V3);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.requested_cid, 7);
        assert_eq!(info.mtu, 32768);
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_v3_downgrade_to_v2_via_reset() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            // 1. Legacy V2 target receives V3 magic and does not recognize it.
            let first = host_to_target_rx.next().await.unwrap();
            let pkt1 = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            let magic1 = SyncMagic::from_magic(pkt1.payload).unwrap();
            assert_eq!(magic1.version(), ProtocolVersion::V3);

            // 2. Legacy V2 target replies with V2 reset (`vsock:2:0`).
            target_to_host_tx
                .unbounded_send(target_sync_reply(3, &SyncMagic::v2_reset().magic()))
                .unwrap();

            // 3. Host downgrades to V2 with a fresh non-zero nonce.
            let second = host_to_target_rx.next().await.unwrap();
            let pkt2 = VsockPacketIterator::new(&second).next().unwrap().unwrap();
            let magic2 = SyncMagic::from_magic(pkt2.payload).unwrap();
            assert_eq!(magic2.version(), ProtocolVersion::V2);
            assert!(magic2.nonce().is_some());
            assert!(!magic2.is_reset());

            // A stale pre-reset V3 reply carrying the original nonce must be ignored.
            let stale_v3_reply = SyncMagic::v3(magic1.nonce().unwrap(), 32768);
            target_to_host_tx
                .unbounded_send(target_sync_reply(3, &stale_v3_reply.magic()))
                .unwrap();

            target_to_host_tx.unbounded_send(target_sync_reply(3, pkt2.payload)).unwrap();
            magic2
        });

        let initial_magic = SyncMagic::latest(random_nonce(), HOST_MAX_MTU as u32);
        let info =
            wait_for_magic_inner("test", &transport, &sync_packet(initial_magic), initial_magic)
                .await
                .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V2);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.requested_cid, 3);
        assert_eq!(info.mtu, DEFAULT_MTU);
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_v3_ignores_oversized_target_mtu() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            let first = host_to_target_rx.next().await.unwrap();
            let pkt = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            let host_magic = SyncMagic::from_magic(pkt.payload).unwrap();
            let nonce = host_magic.nonce().unwrap();

            // First send an oversized MTU reply (exceeding host's 16384 limit); host must ignore it.
            let bad_reply = SyncMagic::v3(nonce, 65536);
            target_to_host_tx.unbounded_send(target_sync_reply(3, &bad_reply.magic())).unwrap();

            // Then send a valid MTU reply within host's limit.
            let good_reply = SyncMagic::v3(nonce, 8192);
            target_to_host_tx.unbounded_send(target_sync_reply(3, &good_reply.magic())).unwrap();
            good_reply
        });

        let initial_magic = SyncMagic::v3(random_nonce(), 16384);
        let info =
            wait_for_magic_inner("test", &transport, &sync_packet(initial_magic), initial_magic)
                .await
                .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V3);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.mtu, 8192);
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_reset_at_v3() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            let first = host_to_target_rx.next().await.unwrap();
            let pkt1 = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            let magic1 = SyncMagic::from_magic(pkt1.payload).unwrap();
            assert_eq!(magic1.version(), ProtocolVersion::V3);

            // Target sends V3 reset (`vsock:3:0`).
            target_to_host_tx
                .unbounded_send(target_sync_reply(3, &SyncMagic::v3_reset().magic()))
                .unwrap();

            // Host must retry with a fresh V3 nonce and HOST_MAX_MTU.
            let second = host_to_target_rx.next().await.unwrap();
            let pkt2 = VsockPacketIterator::new(&second).next().unwrap().unwrap();
            let magic2 = SyncMagic::from_magic(pkt2.payload).unwrap();
            assert_eq!(magic2.version(), ProtocolVersion::V3);
            assert!(magic2.nonce().is_some());
            assert_eq!(magic2.mtu(), HOST_MAX_MTU);

            let (_, reply) = magic2.negotiate(ProtocolVersion::V3, 16384).unwrap();
            target_to_host_tx.unbounded_send(target_sync_reply(3, &reply.magic())).unwrap();
            reply
        });

        let initial_magic = SyncMagic::latest(random_nonce(), HOST_MAX_MTU as u32);
        let info =
            wait_for_magic_inner("test", &transport, &sync_packet(initial_magic), initial_magic)
                .await
                .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V3);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.mtu, 16384);
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_v3_downgrade_to_v2_without_reset() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            let first = host_to_target_rx.next().await.unwrap();
            let pkt = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            let host_magic = SyncMagic::from_magic(pkt.payload).unwrap();
            assert_eq!(host_magic.version(), ProtocolVersion::V3);
            let nonce = host_magic.nonce().unwrap();

            // Target directly replies with V2 using the same nonce (no reset round-trip).
            let reply_magic = SyncMagic::v2(nonce);
            target_to_host_tx.unbounded_send(target_sync_reply(5, &reply_magic.magic())).unwrap();
            reply_magic
        });

        let initial_magic = SyncMagic::latest(random_nonce(), HOST_MAX_MTU as u32);
        let info =
            wait_for_magic_inner("test", &transport, &sync_packet(initial_magic), initial_magic)
                .await
                .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V2);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.requested_cid, 5);
        assert_eq!(info.mtu, DEFAULT_MTU);
    }

    #[fuchsia::test]
    async fn test_wait_for_magic_v3_ignores_stale_pre_reset_reply() {
        let (host_to_target_tx, mut host_to_target_rx) = mpsc::unbounded();
        let (target_to_host_tx, target_to_host_rx) = mpsc::unbounded();
        let transport = MockSyncTransport {
            tx: host_to_target_tx,
            rx: futures::lock::Mutex::new(target_to_host_rx),
        };

        let target_task = fasync::Task::spawn(async move {
            // Queue a stale 32 KiB transfer from a prior session to verify it drains in one read.
            target_to_host_tx.unbounded_send(vec![0u8; 32768]).unwrap();

            let first = host_to_target_rx.next().await.unwrap();
            let pkt1 = VsockPacketIterator::new(&first).next().unwrap().unwrap();
            let magic1 = SyncMagic::from_magic(pkt1.payload).unwrap();
            let nonce1 = magic1.nonce().unwrap();

            // Target requests a V3 reset, then a stale reply carrying nonce1 arrives before the
            // reply for nonce2.
            target_to_host_tx
                .unbounded_send(target_sync_reply(3, &SyncMagic::v3_reset().magic()))
                .unwrap();

            let second = host_to_target_rx.next().await.unwrap();
            let pkt2 = VsockPacketIterator::new(&second).next().unwrap().unwrap();
            let magic2 = SyncMagic::from_magic(pkt2.payload).unwrap();
            let nonce2 = magic2.nonce().unwrap();

            let stale_reply = SyncMagic::v3(nonce1, 32768);
            if nonce1 != nonce2 {
                target_to_host_tx
                    .unbounded_send(target_sync_reply(3, &stale_reply.magic()))
                    .unwrap();
            }

            let fresh_reply = SyncMagic::v3(nonce2, 16384);
            target_to_host_tx.unbounded_send(target_sync_reply(7, &fresh_reply.magic())).unwrap();
            fresh_reply
        });

        let initial_magic = SyncMagic::latest(random_nonce(), HOST_MAX_MTU as u32);
        let info =
            wait_for_magic_inner("test", &transport, &sync_packet(initial_magic), initial_magic)
                .await
                .unwrap();
        let expected_magic = target_task.await;
        assert_eq!(info.protocol_version, ProtocolVersion::V3);
        assert_eq!(info.sync_magic, expected_magic);
        assert_eq!(info.requested_cid, 7);
        assert_eq!(info.mtu, 16384);
    }

    #[fuchsia::test]
    fn test_tx_zero_packet() {
        assert_eq!(
            tx_zero_packet(ProtocolVersion::V3, 32768, 32768),
            usb_rs::ZeroPacket::DoNotSend
        );
        assert_eq!(tx_zero_packet(ProtocolVersion::V3, 32768, 512), usb_rs::ZeroPacket::Send);
        assert_eq!(
            tx_zero_packet(ProtocolVersion::V3, HOST_MAX_MTU, HOST_MAX_MTU),
            usb_rs::ZeroPacket::Send
        );
        assert_eq!(
            tx_zero_packet(ProtocolVersion::V2, DEFAULT_MTU, DEFAULT_MTU),
            usb_rs::ZeroPacket::Send
        );
    }

    #[fuchsia::test]
    fn test_scan_retry_backoff_and_recovery() {
        let mut retry = ScanRetry::new("/dev/bus/usb/003/020".to_string(), 1u64);
        let enoent = usb_rs::Error::IOError(std::io::Error::from(std::io::ErrorKind::NotFound));

        assert!(retry.should_attempt_scan(Some(1)));
        assert_eq!(
            retry.next_retry_delay(&enoent, Some(1)),
            Some(std::time::Duration::from_millis(500)),
        );
        assert_eq!(
            retry.next_retry_delay(&enoent, Some(1)),
            Some(std::time::Duration::from_secs(1))
        );
        assert_eq!(
            retry.next_retry_delay(&enoent, Some(1)),
            Some(std::time::Duration::from_secs(2))
        );
        assert_eq!(
            retry.next_retry_delay(&usb_rs::Error::InterfaceNotFound, Some(1)),
            Some(std::time::Duration::from_secs(2)),
        );
        retry.record_success();
    }

    #[fuchsia::test]
    fn test_scan_retry_stops_on_missing_changed_or_fatal_error() {
        let mut retry = ScanRetry::new("/dev/bus/usb/003/020".to_string(), 1u64);
        let enoent = usb_rs::Error::IOError(std::io::Error::from(std::io::ErrorKind::NotFound));
        let eacces =
            usb_rs::Error::IOError(std::io::Error::from(std::io::ErrorKind::PermissionDenied));

        assert!(!retry.should_attempt_scan(None));
        assert!(!retry.should_attempt_scan(Some(2)));
        assert_eq!(retry.next_retry_delay(&enoent, None), None);
        assert_eq!(retry.next_retry_delay(&enoent, Some(2)), None);
        assert_eq!(retry.next_retry_delay(&eacces, Some(1)), None);
    }
}
