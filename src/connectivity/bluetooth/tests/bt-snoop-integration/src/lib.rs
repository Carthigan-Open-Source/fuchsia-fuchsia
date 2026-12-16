// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Error;
use assert_matches::assert_matches;
use diagnostics_assertions::{AnyProperty, assert_data_tree};
use diagnostics_reader::{ArchiveReader, DiagnosticsHierarchy, Property};
use fidl::endpoints::RequestStream as _;
use fidl_fuchsia_bluetooth_snoop::{
    CaptureError, DevicePackets, PacketFormat, PacketObserverMarker, PacketObserverRequest,
    PacketObserverRequestStream, SnoopMarker, SnoopPacket, SnoopProxy, SnoopStartRequest,
};
use fidl_fuchsia_feedback::{
    CrashReport, CrashReporterMarker, CrashReporterRequest, CrashReporterRequestStream,
    FileReportResults,
};
use fidl_fuchsia_firmware_crash as fcrash;
use fidl_fuchsia_hardware_bluetooth::{
    HciTransportEvent, HciTransportEventStream, HciTransportProxy, PacketDirection, ReceivedPacket,
    SentPacket, ServiceMarker as BluetoothServiceMarker, ServiceRequest as BluetoothServiceRequest,
    SnoopMarker as HardwareSnoopMarker, SnoopOnObservePacketRequest,
    SnoopPacket as HardwareSnoopPacket, SnoopRequest as HardwareSnoopRequest,
    SnoopRequestStream as HardwareSnoopRequestStream, VendorCrashParameters, VendorProxy,
    VendorRequest, VendorRequestStream, VirtualControllerCreateLoopbackDeviceRequest,
    VirtualControllerServiceMarker,
};
use fuchsia_async::{self as fasync, DurationExt as _, TimeoutExt as _};
use fuchsia_component::client::Service;
use fuchsia_component::server::ServiceFs;
use fuchsia_component_test::{
    Capability, ChildOptions, LocalComponentHandles, RealmBuilder, RealmInstance, Ref, Route,
};
use futures::channel::mpsc;
use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};

const BT_HCI_VIRTUAL_MONIKER: &str = "bt-hci-virtual";
const BT_HCI_VIRTUAL_URL: &str = "virtual#meta/bt-hci-virtual.cm";
const BT_SNOOP_MONIKER: &str = "bt-snoop";
const BT_SNOOP_URL: &str = "bt-snoop#meta/bt-snoop.cm";
const LOOPBACK_DEVICE_NAME: &str = "loopback";
const DEVICE_A_NAME: &str = "dev-a";
const DEVICE_B_NAME: &str = "dev-b";

const LOG_SINK_PROTOCOL: &str = "fuchsia.logger.LogSink";
const TRACING_REGISTRY_PROTOCOL: &str = "fuchsia.tracing.provider.Registry";
const DIAGNOSTICS_DICTIONARY: &str = "diagnostics";

/// Timeout for asynchronous realm/IPC steps to keep tests bounded under slow scheduling.
const TEST_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(30);
/// Polling interval while waiting for `bt-snoop` discovery or Archivist Inspect publication.
const POLL_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(20);

/// HCI UART (H4) packet indicator bytes (Core Spec v7.0, Vol 4, Part A, Section 2).
const H4_COMMAND: u8 = 0x01;
const H4_ACL_DATA: u8 = 0x02;
const H4_EVENT: u8 = 0x04;
const H4_ISO_DATA: u8 = 0x05;

/// Expected default `bt-snoop` configuration Inspect properties.
const DEFAULT_LOG_SIZE_SOFT_MAX_BYTES: u64 = 32 * 1024;
const DEFAULT_LOG_SIZE_HARD_MAX_BYTES_STR: &str = "262144";
const DEFAULT_LOG_TIME_SECONDS: u64 = 60;
const DEFAULT_MAX_DEVICE_COUNT: u64 = 8;
const DEFAULT_TRUNCATE_PAYLOAD_STR: &str = "No Truncation";

/// `bt-snoop` libpcap format constants (`BLUETOOTH_HCI_H4_WITH_PHDR`).
const PCAP_MAGIC_NUMBER: u32 = 0xa1b2c3d4;
const PCAP_VERSION_MAJOR: u16 = 2;
const PCAP_VERSION_MINOR: u16 = 4;
const PCAP_TIMEZONE_GMT: i32 = 0;
const PCAP_SIGFIGS: u32 = 0;
const PCAP_MAX_PACKET_LEN: u32 = 65535;
const PCAP_LINKTYPE_BLUETOOTH_HCI_H4_WITH_PHDR: u32 = 201;
const PCAP_GLOBAL_HEADER_LEN: usize = 24;
const PCAP_H4_PHDR_LEN: usize = 5; // 4-byte direction flag + 1-byte H4 indicator
const MICROS_PER_SECOND: u32 = 1_000_000;

/// HCI header byte count retained after `bt-snoop` redacts a controller crash event.
const HCI_EVENT_HEADER_SIZE: usize = 2;
const CORE_DUMP_ATTACHMENT_KEY: &str = "bluetooth_core_dump.pcap";

/// Flow-control batch constants exceeding `LoopbackDevice::kMaxSnoopUnackedPackets` (10)
/// while keeping unacked packets below `kMaxSnoopUnackedPackets + kMaxSnoopQueueSize` (30).
const FLOW_CONTROL_BATCH_SIZE: usize = 12;
const FLOW_CONTROL_BATCH_COUNT: usize = 2;

/// Single observed packet flattened out of `fuchsia.bluetooth.snoop.DevicePackets`.
#[derive(Debug, Clone)]
struct ObservedPacket {
    host_device: String,
    packet: SnoopPacket,
}

/// Expected packet specification for table-driven assertions.
#[derive(Debug, Clone, Copy)]
struct ExpectedPacket<'a> {
    host_device: &'a str,
    is_received: bool,
    format: PacketFormat,
    payload: &'a [u8],
    original_length: usize,
}

impl<'a> ExpectedPacket<'a> {
    fn new(
        host_device: &'a str,
        is_received: bool,
        format: PacketFormat,
        payload: &'a [u8],
    ) -> Self {
        Self { host_device, is_received, format, payload, original_length: payload.len() }
    }

    fn with_original_length(
        host_device: &'a str,
        is_received: bool,
        format: PacketFormat,
        payload: &'a [u8],
        original_length: usize,
    ) -> Self {
        Self { host_device, is_received, format, payload, original_length }
    }
}

/// Parsed libpcap packet record from `BLUETOOTH_HCI_H4_WITH_PHDR` data.
#[derive(Debug, PartialEq, Eq)]
struct PcapRecord {
    timestamp_seconds: u32,
    timestamp_micros: u32,
    included_length: u32,
    original_length: u32,
    is_received: bool,
    h4_indicator: u8,
    payload: Vec<u8>,
}

/// Hermetic realm hosting the real `bt-hci-virtual` and `bt-snoop` components.
struct LoopbackRealm {
    realm: RealmInstance,
    /// Kept open across tests to mirror `bt-init`'s idle `AutostartSnoop` connection.
    _autostart_snoop: SnoopProxy,
    /// Local end of the UART channel backing `LoopbackDevice`. Must outlive `realm.destroy()`
    /// so `bt-hci-virtual` does not observe `ZX_CHANNEL_PEER_CLOSED` and log an error.
    uart_channel: fasync::Channel,
    hci_transport: HciTransportProxy,
    hci_events: HciTransportEventStream,
    _vendor: VendorProxy,
}

impl LoopbackRealm {
    async fn create() -> Self {
        let builder = RealmBuilder::new().await.expect("create realm builder");
        let bt_hci_virtual = builder
            .add_child(BT_HCI_VIRTUAL_MONIKER, BT_HCI_VIRTUAL_URL, ChildOptions::new())
            .await
            .expect("add bt-hci-virtual child");
        let bt_snoop = builder
            .add_child(BT_SNOOP_MONIKER, BT_SNOOP_URL, ChildOptions::new())
            .await
            .expect("add bt-snoop child");

        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol_by_name(LOG_SINK_PROTOCOL))
                    .capability(Capability::dictionary(DIAGNOSTICS_DICTIONARY))
                    .from(Ref::parent())
                    .to(&bt_hci_virtual)
                    .to(&bt_snoop),
            )
            .await
            .expect("route diagnostics and LogSink");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<CrashReporterMarker>().optional())
                    .capability(Capability::protocol::<fcrash::ReporterMarker>().optional())
                    .capability(Capability::protocol_by_name(TRACING_REGISTRY_PROTOCOL).optional())
                    .from(Ref::void())
                    .to(&bt_snoop),
            )
            .await
            .expect("route optional void capabilities to bt-snoop");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::service::<BluetoothServiceMarker>())
                    .from(&bt_hci_virtual)
                    .to(&bt_snoop)
                    .to(Ref::parent()),
            )
            .await
            .expect("route hardware bluetooth service");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::service::<VirtualControllerServiceMarker>())
                    .from(&bt_hci_virtual)
                    .to(Ref::parent()),
            )
            .await
            .expect("route VirtualControllerService");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<SnoopMarker>())
                    .from(&bt_snoop)
                    .to(Ref::parent()),
            )
            .await
            .expect("route Snoop protocol");

        let realm = builder.build().await.expect("build loopback realm");

        // Start `bt-snoop` with an idle `Snoop` connection, matching `bt-init`'s
        // `AutostartSnoop` behavior, before creating the virtual loopback device.
        let autostart_snoop = connect_snoop(&realm);

        let exposed_dir = realm.root.get_exposed_dir();
        let virtual_controller =
            Service::open_from_dir(exposed_dir, VirtualControllerServiceMarker)
                .expect("open VirtualControllerService")
                .watch_for_any()
                .on_timeout(TEST_TIMEOUT, || {
                    panic!("timed out waiting for VirtualControllerService instance")
                })
                .await
                .expect("find VirtualControllerService instance")
                .connect_to_device()
                .expect("connect to VirtualController protocol");

        let (remote_uart, local_uart) = zx::Channel::create();
        virtual_controller
            .create_loopback_device(VirtualControllerCreateLoopbackDeviceRequest {
                uart_channel: Some(remote_uart),
                ..Default::default()
            })
            .expect("create loopback device");

        let vendor = wait_for_service_instance(&realm, LOOPBACK_DEVICE_NAME).await;

        // Wait until `bt-snoop` discovers `loopback`, finishes `Vendor::OpenSnoop()`,
        // and registers the device in `PacketLogs`.
        wait_for_device_registered(&realm, LOOPBACK_DEVICE_NAME).await;

        let hci_transport_client = vendor
            .open_hci_transport()
            .on_timeout(TEST_TIMEOUT, || panic!("timed out calling OpenHciTransport"))
            .await
            .expect("OpenHciTransport FIDL call")
            .expect("OpenHciTransport status");
        let hci_transport = hci_transport_client.into_proxy();
        let hci_events = hci_transport.take_event_stream();

        Self {
            realm,
            _autostart_snoop: autostart_snoop,
            uart_channel: fasync::Channel::from_channel(local_uart),
            hci_transport,
            hci_events,
            _vendor: vendor,
        }
    }

    fn connect_snoop(&self) -> SnoopProxy {
        connect_snoop(&self.realm)
    }

    fn snoop_component_moniker(&self) -> String {
        format!("realm_builder:{}/{BT_SNOOP_MONIKER}", self.realm.root.child_name())
    }

    async fn read_uart_packet(&self) -> Vec<u8> {
        let mut message = zx::MessageBuf::new();
        self.uart_channel
            .recv_msg(&mut message)
            .on_timeout(TEST_TIMEOUT, || panic!("timed out reading UART loopback channel"))
            .await
            .expect("read UART loopback message");
        message.bytes().to_vec()
    }

    fn write_uart_packet(&self, h4_indicator: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(1 + payload.len());
        frame.push(h4_indicator);
        frame.extend_from_slice(payload);
        self.uart_channel.write(&frame, &mut []).expect("write UART loopback message");
    }

    async fn send_host_packet(&self, packet: &SentPacket) {
        let (expected_indicator, payload) = match packet {
            SentPacket::Command(bytes) => (H4_COMMAND, bytes.as_slice()),
            SentPacket::Acl(bytes) => (H4_ACL_DATA, bytes.as_slice()),
            SentPacket::Iso(bytes) => (H4_ISO_DATA, bytes.as_slice()),
            other => panic!("unexpected SentPacket variant: {other:?}"),
        };
        self.hci_transport
            .send_(packet)
            .on_timeout(TEST_TIMEOUT, || panic!("timed out sending HciTransport packet"))
            .await
            .expect("HciTransport::Send");
        let uart_frame = self.read_uart_packet().await;
        let Some((&indicator, body)) = uart_frame.split_first() else {
            panic!(
                "received empty UART loopback frame; expected indicator {expected_indicator:#x}"
            );
        };
        assert_eq!(indicator, expected_indicator, "unexpected H4 indicator on UART");
        assert_eq!(body, payload, "UART payload mismatch");
    }

    async fn receive_controller_packet(&mut self, h4_indicator: u8, payload: &[u8]) {
        self.write_uart_packet(h4_indicator, payload);
        let event = self
            .hci_events
            .next()
            .on_timeout(TEST_TIMEOUT, || panic!("timed out waiting for HciTransport::OnReceive"))
            .await
            .expect("HciTransport event stream remained open")
            .expect("HciTransport event ok");
        match event {
            HciTransportEvent::OnReceive { payload: received } => {
                match (h4_indicator, received) {
                    (H4_EVENT, ReceivedPacket::Event(bytes)) => assert_eq!(bytes, payload),
                    (H4_ACL_DATA, ReceivedPacket::Acl(bytes)) => assert_eq!(bytes, payload),
                    (H4_ISO_DATA, ReceivedPacket::Iso(bytes)) => assert_eq!(bytes, payload),
                    (ind, other) => {
                        panic!("unexpected ReceivedPacket for indicator {ind:#x}: {other:?}")
                    }
                }
                self.hci_transport.ack_receive().expect("send AckReceive");
            }
            other => panic!("unexpected HciTransport event: {other:?}"),
        }
    }

    async fn destroy(self) {
        let Self { realm, _autostart_snoop, uart_channel, hci_transport, hci_events, _vendor } =
            self;
        realm.destroy().await.expect("destroy loopback realm");
        // Drop handles only after `bt-hci-virtual` has exited so `LoopbackDevice` does not log
        // peer-closed errors during teardown.
        drop(hci_events);
        drop(hci_transport);
        drop(uart_channel);
        drop(_vendor);
        drop(_autostart_snoop);
    }
}

/// Hermetic realm hosting `bt-snoop` alongside local mocks for two `fuchsia.hardware.bluetooth`
/// vendor instances (`dev-a` and `dev-b`) and both crash-reporter protocols.
struct MockSnoopRealm {
    realm: RealmInstance,
    _autostart_snoop: SnoopProxy,
    dev_a_stream: Option<HardwareSnoopRequestStream>,
    dev_b_stream: Option<HardwareSnoopRequestStream>,
    feedback_rx: mpsc::UnboundedReceiver<CrashReport>,
    firmware_rx: mpsc::UnboundedReceiver<fcrash::Crash>,
}

impl MockSnoopRealm {
    async fn create(crash_params_a: Option<VendorCrashParameters>) -> Self {
        let (snoop_streams_tx, mut snoop_streams_rx) = mpsc::unbounded();
        let (feedback_tx, feedback_rx) = mpsc::unbounded();
        let (firmware_tx, firmware_rx) = mpsc::unbounded();

        let builder = RealmBuilder::new().await.expect("create realm builder");
        let bt_snoop = builder
            .add_child(BT_SNOOP_MONIKER, BT_SNOOP_URL, ChildOptions::new())
            .await
            .expect("add bt-snoop child");
        let mock_vendor = builder
            .add_local_child(
                "mock-bluetooth-vendor",
                move |handles| {
                    run_mock_vendor_service(
                        handles,
                        crash_params_a.clone(),
                        snoop_streams_tx.clone(),
                    )
                    .boxed()
                },
                ChildOptions::new(),
            )
            .await
            .expect("add mock vendor child");
        let mock_reporters = builder
            .add_local_child(
                "mock-crash-reporters",
                move |handles| {
                    run_mock_crash_reporters(handles, feedback_tx.clone(), firmware_tx.clone())
                        .boxed()
                },
                ChildOptions::new(),
            )
            .await
            .expect("add mock crash reporters child");

        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol_by_name(LOG_SINK_PROTOCOL))
                    .capability(Capability::dictionary(DIAGNOSTICS_DICTIONARY))
                    .from(Ref::parent())
                    .to(&bt_snoop),
            )
            .await
            .expect("route diagnostics to bt-snoop");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol_by_name(TRACING_REGISTRY_PROTOCOL).optional())
                    .from(Ref::void())
                    .to(&bt_snoop),
            )
            .await
            .expect("route optional tracing capability from void");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::service::<BluetoothServiceMarker>())
                    .from(&mock_vendor)
                    .to(&bt_snoop),
            )
            .await
            .expect("route mock bluetooth service to bt-snoop");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<CrashReporterMarker>())
                    .capability(Capability::protocol::<fcrash::ReporterMarker>())
                    .from(&mock_reporters)
                    .to(&bt_snoop),
            )
            .await
            .expect("route mock crash reporters to bt-snoop");
        builder
            .add_route(
                Route::new()
                    .capability(Capability::protocol::<SnoopMarker>())
                    .from(&bt_snoop)
                    .to(Ref::parent()),
            )
            .await
            .expect("route Snoop protocol to parent");

        let realm = builder.build().await.expect("build mock snoop realm");
        let autostart_snoop = connect_snoop(&realm);

        let mut dev_a_stream = None;
        let mut dev_b_stream = None;
        for _ in 0..2 {
            let (name, stream) = snoop_streams_rx
                .next()
                .on_timeout(TEST_TIMEOUT, || panic!("timed out waiting for mock OpenSnoop"))
                .await
                .expect("mock snoop stream forwarded");
            match name {
                DEVICE_A_NAME => assert!(dev_a_stream.replace(stream).is_none()),
                DEVICE_B_NAME => assert!(dev_b_stream.replace(stream).is_none()),
                other => panic!("unexpected device name `{other}`"),
            }
        }

        wait_for_device_registered(&realm, DEVICE_A_NAME).await;
        wait_for_device_registered(&realm, DEVICE_B_NAME).await;

        Self {
            realm,
            _autostart_snoop: autostart_snoop,
            dev_a_stream,
            dev_b_stream,
            feedback_rx,
            firmware_rx,
        }
    }

    fn connect_snoop(&self) -> SnoopProxy {
        connect_snoop(&self.realm)
    }

    fn dev_a(&mut self) -> &mut HardwareSnoopRequestStream {
        self.dev_a_stream.as_mut().expect("dev-a snoop stream open")
    }

    fn dev_b(&mut self) -> &mut HardwareSnoopRequestStream {
        self.dev_b_stream.as_mut().expect("dev-b snoop stream open")
    }

    fn close_dev_a(&mut self) {
        drop(self.dev_a_stream.take());
    }

    async fn destroy(self) {
        let Self { realm, _autostart_snoop, dev_a_stream, dev_b_stream, feedback_rx, firmware_rx } =
            self;
        realm.destroy().await.expect("destroy mock snoop realm");
        // Drop receivers and hardware snoop streams after destroying the realm so a buffered crash
        // collector cannot flush into dropped mock reporter channels during teardown.
        drop(dev_a_stream);
        drop(dev_b_stream);
        drop(feedback_rx);
        drop(firmware_rx);
        drop(_autostart_snoop);
    }
}

enum MockCrashReporterService {
    Feedback(CrashReporterRequestStream),
    Firmware(fcrash::ReporterRequestStream),
}

async fn run_mock_vendor_service(
    handles: LocalComponentHandles,
    crash_params_a: Option<VendorCrashParameters>,
    snoop_streams_tx: mpsc::UnboundedSender<(&'static str, HardwareSnoopRequestStream)>,
) -> Result<(), Error> {
    let mut fs = ServiceFs::new();
    let _ = fs
        .dir("svc")
        .add_fidl_service_instance(DEVICE_A_NAME, |request: BluetoothServiceRequest| {
            (DEVICE_A_NAME, request)
        })
        .add_fidl_service_instance(DEVICE_B_NAME, |request: BluetoothServiceRequest| {
            (DEVICE_B_NAME, request)
        });
    let _ = fs.serve_connection(handles.outgoing_dir)?;

    fs.for_each_concurrent(None, |(device_name, request)| {
        let crash_params = if device_name == DEVICE_A_NAME { crash_params_a.clone() } else { None };
        let snoop_streams_tx = snoop_streams_tx.clone();
        async move {
            let BluetoothServiceRequest::Vendor(vendor_stream) = request;
            serve_mock_vendor(device_name, vendor_stream, crash_params, snoop_streams_tx).await;
        }
    })
    .await;
    Ok(())
}

async fn serve_mock_vendor(
    device_name: &'static str,
    mut vendor_stream: VendorRequestStream,
    crash_params: Option<VendorCrashParameters>,
    snoop_streams_tx: mpsc::UnboundedSender<(&'static str, HardwareSnoopRequestStream)>,
) {
    while let Some(request) =
        vendor_stream.try_next().await.expect("valid Vendor request on mock stream")
    {
        match request {
            VendorRequest::GetCrashParameters { responder } => match &crash_params {
                Some(params) => {
                    responder.send(Ok(params)).expect("reply to GetCrashParameters");
                }
                None => {
                    responder
                        .send(Err(zx::Status::NOT_SUPPORTED.into_raw()))
                        .expect("reply NOT_SUPPORTED to GetCrashParameters");
                }
            },
            VendorRequest::OpenSnoop { responder } => {
                let (client_end, snoop_stream) =
                    fidl::endpoints::create_request_stream::<HardwareSnoopMarker>();
                responder.send(Ok(client_end)).expect("reply to OpenSnoop");
                snoop_streams_tx
                    .unbounded_send((device_name, snoop_stream))
                    .expect("forward HardwareSnoopRequestStream");
            }
            other => panic!("unexpected Vendor request for {device_name}: {other:?}"),
        }
    }
}

async fn run_mock_crash_reporters(
    handles: LocalComponentHandles,
    feedback_tx: mpsc::UnboundedSender<CrashReport>,
    firmware_tx: mpsc::UnboundedSender<fcrash::Crash>,
) -> Result<(), Error> {
    let mut fs = ServiceFs::new();
    let _ = fs
        .dir("svc")
        .add_fidl_service(MockCrashReporterService::Feedback)
        .add_fidl_service(MockCrashReporterService::Firmware);
    let _ = fs.serve_connection(handles.outgoing_dir)?;

    fs.for_each_concurrent(None, |service| {
        let feedback_tx = feedback_tx.clone();
        let firmware_tx = firmware_tx.clone();
        async move {
            match service {
                MockCrashReporterService::Feedback(mut stream) => {
                    while let Some(request) =
                        stream.try_next().await.expect("valid CrashReporter request")
                    {
                        let CrashReporterRequest::FileReport { report, responder } = request;
                        feedback_tx.unbounded_send(report).expect("forward feedback crash report");
                        responder
                            .send(Ok(&FileReportResults::default()))
                            .expect("reply to FileReport");
                    }
                }
                MockCrashReporterService::Firmware(mut stream) => {
                    while let Some(request) =
                        stream.try_next().await.expect("valid firmware crash Reporter request")
                    {
                        match request {
                            fcrash::ReporterRequest::Report { payload, .. } => {
                                firmware_tx
                                    .unbounded_send(payload)
                                    .expect("forward firmware crash report");
                            }
                            other => panic!("unexpected firmware crash request: {other:?}"),
                        }
                    }
                }
            }
        }
    })
    .await;
    Ok(())
}

fn send_snoop_packet(
    stream: &HardwareSnoopRequestStream,
    sequence: u64,
    direction: PacketDirection,
    packet: HardwareSnoopPacket,
) {
    stream
        .control_handle()
        .send_on_observe_packet(&SnoopOnObservePacketRequest {
            sequence: Some(sequence),
            direction: Some(direction),
            packet: Some(packet),
            ..Default::default()
        })
        .expect("send OnObservePacket");
}

async fn expect_snoop_ack(stream: &mut HardwareSnoopRequestStream, expected_sequence: u64) {
    let ack = stream
        .next()
        .on_timeout(TEST_TIMEOUT, || {
            panic!("timed out waiting for AcknowledgePackets({expected_sequence})")
        })
        .await
        .expect("snoop channel remained open")
        .expect("valid SnoopRequest");
    assert_matches!(
        ack,
        HardwareSnoopRequest::AcknowledgePackets { sequence, .. }
            if sequence == expected_sequence
    );
}

async fn inject_and_ack_snoop_packet(
    stream: &mut HardwareSnoopRequestStream,
    sequence: u64,
    direction: PacketDirection,
    packet: HardwareSnoopPacket,
) {
    send_snoop_packet(stream, sequence, direction, packet);
    expect_snoop_ack(stream, sequence).await;
}

fn connect_snoop(realm: &RealmInstance) -> SnoopProxy {
    realm
        .root
        .connect_to_protocol_at_exposed_dir()
        .expect("connect to fuchsia.bluetooth.snoop.Snoop")
}

fn start_observer(
    snoop: &SnoopProxy,
    follow: bool,
    host_device: Option<&str>,
) -> PacketObserverRequestStream {
    let (client_end, stream) = fidl::endpoints::create_request_stream::<PacketObserverMarker>();
    snoop
        .start(SnoopStartRequest {
            follow: Some(follow),
            host_device: host_device.map(str::to_owned),
            client: Some(client_end),
            ..Default::default()
        })
        .expect("send Snoop::Start");
    stream
}

async fn wait_for_service_instance(realm: &RealmInstance, instance_name: &str) -> VendorProxy {
    async {
        let mut watcher =
            Service::open_from_dir(realm.root.get_exposed_dir(), BluetoothServiceMarker)
                .expect("open fuchsia.hardware.bluetooth.Service")
                .watch()
                .await
                .expect("watch fuchsia.hardware.bluetooth.Service");

        while let Some(instance) =
            watcher.try_next().await.expect("watch bluetooth service instance")
        {
            if instance.instance_name() == instance_name {
                return instance.connect_to_vendor().expect("connect to Vendor protocol");
            }
        }
        panic!("bluetooth service watcher closed before `{instance_name}` appeared");
    }
    .on_timeout(TEST_TIMEOUT, || {
        panic!("timed out waiting for bluetooth service instance `{instance_name}`")
    })
    .await
}

/// Probes `bt-snoop` with non-following `Start` requests until `device_name` is recognized,
/// confirming `bt-snoop` finished `Vendor::OpenSnoop()` and inserted the device into `PacketLogs`.
async fn wait_for_device_registered(realm: &RealmInstance, device_name: &str) {
    let probe = connect_snoop(realm);
    async {
        loop {
            let mut stream = start_observer(&probe, false, Some(device_name));
            match stream.next().await {
                None => return,
                Some(Ok(PacketObserverRequest::Observe { responder, .. })) => {
                    responder.send().expect("ack probe observe");
                    return;
                }
                Some(Ok(PacketObserverRequest::Error {
                    payload: CaptureError::UnrecognizedDeviceName(_),
                    ..
                })) => {
                    assert!(
                        stream.next().await.is_none(),
                        "PacketObserver must close after UnrecognizedDeviceName error"
                    );
                    fasync::Timer::new(POLL_INTERVAL.after_now()).await;
                }
                Some(other) => panic!("unexpected probe PacketObserver event: {other:?}"),
            }
        }
    }
    .on_timeout(TEST_TIMEOUT, || {
        panic!("timed out waiting for bt-snoop to register device `{device_name}`")
    })
    .await;
}

fn collect_observe_request(request: PacketObserverRequest, collected: &mut Vec<ObservedPacket>) {
    match request {
        PacketObserverRequest::Observe {
            payload: DevicePackets { host_device, packets, .. },
            responder,
        } => {
            let device = host_device.expect("DevicePackets missing host_device");
            for packet in packets.expect("DevicePackets missing packets") {
                collected.push(ObservedPacket { host_device: device.clone(), packet });
            }
            responder.send().expect("ack PacketObserver::Observe");
        }
        PacketObserverRequest::Error { payload, .. } => {
            panic!("unexpected CaptureError while reading packets: {payload:?}");
        }
        other => panic!("unexpected unknown PacketObserver request: {other:?}"),
    }
}

/// Collects exactly `expected_count` packets from a `PacketObserver` stream, acknowledging each
/// `Observe` request. Panics if the stream closes early, yields more than `expected_count`
/// packets in a batch, returns an error, or exceeds `TEST_TIMEOUT`.
async fn read_observed_packets(
    stream: &mut PacketObserverRequestStream,
    expected_count: usize,
) -> Vec<ObservedPacket> {
    let mut collected = Vec::with_capacity(expected_count);
    async {
        while collected.len() < expected_count {
            let request = stream
                .next()
                .await
                .unwrap_or_else(|| {
                    panic!(
                        "PacketObserver closed after {} of {expected_count} packets",
                        collected.len()
                    )
                })
                .expect("valid PacketObserver request");
            collect_observe_request(request, &mut collected);
        }
        assert_eq!(
            collected.len(),
            expected_count,
            "observed more packets ({}) than expected ({expected_count})",
            collected.len()
        );
        collected
    }
    .on_timeout(TEST_TIMEOUT, || panic!("timed out waiting for {expected_count} snoop packets"))
    .await
}

/// Performs a single `follow: false` dump and reads packets until `bt-snoop` closes the channel.
async fn dump_packets(realm: &RealmInstance, host_device: Option<&str>) -> Vec<ObservedPacket> {
    let snoop = connect_snoop(realm);
    let mut stream = start_observer(&snoop, false, host_device);
    let mut collected = Vec::new();
    async {
        while let Some(request) = stream.next().await {
            collect_observe_request(request.expect("valid PacketObserver request"), &mut collected);
        }
        collected
    }
    .on_timeout(TEST_TIMEOUT, || panic!("timed out dumping buffered snoop packets"))
    .await
}

/// Polls non-following dumps until exactly `expected_count` packets are buffered in `bt-snoop`.
///
/// Panics if more than `expected_count` packets are observed or if `TEST_TIMEOUT` elapses.
async fn wait_for_buffered_packet_count(
    realm: &RealmInstance,
    host_device: &str,
    expected_count: usize,
) {
    async {
        loop {
            let dumped = dump_packets(realm, Some(host_device)).await;
            assert!(
                dumped.len() <= expected_count,
                "observed more packets ({}) than expected ({expected_count})",
                dumped.len()
            );
            if dumped.len() == expected_count {
                return;
            }
            fasync::Timer::new(POLL_INTERVAL.after_now()).await;
        }
    }
    .on_timeout(TEST_TIMEOUT, || {
        panic!("timed out waiting for {expected_count} packets buffered for `{host_device}`")
    })
    .await;
}

fn read_chunk<const N: usize>(cursor: &mut &[u8], field: &str) -> [u8; N] {
    let (&chunk, rest) = cursor
        .split_first_chunk::<N>()
        .unwrap_or_else(|| panic!("truncated pcap {field}: need {N}, have {}", cursor.len()));
    *cursor = rest;
    chunk
}

/// Parses a complete big-endian libpcap buffer using `LINKTYPE_BLUETOOTH_HCI_H4_WITH_PHDR` (201).
fn parse_pcap(mut cursor: &[u8]) -> Vec<PcapRecord> {
    assert!(
        cursor.len() >= PCAP_GLOBAL_HEADER_LEN,
        "pcap shorter than global header: {} bytes",
        cursor.len()
    );
    assert_eq!(
        u32::from_be_bytes(read_chunk(&mut cursor, "magic")),
        PCAP_MAGIC_NUMBER,
        "pcap magic mismatch"
    );
    assert_eq!(
        u16::from_be_bytes(read_chunk(&mut cursor, "major version")),
        PCAP_VERSION_MAJOR,
        "pcap major version"
    );
    assert_eq!(
        u16::from_be_bytes(read_chunk(&mut cursor, "minor version")),
        PCAP_VERSION_MINOR,
        "pcap minor version"
    );
    assert_eq!(
        i32::from_be_bytes(read_chunk(&mut cursor, "timezone")),
        PCAP_TIMEZONE_GMT,
        "pcap timezone"
    );
    assert_eq!(
        u32::from_be_bytes(read_chunk(&mut cursor, "sigfigs")),
        PCAP_SIGFIGS,
        "pcap sigfigs"
    );
    assert_eq!(
        u32::from_be_bytes(read_chunk(&mut cursor, "snaplen")),
        PCAP_MAX_PACKET_LEN,
        "pcap snaplen"
    );
    assert_eq!(
        u32::from_be_bytes(read_chunk(&mut cursor, "linktype")),
        PCAP_LINKTYPE_BLUETOOTH_HCI_H4_WITH_PHDR,
        "pcap linktype"
    );

    let mut records = Vec::new();
    while !cursor.is_empty() {
        let timestamp_seconds = u32::from_be_bytes(read_chunk(&mut cursor, "ts_sec"));
        let timestamp_micros = u32::from_be_bytes(read_chunk(&mut cursor, "ts_usec"));
        let included_length = u32::from_be_bytes(read_chunk(&mut cursor, "incl_len"));
        let original_length = u32::from_be_bytes(read_chunk(&mut cursor, "orig_len"));
        let payload_len = usize::try_from(included_length)
            .expect("included_length fits usize")
            .checked_sub(PCAP_H4_PHDR_LEN)
            .unwrap_or_else(|| {
                panic!(
                    "pcap record included length {included_length} smaller than H4 pseudo-header"
                )
            });
        let direction_raw = u32::from_be_bytes(read_chunk(&mut cursor, "H4 direction"));
        assert!(
            direction_raw == 0 || direction_raw == 1,
            "unexpected H4 direction word: {direction_raw}"
        );
        let [h4_indicator] = read_chunk(&mut cursor, "H4 indicator");
        let (payload, rest) = cursor.split_at_checked(payload_len).unwrap_or_else(|| {
            panic!("truncated pcap payload: need {payload_len}, have {}", cursor.len())
        });
        cursor = rest;

        records.push(PcapRecord {
            timestamp_seconds,
            timestamp_micros,
            included_length,
            original_length,
            is_received: direction_raw == 1,
            h4_indicator,
            payload: payload.to_vec(),
        });
    }
    records
}

fn find_device_inspect_node<'a>(
    root: &'a DiagnosticsHierarchy,
    device_name: &str,
) -> Option<&'a DiagnosticsHierarchy> {
    let metrics = root.get_child("runtime_metrics")?;
    metrics.children.iter().find(|child| {
        child.name.starts_with("device_")
            && child.get_property("hci_device_name").and_then(Property::string) == Some(device_name)
    })
}

fn assert_packets_match(observed: &[ObservedPacket], expected: &[ExpectedPacket<'_>]) {
    assert_eq!(observed.len(), expected.len(), "observed packet count mismatch");
    for (index, (actual, want)) in observed.iter().zip(expected.iter()).enumerate() {
        assert_eq!(actual.host_device, want.host_device, "packet[{index}] device");
        assert_eq!(actual.packet.is_received, Some(want.is_received), "packet[{index}] direction");
        assert_eq!(actual.packet.format, Some(want.format), "packet[{index}] format");
        assert_eq!(
            actual.packet.length,
            Some(u32::try_from(want.original_length).expect("length fits u32")),
            "packet[{index}] length"
        );
        assert_eq!(actual.packet.data.as_deref(), Some(want.payload), "packet[{index}] payload");
    }
}

fn assert_monotonically_timestamped(
    packets: &[ObservedPacket],
    lower_bound_nanos: i64,
    upper_bound_nanos: i64,
) {
    let mut previous = lower_bound_nanos;
    for observed in packets {
        let timestamp = observed.packet.timestamp.expect("SnoopPacket missing timestamp");
        assert!(
            timestamp >= previous && timestamp <= upper_bound_nanos,
            "packet timestamp {timestamp} outside [{previous}, {upper_bound_nanos}]"
        );
        previous = timestamp;
    }
}

/// Verifies bidirectional TX/RX traffic between `bt-hci-virtual`'s `LoopbackDevice` and the
/// real `bt-snoop` component through a live `follow: true` `PacketObserver` client.
#[fuchsia::test]
async fn loopback_follow_bidirectional_packets() {
    let mut env = LoopbackRealm::create().await;
    let snoop_client = env.connect_snoop();
    let mut observer = start_observer(&snoop_client, true, Some(LOOPBACK_DEVICE_NAME));

    let tx_command = vec![0x03, 0x0c, 0x00]; // HCI_Reset
    let tx_acl = vec![0x01, 0x20, 0x04, 0x00, 0xaa, 0xbb, 0xcc, 0xdd];
    let tx_iso = vec![0x10, 0x00, 0x03, 0x00, 0x11, 0x22, 0x33];
    let rx_event = vec![0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]; // Command Complete (Reset)
    let rx_acl = vec![0x01, 0x20, 0x02, 0x00, 0xde, 0xad];
    let rx_iso = vec![0x10, 0x00, 0x02, 0x00, 0xca, 0xfe];

    let before_send = zx::MonotonicInstant::get().into_nanos();
    let mut observed = Vec::new();

    // Send one packet at a time and observe it before advancing, preserving deterministic
    // ordering across TX (`HciTransport::Send`) and RX (`uart_channel`) while ensuring packets
    // after the first arrive via the live `follow: true` subscriber path.
    for packet in [
        SentPacket::Command(tx_command.clone()),
        SentPacket::Acl(tx_acl.clone()),
        SentPacket::Iso(tx_iso.clone()),
    ] {
        env.send_host_packet(&packet).await;
        observed.extend(read_observed_packets(&mut observer, 1).await);
    }
    for (indicator, payload) in [
        (H4_EVENT, rx_event.as_slice()),
        (H4_ACL_DATA, rx_acl.as_slice()),
        (H4_ISO_DATA, rx_iso.as_slice()),
    ] {
        env.receive_controller_packet(indicator, payload).await;
        observed.extend(read_observed_packets(&mut observer, 1).await);
    }

    let after_send = zx::MonotonicInstant::get().into_nanos();

    assert_packets_match(
        &observed,
        &[
            ExpectedPacket::new(LOOPBACK_DEVICE_NAME, false, PacketFormat::Command, &tx_command),
            ExpectedPacket::new(LOOPBACK_DEVICE_NAME, false, PacketFormat::AclData, &tx_acl),
            ExpectedPacket::new(LOOPBACK_DEVICE_NAME, false, PacketFormat::IsoData, &tx_iso),
            ExpectedPacket::new(LOOPBACK_DEVICE_NAME, true, PacketFormat::Event, &rx_event),
            ExpectedPacket::new(LOOPBACK_DEVICE_NAME, true, PacketFormat::AclData, &rx_acl),
            ExpectedPacket::new(LOOPBACK_DEVICE_NAME, true, PacketFormat::IsoData, &rx_iso),
        ],
    );
    assert_monotonically_timestamped(&observed, before_send, after_send);

    drop(observer);
    drop(snoop_client);
    env.destroy().await;
}

/// Verifies idle `Snoop` autostart buffering with no active subscriber, historical dumps
/// (`follow: false`) for both wildcard and explicit `host_device` filters, and error reporting
/// for unrecognized device names.
#[fuchsia::test]
async fn idle_autostart_dump_and_unrecognized_device_error() {
    let mut env = LoopbackRealm::create().await;

    let tx_command = vec![0x03, 0x0c, 0x00];
    let rx_event = vec![0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00];
    let tx_acl = vec![0x02, 0x00, 0x02, 0x00, 0x42, 0x43];

    // Transmit traffic while only the idle autostart `SnoopProxy` is open (no `PacketObserver`).
    env.send_host_packet(&SentPacket::Command(tx_command.clone())).await;
    env.receive_controller_packet(H4_EVENT, &rx_event).await;
    env.send_host_packet(&SentPacket::Acl(tx_acl.clone())).await;

    wait_for_buffered_packet_count(&env.realm, LOOPBACK_DEVICE_NAME, 3).await;

    let expected = [
        ExpectedPacket::new(LOOPBACK_DEVICE_NAME, false, PacketFormat::Command, &tx_command),
        ExpectedPacket::new(LOOPBACK_DEVICE_NAME, true, PacketFormat::Event, &rx_event),
        ExpectedPacket::new(LOOPBACK_DEVICE_NAME, false, PacketFormat::AclData, &tx_acl),
    ];

    // Both wildcard (`host_device: None`) and targeted (`host_device: Some("loopback")`) dumps
    // must deliver all three buffered packets and cleanly close their `PacketObserver` streams.
    for filter in [None, Some(LOOPBACK_DEVICE_NAME)] {
        let dumped = dump_packets(&env.realm, filter).await;
        assert_packets_match(&dumped, &expected);
    }

    // Requesting an unknown device returns `UnrecognizedDeviceName` and closes the stream.
    let err_snoop = env.connect_snoop();
    let mut err_stream = start_observer(&err_snoop, false, Some("nonexistent"));
    let first = err_stream
        .next()
        .on_timeout(TEST_TIMEOUT, || panic!("timed out waiting for CaptureError"))
        .await
        .expect("error event before channel close")
        .expect("valid error request");
    assert_matches!(
        first,
        PacketObserverRequest::Error { payload: CaptureError::UnrecognizedDeviceName(_), .. }
    );
    assert!(
        err_stream
            .next()
            .on_timeout(TEST_TIMEOUT, || {
                panic!("timed out waiting for PacketObserver close after CaptureError")
            })
            .await
            .is_none(),
        "PacketObserver stream should close immediately after CaptureError"
    );

    drop(err_snoop);
    env.destroy().await;
}

/// Verifies `bt-snoop` sends `AcknowledgePackets` on `fuchsia.hardware.bluetooth.Snoop`, allowing
/// delivery beyond `LoopbackDevice::kMaxSnoopUnackedPackets` (10) without stalling or dropping.
#[fuchsia::test]
async fn snoop_flow_control_acknowledges_packets_beyond_window() {
    let env = LoopbackRealm::create().await;
    let snoop_client = env.connect_snoop();
    let mut observer = start_observer(&snoop_client, true, Some(LOOPBACK_DEVICE_NAME));

    let total_packets = FLOW_CONTROL_BATCH_SIZE * FLOW_CONTROL_BATCH_COUNT;
    let mut observed_all = Vec::with_capacity(total_packets);

    for batch in 0..FLOW_CONTROL_BATCH_COUNT {
        let base = batch * FLOW_CONTROL_BATCH_SIZE;
        for offset in 0..FLOW_CONTROL_BATCH_SIZE {
            let sequence_byte = u8::try_from(base + offset).expect("sequence fits u8");
            let command = SentPacket::Command(vec![0x01, 0xfc, 0x01, sequence_byte]);
            env.send_host_packet(&command).await;
        }
        observed_all.extend(read_observed_packets(&mut observer, FLOW_CONTROL_BATCH_SIZE).await);
    }

    assert_eq!(observed_all.len(), total_packets);
    for (index, observed) in observed_all.iter().enumerate() {
        let expected_payload = [0x01, 0xfc, 0x01, u8::try_from(index).expect("index fits u8")];
        assert_packets_match(
            std::slice::from_ref(observed),
            &[ExpectedPacket::new(
                LOOPBACK_DEVICE_NAME,
                false,
                PacketFormat::Command,
                &expected_payload,
            )],
        );
    }

    drop(observer);
    drop(snoop_client);
    env.destroy().await;
}

/// Verifies `bt-snoop`'s published Inspect tree and lazy PCAP buffer match the format expected
/// by `fx bt-snoop-from-snapshot` across Command, Event, ACL, and ISO packets.
#[fuchsia::test]
async fn inspect_tree_exposes_valid_pcap_log() {
    let mut env = LoopbackRealm::create().await;

    let tx_command = vec![0x03, 0x0c, 0x00];
    let rx_event = vec![0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00];
    let tx_acl = vec![0x01, 0x20, 0x03, 0x00, 0x10, 0x20, 0x30];
    let rx_acl = vec![0x01, 0x20, 0x02, 0x00, 0x40, 0x50];
    let tx_iso = vec![0x10, 0x00, 0x02, 0x00, 0xaa, 0xbb];
    let rx_iso = vec![0x10, 0x00, 0x02, 0x00, 0xcc, 0xdd];

    let snoop_client = env.connect_snoop();
    let mut observer = start_observer(&snoop_client, true, Some(LOOPBACK_DEVICE_NAME));

    env.send_host_packet(&SentPacket::Command(tx_command.clone())).await;
    let _ = read_observed_packets(&mut observer, 1).await;

    env.receive_controller_packet(H4_EVENT, &rx_event).await;
    let _ = read_observed_packets(&mut observer, 1).await;

    env.send_host_packet(&SentPacket::Acl(tx_acl.clone())).await;
    let _ = read_observed_packets(&mut observer, 1).await;

    env.receive_controller_packet(H4_ACL_DATA, &rx_acl).await;
    let _ = read_observed_packets(&mut observer, 1).await;

    env.send_host_packet(&SentPacket::Iso(tx_iso.clone())).await;
    let _ = read_observed_packets(&mut observer, 1).await;

    env.receive_controller_packet(H4_ISO_DATA, &rx_iso).await;
    let _ = read_observed_packets(&mut observer, 1).await;

    // Ensure all 6 packets have been committed to `PacketLogs` before snapshotting Inspect.
    wait_for_buffered_packet_count(&env.realm, LOOPBACK_DEVICE_NAME, 6).await;

    let moniker = env.snoop_component_moniker();
    let root = async {
        loop {
            let results = ArchiveReader::inspect()
                .select_all_for_component(moniker.clone())
                .snapshot()
                .await
                .expect("snapshot bt-snoop inspect");
            if let Some(payload) = results.into_iter().find_map(|entry| entry.payload)
                && let Some(device_node) = find_device_inspect_node(&payload, LOOPBACK_DEVICE_NAME)
                && device_node.get_property("number_of_items").and_then(Property::uint) == Some(6)
            {
                return payload;
            }
            fasync::Timer::new(POLL_INTERVAL.after_now()).await;
        }
    }
    .on_timeout(TEST_TIMEOUT, || panic!("timed out reading bt-snoop inspect tree"))
    .await;

    let device_node =
        find_device_inspect_node(&root, LOOPBACK_DEVICE_NAME).expect("loopback inspect node");
    let device_key = device_node.name.as_str();
    let expected_active_devices = format!("\"{LOOPBACK_DEVICE_NAME}\"");

    assert_data_tree!(root, root: {
        configuration: {
            log_size_soft_max_bytes: DEFAULT_LOG_SIZE_SOFT_MAX_BYTES,
            log_size_hard_max_bytes: DEFAULT_LOG_SIZE_HARD_MAX_BYTES_STR,
            log_time: DEFAULT_LOG_TIME_SECONDS,
            max_device_count: DEFAULT_MAX_DEVICE_COUNT,
            truncate_payload: DEFAULT_TRUNCATE_PAYLOAD_STR,
        },
        runtime_metrics: {
            logging_active_for_devices: expected_active_devices,
            var device_key: {
                hci_device_name: LOOPBACK_DEVICE_NAME,
                number_of_items: 6u64,
                byte_len: AnyProperty,
                data: AnyProperty,
            },
        },
    });

    let expected_packets: [(bool, u8, &[u8]); 6] = [
        (false, H4_COMMAND, &tx_command),
        (true, H4_EVENT, &rx_event),
        (false, H4_ACL_DATA, &tx_acl),
        (true, H4_ACL_DATA, &rx_acl),
        (false, H4_ISO_DATA, &tx_iso),
        (true, H4_ISO_DATA, &rx_iso),
    ];
    let total_payload_bytes: u64 =
        expected_packets.iter().map(|(_, _, payload)| payload.len() as u64).sum();
    let byte_len = device_node
        .get_property("byte_len")
        .and_then(Property::uint)
        .expect("device byte_len uint property");
    assert!(
        byte_len > total_payload_bytes,
        "byte_len ({byte_len}) should include SnoopPacket metadata plus payload bytes ({total_payload_bytes})"
    );

    let pcap_bytes = device_node
        .get_property("data")
        .and_then(Property::bytes)
        .expect("device data bytes property");
    let records = parse_pcap(pcap_bytes);
    assert_eq!(records.len(), expected_packets.len());

    let mut previous_timestamp = (0u32, 0u32);
    for (record, (expected_received, expected_indicator, expected_payload)) in
        records.iter().zip(expected_packets.iter())
    {
        let expected_pcap_len =
            u32::try_from(expected_payload.len() + PCAP_H4_PHDR_LEN).expect("len fits u32");
        assert!(
            record.timestamp_micros < MICROS_PER_SECOND,
            "microsecond timestamp out of range: {}",
            record.timestamp_micros
        );
        let current_timestamp = (record.timestamp_seconds, record.timestamp_micros);
        assert!(
            current_timestamp >= previous_timestamp,
            "PCAP record timestamps went backwards: {current_timestamp:?} < {previous_timestamp:?}"
        );
        previous_timestamp = current_timestamp;
        assert_eq!(record.included_length, expected_pcap_len);
        assert_eq!(record.original_length, expected_pcap_len);
        assert_eq!(record.is_received, *expected_received);
        assert_eq!(record.h4_indicator, *expected_indicator);
        assert_eq!(record.payload.as_slice(), *expected_payload);
    }

    drop(observer);
    drop(snoop_client);
    env.destroy().await;
}

/// Verifies multi-device `host_device` filtering (`Some("dev-a")` vs `None`) and SCO
/// (`SynchronousData`) packet capture using local mock vendor instances.
#[fuchsia::test]
async fn multi_device_filtering_and_sco() {
    let mut env = MockSnoopRealm::create(None).await;

    let snoop_a = env.connect_snoop();
    let mut observer_a = start_observer(&snoop_a, true, Some(DEVICE_A_NAME));
    let snoop_all = env.connect_snoop();
    let mut observer_all = start_observer(&snoop_all, true, None);

    let sco_tx = vec![0x01, 0x02, 0x03, 0x04];
    let sco_rx = vec![0x05, 0x06, 0x07];
    let dev_b_event = vec![0x0e, 0x01, 0xaa];
    let dev_a_fence_cmd = vec![0x03, 0x0c, 0x00];

    inject_and_ack_snoop_packet(
        env.dev_a(),
        1,
        PacketDirection::HostToController,
        HardwareSnoopPacket::Sco(sco_tx.clone()),
    )
    .await;

    // Drain both observers concurrently to avoid an AB-BA deadlock against `bt-snoop`'s
    // single-task `select!` loop if `bt-snoop` services `snoop_all`'s `Start` before `snoop_a`'s
    // (since `handle_client_request` awaits `client.observe().await` inline while dumping).
    let (a_first, all_first) = futures::future::join(
        read_observed_packets(&mut observer_a, 1),
        read_observed_packets(&mut observer_all, 1),
    )
    .await;
    let expected_sco_tx =
        [ExpectedPacket::new(DEVICE_A_NAME, false, PacketFormat::SynchronousData, &sco_tx)];
    assert_packets_match(&a_first, &expected_sco_tx);
    assert_packets_match(&all_first, &expected_sco_tx);

    // Both observers are now registered as live subscribers in `SubscriptionManager`.
    inject_and_ack_snoop_packet(
        env.dev_a(),
        2,
        PacketDirection::ControllerToHost,
        HardwareSnoopPacket::Sco(sco_rx.clone()),
    )
    .await;
    inject_and_ack_snoop_packet(
        env.dev_b(),
        1,
        PacketDirection::ControllerToHost,
        HardwareSnoopPacket::Event(dev_b_event.clone()),
    )
    .await;

    let all_live = read_observed_packets(&mut observer_all, 2).await;
    assert_packets_match(
        &all_live,
        &[
            ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::SynchronousData, &sco_rx),
            ExpectedPacket::new(DEVICE_B_NAME, true, PacketFormat::Event, &dev_b_event),
        ],
    );

    // Send a trailing fence packet on `dev-a`; receiving it on `observer_a` proves `dev-b`'s
    // packet was filtered out without relying on a sleep.
    inject_and_ack_snoop_packet(
        env.dev_a(),
        3,
        PacketDirection::HostToController,
        HardwareSnoopPacket::Command(dev_a_fence_cmd.clone()),
    )
    .await;

    let a_live = read_observed_packets(&mut observer_a, 2).await;
    assert_packets_match(
        &a_live,
        &[
            ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::SynchronousData, &sco_rx),
            ExpectedPacket::new(DEVICE_A_NAME, false, PacketFormat::Command, &dev_a_fence_cmd),
        ],
    );
    let all_fence = read_observed_packets(&mut observer_all, 1).await;
    assert_packets_match(
        &all_fence,
        &[ExpectedPacket::new(DEVICE_A_NAME, false, PacketFormat::Command, &dev_a_fence_cmd)],
    );

    let dumped_b = dump_packets(&env.realm, Some(DEVICE_B_NAME)).await;
    assert_packets_match(
        &dumped_b,
        &[ExpectedPacket::new(DEVICE_B_NAME, true, PacketFormat::Event, &dev_b_event)],
    );

    drop(observer_a);
    drop(observer_all);
    drop(snoop_a);
    drop(snoop_all);
    env.destroy().await;
}

/// Verifies end-to-end controller crash-dump collection, Firmware/Feedback crash reporting,
/// and redaction of stored crash event payloads while preserving non-crash packets.
#[fuchsia::test]
async fn crash_dump_reporting_and_redaction() {
    const CRASH_PROGRAM_NAME: &str = "bt-test-controller";
    const CRASH_SIGNATURE: &str = "bluetooth-test-crash";
    const CRASH_PREFIX: [u8; 2] = [0x1b, 0x03];

    let crash_params_a = VendorCrashParameters {
        crash_events: Some(vec![CRASH_PREFIX.to_vec()]),
        program_name: Some(CRASH_PROGRAM_NAME.to_owned()),
        crash_signature: Some(CRASH_SIGNATURE.to_owned()),
        ..Default::default()
    };

    let mut env = MockSnoopRealm::create(Some(crash_params_a)).await;

    let snoop_a = env.connect_snoop();
    let mut observer_a = start_observer(&snoop_a, true, Some(DEVICE_A_NAME));

    let non_crash_vendor_event = vec![0xff, 0x03, 0x1b, 0x04, 0x99];
    inject_and_ack_snoop_packet(
        env.dev_a(),
        1,
        PacketDirection::ControllerToHost,
        HardwareSnoopPacket::Event(non_crash_vendor_event.clone()),
    )
    .await;
    let first_live = read_observed_packets(&mut observer_a, 1).await;
    assert_packets_match(
        &first_live,
        &[ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::Event, &non_crash_vendor_event)],
    );

    // Enqueue matching crash events with interleaved non-crash traffic back-to-back before
    // awaiting `AcknowledgePackets` so all four packets are buffered ahead of `bt-snoop`'s
    // 5-second debounce timer while a `CoreDumpCollector` is active.
    let crash_event_1 = vec![0xff, 0x05, 0x1b, 0x03, 0xca, 0xfe, 0x01];
    let interleaved_acl = vec![0x01, 0x20, 0x02, 0x00, 0xde, 0xad];
    let interleaved_vendor_event = vec![0xff, 0x03, 0x1b, 0x05, 0x77];
    let crash_event_2 = vec![0xff, 0x05, 0x1b, 0x03, 0xbe, 0xef, 0x02];
    send_snoop_packet(
        env.dev_a(),
        2,
        PacketDirection::ControllerToHost,
        HardwareSnoopPacket::Event(crash_event_1.clone()),
    );
    send_snoop_packet(
        env.dev_a(),
        3,
        PacketDirection::ControllerToHost,
        HardwareSnoopPacket::Acl(interleaved_acl.clone()),
    );
    send_snoop_packet(
        env.dev_a(),
        4,
        PacketDirection::ControllerToHost,
        HardwareSnoopPacket::Event(interleaved_vendor_event.clone()),
    );
    send_snoop_packet(
        env.dev_a(),
        5,
        PacketDirection::ControllerToHost,
        HardwareSnoopPacket::Event(crash_event_2.clone()),
    );
    for seq in 2..=5 {
        expect_snoop_ack(env.dev_a(), seq).await;
    }

    // Live subscribers are notified before `bt-snoop` redacts crash event payloads stored in
    // `PacketLogs`, so verify the observer receives the full unredacted payloads before closing
    // `dev-a`'s hardware `Snoop` channel to flush the core dump immediately.
    let live_packets = read_observed_packets(&mut observer_a, 4).await;
    assert_packets_match(
        &live_packets,
        &[
            ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::Event, &crash_event_1),
            ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::AclData, &interleaved_acl),
            ExpectedPacket::new(
                DEVICE_A_NAME,
                true,
                PacketFormat::Event,
                &interleaved_vendor_event,
            ),
            ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::Event, &crash_event_2),
        ],
    );
    env.close_dev_a();

    let (firmware_crash, feedback_report) = futures::future::join(
        env.firmware_rx.next().on_timeout(TEST_TIMEOUT, || {
            panic!("timed out waiting for fuchsia.firmware.crash.Reporter::Report")
        }),
        env.feedback_rx.next().on_timeout(TEST_TIMEOUT, || {
            panic!("timed out waiting for fuchsia.feedback.CrashReporter::FileReport")
        }),
    )
    .await;

    let feedback_report = feedback_report.expect("feedback crash report delivered");
    assert_eq!(feedback_report.program_name.as_deref(), Some(CRASH_PROGRAM_NAME));
    assert_eq!(feedback_report.crash_signature.as_deref(), Some(CRASH_SIGNATURE));
    assert_eq!(feedback_report.is_fatal, Some(false));

    let attachments = feedback_report.attachments.expect("crash report attachments present");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].key, CORE_DUMP_ATTACHMENT_KEY);
    let feedback_pcap: Vec<u8> = attachments[0]
        .value
        .vmo
        .read_to_vec(0, attachments[0].value.size)
        .expect("read feedback attachment VMO");

    let feedback_records = parse_pcap(&feedback_pcap);
    assert_eq!(feedback_records.len(), 2, "only matching crash events belong in core dump PCAP");
    for (record, expected_payload) in feedback_records.iter().zip([&crash_event_1, &crash_event_2])
    {
        let expected_len =
            u32::try_from(expected_payload.len() + PCAP_H4_PHDR_LEN).expect("len fits u32");
        assert!(record.is_received);
        assert_eq!(record.h4_indicator, H4_EVENT);
        assert_eq!(record.included_length, expected_len);
        assert_eq!(record.original_length, expected_len);
        assert_eq!(&record.payload, expected_payload);
    }

    let firmware_crash = firmware_crash.expect("firmware crash report delivered");
    assert_eq!(firmware_crash.subsystem_name.as_deref(), Some("bluetooth"));
    assert_eq!(firmware_crash.reason.as_deref(), Some(CRASH_SIGNATURE));
    assert!(firmware_crash.timestamp.is_some());
    let firmware_vmo = firmware_crash.crash_dump.expect("firmware crash dump VMO present");
    let firmware_size = firmware_vmo.get_content_size().expect("firmware VMO content size");
    let firmware_pcap: Vec<u8> =
        firmware_vmo.read_to_vec(0, firmware_size).expect("read firmware crash VMO");
    assert_eq!(firmware_pcap, feedback_pcap);

    // Subsequent historical dump for `dev-a` must retain all non-crash packets (both before and
    // interleaved during crash collection) unredacted while truncating both crash events to their
    // 2-byte HCI event header (preserving original payload length).
    let dumped_a = dump_packets(&env.realm, Some(DEVICE_A_NAME)).await;
    assert_packets_match(
        &dumped_a,
        &[
            ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::Event, &non_crash_vendor_event),
            ExpectedPacket::with_original_length(
                DEVICE_A_NAME,
                true,
                PacketFormat::Event,
                &crash_event_1[..HCI_EVENT_HEADER_SIZE],
                crash_event_1.len(),
            ),
            ExpectedPacket::new(DEVICE_A_NAME, true, PacketFormat::AclData, &interleaved_acl),
            ExpectedPacket::new(
                DEVICE_A_NAME,
                true,
                PacketFormat::Event,
                &interleaved_vendor_event,
            ),
            ExpectedPacket::with_original_length(
                DEVICE_A_NAME,
                true,
                PacketFormat::Event,
                &crash_event_2[..HCI_EVENT_HEADER_SIZE],
                crash_event_2.len(),
            ),
        ],
    );

    drop(observer_a);
    drop(snoop_a);
    env.destroy().await;
}
