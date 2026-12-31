// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://fxbug.dev/502205225): Remove once the datapath wires up remaining `cdc` items.
#[expect(dead_code, unused_imports)]
mod cdc;
mod control;
mod endpoint;
mod mac;
#[cfg(test)]
mod tests;

use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use fdf_component::{Driver, DriverContext, DriverError, Node, NodeBuilder, driver_register};
use fidl::endpoints::create_endpoints;
// `fuchsia.hardware.usb.*` uses the legacy `fidl` bindings because
// `fuchsia.hardware.usb.descriptor_rust_next_common` currently fails to compile in
// `fidlgen_rust_next` (E0081 duplicate discriminant on `UsbClass::UnknownOrdinal_`).
use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_endpoint as fusb_endpoint;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use fuchsia_async::{Scope, ScopeHandle};
use fuchsia_sync::{Mutex, MutexGuard};
use log::{error, info};
use net_types::UnicastAddr;
use net_types::ethernet::Mac;
use usb::{EndpointAddress, InterfaceNumber, MaxPacketSize, StringDescriptorIndex};

use crate::cdc::{
    DEFAULT_NTB_MAX_SIZE, DescriptorBuilder, MIN_NTB_INPUT_SIZE, USB_INTR_MAX_PACKET_SIZE,
};
use crate::control::{ControlActorArgs, UsbLinkState};
use crate::endpoint::IntInEndpoint;
use crate::mac::resolve_mac_address;

/// Pre-registered DMA VMOs for the Interrupt IN notification endpoint.
///
/// `Endpoint::RegisterVmos` rounds each VMO up to a full 4 KiB page and pins it, so 4 slots pin
/// 16 KiB rather than 64 KiB. Each `Alt 1` transition queues 2 notifications
/// (`CONNECTION_SPEED_CHANGE` and `NETWORK_CONNECTION`), so 4 slots cover a full transition plus
/// a follow-up toggle while `PendingIntNotify` coalesces deeper bursts.
const USB_INTR_POOL_SIZE: usize = 4;
const USB_INTR_BUF_SIZE: usize = USB_INTR_MAX_PACKET_SIZE.max_packet_bytes() as usize;

/// Probes `Endpoint::GetInfo` for multi-page scatter-gather support (`dwc3`), falling back to a
/// single physically contiguous page (`4096` B on 4 KiB-page systems) for controllers whose
/// `RegisterVmos` allocates non-contiguous paged VMOs without scatter-gather (`dwc2`).
///
/// Matches both `Bulk` and `Interrupt` because `Dwc3::EpReset` does not reset an endpoint's type
/// back to `kBulk` across reconfigurations (https://fxbug.dev/582492128), so a reused endpoint index may
/// still report `Interrupt`.
async fn probe_bulk_ntb_max_size(ep: &fusb_endpoint::EndpointProxy) -> NonZeroU32 {
    let supports_sg = match ep.get_info().await {
        Ok(Ok(fusb_endpoint::EndpointInfo::Bulk(info))) => info.supports_scatter_gather,
        Ok(Ok(fusb_endpoint::EndpointInfo::Interrupt(info))) => info.supports_scatter_gather,
        _ => None,
    };
    if supports_sg == Some(true) {
        return DEFAULT_NTB_MAX_SIZE;
    }
    NonZeroU32::new(zx::system_get_page_size())
        .unwrap_or(MIN_NTB_INPUT_SIZE)
        .clamp(MIN_NTB_INPUT_SIZE, DEFAULT_NTB_MAX_SIZE)
}

struct InitializedFunction {
    state: Arc<UsbNcmState>,
    comm_intf: InterfaceNumber,
    data_intf: InterfaceNumber,
}

/// Synchronous state shared across the control actor and (in subsequent changes) bulk datapath
/// and Netdevice handlers. Guarded by `UsbNcmState`'s `fuchsia_sync::Mutex`, which is only held
/// for brief, non-blocking updates and never across `.await` points.
pub(crate) struct UsbIoState {
    pub(crate) link: UsbLinkState,
    pub(crate) ntb_input_size: NonZeroU32,
    pub(crate) ntb_in_max_datagrams: Option<NonZeroU16>,
}

impl UsbIoState {
    pub(crate) fn reset_configuration_defaults(&mut self, ntb_in_max_size: NonZeroU32) {
        self.link = UsbLinkState::Unconfigured;
        self.ntb_input_size = ntb_in_max_size;
        self.ntb_in_max_datagrams = None;
    }

    pub(crate) fn reset_data_interface(&mut self) {
        if self.link == UsbLinkState::OnlineAlt1 {
            self.link = UsbLinkState::ConfiguredAlt0;
        }
    }
}

/// Shared state for the USB CDC-NCM function driver.
///
/// USB control operations (`UsbFunction`, `UsbFunctionInterface`, and Interrupt IN) remain owned
/// exclusively by the control actor; mutable fields live behind a single short-held synchronous
/// `fuchsia_sync::Mutex` (never held across `.await` points).
pub(crate) struct UsbNcmState {
    pub(crate) ntb_in_max_size: NonZeroU32,
    pub(crate) ntb_out_max_size: NonZeroU32,

    pub(crate) bulk_out_ep_addr: EndpointAddress,
    pub(crate) bulk_in_ep_addr: EndpointAddress,

    io: Mutex<UsbIoState>,
}

impl UsbNcmState {
    pub(crate) fn lock_io(&self) -> MutexGuard<'_, UsbIoState> {
        self.io.lock()
    }
}

async fn init_with_function(
    function: fusb_function::UsbFunctionProxy,
    base_mac: UnicastAddr<Mac>,
    scope: ScopeHandle,
) -> Result<InitializedFunction, zx::Status> {
    // Held by the control actor until USB teardown completes so `Scope::cancel` waits for it.
    // Acquired before allocating USB resources so an already-finished scope fails without side
    // effects.
    let guard = scope.active_guard().ok_or(zx::Status::BAD_STATE)?;

    let [b0, b1, b2, b3, b4, b5] = base_mac.bytes();
    let host_mac_str = format!("{b0:02X}{b1:02X}{b2:02X}{b3:02X}{b4:02X}{b5:02X}");

    let (int_ep_client, int_ep_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (bulk_out_client, bulk_out_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();
    let (bulk_in_client, bulk_in_server) = create_endpoints::<fusb_endpoint::EndpointMarker>();

    let bulk_mps_u32 = u32::from(MaxPacketSize::HIGH_SPEED_BULK.max_packet_bytes());
    let endpoints = vec![
        fusb_function::EndpointResource {
            direction: fusb_descriptor::EndpointDirection::In,
            endpoint: Some(int_ep_server),
            ep_info: fusb_endpoint::EndpointInfo::Interrupt(fusb_endpoint::InterruptEndpointInfo {
                supports_scatter_gather: None,
                __source_breaking: fidl::marker::SourceBreaking,
            }),
            max_packet_size: u32::from(USB_INTR_MAX_PACKET_SIZE.max_packet_bytes()),
        },
        fusb_function::EndpointResource {
            direction: fusb_descriptor::EndpointDirection::Out,
            endpoint: Some(bulk_out_server),
            ep_info: fusb_endpoint::EndpointInfo::Bulk(fusb_endpoint::BulkEndpointInfo {
                supports_scatter_gather: None,
                __source_breaking: fidl::marker::SourceBreaking,
            }),
            max_packet_size: bulk_mps_u32,
        },
        fusb_function::EndpointResource {
            direction: fusb_descriptor::EndpointDirection::In,
            endpoint: Some(bulk_in_server),
            ep_info: fusb_endpoint::EndpointInfo::Bulk(fusb_endpoint::BulkEndpointInfo {
                supports_scatter_gather: None,
                __source_breaking: fidl::marker::SourceBreaking,
            }),
            max_packet_size: bulk_mps_u32,
        },
    ];

    let strings = [host_mac_str];
    let (intf_nums, ep_addrs, str_indices) = function
        .alloc_resources(DescriptorBuilder::INTERFACE_COUNT, endpoints, &strings)
        .await
        .map_err(|err| {
            error!("FIDL error in alloc_resources: {err:?}");
            zx::Status::INTERNAL
        })?
        .map_err(|raw| {
            let st = zx::Status::err_from_raw(raw);
            error!("alloc_resources failed with status: {st:?}");
            st
        })?;

    let (
        &[comm_intf_raw, data_intf_raw],
        &[int_ep_raw, bulk_out_ep_raw, bulk_in_ep_raw],
        &[mac_str_idx_raw],
    ) = (intf_nums.as_slice(), ep_addrs.as_slice(), str_indices.as_slice())
    else {
        error!(
            "Unexpected alloc_resources counts: intfs={}, eps={}, strs={}",
            intf_nums.len(),
            ep_addrs.len(),
            str_indices.len()
        );
        return Err(zx::Status::INTERNAL);
    };

    let comm_intf = InterfaceNumber::new(comm_intf_raw);
    let data_intf = InterfaceNumber::new(data_intf_raw);
    if comm_intf.checked_next() != Some(data_intf) {
        error!(
            "alloc_resources returned non-contiguous interfaces: comm={comm_intf}, data={data_intf}"
        );
        return Err(zx::Status::INTERNAL);
    }
    let parse_ep_addr = |raw: u8, label: &str| {
        EndpointAddress::try_from(raw).map_err(|err| {
            error!("alloc_resources returned invalid {label} endpoint address {raw:#04x}: {err}");
            zx::Status::INTERNAL
        })
    };
    let int_ep_addr = parse_ep_addr(int_ep_raw, "interrupt IN")?;
    let bulk_out_ep_addr = parse_ep_addr(bulk_out_ep_raw, "bulk OUT")?;
    let bulk_in_ep_addr = parse_ep_addr(bulk_in_ep_raw, "bulk IN")?;
    let mac_str_idx = StringDescriptorIndex::new(mac_str_idx_raw);

    let int_ep_proxy = int_ep_client.into_proxy();
    let bulk_out_ep_proxy = bulk_out_client.into_proxy();
    let bulk_in_ep_proxy = bulk_in_client.into_proxy();

    let ntb_out_max_size = probe_bulk_ntb_max_size(&bulk_out_ep_proxy).await;
    let ntb_in_max_size = probe_bulk_ntb_max_size(&bulk_in_ep_proxy).await;

    let mut int_ep = IntInEndpoint::register(
        &int_ep_proxy,
        int_ep_addr,
        const { NonZeroUsize::new(USB_INTR_POOL_SIZE).unwrap() },
        const { NonZeroUsize::new(USB_INTR_BUF_SIZE).unwrap() },
    )
    .await?;

    let descriptors = DescriptorBuilder {
        comm_intf,
        data_intf,
        int_ep_addr,
        bulk_out_ep_addr,
        bulk_in_ep_addr,
        mac_str_idx,
    }
    .build();

    let (iface_client, iface_server) =
        create_endpoints::<fusb_function::UsbFunctionInterfaceMarker>();

    let configure_res = match function.configure(&descriptors, iface_client).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(raw)) => {
            let status = zx::Status::err_from_raw(raw);
            error!("configure failed with status: {status:?}");
            Err(status)
        }
        Err(err) => {
            error!("FIDL error in configure: {err:?}");
            Err(zx::Status::INTERNAL)
        }
    };
    if let Err(status) = configure_res {
        int_ep.unregister_free(&int_ep_proxy).await;
        return Err(status);
    }

    let state = Arc::new(UsbNcmState {
        ntb_in_max_size,
        ntb_out_max_size,
        bulk_out_ep_addr,
        bulk_in_ep_addr,
        io: Mutex::new(UsbIoState {
            link: UsbLinkState::Unconfigured,
            ntb_input_size: ntb_in_max_size,
            ntb_in_max_datagrams: None,
        }),
    });

    control::spawn(
        ControlActorArgs {
            state: Arc::clone(&state),
            comm_intf,
            data_intf,
            int_ep_addr,
            function,
            iface_stream: iface_server.into_stream(),
            int_ep_proxy,
            int_ep,
        },
        guard,
    );

    Ok(InitializedFunction { state, comm_intf, data_intf })
}

struct UsbNcmDriver {
    _node: Node,
    /// Cancelled on stop. The control actor's `ScopeActiveGuard` holds cancellation open until
    /// USB teardown completes.
    scope: Scope,
}

impl Driver for UsbNcmDriver {
    const NAME: &str = "usb-ncm-function";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let function_proxy = context
            .incoming
            .service_marker(fusb_function::UsbFunctionServiceMarker)
            .connect()?
            .connect_to_device()
            .map_err(|err| {
                error!("Failed to connect to UsbFunction device protocol: {err:?}");
                DriverError::Status(zx::Status::INTERNAL)
            })?;

        let scope = Scope::new_with_name("usb-ncm-function-driver");
        let base_mac = resolve_mac_address(&context.incoming, &scope).await?;
        let node = context.take_node()?;
        let scope_handle = scope.to_handle();

        let initialized = init_with_function(function_proxy, base_mac, scope_handle).await?;

        let child_args = NodeBuilder::new(Self::NAME).build();
        if let Err(err) = node.add_child(child_args).await {
            scope.cancel().await;
            return Err(err.into());
        }

        info!(
            "USB CDC-NCM driver initialized on interfaces ({}, {}), NTB max sizes in={} out={}",
            initialized.comm_intf,
            initialized.data_intf,
            initialized.state.ntb_in_max_size,
            initialized.state.ntb_out_max_size,
        );
        Ok(Self { _node: node, scope })
    }

    async fn stop(self) {
        self.scope.cancel().await;
    }
}

driver_register!(UsbNcmDriver);
