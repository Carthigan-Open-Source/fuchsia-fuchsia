// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Helpers shared by suites of tests using the fixture.

use crate::Node;
use fidl_fuchsia_lowpan_device as flowpan_device;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use futures::future::Either;
use futures::{FutureExt as _, SinkExt as _, StreamExt as _, TryStreamExt as _};
use log::{info, warn};
use net_types::ip::Ipv6;
use netemul::RealmUdpSocket as _;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::num::NonZeroU16;
use std::pin::pin;

/// The IEEE 802.15.4 channel of the network formed in the tests.
pub const CHANNEL: u8 = 15;

/// How often tests poll a node's state that they can't watch, such as its telemetry.
pub const POLL_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(20);

/// Polls `check` every [`POLL_INTERVAL`] until it returns `Some(value)`.
pub async fn poll_until<T, F, Fut>(mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    loop {
        if let Some(value) = check().await {
            return value;
        }
        fasync::Timer::new(fasync::MonotonicInstant::after(POLL_INTERVAL)).await;
    }
}

/// How long [`RealmExt::ping_until_answered`] waits for a reply to a ping: well above a round trip
/// over the simulated medium, even on a loaded host.
const PING_TIMEOUT: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(2);

/// Parameters of the network formed in the tests.
pub fn provisioning_params() -> flowpan_device::ProvisioningParams {
    flowpan_device::ProvisioningParams {
        identity: flowpan_device::Identity {
            raw_name: Some(b"thread-it".to_vec()),
            net_type: Some(flowpan_device::NET_TYPE_THREAD_1_X.to_string()),
            channel: Some(CHANNEL.into()),
            panid: Some(0x1234),
            ..Default::default()
        },
        credential: Some(Box::new(flowpan_device::Credential::NetworkKey(
            (0..16).collect::<Vec<u8>>(),
        ))),
    }
}

/// Has `tbr` form the network and become its leader, then has `joiner` join it, and waits until
/// both are on one network.
pub async fn form_and_join(tbr: &Node<'_>, joiner: &Node<'_>) {
    let (tbr_name, joiner_name) = (tbr.name(), joiner.name());
    info!("forming network on {tbr_name:?}");
    tbr.form_network(&provisioning_params()).await;
    info!("waiting for {tbr_name:?} to become leader");
    tbr.wait_for_role(flowpan_device::Role::Leader).await;

    let dataset = tbr.active_dataset().await;
    info!("joining network on {joiner_name:?}");
    joiner.join_network(&dataset).await;
    // Normally the joiner attaches to the Thread Border Router as a child. On a loaded host the
    // attach may time out first: the joiner then forms a partition of its own, and the two
    // partitions later merge, with either node as leader. Either way the two nodes end up on one
    // network: one leader, one attached.
    let attached = |role: flowpan_device::Role| {
        matches!(role, flowpan_device::Role::EndDevice | flowpan_device::Role::Router)
    };
    let mut changes = futures::stream::select(
        tbr.role_changes().map(Either::Left),
        joiner.role_changes().map(Either::Right),
    );
    let (mut tbr_role, mut joiner_role) = (None, None);
    let mut last_roles = None;
    let mut joiner_partitioned = false;
    loop {
        match changes.next().await.expect("role streams are endless") {
            Either::Left(role) => tbr_role = Some(role),
            Either::Right(role) => joiner_role = Some(role),
        }
        let (Some(tbr_role), Some(joiner_role)) = (tbr_role, joiner_role) else { continue };
        if last_roles != Some((tbr_role, joiner_role)) {
            info!("{tbr_name:?} is {tbr_role:?}, {joiner_name:?} is {joiner_role:?}");
            last_roles = Some((tbr_role, joiner_role));
        }
        if joiner_role == flowpan_device::Role::Leader && !joiner_partitioned {
            joiner_partitioned = true;
            warn!(
                "{joiner_name:?} formed a partition of its own: its attach timed out, waiting for \
                the partitions to merge"
            );
        }
        match (tbr_role, joiner_role) {
            (flowpan_device::Role::Leader, other) | (other, flowpan_device::Role::Leader)
                if attached(other) =>
            {
                break;
            }
            _ => {}
        }
    }
}

/// What the tests do in the netstack of any realm of the network: a Thread node's or another's.
pub trait RealmExt {
    /// Pings `addr` from the realm's netstack until a ping is answered.
    ///
    /// Call it once the realm has a route and a source address for `addr`: a ping that cannot be
    /// sent panics. Sent pings may still go unanswered while OpenThread learns which node holds
    /// `addr` (e.g. a child registering its addresses with its parent), which no FIDL signal tells.
    /// Unanswered pings are followed by the next one, and if none is ever answered, the test times
    /// out. Once a ping is answered, the path to `addr` is up.
    fn ping_until_answered(&self, addr: Ipv6Addr) -> impl Future<Output = ()>;
}

impl RealmExt for netemul::TestRealm<'_> {
    async fn ping_until_answered(&self, addr: Ipv6Addr) {
        const BODY: &[u8] = b"thread-it";
        let from = self.name();
        let dst = SocketAddrV6::new(addr, 0, 0, 0);
        let socket = self
            .icmp_socket::<Ipv6>()
            .await
            .unwrap_or_else(|e| panic!("creating an ICMPv6 socket on {from:?}: {e:?}"));
        let (mut sink, replies) =
            ping::new_unicast_sink_and_stream::<Ipv6, _, { BODY.len() + ping::ICMP_HEADER_LEN }>(
                &socket, &dst, BODY,
            );
        let mut replies = pin!(replies);
        for seq in 1.. {
            sink.send(seq)
                .await
                .unwrap_or_else(|e| panic!("{from:?} sending echo request {seq} to {dst}: {e:?}"));
            // A reply to any ping sent so far answers: a late one to an earlier ping too. Timing
            // out loses no reply: the stream reads the socket only when polled.
            let reply = replies
                .try_next()
                .map(Some)
                .on_timeout(fasync::MonotonicInstant::after(PING_TIMEOUT), || None)
                .await;
            match reply {
                Some(Ok(Some(answered))) => {
                    assert!(
                        (1..=seq).contains(&answered),
                        "{from:?} got a reply to unsent ping {answered} (sent 1..={seq}) from {dst}"
                    );
                    info!("{from:?} pinged {addr} (seq {answered} answered, {seq} sent)");
                    return;
                }
                Some(Ok(None)) => panic!("{from:?} echo replies from {dst} ended"),
                Some(Err(e)) => panic!("{from:?} receiving an echo reply from {dst}: {e:?}"),
                None => info!("{from:?} ping {addr} (seq {seq}): no reply after {PING_TIMEOUT:?}"),
            }
        }
    }
}

/// Where one end of a [`send_and_receive_udp`] exchange binds its socket: the realm's netstack and
/// a non-link-local IPv6 address assigned in it.
#[derive(Clone, Copy, Debug)]
pub struct UdpEndpointSpec<'a> {
    pub realm: &'a netemul::TestRealm<'a>,
    pub addr: Ipv6Addr,
}

/// Sends `payload` in one UDP datagram from `src` to port `port` of `dst`, waits for it to arrive,
/// and checks that it arrived intact and from `src.addr`.
///
/// Call it once the path from `src` to `dst` is up, e.g. after [`RealmExt::ping_until_answered`]
/// between them: nothing loses datagrams then, so the datagram is never sent again, and if it is
/// lost, the test times out. A datagram that cannot be sent panics. `port` must not be one
/// OpenThread uses itself, e.g. MLE's or TMF's: OpenThread does not pass datagrams to them to the
/// netstack.
///
/// # Panics
///
/// `src.addr` and `dst.addr` must already be assigned in their netstacks, e.g. as returned by
/// [`crate::wait_for_ipv6_address`], and must not be link-local; binding to them panics otherwise.
pub async fn send_and_receive_udp(
    src: UdpEndpointSpec<'_>,
    dst: UdpEndpointSpec<'_>,
    port: NonZeroU16,
    payload: &[u8],
) {
    let port = port.get();
    // Link-local addresses would need a scope.
    assert!(!src.addr.is_unicast_link_local(), "src {} must not be link-local", src.addr);
    assert!(!dst.addr.is_unicast_link_local(), "dst {} must not be link-local", dst.addr);
    let (from, to) = (src.realm.name(), dst.realm.name());
    let receiver = fasync::net::UdpSocket::bind_in_realm(
        dst.realm,
        SocketAddrV6::new(dst.addr, port, 0, 0).into(),
    )
    .await
    .unwrap_or_else(|e| panic!("binding to [{}]:{port} on {to:?}: {e:?}", dst.addr));
    let dst_addr =
        receiver.local_addr().unwrap_or_else(|e| panic!("local address on {to:?}: {e:?}"));
    let sender = fasync::net::UdpSocket::bind_in_realm(
        src.realm,
        SocketAddrV6::new(src.addr, 0, 0, 0).into(),
    )
    .await
    .unwrap_or_else(|e| panic!("binding to {} on {from:?}: {e:?}", src.addr));
    let src_addr =
        sender.local_addr().unwrap_or_else(|e| panic!("local address on {from:?}: {e:?}"));
    info!("{from:?} sending a datagram from {src_addr} to {dst_addr} on {to:?}");
    let sent = sender
        .send_to(payload, dst_addr)
        .await
        .unwrap_or_else(|e| panic!("{from:?} sending to {dst_addr}: {e:?}"));
    assert_eq!(sent, payload.len(), "{from:?} short UDP write to {dst_addr}");
    // One byte more than expected, to notice a longer datagram.
    let mut buf = vec![0; payload.len() + 1];
    let (len, received_from) = receiver
        .recv_from(&mut buf)
        .await
        .unwrap_or_else(|e| panic!("receiving on {dst_addr} on {to:?}: {e:?}"));
    assert_eq!(received_from, src_addr, "datagram to {dst_addr} on {to:?}");
    assert_eq!(&buf[..len], payload, "datagram from {src_addr} to {dst_addr} on {to:?}");
    info!("{to:?} received the datagram from {src_addr} on {dst_addr}");
}

#[cfg(test)]
mod tests {
    use super::{RealmExt as _, UdpEndpointSpec, send_and_receive_udp};
    use crate::WLAN_NETWORK_NAME;
    use crate::realm::{RouteKind, WLAN_INTERFACE_NAME, wait_for_ipv6_route};
    use crate::wifi_node::WifiNode;
    use crate::wlan_router::{WLAN_ROUTER_PREFIX, WlanRouter, WlanRouterOptions};
    use fidl_fuchsia_netemul as fnetemul;
    use fuchsia_async as fasync;
    use net_declare::std_ip_v6;
    use std::net::Ipv6Addr;
    use std::num::NonZeroU16;
    use test_case::test_case;

    const TEST_PORT: NonZeroU16 = NonZeroU16::new(12345).unwrap();

    /// A datagram sent from one Wi-Fi node's routable address reaches another's.
    #[fuchsia::test]
    async fn send_and_receive_udp_exchanges_datagram_between_realms() {
        let sandbox = netemul::TestSandbox::new().expect("create sandbox");
        let wlan =
            sandbox.create_network(WLAN_NETWORK_NAME).await.expect("creating the WLAN network");
        let _router = WlanRouter::new(&sandbox, &wlan, WlanRouterOptions { ipv4_enabled: false })
            .await
            .expect("creating the WLAN router");
        let wifi_1 = WifiNode::new(&sandbox, &wlan, "wifi-1").await.expect("creating Wi-Fi node 1");
        let wifi_2 = WifiNode::new(&sandbox, &wlan, "wifi-2").await.expect("creating Wi-Fi node 2");

        let addr_1 = wifi_1.wait_for_routable_address().await;
        let addr_2 = wifi_2.wait_for_routable_address().await;
        wait_for_ipv6_route(
            wifi_1.realm(),
            WLAN_INTERFACE_NAME,
            WLAN_ROUTER_PREFIX,
            RouteKind::OnLink,
        )
        .await;
        wifi_1.realm().ping_until_answered(addr_2).await;

        send_and_receive_udp(
            UdpEndpointSpec { realm: wifi_1.realm(), addr: addr_1 },
            UdpEndpointSpec { realm: wifi_2.realm(), addr: addr_2 },
            TEST_PORT,
            b"hello",
        )
        .await;
    }

    /// A link-local source or destination address panics before anything is sent.
    // Not `#[fuchsia::test]`: its panic hook logs the expected panic at ERROR, which fails the test
    // under the package's default maximum log severity. Hence the hand-run executor.
    #[test_case(std_ip_v6!("fe80::1"), std_ip_v6!("2001:db8::2") ; "link_local_src")]
    #[test_case(std_ip_v6!("2001:db8::1"), std_ip_v6!("fe80::2") ; "link_local_dst")]
    #[should_panic(expected = "must not be link-local")]
    fn send_and_receive_udp_rejects_link_local(src: Ipv6Addr, dst: Ipv6Addr) {
        fasync::TestExecutor::new().run_singlethreaded(async {
            let sandbox = netemul::TestSandbox::new().expect("create sandbox");
            let realm = sandbox
                .create_realm("dummy", std::iter::empty::<fnetemul::ChildDef>())
                .expect("create realm");
            send_and_receive_udp(
                UdpEndpointSpec { realm: &realm, addr: src },
                UdpEndpointSpec { realm: &realm, addr: dst },
                TEST_PORT,
                b"hello",
            )
            .await;
        });
    }
}
