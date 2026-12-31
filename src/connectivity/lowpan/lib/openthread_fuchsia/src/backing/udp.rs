// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use fuchsia_async::net as fasync_net;
use futures::never::Never;
use openthread::ot::OtCastable;
use openthread_sys::*;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::task::Poll;

// TODO(https://fxbug.dev/42175223): At some point plumb this to OPENTHREAD_CONFIG_IP6_HOP_LIMIT_DEFAULT
const DEFAULT_HOP_LIMIT: u8 = 64;

pub(crate) fn poll_ot_udp_socket(
    ot_udp_socket: &ot::UdpSocket<'_>,
    instance: &ot::Instance,
    cx: &mut std::task::Context<'_>,
) -> Poll<Result<Never, anyhow::Error>> {
    let socket = ot_udp_socket.get_async_udp_socket();
    if let Some(socket) = socket {
        let mut buffer = [0u8; crate::UDP_PACKET_MAX_LENGTH];
        match socket.async_recv_from(&mut buffer, cx) {
            Poll::Ready(Ok((len, sock_addr))) => {
                let sock_addr = sock_addr.as_socket_ipv6().ok_or_else(|| {
                    anyhow::format_err!("Expected IPv6 sockaddr, got something else")
                })?;
                let ot_sockaddr: ot::SockAddr = sock_addr.into();

                debug!(
                    tag = "udp";
                    "otPlatUdp:{:?}: Incoming {} byte packet from {:?}",
                    ot_udp_socket.as_ot_ptr(),
                    len,
                    ot_sockaddr
                );

                let mut message = ot::Message::udp_new(instance, None)?;
                message.append(&buffer[..len])?;
                let mut info = ot::message::Info::new(ot_udp_socket.sock_name(), ot_sockaddr);

                if ot_udp_socket.get_netif_id() == ot::NetifIdentifier::Backbone {
                    info.set_host_interface(true);
                } else if ot_udp_socket.get_netif_id() == ot::NetifIdentifier::Thread {
                    info.set_host_interface(false);
                } else {
                    // SAFETY: Called in a serialized OpenThread context while `PlatformBacking` is
                    //         initialized (see b/319328255).
                    let thread_iface = unsafe {
                        PlatformBacking::as_ref().lookup_netif_index(ot::NetifIdentifier::Thread)
                    };
                    let scope_id = sock_addr.scope_id();
                    let is_host = is_host_interface_from_scope_id(scope_id, thread_iface);
                    debug!(
                        tag = "udp";
                        "inbound scope_id = {}, thread_iface = {:?}, is_host_interface = {}",
                        scope_id, thread_iface, is_host
                    );
                    info.set_host_interface(is_host);
                }

                // TODO(https://fxbug.dev/42175223): Set hop count. Figure out how to get this info.
                // TODO(https://fxbug.dev/42175223): Set ECN. Need to figure out how to get this info.
                ot_udp_socket.handle_receive(&message, &info);
            }
            Poll::Ready(Err(err)) => {
                return Poll::Ready(Err(err.into()));
            }
            Poll::Pending => {}
        }
    }
    Poll::Pending
}

struct UdpSocketBacking {
    socket: fasync_net::UdpSocket,
    netif_id: ot::NetifIdentifier,
}

/// Multicast hop limit used for sockets bound to the backbone interface.
///
/// Backbone TMF messages (e.g. BMLR.ntf, BB.qry) are link-scoped.
const BACKBONE_MULTICAST_HOP_LIMIT: u8 = 1;

/// IPv6 multicast scope values (RFC 4291 section 2.7) that require a zone.
const MULTICAST_SCOPE_LINK_LOCAL: u8 = 0x2;
const MULTICAST_SCOPE_REALM_LOCAL: u8 = 0x3;

/// Returns true if this sockaddr needs a scope.
///
/// For multicast destinations the scope is taken from the 4-bit scope field
/// rather than the literal prefix, so that addresses with flags set (such as
/// the Backbone TMF "All Network BBRs" address `ff32:40:<prefix>::3`) are
/// correctly identified as link-local.
fn dest_needs_scope(sockaddr: &std::net::SocketAddrV6) -> bool {
    if sockaddr.scope_id() != 0 {
        return false;
    }

    let ip = sockaddr.ip();

    if ip.is_multicast() {
        let scope = ip.octets()[1] & 0x0f;
        scope == MULTICAST_SCOPE_LINK_LOCAL || scope == MULTICAST_SCOPE_REALM_LOCAL
    } else {
        (ip.segments()[0] & 0xffc0) == 0xfe80
    }
}

/// Returns the network interface whose index should be used as the scope id
/// for an outbound packet whose destination needs a scope.
///
/// Returns `None` if no scope should be applied.
fn send_scope_netif(
    socket_netif: ot::NetifIdentifier,
    is_host_interface: bool,
) -> Option<ot::NetifIdentifier> {
    match socket_netif {
        ot::NetifIdentifier::Unspecified => Some(if is_host_interface {
            ot::NetifIdentifier::Backbone
        } else {
            ot::NetifIdentifier::Thread
        }),
        ot::NetifIdentifier::Backbone => Some(ot::NetifIdentifier::Backbone),
        // Thread-bound sockets keep their existing behavior.
        ot::NetifIdentifier::Thread => None,
    }
}

/// Returns the default multicast hop limit for a socket bound to `netif`.
fn default_multicast_hop_limit(netif: ot::NetifIdentifier) -> u8 {
    if netif == ot::NetifIdentifier::Backbone {
        BACKBONE_MULTICAST_HOP_LIMIT
    } else {
        DEFAULT_HOP_LIMIT
    }
}

/// Returns whether a packet received on an `Unspecified` socket should be treated as arriving
/// on a host (non-Thread) interface.
///
/// Fails closed (`true`) when the Thread interface index is unknown/zero or when `scope_id` is 0
/// (GUA/ULA traffic), so packets from host/backbone interfaces are never misclassified as Thread
/// traffic. Thread GUA/ULA packets on `Unspecified` sockets also map to `true` until
/// `IPV6_PKTINFO` is plumbed; `send_scope_netif` only consults `is_host_interface` when
/// `dest_needs_scope` is true.
fn is_host_interface_from_scope_id(
    scope_id: u32,
    thread_netif_index: Option<ot::NetifIndex>,
) -> bool {
    match thread_netif_index {
        Some(thread_ifindex) if thread_ifindex != ot::NETIF_INDEX_UNSPECIFIED => {
            scope_id != thread_ifindex
        }
        _ => true,
    }
}

/// Resolves the interface index to pass to `SO_BINDTOIFINDEX` for `net_if_id`.
///
/// Returns `Some(NETIF_INDEX_UNSPECIFIED)` to unbind for `Unspecified`, or `None` when a required
/// `Thread` or `Backbone` interface index is unset or zero.
fn resolve_bind_netif_index(
    net_if_id: ot::NetifIdentifier,
    lookup: impl FnOnce(ot::NetifIdentifier) -> Option<ot::NetifIndex>,
) -> Option<ot::NetifIndex> {
    match net_if_id {
        ot::NetifIdentifier::Unspecified => Some(ot::NETIF_INDEX_UNSPECIFIED),
        ot::NetifIdentifier::Thread | ot::NetifIdentifier::Backbone => {
            lookup(net_if_id).filter(|index| *index != ot::NETIF_INDEX_UNSPECIFIED)
        }
    }
}

/// Binds `socket` to the interface with index `netif_index`, so that it only receives packets
/// that arrived on that interface. A `netif_index` of 0 removes the binding.
///
/// This is `SO_BINDTOIFINDEX`, which socket2 doesn't expose on Fuchsia.
fn bind_to_interface_index(socket: &socket2::Socket, netif_index: u32) -> std::io::Result<()> {
    let value = libc::c_int::try_from(netif_index)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let len = libc::socklen_t::try_from(std::mem::size_of_val(&value))
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `socket` owns a valid file descriptor, and `value` outlives the call and is `len`
    //         bytes long.
    let ret = unsafe {
        libc::setsockopt(
            std::os::fd::AsRawFd::as_raw_fd(socket),
            libc::SOL_SOCKET,
            libc::SO_BINDTOIFINDEX,
            std::ptr::from_ref(&value).cast(),
            len,
        )
    };
    if ret == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

trait UdpSocketHelpers {
    /// Gets a copy of the underlying ref-counted UdpSocketBacking.
    fn get_async_udp_socket_backing(&self) -> Option<&UdpSocketBacking>;

    /// Gets a copy of the underlying ref-counted UdpSocket.
    fn get_async_udp_socket(&self) -> Option<&fasync_net::UdpSocket>;

    /// Sets the UdpSocket.
    fn set_async_udp_socket(&mut self, socket: fasync_net::UdpSocket);

    /// Drops the underlying UDP socket
    fn drop_async_udp_socket(&mut self);

    fn get_netif_id(&self) -> ot::NetifIdentifier;
    fn set_netif_id(&mut self, netif_id: ot::NetifIdentifier);

    fn open(&mut self) -> ot::Result;
    fn close(&mut self) -> ot::Result;
    fn bind(&mut self) -> ot::Result;
    fn bind_to_netif(&mut self, netif: ot::NetifIdentifier) -> ot::Result;
    fn connect(&mut self) -> ot::Result;
    fn send(
        &mut self,
        message: &'_ ot::Message<'_>,
        message_info: &'_ ot::message::Info,
    ) -> ot::Result;
    fn join_mcast_group(&mut self, netif: ot::NetifIdentifier, addr: &ot::Ip6Address)
    -> ot::Result;
    fn leave_mcast_group(
        &mut self,
        netif: ot::NetifIdentifier,
        addr: &ot::Ip6Address,
    ) -> ot::Result;
}

impl UdpSocketHelpers for ot::UdpSocket<'_> {
    fn get_async_udp_socket_backing(&self) -> Option<&UdpSocketBacking> {
        self.get_handle().map(|handle| {
            // SAFETY: The handle pointer always comes from the result from Box::leak(),
            //         so it is safe to cast back into a reference.
            unsafe { &*(handle.as_ptr() as *mut UdpSocketBacking) }
        })
    }

    fn get_netif_id(&self) -> ot::NetifIdentifier {
        self.get_async_udp_socket_backing()
            .map(|x| x.netif_id)
            .unwrap_or(ot::NetifIdentifier::Unspecified)
    }

    fn set_netif_id(&mut self, netif_id: ot::NetifIdentifier) {
        self.get_handle()
            .map(|handle| {
                // SAFETY: The handle pointer always comes from the result from Box::leak(),
                //         so it is safe to cast back into a reference.
                unsafe { &mut *(handle.as_ptr() as *mut UdpSocketBacking) }
            })
            .unwrap()
            .netif_id = netif_id;
    }

    fn get_async_udp_socket(&self) -> Option<&fasync_net::UdpSocket> {
        self.get_async_udp_socket_backing().map(|x| &x.socket)
    }

    fn set_async_udp_socket(&mut self, socket: fasync_net::UdpSocket) {
        assert!(self.get_handle().is_none());

        let socket_backing =
            UdpSocketBacking { socket, netif_id: ot::NetifIdentifier::Unspecified };

        let boxed = Box::new(socket_backing);

        // Get a reference to our socket while "leaking" the containing box, and
        // then convert it to a pointer.
        // We will reconstitute our box to free the memory in `drop_async_udp_socket()`.
        let socket_ptr = Box::leak(boxed) as *mut UdpSocketBacking;

        self.set_handle(Some(NonNull::new(socket_ptr as *mut c_void).unwrap()));
    }

    fn drop_async_udp_socket(&mut self) {
        if let Some(handle) = self.get_handle() {
            // Reconstitute our box from the pointer.
            // SAFETY: The pointer we are passing into `Box::from_raw` came from `Box::leak`.
            let boxed = unsafe {
                Box::<UdpSocketBacking>::from_raw(handle.as_ptr() as *mut UdpSocketBacking)
            };

            // Explicitly drop the box for clarity.
            std::mem::drop(boxed);

            self.set_handle(None);
        }
    }

    fn open(&mut self) -> ot::Result {
        debug!(tag = "udp"; "otPlatUdp:{:?}: Opening", self.as_ot_ptr());

        if self.get_handle().is_some() {
            warn!(
                tag = "udp";
                "otPlatUdp:{:?}: Tried to open already open socket",
                self.as_ot_ptr()
            );
            return Err(ot::Error::Already);
        }

        let socket = socket2::Socket::new(
            socket2::Domain::IPV6,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .map_err(|err| {
            error!(tag = "udp"; "Error: {:?}", err);
            Err(ot::Error::Failed)
        })?;

        let socket = fasync_net::UdpSocket::from_socket(socket.into()).map_err(|err| {
            error!(tag = "udp"; "Error: {:?}", err);
            Err(ot::Error::Failed)
        })?;

        self.set_async_udp_socket(socket);

        Ok(())
    }

    fn close(&mut self) -> ot::Result {
        debug!(tag = "udp"; "otPlatUdp:{:?}: Closing", self.as_ot_ptr());

        if self.get_handle().is_none() {
            warn!(
                tag = "udp";
                "otPlatUdp:{:?}: Tried to close already closed socket",
                self.as_ot_ptr()
            );
            return Err(ot::Error::Already);
        }

        self.drop_async_udp_socket();

        Ok(())
    }

    fn bind(&mut self) -> ot::Result {
        if self.get_handle().is_none() {
            warn!(tag = "udp"; "otPlatUdp:{:?}: Cannot bind, socket is closed.", self.as_ot_ptr());
            return Err(ot::Error::InvalidState);
        }

        let mut sockaddr: std::net::SocketAddrV6 = self.sock_name().into();

        // SAFETY: Must only be called from the same thread that OpenThread is running on.
        //         This is guaranteed by the only caller of this method.
        let platform_backing = unsafe { PlatformBacking::as_ref() };

        if let Some(netif) = platform_backing.lookup_netif_index(self.get_netif_id()) {
            sockaddr.set_scope_id(netif);
        }

        debug!(tag = "udp"; "otPlatUdp:{:?}: Bind to {}", self.as_ot_ptr(), sockaddr);

        let socket = self.get_async_udp_socket().ok_or(ot::Error::Failed)?;
        socket.as_ref().bind(&sockaddr.into()).map_err(move |err| {
            error!(tag = "udp"; "Error: {:?}", err);
            ot::Error::Failed
        })?;

        socket.as_ref().set_unicast_hops_v6(DEFAULT_HOP_LIMIT.into()).map_err(move |err| {
            error!(tag = "udp"; "Error: {:?}", err);
            ot::Error::Failed
        })?;
        socket
            .as_ref()
            .set_multicast_hops_v6(default_multicast_hop_limit(self.get_netif_id()).into())
            .map_err(move |err| {
                error!(tag = "udp"; "Error: {:?}", err);
                ot::Error::Failed
            })?;

        Ok(())
    }

    fn bind_to_netif(&mut self, net_if_id: ot::NetifIdentifier) -> ot::Result {
        if self.get_handle().is_none() {
            warn!(
                tag = "udp";
                "otPlatUdp:{:?}: Cannot bind_to_netif, socket is closed.",
                self.as_ot_ptr()
            );
            return Err(ot::Error::InvalidState);
        }

        debug!(tag = "udp"; "otPlatUdp:{:?}: Bind to netif={:?}", self.as_ot_ptr(), net_if_id);

        let previous_netif_id = self.get_netif_id();
        let socket = self.get_async_udp_socket().ok_or(ot::Error::Failed)?;

        // Mirror OpenThread's POSIX port (`otPlatUdpBindToNetif`): bind `Thread` and `Backbone`
        // sockets to their respective interfaces via `SO_BINDTOIFINDEX` (and unbind with 0 for
        // `Unspecified`), and preserve backbone multicast option setup/reset on transitions.
        //
        // SAFETY: Called in a serialized OpenThread context while `PlatformBacking` is initialized
        //         (see b/319328255).
        let platform_backing = unsafe { PlatformBacking::as_ref() };
        let target_index =
            resolve_bind_netif_index(net_if_id, |id| platform_backing.lookup_netif_index(id))
                .ok_or_else(|| {
                    warn!(
                        tag = "udp";
                        "otPlatUdp:{:?}: No {:?} interface, cannot bind to netif",
                        self.as_ot_ptr(),
                        net_if_id
                    );
                    ot::Error::InvalidArgs
                })?;

        let previous_index = resolve_bind_netif_index(previous_netif_id, |id| {
            platform_backing.lookup_netif_index(id)
        });
        let raw_socket = socket.as_ref();

        bind_to_interface_index(raw_socket, target_index).map_err(|err| {
            error!(tag = "udp"; "Error binding to interface {target_index}: {:?}", err);
            ot::Error::Failed
        })?;

        let apply_multicast = || -> ot::Result {
            if net_if_id == ot::NetifIdentifier::Backbone {
                // Make sure multicast traffic from backbone sockets (e.g. Backbone TMF messages
                // sent to `ff32:40:<prefix>::3`) egresses via the backbone interface with hop
                // limit 1.
                raw_socket.set_multicast_if_v6(target_index).map_err(|err| {
                    error!(tag = "udp"; "Error setting multicast if to {target_index}: {:?}", err);
                    ot::Error::Failed
                })?;
                raw_socket.set_multicast_hops_v6(BACKBONE_MULTICAST_HOP_LIMIT.into()).map_err(
                    |err| {
                        error!(
                            tag = "udp";
                            "Error setting multicast hops to {BACKBONE_MULTICAST_HOP_LIMIT}: {:?}",
                            err
                        );
                        ot::Error::Failed
                    },
                )?;
                raw_socket.set_multicast_loop_v6(false).map_err(|err| {
                    error!(tag = "udp"; "Error disabling multicast loop: {:?}", err);
                    ot::Error::Failed
                })?;
            } else if previous_netif_id == ot::NetifIdentifier::Backbone {
                // Undo the backbone-specific multicast options.
                raw_socket.set_multicast_if_v6(ot::NETIF_INDEX_UNSPECIFIED).map_err(|err| {
                    error!(tag = "udp"; "Error resetting multicast if: {:?}", err);
                    ot::Error::Failed
                })?;
                raw_socket.set_multicast_hops_v6(DEFAULT_HOP_LIMIT.into()).map_err(|err| {
                    error!(
                        tag = "udp";
                        "Error setting multicast hops to {DEFAULT_HOP_LIMIT}: {:?}",
                        err
                    );
                    ot::Error::Failed
                })?;
            }
            Ok(())
        };

        if let Err(err) = apply_multicast() {
            // Best-effort rollback so the socket binding does not drift from `self.netif_id`.
            if let Some(prev_index) = previous_index {
                if let Err(rb_err) = bind_to_interface_index(raw_socket, prev_index) {
                    warn!(tag = "udp"; "Rollback bind to interface {prev_index} failed: {rb_err:?}");
                }
                let prev_mcast_if = if previous_netif_id == ot::NetifIdentifier::Backbone {
                    prev_index
                } else {
                    ot::NETIF_INDEX_UNSPECIFIED
                };
                if let Err(rb_err) = raw_socket.set_multicast_if_v6(prev_mcast_if) {
                    warn!(tag = "udp"; "Rollback multicast if to {prev_mcast_if} failed: {rb_err:?}");
                }
            }
            if let Err(rb_err) = raw_socket
                .set_multicast_hops_v6(default_multicast_hop_limit(previous_netif_id).into())
            {
                warn!(tag = "udp"; "Rollback multicast hops failed: {rb_err:?}");
            }
            return Err(err);
        }

        self.set_netif_id(net_if_id);

        Ok(())
    }

    fn connect(&mut self) -> ot::Result {
        if self.get_handle().is_none() {
            warn!(
                tag = "udp";
                "otPlatUdp:{:?}: Cannot connect, socket is closed.",
                self.as_ot_ptr()
            );
            return Err(ot::Error::InvalidState);
        }

        debug!(tag = "udp"; "otPlatUdp:{:?}: Connect to {:?}", self.as_ot_ptr(), self.peer_name());

        // TODO(https://fxbug.dev/42175223): Investigate implications of leaving this unimplemented.
        //                        It's not entirely clear why we have this call to connect
        //                        when we always specify a destination for `send`.

        Ok(())
    }

    fn send(&mut self, message: &ot::Message<'_>, info: &'_ ot::message::Info) -> ot::Result {
        if self.get_handle().is_none() {
            warn!(tag = "udp"; "otPlatUdp:{:?}: Cannot send, socket is closed.", self.as_ot_ptr());
            return Err(ot::Error::InvalidState);
        }

        let data = message.to_vec();

        debug!(
            tag = "udp";
            "otPlatUdp:{:?}: Sending {} byte packet to {:?}. {:?}",
            self.as_ot_ptr(),
            data.len(),
            info.peer_name(),
            info
        );

        let socket = self.get_async_udp_socket().ok_or(ot::Error::Failed)?;

        // Set the multicast loop flag.
        if info.multicast_loop() {
            socket.as_ref().set_multicast_loop_v6(true).map_err(move |err| {
                error!(tag = "udp"; "Error: {:?}", err);
                ot::Error::Failed
            })?;
        }

        let should_set_hop_limit = info.hop_limit() > 0 || info.allow_zero_hop_limit();

        if should_set_hop_limit {
            socket.as_ref().set_unicast_hops_v6(info.hop_limit().into()).map_err(move |err| {
                error!(tag = "udp"; "Error: {:?}", err);
                ot::Error::Failed
            })?;
            socket.as_ref().set_multicast_hops_v6(info.hop_limit().into()).map_err(move |err| {
                error!(tag = "udp"; "Error: {:?}", err);
                ot::Error::Failed
            })?;
        }

        let mut sockaddr: std::net::SocketAddrV6 = info.peer_name().into();

        if dest_needs_scope(&sockaddr) {
            if let Some(netif_id) = send_scope_netif(self.get_netif_id(), info.is_host_interface())
            {
                // SAFETY: Must only be called from the same thread that OpenThread is running on.
                //         This is guaranteed by the only caller of this method.
                let platform_backing = unsafe { PlatformBacking::as_ref() };

                if let Some(netif) = platform_backing.lookup_netif_index(netif_id) {
                    sockaddr.set_scope_id(netif);
                }
            }
        }

        let ret = match socket.as_ref().send_to(&data, &sockaddr.into()) {
            Ok(sent) if data.len() == sent => Ok(()),
            Ok(sent) => {
                warn!(
                    tag = "udp";
                    "otPlatUdpSend:{:?}: send_to did not send whole packet, only sent {} bytes",
                    self.as_ot_ptr(),
                    sent
                );
                Err(ot::Error::Failed)
            }
            Err(err) => {
                warn!(
                    tag = "udp";
                    "otPlatUdpSend:{:?}: send_to({:?}) failed: {:?}",
                    self.as_ot_ptr(),
                    sockaddr,
                    err
                );
                Err(ot::Error::Failed)
            }
        };

        // Restore hop limit
        if should_set_hop_limit {
            socket.as_ref().set_unicast_hops_v6(DEFAULT_HOP_LIMIT.into()).map_err(move |err| {
                error!(tag = "udp"; "Error: {:?}", err);
                ot::Error::Failed
            })?;
            socket
                .as_ref()
                .set_multicast_hops_v6(default_multicast_hop_limit(self.get_netif_id()).into())
                .map_err(move |err| {
                    error!(tag = "udp"; "Error: {:?}", err);
                    ot::Error::Failed
                })?;
        }

        // Reset the multicast loop flag.
        if info.multicast_loop() {
            socket.as_ref().set_multicast_loop_v6(false).map_err(move |err| {
                error!(tag = "udp"; "Error: {:?}", err);
                ot::Error::Failed
            })?;
        }

        ret
    }

    fn join_mcast_group(
        &mut self,
        netif: ot::NetifIdentifier,
        addr: &ot::Ip6Address,
    ) -> ot::Result {
        if self.get_handle().is_none() {
            warn!(
                tag = "udp";
                "otPlatUdp:{:?}: Cannot join_mcast_group, socket is closed.",
                self.as_ot_ptr()
            );
            return Err(ot::Error::InvalidState);
        }

        debug!(
            tag = "udp";
            "otPlatUdp:{:?}: JoinMulticastGroup {:?} on netif {:?}",
            self.as_ot_ptr(),
            addr,
            netif
        );

        let socket = self.get_async_udp_socket().ok_or(ot::Error::Failed)?;

        // SAFETY: Must only be called from the same thread that OpenThread is running on.
        //         This is guaranteed by the only caller of this method.
        let platform_backing = unsafe { PlatformBacking::as_ref() };
        let netif: ot::NetifIndex =
            platform_backing.lookup_netif_index(netif).unwrap_or(ot::NETIF_INDEX_UNSPECIFIED);

        match socket.as_ref().join_multicast_v6(addr, netif) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => Ok(()),
            Err(err) => {
                error!(
                    tag = "udp";
                    "otPlatUdp:{:?}: Error joining multicast group {addr}%{netif}: {err:?}",
                    self.as_ot_ptr()
                );
                Err(ot::Error::Failed)
            }
        }
    }

    fn leave_mcast_group(
        &mut self,
        netif: ot::NetifIdentifier,
        addr: &ot::Ip6Address,
    ) -> ot::Result {
        if self.get_handle().is_none() {
            warn!(
                tag = "udp";
                "otPlatUdp:{:?}: Cannot leave_mcast_group, socket is closed.",
                self.as_ot_ptr()
            );
            return Err(ot::Error::InvalidState);
        }

        debug!(
            tag = "udp";
            "otPlatUdp:{:?}: LeaveMulticastGroup {:?} on netif {:?}",
            self.as_ot_ptr(),
            addr,
            netif
        );
        let socket = self.get_async_udp_socket().ok_or(ot::Error::Failed)?;

        // SAFETY: Must only be called from the same thread that OpenThread is running on.
        //         This is guaranteed by the only caller of this method.
        let platform_backing = unsafe { PlatformBacking::as_ref() };
        let netif: ot::NetifIndex =
            platform_backing.lookup_netif_index(netif).unwrap_or(ot::NETIF_INDEX_UNSPECIFIED);

        match socket.as_ref().leave_multicast_v6(addr, netif) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => Ok(()),
            Err(err) => {
                error!(
                    tag = "udp";
                    "otPlatUdp:{:?}: Error leaving multicast group {addr}%{netif}: {err:?}",
                    self.as_ot_ptr()
                );
                Err(ot::Error::Failed)
            }
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpSocket(ot_socket_ptr: *mut otUdpSocket) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }.unwrap().open().into_ot_error()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpClose(ot_socket_ptr: *mut otUdpSocket) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }.unwrap().close().into_ot_error()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpBind(ot_socket_ptr: *mut otUdpSocket) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }.unwrap().bind().into_ot_error()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpBindToNetif(
    ot_socket_ptr: *mut otUdpSocket,
    net_if_id: otNetifIdentifier,
) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }
        .unwrap()
        .bind_to_netif(ot::NetifIdentifier::from(net_if_id))
        .into_ot_error()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpConnect(ot_socket_ptr: *mut otUdpSocket) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }.unwrap().connect().into_ot_error()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpSend(
    ot_socket_ptr: *mut otUdpSocket,
    message: *mut otMessage,
    message_info: *const otMessageInfo,
) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }
        .unwrap()
        .send(
            unsafe { ot::Message::ref_from_ot_ptr(message) }.unwrap(),
            unsafe { ot::message::Info::ref_from_ot_ptr(message_info) }.unwrap(),
        )
        .map(move |_| unsafe { otMessageFree(message) }) // Only free on success
        .into_ot_error()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpJoinMulticastGroup(
    ot_socket_ptr: *mut otUdpSocket,
    net_if_id: otNetifIdentifier,
    addr: *const otIp6Address,
) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }
        .unwrap()
        .join_mcast_group(
            net_if_id.into(),
            unsafe { ot::Ip6Address::ref_from_ot_ptr(addr) }.unwrap(),
        )
        .into_ot_error()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatUdpLeaveMulticastGroup(
    ot_socket_ptr: *mut otUdpSocket,
    net_if_id: otNetifIdentifier,
    addr: *const otIp6Address,
) -> otError {
    unsafe { ot::UdpSocket::mut_from_ot_mut_ptr(ot_socket_ptr) }
        .unwrap()
        .leave_mcast_group(
            net_if_id.into(),
            unsafe { ot::Ip6Address::ref_from_ot_ptr(addr) }.unwrap(),
        )
        .into_ot_error()
}

#[cfg(test)]
mod test {
    use super::*;
    use std::net::{Ipv6Addr, SocketAddrV6};

    #[test]
    fn test_dest_needs_scope() {
        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            0
        )));
        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            1
        )));

        assert!(dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            0
        )));
        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            1
        )));

        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff05, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            0
        )));
        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff05, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            1
        )));

        assert!(dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff03, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            0
        )));
        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff03, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            1
        )));

        assert!(dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff02, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            0
        )));
        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff02, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            1
        )));

        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff01, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            0
        )));
        assert!(!dest_needs_scope(&SocketAddrV6::new(
            Ipv6Addr::new(0xff01, 0xdb8, 0, 0, 0, 0, 0, 1),
            8080,
            0,
            1
        )));
    }

    #[test]
    fn test_dest_needs_scope_multicast_with_flags() {
        let sockaddr = |seg0: u16, scope_id: u32| {
            SocketAddrV6::new(
                Ipv6Addr::new(seg0, 0x40, 0xfd00, 0xdb9, 0, 0, 0, 3),
                61631,
                0,
                scope_id,
            )
        };

        // Link-local scope with various flag values, including the Backbone TMF
        // "All Network BBRs" address `ff32:40:<prefix>::3`.
        assert!(dest_needs_scope(&sockaddr(0xff32, 0)));
        assert!(dest_needs_scope(&sockaddr(0xff12, 0)));
        assert!(dest_needs_scope(&sockaddr(0xff22, 0)));
        assert!(!dest_needs_scope(&sockaddr(0xff32, 4)));

        // Realm-local scope with flags.
        assert!(dest_needs_scope(&sockaddr(0xff33, 0)));
        assert!(!dest_needs_scope(&sockaddr(0xff33, 2)));

        // Interface-local, admin-local, site-local, org-local and global scopes don't.
        assert!(!dest_needs_scope(&sockaddr(0xff31, 0)));
        assert!(!dest_needs_scope(&sockaddr(0xff34, 0)));
        assert!(!dest_needs_scope(&sockaddr(0xff35, 0)));
        assert!(!dest_needs_scope(&sockaddr(0xff38, 0)));
        assert!(!dest_needs_scope(&sockaddr(0xff3e, 0)));

        // Unicast addresses that merely share a prefix byte are not multicast.
        assert!(!dest_needs_scope(&sockaddr(0xfd32, 0)));
    }

    #[test]
    fn test_send_scope_netif() {
        use ot::NetifIdentifier::*;

        assert_eq!(send_scope_netif(Unspecified, true), Some(Backbone));
        assert_eq!(send_scope_netif(Unspecified, false), Some(Thread));

        // Backbone-bound sockets always use the backbone interface, regardless
        // of `is_host_interface`.
        assert_eq!(send_scope_netif(Backbone, true), Some(Backbone));
        assert_eq!(send_scope_netif(Backbone, false), Some(Backbone));

        // Thread-bound sockets keep their existing behavior.
        assert_eq!(send_scope_netif(Thread, true), None);
        assert_eq!(send_scope_netif(Thread, false), None);
    }

    #[test]
    fn test_default_multicast_hop_limit() {
        assert_eq!(
            default_multicast_hop_limit(ot::NetifIdentifier::Backbone),
            BACKBONE_MULTICAST_HOP_LIMIT
        );
        assert_eq!(default_multicast_hop_limit(ot::NetifIdentifier::Thread), DEFAULT_HOP_LIMIT);
        assert_eq!(
            default_multicast_hop_limit(ot::NetifIdentifier::Unspecified),
            DEFAULT_HOP_LIMIT
        );
    }

    #[test]
    fn test_resolve_bind_netif_index() {
        use ot::NetifIdentifier::*;

        assert_eq!(
            resolve_bind_netif_index(Unspecified, |_| panic!("unexpected lookup")),
            Some(ot::NETIF_INDEX_UNSPECIFIED)
        );
        assert_eq!(resolve_bind_netif_index(Thread, |_| Some(7)), Some(7));
        assert_eq!(resolve_bind_netif_index(Thread, |_| Some(ot::NETIF_INDEX_UNSPECIFIED)), None);
        assert_eq!(resolve_bind_netif_index(Thread, |_| None), None);
        assert_eq!(resolve_bind_netif_index(Backbone, |_| Some(3)), Some(3));
        assert_eq!(resolve_bind_netif_index(Backbone, |_| Some(ot::NETIF_INDEX_UNSPECIFIED)), None);
        assert_eq!(resolve_bind_netif_index(Backbone, |_| None), None);
    }

    #[test]
    fn test_is_host_interface_from_scope_id() {
        assert!(!is_host_interface_from_scope_id(7, Some(7)));
        assert!(is_host_interface_from_scope_id(3, Some(7)));
        assert!(is_host_interface_from_scope_id(1, Some(7)));
        // GUA/ULA (scope_id == 0) and unknown/zero Thread interface fail closed.
        assert!(is_host_interface_from_scope_id(0, Some(7)));
        assert!(is_host_interface_from_scope_id(7, None));
        assert!(is_host_interface_from_scope_id(0, Some(0)));
        assert!(is_host_interface_from_scope_id(0, None));
    }
}
