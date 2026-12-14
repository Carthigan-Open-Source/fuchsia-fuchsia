// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! L3 frame transport abstraction and pipelined `fuchsia.net.tun` FDomain
//! transport implementation.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use fdomain_fuchsia_hardware_network as fhw_net;
use fdomain_fuchsia_net_tun as ftun;
use futures::StreamExt as _;
use futures::stream::{FuturesOrdered, FuturesUnordered};
use log::{debug, warn};
use thiserror::Error;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

/// Maximum number of concurrent in-flight `Device::ReadFrame` calls maintained
/// to hide FDomain transport round-trip latency.
///
/// `network-tun` tracks pending reads and writes in independent queues each
/// capped at `fuchsia.net.tun::MAX_PENDING_OPERATIONS`, so pipelining up to
/// that limit maximizes link utilization without hitting `ZX_ERR_NO_RESOURCES`.
const RX_PIPELINE_DEPTH: usize = ftun::MAX_PENDING_OPERATIONS as usize;

/// Maximum number of concurrent in-flight `Device::WriteFrame` calls maintained
/// for TX pipelining.
const TX_PIPELINE_DEPTH: usize = ftun::MAX_PENDING_OPERATIONS as usize;

/// Bounded RX channel capacity between the pipelined FIDL reader task and host
/// `netstack3-core`.
const RX_CHANNEL_CAPACITY: usize = 64;

/// Bounded TX channel capacity between host `netstack3-core` and the pipelined
/// FIDL writer task.
const TX_CHANNEL_CAPACITY: usize = 64;

/// Maximum L3 frame payload length accepted by `fuchsia.net.tun/Device.WriteFrame`.
const MAX_FRAME_LEN: usize = ftun::MAX_MTU as usize;

/// IP version of an L3 frame carried across [`FrameTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IpVersion {
    V4,
    V6,
}

/// An L3 IPv4 or IPv6 packet exchanged between host and target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpFrame {
    pub version: IpVersion,
    pub bytes: Vec<u8>,
}

/// Errors returned by [`FrameTransport`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    #[error("frame transport closed")]
    Closed,
    #[error("TUN FIDL call failed: {0}")]
    Fidl(String),
    #[error("TUN device returned zx status {0}")]
    DeviceStatus(i32),
    #[error("unsupported frame type received from TUN device")]
    UnsupportedFrameType,
    #[error("invalid L3 frame length {len} (expected 1..={max})")]
    InvalidFrameLength { len: usize, max: usize },
}

/// Async transport carrying L3 IPv4/IPv6 frames between host `netstack3-core`
/// and the target device.
pub trait FrameTransport: Send + Sync {
    /// Reads the next outbound L3 frame sent by the target.
    fn read_frame(&self) -> impl Future<Output = Result<IpFrame, TransportError>> + Send;

    /// Writes an inbound L3 frame toward the target, waiting for queue capacity.
    fn write_frame(
        &self,
        frame: IpFrame,
    ) -> impl Future<Output = Result<(), TransportError>> + Send;
}

/// [`FrameTransport`] backed by pipelined `fuchsia.net.tun/Device`
/// `ReadFrame`/`WriteFrame` RPCs over FDomain.
#[derive(Debug)]
pub struct TunFidlTransport {
    rx_receiver: Mutex<mpsc::Receiver<Result<IpFrame, TransportError>>>,
    tx_sender: mpsc::Sender<IpFrame>,
    tx_error: Arc<OnceLock<TransportError>>,
    rx_task: JoinHandle<()>,
    tx_task: JoinHandle<()>,
}

impl TunFidlTransport {
    /// Spawns pipelined RX and TX pumps driving `device` on `port_id`.
    ///
    /// # Preconditions
    ///
    /// * `device` must be created with `DeviceConfig { blocking: Some(true), .. }`
    ///   (the `fuchsia.net.tun` default is `false`, which causes `ReadFrame` /
    ///   `WriteFrame` to fail immediately with `ZX_ERR_SHOULD_WAIT`).
    /// * `device` is expected to serve a single tether port (`port_id`); any RX
    ///   frames received with a different port identifier are ignored.
    pub fn new(device: ftun::DeviceProxy, port_id: u8) -> Self {
        let (rx_sender, rx_receiver) = mpsc::channel(RX_CHANNEL_CAPACITY);
        let (tx_sender, tx_receiver) = mpsc::channel(TX_CHANNEL_CAPACITY);
        let tx_error = Arc::new(OnceLock::new());

        let rx_device = device.clone();
        let rx_task = tokio::spawn(run_rx_pipeline(rx_device, port_id, rx_sender));
        let tx_task =
            tokio::spawn(run_tx_pipeline(device, port_id, tx_receiver, Arc::clone(&tx_error)));

        Self { rx_receiver: Mutex::new(rx_receiver), tx_sender, tx_error, rx_task, tx_task }
    }
}

impl Drop for TunFidlTransport {
    fn drop(&mut self) {
        self.rx_task.abort();
        self.tx_task.abort();
    }
}

impl FrameTransport for TunFidlTransport {
    async fn read_frame(&self) -> Result<IpFrame, TransportError> {
        let mut rx = self.rx_receiver.lock().await;
        match rx.recv().await {
            Some(result) => result,
            None => Err(TransportError::Closed),
        }
    }

    async fn write_frame(&self, frame: IpFrame) -> Result<(), TransportError> {
        if frame.bytes.is_empty() || frame.bytes.len() > MAX_FRAME_LEN {
            return Err(TransportError::InvalidFrameLength {
                len: frame.bytes.len(),
                max: MAX_FRAME_LEN,
            });
        }
        if let Some(err) = self.tx_error.get() {
            return Err(err.clone());
        }
        if self.tx_sender.send(frame).await.is_err() {
            return Err(self.tx_error.get().cloned().unwrap_or(TransportError::Closed));
        }
        if let Some(err) = self.tx_error.get() {
            return Err(err.clone());
        }
        Ok(())
    }
}

async fn run_rx_pipeline(
    device: ftun::DeviceProxy,
    expected_port_id: u8,
    rx_sender: mpsc::Sender<Result<IpFrame, TransportError>>,
) {
    let mut in_flight = FuturesOrdered::new();
    for _ in 0..RX_PIPELINE_DEPTH {
        in_flight.push_back(device.read_frame());
    }

    while let Some(res) = in_flight.next().await {
        match res {
            Ok(Ok(frame)) => {
                let parsed = parse_tun_frame(frame, expected_port_id);
                match parsed {
                    Ok(ip_frame) => {
                        if rx_sender.send(Ok(ip_frame)).await.is_err() {
                            return;
                        }
                    }
                    Err(TransportError::UnsupportedFrameType) => {
                        debug!("ignoring non-IP or foreign-port frame from TUN device");
                    }
                    Err(err) => {
                        let _ = rx_sender.send(Err(err)).await;
                        return;
                    }
                }
                in_flight.push_back(device.read_frame());
            }
            Ok(Err(status)) => {
                let _ = rx_sender.send(Err(TransportError::DeviceStatus(status))).await;
                return;
            }
            Err(fidl_err) => {
                let _ = rx_sender.send(Err(TransportError::Fidl(fidl_err.to_string()))).await;
                return;
            }
        }
    }
}

async fn run_tx_pipeline(
    device: ftun::DeviceProxy,
    port_id: u8,
    mut tx_receiver: mpsc::Receiver<IpFrame>,
    tx_error: Arc<OnceLock<TransportError>>,
) {
    let mut in_flight = FuturesUnordered::new();
    let mut input_closed = false;

    loop {
        tokio::select! {
            Some(frame) = tx_receiver.recv(), if !input_closed && in_flight.len() < TX_PIPELINE_DEPTH => {
                let frame_type = match frame.version {
                    IpVersion::V4 => fhw_net::FrameType::Ipv4,
                    IpVersion::V6 => fhw_net::FrameType::Ipv6,
                };
                let tun_frame = ftun::Frame {
                    frame_type: Some(frame_type),
                    data: Some(frame.bytes),
                    port: Some(port_id),
                    ..Default::default()
                };
                in_flight.push(device.write_frame(&tun_frame));
            }
            res = in_flight.next(), if !in_flight.is_empty() => {
                match res {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(status))) => {
                        warn!("TUN WriteFrame returned zx status {status}; stopping TX pipeline");
                        let _ = tx_error.set(TransportError::DeviceStatus(status));
                        return;
                    }
                    Some(Err(fidl_err)) => {
                        debug!("TUN WriteFrame FIDL error: {fidl_err}");
                        let _ = tx_error.set(TransportError::Fidl(fidl_err.to_string()));
                        return;
                    }
                    None => {}
                }
            }
            else => {
                if input_closed && in_flight.is_empty() {
                    return;
                }
                input_closed = true;
            }
        }
    }
}

fn parse_tun_frame(frame: ftun::Frame, expected_port_id: u8) -> Result<IpFrame, TransportError> {
    if frame.port != Some(expected_port_id) {
        return Err(TransportError::UnsupportedFrameType);
    }
    let version = match frame.frame_type {
        Some(fhw_net::FrameType::Ipv4) => IpVersion::V4,
        Some(fhw_net::FrameType::Ipv6) => IpVersion::V6,
        _ => return Err(TransportError::UnsupportedFrameType),
    };
    let bytes = frame.data.unwrap_or_default();
    if bytes.is_empty() {
        return Err(TransportError::UnsupportedFrameType);
    }
    Ok(IpFrame { version, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use fuchsia_sync::Mutex as SyncMutex;
    use tokio::sync::Notify;

    const ZX_ERR_PEER_CLOSED: i32 = -24;
    const ZX_ERR_INVALID_ARGS: i32 = -10;
    const TEST_TIMEOUT: Duration = Duration::from_secs(2);

    #[fuchsia::test]
    async fn tun_transport_preserves_rx_fifo_order_skips_non_ip_and_writes_tx() {
        let client = fdomain_local::local_client_empty();
        let (device, mut stream) = client.create_proxy_and_stream::<ftun::DeviceMarker>();

        let rx_script = Arc::new(SyncMutex::new(VecDeque::from([
            Ok(ftun::Frame {
                frame_type: Some(fhw_net::FrameType::Ethernet),
                data: Some(vec![0xff; 14]),
                port: Some(3),
                ..Default::default()
            }),
            Ok(ftun::Frame {
                frame_type: Some(fhw_net::FrameType::Ipv4),
                data: Some(Vec::new()),
                port: Some(3),
                ..Default::default()
            }),
            // Foreign port ID must be skipped.
            Ok(ftun::Frame {
                frame_type: Some(fhw_net::FrameType::Ipv4),
                data: Some(vec![0x45, 7, 7, 7]),
                port: Some(1),
                ..Default::default()
            }),
            Ok(ftun::Frame {
                frame_type: Some(fhw_net::FrameType::Ipv4),
                data: Some(vec![0x45, 1, 2, 3]),
                port: Some(3),
                ..Default::default()
            }),
            Ok(ftun::Frame {
                frame_type: Some(fhw_net::FrameType::Ipv6),
                data: Some(vec![0x60, 4, 5, 6]),
                port: Some(3),
                ..Default::default()
            }),
            Err(ZX_ERR_PEER_CLOSED),
        ])));
        let written_frames = Arc::new(SyncMutex::new(Vec::<ftun::Frame>::new()));
        let written_clone = Arc::clone(&written_frames);
        let (tx_seen_tx, mut tx_seen_rx) = mpsc::channel::<()>(8);

        let server = tokio::spawn(async move {
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    ftun::DeviceRequest::ReadFrame { responder } => {
                        let next = rx_script.lock().pop_front();
                        match next {
                            Some(Ok(frame)) => {
                                let _ = responder.send(Ok(&frame));
                            }
                            Some(Err(status)) => {
                                let _ = responder.send(Err(status));
                            }
                            None => {
                                let _ = responder.send(Err(ZX_ERR_PEER_CLOSED));
                            }
                        }
                    }
                    ftun::DeviceRequest::WriteFrame { frame, responder } => {
                        written_clone.lock().push(frame);
                        let _ = responder.send(Ok(()));
                        let _ = tx_seen_tx.try_send(());
                    }
                    _ => {}
                }
            }
        });

        let transport = TunFidlTransport::new(device, 3);

        let first =
            tokio::time::timeout(TEST_TIMEOUT, transport.read_frame()).await.unwrap().unwrap();
        assert_eq!(first, IpFrame { version: IpVersion::V4, bytes: vec![0x45, 1, 2, 3] });

        let second =
            tokio::time::timeout(TEST_TIMEOUT, transport.read_frame()).await.unwrap().unwrap();
        assert_eq!(second, IpFrame { version: IpVersion::V6, bytes: vec![0x60, 4, 5, 6] });

        let err =
            tokio::time::timeout(TEST_TIMEOUT, transport.read_frame()).await.unwrap().unwrap_err();
        assert_eq!(err, TransportError::DeviceStatus(ZX_ERR_PEER_CLOSED));

        transport
            .write_frame(IpFrame { version: IpVersion::V4, bytes: vec![0x45, 9, 9] })
            .await
            .unwrap();
        transport
            .write_frame(IpFrame { version: IpVersion::V6, bytes: vec![0x60, 8, 8] })
            .await
            .unwrap();
        for _ in 0..2 {
            let _ = tokio::time::timeout(TEST_TIMEOUT, tx_seen_rx.recv()).await.unwrap();
        }
        let recorded = written_frames.lock();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].frame_type, Some(fhw_net::FrameType::Ipv4));
        assert_eq!(recorded[0].port, Some(3));
        assert_eq!(recorded[0].data.as_deref(), Some(&[0x45, 9, 9][..]));
        assert_eq!(recorded[1].frame_type, Some(fhw_net::FrameType::Ipv6));
        assert_eq!(recorded[1].port, Some(3));
        assert_eq!(recorded[1].data.as_deref(), Some(&[0x60, 8, 8][..]));
        drop(recorded);

        drop(transport);
        server.abort();
    }

    #[fuchsia::test]
    async fn tun_transport_replenishes_rx_pipeline_and_preserves_order_out_of_order() {
        const TOTAL_FRAMES: usize = RX_PIPELINE_DEPTH + 16;
        const BATCH_SIZE: usize = 8;

        let client = fdomain_local::local_client_empty();
        let (device, mut stream) = client.create_proxy_and_stream::<ftun::DeviceMarker>();

        let server = tokio::spawn(async move {
            let mut next_seq: usize = 0;
            let mut pending = Vec::new();
            while let Some(Ok(req)) = stream.next().await {
                if let ftun::DeviceRequest::ReadFrame { responder } = req {
                    if next_seq < TOTAL_FRAMES {
                        pending.push((next_seq, responder));
                        next_seq += 1;
                        if pending.len() == BATCH_SIZE || next_seq == TOTAL_FRAMES {
                            // Reply in reverse order within each batch to verify
                            // FuturesOrdered reassembles FIFO order across replenishment.
                            while let Some((seq, resp)) = pending.pop() {
                                let frame = ftun::Frame {
                                    frame_type: Some(fhw_net::FrameType::Ipv4),
                                    data: Some(vec![0x45, (seq >> 8) as u8, (seq & 0xff) as u8]),
                                    port: Some(0),
                                    ..Default::default()
                                };
                                let _ = resp.send(Ok(&frame));
                            }
                        }
                    } else {
                        let _ = responder.send(Err(ZX_ERR_PEER_CLOSED));
                    }
                }
            }
        });

        let transport = TunFidlTransport::new(device, 0);
        for seq in 0..TOTAL_FRAMES {
            let frame =
                tokio::time::timeout(TEST_TIMEOUT, transport.read_frame()).await.unwrap().unwrap();
            assert_eq!(
                frame,
                IpFrame {
                    version: IpVersion::V4,
                    bytes: vec![0x45, (seq >> 8) as u8, (seq & 0xff) as u8],
                }
            );
        }

        let err =
            tokio::time::timeout(TEST_TIMEOUT, transport.read_frame()).await.unwrap().unwrap_err();
        assert_eq!(err, TransportError::DeviceStatus(ZX_ERR_PEER_CLOSED));

        drop(transport);
        server.abort();
    }

    #[fuchsia::test]
    async fn tun_transport_validates_tx_frame_length_and_propagates_write_errors() {
        let client = fdomain_local::local_client_empty();
        let (device, mut stream) = client.create_proxy_and_stream::<ftun::DeviceMarker>();

        let write_count = Arc::new(AtomicUsize::new(0));
        let write_count_srv = Arc::clone(&write_count);
        let server = tokio::spawn(async move {
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    ftun::DeviceRequest::ReadFrame { responder } => {
                        let _ = responder.send(Err(ZX_ERR_PEER_CLOSED));
                    }
                    ftun::DeviceRequest::WriteFrame { responder, .. } => {
                        let idx = write_count_srv.fetch_add(1, Ordering::SeqCst);
                        if idx == 0 {
                            let _ = responder.send(Ok(()));
                        } else {
                            let _ = responder.send(Err(ZX_ERR_INVALID_ARGS));
                        }
                    }
                    _ => {}
                }
            }
        });

        let transport = TunFidlTransport::new(device, 0);

        // Empty and oversized frames must be rejected locally without breaking TX.
        let empty_err = transport
            .write_frame(IpFrame { version: IpVersion::V4, bytes: Vec::new() })
            .await
            .unwrap_err();
        assert_eq!(empty_err, TransportError::InvalidFrameLength { len: 0, max: MAX_FRAME_LEN });

        let oversized_err = transport
            .write_frame(IpFrame { version: IpVersion::V4, bytes: vec![0x45; MAX_FRAME_LEN + 1] })
            .await
            .unwrap_err();
        assert_eq!(
            oversized_err,
            TransportError::InvalidFrameLength { len: MAX_FRAME_LEN + 1, max: MAX_FRAME_LEN }
        );

        // A valid frame after rejected invalid frames still succeeds.
        transport
            .write_frame(IpFrame { version: IpVersion::V4, bytes: vec![0x45, 1] })
            .await
            .unwrap();

        // Trigger ZX_ERR_INVALID_ARGS on the second WriteFrame and verify propagation.
        let mut observed_err = None;
        for _ in 0..32 {
            match transport
                .write_frame(IpFrame { version: IpVersion::V4, bytes: vec![0x45, 2] })
                .await
            {
                Ok(()) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(err) => {
                    observed_err = Some(err);
                    break;
                }
            }
        }
        assert_eq!(observed_err, Some(TransportError::DeviceStatus(ZX_ERR_INVALID_ARGS)));

        drop(transport);
        server.abort();
    }

    #[fuchsia::test]
    async fn tun_transport_bounds_tx_pipeline_depth_and_reports_tx_fidl_close() {
        let client = fdomain_local::local_client_empty();
        let (device, mut stream) = client.create_proxy_and_stream::<ftun::DeviceMarker>();

        let release_tx = Arc::new(Notify::new());
        let release_tx_srv = Arc::clone(&release_tx);
        let in_flight_count = Arc::new(AtomicUsize::new(0));
        let in_flight_srv = Arc::clone(&in_flight_count);
        let reached_cap = Arc::new(Notify::new());
        let reached_cap_srv = Arc::clone(&reached_cap);

        let server = tokio::spawn(async move {
            let mut held_responders = Vec::new();
            while let Some(Ok(req)) = stream.next().await {
                match req {
                    ftun::DeviceRequest::ReadFrame { responder } => {
                        let _ = responder.send(Err(ZX_ERR_PEER_CLOSED));
                    }
                    ftun::DeviceRequest::WriteFrame { responder, .. } => {
                        held_responders.push(responder);
                        let count = in_flight_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        if count == TX_PIPELINE_DEPTH {
                            reached_cap_srv.notify_one();
                            release_tx_srv.notified().await;
                            // Drop stream + held responders to simulate FIDL closure.
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        let transport = TunFidlTransport::new(device, 0);
        // Enqueue more than TX_PIPELINE_DEPTH frames; TX pipeline must bound in-flight RPCs.
        for seq in 0..(TX_PIPELINE_DEPTH + 4) {
            transport
                .write_frame(IpFrame { version: IpVersion::V4, bytes: vec![0x45, seq as u8] })
                .await
                .unwrap();
        }
        tokio::time::timeout(TEST_TIMEOUT, reached_cap.notified()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(in_flight_count.load(Ordering::SeqCst), TX_PIPELINE_DEPTH);

        // Close server channel and confirm write_frame surfaces FIDL closure.
        release_tx.notify_one();
        let mut observed_err = None;
        for _ in 0..32 {
            match transport
                .write_frame(IpFrame { version: IpVersion::V4, bytes: vec![0x45, 0xff] })
                .await
            {
                Ok(()) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(err) => {
                    observed_err = Some(err);
                    break;
                }
            }
        }
        assert!(
            matches!(observed_err, Some(TransportError::Fidl(_) | TransportError::Closed)),
            "expected Fidl or Closed error after server drop, got {observed_err:?}"
        );

        drop(transport);
        server.abort();
    }

    #[fuchsia::test]
    async fn tun_transport_reports_fidl_close_on_server_drop() {
        let client = fdomain_local::local_client_empty();
        let (device, server_end) = client.create_proxy::<ftun::DeviceMarker>();
        drop(server_end);

        let transport = TunFidlTransport::new(device, 0);
        let err =
            tokio::time::timeout(TEST_TIMEOUT, transport.read_frame()).await.unwrap().unwrap_err();
        assert!(matches!(err, TransportError::Fidl(_) | TransportError::Closed));
    }
}
