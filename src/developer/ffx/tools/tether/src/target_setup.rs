// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Target-side FDomain control plane: attaches a pure-IP dual-stack
//! `fuchsia.net.tun` interface (`fnptun0`), assigns addresses and strong-owned
//! subnet + default routes, and temporarily preempts/restores unrouted `fnp*`
//! interfaces so Android's `FuchsiaNetworkProvider` promotes the tether link.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use fdomain_client::HandleBased as _;
use fdomain_client::fidl::{DiscoverableProtocolMarker, Proxy as _};
use fdomain_fuchsia_developer_remotecontrol as frcs;
use fdomain_fuchsia_hardware_network as fhw_net;
use fdomain_fuchsia_net as fnet;
use fdomain_fuchsia_net_interfaces as finterfaces;
use fdomain_fuchsia_net_interfaces_admin as finterfaces_admin;
use fdomain_fuchsia_net_resources as fnet_resources;
use fdomain_fuchsia_net_root as froot;
use fdomain_fuchsia_net_routes as froutes;
use fdomain_fuchsia_net_routes_admin as froutes_admin;
use fdomain_fuchsia_net_tun as ftun;
use fdomain_fuchsia_sys2 as fsys;
use fidl::Rights;
use futures::StreamExt as _;
use log::{debug, info, warn};
use thiserror::Error;

const TUN_MONIKER: &str = "/core/network-tun";
const NETSTACK_MONIKER: &str = "/core/network/netstack";
const FNP_INTERFACE_PREFIX: &str = "fnp";
const TUN_BASE_PORT_ID: u8 = 0;
const INTERFACE_ROUTE_METRIC: u32 = 100;

/// Maximum `CreateInterface` attempts when retrying transient `DuplicateName`
/// races during rapid target reconnects while the prior interface drains
/// (~550ms total backoff so a genuinely duplicate `ffx tether` fails promptly).
const CREATE_INTERFACE_MAX_ATTEMPTS: usize = 5;
const CREATE_INTERFACE_INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const CREATE_INTERFACE_MAX_BACKOFF: Duration = Duration::from_millis(200);

/// Errors occurring during target TUN, Netstack3, or route provisioning.
#[derive(Debug, Error)]
pub enum TargetSetupError {
    #[error("failed to connect to target capability {protocol} at {moniker}: {detail}")]
    CapabilityConnect { protocol: &'static str, moniker: &'static str, detail: String },
    #[error("TUN setup failed: {0}")]
    Tun(String),
    #[error("Netstack3 interface setup failed: {0}")]
    Interface(String),
    #[error("Netstack3 route setup failed: {0}")]
    Route(String),
    #[error("target setup cancelled during shutdown")]
    Cancelled,
}

/// Configuration specifying how the target virtual interface should be created.
#[derive(Debug, Clone)]
pub struct TargetSetupConfig {
    pub interface_name: String,
    pub mtu: u32,
    pub port_class: fhw_net::PortClass,
    pub ipv4_addr: Option<(Ipv4Addr, u8)>,
    pub ipv6_addr: Option<(Ipv6Addr, u8)>,
    pub preempt_unrouted_fnp: bool,
    /// If `ffx` is connected over SSH/IP rather than USB-VSOCK/UART, the target
    /// IP carrying the `ffx` transport so preemption never touches it.
    pub protected_transport_ip: Option<IpAddr>,
}

/// Connected target-side FDomain service proxies required for provisioning.
#[derive(Debug)]
pub struct TargetNetServices {
    pub tun_control: ftun::ControlProxy,
    pub installer: finterfaces_admin::InstallerProxy,
    pub interfaces_state: finterfaces::StateProxy,
    pub root_interfaces: froot::InterfacesProxy,
    pub route_table_v4: froutes_admin::RouteTableV4Proxy,
    pub route_table_v6: froutes_admin::RouteTableV6Proxy,
}

impl TargetNetServices {
    /// Connects all required target networking protocols through RCS over FDomain.
    pub async fn from_rcs(rcs: &frcs::RemoteControlProxy) -> Result<Self, TargetSetupError> {
        // TODO(https://fxbug.dev/597383458): Configure the target network to use
        // the host virtual gateway as its DNS server (via `netcfg` or
        // synthesized Router Advertisements) and firewall external `:53` DNS
        // attempts instead of transparently intercepting and spoofing external
        // resolvers such as `8.8.8.8`.
        let tun_control = connect_capability::<ftun::ControlMarker>(rcs, TUN_MONIKER).await?;
        let installer =
            connect_capability::<finterfaces_admin::InstallerMarker>(rcs, NETSTACK_MONIKER).await?;
        let interfaces_state =
            connect_capability::<finterfaces::StateMarker>(rcs, NETSTACK_MONIKER).await?;
        let root_interfaces =
            connect_capability::<froot::InterfacesMarker>(rcs, NETSTACK_MONIKER).await?;
        let route_table_v4 =
            connect_capability::<froutes_admin::RouteTableV4Marker>(rcs, NETSTACK_MONIKER).await?;
        let route_table_v6 =
            connect_capability::<froutes_admin::RouteTableV6Marker>(rcs, NETSTACK_MONIKER).await?;

        Ok(Self {
            tun_control,
            installer,
            interfaces_state,
            root_interfaces,
            route_table_v4,
            route_table_v6,
        })
    }
}

async fn connect_capability<P: DiscoverableProtocolMarker>(
    rcs: &frcs::RemoteControlProxy,
    moniker: &'static str,
) -> Result<P::Proxy, TargetSetupError> {
    let (proxy, server_end) = rcs.domain().create_proxy::<P>();
    rcs.connect_capability(
        moniker,
        fsys::OpenDirType::ExposedDir,
        P::PROTOCOL_NAME,
        server_end.into_channel(),
    )
    .await
    .map_err(|err| TargetSetupError::CapabilityConnect {
        protocol: P::PROTOCOL_NAME,
        moniker,
        detail: err.to_string(),
    })?
    .map_err(|err| TargetSetupError::CapabilityConnect {
        protocol: P::PROTOCOL_NAME,
        moniker,
        detail: format!("{err:?}"),
    })?;
    Ok(proxy)
}

#[derive(Debug)]
struct PreemptedInterface {
    id: u64,
    name: String,
    control: finterfaces_admin::ControlProxy,
}

/// Holder for temporarily disabled unrouted `fnp*` interfaces.
///
/// Clean shutdown must call [`TargetTetherSession::teardown`], which awaits
/// [`Self::restore`] so every `Control.Enable` RPC completes over FDomain
/// before the process exits. If dropped without calling `restore`, a warning
/// is logged rather than spawning a detached task that could race runtime exit.
#[derive(Debug, Default)]
struct PreemptedInterfaces {
    handles: Vec<PreemptedInterface>,
}

impl PreemptedInterfaces {
    fn new(handles: Vec<PreemptedInterface>) -> Self {
        Self { handles }
    }

    fn names(&self) -> Vec<String> {
        self.handles.iter().map(|p| p.name.clone()).collect()
    }

    async fn restore(mut self) {
        let handles = std::mem::take(&mut self.handles);
        restore_preempted_interfaces(handles).await;
    }
}

impl Drop for PreemptedInterfaces {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            let names: Vec<&str> = self.handles.iter().map(|p| p.name.as_str()).collect();
            warn!(
                "TargetTetherSession dropped without calling teardown().await; \
                 {} preempted interface(s) were not awaited for re-enablement: {names:?}",
                self.handles.len()
            );
        }
    }
}

struct PreparedInterface {
    interface_id: u64,
    tun_device: ftun::DeviceProxy,
    base_port_id: u8,
    tun_port: ftun::PortProxy,
    device_control: finterfaces_admin::DeviceControlProxy,
    interface_control: finterfaces_admin::ControlProxy,
    address_providers: Vec<finterfaces_admin::AddressStateProviderProxy>,
}

/// Live strong-owned target reverse-tether session.
///
/// Dropping this handle closes `RouteSetV{4,6}`, `AddressStateProvider`s,
/// `Control`, `DeviceControl`, `tun::Port`, and `tun::Device`, deterministically
/// removing routes, addresses, interface, and TUN device on the target.
/// Call [`Self::teardown`] on clean shutdown to flush explicit interface
/// removal and await re-enabling any preempted `fnp*` interfaces before exiting.
#[derive(Debug)]
pub struct TargetTetherSession {
    pub interface_id: u64,
    pub interface_name: String,
    pub tun_device: ftun::DeviceProxy,
    pub base_port_id: u8,
    pub preempted_interfaces: Vec<String>,
    // Strong-ownership handles kept alive for the session duration:
    _tun_port: ftun::PortProxy,
    _device_control: finterfaces_admin::DeviceControlProxy,
    interface_control: finterfaces_admin::ControlProxy,
    _address_providers: Vec<finterfaces_admin::AddressStateProviderProxy>,
    _route_set_v4: Option<froutes_admin::RouteSetV4Proxy>,
    _route_set_v6: Option<froutes_admin::RouteSetV6Proxy>,
    preempted_handles: PreemptedInterfaces,
}

impl TargetTetherSession {
    /// Provisions the pure-IP dual-stack TUN interface, addresses, and on-link
    /// subnet and default routes on the target device.
    ///
    /// Unrouted `fnp*` preemption is deferred until just before enabling the
    /// newly created interface. If `cancel` resolves or any subsequent step
    /// fails, any preempted interfaces are deterministically re-enabled via
    /// `.await` before returning `Err(...)`.
    pub async fn establish(
        services: &TargetNetServices,
        config: &TargetSetupConfig,
        cancel: impl Future<Output = ()>,
    ) -> Result<Self, TargetSetupError> {
        tokio::pin!(cancel);

        let prepared = tokio::select! {
            biased;
            () = &mut cancel => return Err(TargetSetupError::Cancelled),
            res = Self::prepare_interface(services, config) => res?,
        };

        let mut preempted_list = Vec::new();
        if config.preempt_unrouted_fnp {
            let cancelled = tokio::select! {
                biased;
                () = &mut cancel => true,
                () = preempt_unrouted_fnp_interfaces(
                    &services.interfaces_state,
                    &services.root_interfaces,
                    &config.interface_name,
                    config.protected_transport_ip,
                    &mut preempted_list,
                ) => false,
            };
            if cancelled {
                restore_preempted_interfaces(preempted_list).await;
                return Err(TargetSetupError::Cancelled);
            }
        }
        let preempted_handles = PreemptedInterfaces::new(preempted_list);

        let route_result = tokio::select! {
            biased;
            () = &mut cancel => Err(TargetSetupError::Cancelled),
            res = Self::enable_and_route(
                services,
                config,
                prepared.interface_id,
                &prepared.interface_control,
                &prepared.address_providers,
            ) => res,
        };

        let (route_set_v4, route_set_v6) = match route_result {
            Ok(parts) => parts,
            Err(err) => {
                preempted_handles.restore().await;
                return Err(err);
            }
        };

        let preempted_interfaces = preempted_handles.names();
        info!(
            "established target interface '{}' (id={}, mtu={})",
            config.interface_name, prepared.interface_id, config.mtu
        );

        Ok(Self {
            interface_id: prepared.interface_id,
            interface_name: config.interface_name.clone(),
            tun_device: prepared.tun_device,
            base_port_id: prepared.base_port_id,
            preempted_interfaces,
            _tun_port: prepared.tun_port,
            _device_control: prepared.device_control,
            interface_control: prepared.interface_control,
            _address_providers: prepared.address_providers,
            _route_set_v4: route_set_v4,
            _route_set_v6: route_set_v6,
            preempted_handles,
        })
    }

    async fn prepare_interface(
        services: &TargetNetServices,
        config: &TargetSetupConfig,
    ) -> Result<PreparedInterface, TargetSetupError> {
        let domain = services.tun_control.domain();

        // Size `min_rx_buffer_length` to at least `config.mtu` so Netstack3's
        // netdevice session allocates buffers large enough for MTU > 2048.
        let (tun_device, tun_device_server) = domain.create_proxy::<ftun::DeviceMarker>();
        services
            .tun_control
            .create_device(
                &ftun::DeviceConfig {
                    base: Some(ftun::BaseDeviceConfig {
                        min_rx_buffer_length: Some(config.mtu),
                        ..Default::default()
                    }),
                    blocking: Some(true),
                    ..Default::default()
                },
                tun_device_server,
            )
            .map_err(|e| TargetSetupError::Tun(format!("CreateDevice failed: {e}")))?;

        // Netstack3 pure-IP interfaces require both IPv4 and IPv6 frame types.
        let (tun_port, tun_port_server) = domain.create_proxy::<ftun::PortMarker>();
        let port_config = ftun::DevicePortConfig {
            base: Some(ftun::BasePortConfig {
                id: Some(TUN_BASE_PORT_ID),
                mtu: Some(config.mtu),
                rx_types: Some(vec![fhw_net::FrameType::Ipv4, fhw_net::FrameType::Ipv6]),
                tx_types: Some(vec![
                    fhw_net::FrameTypeSupport {
                        type_: fhw_net::FrameType::Ipv4,
                        features: fhw_net::FRAME_FEATURES_RAW,
                        supported_flags: fhw_net::TxFlags::empty(),
                    },
                    fhw_net::FrameTypeSupport {
                        type_: fhw_net::FrameType::Ipv6,
                        features: fhw_net::FRAME_FEATURES_RAW,
                        supported_flags: fhw_net::TxFlags::empty(),
                    },
                ]),
                port_class: Some(config.port_class),
                rx_checksum_offload: Some(true),
                ..Default::default()
            }),
            online: Some(true),
            ..Default::default()
        };
        tun_device
            .add_port(port_config, tun_port_server)
            .map_err(|e| TargetSetupError::Tun(format!("AddPort failed: {e}")))?;

        // Retrieve the exact `PortId { base, salt }` from the hardware port.
        let (hw_port, hw_port_server) = domain.create_proxy::<fhw_net::PortMarker>();
        tun_port
            .get_port(hw_port_server)
            .map_err(|e| TargetSetupError::Tun(format!("Port.GetPort failed: {e}")))?;
        let port_info = hw_port.get_info().await.map_err(|e| {
            TargetSetupError::Tun(format!("hardware.network.Port.GetInfo failed: {e}"))
        })?;
        let port_id = port_info
            .id
            .ok_or_else(|| TargetSetupError::Tun("hardware PortInfo missing id".to_string()))?;

        let (hw_device_client, hw_device_server) =
            domain.create_endpoints::<fhw_net::DeviceMarker>();
        tun_device
            .get_device(hw_device_server)
            .map_err(|e| TargetSetupError::Tun(format!("Device.GetDevice failed: {e}")))?;

        let (device_control, device_control_server) =
            domain.create_proxy::<finterfaces_admin::DeviceControlMarker>();
        services
            .installer
            .install_device(hw_device_client, device_control_server)
            .map_err(|e| TargetSetupError::Interface(format!("InstallDevice failed: {e}")))?;

        let (interface_control, interface_id) =
            create_interface_with_retry(&device_control, &port_id, &config.interface_name).await?;

        let mut address_providers = Vec::new();
        if let Some((v4, prefix_len)) = config.ipv4_addr {
            let subnet = fnet::Subnet {
                addr: fnet::IpAddress::Ipv4(fnet::Ipv4Address { addr: v4.octets() }),
                prefix_len,
            };
            address_providers.push(add_address(&interface_control, subnet).await?);
        }
        if let Some((v6, prefix_len)) = config.ipv6_addr {
            let subnet = fnet::Subnet {
                addr: fnet::IpAddress::Ipv6(fnet::Ipv6Address { addr: v6.octets() }),
                prefix_len,
            };
            address_providers.push(add_address(&interface_control, subnet).await?);
        }

        Ok(PreparedInterface {
            interface_id,
            tun_device,
            base_port_id: port_id.base,
            tun_port,
            device_control,
            interface_control,
            address_providers,
        })
    }

    async fn enable_and_route(
        services: &TargetNetServices,
        config: &TargetSetupConfig,
        interface_id: u64,
        interface_control: &finterfaces_admin::ControlProxy,
        address_providers: &[finterfaces_admin::AddressStateProviderProxy],
    ) -> Result<
        (Option<froutes_admin::RouteSetV4Proxy>, Option<froutes_admin::RouteSetV6Proxy>),
        TargetSetupError,
    > {
        let domain = services.tun_control.domain();

        // Enable the interface before waiting for address assignment.
        let _did_enable = interface_control
            .enable()
            .await
            .map_err(|e| TargetSetupError::Interface(format!("Control.Enable FIDL error: {e}")))?
            .map_err(|e| TargetSetupError::Interface(format!("Control.Enable failed: {e:?}")))?;

        for asp in address_providers {
            wait_for_address_assigned(asp).await?;
        }

        // Install masked on-link subnet routes (avoiding longest-prefix hijacking
        // by overlapping subnets such as 10.0.2.0/24) alongside default routes.
        let grant = interface_control.get_authorization_for_interface().await.map_err(|e| {
            TargetSetupError::Route(format!("GetAuthorizationForInterface failed: {e}"))
        })?;

        let route_set_v4 = if let Some((v4_addr, prefix_len)) = config.ipv4_addr {
            let masked_v4 = mask_ipv4_prefix(v4_addr, prefix_len)?;
            let token =
                grant.token.duplicate_handle(Rights::SAME_RIGHTS).await.map_err(|e| {
                    TargetSetupError::Route(format!("duplicate auth token v4: {e}"))
                })?;
            let (route_set, server_end) = domain.create_proxy::<froutes_admin::RouteSetV4Marker>();
            services
                .route_table_v4
                .new_route_set(server_end)
                .map_err(|e| TargetSetupError::Route(format!("NewRouteSetV4 failed: {e}")))?;
            route_set
                .authenticate_for_interface(fnet_resources::ProofOfInterfaceAuthorization {
                    interface_id: grant.interface_id,
                    token,
                })
                .await
                .map_err(|e| TargetSetupError::Route(format!("AuthenticateV4 FIDL error: {e}")))?
                .map_err(|e| TargetSetupError::Route(format!("AuthenticateV4 failed: {e:?}")))?;
            if prefix_len > 0 {
                add_route_v4(&route_set, interface_id, masked_v4, prefix_len).await?;
            }
            add_route_v4(&route_set, interface_id, Ipv4Addr::UNSPECIFIED, 0).await?;
            Some(route_set)
        } else {
            None
        };

        let route_set_v6 = if let Some((v6_addr, prefix_len)) = config.ipv6_addr {
            let masked_v6 = mask_ipv6_prefix(v6_addr, prefix_len)?;
            let token =
                grant.token.duplicate_handle(Rights::SAME_RIGHTS).await.map_err(|e| {
                    TargetSetupError::Route(format!("duplicate auth token v6: {e}"))
                })?;
            let (route_set, server_end) = domain.create_proxy::<froutes_admin::RouteSetV6Marker>();
            services
                .route_table_v6
                .new_route_set(server_end)
                .map_err(|e| TargetSetupError::Route(format!("NewRouteSetV6 failed: {e}")))?;
            route_set
                .authenticate_for_interface(fnet_resources::ProofOfInterfaceAuthorization {
                    interface_id: grant.interface_id,
                    token,
                })
                .await
                .map_err(|e| TargetSetupError::Route(format!("AuthenticateV6 FIDL error: {e}")))?
                .map_err(|e| TargetSetupError::Route(format!("AuthenticateV6 failed: {e:?}")))?;
            if prefix_len > 0 {
                add_route_v6(&route_set, interface_id, masked_v6, prefix_len).await?;
            }
            add_route_v6(&route_set, interface_id, Ipv6Addr::UNSPECIFIED, 0).await?;
            Some(route_set)
        } else {
            None
        };

        Ok((route_set_v4, route_set_v6))
    }

    /// Cleanly tears down the virtual interface, routes, and TUN device and
    /// awaits re-enabling any temporarily preempted unrouted `fnp*` interfaces.
    pub async fn teardown(self) {
        let Self {
            interface_id,
            interface_name,
            tun_device,
            base_port_id: _,
            preempted_interfaces: _,
            _tun_port,
            _device_control,
            interface_control,
            _address_providers,
            _route_set_v4,
            _route_set_v6,
            preempted_handles,
        } = self;

        // Drop route sets and address providers first, then explicitly flush
        // `Control.Remove` over FDomain so teardown is transmitted to Netstack3
        // before returning even if no interfaces were preempted (or `tun_device`
        // still has a clone in `TunFidlTransport`).
        drop(_route_set_v4);
        drop(_route_set_v6);
        drop(_address_providers);
        match interface_control.remove().await {
            Ok(Ok(())) => {
                debug!("removed target tether interface '{interface_name}' (id={interface_id})");
            }
            Ok(Err(err)) => {
                debug!(
                    "Control.Remove for '{interface_name}' (id={interface_id}) returned {err:?}"
                );
            }
            Err(err) => {
                debug!(
                    "Control.Remove for '{interface_name}' (id={interface_id}) failed \
                     (target likely disconnected): {err}"
                );
            }
        }
        drop(interface_control);
        drop(_device_control);
        drop(_tun_port);
        drop(tun_device);

        preempted_handles.restore().await;
    }
}

fn mask_ipv4_prefix(addr: Ipv4Addr, prefix_len: u8) -> Result<Ipv4Addr, TargetSetupError> {
    if prefix_len > 32 {
        return Err(TargetSetupError::Route(format!("invalid IPv4 prefix length {prefix_len}")));
    }
    let mask = if prefix_len == 0 { 0 } else { !0u32 << (32 - prefix_len) };
    Ok(Ipv4Addr::from(u32::from(addr) & mask))
}

fn mask_ipv6_prefix(addr: Ipv6Addr, prefix_len: u8) -> Result<Ipv6Addr, TargetSetupError> {
    if prefix_len > 128 {
        return Err(TargetSetupError::Route(format!("invalid IPv6 prefix length {prefix_len}")));
    }
    let mask = if prefix_len == 0 { 0 } else { !0u128 << (128 - prefix_len) };
    Ok(Ipv6Addr::from(u128::from(addr) & mask))
}

async fn add_route_v4(
    route_set: &froutes_admin::RouteSetV4Proxy,
    interface_id: u64,
    dest: Ipv4Addr,
    prefix_len: u8,
) -> Result<(), TargetSetupError> {
    let _did_add = route_set
        .add_route(&froutes::RouteV4 {
            destination: fnet::Ipv4AddressWithPrefix {
                addr: fnet::Ipv4Address { addr: dest.octets() },
                prefix_len,
            },
            action: froutes::RouteActionV4::Forward(froutes::RouteTargetV4 {
                outbound_interface: interface_id,
                next_hop: None,
            }),
            properties: froutes::RoutePropertiesV4 {
                specified_properties: Some(froutes::SpecifiedRouteProperties {
                    metric: Some(froutes::SpecifiedMetric::InheritedFromInterface(froutes::Empty)),
                    ..Default::default()
                }),
                ..Default::default()
            },
        })
        .await
        .map_err(|e| TargetSetupError::Route(format!("AddRouteV4 FIDL error: {e}")))?
        .map_err(|e| TargetSetupError::Route(format!("AddRouteV4 failed: {e:?}")))?;
    Ok(())
}

async fn add_route_v6(
    route_set: &froutes_admin::RouteSetV6Proxy,
    interface_id: u64,
    dest: Ipv6Addr,
    prefix_len: u8,
) -> Result<(), TargetSetupError> {
    let _did_add = route_set
        .add_route(&froutes::RouteV6 {
            destination: fnet::Ipv6AddressWithPrefix {
                addr: fnet::Ipv6Address { addr: dest.octets() },
                prefix_len,
            },
            action: froutes::RouteActionV6::Forward(froutes::RouteTargetV6 {
                outbound_interface: interface_id,
                next_hop: None,
            }),
            properties: froutes::RoutePropertiesV6 {
                specified_properties: Some(froutes::SpecifiedRouteProperties {
                    metric: Some(froutes::SpecifiedMetric::InheritedFromInterface(froutes::Empty)),
                    ..Default::default()
                }),
                ..Default::default()
            },
        })
        .await
        .map_err(|e| TargetSetupError::Route(format!("AddRouteV6 FIDL error: {e}")))?
        .map_err(|e| TargetSetupError::Route(format!("AddRouteV6 failed: {e:?}")))?;
    Ok(())
}

async fn create_interface_with_retry(
    device_control: &finterfaces_admin::DeviceControlProxy,
    port_id: &fhw_net::PortId,
    interface_name: &str,
) -> Result<(finterfaces_admin::ControlProxy, u64), TargetSetupError> {
    create_interface_with_retry_backoff(
        device_control,
        port_id,
        interface_name,
        CREATE_INTERFACE_MAX_ATTEMPTS,
        CREATE_INTERFACE_INITIAL_BACKOFF,
        CREATE_INTERFACE_MAX_BACKOFF,
    )
    .await
}

async fn create_interface_with_retry_backoff(
    device_control: &finterfaces_admin::DeviceControlProxy,
    port_id: &fhw_net::PortId,
    interface_name: &str,
    max_attempts: usize,
    initial_backoff: Duration,
    max_backoff: Duration,
) -> Result<(finterfaces_admin::ControlProxy, u64), TargetSetupError> {
    let domain = device_control.domain();
    let mut backoff = initial_backoff;

    for attempt in 1..=max_attempts {
        let (interface_control, interface_control_server) =
            domain.create_proxy::<finterfaces_admin::ControlMarker>();
        device_control
            .create_interface(
                port_id,
                interface_control_server,
                finterfaces_admin::Options {
                    name: Some(interface_name.to_string()),
                    metric: Some(INTERFACE_ROUTE_METRIC),
                    ..Default::default()
                },
            )
            .map_err(|e| TargetSetupError::Interface(format!("CreateInterface failed: {e}")))?;

        match interface_control.get_id().await {
            Ok(id) => return Ok((interface_control, id)),
            Err(err) => {
                if !err.is_closed() {
                    return Err(TargetSetupError::Interface(format!(
                        "Control.GetId failed for '{interface_name}': {err}"
                    )));
                }
                let mut events = interface_control.take_event_stream();
                let removed_reason = match events.next().await {
                    Some(Ok(finterfaces_admin::ControlEvent::OnInterfaceRemoved { reason })) => {
                        Some(reason)
                    }
                    _ => None,
                };
                if removed_reason == Some(finterfaces_admin::InterfaceRemovedReason::DuplicateName)
                {
                    if attempt < max_attempts {
                        debug!(
                            "interface '{interface_name}' already exists during reconnect \
                             (attempt {attempt}/{max_attempts}); retrying in {backoff:?}"
                        );
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(max_backoff);
                        continue;
                    }
                    break;
                }
                return Err(TargetSetupError::Interface(format!(
                    "Control.GetId failed for '{interface_name}' \
                     (removed_reason={removed_reason:?}): {err}"
                )));
            }
        }
    }

    Err(TargetSetupError::Interface(format!(
        "timed out waiting for duplicate interface '{interface_name}' to clear \
         (another ffx tether instance may already be running; pass --interface-name to use a distinct name)"
    )))
}

async fn restore_preempted_interfaces(preempted_handles: Vec<PreemptedInterface>) {
    for iface in preempted_handles {
        match iface.control.enable().await {
            Ok(Ok(_)) => {
                info!("restored preempted interface '{}' (id={})", iface.name, iface.id);
            }
            Ok(Err(err)) => {
                warn!("failed to re-enable preempted interface '{}': {err:?}", iface.name);
            }
            Err(err) => {
                debug!(
                    "could not re-enable preempted interface '{}' (target likely disconnected): {err}",
                    iface.name
                );
            }
        }
    }
}

async fn add_address(
    control: &finterfaces_admin::ControlProxy,
    subnet: fnet::Subnet,
) -> Result<finterfaces_admin::AddressStateProviderProxy, TargetSetupError> {
    let (asp, asp_server) =
        control.domain().create_proxy::<finterfaces_admin::AddressStateProviderMarker>();
    control
        .add_address(
            &subnet,
            &finterfaces_admin::AddressParameters {
                // Point-to-point pure-IP link; skip DAD for immediate assignment.
                perform_dad: Some(false),
                ..Default::default()
            },
            asp_server,
        )
        .map_err(|e| TargetSetupError::Interface(format!("AddAddress failed: {e}")))?;
    Ok(asp)
}

async fn wait_for_address_assigned(
    asp: &finterfaces_admin::AddressStateProviderProxy,
) -> Result<(), TargetSetupError> {
    let mut events = asp.take_event_stream();
    loop {
        let state_fut = asp.watch_address_assignment_state();
        tokio::pin!(state_fut);
        loop {
            tokio::select! {
                res = &mut state_fut => {
                    match res {
                        Ok(
                            finterfaces::AddressAssignmentState::Assigned
                            | finterfaces::AddressAssignmentState::Optimistic,
                        ) => return Ok(()),
                        Ok(
                            finterfaces::AddressAssignmentState::Tentative
                            | finterfaces::AddressAssignmentState::Unavailable,
                        ) => break,
                        Err(err) => {
                            if err.is_closed() {
                                while let Some(ev) = events.next().await {
                                    if let Ok(
                                        finterfaces_admin::AddressStateProviderEvent::OnAddressRemoved {
                                            error,
                                        },
                                    ) = ev
                                    {
                                        return Err(TargetSetupError::Interface(format!(
                                            "address removed while waiting for assignment: {error:?}"
                                        )));
                                    }
                                }
                            }
                            return Err(TargetSetupError::Interface(format!(
                                "WatchAddressAssignmentState failed: {err}"
                            )));
                        }
                    }
                }
                event = events.next() => {
                    match event {
                        Some(Ok(finterfaces_admin::AddressStateProviderEvent::OnAddressAdded {})) => {
                            // Keep awaiting the in-flight WatchAddressAssignmentState future.
                        }
                        Some(Ok(finterfaces_admin::AddressStateProviderEvent::OnAddressRemoved {
                            error,
                        })) => {
                            return Err(TargetSetupError::Interface(format!(
                                "address removed while waiting for assignment: {error:?}"
                            )));
                        }
                        Some(Err(err)) => {
                            return Err(TargetSetupError::Interface(format!(
                                "AddressStateProvider event stream failed: {err}"
                            )));
                        }
                        None => {
                            return Err(TargetSetupError::Interface(
                                "AddressStateProvider closed before address became Assigned"
                                    .to_string(),
                            ));
                        }
                    }
                }
            }
        }
    }
}

// TODO(https://fxbug.dev/596048150): Remove unrouted `fnp*` preemption once the
// Android network provider supports multiple concurrent `fnp*` interfaces or
// prefers a routed interface over an unrouted one. Today, an online unrouted
// `fnp*` interface (e.g. Ethernet with only link-local IPv6) can keep Android
// pinned off the tether interface; disabling it via `Control.Disable` is also
// stateful rather than channel-scoped, so an abrupt FDomain disconnect without
// a target reboot cannot automatically re-enable it.
/// Inspects existing interfaces via `fuchsia.net.interfaces/State` and
/// temporarily disables any online `fnp*` interface that has neither an IPv4
/// nor an IPv6 default route and does not own `protected_transport_ip`.
async fn preempt_unrouted_fnp_interfaces(
    state: &finterfaces::StateProxy,
    root: &froot::InterfacesProxy,
    own_interface_name: &str,
    protected_transport_ip: Option<IpAddr>,
    preempted: &mut Vec<PreemptedInterface>,
) {
    let (watcher, watcher_server) = state.domain().create_proxy::<finterfaces::WatcherMarker>();
    if let Err(err) = state.get_watcher(&finterfaces::WatcherOptions::default(), watcher_server) {
        warn!("failed to open interfaces watcher for fnp* preemption: {err}");
        return;
    }

    let mut candidates = Vec::new();
    loop {
        match watcher.watch().await {
            Ok(finterfaces::Event::Existing(props)) => {
                if should_preempt_interface(&props, own_interface_name, protected_transport_ip) {
                    if let (Some(id), Some(name)) = (props.id, props.name) {
                        candidates.push((id, name));
                    }
                }
            }
            Ok(finterfaces::Event::Idle(_)) => break,
            Ok(_) => {}
            Err(err) => {
                warn!("interfaces watcher error during fnp* scan: {err}");
                break;
            }
        }
    }

    for (id, name) in candidates {
        let (control, control_server) =
            root.domain().create_proxy::<finterfaces_admin::ControlMarker>();
        if let Err(err) = root.get_admin(id, control_server) {
            warn!("fuchsia.net.root.Interfaces.GetAdmin({id}) failed for '{name}': {err}");
            continue;
        }
        match control.disable().await {
            Ok(Ok(true)) => {
                info!("temporarily preempted unrouted interface '{name}' (id={id})");
                preempted.push(PreemptedInterface { id, name, control });
            }
            Ok(Ok(false)) => {
                debug!("unrouted interface '{name}' (id={id}) was already disabled");
            }
            Ok(Err(err)) => {
                warn!("Control.Disable failed for '{name}' (id={id}): {err:?}");
            }
            Err(err) => {
                warn!("Control.Disable FIDL error for '{name}' (id={id}): {err}");
            }
        }
    }
}

fn should_preempt_interface(
    props: &finterfaces::Properties,
    own_interface_name: &str,
    protected_transport_ip: Option<IpAddr>,
) -> bool {
    let Some(name) = props.name.as_deref() else {
        return false;
    };
    if !name.starts_with(FNP_INTERFACE_PREFIX) || name == own_interface_name {
        return false;
    }
    if !props.online.unwrap_or(false) {
        return false;
    }
    if props.has_default_ipv4_route.unwrap_or(false)
        || props.has_default_ipv6_route.unwrap_or(false)
    {
        return false;
    }
    if let Some(protected_ip) = protected_transport_ip {
        if let Some(addrs) = &props.addresses {
            let owns_transport = addrs
                .iter()
                .filter_map(|a| a.addr.as_ref())
                .any(|subnet| fidl_ip_to_std(subnet.addr) == protected_ip);
            if owns_transport {
                debug!(
                    "skipping preemption of '{name}': owns active ffx transport IP {protected_ip}"
                );
                return false;
            }
        }
    }
    true
}

fn fidl_ip_to_std(ip: fnet::IpAddress) -> IpAddr {
    match ip {
        fnet::IpAddress::Ipv4(fnet::Ipv4Address { addr }) => IpAddr::V4(Ipv4Addr::from(addr)),
        fnet::IpAddress::Ipv6(fnet::Ipv6Address { addr }) => IpAddr::V6(Ipv6Addr::from(addr)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use fuchsia_sync::Mutex as SyncMutex;
    use net_declare::std_ip_v6;

    use crate::host_netstack::{DEFAULT_TARGET_V4, DEFAULT_TARGET_V6};

    /// Distinct test interface names (never the production default `fnptun0`)
    /// to keep code search and grepping unambiguous.
    const TEST_INTERFACE_NAME: &str = "testtun0";
    const TEST_OWN_FNP_INTERFACE: &str = "fnptest_own0";
    const TEST_PREEMPTED_FNP_INTERFACE: &str = "fnptest0";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FaultInjection {
        None,
        PortGetInfoMissingId,
        AddressRemoved(finterfaces_admin::AddressRemovalReason),
        RouteSetV4AddRouteError,
        HangOnEnable,
    }

    #[derive(Default)]
    struct FakeTargetState {
        preempted_disabled: AtomicBool,
        preempted_reenabled: AtomicBool,
        create_attempts: AtomicUsize,
        added_addresses: SyncMutex<Vec<fnet::Subnet>>,
        added_v4_routes: SyncMutex<Vec<froutes::RouteV4>>,
        added_v6_routes: SyncMutex<Vec<froutes::RouteV6>>,
        control_removed: AtomicBool,
        control_closed: AtomicBool,
        route_set_v4_closed: AtomicBool,
        route_set_v6_closed: AtomicBool,
        enable_started: Arc<tokio::sync::Notify>,
    }

    fn spawn_fake_interfaces_state(
        client: &Arc<fdomain_client::Client>,
        scope_h: &fuchsia_async::ScopeHandle,
    ) -> finterfaces::StateProxy {
        let (interfaces_state, mut state_stream) =
            client.create_proxy_and_stream::<finterfaces::StateMarker>();
        let state_scope = scope_h.clone();
        let _ = scope_h.spawn(async move {
            while let Some(Ok(finterfaces::StateRequest::GetWatcher { watcher, .. })) =
                state_stream.next().await
            {
                let mut watch_stream = watcher.into_stream();
                let _ = state_scope.spawn(async move {
                    let mut sent_existing = false;
                    while let Some(Ok(finterfaces::WatcherRequest::Watch { responder })) =
                        watch_stream.next().await
                    {
                        if !sent_existing {
                            sent_existing = true;
                            responder
                                .send(&finterfaces::Event::Existing(finterfaces::Properties {
                                    id: Some(7),
                                    name: Some(TEST_PREEMPTED_FNP_INTERFACE.to_string()),
                                    online: Some(true),
                                    has_default_ipv4_route: Some(false),
                                    has_default_ipv6_route: Some(false),
                                    ..Default::default()
                                }))
                                .unwrap();
                        } else {
                            responder.send(&finterfaces::Event::Idle(finterfaces::Empty)).unwrap();
                            break;
                        }
                    }
                });
            }
        });
        interfaces_state
    }

    fn spawn_fake_root_interfaces(
        client: &Arc<fdomain_client::Client>,
        scope_h: &fuchsia_async::ScopeHandle,
        state: &Arc<FakeTargetState>,
    ) -> froot::InterfacesProxy {
        let (root_interfaces, mut root_stream) =
            client.create_proxy_and_stream::<froot::InterfacesMarker>();
        let root_scope = scope_h.clone();
        let state = Arc::clone(state);
        let _ = scope_h.spawn(async move {
            while let Some(Ok(froot::InterfacesRequest::GetAdmin { id, control, .. })) =
                root_stream.next().await
            {
                assert_eq!(id, 7);
                let mut ctrl_stream = control.into_stream();
                let st = Arc::clone(&state);
                let _ = root_scope.spawn(async move {
                    while let Some(Ok(req)) = ctrl_stream.next().await {
                        match req {
                            finterfaces_admin::ControlRequest::Disable { responder } => {
                                st.preempted_disabled.store(true, Ordering::SeqCst);
                                responder.send(Ok(true)).unwrap();
                            }
                            finterfaces_admin::ControlRequest::Enable { responder } => {
                                st.preempted_reenabled.store(true, Ordering::SeqCst);
                                responder.send(Ok(true)).unwrap();
                            }
                            other => panic!("unexpected preempted control req: {other:?}"),
                        }
                    }
                });
            }
        });
        root_interfaces
    }

    fn spawn_fake_target_services(
        client: &Arc<fdomain_client::Client>,
        scope_h: &fuchsia_async::ScopeHandle,
        expected_mtu: u32,
        initial_duplicate_attempts: usize,
        fault: FaultInjection,
    ) -> (TargetNetServices, Arc<FakeTargetState>) {
        let state = Arc::new(FakeTargetState::default());

        let interfaces_state = spawn_fake_interfaces_state(client, scope_h);
        let root_interfaces = spawn_fake_root_interfaces(client, scope_h, &state);

        // Fake `fuchsia.net.tun/Control`.
        let (tun_control, mut tun_stream) = client.create_proxy_and_stream::<ftun::ControlMarker>();
        let tun_scope = scope_h.clone();
        let _ = scope_h.spawn(async move {
            while let Some(Ok(ftun::ControlRequest::CreateDevice { config, device, .. })) =
                tun_stream.next().await
            {
                assert_eq!(config.blocking, Some(true));
                assert_eq!(config.base.and_then(|b| b.min_rx_buffer_length), Some(expected_mtu));
                let mut dev_stream = device.into_stream();
                let dev_scope = tun_scope.clone();
                let _ = tun_scope.spawn(async move {
                    while let Some(Ok(req)) = dev_stream.next().await {
                        match req {
                            ftun::DeviceRequest::AddPort { config, port, .. } => {
                                let base = config.base.unwrap();
                                assert_eq!(
                                    base.rx_types.unwrap(),
                                    vec![fhw_net::FrameType::Ipv4, fhw_net::FrameType::Ipv6]
                                );
                                assert_eq!(base.rx_checksum_offload, Some(true));
                                assert_eq!(config.online, Some(true));
                                let mut port_stream = port.into_stream();
                                let port_scope = dev_scope.clone();
                                let _ = dev_scope.spawn(async move {
                                    while let Some(Ok(ftun::PortRequest::GetPort {
                                        port, ..
                                    })) = port_stream.next().await
                                    {
                                        let mut hw_stream = port.into_stream();
                                        let _ = port_scope.spawn(async move {
                                            while let Some(Ok(fhw_net::PortRequest::GetInfo {
                                                responder,
                                            })) = hw_stream.next().await
                                            {
                                                let info = if fault
                                                    == FaultInjection::PortGetInfoMissingId
                                                {
                                                    fhw_net::PortInfo::default()
                                                } else {
                                                    fhw_net::PortInfo {
                                                        id: Some(fhw_net::PortId {
                                                            base: 0,
                                                            salt: 42,
                                                        }),
                                                        ..Default::default()
                                                    }
                                                };
                                                responder.send(&info).unwrap();
                                            }
                                        });
                                    }
                                });
                            }
                            ftun::DeviceRequest::GetDevice { device: _hw_dev, .. } => {}
                            _ => {}
                        }
                    }
                });
            }
        });

        // Fake `fuchsia.net.interfaces.admin/Installer`.
        let (installer, mut inst_stream) =
            client.create_proxy_and_stream::<finterfaces_admin::InstallerMarker>();
        let inst_scope = scope_h.clone();
        let inst_state = Arc::clone(&state);
        let auth_client = Arc::clone(client);
        let _ = scope_h.spawn(async move {
            while let Some(Ok(finterfaces_admin::InstallerRequest::InstallDevice {
                device_control,
                ..
            })) = inst_stream.next().await
            {
                let mut dc_stream = device_control.into_stream();
                let dc_scope = inst_scope.clone();
                let st = Arc::clone(&inst_state);
                let cl = Arc::clone(&auth_client);
                let _ = inst_scope.spawn(async move {
                    while let Some(Ok(finterfaces_admin::DeviceControlRequest::CreateInterface {
                        port,
                        control,
                        options,
                        ..
                    })) = dc_stream.next().await
                    {
                        assert_eq!(port, fhw_net::PortId { base: 0, salt: 42 });
                        assert_eq!(options.name.as_deref(), Some(TEST_INTERFACE_NAME));
                        let attempt = st.create_attempts.fetch_add(1, Ordering::SeqCst);
                        let (mut c_stream, c_handle) = control.into_stream_and_control_handle();
                        if attempt < initial_duplicate_attempts {
                            c_handle
                                .send_on_interface_removed(
                                    finterfaces_admin::InterfaceRemovedReason::DuplicateName,
                                )
                                .unwrap();
                            drop(c_stream);
                            continue;
                        }
                        let c_scope = dc_scope.clone();
                        let st2 = Arc::clone(&st);
                        let cl2 = Arc::clone(&cl);
                        let _ = dc_scope.spawn(async move {
                            while let Some(Ok(req)) = c_stream.next().await {
                                match req {
                                    finterfaces_admin::ControlRequest::GetId { responder } => {
                                        responder.send(99).unwrap();
                                    }
                                    finterfaces_admin::ControlRequest::AddAddress {
                                        address,
                                        parameters,
                                        address_state_provider,
                                        ..
                                    } => {
                                        assert_eq!(parameters.perform_dad, Some(false));
                                        st2.added_addresses.lock().push(address);
                                        let (mut asp_stream, asp_handle) =
                                            address_state_provider.into_stream_and_control_handle();
                                        let _ = c_scope.spawn(async move {
                                            if let FaultInjection::AddressRemoved(reason) = fault {
                                                asp_handle
                                                    .send_on_address_removed(reason)
                                                    .unwrap();
                                                drop(asp_stream);
                                                return;
                                            }
                                            asp_handle.send_on_address_added().unwrap();
                                            let mut watch_calls = 0usize;
                                            while let Some(Ok(
                                                finterfaces_admin::AddressStateProviderRequest::WatchAddressAssignmentState {
                                                    responder,
                                                },
                                            )) = asp_stream.next().await
                                            {
                                                let state_resp = if watch_calls == 0 {
                                                    finterfaces::AddressAssignmentState::Tentative
                                                } else {
                                                    finterfaces::AddressAssignmentState::Assigned
                                                };
                                                watch_calls += 1;
                                                responder.send(state_resp).unwrap();
                                            }
                                        });
                                    }
                                    finterfaces_admin::ControlRequest::Enable { responder } => {
                                        st2.enable_started.notify_waiters();
                                        if fault == FaultInjection::HangOnEnable {
                                            std::future::pending::<()>().await;
                                        }
                                        responder.send(Ok(true)).unwrap();
                                    }
                                    finterfaces_admin::ControlRequest::Remove { responder } => {
                                        st2.control_removed.store(true, Ordering::SeqCst);
                                        responder.send(Ok(())).unwrap();
                                    }
                                    finterfaces_admin::ControlRequest::GetAuthorizationForInterface {
                                        responder,
                                    } => {
                                        let token = cl2.create_event();
                                        responder
                                            .send(fnet_resources::GrantForInterfaceAuthorization {
                                                interface_id: 99,
                                                token,
                                            })
                                            .unwrap();
                                    }
                                    _ => {}
                                }
                            }
                            st2.control_closed.store(true, Ordering::SeqCst);
                        });
                    }
                });
            }
        });

        // Fake RouteTableV4 & RouteTableV6.
        let (route_table_v4, mut rt4_stream) =
            client.create_proxy_and_stream::<froutes_admin::RouteTableV4Marker>();
        let rt4_scope = scope_h.clone();
        let rt4_state = Arc::clone(&state);
        let _ = scope_h.spawn(async move {
            while let Some(Ok(froutes_admin::RouteTableV4Request::NewRouteSet {
                route_set, ..
            })) = rt4_stream.next().await
            {
                let mut rs_stream = route_set.into_stream();
                let st = Arc::clone(&rt4_state);
                let _ = rt4_scope.spawn(async move {
                    while let Some(Ok(req)) = rs_stream.next().await {
                        match req {
                            froutes_admin::RouteSetV4Request::AuthenticateForInterface {
                                credential,
                                responder,
                            } => {
                                assert_eq!(credential.interface_id, 99);
                                responder.send(Ok(())).unwrap();
                            }
                            froutes_admin::RouteSetV4Request::AddRoute { route, responder } => {
                                if fault == FaultInjection::RouteSetV4AddRouteError {
                                    responder
                                        .send(Err(froutes_admin::RouteSetError::Unauthenticated))
                                        .unwrap();
                                    continue;
                                }
                                st.added_v4_routes.lock().push(route);
                                responder.send(Ok(true)).unwrap();
                            }
                            _ => {}
                        }
                    }
                    st.route_set_v4_closed.store(true, Ordering::SeqCst);
                });
            }
        });

        let (route_table_v6, mut rt6_stream) =
            client.create_proxy_and_stream::<froutes_admin::RouteTableV6Marker>();
        let rt6_scope = scope_h.clone();
        let rt6_state = Arc::clone(&state);
        let _ = scope_h.spawn(async move {
            while let Some(Ok(froutes_admin::RouteTableV6Request::NewRouteSet {
                route_set, ..
            })) = rt6_stream.next().await
            {
                let mut rs_stream = route_set.into_stream();
                let st = Arc::clone(&rt6_state);
                let _ = rt6_scope.spawn(async move {
                    while let Some(Ok(req)) = rs_stream.next().await {
                        match req {
                            froutes_admin::RouteSetV6Request::AuthenticateForInterface {
                                credential,
                                responder,
                            } => {
                                assert_eq!(credential.interface_id, 99);
                                responder.send(Ok(())).unwrap();
                            }
                            froutes_admin::RouteSetV6Request::AddRoute { route, responder } => {
                                st.added_v6_routes.lock().push(route);
                                responder.send(Ok(true)).unwrap();
                            }
                            _ => {}
                        }
                    }
                    st.route_set_v6_closed.store(true, Ordering::SeqCst);
                });
            }
        });

        let services = TargetNetServices {
            tun_control,
            installer,
            interfaces_state,
            root_interfaces,
            route_table_v4,
            route_table_v6,
        };
        (services, state)
    }

    #[fuchsia::test]
    fn preemption_predicate_protects_routed_non_fnp_and_transport_ip() {
        let link_local = std_ip_v6!("fe80::1");
        let unrouted_fnp = finterfaces::Properties {
            id: Some(2),
            name: Some(TEST_PREEMPTED_FNP_INTERFACE.to_string()),
            online: Some(true),
            has_default_ipv4_route: Some(false),
            has_default_ipv6_route: Some(false),
            addresses: Some(vec![finterfaces::Address {
                addr: Some(fnet::Subnet {
                    addr: fnet::IpAddress::Ipv6(fnet::Ipv6Address { addr: link_local.octets() }),
                    prefix_len: 64,
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(should_preempt_interface(&unrouted_fnp, TEST_OWN_FNP_INTERFACE, None));
        assert!(!should_preempt_interface(
            &unrouted_fnp,
            TEST_OWN_FNP_INTERFACE,
            Some(IpAddr::V6(link_local))
        ));

        let routed_fnp =
            finterfaces::Properties { has_default_ipv4_route: Some(true), ..unrouted_fnp.clone() };
        assert!(!should_preempt_interface(&routed_fnp, TEST_OWN_FNP_INTERFACE, None));

        let non_fnp =
            finterfaces::Properties { name: Some("wlan0".to_string()), ..unrouted_fnp.clone() };
        assert!(!should_preempt_interface(&non_fnp, TEST_OWN_FNP_INTERFACE, None));

        let own = finterfaces::Properties {
            name: Some(TEST_OWN_FNP_INTERFACE.to_string()),
            ..unrouted_fnp
        };
        assert!(!should_preempt_interface(&own, TEST_OWN_FNP_INTERFACE, None));
    }

    #[fuchsia::test]
    async fn establish_and_teardown_provisions_dual_stack_and_restores_preempted() {
        let client = fdomain_local::local_client_empty();
        let scope = fuchsia_async::Scope::new();
        let (services, state) =
            spawn_fake_target_services(&client, &scope.to_handle(), 4096, 1, FaultInjection::None);

        let config = TargetSetupConfig {
            interface_name: TEST_INTERFACE_NAME.to_string(),
            mtu: 4096,
            port_class: fhw_net::PortClass::Virtual,
            ipv4_addr: Some((DEFAULT_TARGET_V4, 24)),
            ipv6_addr: Some((DEFAULT_TARGET_V6, 64)),
            preempt_unrouted_fnp: true,
            protected_transport_ip: None,
        };

        let session = TargetTetherSession::establish(&services, &config, std::future::pending())
            .await
            .unwrap();
        assert_eq!(session.interface_id, 99);
        assert_eq!(session.base_port_id, 0);
        assert_eq!(session.preempted_interfaces, vec![TEST_PREEMPTED_FNP_INTERFACE.to_string()]);
        assert_eq!(state.create_attempts.load(Ordering::SeqCst), 2);
        assert!(state.preempted_disabled.load(Ordering::SeqCst));
        assert!(!state.preempted_reenabled.load(Ordering::SeqCst));

        // Verify exact AddAddress payloads.
        let addrs = state.added_addresses.lock().clone();
        assert_eq!(addrs.len(), 2);
        assert_eq!(
            addrs[0],
            fnet::Subnet {
                addr: fnet::IpAddress::Ipv4(fnet::Ipv4Address { addr: DEFAULT_TARGET_V4.octets() }),
                prefix_len: 24,
            }
        );
        assert_eq!(
            addrs[1],
            fnet::Subnet {
                addr: fnet::IpAddress::Ipv6(fnet::Ipv6Address { addr: DEFAULT_TARGET_V6.octets() }),
                prefix_len: 64,
            }
        );

        // Verify both masked subnet routes AND /0 default routes were installed.
        let v4_routes = state.added_v4_routes.lock().clone();
        assert_eq!(v4_routes.len(), 2);
        assert_eq!(v4_routes[0].destination.addr.addr, [10, 0, 2, 0]);
        assert_eq!(v4_routes[0].destination.prefix_len, 24);
        assert_eq!(v4_routes[1].destination.addr.addr, [0, 0, 0, 0]);
        assert_eq!(v4_routes[1].destination.prefix_len, 0);
        for route in &v4_routes {
            assert_eq!(
                route.action,
                froutes::RouteActionV4::Forward(froutes::RouteTargetV4 {
                    outbound_interface: 99,
                    next_hop: None,
                })
            );
        }

        let v6_routes = state.added_v6_routes.lock().clone();
        assert_eq!(v6_routes.len(), 2);
        assert_eq!(
            Ipv6Addr::from(v6_routes[0].destination.addr.addr),
            std_ip_v6!("fd00:f0c5:1a::")
        );
        assert_eq!(v6_routes[0].destination.prefix_len, 64);
        assert_eq!(v6_routes[1].destination.addr.addr, [0; 16]);
        assert_eq!(v6_routes[1].destination.prefix_len, 0);
        for route in &v6_routes {
            assert_eq!(
                route.action,
                froutes::RouteActionV6::Forward(froutes::RouteTargetV6 {
                    outbound_interface: 99,
                    next_hop: None,
                })
            );
        }

        session.teardown().await;
        assert!(state.control_removed.load(Ordering::SeqCst));
        assert!(state.preempted_reenabled.load(Ordering::SeqCst));

        // Strong-owned channels should observe peer close after teardown.
        for _ in 0..20 {
            if state.control_closed.load(Ordering::SeqCst)
                && state.route_set_v4_closed.load(Ordering::SeqCst)
                && state.route_set_v6_closed.load(Ordering::SeqCst)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(state.control_closed.load(Ordering::SeqCst));
        assert!(state.route_set_v4_closed.load(Ordering::SeqCst));
        assert!(state.route_set_v6_closed.load(Ordering::SeqCst));
        scope.abort().await;
    }

    #[fuchsia::test]
    async fn establish_mid_provisioning_failures_restore_preempted_and_surface_address_removed() {
        let client = fdomain_local::local_client_empty();
        let scope = fuchsia_async::Scope::new();

        // Failure at Port.GetInfo happens before deferred preemption.
        let (services, state) = spawn_fake_target_services(
            &client,
            &scope.to_handle(),
            1500,
            0,
            FaultInjection::PortGetInfoMissingId,
        );
        let config = TargetSetupConfig {
            interface_name: TEST_INTERFACE_NAME.to_string(),
            mtu: 1500,
            port_class: fhw_net::PortClass::Virtual,
            ipv4_addr: Some((DEFAULT_TARGET_V4, 24)),
            ipv6_addr: Some((DEFAULT_TARGET_V6, 64)),
            preempt_unrouted_fnp: true,
            protected_transport_ip: None,
        };
        assert!(
            TargetTetherSession::establish(&services, &config, std::future::pending())
                .await
                .is_err()
        );
        assert!(!state.preempted_disabled.load(Ordering::SeqCst));

        // Failure during address assignment (OnAddressRemoved) surfaces the
        // exact AddressRemovalReason and restores preempted interfaces.
        let (services, state) = spawn_fake_target_services(
            &client,
            &scope.to_handle(),
            1500,
            0,
            FaultInjection::AddressRemoved(
                finterfaces_admin::AddressRemovalReason::AlreadyAssigned,
            ),
        );
        let err = TargetTetherSession::establish(&services, &config, std::future::pending())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("AlreadyAssigned"),
            "expected AlreadyAssigned reason in error, got: {err}"
        );
        assert!(state.preempted_disabled.load(Ordering::SeqCst));
        assert!(state.preempted_reenabled.load(Ordering::SeqCst));

        // Failure during RouteSetV4::AddRoute restores preempted interfaces.
        let (services, state) = spawn_fake_target_services(
            &client,
            &scope.to_handle(),
            1500,
            0,
            FaultInjection::RouteSetV4AddRouteError,
        );
        let err = TargetTetherSession::establish(&services, &config, std::future::pending())
            .await
            .unwrap_err();
        assert!(matches!(err, TargetSetupError::Route(_)));
        assert!(state.preempted_disabled.load(Ordering::SeqCst));
        assert!(state.preempted_reenabled.load(Ordering::SeqCst));

        scope.abort().await;
    }

    #[fuchsia::test]
    async fn establish_cancellation_after_preemption_awaits_reenable() {
        let client = fdomain_local::local_client_empty();
        let scope = fuchsia_async::Scope::new();
        let (services, state) = spawn_fake_target_services(
            &client,
            &scope.to_handle(),
            1500,
            0,
            FaultInjection::HangOnEnable,
        );
        let config = TargetSetupConfig {
            interface_name: TEST_INTERFACE_NAME.to_string(),
            mtu: 1500,
            port_class: fhw_net::PortClass::Virtual,
            ipv4_addr: Some((DEFAULT_TARGET_V4, 24)),
            ipv6_addr: None,
            preempt_unrouted_fnp: true,
            protected_transport_ip: None,
        };

        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let enable_started = Arc::clone(&state.enable_started);
        let trigger_cancel = async move {
            enable_started.notified().await;
            let _ = cancel_tx.send(());
        };
        let establish_fut = TargetTetherSession::establish(&services, &config, async move {
            let _ = cancel_rx.await;
        });

        let (err, ()) = tokio::join!(establish_fut, trigger_cancel);
        assert!(matches!(err, Err(TargetSetupError::Cancelled)));
        assert!(state.preempted_disabled.load(Ordering::SeqCst));
        // Re-enablement must already be complete by the time `establish` returns.
        assert!(state.preempted_reenabled.load(Ordering::SeqCst));
        scope.abort().await;
    }

    #[fuchsia::test]
    async fn create_interface_retry_exhaustion_and_non_duplicate_failure() {
        let client = fdomain_local::local_client_empty();
        let scope = fuchsia_async::Scope::new();

        // Exhaustion: server always responds with DuplicateName -> reaches timeout error.
        let (dc, mut dc_stream) =
            client.create_proxy_and_stream::<finterfaces_admin::DeviceControlMarker>();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);
        let _ = scope.spawn(async move {
            while let Some(Ok(finterfaces_admin::DeviceControlRequest::CreateInterface {
                control,
                ..
            })) = dc_stream.next().await
            {
                attempts_srv.fetch_add(1, Ordering::SeqCst);
                let (c_stream, c_handle) = control.into_stream_and_control_handle();
                c_handle
                    .send_on_interface_removed(
                        finterfaces_admin::InterfaceRemovedReason::DuplicateName,
                    )
                    .unwrap();
                drop(c_stream);
            }
        });
        let port_id = fhw_net::PortId { base: 0, salt: 1 };
        let err = create_interface_with_retry_backoff(
            &dc,
            &port_id,
            TEST_INTERFACE_NAME,
            3,
            Duration::from_millis(1),
            Duration::from_millis(2),
        )
        .await
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(
            err.to_string().contains("timed out waiting for duplicate interface"),
            "expected timeout message, got: {err}"
        );

        // Non-DuplicateName error (BadPort): fails immediately on attempt 1 without retrying.
        let (dc2, mut dc2_stream) =
            client.create_proxy_and_stream::<finterfaces_admin::DeviceControlMarker>();
        let attempts2 = Arc::new(AtomicUsize::new(0));
        let attempts2_srv = Arc::clone(&attempts2);
        let _ = scope.spawn(async move {
            while let Some(Ok(finterfaces_admin::DeviceControlRequest::CreateInterface {
                control,
                ..
            })) = dc2_stream.next().await
            {
                attempts2_srv.fetch_add(1, Ordering::SeqCst);
                let (c_stream, c_handle) = control.into_stream_and_control_handle();
                c_handle
                    .send_on_interface_removed(finterfaces_admin::InterfaceRemovedReason::BadPort)
                    .unwrap();
                drop(c_stream);
            }
        });
        let err2 = create_interface_with_retry_backoff(
            &dc2,
            &port_id,
            TEST_INTERFACE_NAME,
            5,
            Duration::from_millis(1),
            Duration::from_millis(2),
        )
        .await
        .unwrap_err();
        assert_eq!(attempts2.load(Ordering::SeqCst), 1);
        assert!(
            err2.to_string().contains("BadPort"),
            "expected BadPort reason in error, got: {err2}"
        );
        scope.abort().await;
    }

    #[fuchsia::test]
    async fn establish_single_stack_v4_only_and_v6_only() {
        let client = fdomain_local::local_client_empty();
        let scope = fuchsia_async::Scope::new();

        // IPv4-only:
        let (services_v4, state_v4) =
            spawn_fake_target_services(&client, &scope.to_handle(), 1500, 0, FaultInjection::None);
        let session_v4 = TargetTetherSession::establish(
            &services_v4,
            &TargetSetupConfig {
                interface_name: TEST_INTERFACE_NAME.to_string(),
                mtu: 1500,
                port_class: fhw_net::PortClass::Virtual,
                ipv4_addr: Some((DEFAULT_TARGET_V4, 24)),
                ipv6_addr: None,
                preempt_unrouted_fnp: false,
                protected_transport_ip: None,
            },
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(state_v4.added_addresses.lock().len(), 1);
        assert_eq!(state_v4.added_v4_routes.lock().len(), 2);
        assert!(state_v4.added_v6_routes.lock().is_empty());
        session_v4.teardown().await;

        // IPv6-only:
        let (services_v6, state_v6) =
            spawn_fake_target_services(&client, &scope.to_handle(), 1500, 0, FaultInjection::None);
        let session_v6 = TargetTetherSession::establish(
            &services_v6,
            &TargetSetupConfig {
                interface_name: TEST_INTERFACE_NAME.to_string(),
                mtu: 1500,
                port_class: fhw_net::PortClass::Virtual,
                ipv4_addr: None,
                ipv6_addr: Some((DEFAULT_TARGET_V6, 64)),
                preempt_unrouted_fnp: false,
                protected_transport_ip: None,
            },
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_eq!(state_v6.added_addresses.lock().len(), 1);
        assert!(state_v6.added_v4_routes.lock().is_empty());
        assert_eq!(state_v6.added_v6_routes.lock().len(), 2);
        session_v6.teardown().await;

        scope.abort().await;
    }

    #[fuchsia::test]
    async fn target_net_services_from_rcs_connects_required_capabilities() {
        let client = fdomain_local::local_client_empty();
        let scope = fuchsia_async::Scope::new();

        // Case 1: All 6 required capabilities succeed.
        let (rcs_ok, mut rcs_ok_stream) =
            client.create_proxy_and_stream::<frcs::RemoteControlMarker>();
        let connected_ok = Arc::new(SyncMutex::new(Vec::<(String, String)>::new()));
        let connected_ok_srv = Arc::clone(&connected_ok);
        let _ = scope.spawn(async move {
            while let Some(Ok(frcs::RemoteControlRequest::ConnectCapability {
                moniker,
                capability_name,
                responder,
                ..
            })) = rcs_ok_stream.next().await
            {
                connected_ok_srv.lock().push((moniker, capability_name));
                responder.send(Ok(())).unwrap();
            }
        });
        let _services = TargetNetServices::from_rcs(&rcs_ok).await.unwrap();
        assert_eq!(connected_ok.lock().len(), 6);

        // Case 2: Missing a required capability returns CapabilityConnect error.
        let (rcs_err, mut rcs_err_stream) =
            client.create_proxy_and_stream::<frcs::RemoteControlMarker>();
        let _ = scope.spawn(async move {
            while let Some(Ok(frcs::RemoteControlRequest::ConnectCapability {
                responder, ..
            })) = rcs_err_stream.next().await
            {
                responder.send(Err(frcs::ConnectCapabilityError::NoMatchingCapabilities)).unwrap();
            }
        });
        assert!(matches!(
            TargetNetServices::from_rcs(&rcs_err).await,
            Err(TargetSetupError::CapabilityConnect { .. })
        ));

        scope.abort().await;
    }
}
