// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Embedded unmodified host `netstack3-core` reverse-tethering stack facade
//! ([`HostNetstack`]).
//!
//! Feeds raw L3 IPv4/IPv6 frames from `FrameTransport` directly into a
//! `PureIpDevice`, enforces egress firewalling and proxy routing natively in
//! `netstack3_filter`, terminates TCP via `NatRoutines::ingress`
//! `Action::Redirect` + `TcpApi::get_original_destination()`, receives both
//! UDP/53 DNS and general UDP via `Action::TransparentProxy` + `UdpPacketMeta`
//! (preserving original destination addresses without NAT conntrack
//! collisions), serves gateway `:53` TCP DNS sockets, and lets `netstack3-core`
//! answer gateway ICMPv4/ICMPv6 Echo Requests natively.

pub mod bindings;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::{NonZeroU16, NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use log::{debug, warn};
use net_declare::{net_subnet_v4, net_subnet_v6, std_ip_v4, std_ip_v6};
use net_types::ip::{
    AddrSubnet, IpVersion as NetIpVersion, Ipv4, Ipv4Addr as NetIpv4Addr, Ipv6,
    Ipv6Addr as NetIpv6Addr, Mtu,
};
use net_types::{AddrAndZone, ScopeableAddress, SpecifiedAddr, Witness as _, ZonedAddr};
use netstack3_core::device::{
    DeviceId, PureIpDevice, PureIpDeviceCreationProperties, PureIpDeviceId,
    PureIpDeviceReceiveFrameMetadata, WeakDeviceId,
};
use netstack3_core::ip::{
    IidSecret, IpDeviceConfigurationUpdate, Ipv4DeviceConfigurationUpdate,
    Ipv6DeviceConfigurationUpdate,
};
use netstack3_core::routes::{Entry, Generation, Metric, RawMetric, RoutePreference};
use netstack3_core::socket::ShutdownType;
use netstack3_core::sync::RemoveResourceResult;
use netstack3_core::tcp::{AcceptError, ConnectionInfo, SocketInfo, TcpSocketId};
use netstack3_core::udp::{UdpRemotePort, UdpSocketId};
use netstack3_core::{
    ChecksumOffloadSpec, CoreApi, IpExt, NetworkParsingContext, RngContext as _, StackState,
    StackStateBuilder,
};
use packet::Buf;
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};
use tokio::task::JoinHandle;

use crate::egress_policy::{EgressPolicy, FilterCompileConfig};
use crate::host_netstack::bindings::{
    HostBindingsCtx, HostDeviceId, HostDeviceState, HostInstant, HostReferenceReceiver,
    HostTcpBuffers, HostTcpSocketConfig, ReceivedUdpDatagram, UdpSocketExternalData,
    VecBufAllocator,
};
use crate::transport::{IpFrame, IpVersion};

/// Default virtual gateway IPv4 address on the host `PureIpDevice`.
pub const DEFAULT_GATEWAY_V4: Ipv4Addr = std_ip_v4!("10.0.2.2");

/// Default target IPv4 address assigned to `fnptun0`.
pub const DEFAULT_TARGET_V4: Ipv4Addr = std_ip_v4!("10.0.2.15");

/// Default IPv4 subnet prefix length.
pub const DEFAULT_V4_PREFIX_LEN: u8 = 24;

/// Default virtual gateway IPv6 ULA address on the host `PureIpDevice`.
pub const DEFAULT_GATEWAY_V6: Ipv6Addr = std_ip_v6!("fd00:f0c5:1a::1");

/// Default target IPv6 ULA address assigned to `fnptun0`.
pub const DEFAULT_TARGET_V6: Ipv6Addr = std_ip_v6!("fd00:f0c5:1a::2");

/// Default IPv6 subnet prefix length.
pub const DEFAULT_V6_PREFIX_LEN: u8 = 64;

/// Standard DNS port bound on the virtual gateway for UDP and TCP queries.
pub const DNS_PORT: NonZeroU16 = NonZeroU16::new(53).unwrap();

/// Local port on the virtual gateway receiving DNAT-redirected TCP connections.
pub const TCP_PROXY_PORT: NonZeroU16 = NonZeroU16::new(15001).unwrap();

/// Local port on the virtual gateway receiving transparently proxied UDP
/// datagrams.
pub const UDP_TPROXY_PORT: NonZeroU16 = NonZeroU16::new(15002).unwrap();

const TCP_LISTEN_BACKLOG: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const DNS_TCP_LISTEN_BACKLOG: NonZeroUsize = NonZeroUsize::new(128).unwrap();
const UDP_RX_CHANNEL_CAPACITY: usize = 512;
const DNS_UDP_RX_CHANNEL_CAPACITY: usize = 256;
const HOST_ROUTE_METRIC: RawMetric = RawMetric(100);

/// Configuration for initializing [`HostNetstack`].
#[derive(Debug, Clone)]
pub struct HostNetstackConfig {
    pub gateway_v4: Ipv4Addr,
    pub gateway_v6: Ipv6Addr,
    pub mtu: u32,
    pub allow_nat64_prefix: bool,
}

impl Default for HostNetstackConfig {
    fn default() -> Self {
        Self {
            gateway_v4: DEFAULT_GATEWAY_V4,
            gateway_v6: DEFAULT_GATEWAY_V6,
            mtu: crate::args::DEFAULT_MTU,
            allow_nat64_prefix: false,
        }
    }
}

/// Errors returned while configuring or operating [`HostNetstack`].
#[derive(Debug, Error)]
pub enum HostNetstackError {
    #[error("failed to configure embedded netstack3 device: {0}")]
    DeviceConfig(String),
    #[error("failed to install embedded netstack3 filter/NAT rules: {0}")]
    FilterConfig(String),
    #[error("failed to configure embedded netstack3 socket: {0}")]
    SocketConfig(String),
    #[error("failed to send UDP datagram through embedded netstack3: {0}")]
    UdpSend(String),
}

/// Cloneable context pairing `HostBindingsCtx` and `Arc<StackState>`.
///
/// Field declaration order guarantees `bindings_ctx` drops before `core_ctx`.
#[derive(Clone)]
pub(crate) struct StackCtx {
    bindings_ctx: HostBindingsCtx,
    core_ctx: Arc<StackState<HostBindingsCtx>>,
}

impl StackCtx {
    pub(crate) fn new(tx_frames: mpsc::Sender<IpFrame>, tx_dropped_frames: Arc<AtomicU64>) -> Self {
        let mut bindings_ctx =
            HostBindingsCtx::new(tx_frames).with_tx_dropped_frames(tx_dropped_frames);
        let mut builder = StackStateBuilder::default();
        let _ = builder
            .ipv6_builder()
            .slaac_stable_secret_key(IidSecret::new_random(&mut bindings_ctx.rng()));
        let core_ctx = Arc::new(builder.build_with_ctx(&mut bindings_ctx));
        Self { bindings_ctx, core_ctx }
    }

    pub(crate) fn api(&mut self) -> CoreApi<'_, &mut HostBindingsCtx> {
        let Self { bindings_ctx, core_ctx } = self;
        core_ctx.api(bindings_ctx)
    }

    pub(crate) fn bindings_ctx(&self) -> &HostBindingsCtx {
        &self.bindings_ctx
    }
}

/// Socket handle for an accepted IPv4 or IPv6 Netstack3 core TCP connection.
#[derive(Debug)]
pub enum TcpConnHandle {
    V4(TcpSocketId<Ipv4, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>),
    V6(TcpSocketId<Ipv6, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>),
}

/// An established guest TCP connection accepted by [`HostNetstack`].
pub struct AcceptedTcpStream {
    ctx: StackCtx,
    handle: Option<TcpConnHandle>,
    buffers: HostTcpBuffers,
    orig_dst: SocketAddr,
    guest_src: SocketAddr,
}

impl fmt::Debug for AcceptedTcpStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcceptedTcpStream")
            .field("handle", &self.handle)
            .field("orig_dst", &self.orig_dst)
            .field("guest_src", &self.guest_src)
            .finish_non_exhaustive()
    }
}

impl AcceptedTcpStream {
    pub(crate) fn new(
        ctx: StackCtx,
        handle: TcpConnHandle,
        buffers: HostTcpBuffers,
        orig_dst: SocketAddr,
        guest_src: SocketAddr,
    ) -> Self {
        Self { ctx, handle: Some(handle), buffers, orig_dst, guest_src }
    }

    /// Original destination `(dst_ip, dst_port)` requested by the guest before
    /// `NatRoutines::ingress` `Action::Redirect`.
    pub fn orig_dst(&self) -> SocketAddr {
        self.orig_dst
    }

    /// Guest source `(src_ip, src_port)`.
    pub fn guest_src(&self) -> SocketAddr {
        self.guest_src
    }

    /// Reads bytes sent by the guest into `out`, notifying core so its TCP
    /// receive window opens immediately once bytes are drained.
    pub async fn read(&self, out: &mut [u8]) -> usize {
        let n = self.buffers.read_from_guest(out).await;
        if n > 0 {
            self.do_send();
        }
        n
    }

    /// Writes bytes toward the guest with backpressure against the bounded
    /// `SendBuffer`, driving core transmission immediately.
    pub async fn write_all(&self, mut data: &[u8]) -> bool {
        while !data.is_empty() {
            let Some(n) = self.buffers.write_to_guest(data).await else {
                return false;
            };
            data = &data[n..];
            self.do_send();
        }
        true
    }

    /// Initiates a clean TCP FIN half-close toward the guest and wakes any
    /// parked writer.
    pub fn shutdown_send(&self) {
        self.buffers.close_tx();
        let Some(handle) = &self.handle else {
            return;
        };
        let mut ctx = self.ctx.clone();
        match handle {
            TcpConnHandle::V4(id) => {
                let _ = ctx.api().tcp::<Ipv4>().shutdown(id, ShutdownType::Send);
            }
            TcpConnHandle::V6(id) => {
                let _ = ctx.api().tcp::<Ipv6>().shutdown(id, ShutdownType::Send);
            }
        }
    }

    fn do_send(&self) {
        let Some(handle) = &self.handle else {
            return;
        };
        let mut ctx = self.ctx.clone();
        match handle {
            TcpConnHandle::V4(id) => ctx.api().tcp::<Ipv4>().do_send(id),
            TcpConnHandle::V6(id) => ctx.api().tcp::<Ipv6>().do_send(id),
        }
    }
}

impl Drop for AcceptedTcpStream {
    fn drop(&mut self) {
        self.buffers.close_tx();
        let Some(handle) = self.handle.take() else {
            return;
        };
        let mut ctx = self.ctx.clone();
        match handle {
            TcpConnHandle::V4(id) => ctx.api().tcp::<Ipv4>().close(id),
            TcpConnHandle::V6(id) => ctx.api().tcp::<Ipv6>().close(id),
        }
    }
}

/// Owned or shared transparent UDP reply socket bound to a specific remote
/// `orig_dst` so replies are emitted with source `orig_dst` through
/// `netstack3-core` with zero manual packet serialization.
pub struct UdpReplySocket {
    ctx: StackCtx,
    inner: Option<UdpReplySocketInner>,
}

enum UdpReplySocketInner {
    OwnedV4(UdpSocketId<Ipv4, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>),
    OwnedV6(UdpSocketId<Ipv6, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>),
    /// Reuses the stack's primary TPROXY receiver socket when `orig_dst`
    /// equals `(gateway, UDP_TPROXY_PORT)` (e.g. `--allow-host-port 15002`).
    ReuseReceiverV4,
    ReuseReceiverV6,
    /// Reuses the stack's transparent DNS receiver socket when `orig_dst`
    /// equals `(gateway, DNS_PORT)`.
    ReuseDnsV4,
    ReuseDnsV6,
}

impl fmt::Debug for UdpReplySocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpReplySocket").finish_non_exhaustive()
    }
}

impl UdpReplySocket {
    /// Closes the underlying transparent UDP reply socket, awaiting any
    /// deferred resource destruction before returning.
    pub async fn close(mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        let mut ctx = self.ctx.clone();
        match inner {
            UdpReplySocketInner::OwnedV4(id) => {
                wait_removed(ctx.api().udp::<Ipv4>().close(id)).await;
            }
            UdpReplySocketInner::OwnedV6(id) => {
                wait_removed(ctx.api().udp::<Ipv6>().close(id)).await;
            }
            UdpReplySocketInner::ReuseReceiverV4
            | UdpReplySocketInner::ReuseReceiverV6
            | UdpReplySocketInner::ReuseDnsV4
            | UdpReplySocketInner::ReuseDnsV6 => {}
        }
    }
}

impl Drop for UdpReplySocket {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        let mut ctx = self.ctx.clone();
        match inner {
            UdpReplySocketInner::OwnedV4(id) => {
                if matches!(ctx.api().udp::<Ipv4>().close(id), RemoveResourceResult::Deferred(_)) {
                    warn!("IPv4 UdpReplySocket dropped with deferred core close");
                }
            }
            UdpReplySocketInner::OwnedV6(id) => {
                if matches!(ctx.api().udp::<Ipv6>().close(id), RemoveResourceResult::Deferred(_)) {
                    warn!("IPv6 UdpReplySocket dropped with deferred core close");
                }
            }
            UdpReplySocketInner::ReuseReceiverV4
            | UdpReplySocketInner::ReuseReceiverV6
            | UdpReplySocketInner::ReuseDnsV4
            | UdpReplySocketInner::ReuseDnsV6 => {}
        }
    }
}

fn assert_removed<R, D>(result: RemoveResourceResult<R, D>, context: &str) {
    match result {
        RemoveResourceResult::Removed(_) => {}
        RemoveResourceResult::Deferred(_) => {
            panic!("{context}: resource removal was unexpectedly deferred");
        }
    }
}

fn assert_removed_or_panicking<R, D>(result: RemoveResourceResult<R, D>, context: &str) {
    match result {
        RemoveResourceResult::Removed(_) => {}
        RemoveResourceResult::Deferred(_) => {
            if !std::thread::panicking() {
                panic!("{context}: resource removal was unexpectedly deferred");
            }
        }
    }
}

async fn wait_removed<R, T>(result: RemoveResourceResult<R, HostReferenceReceiver<T>>) {
    if let RemoveResourceResult::Deferred(rx) = result {
        let _ = rx.wait().await;
    }
}

/// Inbound UDP datagram channels emitted by [`HostNetstack`].
#[derive(Debug)]
pub struct HostNetstackReceivers {
    pub dns_udp_rx: mpsc::Receiver<ReceivedUdpDatagram>,
    pub tproxy_udp_rx: mpsc::Receiver<ReceivedUdpDatagram>,
}

/// IP-version-specific helpers for unifying IPv4/IPv6 socket operations.
trait HostNetstackIpExt: IpExt {
    fn wrap_tcp_handle(
        id: TcpSocketId<Self, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>,
    ) -> TcpConnHandle;

    fn into_std_ip(addr: Self::Addr) -> IpAddr;
}

impl HostNetstackIpExt for Ipv4 {
    fn wrap_tcp_handle(
        id: TcpSocketId<Self, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>,
    ) -> TcpConnHandle {
        TcpConnHandle::V4(id)
    }

    fn into_std_ip(addr: NetIpv4Addr) -> IpAddr {
        IpAddr::V4(addr.into())
    }
}

impl HostNetstackIpExt for Ipv6 {
    fn wrap_tcp_handle(
        id: TcpSocketId<Self, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>,
    ) -> TcpConnHandle {
        TcpConnHandle::V6(id)
    }

    fn into_std_ip(addr: NetIpv6Addr) -> IpAddr {
        IpAddr::V6(addr.into())
    }
}

/// Attaches the host `PureIpDevice` zone to non-loopback scoped addresses
/// (such as IPv6 link-local `fe80::/10`) so `netstack3-core` never rejects
/// them with `ZonedAddressError::RequiredZoneNotProvided`.
fn zoned_addr<A: net_types::ip::IpAddress + ScopeableAddress>(
    addr: SpecifiedAddr<A>,
    device: Option<&PureIpDeviceId<HostBindingsCtx>>,
) -> ZonedAddr<SpecifiedAddr<A>, DeviceId<HostBindingsCtx>> {
    if !addr.get().is_loopback() {
        if let Some(dev) = device {
            if let Some(zoned) = AddrAndZone::new(addr, dev.clone().into()) {
                return ZonedAddr::Zoned(zoned);
            }
        }
    }
    ZonedAddr::Unzoned(addr)
}

/// Embedded unmodified host `netstack3-core` stack implementing pure
/// `netstack3-core` reverse-tethering.
pub struct HostNetstack {
    ctx: StackCtx,
    gateway_v4: Ipv4Addr,
    gateway_v6: Ipv6Addr,
    pure_ip_device: Option<PureIpDeviceId<HostBindingsCtx>>,
    v4_tcp_listener: Option<TcpSocketId<Ipv4, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    v6_tcp_listener: Option<TcpSocketId<Ipv6, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    v4_dns_tcp_listener: Option<TcpSocketId<Ipv4, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    v6_dns_tcp_listener: Option<TcpSocketId<Ipv6, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    v4_dns_udp: Option<UdpSocketId<Ipv4, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    v6_dns_udp: Option<UdpSocketId<Ipv6, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    v4_udp_tproxy: Option<UdpSocketId<Ipv4, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    v6_udp_tproxy: Option<UdpSocketId<Ipv6, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>>,
    tcp_accept_notify: Arc<Notify>,
    dns_accept_notify: Arc<Notify>,
    /// Serializes ephemeral transparent UDP reply socket bind/send/close for
    /// foreign-addressed UDP/53 DNS replies (e.g. guest queried `8.8.8.8:53`)
    /// so concurrent replies to the same DNS server never collide on bind.
    dns_reply_lock: AsyncMutex<()>,
    timer_task: Option<JoinHandle<()>>,
    shut_down: bool,
}

impl fmt::Debug for HostNetstack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostNetstack")
            .field("gateway_v4", &self.gateway_v4)
            .field("gateway_v6", &self.gateway_v6)
            .field("pure_ip_device", &self.pure_ip_device)
            .finish_non_exhaustive()
    }
}

impl HostNetstack {
    /// Builds and initializes the embedded `netstack3-core` stack with a
    /// `PureIpDevice`, virtual gateway addresses, on-link routes, compiled
    /// `netstack3_filter` firewall + UDP TPROXY + NAT Redirect routines, and
    /// TCP/UDP/DNS proxy sockets.
    pub fn new(
        config: HostNetstackConfig,
        policy: &EgressPolicy,
        blocked_egress: Arc<AtomicU64>,
        tx_dropped_frames: Arc<AtomicU64>,
        tx_frames: mpsc::Sender<IpFrame>,
    ) -> Result<(Self, HostNetstackReceivers), HostNetstackError> {
        let mut ctx = StackCtx::new(tx_frames, tx_dropped_frames);

        // 1. Add PureIpDevice (default TransmitQueueConfiguration::None sends
        //    directly into DeviceLayerEventDispatcher::send_ip_packet).
        let pure_ip_id = ctx.api().device::<PureIpDevice>().add_device(
            HostDeviceId {
                id: NonZeroU64::new(1).expect("1 is non-zero"),
                name: "tether-host".to_string(),
            },
            PureIpDeviceCreationProperties {
                max_mtu: Mtu::new(config.mtu),
                tx_offload_spec: ChecksumOffloadSpec::none(),
            },
            HOST_ROUTE_METRIC,
            HostDeviceState,
            VecBufAllocator,
        );
        let device_id: DeviceId<HostBindingsCtx> = pure_ip_id.clone().into();

        // 2. Enable IPv4 and IPv6 without DAD/GMP/RS chatter on the virtual link.
        let _ = ctx
            .api()
            .device_ip::<Ipv4>()
            .update_configuration(
                &device_id,
                Ipv4DeviceConfigurationUpdate {
                    ip_config: IpDeviceConfigurationUpdate {
                        ip_enabled: Some(true),
                        gmp_enabled: Some(false),
                        dad_transmits: Some(None),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .map_err(|e| HostNetstackError::DeviceConfig(format!("IPv4 config: {e:?}")))?;

        let _ = ctx
            .api()
            .device_ip::<Ipv6>()
            .update_configuration(
                &device_id,
                Ipv6DeviceConfigurationUpdate {
                    max_router_solicitations: Some(None),
                    ip_config: IpDeviceConfigurationUpdate {
                        ip_enabled: Some(true),
                        gmp_enabled: Some(false),
                        dad_transmits: Some(None),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .map_err(|e| HostNetstackError::DeviceConfig(format!("IPv6 config: {e:?}")))?;

        // 3. Assign virtual gateway IPv4 & IPv6 addresses.
        let gateway_v4_net = NetIpv4Addr::new(config.gateway_v4.octets());
        let gateway_v4_spec = SpecifiedAddr::new(gateway_v4_net).ok_or_else(|| {
            HostNetstackError::DeviceConfig("gateway_v4 must be specified".to_string())
        })?;
        let v4_addr = AddrSubnet::new(gateway_v4_net, DEFAULT_V4_PREFIX_LEN)
            .map_err(|e| HostNetstackError::DeviceConfig(format!("IPv4 addr: {e:?}")))?;
        ctx.api()
            .device_ip::<Ipv4>()
            .add_ip_addr_subnet(&device_id, v4_addr)
            .map_err(|e| HostNetstackError::DeviceConfig(format!("add IPv4 addr: {e:?}")))?;

        let gateway_v6_net = NetIpv6Addr::from_bytes(config.gateway_v6.octets());
        let gateway_v6_spec = SpecifiedAddr::new(gateway_v6_net).ok_or_else(|| {
            HostNetstackError::DeviceConfig("gateway_v6 must be specified".to_string())
        })?;
        let v6_addr = AddrSubnet::new(gateway_v6_net, DEFAULT_V6_PREFIX_LEN)
            .map_err(|e| HostNetstackError::DeviceConfig(format!("IPv6 addr: {e:?}")))?;
        ctx.api()
            .device_ip::<Ipv6>()
            .add_ip_addr_subnet(&device_id, v6_addr)
            .map_err(|e| HostNetstackError::DeviceConfig(format!("add IPv6 addr: {e:?}")))?;

        // 4. Install default on-link routes out `PureIpDevice` so replies reach
        //    any guest address on the TUN link.
        let v4_table = ctx.api().routes::<Ipv4>().main_table_id();
        ctx.api().routes::<Ipv4>().set_routes(
            &v4_table,
            vec![
                Entry {
                    subnet: net_subnet_v4!("0.0.0.0/0"),
                    device: device_id.clone(),
                    gateway: None,
                    metric: Metric::MetricTracksInterface(HOST_ROUTE_METRIC),
                    route_preference: RoutePreference::Medium,
                }
                .with_generation(Generation::initial()),
            ],
        );

        let v6_table = ctx.api().routes::<Ipv6>().main_table_id();
        ctx.api().routes::<Ipv6>().set_routes(
            &v6_table,
            vec![
                Entry {
                    subnet: net_subnet_v6!("::/0"),
                    device: device_id,
                    gateway: None,
                    metric: Metric::MetricTracksInterface(HOST_ROUTE_METRIC),
                    route_preference: RoutePreference::Medium,
                }
                .with_generation(Generation::initial()),
            ],
        );

        // 5. Compile and install unified `netstack3_filter` firewall, UDP
        //    TPROXY, and NAT Redirect routines for IPv4 & IPv6.
        let filter_config = FilterCompileConfig {
            gateway_v4: config.gateway_v4,
            gateway_v6: config.gateway_v6,
            tcp_proxy_port: TCP_PROXY_PORT,
            udp_tproxy_port: UDP_TPROXY_PORT,
            allow_nat64_prefix: config.allow_nat64_prefix,
            blocked_egress,
        };
        let (v4_routines, v6_routines) = policy.compile_netstack3_filter_routines(&filter_config);
        ctx.api()
            .filter()
            .set_filter_state(v4_routines, v6_routines)
            .map_err(|e| HostNetstackError::FilterConfig(format!("{e:?}")))?;

        // 6. Bind ordinary (non-transparent) TCP proxy listeners on
        //    `(gateway, TCP_PROXY_PORT)`.
        let tcp_accept_notify = Arc::new(Notify::new());
        let v4_tcp_listener = bind_tcp_listener::<Ipv4>(
            &mut ctx,
            gateway_v4_spec,
            TCP_PROXY_PORT,
            TCP_LISTEN_BACKLOG,
            Arc::clone(&tcp_accept_notify),
            Some(&pure_ip_id),
        )?;
        let v6_tcp_listener = bind_tcp_listener::<Ipv6>(
            &mut ctx,
            gateway_v6_spec,
            TCP_PROXY_PORT,
            TCP_LISTEN_BACKLOG,
            Arc::clone(&tcp_accept_notify),
            Some(&pure_ip_id),
        )?;

        // 7. Bind ordinary TCP DNS listeners on `(gateway, 53)`.
        let dns_accept_notify = Arc::new(Notify::new());
        let v4_dns_tcp_listener = bind_tcp_listener::<Ipv4>(
            &mut ctx,
            gateway_v4_spec,
            DNS_PORT,
            DNS_TCP_LISTEN_BACKLOG,
            Arc::clone(&dns_accept_notify),
            Some(&pure_ip_id),
        )?;
        let v6_dns_tcp_listener = bind_tcp_listener::<Ipv6>(
            &mut ctx,
            gateway_v6_spec,
            DNS_PORT,
            DNS_TCP_LISTEN_BACKLOG,
            Arc::clone(&dns_accept_notify),
            Some(&pure_ip_id),
        )?;

        // 8. Bind transparent UDP DNS sockets on `(gateway, 53)` to receive
        //    both gateway-addressed and transparently intercepted UDP/53
        //    queries with their original destination preserved.
        let (dns_udp_tx, dns_udp_rx) = mpsc::channel(DNS_UDP_RX_CHANNEL_CAPACITY);
        let v4_dns_udp = bind_udp_receiver::<Ipv4>(
            &mut ctx,
            gateway_v4_spec,
            DNS_PORT,
            dns_udp_tx.clone(),
            true,
            Some(&pure_ip_id),
            "IPv4 DNS UDP",
        )?;
        let v6_dns_udp = bind_udp_receiver::<Ipv6>(
            &mut ctx,
            gateway_v6_spec,
            DNS_PORT,
            dns_udp_tx,
            true,
            Some(&pure_ip_id),
            "IPv6 DNS UDP",
        )?;

        // 9. Bind transparent UDP proxy receiver sockets on `(gateway, UDP_TPROXY_PORT)`.
        let (tproxy_udp_tx, tproxy_udp_rx) = mpsc::channel(UDP_RX_CHANNEL_CAPACITY);
        let v4_udp_tproxy = bind_udp_receiver::<Ipv4>(
            &mut ctx,
            gateway_v4_spec,
            UDP_TPROXY_PORT,
            tproxy_udp_tx.clone(),
            true,
            Some(&pure_ip_id),
            "IPv4 UDP TPROXY",
        )?;
        let v6_udp_tproxy = bind_udp_receiver::<Ipv6>(
            &mut ctx,
            gateway_v6_spec,
            UDP_TPROXY_PORT,
            tproxy_udp_tx,
            true,
            Some(&pure_ip_id),
            "IPv6 UDP TPROXY",
        )?;

        // 10. Spawn async Tokio timer driver for TCP RTO, conntrack GC, IP
        //     reassembly timeouts, delayed ACK, TIME_WAIT, etc.
        let timer_ctx = ctx.clone();
        let timer_task = tokio::spawn(run_timer_loop(timer_ctx));

        let stack = Self {
            ctx,
            gateway_v4: config.gateway_v4,
            gateway_v6: config.gateway_v6,
            pure_ip_device: Some(pure_ip_id),
            v4_tcp_listener: Some(v4_tcp_listener),
            v6_tcp_listener: Some(v6_tcp_listener),
            v4_dns_tcp_listener: Some(v4_dns_tcp_listener),
            v6_dns_tcp_listener: Some(v6_dns_tcp_listener),
            v4_dns_udp: Some(v4_dns_udp),
            v6_dns_udp: Some(v6_dns_udp),
            v4_udp_tproxy: Some(v4_udp_tproxy),
            v6_udp_tproxy: Some(v6_udp_tproxy),
            tcp_accept_notify,
            dns_accept_notify,
            dns_reply_lock: AsyncMutex::new(()),
            timer_task: Some(timer_task),
            shut_down: false,
        };
        let receivers = HostNetstackReceivers { dns_udp_rx, tproxy_udp_rx };
        Ok((stack, receivers))
    }

    /// Injects a raw outbound guest IPv4 or IPv6 frame directly into the
    /// embedded `netstack3-core` `PureIpDevice`.
    pub fn receive_frame(&self, frame: IpFrame) {
        let Some(device_id) = self.pure_ip_device.clone() else {
            return;
        };
        let ip_version = match frame.version {
            IpVersion::V4 => NetIpVersion::V4,
            IpVersion::V6 => NetIpVersion::V6,
        };
        let mut ctx = self.ctx.clone();
        ctx.api().device::<PureIpDevice>().receive_frame(
            PureIpDeviceReceiveFrameMetadata {
                device_id,
                ip_version,
                parsing_context: NetworkParsingContext::default(),
                gso_info: None,
            },
            Buf::new(frame.bytes, ..),
        );
    }

    /// Waits for and accepts the next DNAT-redirected IPv4 or IPv6 guest TCP
    /// connection, recovering its pre-NAT `(orig_dst_ip, orig_dst_port)` via
    /// `TcpApi::get_original_destination()`.
    pub async fn accept_tcp(&self) -> AcceptedTcpStream {
        loop {
            let notified = self.tcp_accept_notify.notified();
            if let Some(listener) = self.v4_tcp_listener.as_ref() {
                if let Some(stream) = self.try_accept_tcp::<Ipv4>(listener, None, "IPv4 TCP") {
                    return stream;
                }
            }
            if let Some(listener) = self.v6_tcp_listener.as_ref() {
                if let Some(stream) = self.try_accept_tcp::<Ipv6>(listener, None, "IPv6 TCP") {
                    return stream;
                }
            }
            notified.await;
        }
    }

    /// Waits for and accepts the next IPv4 or IPv6 TCP/53 DNS connection
    /// (whether addressed directly to the gateway or redirected by NAT).
    pub async fn accept_dns_tcp(&self) -> AcceptedTcpStream {
        loop {
            let notified = self.dns_accept_notify.notified();
            if let Some(listener) = self.v4_dns_tcp_listener.as_ref() {
                let fallback = SocketAddr::new(IpAddr::V4(self.gateway_v4), DNS_PORT.get());
                if let Some(stream) =
                    self.try_accept_tcp::<Ipv4>(listener, Some(fallback), "IPv4 DNS TCP")
                {
                    return stream;
                }
            }
            if let Some(listener) = self.v6_dns_tcp_listener.as_ref() {
                let fallback = SocketAddr::new(IpAddr::V6(self.gateway_v6), DNS_PORT.get());
                if let Some(stream) =
                    self.try_accept_tcp::<Ipv6>(listener, Some(fallback), "IPv6 DNS TCP")
                {
                    return stream;
                }
            }
            notified.await;
        }
    }

    /// Sends a UDP/53 DNS reply back to `guest_addr` with source `orig_dst`.
    ///
    /// Gateway-addressed queries (`orig_dst == (gateway, 53)`) reply directly
    /// over the persistent DNS receiver socket; queries addressed to an
    /// external DNS server (intercepted via `TransparentProxy`) reply through
    /// a short-lived transparent reply socket bound to `orig_dst`, awaiting
    /// socket removal before releasing the lock.
    pub async fn send_dns_udp_reply(
        &self,
        orig_dst: SocketAddr,
        guest_addr: SocketAddr,
        payload: Vec<u8>,
    ) -> Result<(), HostNetstackError> {
        let Some(remote_port) = NonZeroU16::new(guest_addr.port()) else {
            return Err(HostNetstackError::UdpSend("guest UDP port is 0".to_string()));
        };
        match (orig_dst, guest_addr) {
            (SocketAddr::V4(orig_v4), SocketAddr::V4(guest_v4))
                if *orig_v4.ip() == self.gateway_v4 && orig_v4.port() == DNS_PORT.get() =>
            {
                let sock = self
                    .v4_dns_udp
                    .as_ref()
                    .ok_or_else(|| HostNetstackError::UdpSend("IPv4 DNS socket closed".into()))?;
                self.send_udp_on::<Ipv4>(
                    sock,
                    NetIpv4Addr::new(guest_v4.ip().octets()),
                    remote_port,
                    payload,
                    "IPv4 DNS send_to",
                )
            }
            (SocketAddr::V6(orig_v6), SocketAddr::V6(guest_v6))
                if *orig_v6.ip() == self.gateway_v6 && orig_v6.port() == DNS_PORT.get() =>
            {
                let sock = self
                    .v6_dns_udp
                    .as_ref()
                    .ok_or_else(|| HostNetstackError::UdpSend("IPv6 DNS socket closed".into()))?;
                self.send_udp_on::<Ipv6>(
                    sock,
                    NetIpv6Addr::from_bytes(guest_v6.ip().octets()),
                    remote_port,
                    payload,
                    "IPv6 DNS send_to",
                )
            }
            (SocketAddr::V4(_), SocketAddr::V4(_)) | (SocketAddr::V6(_), SocketAddr::V6(_)) => {
                let _guard = self.dns_reply_lock.lock().await;
                let reply_socket = self.create_udp_reply_socket(orig_dst)?;
                let res = self.send_udp_reply(&reply_socket, guest_addr, payload);
                reply_socket.close().await;
                res
            }
            _ => Err(HostNetstackError::UdpSend(
                "IP version mismatch between DNS orig_dst and guest address".to_string(),
            )),
        }
    }

    /// Creates a `netstack3-core` `IP_TRANSPARENT` UDP reply socket bound to
    /// `orig_dst` so upstream UDP replies are transmitted back to the guest
    /// with source `orig_dst`.
    pub fn create_udp_reply_socket(
        &self,
        orig_dst: SocketAddr,
    ) -> Result<UdpReplySocket, HostNetstackError> {
        let Some(orig_port) = NonZeroU16::new(orig_dst.port()) else {
            return Err(HostNetstackError::SocketConfig("UDP orig_dst port is 0".to_string()));
        };
        let mut ctx = self.ctx.clone();
        match orig_dst {
            SocketAddr::V4(v4) => {
                if *v4.ip() == self.gateway_v4 && orig_port == UDP_TPROXY_PORT {
                    return Ok(UdpReplySocket {
                        ctx: self.ctx.clone(),
                        inner: Some(UdpReplySocketInner::ReuseReceiverV4),
                    });
                }
                if *v4.ip() == self.gateway_v4 && orig_port == DNS_PORT {
                    return Ok(UdpReplySocket {
                        ctx: self.ctx.clone(),
                        inner: Some(UdpReplySocketInner::ReuseDnsV4),
                    });
                }
                let sock = create_transparent_udp_reply_socket::<Ipv4>(
                    &mut ctx,
                    NetIpv4Addr::new(v4.ip().octets()),
                    orig_port,
                    self.pure_ip_device.as_ref(),
                    orig_dst,
                )?;
                Ok(UdpReplySocket {
                    ctx: self.ctx.clone(),
                    inner: Some(UdpReplySocketInner::OwnedV4(sock)),
                })
            }
            SocketAddr::V6(v6) => {
                if *v6.ip() == self.gateway_v6 && orig_port == UDP_TPROXY_PORT {
                    return Ok(UdpReplySocket {
                        ctx: self.ctx.clone(),
                        inner: Some(UdpReplySocketInner::ReuseReceiverV6),
                    });
                }
                if *v6.ip() == self.gateway_v6 && orig_port == DNS_PORT {
                    return Ok(UdpReplySocket {
                        ctx: self.ctx.clone(),
                        inner: Some(UdpReplySocketInner::ReuseDnsV6),
                    });
                }
                let sock = create_transparent_udp_reply_socket::<Ipv6>(
                    &mut ctx,
                    NetIpv6Addr::from_bytes(v6.ip().octets()),
                    orig_port,
                    self.pure_ip_device.as_ref(),
                    orig_dst,
                )?;
                Ok(UdpReplySocket {
                    ctx: self.ctx.clone(),
                    inner: Some(UdpReplySocketInner::OwnedV6(sock)),
                })
            }
        }
    }

    /// Sends an upstream UDP reply back to `guest_addr` via a transparent reply
    /// socket bound to `orig_dst`.
    pub fn send_udp_reply(
        &self,
        reply_socket: &UdpReplySocket,
        guest_addr: SocketAddr,
        payload: Vec<u8>,
    ) -> Result<(), HostNetstackError> {
        let Some(remote_port) = NonZeroU16::new(guest_addr.port()) else {
            return Err(HostNetstackError::UdpSend("guest UDP port is 0".to_string()));
        };
        match (reply_socket.inner.as_ref(), guest_addr) {
            (
                Some(
                    inner @ (UdpReplySocketInner::OwnedV4(_)
                    | UdpReplySocketInner::ReuseReceiverV4
                    | UdpReplySocketInner::ReuseDnsV4),
                ),
                SocketAddr::V4(v4),
            ) => {
                let sock = match inner {
                    UdpReplySocketInner::OwnedV4(sock) => sock,
                    UdpReplySocketInner::ReuseReceiverV4 => {
                        self.v4_udp_tproxy.as_ref().ok_or_else(|| {
                            HostNetstackError::UdpSend("IPv4 UDP TPROXY socket closed".into())
                        })?
                    }
                    UdpReplySocketInner::ReuseDnsV4 => {
                        self.v4_dns_udp.as_ref().ok_or_else(|| {
                            HostNetstackError::UdpSend("IPv4 DNS UDP socket closed".into())
                        })?
                    }
                    _ => unreachable!(),
                };
                self.send_udp_on::<Ipv4>(
                    sock,
                    NetIpv4Addr::new(v4.ip().octets()),
                    remote_port,
                    payload,
                    "IPv4 UDP reply",
                )
            }
            (
                Some(
                    inner @ (UdpReplySocketInner::OwnedV6(_)
                    | UdpReplySocketInner::ReuseReceiverV6
                    | UdpReplySocketInner::ReuseDnsV6),
                ),
                SocketAddr::V6(v6),
            ) => {
                let sock = match inner {
                    UdpReplySocketInner::OwnedV6(sock) => sock,
                    UdpReplySocketInner::ReuseReceiverV6 => {
                        self.v6_udp_tproxy.as_ref().ok_or_else(|| {
                            HostNetstackError::UdpSend("IPv6 UDP TPROXY socket closed".into())
                        })?
                    }
                    UdpReplySocketInner::ReuseDnsV6 => {
                        self.v6_dns_udp.as_ref().ok_or_else(|| {
                            HostNetstackError::UdpSend("IPv6 DNS UDP socket closed".into())
                        })?
                    }
                    _ => unreachable!(),
                };
                self.send_udp_on::<Ipv6>(
                    sock,
                    NetIpv6Addr::from_bytes(v6.ip().octets()),
                    remote_port,
                    payload,
                    "IPv6 UDP reply",
                )
            }
            _ => Err(HostNetstackError::UdpSend(
                "IP version mismatch between UDP reply socket and guest address".to_string(),
            )),
        }
    }

    #[netstack3_core::context_ip_bounds(I, HostBindingsCtx)]
    fn send_udp_on<I: HostNetstackIpExt>(
        &self,
        sock: &UdpSocketId<I, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>,
        remote_ip: I::Addr,
        remote_port: NonZeroU16,
        payload: Vec<u8>,
        label: &str,
    ) -> Result<(), HostNetstackError> {
        let remote_ip = SpecifiedAddr::new(remote_ip)
            .ok_or_else(|| HostNetstackError::UdpSend(format!("{label}: unspecified IP")))?;
        let remote_zoned = zoned_addr(remote_ip, self.pure_ip_device.as_ref());
        let mut ctx = self.ctx.clone();
        ctx.api()
            .udp::<I>()
            .send_to(
                sock,
                Some(remote_zoned),
                UdpRemotePort::Set(remote_port),
                Buf::new(payload, ..),
                (),
            )
            .map_err(|e| HostNetstackError::UdpSend(format!("{label}: {e:?}")))
    }

    #[netstack3_core::context_ip_bounds(I, HostBindingsCtx)]
    fn try_accept_tcp<I: HostNetstackIpExt>(
        &self,
        listener: &TcpSocketId<I, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>,
        fallback_orig_dst: Option<SocketAddr>,
        label: &str,
    ) -> Option<AcceptedTcpStream> {
        let mut ctx = self.ctx.clone();
        loop {
            match ctx.api().tcp::<I>().accept(listener) {
                Ok((conn_id, _remote, buffers)) => {
                    let orig_dst = match ctx.api().tcp::<I>().get_original_destination(&conn_id) {
                        Ok((orig_ip, orig_port)) => {
                            SocketAddr::new(I::into_std_ip(orig_ip.get()), orig_port.get())
                        }
                        Err(err) => {
                            if let Some(fallback) = fallback_orig_dst {
                                fallback
                            } else {
                                debug!(
                                    "{label} get_original_destination failed ({err:?}); closing connection"
                                );
                                ctx.api().tcp::<I>().close(conn_id);
                                continue;
                            }
                        }
                    };
                    let info = ctx.api().tcp::<I>().get_info(&conn_id);
                    let SocketInfo::Connection(ConnectionInfo { remote_addr, .. }) = info else {
                        ctx.api().tcp::<I>().close(conn_id);
                        continue;
                    };
                    let guest_src = SocketAddr::new(
                        I::into_std_ip(remote_addr.ip.addr().get()),
                        remote_addr.port.get(),
                    );
                    return Some(AcceptedTcpStream::new(
                        self.ctx.clone(),
                        I::wrap_tcp_handle(conn_id),
                        buffers,
                        orig_dst,
                        guest_src,
                    ));
                }
                Err(AcceptError::WouldBlock) => return None,
                Err(err) => {
                    debug!("{label} accept returned {err:?}");
                    return None;
                }
            }
        }
    }
    /// Gracefully stops the embedded timer driver, closes all TCP/UDP proxy
    /// sockets, clears routes and pending timers, and removes the virtual
    /// `PureIpDevice`, awaiting any deferred resource destruction before
    /// returning.
    ///
    /// Callers must call `shutdown().await` before dropping [`HostNetstack`].
    pub async fn shutdown(mut self) {
        self.shut_down = true;
        if let Some(timer_task) = self.timer_task.take() {
            timer_task.abort();
            let _ = timer_task.await;
        }
        if let Some(id) = self.v4_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv4>().close(id);
        }
        if let Some(id) = self.v6_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv6>().close(id);
        }
        if let Some(id) = self.v4_dns_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv4>().close(id);
        }
        if let Some(id) = self.v6_dns_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv6>().close(id);
        }
        if let Some(id) = self.v4_dns_udp.take() {
            wait_removed(self.ctx.api().udp::<Ipv4>().close(id)).await;
        }
        if let Some(id) = self.v6_dns_udp.take() {
            wait_removed(self.ctx.api().udp::<Ipv6>().close(id)).await;
        }
        if let Some(id) = self.v4_udp_tproxy.take() {
            wait_removed(self.ctx.api().udp::<Ipv4>().close(id)).await;
        }
        if let Some(id) = self.v6_udp_tproxy.take() {
            wait_removed(self.ctx.api().udp::<Ipv6>().close(id)).await;
        }
        let v4_table = self.ctx.api().routes::<Ipv4>().main_table_id();
        self.ctx.api().routes::<Ipv4>().set_routes(&v4_table, Vec::new());
        let v6_table = self.ctx.api().routes::<Ipv6>().main_table_id();
        self.ctx.api().routes::<Ipv6>().set_routes(&v6_table, Vec::new());
        self.ctx.bindings_ctx().timer_wheel().clear();
        if let Some(device_id) = self.pure_ip_device.take() {
            wait_removed(self.ctx.api().device::<PureIpDevice>().remove_device(device_id)).await;
        }
    }
}

impl Drop for HostNetstack {
    fn drop(&mut self) {
        if self.shut_down {
            return;
        }
        if let Some(timer_task) = self.timer_task.take() {
            timer_task.abort();
        }
        if let Some(id) = self.v4_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv4>().close(id);
        }
        if let Some(id) = self.v6_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv6>().close(id);
        }
        if let Some(id) = self.v4_dns_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv4>().close(id);
        }
        if let Some(id) = self.v6_dns_tcp_listener.take() {
            self.ctx.api().tcp::<Ipv6>().close(id);
        }
        if let Some(id) = self.v4_dns_udp.take() {
            assert_removed_or_panicking(
                self.ctx.api().udp::<Ipv4>().close(id),
                "HostNetstack::drop IPv4 DNS UDP close",
            );
        }
        if let Some(id) = self.v6_dns_udp.take() {
            assert_removed_or_panicking(
                self.ctx.api().udp::<Ipv6>().close(id),
                "HostNetstack::drop IPv6 DNS UDP close",
            );
        }
        if let Some(id) = self.v4_udp_tproxy.take() {
            assert_removed_or_panicking(
                self.ctx.api().udp::<Ipv4>().close(id),
                "HostNetstack::drop IPv4 UDP TPROXY close",
            );
        }
        if let Some(id) = self.v6_udp_tproxy.take() {
            assert_removed_or_panicking(
                self.ctx.api().udp::<Ipv6>().close(id),
                "HostNetstack::drop IPv6 UDP TPROXY close",
            );
        }
        let v4_table = self.ctx.api().routes::<Ipv4>().main_table_id();
        self.ctx.api().routes::<Ipv4>().set_routes(&v4_table, Vec::new());
        let v6_table = self.ctx.api().routes::<Ipv6>().main_table_id();
        self.ctx.api().routes::<Ipv6>().set_routes(&v6_table, Vec::new());
        self.ctx.bindings_ctx().timer_wheel().clear();
        if let Some(device_id) = self.pure_ip_device.take() {
            assert_removed_or_panicking(
                self.ctx.api().device::<PureIpDevice>().remove_device(device_id),
                "HostNetstack::drop PureIpDevice remove",
            );
        }
        debug_assert!(
            std::thread::panicking(),
            "HostNetstack dropped without calling HostNetstack::shutdown().await"
        );
    }
}

#[netstack3_core::context_ip_bounds(I, HostBindingsCtx)]
fn bind_tcp_listener<I: HostNetstackIpExt>(
    ctx: &mut StackCtx,
    addr: SpecifiedAddr<I::Addr>,
    port: NonZeroU16,
    backlog: NonZeroUsize,
    accept_notify: Arc<Notify>,
    device: Option<&PureIpDeviceId<HostBindingsCtx>>,
) -> Result<TcpSocketId<I, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>, HostNetstackError> {
    let listener = ctx.api().tcp::<I>().create(HostTcpSocketConfig::listener(accept_notify));
    if I::VERSION == NetIpVersion::V6 {
        if let Err(err) = ctx.api().tcp::<I>().set_dual_stack_enabled(&listener, false) {
            ctx.api().tcp::<I>().close(listener);
            return Err(HostNetstackError::SocketConfig(format!(
                "{} TCP v6only :{port}: {err:?}",
                I::NAME
            )));
        }
    }
    if let Err(err) =
        ctx.api().tcp::<I>().bind(&listener, Some(zoned_addr(addr, device)), Some(port))
    {
        ctx.api().tcp::<I>().close(listener);
        return Err(HostNetstackError::SocketConfig(format!(
            "{} TCP bind :{port}: {err:?}",
            I::NAME
        )));
    }
    if let Err(err) = ctx.api().tcp::<I>().listen(&listener, backlog) {
        ctx.api().tcp::<I>().close(listener);
        return Err(HostNetstackError::SocketConfig(format!(
            "{} TCP listen :{port}: {err:?}",
            I::NAME
        )));
    }
    Ok(listener)
}

#[netstack3_core::context_ip_bounds(I, HostBindingsCtx)]
fn bind_udp_receiver<I: HostNetstackIpExt>(
    ctx: &mut StackCtx,
    addr: SpecifiedAddr<I::Addr>,
    port: NonZeroU16,
    tx: mpsc::Sender<ReceivedUdpDatagram>,
    transparent: bool,
    device: Option<&PureIpDeviceId<HostBindingsCtx>>,
    label: &str,
) -> Result<UdpSocketId<I, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>, HostNetstackError> {
    let sock = ctx.api().udp::<I>().create_with(UdpSocketExternalData::Receiver(tx));
    if I::VERSION == NetIpVersion::V6 {
        if let Err(err) = ctx.api().udp::<I>().set_dual_stack_enabled(&sock, false) {
            assert_removed(ctx.api().udp::<I>().close(sock), "bind_udp_receiver v6only error");
            return Err(HostNetstackError::SocketConfig(format!("{label} v6only: {err:?}")));
        }
    }
    if transparent {
        ctx.api().udp::<I>().set_transparent(&sock, true);
    }
    if let Err(err) = ctx.api().udp::<I>().listen(&sock, Some(zoned_addr(addr, device)), Some(port))
    {
        assert_removed(ctx.api().udp::<I>().close(sock), "bind_udp_receiver listen error");
        return Err(HostNetstackError::SocketConfig(format!("{label} listen: {err:?}")));
    }
    Ok(sock)
}

#[netstack3_core::context_ip_bounds(I, HostBindingsCtx)]
fn create_transparent_udp_reply_socket<I: HostNetstackIpExt>(
    ctx: &mut StackCtx,
    orig_ip: I::Addr,
    orig_port: NonZeroU16,
    device: Option<&PureIpDeviceId<HostBindingsCtx>>,
    orig_dst: SocketAddr,
) -> Result<UdpSocketId<I, WeakDeviceId<HostBindingsCtx>, HostBindingsCtx>, HostNetstackError> {
    let orig_ip = SpecifiedAddr::new(orig_ip).ok_or_else(|| {
        HostNetstackError::SocketConfig(format!("unspecified {} address", I::NAME))
    })?;
    let sock = ctx.api().udp::<I>().create_with(UdpSocketExternalData::ReplyOnly);
    if I::VERSION == NetIpVersion::V6 {
        if let Err(err) = ctx.api().udp::<I>().set_dual_stack_enabled(&sock, false) {
            assert_removed(
                ctx.api().udp::<I>().close(sock),
                "create_transparent_udp_reply_socket v6only error",
            );
            return Err(HostNetstackError::SocketConfig(format!(
                "transparent {} UDP v6only {orig_dst}: {err:?}",
                I::NAME
            )));
        }
    }
    ctx.api().udp::<I>().set_transparent(&sock, true);
    if let Err(err) =
        ctx.api().udp::<I>().listen(&sock, Some(zoned_addr(orig_ip, device)), Some(orig_port))
    {
        assert_removed(
            ctx.api().udp::<I>().close(sock),
            "create_transparent_udp_reply_socket listen error",
        );
        return Err(HostNetstackError::SocketConfig(format!(
            "transparent {} UDP bind {orig_dst}: {err:?}",
            I::NAME
        )));
    }
    Ok(sock)
}

pub(crate) async fn run_timer_loop(mut ctx: StackCtx) {
    let wheel = ctx.bindings_ctx().timer_wheel();
    loop {
        let now = HostInstant::now();
        let (expired, next_deadline) = wheel.pop_expired(now);
        for (dispatch_id, unique_id) in expired {
            ctx.api().handle_timer(dispatch_id, unique_id);
        }
        match next_deadline {
            Some(deadline) => {
                let wait = HostInstant::now().duration_until(deadline);
                if wait.is_zero() {
                    tokio::task::yield_now().await;
                } else {
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = wheel.wait_for_change() => {}
                    }
                }
            }
            None => {
                wheel.wait_for_change().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use futures::FutureExt as _;
    use net_declare::{std_ip_v4, std_ip_v6, std_socket_addr};
    use packet::{
        NestableSerializer as _, NoOpSerializationContext, ParseBuffer as _, Serializer as _,
    };
    use packet_formats::ip::{IpPacket as _, IpProto, Ipv4Proto, Ipv6Proto};
    use packet_formats::ipv4::{Ipv4Packet, Ipv4PacketBuilder};
    use packet_formats::ipv6::{Ipv6Packet, Ipv6PacketBuilder};
    use packet_formats::tcp::{TcpParseArgs, TcpSegment, TcpSegmentBuilder};
    use packet_formats::udp::{UdpPacket, UdpPacketBuilder, UdpParseArgs};

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn build_ipv4_udp_frame(
        src: Ipv4Addr,
        src_port: u16,
        dst: Ipv4Addr,
        dst_port: u16,
        payload: &[u8],
    ) -> IpFrame {
        let src_net = NetIpv4Addr::new(src.octets());
        let dst_net = NetIpv4Addr::new(dst.octets());
        let bytes = Buf::new(payload.to_vec(), ..)
            .wrap_in(UdpPacketBuilder::new(
                src_net,
                dst_net,
                NonZeroU16::new(src_port),
                NonZeroU16::new(dst_port).unwrap(),
            ))
            .wrap_in(Ipv4PacketBuilder::new(src_net, dst_net, 64, Ipv4Proto::Proto(IpProto::Udp)))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .expect("serialize IPv4 UDP packet")
            .unwrap_b()
            .into_inner();
        IpFrame { version: IpVersion::V4, bytes }
    }

    fn build_ipv6_udp_frame(
        src: Ipv6Addr,
        src_port: u16,
        dst: Ipv6Addr,
        dst_port: u16,
        payload: &[u8],
    ) -> IpFrame {
        let src_net = NetIpv6Addr::from_bytes(src.octets());
        let dst_net = NetIpv6Addr::from_bytes(dst.octets());
        let bytes = Buf::new(payload.to_vec(), ..)
            .wrap_in(UdpPacketBuilder::new(
                src_net,
                dst_net,
                NonZeroU16::new(src_port),
                NonZeroU16::new(dst_port).unwrap(),
            ))
            .wrap_in(Ipv6PacketBuilder::new(src_net, dst_net, 64, Ipv6Proto::Proto(IpProto::Udp)))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .expect("serialize IPv6 UDP packet")
            .unwrap_b()
            .into_inner();
        IpFrame { version: IpVersion::V6, bytes }
    }

    fn build_tcp_frame(
        src: SocketAddr,
        dst: SocketAddr,
        seq: u32,
        ack: Option<u32>,
        syn: bool,
        payload: &[u8],
    ) -> IpFrame {
        match (src, dst) {
            (SocketAddr::V4(s), SocketAddr::V4(d)) => {
                let src_net = NetIpv4Addr::new(s.ip().octets());
                let dst_net = NetIpv4Addr::new(d.ip().octets());
                let mut tcp = TcpSegmentBuilder::new(
                    src_net,
                    dst_net,
                    NonZeroU16::new(s.port()).unwrap(),
                    NonZeroU16::new(d.port()).unwrap(),
                    seq,
                    ack,
                    65535,
                );
                tcp.syn(syn);
                let bytes = Buf::new(payload.to_vec(), ..)
                    .wrap_in(tcp)
                    .wrap_in(Ipv4PacketBuilder::new(
                        src_net,
                        dst_net,
                        64,
                        Ipv4Proto::Proto(IpProto::Tcp),
                    ))
                    .serialize_vec_outer(&mut NoOpSerializationContext)
                    .expect("serialize IPv4 TCP packet")
                    .unwrap_b()
                    .into_inner();
                IpFrame { version: IpVersion::V4, bytes }
            }
            (SocketAddr::V6(s), SocketAddr::V6(d)) => {
                let src_net = NetIpv6Addr::from_bytes(s.ip().octets());
                let dst_net = NetIpv6Addr::from_bytes(d.ip().octets());
                let mut tcp = TcpSegmentBuilder::new(
                    src_net,
                    dst_net,
                    NonZeroU16::new(s.port()).unwrap(),
                    NonZeroU16::new(d.port()).unwrap(),
                    seq,
                    ack,
                    65535,
                );
                tcp.syn(syn);
                let bytes = Buf::new(payload.to_vec(), ..)
                    .wrap_in(tcp)
                    .wrap_in(Ipv6PacketBuilder::new(
                        src_net,
                        dst_net,
                        64,
                        Ipv6Proto::Proto(IpProto::Tcp),
                    ))
                    .serialize_vec_outer(&mut NoOpSerializationContext)
                    .expect("serialize IPv6 TCP packet")
                    .unwrap_b()
                    .into_inner();
                IpFrame { version: IpVersion::V6, bytes }
            }
            _ => panic!("mismatched IP versions"),
        }
    }

    struct ParsedTcpReply {
        src: SocketAddr,
        dst: SocketAddr,
        seq: u32,
        ack: Option<u32>,
        syn: bool,
        payload: Vec<u8>,
    }

    fn parse_tcp_frame(frame: &IpFrame) -> ParsedTcpReply {
        match frame.version {
            IpVersion::V4 => {
                let mut slice = frame.bytes.as_slice();
                let ip = slice.parse::<Ipv4Packet<_>>().expect("parse IPv4 TCP frame");
                let mut body = ip.body();
                let tcp = body
                    .parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(ip.src_ip(), ip.dst_ip()))
                    .expect("parse IPv4 TCP segment");
                ParsedTcpReply {
                    src: SocketAddr::new(IpAddr::V4(ip.src_ip().into()), tcp.src_port().get()),
                    dst: SocketAddr::new(IpAddr::V4(ip.dst_ip().into()), tcp.dst_port().get()),
                    seq: tcp.seq_num(),
                    ack: tcp.ack_num(),
                    syn: tcp.syn(),
                    payload: tcp.body().to_vec(),
                }
            }
            IpVersion::V6 => {
                let mut slice = frame.bytes.as_slice();
                let ip = slice.parse::<Ipv6Packet<_>>().expect("parse IPv6 TCP frame");
                let mut body = ip.body();
                let tcp = body
                    .parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(ip.src_ip(), ip.dst_ip()))
                    .expect("parse IPv6 TCP segment");
                ParsedTcpReply {
                    src: SocketAddr::new(IpAddr::V6(ip.src_ip().into()), tcp.src_port().get()),
                    dst: SocketAddr::new(IpAddr::V6(ip.dst_ip().into()), tcp.dst_port().get()),
                    seq: tcp.seq_num(),
                    ack: tcp.ack_num(),
                    syn: tcp.syn(),
                    payload: tcp.body().to_vec(),
                }
            }
        }
    }

    /// Completes a 3-way TCP handshake from `guest_src` to `dst` and returns
    /// `(guest_next_seq, server_next_seq)`.
    async fn complete_tcp_handshake(
        stack: &HostNetstack,
        rx_frames: &mut mpsc::Receiver<IpFrame>,
        guest_src: SocketAddr,
        dst: SocketAddr,
        initial_seq: u32,
    ) -> (u32, u32) {
        while rx_frames.try_recv().is_ok() {}
        stack.receive_frame(build_tcp_frame(guest_src, dst, initial_seq, None, true, &[]));
        let syn_ack_frame = tokio::time::timeout(TEST_TIMEOUT, rx_frames.recv())
            .await
            .expect("SYN-ACK timeout")
            .expect("TX channel open");
        let syn_ack = parse_tcp_frame(&syn_ack_frame);
        assert!(syn_ack.syn, "expected SYN-ACK, got {syn_ack_frame:?}");
        assert_eq!(syn_ack.src, dst, "SYN-ACK must reverse-NAT back to original destination");
        assert_eq!(syn_ack.dst, guest_src);
        assert_eq!(syn_ack.ack, Some(initial_seq.wrapping_add(1)));

        let guest_next = initial_seq.wrapping_add(1);
        let server_next = syn_ack.seq.wrapping_add(1);
        stack.receive_frame(build_tcp_frame(
            guest_src,
            dst,
            guest_next,
            Some(server_next),
            false,
            &[],
        ));
        (guest_next, server_next)
    }

    #[fuchsia::test]
    async fn tcp_ipv4_and_ipv6_redirect_accept_and_bidirectional_io() {
        let (tx_frames, mut rx_frames) = mpsc::channel(64);
        let (stack, _receivers) = HostNetstack::new(
            HostNetstackConfig::default(),
            &EgressPolicy::default_public_only(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            tx_frames,
        )
        .expect("HostNetstack::new");

        let cases = [
            (
                SocketAddr::new(IpAddr::V4(DEFAULT_TARGET_V4), 51001),
                std_socket_addr!("93.184.216.34:443"),
                b"hello-v4".as_slice(),
                b"reply-v4".as_slice(),
            ),
            (
                SocketAddr::new(IpAddr::V6(DEFAULT_TARGET_V6), 51002),
                std_socket_addr!("[2606:2800:220:1:248:1893:25c8:1946]:443"),
                b"hello-v6".as_slice(),
                b"reply-v6".as_slice(),
            ),
        ];

        for (guest_src, remote_dst, guest_payload, host_reply) in cases {
            let (guest_seq, server_seq) =
                complete_tcp_handshake(&stack, &mut rx_frames, guest_src, remote_dst, 1000).await;

            // Non-DNS redirected TCP must never surface on accept_dns_tcp().
            assert!(
                stack.accept_dns_tcp().now_or_never().is_none(),
                "non-DNS TCP connection to {remote_dst} unexpectedly queued on DNS listener"
            );

            let stream = tokio::time::timeout(TEST_TIMEOUT, stack.accept_tcp())
                .await
                .expect("accept_tcp timeout");
            assert_eq!(stream.orig_dst(), remote_dst);
            assert_eq!(stream.guest_src(), guest_src);

            // Guest -> host read path.
            stack.receive_frame(build_tcp_frame(
                guest_src,
                remote_dst,
                guest_seq,
                Some(server_seq),
                false,
                guest_payload,
            ));
            let mut buf = vec![0u8; guest_payload.len()];
            let n = tokio::time::timeout(TEST_TIMEOUT, stream.read(&mut buf))
                .await
                .expect("stream.read timeout");
            assert_eq!(&buf[..n], guest_payload);

            // Drain any pure ACK emitted for the guest payload before writing host reply.
            while rx_frames.try_recv().is_ok() {}
            assert!(stream.write_all(host_reply).await, "stream.write_all must succeed");

            // Host -> guest write path must reverse-NAT source back to remote_dst.
            let mut received = Vec::new();
            while received.len() < host_reply.len() {
                let frame = tokio::time::timeout(TEST_TIMEOUT, rx_frames.recv())
                    .await
                    .expect("host reply frame timeout")
                    .expect("TX channel open");
                let seg = parse_tcp_frame(&frame);
                assert_eq!(seg.src, remote_dst);
                assert_eq!(seg.dst, guest_src);
                received.extend_from_slice(&seg.payload);
            }
            assert_eq!(received.as_slice(), host_reply);
            drop(stream);
        }

        stack.shutdown().await;
    }

    #[fuchsia::test]
    async fn tcp_dns_direct_and_redirected_land_on_dns_socket_not_tcp_proxy() {
        let (tx_frames, mut rx_frames) = mpsc::channel(64);
        let (stack, _receivers) = HostNetstack::new(
            HostNetstackConfig::default(),
            &EgressPolicy::default_public_only(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            tx_frames,
        )
        .expect("HostNetstack::new");

        let cases = [
            // Redirected external IPv4 TCP/53.
            (SocketAddr::new(IpAddr::V4(DEFAULT_TARGET_V4), 52001), std_socket_addr!("8.8.8.8:53")),
            // Direct gateway IPv4 TCP/53.
            (
                SocketAddr::new(IpAddr::V4(DEFAULT_TARGET_V4), 52002),
                SocketAddr::new(IpAddr::V4(DEFAULT_GATEWAY_V4), 53),
            ),
            // Redirected external IPv6 TCP/53.
            (
                SocketAddr::new(IpAddr::V6(DEFAULT_TARGET_V6), 52003),
                std_socket_addr!("[2001:4860:4860::8888]:53"),
            ),
            // Direct gateway IPv6 TCP/53.
            (
                SocketAddr::new(IpAddr::V6(DEFAULT_TARGET_V6), 52004),
                SocketAddr::new(IpAddr::V6(DEFAULT_GATEWAY_V6), 53),
            ),
        ];

        for (guest_src, dns_dst) in cases {
            let _ = complete_tcp_handshake(&stack, &mut rx_frames, guest_src, dns_dst, 2000).await;

            // TCP/53 connections must never surface on the general TCP proxy listener.
            assert!(
                stack.accept_tcp().now_or_never().is_none(),
                "TCP/53 connection to {dns_dst} unexpectedly queued on general TCP proxy listener"
            );

            let stream = tokio::time::timeout(TEST_TIMEOUT, stack.accept_dns_tcp())
                .await
                .expect("accept_dns_tcp timeout");
            assert_eq!(stream.orig_dst(), dns_dst);
            assert_eq!(stream.guest_src(), guest_src);
            drop(stream);
        }

        stack.shutdown().await;
    }

    #[fuchsia::test]
    async fn udp_dns_and_non_dns_land_on_separate_receivers() {
        let (tx_frames, mut rx_frames) = mpsc::channel(64);
        let (stack, mut receivers) = HostNetstack::new(
            HostNetstackConfig::default(),
            &EgressPolicy::default_public_only(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            tx_frames,
        )
        .expect("HostNetstack::new");

        // UDP/53 (IPv4 & IPv6) must land only on dns_udp_rx.
        let v4_dns_dst = std_ip_v4!("8.8.8.8");
        let v6_dns_dst = std_ip_v6!("2001:4860:4860::8888");
        stack.receive_frame(build_ipv4_udp_frame(DEFAULT_TARGET_V4, 53001, v4_dns_dst, 53, b"q4"));
        stack.receive_frame(build_ipv6_udp_frame(DEFAULT_TARGET_V6, 53002, v6_dns_dst, 53, b"q6"));

        let d1 = tokio::time::timeout(TEST_TIMEOUT, receivers.dns_udp_rx.recv())
            .await
            .expect("v4 DNS UDP timeout")
            .expect("DNS channel open");
        assert_eq!(d1.orig_dst, SocketAddr::new(IpAddr::V4(v4_dns_dst), 53));
        assert_eq!(d1.payload, b"q4");

        let d2 = tokio::time::timeout(TEST_TIMEOUT, receivers.dns_udp_rx.recv())
            .await
            .expect("v6 DNS UDP timeout")
            .expect("DNS channel open");
        assert_eq!(d2.orig_dst, SocketAddr::new(IpAddr::V6(v6_dns_dst), 53));
        assert_eq!(d2.payload, b"q6");
        assert!(receivers.tproxy_udp_rx.try_recv().is_err(), "DNS UDP leaked into tproxy_udp_rx");

        // Non-DNS UDP (IPv4 & IPv6) must land only on tproxy_udp_rx.
        let v4_quic_dst = std_ip_v4!("93.184.216.34");
        let v6_quic_dst = std_ip_v6!("2606:2800:220:1:248:1893:25c8:1946");
        stack.receive_frame(build_ipv4_udp_frame(
            DEFAULT_TARGET_V4,
            53003,
            v4_quic_dst,
            443,
            b"u4",
        ));
        stack.receive_frame(build_ipv6_udp_frame(
            DEFAULT_TARGET_V6,
            53004,
            v6_quic_dst,
            443,
            b"u6",
        ));

        let u1 = tokio::time::timeout(TEST_TIMEOUT, receivers.tproxy_udp_rx.recv())
            .await
            .expect("v4 TPROXY UDP timeout")
            .expect("TPROXY channel open");
        assert_eq!(u1.orig_dst, SocketAddr::new(IpAddr::V4(v4_quic_dst), 443));
        assert_eq!(u1.payload, b"u4");

        let u2 = tokio::time::timeout(TEST_TIMEOUT, receivers.tproxy_udp_rx.recv())
            .await
            .expect("v6 TPROXY UDP timeout")
            .expect("TPROXY channel open");
        assert_eq!(u2.orig_dst, SocketAddr::new(IpAddr::V6(v6_quic_dst), 443));
        assert_eq!(u2.payload, b"u6");
        assert!(receivers.dns_udp_rx.try_recv().is_err(), "non-DNS UDP leaked into dns_udp_rx");

        // Verify transparent reply socket emits source == orig_dst and closes cleanly.
        let reply_sock =
            stack.create_udp_reply_socket(u1.orig_dst).expect("create IPv4 UDP reply socket");
        stack.send_udp_reply(&reply_sock, u1.src, b"pong4".to_vec()).expect("send IPv4 UDP reply");
        let out_frame = tokio::time::timeout(TEST_TIMEOUT, rx_frames.recv())
            .await
            .expect("TX frame timeout")
            .expect("TX channel open");
        let mut slice = out_frame.bytes.as_slice();
        let ip_pkt = slice.parse::<Ipv4Packet<_>>().expect("parse IPv4 UDP reply");
        assert_eq!(Ipv4Addr::from(ip_pkt.src_ip()), v4_quic_dst);
        assert_eq!(Ipv4Addr::from(ip_pkt.dst_ip()), DEFAULT_TARGET_V4);
        let mut body = ip_pkt.body();
        let udp_pkt = body
            .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(ip_pkt.src_ip(), ip_pkt.dst_ip()))
            .expect("parse UDP reply");
        assert_eq!(udp_pkt.src_port().unwrap().get(), 443);
        assert_eq!(udp_pkt.dst_port().get(), 53003);
        assert_eq!(udp_pkt.body(), b"pong4");

        reply_sock.close().await;
        stack.shutdown().await;
    }

    #[fuchsia::test]
    async fn transparent_dns_udp_preserves_orig_dst_and_handles_concurrent_servers() {
        let (tx_frames, mut rx_frames) = mpsc::channel(32);
        let blocked = Arc::new(AtomicU64::new(0));
        let (stack, mut receivers) = HostNetstack::new(
            HostNetstackConfig::default(),
            &EgressPolicy::default_public_only(),
            blocked,
            Arc::new(AtomicU64::new(0)),
            tx_frames,
        )
        .expect("HostNetstack::new");

        let guest_src = SocketAddr::new(IpAddr::V4(DEFAULT_TARGET_V4), 54321);
        let servers = [
            std_socket_addr!("8.8.8.8:53"),
            std_socket_addr!("1.1.1.1:53"),
            SocketAddr::new(IpAddr::V4(DEFAULT_GATEWAY_V4), 53),
        ];

        // Inject all three queries from the exact same guest source port before
        // draining any replies, proving conntrack does not collide across servers.
        for (idx, server) in servers.iter().enumerate() {
            let IpAddr::V4(dst_v4) = server.ip() else { unreachable!() };
            let payload = [0xAA, idx as u8];
            stack.receive_frame(build_ipv4_udp_frame(
                DEFAULT_TARGET_V4,
                guest_src.port(),
                dst_v4,
                server.port(),
                &payload,
            ));
        }

        for (idx, expected_server) in servers.iter().enumerate() {
            let dgram = tokio::time::timeout(TEST_TIMEOUT, receivers.dns_udp_rx.recv())
                .await
                .expect("DNS datagram timeout")
                .expect("DNS channel open");
            assert_eq!(dgram.src, guest_src);
            assert_eq!(dgram.orig_dst, *expected_server);
            assert_eq!(dgram.payload, vec![0xAA, idx as u8]);

            let reply = vec![0xBB, idx as u8];
            stack
                .send_dns_udp_reply(dgram.orig_dst, dgram.src, reply.clone())
                .await
                .expect("send_dns_udp_reply");

            let out_frame = tokio::time::timeout(TEST_TIMEOUT, rx_frames.recv())
                .await
                .expect("TX frame timeout")
                .expect("TX channel open");
            assert_eq!(out_frame.version, IpVersion::V4);

            let mut slice = out_frame.bytes.as_slice();
            let ip_pkt = slice.parse::<Ipv4Packet<_>>().expect("parse IPv4 reply");
            let src_ip: Ipv4Addr = ip_pkt.src_ip().into();
            let dst_ip: Ipv4Addr = ip_pkt.dst_ip().into();
            assert_eq!(IpAddr::V4(src_ip), expected_server.ip());
            assert_eq!(dst_ip, DEFAULT_TARGET_V4);
            let mut body = ip_pkt.body();
            let udp_pkt = body
                .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(ip_pkt.src_ip(), ip_pkt.dst_ip()))
                .expect("parse UDP reply");
            assert_eq!(udp_pkt.src_port().unwrap().get(), 53);
            assert_eq!(udp_pkt.dst_port().get(), guest_src.port());
            assert_eq!(udp_pkt.body(), reply.as_slice());
        }

        stack.shutdown().await;
    }

    #[fuchsia::test]
    async fn ipv6_link_local_dns_and_udp_replies_attach_device_zone() {
        let (tx_frames, mut rx_frames) = mpsc::channel(32);
        let blocked = Arc::new(AtomicU64::new(0));
        let (stack, mut receivers) = HostNetstack::new(
            HostNetstackConfig::default(),
            &EgressPolicy::default_public_only(),
            blocked,
            Arc::new(AtomicU64::new(0)),
            tx_frames,
        )
        .expect("HostNetstack::new");

        let link_local_guest = std_ip_v6!("fe80::2");
        let guest_src = SocketAddr::new(IpAddr::V6(link_local_guest), 55000);
        let dns_dst = SocketAddr::new(IpAddr::V6(DEFAULT_GATEWAY_V6), 53);

        // Send a DNS query from a link-local guest source and ensure the reply
        // attaches the PureIpDevice zone instead of failing with RequiredZoneNotProvided.
        stack.receive_frame(build_ipv6_udp_frame(
            link_local_guest,
            guest_src.port(),
            DEFAULT_GATEWAY_V6,
            53,
            b"dns-ll",
        ));
        let dgram = tokio::time::timeout(TEST_TIMEOUT, receivers.dns_udp_rx.recv())
            .await
            .expect("DNS v6 timeout")
            .expect("DNS v6 channel open");
        assert_eq!(dgram.src, guest_src);
        assert_eq!(dgram.orig_dst, dns_dst);

        stack
            .send_dns_udp_reply(dgram.orig_dst, dgram.src, b"dns-reply".to_vec())
            .await
            .expect("link-local DNS reply must succeed");
        let out_frame = tokio::time::timeout(TEST_TIMEOUT, rx_frames.recv())
            .await
            .expect("TX v6 frame timeout")
            .expect("TX channel open");
        assert_eq!(out_frame.version, IpVersion::V6);
        let mut slice = out_frame.bytes.as_slice();
        let ip_pkt = slice.parse::<Ipv6Packet<_>>().expect("parse IPv6 DNS reply");
        assert_eq!(Ipv6Addr::from(ip_pkt.dst_ip()), link_local_guest);

        // Also verify transparent UDP reply sockets work when both orig_dst and
        // guest_addr are link-local IPv6 addresses.
        let ll_remote = std_socket_addr!("[fe80::99]:4444");
        let reply_sock = stack
            .create_udp_reply_socket(ll_remote)
            .expect("transparent bind on link-local IPv6 must succeed");
        stack
            .send_udp_reply(&reply_sock, guest_src, b"udp-ll-reply".to_vec())
            .expect("send_udp_reply to link-local IPv6 must succeed");
        let out_frame = tokio::time::timeout(TEST_TIMEOUT, rx_frames.recv())
            .await
            .expect("TX v6 UDP reply timeout")
            .expect("TX channel open");
        let mut slice = out_frame.bytes.as_slice();
        let ip_pkt = slice.parse::<Ipv6Packet<_>>().expect("parse IPv6 UDP reply");
        assert_eq!(Ipv6Addr::from(ip_pkt.src_ip()), std_ip_v6!("fe80::99"));
        assert_eq!(Ipv6Addr::from(ip_pkt.dst_ip()), link_local_guest);

        reply_sock.close().await;
        stack.shutdown().await;
    }

    #[fuchsia::test]
    async fn host_netstack_shuts_down_cleanly_after_processing_frames() {
        let (tx_frames, _rx_frames) = mpsc::channel(8);
        let (stack, _receivers) = HostNetstack::new(
            HostNetstackConfig::default(),
            &EgressPolicy::default_public_only(),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            tx_frames,
        )
        .expect("HostNetstack::new");
        stack.receive_frame(build_ipv4_udp_frame(
            DEFAULT_TARGET_V4,
            40000,
            std_ip_v4!("93.184.216.34"),
            443,
            b"hello",
        ));
        stack.shutdown().await;
    }
}
