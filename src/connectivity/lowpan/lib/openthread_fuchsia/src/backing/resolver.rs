// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use anyhow::Context as _;
use fidl_fuchsia_net_name::DnsServerWatcherMarker;
use fuchsia_sync::Mutex;
use openthread::ot::DnsUpstream;
use openthread_sys::*;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use zerocopy::byteorder::network_endian::U16;
use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

const MAX_DNS_RESPONSE_SIZE: usize = 2048;
const DNS_HEADER_FLAG_QR: u16 = 0x8000;

/// Fixed 12-byte DNS message header (RFC 1035 Section 4.1.1).
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[cfg_attr(test, derive(Default, zerocopy::IntoBytes))]
#[repr(C)]
struct DnsHeader {
    id: U16,
    flags: U16,
    _qdcount: U16,
    _ancount: U16,
    _nscount: U16,
    _arcount: U16,
}

impl DnsHeader {
    fn is_response(&self) -> bool {
        (self.flags.get() & DNS_HEADER_FLAG_QR) != 0
    }
}

struct DnsUpstreamQueryRefWrapper(&'static ot::PlatDnsUpstreamQuery);

impl DnsUpstreamQueryRefWrapper {
    fn as_ptr(&self) -> *const ot::PlatDnsUpstreamQuery {
        std::ptr::from_ref(self.0)
    }
}

impl PartialEq for DnsUpstreamQueryRefWrapper {
    fn eq(&self, other: &Self) -> bool {
        self.as_ptr().eq(&other.as_ptr())
    }
}

impl Eq for DnsUpstreamQueryRefWrapper {}

impl Hash for DnsUpstreamQueryRefWrapper {
    fn hash<H>(&self, state: &mut H)
    where
        H: Hasher,
    {
        self.as_ptr().hash(state);
    }
}

struct Transaction {
    // This field is set but never accessed directly, so we need to silence this warning
    // so that we can compile.
    #[allow(unused)]
    // The task that performs socket poll and forwards the DNS reply from socket.
    task: fasync::Task<Result<(), anyhow::Error>>,
    // Receive the DNS reply from the `task` which stores the corresponding sender.
    receiver: fmpsc::UnboundedReceiver<(DnsUpstreamQueryRefWrapper, Vec<u8>)>,
}

struct LocalDnsServerList {
    // A local copy of the DNS server list
    dns_server_list: Vec<fidl_fuchsia_net_name::DnsServer_>,
    // This field is set but never accessed directly, so we need to silence this warning
    // so that we can compile
    #[allow(unused)]
    // The task that awaits on the DNS server list change.
    task: fasync::Task<Result<(), anyhow::Error>>,
    // Receive the DNS server list from the `task` which stores the corresponding sender.
    receiver: fmpsc::UnboundedReceiver<Vec<fidl_fuchsia_net_name::DnsServer_>>,
}

/// Normalizes a socket address for source-address verification on a dual-stack IPv6 socket.
///
/// `queried_servers` stores normalized addresses so incoming `recv_from` peer addresses match
/// reliably without false rejects or cross-interface spoofing:
/// - Dual-stack IPv6 sockets report IPv4 peers as IPv4-mapped IPv6 (`::ffff:a.b.c.d`), which would
///   not match `SocketAddr::V4` entries unless converted back to IPv4.
/// - `SocketAddrV6`'s `Eq`/`Hash` include `flowinfo`, but replies may carry a different IPv6 flow
///   label than the query, so `flowinfo` is zeroed.
/// - `SocketAddrV6`'s `Eq`/`Hash` also include `scope_id`; link-local addresses (`fe80::/10`)
///   retain `scope_id` to prevent cross-interface spoofing, while non-link-local addresses zero it
///   so an incidental scope mismatch does not reject a legitimate reply.
fn normalize_socket_addr(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) => SocketAddr::V4(v4),
        SocketAddr::V6(v6) => {
            if let Some(v4) = v6.ip().to_ipv4_mapped() {
                SocketAddr::V4(SocketAddrV4::new(v4, v6.port()))
            } else {
                let scope_id = if v6.ip().is_unicast_link_local() { v6.scope_id() } else { 0 };
                SocketAddr::V6(SocketAddrV6::new(*v6.ip(), v6.port(), 0, scope_id))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DnsResponseDiscard {
    UnrecognizedSource,
    InvalidHeader,
}

fn check_dns_response(
    payload: &[u8],
    peer_addr: SocketAddr,
    queried_servers: &HashSet<SocketAddr>,
    expected_txid: U16,
) -> Result<(), DnsResponseDiscard> {
    if !queried_servers.contains(&normalize_socket_addr(peer_addr)) {
        return Err(DnsResponseDiscard::UnrecognizedSource);
    }

    let Ok((header, _)) = DnsHeader::ref_from_prefix(payload) else {
        return Err(DnsResponseDiscard::InvalidHeader);
    };
    if !header.is_response() || header.id != expected_txid {
        return Err(DnsResponseDiscard::InvalidHeader);
    }

    Ok(())
}

#[derive(Default)]
struct DnsDiscardCounters {
    unrecognized_source: usize,
    invalid_header: usize,
}

impl DnsDiscardCounters {
    fn record(&mut self, reason: DnsResponseDiscard) {
        match reason {
            DnsResponseDiscard::UnrecognizedSource => {
                self.unrecognized_source = self.unrecognized_source.saturating_add(1);
            }
            DnsResponseDiscard::InvalidHeader => {
                self.invalid_header = self.invalid_header.saturating_add(1);
            }
        }
    }
}

impl Drop for DnsDiscardCounters {
    fn drop(&mut self) {
        if self.unrecognized_source > 0 || self.invalid_header > 0 {
            warn!(
                tag = "resolver";
                "Discarded upstream DNS datagrams (unrecognized_source={}, invalid_header={})",
                self.unrecognized_source,
                self.invalid_header,
            );
        }
    }
}

async fn receive_verified_dns_response(
    socket: &fuchsia_async::net::UdpSocket,
    queried_servers: &HashSet<SocketAddr>,
    expected_txid: U16,
) -> Option<Vec<u8>> {
    let mut buffer = [0u8; MAX_DNS_RESPONSE_SIZE];
    let mut discards = DnsDiscardCounters::default();
    loop {
        let (len, peer_addr) = match socket.recv_from(&mut buffer).await {
            Ok(res) => res,
            Err(err) => {
                warn!(
                    tag = "resolver";
                    "error receiving from dns upstream socket: {:?}", err
                );
                return None;
            }
        };

        if let Err(reason) =
            check_dns_response(&buffer[..len], peer_addr, queried_servers, expected_txid)
        {
            discards.record(reason);
            debug!(
                tag = "resolver";
                "Ignoring {} bytes DNS datagram from {} ({:?})",
                len,
                peer_addr,
                reason
            );
            // Yield so a burst of queued spoofed datagrams cannot starve the executor or delay
            // task cancellation.
            fasync::yield_now().await;
            continue;
        }

        info!(tag = "resolver"; "Incoming {} bytes DNS response from {}", len, peer_addr);
        return Some(buffer[..len].to_vec());
    }
}

pub(crate) struct Resolver {
    // The Map that uses the `DnsUpstreamQueryRefWrapper` as key to quickly locate the Transaction
    transactions_map: Arc<Mutex<HashMap<DnsUpstreamQueryRefWrapper, Transaction>>>,
    // Maintains a local DNS record for immediately sending out the DNS upstream query.
    local_dns_record: RefCell<Option<LocalDnsServerList>>,
    waker: Cell<Option<Waker>>,
}

impl Resolver {
    pub fn new() -> Resolver {
        if let Ok(proxy) =
            fuchsia_component::client::connect_to_protocol::<DnsServerWatcherMarker>()
        {
            let (mut sender, receiver) = fmpsc::unbounded();

            // Create a future that await for the latest DNS server list, and forward it to the
            // corresponding receiver. The future is executed in the task in `LocalDnsServerList`.
            let dns_list_watcher_fut = async move {
                loop {
                    let vec = proxy.watch_servers().await?;
                    info!(tag = "resolver"; "getting latest DNS server list: {:?}", vec);
                    if let Err(e) = sender.send(vec).await {
                        warn!(
                            tag = "resolver";
                            "error when sending out latest dns list to process_poll, {:?}", e
                        );
                    }
                }
            };
            Resolver {
                transactions_map: Default::default(),
                waker: Default::default(),
                local_dns_record: RefCell::new(Some(LocalDnsServerList {
                    dns_server_list: Vec::new(),
                    task: fuchsia_async::Task::spawn(dns_list_watcher_fut),
                    receiver,
                })),
            }
        } else {
            warn!(
                tag = "resolver";
                "failed to connect to `DnsServerWatcherMarker`, \
                         DNS upstream query will not be supported"
            );
            Resolver {
                transactions_map: Arc::new(Mutex::new(HashMap::new())),
                waker: Cell::new(None),
                local_dns_record: RefCell::new(None),
            }
        }
    }

    pub fn is_upstream_query_available(&self) -> bool {
        if let Some(local_dns_record) = self.local_dns_record.borrow().as_ref() {
            !local_dns_record.dns_server_list.is_empty()
        } else {
            false
        }
    }

    pub fn process_poll_resolver(&self, instance: &ot::Instance, cx: &mut Context<'_>) {
        // Update the waker so that we can later signal when we need to be polled again
        self.waker.replace(Some(cx.waker().clone()));

        // Poll the DNS server list task
        if let Some(local_dns_record) = self.local_dns_record.borrow_mut().as_mut() {
            while let Poll::Ready(Some(dns_server_list)) =
                local_dns_record.receiver.poll_next_unpin(cx)
            {
                // DNS server watcher proxy returns the new DNS server list when something changed
                // in netstack. The outdated list should be replaced by the new one.
                local_dns_record.dns_server_list = dns_server_list;
            }
        }

        let mut remove_key_vec = Vec::new();
        // Poll the socket in each transaction. If a response is ready, forward it to the OpenThread
        // and remove the corresponding transaction.
        for (_, transaction) in self.transactions_map.lock().iter_mut() {
            while let Poll::Ready(Some((context, message_vec))) =
                transaction.receiver.poll_next_unpin(cx)
            {
                if let Ok(mut message) =
                    ot::Message::udp_new(instance, None).context("cannot create UDP message")
                {
                    match message.append(&message_vec) {
                        Ok(_) => {
                            instance.plat_dns_upstream_query_done(context.0, message);
                        }
                        Err(e) => {
                            warn!(tag = "resolver"; "failed to append to `ot::Message`: {}", e);
                        }
                    }
                } else {
                    warn!(
                        tag = "resolver";
                        "failed to create `ot::Message`, drop the upstream DNS response"
                    );
                }
                remove_key_vec.push(context);
            }
        }

        // cancel the transaction
        for key in remove_key_vec {
            self.transactions_map.lock().remove(&key);
        }
    }

    fn on_start_dns_upstream_query<'a>(
        &self,
        netif_index_backbone: Option<ot::NetifIndex>,
        _instance: &ot::Instance,
        thread_context: &'static ot::PlatDnsUpstreamQuery,
        dns_query: &ot::Message<'_>,
    ) {
        let query_bytes = dns_query.to_vec();
        let Ok((query_header, _)) = DnsHeader::ref_from_prefix(&query_bytes) else {
            warn!(
                tag = "resolver";
                "on_start_dns_upstream_query() received DNS query shorter than {} bytes ({}), \
                 ignoring",
                std::mem::size_of::<DnsHeader>(),
                query_bytes.len()
            );
            return;
        };
        let expected_txid = query_header.id;

        let sockaddr = SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0 /* ephemeral port */);
        let socket = match fuchsia_async::net::UdpSocket::bind(&sockaddr) {
            Ok(socket) => socket,
            Err(_) => {
                warn!(
                    tag = "resolver";
                    "on_start_dns_upstream_query() failed to create UDP socket, ignoring the query"
                );
                return;
            }
        };

        // Get the DNS server list, and send out the query to all the available DNS servers.
        if let Some(local_dns_record) = self.local_dns_record.borrow().as_ref() {
            let mut queried_servers = HashSet::new();
            for dns_server in &local_dns_record.dns_server_list {
                if let Some(address) = dns_server.address {
                    match address {
                        fidl_fuchsia_net::SocketAddress::Ipv4(ipv4_sock_addr) => {
                            let sock_addr = SocketAddr::new(
                                std::net::IpAddr::V4(std::net::Ipv4Addr::from(
                                    ipv4_sock_addr.address.addr,
                                )),
                                ipv4_sock_addr.port,
                            );
                            info!(
                                tag = "resolver";
                                "sending DNS query to IPv4 server {}", sock_addr
                            );
                            match socket.send_to(&query_bytes, sock_addr).now_or_never() {
                                Some(Ok(_)) => {
                                    queried_servers.insert(normalize_socket_addr(sock_addr));
                                }
                                Some(Err(e)) => {
                                    warn!(
                                        tag = "resolver";
                                        "Failed to send DNS query to IPv4 server {}: {}",
                                        sock_addr, e
                                    );
                                }
                                None => {
                                    warn!(
                                        tag = "resolver";
                                        "Sending DNS query to IPv4 server {} would block, skipping",
                                        sock_addr
                                    );
                                }
                            }
                        }
                        fidl_fuchsia_net::SocketAddress::Ipv6(ipv6_sock_addr) => {
                            let dst_addr = std::net::Ipv6Addr::from(ipv6_sock_addr.address.addr);
                            let mut scope_id = ipv6_sock_addr.zone_index as u32;

                            // If the upstream DNS server uses an IPv6 link-local address without a
                            // scope ID, inject the backbone interface index.
                            if dst_addr.is_unicast_link_local() && scope_id == 0 {
                                if let Some(backbone_id) = netif_index_backbone {
                                    scope_id = backbone_id;
                                } else {
                                    warn!(
                                        tag = "resolver";
                                        "No scope_id present for link-local DNS server {} and \
                                        backbone interface index is unknown",
                                        dst_addr
                                    );
                                    return;
                                }
                            }

                            let sock_addr = std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                                dst_addr,
                                ipv6_sock_addr.port,
                                0, // flowinfo
                                scope_id,
                            ));

                            info!(
                                tag = "resolver";
                                "sending DNS query to IPv6 server {}", sock_addr
                            );
                            match socket.send_to(&query_bytes, sock_addr).now_or_never() {
                                Some(Ok(_)) => {
                                    queried_servers.insert(normalize_socket_addr(sock_addr));
                                }
                                Some(Err(e)) => {
                                    warn!(
                                        tag = "resolver";
                                        "Failed to send DNS query to IPv6 server {}: {}",
                                        sock_addr, e
                                    );
                                }
                                None => {
                                    warn!(
                                        tag = "resolver";
                                        "Sending DNS query to IPv6 server {} would block, skipping",
                                        sock_addr
                                    );
                                }
                            }
                        }
                    }
                }
            }

            if queried_servers.is_empty() {
                warn!(
                    tag = "resolver";
                    "on_start_dns_upstream_query() failed to send DNS query to any server, \
                     ignoring the query"
                );
                return;
            }

            let (mut sender, receiver) = fmpsc::unbounded();

            // Create a future that verifies the response source address and forwards the DNS reply
            // from the socket to `process_poll_resolver`.
            let fut = async move {
                if let Some(message_vec) =
                    receive_verified_dns_response(&socket, &queried_servers, expected_txid).await
                {
                    if let Err(e) =
                        sender.send((DnsUpstreamQueryRefWrapper(thread_context), message_vec)).await
                    {
                        warn!(
                            tag = "resolver";
                            "error when sending out dns upstream reply to process_poll, {:?}", e
                        );
                    }
                }
                Ok(())
            };

            // Socket and the sender is owned by the task now
            let transaction = Transaction { task: fuchsia_async::Task::spawn(fut), receiver };

            self.transactions_map
                .lock()
                .insert(DnsUpstreamQueryRefWrapper(thread_context), transaction);
        } else {
            warn!(
                tag = "resolver";
                "on_start_dns_upstream_query() failed to get local_dns_record, ignoring the query"
            );
        }

        // Trigger the waker so that our poll method gets called by the executor
        self.waker.replace(None).and_then(|waker| {
            waker.wake();
            Some(())
        });
    }

    // Cancel the pending query
    fn on_cancel_dns_upstream_query(
        &self,
        _instance: &ot::Instance,
        thread_context: &'static ot::PlatDnsUpstreamQuery,
    ) {
        if let None =
            self.transactions_map.lock().remove(&DnsUpstreamQueryRefWrapper(thread_context))
        {
            warn!(
                tag = "resolver";
                "on_cancel_dns_upstream_query() target transaction not presented for remove, ignoring"
            );
        }
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatDnsStartUpstreamQuery(
    a_instance: *mut otInstance,
    a_txn: *mut otPlatDnsUpstreamQuery,
    a_query: *const otMessage,
) {
    Resolver::on_start_dns_upstream_query(
        &unsafe { PlatformBacking::as_ref() }.resolver,
        unsafe { PlatformBacking::as_ref() }.netif_index_backbone,
        // SAFETY: `instance` must be a pointer to a valid `otInstance`,
        //         which is guaranteed by the caller.
        unsafe { ot::Instance::ref_from_ot_ptr(a_instance) }.unwrap(),
        // SAFETY: no dereference is happening in fuchsia platform side
        unsafe { ot::PlatDnsUpstreamQuery::mut_from_ot_mut_ptr(a_txn) }.unwrap(),
        // SAFETY: caller ensures the dns query is valid
        unsafe { ot::Message::ref_from_ot_ptr(a_query as *mut otMessage) }.unwrap(),
    )
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatDnsIsUpstreamQueryAvailable(a_instance: *mut otInstance) -> bool {
    // The instance parameter is part of the function signature but unused in this implementation.
    // We still get a reference to it to match the pattern of other platform functions.
    let _ = unsafe { ot::Instance::ref_from_ot_ptr(a_instance) };
    unsafe { PlatformBacking::as_ref() }.resolver.is_upstream_query_available()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn otPlatDnsCancelUpstreamQuery(
    a_instance: *mut otInstance,
    a_txn: *mut otPlatDnsUpstreamQuery,
) {
    Resolver::on_cancel_dns_upstream_query(
        &unsafe { PlatformBacking::as_ref() }.resolver,
        // SAFETY: `instance` must be a pointer to a valid `otInstance`,
        //         which is guaranteed by the caller.
        unsafe { ot::Instance::ref_from_ot_ptr(a_instance) }.unwrap(),
        // SAFETY: no dereference is happening in fuchsia platform side
        unsafe { ot::PlatDnsUpstreamQuery::mut_from_ot_mut_ptr(a_txn) }.unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use zerocopy::IntoBytes as _;

    #[test]
    fn test_normalize_socket_addr() {
        let ipv4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53);
        let ipv4_mapped = SocketAddr::V6(SocketAddrV6::new(
            Ipv4Addr::new(8, 8, 8, 8).to_ipv6_mapped(),
            53,
            123,
            4,
        ));
        assert_eq!(normalize_socket_addr(ipv4), ipv4);
        assert_eq!(normalize_socket_addr(ipv4_mapped), ipv4);

        // Global IPv6 ignores flowinfo and scope_id.
        let global_a = SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
            53,
            0,
            0,
        ));
        let global_b = SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
            53,
            99,
            7,
        ));
        assert_eq!(normalize_socket_addr(global_a), normalize_socket_addr(global_b));

        // Link-local IPv6 ignores flowinfo but preserves scope_id.
        let ll_iface2 =
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1), 53, 0, 2));
        let ll_iface2_flow = SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            53,
            42,
            2,
        ));
        let ll_iface3 =
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1), 53, 0, 3));
        assert_eq!(normalize_socket_addr(ll_iface2), normalize_socket_addr(ll_iface2_flow));
        assert_ne!(normalize_socket_addr(ll_iface2), normalize_socket_addr(ll_iface3));
    }

    fn make_dns_packet(txid: u16, is_response: bool, tail: &[u8]) -> Vec<u8> {
        let header = DnsHeader {
            id: U16::new(txid),
            flags: U16::new(if is_response { DNS_HEADER_FLAG_QR } else { 0 }),
            ..Default::default()
        };
        let mut pkt = header.as_bytes().to_vec();
        pkt.extend_from_slice(tail);
        pkt
    }

    #[test]
    fn test_check_dns_response_source_and_ipv4_mapped() {
        let txid = U16::new(0x1234);
        let valid_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53);
        let queried = HashSet::from([normalize_socket_addr(valid_v4)]);

        let wrong_ip = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), 53);
        let wrong_port = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 5353);
        let ipv4_mapped_valid =
            SocketAddr::V6(SocketAddrV6::new(Ipv4Addr::new(8, 8, 8, 8).to_ipv6_mapped(), 53, 0, 0));
        let legit = make_dns_packet(0x1234, true, b"legit");

        assert_eq!(
            check_dns_response(&legit, wrong_ip, &queried, txid),
            Err(DnsResponseDiscard::UnrecognizedSource)
        );
        assert_eq!(
            check_dns_response(&legit, wrong_port, &queried, txid),
            Err(DnsResponseDiscard::UnrecognizedSource)
        );
        assert_eq!(check_dns_response(&legit, valid_v4, &queried, txid), Ok(()));
        assert_eq!(check_dns_response(&legit, ipv4_mapped_valid, &queried, txid), Ok(()));
    }

    #[test]
    fn test_check_dns_response_invalid_dns_headers() {
        let txid = U16::new(0xabcd);
        let valid_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53);
        let queried = HashSet::from([normalize_socket_addr(valid_v4)]);

        assert_eq!(
            check_dns_response(&[], valid_v4, &queried, txid),
            Err(DnsResponseDiscard::InvalidHeader)
        );
        assert_eq!(
            check_dns_response(&[0xab, 0xcd, 0x80], valid_v4, &queried, txid),
            Err(DnsResponseDiscard::InvalidHeader)
        );
        assert_eq!(
            check_dns_response(
                &make_dns_packet(0xabcd, false, b"query-not-response"),
                valid_v4,
                &queried,
                txid,
            ),
            Err(DnsResponseDiscard::InvalidHeader)
        );
        assert_eq!(
            check_dns_response(
                &make_dns_packet(0xdead, true, b"wrong-txid"),
                valid_v4,
                &queried,
                txid,
            ),
            Err(DnsResponseDiscard::InvalidHeader)
        );
        assert_eq!(
            check_dns_response(&make_dns_packet(0xabcd, true, b"ok"), valid_v4, &queried, txid),
            Ok(())
        );
    }

    #[test]
    fn test_check_dns_response_checks_link_local_scope_id() {
        let txid = U16::new(0x5678);
        let valid_ll =
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1), 53, 0, 6));
        let queried = HashSet::from([normalize_socket_addr(valid_ll)]);

        let wrong_scope =
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1), 53, 0, 7));
        let valid_with_flow = SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            53,
            1234,
            6,
        ));
        let legit = make_dns_packet(0x5678, true, b"valid-ll");

        assert_eq!(
            check_dns_response(&legit, wrong_scope, &queried, txid),
            Err(DnsResponseDiscard::UnrecognizedSource)
        );
        assert_eq!(check_dns_response(&legit, valid_with_flow, &queried, txid), Ok(()));
    }

    #[test]
    fn test_dns_discard_counters_record() {
        let mut counters = DnsDiscardCounters::default();
        counters.record(DnsResponseDiscard::UnrecognizedSource);
        counters.record(DnsResponseDiscard::UnrecognizedSource);
        counters.record(DnsResponseDiscard::InvalidHeader);
        assert_eq!(counters.unrecognized_source, 2);
        assert_eq!(counters.invalid_header, 1);
    }
}
