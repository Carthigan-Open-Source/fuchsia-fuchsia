// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdf_component::{Driver, DriverContext, DriverError, Node, ParentProperty, driver_register};
use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_endpoint as fusb_endpoint;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fidl_fuchsia_hardware_usb_request as fusb_request;
use fuchsia_async as fasync;
use futures::channel::{mpsc, oneshot};
use futures::future::join;
use futures::{FutureExt, StreamExt, TryStreamExt};
use log::{debug, error, info, warn};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use usb::descriptors::{
    Descriptor, EndpointDescriptor, EndpointDescriptorBuilder, InterfaceDescriptorBuilder,
    serialize_descriptors,
};
use usb::{
    AlternateSetting, EndpointAddress, InterfaceNumber, MaxPacketSize, PollingInterval,
    SetupRequestType, StringDescriptorIndex, VmoId,
};
use zerocopy::{FromBytes as _, little_endian};
use zx::Status;

pub const DEFAULT_VMO_SIZE: u64 = 65536;

// USB Zero Function Specific Constants
const USB_ZERO_NUM_INTERFACES: u8 = 1;
const USB_ZERO_DEFAULT_MAX_PACKET_SIZE: MaxPacketSize = MaxPacketSize::HIGH_SPEED_BULK;
// 1 High-/Super-Speed microframe (125 us, bInterval = 1).
const USB_ZERO_INTERRUPT_INTERVAL: PollingInterval =
    PollingInterval::from_hs_microframes(1).unwrap();

const USB_ZERO_OUT_VMO_ID: VmoId = VmoId::new(1);
const USB_ZERO_IN_VMO_ID: VmoId = VmoId::new(100);

const QUEUE_DEPTH: usize = 32;
/// Bulk loopback pre-buffers `LOOPBACK_OUT_DEPTH` (16) OUT requests while reserving an equal
/// number of spare slots for in-flight IN transfers, yielding a `LOOPBACK_POOL_DEPTH` (32 × 64 KiB
/// = 2 MiB) shared pool. Keeping each endpoint at 2 MiB / 32 VMOs preserves 50% of
/// `EndpointServer`'s 4 MiB / 64-VMO quota so full-batch deferred unpins across fast resets or
/// reconfigurations never hit quota errors, while matching `SourceSink`'s per-endpoint pin/VMAR
/// footprint.
const LOOPBACK_OUT_DEPTH: usize = QUEUE_DEPTH / 2;
const LOOPBACK_POOL_DEPTH: usize = LOOPBACK_OUT_DEPTH * 2;

// Interrupt pipes carry at most one 512-byte packet per (micro)frame, so they use a much smaller
// request pool than bulk pipes. 32 KiB still holds 64 High-Speed packets per request and leaves
// room for the scatter-gather regions used by the loopback tests.
const INTERRUPT_QUEUE_DEPTH: usize = 8;
const INTERRUPT_VMO_SIZE: u64 = 32768;

const SG_IN_SHORT_ZLP_FLAG: u16 = 1;
const SG_TARGET_BULK: u16 = 0;
const SG_TARGET_INTERRUPT: u16 = 1;

const USB_ZERO_WRITE_PAYLOAD: &[u8] = &[0xDE, 0xAD, 0xBE, 0xEF];
const USB_ZERO_READ_PAYLOAD: &[u8] = &[0x12, 0x34, 0x56, 0x78];

#[derive(Copy, Clone, Debug, PartialEq, Eq, enumn::N)]
#[repr(u8)]
pub enum VendorRequest {
    SetStall = 0x50,
    ClearStall = 0x51,
    ConfigureEndpoint = 0x52,
    DisableEndpoint = 0x53,
    ConnectEndpoint = 0x54,
    Deconfigure = 0x55,
    WritePayload = 0x56,
    ReadPayload = 0x57,
    SetTestMode = 0x58,
    GetTestMode = 0x59,
    // Loopback control transfer requests matching the Linux usbtest runner
    // (drivers/usb/misc/usbtest.c) and f_sourcesink gadget driver:
    // 0x5b is control write (OUT), 0x5c is control read (IN).
    ControlLoopbackOut = 0x5b,
    ControlLoopbackIn = 0x5c,
    ConfigureScatterGather = 0x5d,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ScatterGatherRegion {
    offset: u64,
    size: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ScatterGatherConfig {
    out_regions: Vec<ScatterGatherRegion>,
    in_regions: Vec<ScatterGatherRegion>,
    in_short_zlp: bool,
    in_flight_out: usize,
    requeue_on_cancel: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ControlRequest {
    Vendor(VendorRequest),
    Standard(fusb_descriptor::StandardRequest),
}

impl ControlRequest {
    fn parse(request_type: SetupRequestType, b_request: u8) -> Result<Self, Status> {
        match request_type.request_type() {
            fusb_descriptor::RequestType::Standard => Ok(ControlRequest::Standard(
                fusb_descriptor::StandardRequest::from_primitive_allow_unknown(b_request),
            )),
            fusb_descriptor::RequestType::Vendor => {
                VendorRequest::n(b_request).map(ControlRequest::Vendor).ok_or(Status::NOT_SUPPORTED)
            }
            _ => Err(Status::NOT_SUPPORTED),
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, enumn::N)]
#[repr(u8)]
pub enum TestMode {
    #[default]
    SourceSink = 0,
    Loopback = 1,
}

impl TryFrom<u8> for TestMode {
    type Error = Status;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        TestMode::n(value).ok_or(Status::INVALID_ARGS)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum PipeType {
    Bulk,
    Interrupt,
}

impl PipeType {
    /// Returns the number of requests kept queued on each endpoint of this pipe.
    fn queue_depth(self) -> usize {
        match self {
            Self::Bulk => QUEUE_DEPTH,
            Self::Interrupt => INTERRUPT_QUEUE_DEPTH,
        }
    }

    /// Returns the number of shared VMOs registered across OUT and IN endpoints in Loopback mode.
    fn loopback_pool_depth(self) -> usize {
        match self {
            Self::Bulk => LOOPBACK_POOL_DEPTH,
            Self::Interrupt => INTERRUPT_QUEUE_DEPTH * 2,
        }
    }

    fn loopback_out_depth(self) -> usize {
        match self {
            Self::Bulk => LOOPBACK_OUT_DEPTH,
            Self::Interrupt => INTERRUPT_QUEUE_DEPTH,
        }
    }

    /// Returns the size of each request VMO registered on this pipe's endpoints.
    fn vmo_size(self) -> u64 {
        match self {
            Self::Bulk => DEFAULT_VMO_SIZE,
            Self::Interrupt => INTERRUPT_VMO_SIZE,
        }
    }

    fn request_info(self) -> fusb_request::RequestInfo {
        match self {
            Self::Bulk => fusb_request::RequestInfo::Bulk(fusb_request::BulkRequestInfo::default()),
            Self::Interrupt => {
                fusb_request::RequestInfo::Interrupt(fusb_request::InterruptRequestInfo::default())
            }
        }
    }

    fn max_packet_size_for_speed(self, speed: fusb_descriptor::UsbSpeed) -> MaxPacketSize {
        match self {
            Self::Bulk => match speed {
                fusb_descriptor::UsbSpeed::Full => MaxPacketSize::FULL_SPEED_BULK,
                fusb_descriptor::UsbSpeed::High => MaxPacketSize::HIGH_SPEED_BULK,
                fusb_descriptor::UsbSpeed::Super | fusb_descriptor::UsbSpeed::EnhancedSuper => {
                    MaxPacketSize::SUPER_SPEED_BULK
                }
                _ => MaxPacketSize::HIGH_SPEED_BULK,
            },
            Self::Interrupt => {
                // The static USB configuration descriptor advertises wMaxPacketSize = 512 for
                // interrupt endpoints. Unlike SuperSpeed bulk endpoints, for which the USB 3.2
                // specification requires wMaxPacketSize = 1024, 512 is spec-valid for
                // interrupt endpoints at both High-Speed and SuperSpeed and matches the static
                // descriptor.
                match speed {
                    fusb_descriptor::UsbSpeed::Low => MaxPacketSize::LOW_SPEED_MAX,
                    fusb_descriptor::UsbSpeed::Full => MaxPacketSize::FULL_SPEED_BULK,
                    fusb_descriptor::UsbSpeed::High
                    | fusb_descriptor::UsbSpeed::Super
                    | fusb_descriptor::UsbSpeed::EnhancedSuper => USB_ZERO_DEFAULT_MAX_PACKET_SIZE,
                    _ => USB_ZERO_DEFAULT_MAX_PACKET_SIZE,
                }
            }
        }
    }

    fn endpoint_configuration(
        self,
        speed: fusb_descriptor::UsbSpeed,
    ) -> fusb_function::EndpointConfiguration {
        let max_packet_size = self.max_packet_size_for_speed(speed);
        let (ep_type, interval, w_bytes_per_interval) = match self {
            Self::Bulk => (fusb_descriptor::EndpointType::Bulk, PollingInterval::UNUSED, 0),
            Self::Interrupt => (
                fusb_descriptor::EndpointType::Interrupt,
                USB_ZERO_INTERRUPT_INTERVAL,
                max_packet_size.max_packet_bytes(),
            ),
        };
        let super_speed_companion = matches!(
            speed,
            fusb_descriptor::UsbSpeed::Super | fusb_descriptor::UsbSpeed::EnhancedSuper
        )
        .then_some(fusb_function::SuperSpeedEndpointCompanionDescriptor {
            b_max_burst: 0,
            bm_attributes: 0,
            w_bytes_per_interval,
        });
        fusb_function::EndpointConfiguration {
            descriptor: Some(fusb_function::EndpointDescriptor {
                bm_attributes: ep_type.into_primitive(),
                w_max_packet_size: max_packet_size.get(),
                b_interval: interval.get(),
            }),
            super_speed_companion,
            ..Default::default()
        }
    }
}

enum EndpointTasks {
    Loopback {
        task: fasync::Task<()>,
        requeue_rx: mpsc::UnboundedReceiver<usize>,
        replenish_tx: mpsc::UnboundedSender<oneshot::Sender<()>>,
    },
    SourceSink(fasync::Task<()>, fasync::Task<()>),
}

struct EndpointPair {
    ep_in: fusb_endpoint::EndpointProxy,
    ep_in_addr: EndpointAddress,
    ep_out: fusb_endpoint::EndpointProxy,
    ep_out_addr: EndpointAddress,
}

struct PipeState {
    pipe_type: PipeType,
    ep_in: fusb_endpoint::EndpointProxy,
    ep_in_addr: EndpointAddress,
    ep_out: fusb_endpoint::EndpointProxy,
    ep_out_addr: EndpointAddress,
    registered_vmo_count: usize,
    tasks: Option<EndpointTasks>,
    sg_config: Rc<RefCell<ScatterGatherConfig>>,
}

impl PipeState {
    fn new(pipe_type: PipeType, eps: EndpointPair) -> Self {
        Self {
            pipe_type,
            ep_in: eps.ep_in,
            ep_in_addr: eps.ep_in_addr,
            ep_out: eps.ep_out,
            ep_out_addr: eps.ep_out_addr,
            registered_vmo_count: 0,
            tasks: None,
            sg_config: Rc::new(RefCell::new(ScatterGatherConfig::default())),
        }
    }

    fn endpoint_addrs(&self) -> [EndpointAddress; 2] {
        [self.ep_in_addr, self.ep_out_addr]
    }

    fn endpoints(&self) -> [(EndpointAddress, &fusb_endpoint::EndpointProxy); 2] {
        [(self.ep_in_addr, &self.ep_in), (self.ep_out_addr, &self.ep_out)]
    }

    fn is_active(&self) -> bool {
        self.registered_vmo_count > 0 || self.tasks.is_some()
    }
}

struct UsbZeroFunction {
    // Stored to keep the driver node handle alive per Fuchsia component driver lifecycle rules.
    _node: Node,
    // Stored to keep the driver execution scope and spawned background tasks alive per Fuchsia
    // component driver lifecycle rules.
    _scope: fasync::Scope,
}

struct UsbZeroFunctionDevice {
    function_client: fusb_function::UsbFunctionProxy,
    bulk: PipeState,
    /// `None` if usb-peripheral could not allocate interrupt endpoints.
    interrupt: Option<PipeState>,
    interface_num: InterfaceNumber,
    is_configured: bool,
    mode: TestMode,
    speed: Option<fusb_descriptor::UsbSpeed>,
    stalled_endpoints: Vec<EndpointAddress>,
    control_loopback_buf: Vec<u8>,
}

/// Returns the first integer `fuchsia.usb.PROTOCOL` property among the parent node
/// properties, if any.
pub(crate) fn get_usb_protocol<'a>(
    properties: impl IntoIterator<Item = ParentProperty<'a>>,
) -> Option<u32> {
    properties.into_iter().find_map(|property| {
        if property.key == bind_fuchsia_usb::PROTOCOL { property.value.as_int() } else { None }
    })
}

driver_register!(UsbZeroFunction);

impl Driver for UsbZeroFunction {
    const NAME: &str = "usb-zero-function";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let node = context.take_node()?;
        let scope = fasync::Scope::new_with_name("driver");

        info!("Starting usb-zero-function");

        let protocol = get_usb_protocol(context.node_properties()).unwrap_or(1);
        let initial_mode = match protocol {
            2 => TestMode::Loopback,
            _ => TestMode::SourceSink,
        };
        let mode_string = match initial_mode {
            TestMode::SourceSink => "source and sink data",
            TestMode::Loopback => "loop input to output",
        };
        info!(
            "UsbZeroFunctionDriver starting with initial mode {:?} ({})",
            initial_mode, mode_string
        );

        let function_client = context
            .incoming
            .service_marker(fusb_function::UsbFunctionServiceMarker)
            .connect()?
            .connect_to_device()
            .map_err(|e| {
                warn!("FIDL error: {:?}", e);
                Status::INTERNAL
            })?;

        let resources = alloc_resources_with_fallback(&function_client, mode_string).await?;
        let desc = interface_descriptor(&resources, protocol as u8);

        let (iface_client, iface_server) =
            fidl::endpoints::create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();

        function_client
            .configure(&desc, iface_client)
            .await
            .map_err(|e| {
                warn!("FIDL error: {:?}", e);
                Status::INTERNAL
            })?
            .map_err(Status::err_from_raw)?;

        let function_client_clone = function_client.clone();
        let AllocatedResources { interface_num, bulk, interrupt, .. } = resources;
        scope.spawn_local(async move {
            let mut device = UsbZeroFunctionDevice::new(
                function_client_clone,
                bulk,
                interrupt,
                interface_num,
                initial_mode,
            );
            device.handle_requests(iface_server.into_stream()).await;
        });

        Ok(UsbZeroFunction { _node: node, _scope: scope })
    }

    async fn stop(self) {}
}

/// The interface, strings, and endpoints allocated from usb-peripheral.
struct AllocatedResources {
    interface_num: InterfaceNumber,
    interface_str_idx: StringDescriptorIndex,
    bulk: EndpointPair,
    /// `None` if usb-peripheral could not provide interrupt endpoints.
    interrupt: Option<EndpointPair>,
}

/// Allocates one interface, a Bulk IN/OUT endpoint pair and, if `with_interrupt` is set, an
/// Interrupt IN/OUT endpoint pair.
async fn alloc_resources(
    function_client: &fusb_function::UsbFunctionProxy,
    interface_string: &str,
    with_interrupt: bool,
) -> Result<AllocatedResources, Status> {
    let mut ep_types = vec![
        (
            fusb_descriptor::EndpointDirection::In,
            fusb_endpoint::EndpointInfo::Bulk(Default::default()),
        ),
        (
            fusb_descriptor::EndpointDirection::Out,
            fusb_endpoint::EndpointInfo::Bulk(Default::default()),
        ),
    ];
    if with_interrupt {
        ep_types.extend([
            (
                fusb_descriptor::EndpointDirection::In,
                fusb_endpoint::EndpointInfo::Interrupt(Default::default()),
            ),
            (
                fusb_descriptor::EndpointDirection::Out,
                fusb_endpoint::EndpointInfo::Interrupt(Default::default()),
            ),
        ]);
    }
    let mut ep_clients = Vec::with_capacity(ep_types.len());
    let mut ep_resources = Vec::with_capacity(ep_types.len());
    for (direction, ep_info) in ep_types {
        let (client, server) = fidl::endpoints::create_endpoints::<fusb_endpoint::EndpointMarker>();
        ep_clients.push(client);
        ep_resources.push(fusb_function::EndpointResource {
            direction,
            endpoint: Some(server),
            ep_info,
            max_packet_size: u32::from(USB_ZERO_DEFAULT_MAX_PACKET_SIZE.max_packet_bytes()),
        });
    }

    let (interfaces, ep_addrs, string_indices) = function_client
        .alloc_resources(USB_ZERO_NUM_INTERFACES, ep_resources, &[interface_string.to_string()])
        .await
        .map_err(|e| {
            warn!("FIDL error: {:?}", e);
            Status::INTERNAL
        })?
        .map_err(Status::err_from_raw)?;

    // The allocation succeeded, so malformed responses below are reported as INTERNAL rather
    // than NO_RESOURCES, which would make alloc_resources_with_fallback() allocate again.
    let &[interface_num] = interfaces.as_slice() else {
        error!("Invalid interfaces length from AllocResources");
        return Err(Status::INTERNAL);
    };
    let interface_num = InterfaceNumber::new(interface_num);
    if ep_addrs.len() != ep_clients.len() {
        error!("Invalid endpoints length from AllocResources");
        return Err(Status::INTERNAL);
    }
    let interface_str_idx =
        string_indices.first().copied().map(StringDescriptorIndex::new).unwrap_or_default();

    let mut eps = ep_clients.into_iter().zip(ep_addrs);
    let mut next_pair = || -> Result<EndpointPair, Status> {
        let (Some((ep_in_client, ep_in_addr)), Some((ep_out_client, ep_out_addr))) =
            (eps.next(), eps.next())
        else {
            return Err(Status::INTERNAL);
        };
        let ep_in_addr = EndpointAddress::try_from(ep_in_addr).map_err(|_| Status::INTERNAL)?;
        let ep_out_addr = EndpointAddress::try_from(ep_out_addr).map_err(|_| Status::INTERNAL)?;
        if ep_in_addr.direction() != fusb_descriptor::EndpointDirection::In
            || ep_out_addr.direction() != fusb_descriptor::EndpointDirection::Out
        {
            error!("Invalid endpoint direction bits assigned");
            return Err(Status::INTERNAL);
        }
        Ok(EndpointPair {
            ep_in: ep_in_client.into_proxy(),
            ep_in_addr,
            ep_out: ep_out_client.into_proxy(),
            ep_out_addr,
        })
    };
    let bulk = next_pair()?;
    let interrupt = if with_interrupt { Some(next_pair()?) } else { None };
    Ok(AllocatedResources { interface_num, interface_str_idx, bulk, interrupt })
}

/// Allocates Bulk and Interrupt endpoint pairs, falling back to the Bulk pair alone if
/// usb-peripheral runs out of endpoints.
///
/// usb-peripheral allocates the endpoints of all functions in all configurations from one pool,
/// and some controllers cannot fit interrupt endpoints for every function. For example, DWC2
/// boards with three 512-byte IN FIFOs cannot fit two usb-zero-function instances with interrupt
/// endpoints ("sourcesink;loopback"). A failed AllocResources call is rolled back, so it can
/// simply be retried.
//
// TODO(https://fxbug.dev/591945890): Reusing endpoints across configurations in usb-peripheral
// would let "sourcesink;loopback" keep interrupt endpoints in both configurations.
// TODO(https://fxbug.dev/591945257): usb-peripheral serves AllocResources first come, first
// served, so in a composite configuration such as "cdc,sourcesink" this function can take
// endpoints that a later function without a fallback needs.
async fn alloc_resources_with_fallback(
    function_client: &fusb_function::UsbFunctionProxy,
    interface_string: &str,
) -> Result<AllocatedResources, Status> {
    match alloc_resources(function_client, interface_string, true).await {
        Err(Status::NO_RESOURCES) => {
            warn!(
                "{}: Not enough endpoints for Interrupt IN/OUT; exposing Bulk IN/OUT only",
                interface_string
            );
            alloc_resources(function_client, interface_string, false).await
        }
        result => result,
    }
}

/// Returns a USB endpoint descriptor advertising `USB_ZERO_DEFAULT_MAX_PACKET_SIZE`.
fn endpoint_descriptor(
    endpoint_address: EndpointAddress,
    transfer_type: fusb_descriptor::EndpointType,
    interval: PollingInterval,
) -> EndpointDescriptor {
    EndpointDescriptorBuilder {
        endpoint_address,
        transfer_type,
        max_packet_size: USB_ZERO_DEFAULT_MAX_PACKET_SIZE,
        interval,
    }
    .build()
}

/// Builds the interface descriptor and the endpoint descriptors of all allocated endpoints.
fn interface_descriptor(resources: &AllocatedResources, protocol: u8) -> Vec<u8> {
    let mut ep_descs = vec![
        endpoint_descriptor(
            resources.bulk.ep_in_addr,
            fusb_descriptor::EndpointType::Bulk,
            PollingInterval::UNUSED,
        ),
        endpoint_descriptor(
            resources.bulk.ep_out_addr,
            fusb_descriptor::EndpointType::Bulk,
            PollingInterval::UNUSED,
        ),
    ];
    if let Some(intr) = &resources.interrupt {
        for ep_addr in [intr.ep_in_addr, intr.ep_out_addr] {
            ep_descs.push(endpoint_descriptor(
                ep_addr,
                fusb_descriptor::EndpointType::Interrupt,
                USB_ZERO_INTERRUPT_INTERVAL,
            ));
        }
    }
    let interface = InterfaceDescriptorBuilder {
        interface_number: resources.interface_num,
        alternate_setting: AlternateSetting::DEFAULT,
        num_endpoints: u8::try_from(ep_descs.len()).expect("endpoint count fits in u8"),
        interface_class: fusb_descriptor::UsbClass::Vendor,
        interface_subclass: 0,
        interface_protocol: protocol,
        interface_str_idx: resources.interface_str_idx,
    }
    .build();
    serialize_descriptors(
        std::iter::once(&interface as &dyn Descriptor)
            .chain(ep_descs.iter().map(|d| d as &dyn Descriptor)),
    )
}

fn validate_vendor_out_request(
    setup: &fusb_descriptor::UsbSetup,
    write: &[u8],
) -> Result<EndpointAddress, Status> {
    let request_type = SetupRequestType::from_raw(setup.bm_request_type);
    if request_type.direction() != fusb_descriptor::EndpointDirection::Out
        || setup.w_length != 0
        || !write.is_empty()
    {
        return Err(Status::INVALID_ARGS);
    }
    u8::try_from(setup.w_value)
        .ok()
        .and_then(|raw| EndpointAddress::try_from(raw).ok())
        .ok_or(Status::INVALID_ARGS)
}

fn is_expected_disconnect_status(status: Status) -> bool {
    matches!(status, Status::PEER_CLOSED | Status::CANCELED | Status::IO_NOT_PRESENT)
}

async fn configure_ep(
    function_client: &fusb_function::UsbFunctionProxy,
    ep_addr: EndpointAddress,
    ep_config: &fusb_function::EndpointConfiguration,
) -> Result<(), Status> {
    function_client
        .configure_endpoint(ep_addr.get(), ep_config)
        .await
        .map_err(|e| {
            warn!("FIDL error: {:?}", e);
            Status::INTERNAL
        })?
        .map_err(Status::err_from_raw)
}

impl UsbZeroFunctionDevice {
    fn new(
        function_client: fusb_function::UsbFunctionProxy,
        bulk_eps: EndpointPair,
        intr_eps: Option<EndpointPair>,
        interface_num: InterfaceNumber,
        mode: TestMode,
    ) -> Self {
        Self {
            function_client,
            bulk: PipeState::new(PipeType::Bulk, bulk_eps),
            interrupt: intr_eps.map(|eps| PipeState::new(PipeType::Interrupt, eps)),
            interface_num,
            is_configured: false,
            mode,
            speed: None,
            stalled_endpoints: Vec::new(),
            control_loopback_buf: Vec::new(),
        }
    }

    fn pipes(&self) -> impl Iterator<Item = &PipeState> {
        std::iter::once(&self.bulk).chain(self.interrupt.as_ref())
    }

    fn pipes_mut(&mut self) -> impl Iterator<Item = &mut PipeState> {
        std::iter::once(&mut self.bulk).chain(self.interrupt.as_mut())
    }

    fn interface_endpoint_addrs(&self) -> Vec<EndpointAddress> {
        self.pipes().flat_map(PipeState::endpoint_addrs).collect()
    }

    /// Returns whether `ep_addr` is one of this interface's endpoints.
    fn has_endpoint(&self, ep_addr: EndpointAddress) -> bool {
        self.pipes().any(|p| p.endpoint_addrs().contains(&ep_addr))
    }

    /// Returns the type of the pipe that owns `ep_addr`, defaulting to `PipeType::Bulk` for
    /// addresses outside this interface.
    fn pipe_type_for_endpoint(&self, ep_addr: EndpointAddress) -> PipeType {
        self.pipes()
            .find(|p| p.endpoint_addrs().contains(&ep_addr))
            .map_or(PipeType::Bulk, |p| p.pipe_type)
    }

    /// Resets the halt state and data toggle for all endpoints associated with this interface,
    /// per USB 2.0 Specification §9.4.10.
    async fn reset_interface_endpoints(&mut self) {
        if !self.is_configured {
            self.stalled_endpoints.clear();
            return;
        }
        for ep_addr in self.interface_endpoint_addrs() {
            if let Err(e) = self.clear_endpoint_stall(ep_addr).await {
                warn!("Failed to clear endpoint stall for {ep_addr}: {e:?}");
            }
        }
    }

    /// Handles USB Chapter 9 SetInterface requests (both control and FIDL).
    /// Each usb-zero-function instance operates in a fixed mode (SourceSink or Loopback)
    /// under alternate setting 0. Setting alternate setting 0 resets endpoint halts and
    /// data toggles per USB 2.0 §9.4.10. Alternate settings != 0 are rejected.
    async fn handle_set_interface(
        &mut self,
        interface: InterfaceNumber,
        alt_setting: AlternateSetting,
    ) -> Result<(), Status> {
        if interface != self.interface_num || alt_setting != AlternateSetting::DEFAULT {
            return Err(Status::NOT_SUPPORTED);
        }
        self.reset_interface_endpoints().await;
        Ok(())
    }

    async fn cleanup_endpoints(&mut self) -> Result<(), Status> {
        let mut had_tasks = false;
        for pipe in self.pipes_mut() {
            match pipe.tasks.take() {
                Some(EndpointTasks::Loopback { task, .. }) => {
                    let _ = task.abort().await;
                    had_tasks = true;
                }
                Some(EndpointTasks::SourceSink(read_task, write_task)) => {
                    let _ = join(read_task.abort(), write_task.abort()).await;
                    had_tasks = true;
                }
                None => {}
            }
        }
        let was_active =
            self.is_configured || had_tasks || self.pipes().any(|p| p.registered_vmo_count > 0);
        self.is_configured = false;
        if was_active {
            for pipe in self.pipes() {
                for (ep_addr, ep) in pipe.endpoints() {
                    // Disconnect and teardown statuses are expected when peripheral/DCI tears down.
                    match ep.cancel_all().await {
                        Ok(Ok(())) => {}
                        Ok(Err(raw))
                            if is_expected_disconnect_status(Status::err_from_raw(raw)) => {}
                        Err(err) if err.is_closed() => {}
                        Ok(Err(raw)) => {
                            warn!(
                                "Failed to cancel requests on endpoint {ep_addr}: {:?}",
                                Status::err_from_raw(raw)
                            );
                        }
                        Err(err) => {
                            warn!("FIDL error canceling requests on endpoint {ep_addr}: {err:?}");
                        }
                    }
                }
            }
        }
        let mut disable_err: Option<Status> = None;
        for ep_addr in self.interface_endpoint_addrs() {
            // Disconnect and teardown statuses are expected when peripheral/DCI tears down.
            match self.function_client.disable_endpoint(ep_addr.get()).await {
                Ok(Ok(())) => {}
                Ok(Err(raw)) if is_expected_disconnect_status(Status::err_from_raw(raw)) => {}
                Err(err) if err.is_closed() => {}
                Ok(Err(raw)) => {
                    let status = Status::err_from_raw(raw);
                    warn!("Failed to disable endpoint {ep_addr}: {status:?}");
                    disable_err.get_or_insert(status);
                }
                Err(err) => {
                    warn!("FIDL error disabling endpoint {ep_addr}: {err:?}");
                    disable_err.get_or_insert(Status::INTERNAL);
                }
            }
        }
        for pipe in self.pipes_mut() {
            if pipe.registered_vmo_count > 0 {
                let count = pipe.registered_vmo_count;
                unregister_vmos(&pipe.ep_in, USB_ZERO_IN_VMO_ID, count).await;
                unregister_vmos(&pipe.ep_out, USB_ZERO_OUT_VMO_ID, count).await;
                pipe.registered_vmo_count = 0;
            }
        }
        if was_active {
            for pipe in self.pipes() {
                for (_ep_addr, ep) in pipe.endpoints() {
                    let mut events = ep.take_event_stream();
                    while let Some(Some(Ok(_))) = events.next().now_or_never() {}
                }
            }
        }
        for pipe in self.pipes() {
            let mut sg = pipe.sg_config.borrow_mut();
            sg.in_flight_out = 0;
            sg.requeue_on_cancel = false;
        }
        self.stalled_endpoints.clear();
        self.control_loopback_buf.clear();
        disable_err.map_or(Ok(()), Err)
    }

    async fn set_endpoint_stall(&mut self, ep_addr: EndpointAddress) -> Result<(), Status> {
        // EP0 (Control Endpoint) stall management is handled by hardware / driver stack
        // and cannot be stalled via this vendor request. Return INVALID_ARGS for EP0.
        if ep_addr.is_control() {
            return Err(Status::INVALID_ARGS);
        }
        self.function_client
            .endpoint_set_stall(ep_addr.get())
            .await
            .map_err(|e| {
                warn!("FIDL error setting stall: {:?}", e);
                Status::INTERNAL
            })?
            .map_err(Status::err_from_raw)?;
        if !self.stalled_endpoints.contains(&ep_addr) {
            self.stalled_endpoints.push(ep_addr);
        }
        Ok(())
    }

    async fn clear_endpoint_stall(&mut self, ep_addr: EndpointAddress) -> Result<(), Status> {
        // Clearing stall on EP0 is a no-op because EP0 stall status automatically resets upon the next setup packet.
        if ep_addr.is_control() {
            return Ok(());
        }
        self.function_client
            .endpoint_clear_stall(ep_addr.get())
            .await
            .map_err(|e| {
                warn!("FIDL error clearing stall: {:?}", e);
                Status::INTERNAL
            })?
            .map_err(Status::err_from_raw)?;
        self.stalled_endpoints.retain(|&addr| addr != ep_addr);
        Ok(())
    }

    /// Configures and activates the IN and OUT bulk endpoints and, if allocated, interrupt
    /// endpoints.
    async fn activate_endpoints(&self, speed: fusb_descriptor::UsbSpeed) -> Result<(), Status> {
        let mut configured_addrs: Vec<EndpointAddress> = Vec::new();
        for pipe in self.pipes() {
            let ep_config = pipe.pipe_type.endpoint_configuration(speed);
            for ep_addr in pipe.endpoint_addrs() {
                if let Err(e) = configure_ep(&self.function_client, ep_addr, &ep_config).await {
                    for prev_addr in configured_addrs {
                        let _ = self.function_client.disable_endpoint(prev_addr.get()).await;
                    }
                    return Err(e);
                }
                configured_addrs.push(ep_addr);
            }
        }
        Ok(())
    }

    async fn handle_set_configured(
        &mut self,
        configured: bool,
        speed: fusb_descriptor::UsbSpeed,
    ) -> Result<(), Status> {
        let disable_res = self.cleanup_endpoints().await;
        // Record the speed only once the endpoints are running so that a failed
        // configuration leaves the device fully unconfigured.
        self.is_configured = false;
        self.speed = None;
        if !configured {
            return disable_res;
        }
        disable_res?;

        self.activate_endpoints(speed).await?;

        let mode = self.mode;
        let mut start_err = None;
        for pipe in self.pipes_mut() {
            let res = match mode {
                TestMode::SourceSink => run_source_sink(
                    pipe.ep_in.clone(),
                    pipe.ep_out.clone(),
                    &mut pipe.registered_vmo_count,
                    pipe.pipe_type,
                )
                .await
                .map(|(read_task, write_task)| {
                    pipe.tasks = Some(EndpointTasks::SourceSink(read_task, write_task));
                }),
                TestMode::Loopback => {
                    let transfer_size = u64::from(
                        pipe.pipe_type.max_packet_size_for_speed(speed).max_packet_bytes(),
                    );
                    run_loopback(
                        pipe.ep_in.clone(),
                        pipe.ep_out.clone(),
                        &mut pipe.registered_vmo_count,
                        transfer_size,
                        pipe.sg_config.clone(),
                        pipe.pipe_type,
                    )
                    .await
                    .map(|(task, requeue_rx, replenish_tx)| {
                        pipe.tasks =
                            Some(EndpointTasks::Loopback { task, requeue_rx, replenish_tx });
                    })
                }
            };
            if let Err(e) = res {
                start_err = Some(e);
                break;
            }
        }

        if let Some(e) = start_err {
            let _ = self.cleanup_endpoints().await;
            return Err(e);
        }
        self.speed = Some(speed);
        Ok(())
    }

    async fn handle_vendor_request(
        &mut self,
        vendor_req: VendorRequest,
        setup: &fusb_descriptor::UsbSetup,
        write: &[u8],
    ) -> Result<Vec<u8>, Status> {
        let request_type = SetupRequestType::from_raw(setup.bm_request_type);
        // Vendor control requests must have Vendor type in bm_request_type
        if request_type.request_type() != fusb_descriptor::RequestType::Vendor {
            return Err(Status::INVALID_ARGS);
        }
        let direction = request_type.direction();
        match vendor_req {
            VendorRequest::SetStall => {
                let ep_addr = validate_vendor_out_request(setup, write)?;
                self.set_endpoint_stall(ep_addr).await?;
                Ok(Vec::new())
            }
            VendorRequest::ClearStall => {
                let ep_addr = validate_vendor_out_request(setup, write)?;
                self.clear_endpoint_stall(ep_addr).await?;
                Ok(Vec::new())
            }
            VendorRequest::ConfigureEndpoint => {
                let ep_addr = validate_vendor_out_request(setup, write)?;
                let speed = self.speed.unwrap_or(fusb_descriptor::UsbSpeed::High);
                let ep_config = self.pipe_type_for_endpoint(ep_addr).endpoint_configuration(speed);
                configure_ep(&self.function_client, ep_addr, &ep_config).await?;
                Ok(Vec::new())
            }
            VendorRequest::DisableEndpoint => {
                let ep_addr = validate_vendor_out_request(setup, write)?;
                self.function_client
                    .disable_endpoint(ep_addr.get())
                    .await
                    .map_err(|e| {
                        warn!("FIDL error disabling endpoint: {:?}", e);
                        Status::INTERNAL
                    })?
                    .map_err(Status::err_from_raw)?;
                Ok(Vec::new())
            }
            VendorRequest::ConnectEndpoint => {
                let ep_addr = validate_vendor_out_request(setup, write)?;
                // Create placeholder endpoint pair purely to test that core accepts connect_to_endpoint FIDL call.
                let (_ep_client, ep_server) =
                    fidl::endpoints::create_endpoints::<fusb_endpoint::EndpointMarker>();
                self.function_client
                    .connect_to_endpoint(ep_addr.get(), ep_server)
                    .await
                    .map_err(|e| {
                        warn!("FIDL error connecting to endpoint: {:?}", e);
                        Status::INTERNAL
                    })?
                    .map_err(Status::err_from_raw)?;
                Ok(Vec::new())
            }
            VendorRequest::Deconfigure => {
                if direction != fusb_descriptor::EndpointDirection::Out
                    || setup.w_length != 0
                    || !write.is_empty()
                {
                    return Err(Status::INVALID_ARGS);
                }
                let _ = self.cleanup_endpoints().await;
                self.function_client
                    .deconfigure()
                    .await
                    .map_err(|e| {
                        warn!("FIDL error deconfiguring: {:?}", e);
                        Status::INTERNAL
                    })?
                    .map_err(Status::err_from_raw)?;
                Ok(Vec::new())
            }
            VendorRequest::WritePayload => {
                if direction != fusb_descriptor::EndpointDirection::Out
                    || setup.w_length as usize != write.len()
                    || write != USB_ZERO_WRITE_PAYLOAD
                {
                    return Err(Status::INVALID_ARGS);
                }
                Ok(Vec::new())
            }
            VendorRequest::ReadPayload => {
                if direction != fusb_descriptor::EndpointDirection::In
                    || (setup.w_length as usize) < USB_ZERO_READ_PAYLOAD.len()
                    || !write.is_empty()
                {
                    return Err(Status::INVALID_ARGS);
                }
                Ok(USB_ZERO_READ_PAYLOAD.to_vec())
            }
            VendorRequest::SetTestMode => {
                // Dynamic mode switching is not supported; mode is fixed per configuration.
                Err(Status::NOT_SUPPORTED)
            }
            VendorRequest::GetTestMode => {
                if direction != fusb_descriptor::EndpointDirection::In
                    || setup.w_value != 0
                    || setup.w_length != 1
                    || !write.is_empty()
                {
                    return Err(Status::INVALID_ARGS);
                }
                Ok(vec![self.mode as u8])
            }
            VendorRequest::ControlLoopbackOut => {
                if direction != fusb_descriptor::EndpointDirection::Out
                    || setup.w_length != write.len() as u16
                {
                    return Err(Status::INVALID_ARGS);
                }
                self.control_loopback_buf = write.to_vec();
                Ok(Vec::new())
            }
            VendorRequest::ControlLoopbackIn => {
                if direction != fusb_descriptor::EndpointDirection::In || !write.is_empty() {
                    return Err(Status::INVALID_ARGS);
                }
                let len = std::cmp::min(setup.w_length as usize, self.control_loopback_buf.len());
                Ok(self.control_loopback_buf[..len].to_vec())
            }
            VendorRequest::ConfigureScatterGather => {
                if direction != fusb_descriptor::EndpointDirection::Out
                    || usize::from(setup.w_length) != write.len()
                {
                    return Err(Status::INVALID_ARGS);
                }
                let is_configured = self.is_configured;
                let mode = self.mode;
                let pipe = match setup.w_index {
                    SG_TARGET_BULK => &mut self.bulk,
                    SG_TARGET_INTERRUPT => self.interrupt.as_mut().ok_or(Status::NOT_SUPPORTED)?,
                    _ => return Err(Status::INVALID_ARGS),
                };
                let vmo_size = pipe.pipe_type.vmo_size();

                let mut new_config = if write.is_empty() {
                    ScatterGatherConfig::default()
                } else {
                    let (num_out, rest) = little_endian::U16::read_from_prefix(write)
                        .map_err(|_| Status::INVALID_ARGS)?;
                    let (num_in, mut rest) = little_endian::U16::read_from_prefix(rest)
                        .map_err(|_| Status::INVALID_ARGS)?;
                    let num_out = usize::from(num_out.get());
                    let num_in = usize::from(num_in.get());

                    let mut parse_regions =
                        |count: usize| -> Result<Vec<ScatterGatherRegion>, Status> {
                            let mut regions: Vec<ScatterGatherRegion> = Vec::with_capacity(count);
                            for _ in 0..count {
                                let (offset, next) = little_endian::U32::read_from_prefix(rest)
                                    .map_err(|_| Status::INVALID_ARGS)?;
                                let (size, next) = little_endian::U32::read_from_prefix(next)
                                    .map_err(|_| Status::INVALID_ARGS)?;
                                rest = next;
                                let offset = u64::from(offset.get());
                                let size = u64::from(size.get());
                                let Some(end) =
                                    offset.checked_add(size).filter(|&end| end <= vmo_size)
                                else {
                                    return Err(Status::INVALID_ARGS);
                                };
                                if size == 0
                                    || regions
                                        .iter()
                                        .any(|r| offset < r.offset + r.size && r.offset < end)
                                {
                                    return Err(Status::INVALID_ARGS);
                                }
                                regions.push(ScatterGatherRegion { offset, size });
                            }
                            Ok(regions)
                        };

                    let out_regions = parse_regions(num_out)?;
                    let in_regions = parse_regions(num_in)?;
                    if !rest.is_empty() {
                        return Err(Status::INVALID_ARGS);
                    }

                    ScatterGatherConfig {
                        out_regions,
                        in_regions,
                        in_short_zlp: (setup.w_value & SG_IN_SHORT_ZLP_FLAG) != 0,
                        in_flight_out: 0,
                        requeue_on_cancel: false,
                    }
                };

                if is_configured && mode == TestMode::Loopback {
                    let Some(EndpointTasks::Loopback { requeue_rx, replenish_tx, .. }) =
                        pipe.tasks.as_mut()
                    else {
                        return Err(Status::BAD_STATE);
                    };
                    let expected_requeued = {
                        let mut sg = pipe.sg_config.borrow_mut();
                        let in_flight = sg.in_flight_out;
                        new_config.in_flight_out = in_flight;
                        new_config.requeue_on_cancel = true;
                        *sg = new_config;
                        while requeue_rx.try_recv().is_ok() {}
                        in_flight
                    };
                    // Cancel ep_out first and wait for every in-flight OUT request to be
                    // re-queued under `new_config` before canceling ep_in; suppressing IN-driven
                    // OUT replenishment while `requeue_on_cancel` is true prevents freed IN slots
                    // from racing with `ep_out.cancel_all()` or satisfying `requeue_rx` early.
                    let _ = pipe.ep_out.cancel_all().await;
                    let mut requeued = 0;
                    while requeued < expected_requeued {
                        let Some(n) = requeue_rx.next().await else {
                            pipe.sg_config.borrow_mut().requeue_on_cancel = false;
                            return Err(Status::BAD_STATE);
                        };
                        requeued += n;
                    }
                    let _ = pipe.ep_in.cancel_all().await;
                    pipe.sg_config.borrow_mut().requeue_on_cancel = false;
                    // Ask the loopback task to drain the canceled IN completions and replenish
                    // ep_out back to full depth under `new_config` before returning to the host.
                    let (done_tx, done_rx) = oneshot::channel();
                    if replenish_tx.unbounded_send(done_tx).is_err() || done_rx.await.is_err() {
                        return Err(Status::BAD_STATE);
                    }
                } else {
                    *pipe.sg_config.borrow_mut() = new_config;
                }
                Ok(Vec::new())
            }
        }
    }

    fn validate_endpoint_feature_request(
        &self,
        setup: &fusb_descriptor::UsbSetup,
        write: &[u8],
    ) -> Result<EndpointAddress, Status> {
        let request_type = SetupRequestType::from_raw(setup.bm_request_type);
        if request_type.direction() != fusb_descriptor::EndpointDirection::Out
            || request_type.recipient() != fusb_descriptor::RequestRecipient::Endpoint
            || setup.w_value
                != fusb_descriptor::FeatureSelector::EndpointHalt.into_primitive() as u16
            || setup.w_length != 0
            || !write.is_empty()
        {
            return Err(Status::NOT_SUPPORTED);
        }
        let ep_addr = u8::try_from(setup.w_index)
            .ok()
            .and_then(|raw| EndpointAddress::try_from(raw).ok())
            .ok_or(Status::NOT_SUPPORTED)?;
        if !ep_addr.is_control() && (!self.is_configured || !self.has_endpoint(ep_addr)) {
            return Err(Status::NOT_SUPPORTED);
        }
        Ok(ep_addr)
    }

    async fn handle_control_request(
        &mut self,
        setup: &fusb_descriptor::UsbSetup,
        write: &[u8],
    ) -> Result<Vec<u8>, Status> {
        let request_type = SetupRequestType::from_raw(setup.bm_request_type);
        let recipient = request_type.recipient();
        let direction = request_type.direction();
        match ControlRequest::parse(request_type, setup.b_request)? {
            ControlRequest::Vendor(vendor_req) => {
                self.handle_vendor_request(vendor_req, setup, write).await
            }
            ControlRequest::Standard(req) => match req {
                fusb_descriptor::StandardRequest::GetStatus => {
                    if direction != fusb_descriptor::EndpointDirection::In
                        || setup.w_value != 0
                        || setup.w_length != 2
                        || !write.is_empty()
                    {
                        return Err(Status::NOT_SUPPORTED);
                    }
                    if recipient == fusb_descriptor::RequestRecipient::Endpoint
                        && let Ok(raw) = u8::try_from(setup.w_index)
                        && let Ok(ep_addr) = EndpointAddress::try_from(raw)
                    {
                        if self.has_endpoint(ep_addr) || ep_addr.is_control() {
                            let is_stalled = self.stalled_endpoints.contains(&ep_addr);
                            let status_word = u16::from(is_stalled);
                            Ok(status_word.to_le_bytes().to_vec())
                        } else {
                            Err(Status::NOT_SUPPORTED)
                        }
                    } else if (recipient == fusb_descriptor::RequestRecipient::Device
                        && setup.w_index == 0)
                        || (recipient == fusb_descriptor::RequestRecipient::Interface
                            && u8::try_from(setup.w_index).map(InterfaceNumber::new)
                                == Ok(self.interface_num))
                    {
                        Ok(vec![0x00, 0x00])
                    } else {
                        Err(Status::NOT_SUPPORTED)
                    }
                }
                fusb_descriptor::StandardRequest::ClearFeature => {
                    let ep_addr = self.validate_endpoint_feature_request(setup, write)?;
                    self.clear_endpoint_stall(ep_addr).await?;
                    Ok(Vec::new())
                }
                fusb_descriptor::StandardRequest::SetFeature => {
                    let ep_addr = self.validate_endpoint_feature_request(setup, write)?;
                    self.set_endpoint_stall(ep_addr).await?;
                    Ok(Vec::new())
                }
                fusb_descriptor::StandardRequest::GetInterface => {
                    if direction == fusb_descriptor::EndpointDirection::In
                        && recipient == fusb_descriptor::RequestRecipient::Interface
                        && setup.w_value == 0
                        && u8::try_from(setup.w_index).map(InterfaceNumber::new)
                            == Ok(self.interface_num)
                        && setup.w_length == 1
                        && write.is_empty()
                    {
                        Ok(vec![AlternateSetting::DEFAULT.get()])
                    } else {
                        Err(Status::NOT_SUPPORTED)
                    }
                }
                fusb_descriptor::StandardRequest::SetInterface => {
                    if direction == fusb_descriptor::EndpointDirection::Out
                        && recipient == fusb_descriptor::RequestRecipient::Interface
                        && setup.w_length == 0
                        && write.is_empty()
                    {
                        let interface = u8::try_from(setup.w_index)
                            .map(InterfaceNumber::new)
                            .map_err(|_| Status::NOT_SUPPORTED)?;
                        let alt_setting = u8::try_from(setup.w_value)
                            .map(AlternateSetting::new)
                            .map_err(|_| Status::NOT_SUPPORTED)?;
                        self.handle_set_interface(interface, alt_setting).await?;
                        Ok(Vec::new())
                    } else {
                        Err(Status::NOT_SUPPORTED)
                    }
                }
                _ => Err(Status::NOT_SUPPORTED),
            },
        }
    }

    /// Processes incoming FIDL requests on the `UsbFunctionInterface` request stream,
    /// handling control transfers and configuration changes for the USB device.
    async fn handle_requests(
        &mut self,
        mut stream: fusb_function::UsbFunctionInterfaceRequestStream,
    ) {
        while let Ok(Some(request)) = stream.try_next().await {
            match request {
                fusb_function::UsbFunctionInterfaceRequest::Control { setup, write, responder } => {
                    debug!("Received control request: {:?}", setup);
                    let status = self.handle_control_request(&setup, &write).await;
                    let response = status.as_deref().map_err(|s| s.into_raw());
                    let _ = responder.send(response);
                }
                fusb_function::UsbFunctionInterfaceRequest::SetConfigured {
                    configured,
                    speed,
                    responder,
                } => {
                    info!("Set configured: {}", configured);

                    match self.handle_set_configured(configured, speed).await {
                        Ok(()) => {
                            self.is_configured = configured;
                            let _ = responder.send(Ok(()));
                        }
                        Err(e) => {
                            self.is_configured = false;
                            let _ = responder.send(Err(e.into_raw()));
                        }
                    }
                }
                fusb_function::UsbFunctionInterfaceRequest::SetInterface {
                    interface,
                    alt_setting,
                    responder,
                } => {
                    let status = self
                        .handle_set_interface(
                            InterfaceNumber::new(interface),
                            AlternateSetting::new(alt_setting),
                        )
                        .await;
                    let _ = responder.send(status.map_err(|s| s.into_raw()));
                }
                _ => {
                    info!("Received unknown request");
                }
            }
        }
        if self.is_configured || self.pipes().any(|p| p.is_active()) {
            let _ = self.cleanup_endpoints().await;
        }
        info!("handle_requests exiting");
    }
}

async fn unregister_vmos(ep: &fusb_endpoint::EndpointProxy, base_id: VmoId, count: usize) {
    let end = base_id.checked_add(count as u64).expect("VMO ID range overflow");
    let raw_ids: Vec<u64> = (base_id.get()..end.get()).collect();
    let _ = ep.unregister_vmos(&raw_ids).await;
}

async fn register_vmo_infos(
    ep: &fusb_endpoint::EndpointProxy,
    vmo_infos: Vec<fusb_endpoint::VmoInfo>,
) -> Result<Vec<zx::Vmo>, Status> {
    let mut expected_ids: Vec<u64> = vmo_infos
        .iter()
        .map(|info| info.id.ok_or(Status::INVALID_ARGS))
        .collect::<Result<_, _>>()?;
    expected_ids.sort_unstable();
    if expected_ids.windows(2).any(|w| w[0] == w[1]) {
        return Err(Status::INVALID_ARGS);
    }
    if !expected_ids.is_empty() {
        let _ = ep.unregister_vmos(&expected_ids).await;
    }

    let mut response = ep.register_vmos(vmo_infos).await.map_err(|e| {
        warn!("FIDL error: {:?}", e);
        Status::INTERNAL
    })?;
    if response.len() == expected_ids.len() {
        response.sort_by_key(|h| h.id);
        let valid_ids =
            response.iter().zip(&expected_ids).all(|(h, &expected)| h.id == Some(expected));
        if valid_ids && let Some(vmos) = response.iter_mut().map(|h| h.vmo.take()).collect() {
            return Ok(vmos);
        }
    }
    let registered_ids: Vec<u64> = response.iter().filter_map(|h| h.id).collect();
    warn!(
        "RegisterVmos returned invalid response: expected {} VMOs, got {} handles (ids {:?})",
        expected_ids.len(),
        response.len(),
        registered_ids
    );
    if !registered_ids.is_empty() {
        let _ = ep.unregister_vmos(&registered_ids).await;
    }
    Err(Status::INTERNAL)
}

async fn register_vmos(
    ep: &fusb_endpoint::EndpointProxy,
    base_id: VmoId,
    count: usize,
    size: u64,
) -> Result<Vec<zx::Vmo>, Status> {
    let end = base_id.checked_add(count as u64).expect("VMO ID range overflow");
    let vmo_infos: Vec<_> = (base_id.get()..end.get())
        .map(|id| fusb_endpoint::VmoInfo { id: Some(id), size: Some(size), ..Default::default() })
        .collect();
    register_vmo_infos(ep, vmo_infos).await
}

async fn register_shared_vmos(
    ep: &fusb_endpoint::EndpointProxy,
    base_id: VmoId,
    source_vmos: &[zx::Vmo],
) -> Result<Vec<zx::Vmo>, Status> {
    let mut vmo_infos = Vec::with_capacity(source_vmos.len());
    for (i, vmo) in source_vmos.iter().enumerate() {
        let id = base_id.checked_add(i as u64).expect("VMO ID overflow");
        let dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
        vmo_infos.push(fusb_endpoint::VmoInfo {
            id: Some(id.get()),
            vmo: Some(dup),
            ..Default::default()
        });
    }
    register_vmo_infos(ep, vmo_infos).await
}

fn make_request(
    vmo_id: VmoId,
    offset: u64,
    size: u64,
    pipe_type: PipeType,
) -> fusb_request::Request {
    fusb_request::Request {
        data: Some(vec![fusb_request::BufferRegion {
            vmo_id: Some(vmo_id.get()),
            offset: Some(offset),
            size: Some(size),
            ..Default::default()
        }]),
        defer_completion: Some(false),
        information: Some(pipe_type.request_info()),
        ..Default::default()
    }
}

fn make_sg_request(
    vmo_id: VmoId,
    regions: &[ScatterGatherRegion],
    short: bool,
    pipe_type: PipeType,
) -> fusb_request::Request {
    fusb_request::Request {
        data: Some(
            regions
                .iter()
                .map(|r| fusb_request::BufferRegion {
                    vmo_id: Some(vmo_id.get()),
                    offset: Some(r.offset),
                    size: Some(r.size),
                    ..Default::default()
                })
                .collect(),
        ),
        defer_completion: Some(false),
        information: Some(pipe_type.request_info()),
        short: if short { Some(true) } else { None },
        ..Default::default()
    }
}

fn queue_requests_batch(
    ep: &fusb_endpoint::EndpointProxy,
    reqs: Vec<fusb_request::Request>,
) -> Result<(), fidl::Error> {
    if !reqs.is_empty() {
        if let Err(e) = ep.queue_requests(&reqs) {
            error!("Failed to queue endpoint requests batch: {:?}", e);
            return Err(e);
        }
    }
    Ok(())
}

fn completion_vmo_id(c: &fusb_endpoint::Completion) -> Option<VmoId> {
    c.request.as_ref()?.data.as_ref()?.first()?.vmo_id.map(VmoId::new)
}

fn spawn_endpoint_pump_ring(
    ep: fusb_endpoint::EndpointProxy,
    base_vmo_id: VmoId,
    transfer_size: u64,
    queue_depth: usize,
    pipe_type: PipeType,
) -> fasync::Task<()> {
    fasync::Task::local(async move {
        let mut event_stream = ep.take_event_stream();
        let make_req = |vmo_id, size| make_request(vmo_id, 0, size, pipe_type);
        let reqs: Vec<_> = (0..queue_depth as u64)
            .map(|i| make_req(base_vmo_id.checked_add(i).expect("VMO ID overflow"), transfer_size))
            .collect();
        let _ = queue_requests_batch(&ep, reqs);

        while let Ok(Some(event)) = event_stream.try_next().await {
            match event {
                fusb_endpoint::EndpointEvent::OnCompletion { completion } => {
                    let mut re_reqs = Vec::with_capacity(completion.len());
                    for c in completion {
                        if let Some(status) = c.status {
                            match status {
                                zx::sys::ZX_ERR_IO_REFUSED => {
                                    // Endpoint was halted/stalled by host or aborted by controller;
                                    // fall through to re-queue buffer to preserve pump ring depth
                                    // once halt is cleared.
                                }
                                zx::sys::ZX_ERR_IO_NOT_PRESENT => {
                                    warn!(
                                        "Endpoint disconnected (IO_NOT_PRESENT), stopping {:?} pump loop",
                                        pipe_type
                                    );
                                    return;
                                }
                                zx::sys::ZX_ERR_CANCELED => {
                                    // Explicitly canceled by client; drop request without re-queuing.
                                    continue;
                                }
                                zx::sys::ZX_OK => {
                                    // Transfer completed successfully; fall through to re-queue.
                                }
                                err => {
                                    warn!(
                                        "Endpoint transfer completed with non-OK status: {:?}",
                                        Status::err_from_raw(err)
                                    );
                                }
                            }
                        }

                        if let Some(vmo_id) = completion_vmo_id(&c) {
                            re_reqs.push(make_req(vmo_id, transfer_size));
                        } else {
                            warn!("Malformed completion request data: missing VmoId");
                        }
                    }
                    if !re_reqs.is_empty() {
                        let _ = queue_requests_batch(&ep, re_reqs);
                    }
                }
            }
        }
    })
}

/// Runs the driver in uncoupled Source/Sink testing mode for an IN/OUT endpoint pair.
async fn run_source_sink(
    ep_in: fusb_endpoint::EndpointProxy,
    ep_out: fusb_endpoint::EndpointProxy,
    registered_vmo_count: &mut usize,
    pipe_type: PipeType,
) -> Result<(fasync::Task<()>, fasync::Task<()>), Status> {
    info!("Starting source/sink loop ({:?})", pipe_type);
    let depth = pipe_type.queue_depth();
    let vmo_size = pipe_type.vmo_size();

    // Register VMOs
    let _vmo_out = register_vmos(&ep_out, USB_ZERO_OUT_VMO_ID, depth, vmo_size).await?;
    let vmos_in = match register_vmos(&ep_in, USB_ZERO_IN_VMO_ID, depth, vmo_size).await {
        Ok(vmos) => vmos,
        Err(e) => {
            unregister_vmos(&ep_out, USB_ZERO_OUT_VMO_ID, depth).await;
            return Err(e);
        }
    };
    *registered_vmo_count = depth;

    for vmo_in in &vmos_in {
        if let Err(e) = vmo_in.op_range(zx::VmoOp::CACHE_CLEAN, 0, vmo_size) {
            warn!("VMO cache op failed: {:?}", e);
        }
    }

    // Queue whole-VMO requests on both endpoints. The host sees the same
    // stream of max-packet-size packets either way, but queueing one packet
    // per request adds a completion round trip for every packet and caps
    // throughput far below what the link can carry.
    let sink_task =
        spawn_endpoint_pump_ring(ep_out, USB_ZERO_OUT_VMO_ID, vmo_size, depth, pipe_type);
    let source_task =
        spawn_endpoint_pump_ring(ep_in, USB_ZERO_IN_VMO_ID, vmo_size, depth, pipe_type);

    Ok((sink_task, source_task))
}

struct MappedVmo {
    _vmo: zx::Vmo,
    addr: usize,
    size: usize,
}

impl MappedVmo {
    pub fn as_ptr(&self) -> *const u8 {
        self.addr as *const u8
    }

    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.addr as *mut u8
    }

    #[cfg(test)]
    pub fn size(&self) -> usize {
        self.size
    }

    pub fn flush_invalidate_range(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.size));
        // SAFETY: `self.as_ptr()` points to the start of a valid VMAR mapping
        // of `self.size` bytes, and we asserted `offset + len <= self.size`, so
        // `offset` is in bounds of the allocated mapping and does not wrap
        // around the address space.
        let ptr = unsafe { self.as_ptr().add(offset) };
        // SAFETY: `ptr` is a valid mapped userspace pointer for `len` bytes
        // within `self.size` returned by `root_vmar.map`.
        unsafe {
            let _ = zx::sys::zx_cache_flush(
                ptr,
                len,
                zx::sys::ZX_CACHE_FLUSH_DATA | zx::sys::ZX_CACHE_FLUSH_INVALIDATE,
            );
        }
    }

    pub fn flush_range(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.size));
        // SAFETY: `self.as_ptr()` points to the start of a valid VMAR mapping
        // of `self.size` bytes, and we asserted `offset + len <= self.size`, so
        // `offset` is in bounds of the allocated mapping and does not wrap
        // around the address space.
        let ptr = unsafe { self.as_ptr().add(offset) };
        // SAFETY: `ptr` is a valid mapped userspace pointer for `len` bytes
        // within `self.size` returned by `root_vmar.map`.
        unsafe {
            let _ = zx::sys::zx_cache_flush(ptr, len, zx::sys::ZX_CACHE_FLUSH_DATA);
        }
    }

    pub fn read_slice(&self, offset: usize, len: usize, dst: &mut Vec<u8>) {
        if len == 0 {
            return;
        }
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.size));
        self.flush_invalidate_range(offset, len);
        // SAFETY: `self.as_ptr()` points to the start of a valid VMAR mapping
        // of `self.size` bytes, and we asserted `offset + len <= self.size`, so
        // `offset` is in bounds of the allocated mapping and does not wrap
        // around the address space.
        let ptr = unsafe { self.as_ptr().add(offset) };
        // SAFETY: `ptr` points to `len` initialized, contiguous bytes within
        // the VMAR mapping of `self.size` bytes. The USB controller transfer
        // has completed and the request will not be re-queued until after the
        // slice data is copied into `dst`.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        dst.extend_from_slice(slice);
    }

    pub fn write_slice(&self, offset: usize, src: &[u8]) {
        let len = src.len();
        if len == 0 {
            return;
        }
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.size));
        // SAFETY: `self.as_mut_ptr()` points to the start of a valid VMAR
        // mapping of `self.size` bytes, and we asserted
        // `offset + len <= self.size`, so `offset` is in bounds of the
        // allocated mapping and does not wrap around the address space.
        let dst_ptr = unsafe { self.as_mut_ptr().add(offset) };
        // SAFETY: `src.as_ptr()` points to `len` valid contiguous bytes in
        // userspace memory, and `dst_ptr` points to a valid userspace VMAR
        // mapping for `len` bytes within `self.size`. Both pointers are
        // properly aligned and reside in disjoint allocations that do not
        // overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst_ptr, len);
        }
        self.flush_range(offset, len);
    }
}

impl Drop for MappedVmo {
    fn drop(&mut self) {
        if self.addr != 0 && self.size != 0 {
            let root_vmar = fuchsia_runtime::vmar_root_self();
            // SAFETY: `self.addr` is a valid userspace virtual memory address
            // returned by `root_vmar.map` of size `self.size`, which has not
            // yet been unmapped. No other references alias this virtual memory
            // range upon destruction.
            if let Err(status) = unsafe { root_vmar.unmap(self.addr, self.size) } {
                warn!(
                    "MappedVmo: failed to unmap VMAR (addr={:#x}, size={}): {:?}",
                    self.addr, self.size, status
                );
            }
        }
    }
}

fn map_vmos(vmos: Vec<zx::Vmo>, size: u64, flags: zx::VmarFlags) -> Result<Vec<MappedVmo>, Status> {
    let size_usize = usize::try_from(size).map_err(|_| Status::INVALID_ARGS)?;
    let root_vmar = fuchsia_runtime::vmar_root_self();
    vmos.into_iter()
        .map(|vmo| {
            let addr = root_vmar.map(0, &vmo, 0, size_usize, flags)?;
            Ok(MappedVmo { _vmo: vmo, addr, size: size_usize })
        })
        .collect()
}

enum SharedVmoPool {
    Unmapped(Vec<zx::Vmo>, u64),
    Mapped(Vec<MappedVmo>),
}

impl SharedVmoPool {
    fn len(&self) -> usize {
        match self {
            Self::Unmapped(vmos, _) => vmos.len(),
            Self::Mapped(mapped) => mapped.len(),
        }
    }

    /// Lazily maps the shared VMO pool into the driver's VMAR only when an asymmetric
    /// scatter-gather layout (`out_regions != in_regions`) requires CPU byte reshaping.
    /// In normal zero-copy loopback mode, VMOs are never mapped into `usb-zero-function`'s VMAR.
    fn ensure_mapped(&mut self) -> Result<&[MappedVmo], Status> {
        if let Self::Unmapped(vmos, vmo_size) = self {
            let raw_vmos = std::mem::take(vmos);
            // PERM_WRITE is also required on riscv64 for zx_cache_flush.
            let mapped = map_vmos(
                raw_vmos,
                *vmo_size,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::PERM_WRITE,
            )?;
            *self = Self::Mapped(mapped);
        }
        match self {
            Self::Mapped(mapped) => Ok(mapped),
            Self::Unmapped(_, _) => unreachable!(),
        }
    }
}

type LoopbackResult =
    (fasync::Task<()>, mpsc::UnboundedReceiver<usize>, mpsc::UnboundedSender<oneshot::Sender<()>>);

async fn run_loopback(
    ep_in: fusb_endpoint::EndpointProxy,
    ep_out: fusb_endpoint::EndpointProxy,
    registered_vmo_count: &mut usize,
    transfer_size: u64,
    sg_config: Rc<RefCell<ScatterGatherConfig>>,
    pipe_type: PipeType,
) -> Result<LoopbackResult, Status> {
    let pool_depth = pipe_type.loopback_pool_depth();
    let vmo_size = pipe_type.vmo_size();
    if transfer_size > vmo_size {
        return Err(Status::INVALID_ARGS);
    }
    info!("Starting zero-copy shared-VMO loopback loop ({:?})", pipe_type);

    // Allocate `pool_depth` VMOs on `ep_out` and register duplicate handles to those
    // exact same kernel VMOs on `ep_in` so completed OUT buffers can be queued directly onto
    // `ep_in` without CPU copies or per-transfer cache maintenance.
    let shared_vmos = register_vmos(&ep_out, USB_ZERO_OUT_VMO_ID, pool_depth, vmo_size).await?;

    if let Err(e) = register_shared_vmos(&ep_in, USB_ZERO_IN_VMO_ID, &shared_vmos).await {
        unregister_vmos(&ep_out, USB_ZERO_OUT_VMO_ID, pool_depth).await;
        return Err(e);
    }
    *registered_vmo_count = pool_depth;

    // Clean and invalidate any dirty CPU cache lines left over from initial kernel page zeroing
    // once at registration time. Because the CPU never writes to these VMOs in the zero-copy fast
    // path, no per-transfer cache maintenance is required between OUT DMA and IN DMA.
    for vmo in &shared_vmos {
        if let Err(e) = vmo.op_range(zx::VmoOp::CACHE_CLEAN_INVALIDATE, 0, vmo_size) {
            warn!("VMO cache clean/invalidate failed: {:?}", e);
        }
    }

    let (requeue_tx, requeue_rx) = mpsc::unbounded();
    let (replenish_tx, replenish_rx) = mpsc::unbounded();
    let loopback_task = spawn_zero_copy_loopback(
        ep_in,
        ep_out,
        SharedVmoPool::Unmapped(shared_vmos, vmo_size),
        USB_ZERO_IN_VMO_ID,
        USB_ZERO_OUT_VMO_ID,
        transfer_size,
        sg_config,
        requeue_tx,
        replenish_rx,
        pipe_type,
    );

    Ok((loopback_task, requeue_rx, replenish_tx))
}

fn make_out_req(
    vmo_id: VmoId,
    sg: &ScatterGatherConfig,
    buffer_size: u64,
    pipe_type: PipeType,
) -> fusb_request::Request {
    if sg.out_regions.is_empty() {
        make_request(vmo_id, 0, buffer_size, pipe_type)
    } else {
        make_sg_request(vmo_id, &sg.out_regions, false, pipe_type)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SlotState {
    Free,
    InFlightOut,
    InFlightIn,
}

#[inline]
fn release_slot_to_free(
    slot: usize,
    expected_state: SlotState,
    free_slots: &mut VecDeque<usize>,
    slot_states: &mut [SlotState],
) {
    if let Some(state) = slot_states.get_mut(slot) {
        if *state == expected_state {
            *state = SlotState::Free;
            free_slots.push_back(slot);
        } else {
            warn!(
                "Ignoring out-of-state completion for loopback slot {} (state={:?}, expected={:?})",
                slot, *state, expected_state
            );
        }
    }
}

#[inline]
fn pop_free_slot(free_slots: &mut VecDeque<usize>, slot_states: &mut [SlotState]) -> Option<usize> {
    let slot = free_slots.pop_front()?;
    debug_assert_eq!(slot_states[slot], SlotState::Free);
    slot_states[slot] = SlotState::InFlightOut;
    Some(slot)
}

fn release_in_slot(
    c: &fusb_endpoint::Completion,
    base_in_id: VmoId,
    pool_depth: usize,
    free_slots: &mut VecDeque<usize>,
    slot_states: &mut [SlotState],
    zlp_slots: &mut VecDeque<usize>,
) {
    if let Some(vmo_id) = completion_vmo_id(c) {
        if let Some(slot) = vmo_id
            .checked_sub(base_in_id)
            .and_then(|diff| usize::try_from(diff).ok())
            .filter(|&slot| slot < pool_depth)
        {
            release_slot_to_free(slot, SlotState::InFlightIn, free_slots, slot_states);
        }
    } else if c.request.as_ref().is_some_and(|r| r.data.as_ref().is_none_or(|d| d.is_empty()))
        && let Some(slot) = zlp_slots.pop_front()
    {
        release_slot_to_free(slot, SlotState::InFlightIn, free_slots, slot_states);
    }
}

/// Processes a batch of `ep_in` completions, returning `false` if the endpoint disconnected.
fn handle_in_completions(
    completion: Vec<fusb_endpoint::Completion>,
    base_in_id: VmoId,
    pool_depth: usize,
    pipe_type: PipeType,
    free_slots: &mut VecDeque<usize>,
    slot_states: &mut [SlotState],
    zlp_slots: &mut VecDeque<usize>,
) -> bool {
    for c in completion {
        if let Some(status) = c.status {
            match status {
                zx::sys::ZX_ERR_IO_NOT_PRESENT => {
                    warn!(
                        "Endpoint disconnected (IO_NOT_PRESENT), stopping {:?} loopback",
                        pipe_type
                    );
                    return false;
                }
                zx::sys::ZX_OK | zx::sys::ZX_ERR_CANCELED | zx::sys::ZX_ERR_IO_REFUSED => {}
                err => {
                    warn!(
                        "Endpoint {:?} write completed with non-OK status: {:?}",
                        pipe_type,
                        Status::err_from_raw(err)
                    );
                }
            }
        }
        release_in_slot(&c, base_in_id, pool_depth, free_slots, slot_states, zlp_slots);
    }
    true
}

/// Queues `direct_requeue_slots` followed by enough slots popped from `free_slots` (unless
/// `sg.requeue_on_cancel` is active) to bring `sg.in_flight_out` up to `target_out_depth`.
/// Returns `Ok(requeued)` on success, or `Err(())` if `ep_out.queue_requests` fails.
fn queue_out_replenishment(
    ep_out: &fusb_endpoint::EndpointProxy,
    base_out_id: VmoId,
    sg: &mut ScatterGatherConfig,
    buffer_size: u64,
    pipe_type: PipeType,
    target_out_depth: usize,
    direct_requeue_slots: &[usize],
    free_slots: &mut VecDeque<usize>,
    slot_states: &mut [SlotState],
) -> Result<usize, ()> {
    let free_needed = if sg.requeue_on_cancel {
        0
    } else {
        target_out_depth
            .saturating_sub(sg.in_flight_out + direct_requeue_slots.len())
            .min(free_slots.len())
    };
    let total = direct_requeue_slots.len() + free_needed;
    if total == 0 {
        return Ok(0);
    }

    let mut out_reqs = Vec::with_capacity(total);
    for &slot in direct_requeue_slots {
        out_reqs.push(make_out_req(
            base_out_id.checked_add(slot as u64).expect("VMO ID overflow"),
            sg,
            buffer_size,
            pipe_type,
        ));
    }
    for _ in 0..free_needed {
        let Some(slot) = pop_free_slot(free_slots, slot_states) else {
            break;
        };
        out_reqs.push(make_out_req(
            base_out_id.checked_add(slot as u64).expect("VMO ID overflow"),
            sg,
            buffer_size,
            pipe_type,
        ));
    }
    let requeued = out_reqs.len();
    queue_requests_batch(ep_out, out_reqs).map_err(|_| ())?;
    sg.in_flight_out += requeued;
    Ok(requeued)
}

fn clamp_sg_regions(
    regions: impl IntoIterator<Item = ScatterGatherRegion>,
    max_bytes: u64,
    vmo_size: u64,
    out: &mut Vec<ScatterGatherRegion>,
) {
    out.clear();
    let mut remaining = max_bytes.min(vmo_size);
    for r in regions {
        if remaining == 0 {
            break;
        }
        if r.offset >= vmo_size {
            break;
        }
        let avail = vmo_size - r.offset;
        let chunk = remaining.min(r.size).min(avail);
        if chunk > 0 {
            out.push(ScatterGatherRegion { offset: r.offset, size: chunk });
            remaining -= chunk;
        }
    }
}

fn compute_out_actual_regions(
    c: &fusb_endpoint::Completion,
    actual_bytes: u64,
    vmo_size: u64,
    out: &mut Vec<ScatterGatherRegion>,
) {
    let Some(regions) = c.request.as_ref().and_then(|req| req.data.as_ref()) else {
        out.clear();
        return;
    };
    clamp_sg_regions(
        regions.iter().map(|r| ScatterGatherRegion {
            offset: r.offset.unwrap_or(0),
            size: r.size.unwrap_or(0),
        }),
        actual_bytes,
        vmo_size,
        out,
    );
}

fn compute_in_target_regions(
    sg: &ScatterGatherConfig,
    payload_len: u64,
    vmo_size: u64,
    out: &mut Vec<ScatterGatherRegion>,
) {
    let write_len = payload_len.min(vmo_size);
    if write_len == 0 {
        out.clear();
        return;
    }
    if sg.in_regions.is_empty() {
        out.clear();
        out.push(ScatterGatherRegion { offset: 0, size: write_len });
        return;
    }
    clamp_sg_regions(sg.in_regions.iter().copied(), write_len, vmo_size, out);
}

fn spawn_zero_copy_loopback(
    ep_in: fusb_endpoint::EndpointProxy,
    ep_out: fusb_endpoint::EndpointProxy,
    mut vmo_pool: SharedVmoPool,
    base_in_id: VmoId,
    base_out_id: VmoId,
    buffer_size: u64,
    sg_config: Rc<RefCell<ScatterGatherConfig>>,
    requeue_tx: mpsc::UnboundedSender<usize>,
    replenish_rx: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    pipe_type: PipeType,
) -> fasync::Task<()> {
    let pool_depth = vmo_pool.len();
    let vmo_size = pipe_type.vmo_size();
    let initial_out_depth = pipe_type.loopback_out_depth().min(pool_depth);
    let mut out_stream = ep_out.take_event_stream().fuse();
    let mut in_stream = ep_in.take_event_stream().fuse();
    let mut replenish_rx = replenish_rx.fuse();

    // Queue initial `initial_out_depth` slots (`0..initial_out_depth`) on `ep_out` synchronously
    // so `in_flight_out` is tracked immediately; reserve the remaining
    // `pool_depth - initial_out_depth` slots in `free_slots` so completed OUT slots can transition
    // immediately to `ep_in` without starving `ep_out`.
    let initial_queued = {
        let mut initial_sg = sg_config.borrow_mut();
        let initial_reqs: Vec<_> = (0..initial_out_depth)
            .map(|slot| {
                let vmo_id = base_out_id.checked_add(slot as u64).expect("VMO ID overflow");
                make_out_req(vmo_id, &initial_sg, buffer_size, pipe_type)
            })
            .collect();
        let queued =
            if queue_requests_batch(&ep_out, initial_reqs).is_ok() { initial_out_depth } else { 0 };
        initial_sg.in_flight_out = queued;
        debug!(
            "loopback_task queued initial {} OUT requests of size {} (pool_depth={})",
            queued, buffer_size, pool_depth
        );
        queued
    };

    fasync::Task::local(async move {
        if initial_queued == 0 {
            return;
        }
        let mut free_slots: VecDeque<usize> = (initial_out_depth..pool_depth).collect();
        let mut slot_states: Vec<SlotState> =
            (0..pool_depth)
                .map(|slot| {
                    if slot < initial_out_depth { SlotState::InFlightOut } else { SlotState::Free }
                })
                .collect();
        let mut zlp_slots: VecDeque<usize> = VecDeque::new();
        let mut target_out_depth: usize = initial_out_depth;
        let mut scratch_buf: Vec<u8> = Vec::new();
        let mut out_actual: Vec<ScatterGatherRegion> = Vec::new();
        let mut in_target: Vec<ScatterGatherRegion> = Vec::new();
        let mut pending_replenish_ack: Option<oneshot::Sender<()>> = None;

        enum LoopbackEvent {
            Out(Option<Result<fusb_endpoint::EndpointEvent, fidl::Error>>),
            In(Option<Result<fusb_endpoint::EndpointEvent, fidl::Error>>),
            Replenish(oneshot::Sender<()>),
        }

        loop {
            let (requeue_on_cancel, mut in_flight_out) = {
                let sg = sg_config.borrow();
                (sg.requeue_on_cancel, sg.in_flight_out)
            };
            // Only touch `in_stream` once all spare slots in `free_slots` have been consumed
            // (or `ep_out` needs replenishment, or scatter-gather reconfiguration completed):
            // drain all accumulated IN completions from the Zircon channel buffer in one burst,
            // avoiding per-packet `zx_object_wait_async` port registrations on most transfers.
            // Suppress IN-driven OUT replenishment while `requeue_on_cancel` is active so freed
            // IN slots never race with `ep_out.cancel_all()`.
            if !requeue_on_cancel
                && (pending_replenish_ack.is_some()
                    || free_slots.is_empty()
                    || in_flight_out < target_out_depth)
            {
                while let Some(in_ev) = in_stream.next().now_or_never() {
                    match in_ev {
                        Some(Ok(fusb_endpoint::EndpointEvent::OnCompletion { completion })) => {
                            if !handle_in_completions(
                                completion,
                                base_in_id,
                                pool_depth,
                                pipe_type,
                                &mut free_slots,
                                &mut slot_states,
                                &mut zlp_slots,
                            ) {
                                return;
                            }
                        }
                        Some(Err(_)) | None => return,
                    }
                }

                if !free_slots.is_empty() && in_flight_out < target_out_depth {
                    let mut sg_guard = sg_config.borrow_mut();
                    if queue_out_replenishment(
                        &ep_out,
                        base_out_id,
                        &mut sg_guard,
                        buffer_size,
                        pipe_type,
                        target_out_depth,
                        &[],
                        &mut free_slots,
                        &mut slot_states,
                    )
                    .is_err()
                    {
                        return;
                    }
                    in_flight_out = sg_guard.in_flight_out;
                }

                if let Some(ack) = pending_replenish_ack.take() {
                    let _ = ack.send(());
                }
            }

            let next_event = if requeue_on_cancel
                || (!free_slots.is_empty() && in_flight_out >= target_out_depth)
            {
                futures::select! {
                    out_ev = out_stream.next() => LoopbackEvent::Out(out_ev),
                    ack = replenish_rx.select_next_some() => LoopbackEvent::Replenish(ack),
                }
            } else {
                futures::select! {
                    out_ev = out_stream.next() => LoopbackEvent::Out(out_ev),
                    in_ev = in_stream.next() => LoopbackEvent::In(in_ev),
                    ack = replenish_rx.select_next_some() => LoopbackEvent::Replenish(ack),
                }
            };

            match next_event {
                LoopbackEvent::Out(out_event) => {
                    let Some(Ok(fusb_endpoint::EndpointEvent::OnCompletion { completion })) =
                        out_event
                    else {
                        return;
                    };

                    let mut out_completed = 0usize;
                    let mut in_reqs: Vec<fusb_request::Request> =
                        Vec::with_capacity(completion.len());
                    let mut direct_requeue_slots: Vec<usize> = Vec::new();
                    let mut canceled_slots: Vec<usize> = Vec::new();

                    let mut sg_guard = sg_config.borrow_mut();
                    for c in completion {
                        if c.status == Some(zx::sys::ZX_ERR_IO_NOT_PRESENT) {
                            warn!(
                                "Endpoint disconnected (IO_NOT_PRESENT), stopping {:?} loopback",
                                pipe_type
                            );
                            return;
                        }
                        let Some(slot) = completion_vmo_id(&c).and_then(|id| {
                            id.checked_sub(base_out_id)
                                .and_then(|diff| usize::try_from(diff).ok())
                                .filter(|&slot| slot < pool_depth)
                        }) else {
                            out_completed += 1;
                            if c.status.is_none_or(|s| s == zx::sys::ZX_OK) {
                                warn!("Malformed OUT completion request data: missing VmoId");
                            }
                            continue;
                        };
                        if slot_states[slot] != SlotState::InFlightOut {
                            warn!(
                                "Ignoring out-of-state OUT completion for loopback slot {} (state={:?})",
                                slot, slot_states[slot]
                            );
                            continue;
                        }
                        out_completed += 1;

                        if let Some(status) = c.status {
                            match status {
                                zx::sys::ZX_ERR_IO_REFUSED => {
                                    direct_requeue_slots.push(slot);
                                    continue;
                                }
                                zx::sys::ZX_ERR_CANCELED => {
                                    canceled_slots.push(slot);
                                    continue;
                                }
                                zx::sys::ZX_OK => {}
                                err => {
                                    warn!(
                                        "Endpoint {:?} read completed with non-OK status: {:?}",
                                        pipe_type,
                                        Status::err_from_raw(err)
                                    );
                                    direct_requeue_slots.push(slot);
                                    continue;
                                }
                            }
                        }

                        if sg_guard.requeue_on_cancel {
                            // Scatter-gather reconfiguration is flushing in-flight OUT requests:
                            // re-queue this slot directly onto ep_out under the new config instead
                            // of forwarding stale pre-reconfiguration data onto ep_in.
                            direct_requeue_slots.push(slot);
                            continue;
                        }

                        let in_vmo_id =
                            base_in_id.checked_add(slot as u64).expect("VMO ID overflow");
                        let actual_bytes = c.transfer_size.unwrap_or(0);
                        slot_states[slot] = SlotState::InFlightIn;

                        compute_out_actual_regions(&c, actual_bytes, vmo_size, &mut out_actual);
                        let payload_len: u64 = out_actual.iter().map(|r| r.size).sum();
                        compute_in_target_regions(&sg_guard, payload_len, vmo_size, &mut in_target);
                        if out_actual != in_target {
                            // Asymmetric scatter-gather layout: lazily map the shared VMO
                            // pool and reshape `out_actual` -> `in_target` within `slot`.
                            let mapped_pool = match vmo_pool.ensure_mapped() {
                                Ok(m) => m,
                                Err(e) => {
                                    error!(
                                        "Failed to lazily map shared VMO pool for SG reshape: {:?}",
                                        e
                                    );
                                    return;
                                }
                            };
                            let mapped = &mapped_pool[slot];
                            scratch_buf.clear();
                            scratch_buf.reserve(payload_len as usize);
                            for r in &out_actual {
                                mapped.read_slice(
                                    r.offset as usize,
                                    r.size as usize,
                                    &mut scratch_buf,
                                );
                            }
                            let mut copied = 0usize;
                            for r in &in_target {
                                let chunk = r.size as usize;
                                mapped.write_slice(
                                    r.offset as usize,
                                    &scratch_buf[copied..copied + chunk],
                                );
                                copied += chunk;
                            }
                        }
                        if in_target.is_empty() {
                            zlp_slots.push_back(slot);
                        }
                        in_reqs.push(make_sg_request(
                            in_vmo_id,
                            &in_target,
                            sg_guard.in_short_zlp,
                            pipe_type,
                        ));
                    }

                    if !in_reqs.is_empty() && queue_requests_batch(&ep_in, in_reqs).is_err() {
                        return;
                    }

                    sg_guard.in_flight_out = sg_guard.in_flight_out.saturating_sub(out_completed);
                    if sg_guard.requeue_on_cancel {
                        direct_requeue_slots.extend(canceled_slots);
                    } else {
                        target_out_depth = target_out_depth.saturating_sub(canceled_slots.len());
                        for slot in canceled_slots {
                            release_slot_to_free(
                                slot,
                                SlotState::InFlightOut,
                                &mut free_slots,
                                &mut slot_states,
                            );
                        }
                    }

                    let Ok(requeued) = queue_out_replenishment(
                        &ep_out,
                        base_out_id,
                        &mut sg_guard,
                        buffer_size,
                        pipe_type,
                        target_out_depth,
                        &direct_requeue_slots,
                        &mut free_slots,
                        &mut slot_states,
                    ) else {
                        return;
                    };
                    if requeued > 0 && sg_guard.requeue_on_cancel {
                        let _ = requeue_tx.unbounded_send(requeued);
                    }
                }
                LoopbackEvent::In(in_event) => {
                    let Some(Ok(fusb_endpoint::EndpointEvent::OnCompletion { completion })) =
                        in_event
                    else {
                        return;
                    };

                    if !handle_in_completions(
                        completion,
                        base_in_id,
                        pool_depth,
                        pipe_type,
                        &mut free_slots,
                        &mut slot_states,
                        &mut zlp_slots,
                    ) {
                        return;
                    }
                }
                LoopbackEvent::Replenish(ack) => {
                    pending_replenish_ack = Some(ack);
                }
            }
        }
    })
}

#[cfg(test)]
mod tests;
