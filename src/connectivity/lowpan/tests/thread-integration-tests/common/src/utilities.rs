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
use std::net::{Ipv6Addr, SocketAddrV6};
use std::pin::pin;

/// The IEEE 802.15.4 channel of the network formed in the tests.
pub const CHANNEL: u8 = 15;

/// How often tests poll a node's state that they can't watch, such as its telemetry.
pub const POLL_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_millis(20);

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
