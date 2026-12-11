// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Property tests for the GRO → GSO round trip.
//!
//! GRO (device layer) coalesces received TCP segments into frames that exceed
//! the MTU, and GSO (IP layer) splits them back up on egress using the
//! [`netstack3_base::GsoInfo`] GRO attached. The property under test is that any sequence of
//! TCP-over-IP packets fed through GRO and then GSO comes out byte-for-byte
//! identical, in order, within each GRO flow. GRO may legitimately reorder
//! packets *across* GRO flows, so the comparison is per GRO flow.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use alloc::{format, vec};
use core::num::NonZeroU16;

use ip_test_macro::ip_test;
use net_declare::{net_ip_v4, net_ip_v6};
use net_types::ip::{IpVersion, Ipv4Addr, Ipv6Addr};
use netstack3_base::{ChecksumRxOffloading, Ipv4IdMode, NetworkSerializationContext};
use netstack3_device::testutil::GRO_MAX_ACTIVE_FLOWS;
use netstack3_device::{
    BufferSlice, GroBufferDestination, GroBufferStorage, GroCounters, GroFrameType, GroInputItem,
    GroTransportProtocolConfig, MaybeContiguousBuffer,
};
use netstack3_ip::GsoIpExt;
use netstack3_ip::testutil::segment_packet_bytes;
use packet::{Buf, EitherSerializer, NestableSerializer, ParsablePacket as _, Serializer};
use packet_formats::ip::{DscpAndEcn, FragmentOffset, IpProto};
use packet_formats::ipv4::options::Ipv4Option;
use packet_formats::ipv4::{
    HDR_PREFIX_LEN as IPV4_HDR_LEN, Ipv4Packet, Ipv4PacketBuilder, Ipv4PacketBuilderWithOptions,
};
use packet_formats::ipv6::ext_hdrs::{
    ExtensionHeaderOptionAction, HopByHopOption, HopByHopOptionData,
};
use packet_formats::ipv6::{
    IPV6_FIXED_HDR_LEN, Ipv6Header as _, Ipv6Packet, Ipv6PacketBuilder,
    Ipv6PacketBuilderWithFragmentHeader, Ipv6PacketBuilderWithHbhOptions,
};
use packet_formats::tcp::options::{TcpOptionsBuilder, TcpSackBlock, TimestampOption};
use packet_formats::tcp::{
    MAX_HDR_LEN as MAX_TCP_HDR_LEN, TcpSegmentBuilder, TcpSegmentBuilderWithOptions,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError};
use proptest_support::failed_seeds_no_std;

/// A pure IP GRO target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PureIpTarget(IpVersion);

impl GroBufferDestination for PureIpTarget {
    fn frame_type(&self) -> GroFrameType {
        let Self(version) = self;
        GroFrameType::PureIp(*version)
    }
}

/// An input buffer that is optionally presented to GRO as non-contiguous so
/// that the linearization path is exercised too.
#[derive(Debug)]
struct TestBuffer {
    bytes: Vec<u8>,
    contiguous: bool,
}

impl MaybeContiguousBuffer for TestBuffer {
    fn linearized<'a, 'b>(
        &'a mut self,
        storage: Option<&'b mut Vec<u8>>,
    ) -> Option<BufferSlice<'a, 'b>> {
        if self.contiguous {
            Some(BufferSlice::Contiguous(&mut self.bytes[..]))
        } else {
            let storage = storage?;
            storage.clear();
            storage.extend_from_slice(&self.bytes);
            Some(BufferSlice::Linearized(&mut storage[..]))
        }
    }

    fn as_contiguous(&self) -> Option<&[u8]> {
        self.contiguous.then_some(&self.bytes[..])
    }
}

/// IPv6 extension header chain attached to a generated packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtHdrs {
    None,
    /// A Hop-by-Hop Options header, in two variants (`false` / `true`) with
    /// identical header type and length.
    HopByHop(bool),
    /// A Hop-by-Hop Options header followed by an atomic Fragment header. GRO
    /// must not coalesce packets with this chain.
    HopByHopWithFragment,
}

impl ExtHdrs {
    /// Returns the total byte length of the serialized extension headers.
    const fn serialized_len(self) -> usize {
        const IPV6_HBH_ROUTER_ALERT_LEN: usize = 8;
        const IPV6_FRAGMENT_HDR_LEN: usize = 8;
        match self {
            ExtHdrs::None => 0,
            ExtHdrs::HopByHop(_) => IPV6_HBH_ROUTER_ALERT_LEN,
            ExtHdrs::HopByHopWithFragment => IPV6_HBH_ROUTER_ALERT_LEN + IPV6_FRAGMENT_HDR_LEN,
        }
    }

    /// Wraps `inner` in `ip` along with these extension headers.
    fn wrap_in<S: NestableSerializer + Serializer<NetworkSerializationContext>>(
        self,
        ip: Ipv6PacketBuilder,
        inner: S,
    ) -> impl Serializer<NetworkSerializationContext, Buffer = S::Buffer> {
        let hbh_option = |variant: bool| HopByHopOption {
            action: ExtensionHeaderOptionAction::SkipAndContinue,
            mutable: false,
            data: HopByHopOptionData::RouterAlert { data: u16::from(variant) },
        };
        match self {
            ExtHdrs::None => EitherSerializer::A(inner.wrap_in(ip)),
            ExtHdrs::HopByHop(variant) => {
                let ip = Ipv6PacketBuilderWithHbhOptions::new(ip, [hbh_option(variant)])
                    .expect("create IPv6 HBH options builder");
                EitherSerializer::B(EitherSerializer::A(inner.wrap_in(ip)))
            }
            ExtHdrs::HopByHopWithFragment => {
                let ip = Ipv6PacketBuilderWithHbhOptions::new(ip, [hbh_option(false)])
                    .expect("create IPv6 HBH options builder");
                let ip =
                    Ipv6PacketBuilderWithFragmentHeader::new(ip, FragmentOffset::ZERO, false, 0);
                EitherSerializer::B(EitherSerializer::B(inner.wrap_in(ip)))
            }
        }
    }
}

/// The per-flow header fields that segments of a flow share by default.
///
/// Aside from [`IpFlowSpec::V6`]'s `flowlabel` and extension headers (which,
/// together with the connection tuple, form GRO's flow identity), these are
/// merge-condition baselines: differing on one prevents merging and flushes the
/// active flow while preserving order, whereas differing on a flow-identity
/// field starts a separate GRO flow that may be reordered.
#[derive(Clone, Debug)]
struct FlowSpec {
    /// The payload length GRO will adopt as `gso_size` for this flow.
    gso_size: NonZeroU16,
    ttl: u8,
    dscp_and_ecn: DscpAndEcn,
    ip: IpFlowSpec,
    tcp: TcpFlowSpec,
}

/// The IP version-specific header fields of a [`FlowSpec`].
#[derive(Clone, Copy, Debug)]
enum IpFlowSpec {
    V4 {
        df: bool,
        id_start: u16,
        id_mode: Ipv4IdMode,
    },
    V6 {
        /// Part of GRO's flow identity.
        flowlabel: u32,
        /// The extension headers the flow's segments carry (part of GRO's flow
        /// identity).
        ext_hdrs: ExtHdrs,
    },
}

/// The TCP header fields of a [`FlowSpec`].
#[derive(Clone, Debug)]
struct TcpFlowSpec {
    seq_start: u32,
    ack: u32,
    win: u16,
    /// TSval for a timestamp option, if the flow carries one.
    timestamp: Option<u32>,
    sack: bool,
}

/// The payload length of a segment relative to its flow's `gso_size`.
#[derive(Clone, Copy, Debug)]
enum PayloadLen {
    /// Exactly `gso_size`: mergeable and keeps the flow open.
    Full,
    /// `1..gso_size`: mergeable and terminates the flow. Same as `Full` when
    /// `gso_size` is 1.
    Short(u16),
    /// A pure ACK: never merged.
    Empty,
    /// More than `gso_size`: can't be merged into an open flow.
    Oversized(u16),
}

/// One segment of a batch, described relative to its flow's baseline.
#[derive(Clone, Debug)]
struct SegmentSpec {
    flow: usize,
    payload_len: PayloadLen,
    tcp_flags: TcpFlags,
    perturbations: Perturbations,
    /// Whether GRO is handed the buffer as contiguous; otherwise it has to
    /// linearize it. Doesn't affect merging.
    contiguous: bool,
}

/// The TCP flags of a [`SegmentSpec`].
#[derive(Clone, Copy, Debug)]
struct TcpFlags {
    psh: bool,
    fin: bool,
    /// Representative non-coalescable flag (`SYN`, `RST`, and `URG` are treated
    /// identically by GRO).
    urg: bool,
}

/// Deviations of a [`SegmentSpec`] from its flow's baseline.
///
/// Most fields break one of GRO's merge conditions without changing the flow's
/// identity, so that both "merge" and "flush" paths are explored. `ext_hdr` and
/// `ipv4_options` may move the segment out of the flow's active GRO slot
/// (either to another flow or to immediate pass-through).
#[derive(Clone, Copy, Debug)]
struct Perturbations {
    /// Increment the TCP ACK number by 1, breaking merging while staying in the
    /// same GRO flow.
    bump_ack: bool,
    /// Increment the IP TTL / Hop Limit by 1, breaking merging while staying in
    /// the same GRO flow.
    bump_ttl: bool,
    /// Increment the TCP Timestamp option's TSval by 1 (when present), breaking
    /// merging while staying in the same GRO flow.
    bump_timestamp: bool,
    /// Advance the TCP sequence number by 1 byte before serializing, creating a
    /// sequence gap that prevents merging into an open GRO segment.
    seq_gap: bool,
    /// IPv4 only: advance the IPv4 ID out of sequence so it breaks merging for
    /// both [`Ipv4IdMode::Fixed`] and [`Ipv4IdMode::Incrementing`].
    id_gap: bool,
    /// IPv4 only: attach a Router Alert option, making the packet ineligible
    /// for GRO.
    ipv4_options: bool,
    /// IPv6 only: override the flow's `ext_hdrs`, moving the packet to a
    /// different GRO flow (or making it ineligible for GRO if it includes a
    /// Fragment header).
    ext_hdr: Option<ExtHdrs>,
}

/// A generated input sequence for [`gro_then_gso_is_identity`].
#[derive(Clone, Debug)]
struct Scenario {
    /// Distinct connections/flows referenced by index from [`SegmentSpec::flow`].
    flows: Vec<FlowSpec>,
    /// Receive batches passed sequentially to [`GroBufferStorage::coalesce`].
    /// Each batch can interleave segments from any flow in `flows`.
    batches: Vec<Vec<SegmentSpec>>,
}

/// Generates an IPv6 extension header chain: none half of the time, otherwise
/// either a Hop-by-Hop Options header or one followed by a Fragment header.
fn ext_hdrs() -> impl Strategy<Value = ExtHdrs> {
    prop_oneof![
        3 => Just(ExtHdrs::None),
        2 => any::<bool>().prop_map(ExtHdrs::HopByHop),
        1 => Just(ExtHdrs::HopByHopWithFragment),
    ]
}

prop_compose! {
    fn flow_spec(ip_version: IpVersion)(
        gso_size in prop_oneof![
            // Typical segment sizes.
            8 => 1u16..=1500,
            // Jumbo-ish sizes, so a handful of segments reach GRO's maximum
            // frame length.
            2 => 1500u16..=9000,
        ],
        ttl in any::<u8>(),
        (dscp, ecn) in (0u8..=63, 0u8..=3),
        ip in ip_flow_spec(ip_version),
        tcp in tcp_flow_spec(),
    ) -> FlowSpec {
        FlowSpec {
            gso_size: NonZeroU16::new(gso_size).unwrap(),
            ttl,
            dscp_and_ecn: DscpAndEcn::new(dscp, ecn),
            ip,
            tcp,
        }
    }
}

fn ip_flow_spec(ip_version: IpVersion) -> BoxedStrategy<IpFlowSpec> {
    match ip_version {
        IpVersion::V4 => ipv4_flow_spec().boxed(),
        IpVersion::V6 => ipv6_flow_spec().boxed(),
    }
}

prop_compose! {
    fn ipv4_flow_spec()(
        df in any::<bool>(),
        id_start in any::<u16>(),
        id_mode in prop_oneof![Just(Ipv4IdMode::Incrementing), Just(Ipv4IdMode::Fixed)],
    ) -> IpFlowSpec {
        IpFlowSpec::V4 { df, id_start, id_mode }
    }
}

prop_compose! {
    fn ipv6_flow_spec()(
        flowlabel in 0u32..(1 << 20),
        ext_hdrs in ext_hdrs(),
    ) -> IpFlowSpec {
        IpFlowSpec::V6 { flowlabel, ext_hdrs }
    }
}

prop_compose! {
    fn tcp_flow_spec()(
        seq_start in any::<u32>(),
        ack in any::<u32>(),
        win in any::<u16>(),
        timestamp in proptest::option::of(any::<u32>()),
        sack in any::<bool>(),
    ) -> TcpFlowSpec {
        TcpFlowSpec { seq_start, ack, win, timestamp, sack }
    }
}

/// How segments in a batch are distributed across flows.
#[derive(Clone, Copy, Debug)]
enum FlowDistribution {
    /// Biased towards the first flow so that long runs of mergeable segments
    /// are common; the remaining flows exercise interleaving.
    HotFlow,
    /// Spread uniformly across all flows so that, with enough flows, GRO's
    /// flow cache fills up and flows get evicted.
    Uniform,
}

/// Generates a segment belonging to one of `num_flows` flows.
fn segment_spec(
    num_flows: usize,
    flow_distribution: FlowDistribution,
) -> impl Strategy<Value = SegmentSpec> {
    let flow = match flow_distribution {
        FlowDistribution::HotFlow => prop_oneof![3 => Just(0usize), 1 => 0..num_flows].boxed(),
        FlowDistribution::Uniform => (0..num_flows).boxed(),
    };
    let payload_len = prop_oneof![
        20 => Just(PayloadLen::Full),
        2 => any::<u16>().prop_map(PayloadLen::Short),
        1 => Just(PayloadLen::Empty),
        1 => any::<u16>().prop_map(PayloadLen::Oversized),
    ];
    (flow, payload_len, tcp_flags(), perturbations(), any::<bool>()).prop_map(
        |(flow, payload_len, tcp_flags, perturbations, contiguous)| SegmentSpec {
            flow,
            payload_len,
            tcp_flags,
            perturbations,
            contiguous,
        },
    )
}

/// Probability of each individually rare perturbation; they are rare so that
/// most segments actually merge.
const RARE: f64 = 0.02;

fn rare() -> impl Strategy<Value = bool> {
    prop::bool::weighted(RARE)
}

prop_compose! {
    fn tcp_flags()(
        // PSH is common on real traffic; the rest are rare.
        psh in prop::bool::weighted(0.1),
        fin in rare(),
        urg in rare(),
    ) -> TcpFlags {
        TcpFlags { psh, fin, urg }
    }
}

prop_compose! {
    fn perturbations()(
        bump_ack in rare(),
        bump_ttl in rare(),
        bump_timestamp in rare(),
        seq_gap in rare(),
        id_gap in rare(),
        ipv4_options in rare(),
        perturb_ext_hdr in rare(),
        alt_ext_hdr in ext_hdrs(),
    ) -> Perturbations {
        Perturbations {
            bump_ack,
            bump_ttl,
            bump_timestamp,
            seq_gap,
            id_gap,
            ipv4_options,
            ext_hdr: perturb_ext_hdr.then_some(alt_ext_hdr),
        }
    }
}

/// More than GRO's flow cache holds, so that interleaving enough flows within
/// a batch forces GRO to evict active flows.
const MAX_FLOWS: usize = GRO_MAX_ACTIVE_FLOWS + 4;
/// A batch is the set of frames received from the device at once, which GRO
/// processes in a single [`GroBufferStorage::coalesce`] call. GRO's storage is
/// reused across batches.
const MAX_BATCHES: usize = 3;
/// Large enough that a batch spread uniformly across more flows than GRO's
/// flow cache holds typically has enough flows active at once to evict.
const MAX_SEGMENTS_PER_BATCH: usize = 64;

fn scenario(ip_version: IpVersion) -> impl Strategy<Value = Scenario> {
    prop_oneof![Just(FlowDistribution::HotFlow), Just(FlowDistribution::Uniform)]
        .prop_flat_map(move |flow_distribution| {
            // `FlowDistribution::Uniform` exists to fill GRO's flow cache,
            // which needs at least as many flows as the cache holds; with
            // more, it evicts.
            let num_flows = match flow_distribution {
                FlowDistribution::HotFlow => 1..=MAX_FLOWS,
                FlowDistribution::Uniform => GRO_MAX_ACTIVE_FLOWS..=MAX_FLOWS,
            };
            (Just(flow_distribution), prop::collection::vec(flow_spec(ip_version), num_flows))
        })
        .prop_flat_map(|(flow_distribution, flows)| {
            let batches = prop::collection::vec(
                prop::collection::vec(
                    segment_spec(flows.len(), flow_distribution),
                    1..=MAX_SEGMENTS_PER_BATCH,
                ),
                1..=MAX_BATCHES,
            );
            (Just(flows), batches)
        })
        .prop_map(|(flows, batches)| Scenario { flows, batches })
}

/// Per-flow state that advances as the flow's segments are built.
struct FlowCursor {
    seq: u32,
    id: u16,
}

const SRC_IP_V4: Ipv4Addr = net_ip_v4!("192.168.0.1");
const DST_IP_V4: Ipv4Addr = net_ip_v4!("192.168.0.2");
const SRC_IP_V6: Ipv6Addr = net_ip_v6!("2001:db8::1");
const DST_IP_V6: Ipv6Addr = net_ip_v6!("2001:db8::2");
const DST_PORT: NonZeroU16 = NonZeroU16::new(80).unwrap();
/// Flow `i` uses source port `FIRST_SRC_PORT + i`; this is what identifies a
/// flow in GRO's output.
const FIRST_SRC_PORT: u16 = 10_000;

/// Serializes `segment` as a TCP-over-IP packet and advances `cursor`.
fn build_packet(flow: &FlowSpec, cursor: &mut FlowCursor, segment: &SegmentSpec) -> Vec<u8> {
    let FlowSpec { gso_size, ttl, dscp_and_ecn, ip: ip_spec, tcp } = flow;
    let TcpFlowSpec { seq_start: _, ack, win, timestamp, sack } = tcp;
    let SegmentSpec { flow: flow_index, payload_len, tcp_flags, perturbations, contiguous: _ } =
        segment;
    let TcpFlags { psh, fin, urg } = *tcp_flags;
    let Perturbations {
        bump_ack,
        bump_ttl,
        bump_timestamp,
        seq_gap,
        id_gap,
        ipv4_options,
        ext_hdr: ext_hdr_override,
    } = perturbations;

    let ip_spec = match *ip_spec {
        v4 @ IpFlowSpec::V4 { .. } => v4,
        IpFlowSpec::V6 { flowlabel, ext_hdrs } => {
            IpFlowSpec::V6 { flowlabel, ext_hdrs: ext_hdr_override.unwrap_or(ext_hdrs) }
        }
    };
    let gso_size = gso_size.get();
    let payload_len = match *payload_len {
        PayloadLen::Full => gso_size,
        // `1..gso_size` is empty when `gso_size == 1`; fall back to `Full`.
        PayloadLen::Short(n) => {
            if gso_size > 1 {
                1 + n % (gso_size - 1)
            } else {
                gso_size
            }
        }
        PayloadLen::Empty => 0,
        PayloadLen::Oversized(n) => {
            // Bounds oversized payloads so that the IP length field (IPv4
            // total length, which includes the IPv4 header, or IPv6 payload
            // length, which includes extension headers) fits in `u16` even
            // with a maximal TCP header.
            const IPV4_ROUTER_ALERT_LEN: usize = 4;
            let non_payload_len = match ip_spec {
                IpFlowSpec::V4 { .. } => {
                    IPV4_HDR_LEN
                        + if *ipv4_options { IPV4_ROUTER_ALERT_LEN } else { 0 }
                        + MAX_TCP_HDR_LEN
                }
                IpFlowSpec::V6 { ext_hdrs, .. } => ext_hdrs.serialized_len() + MAX_TCP_HDR_LEN,
            };
            let max_payload_len = u16::try_from(usize::from(u16::MAX) - non_payload_len).unwrap();
            gso_size.saturating_add(n).saturating_add(1).min(max_payload_len)
        }
    };

    if *seq_gap {
        cursor.seq = cursor.seq.wrapping_add(1);
    }
    if *id_gap {
        // Must advance by at least 2 so an `Ipv4IdMode::Fixed` flow doesn't
        // mistake the second segment for `Ipv4IdMode::Incrementing`.
        cursor.id = cursor.id.wrapping_add(7);
    }
    let seq = cursor.seq;
    let id = cursor.id;
    cursor.seq = cursor.seq.wrapping_add(u32::from(payload_len));
    cursor.id = match ip_spec {
        IpFlowSpec::V4 { id_mode: Ipv4IdMode::Incrementing, .. } => cursor.id.wrapping_add(1),
        IpFlowSpec::V4 { id_mode: Ipv4IdMode::Fixed, .. } | IpFlowSpec::V6 { .. } => cursor.id,
    };

    // The payload content only needs to make misplaced bytes detectable.
    let mut payload: Vec<u8> = (0..payload_len)
        .map(|i| (seq.wrapping_add(u32::from(i)) as u8) ^ (*flow_index as u8))
        .collect();

    let src_port = NonZeroU16::new(FIRST_SRC_PORT + u16::try_from(*flow_index).unwrap()).unwrap();
    let ack = ack.wrapping_add(u32::from(*bump_ack));
    let win = *win;
    let ttl = ttl.wrapping_add(u8::from(*bump_ttl));
    let dscp_and_ecn = *dscp_and_ecn;
    let timestamp = timestamp.map(|ts_val| {
        TimestampOption::new(ts_val.wrapping_add(u32::from(*bump_timestamp)), ts_val)
    });
    // Option bytes must be identical across a flow's segments to merge.
    let sack_blocks = [TcpSackBlock::new(ack.wrapping_add(10), ack.wrapping_add(20))];
    let options = TcpOptionsBuilder {
        timestamp,
        sack_blocks: sack.then_some(&sack_blocks[..]),
        ..Default::default()
    };
    macro_rules! serialize {
        ($src_ip:expr, $dst_ip:expr, $s:ident => $wrap:expr) => {{
            let mut tcp =
                TcpSegmentBuilder::new($src_ip, $dst_ip, src_port, DST_PORT, seq, Some(ack), win);
            tcp.psh(psh);
            tcp.fin(fin);
            tcp.urg(urg);
            let tcp = TcpSegmentBuilderWithOptions::new(tcp, options).expect("options fit");
            let $s = Buf::new(&mut payload[..], ..).wrap_in(tcp);
            $wrap
                .serialize_vec_outer(&mut NetworkSerializationContext::default())
                .map_err(|(err, _serializer)| err)
                .expect("serialize packet")
                .unwrap_b()
                .into_inner()
        }};
    }

    match ip_spec {
        IpFlowSpec::V4 { df, id_start: _, id_mode: _ } => {
            let mut ip = Ipv4PacketBuilder::new(SRC_IP_V4, DST_IP_V4, ttl, IpProto::Tcp.into());
            ip.dscp_and_ecn(dscp_and_ecn);
            ip.df_flag(df);
            ip.id(id);
            if *ipv4_options {
                let ip =
                    Ipv4PacketBuilderWithOptions::new(ip, [Ipv4Option::RouterAlert { data: 0 }])
                        .expect("create IPv4 options builder");
                serialize!(SRC_IP_V4, DST_IP_V4, s => s.wrap_in(ip))
            } else {
                serialize!(SRC_IP_V4, DST_IP_V4, s => s.wrap_in(ip))
            }
        }
        IpFlowSpec::V6 { flowlabel, ext_hdrs } => {
            let mut ip = Ipv6PacketBuilder::new(SRC_IP_V6, DST_IP_V6, ttl, IpProto::Tcp.into());
            ip.dscp_and_ecn(dscp_and_ecn);
            ip.flowlabel(flowlabel);
            serialize!(SRC_IP_V6, DST_IP_V6, s => ext_hdrs.wrap_in(ip, s))
        }
    }
}

/// Identifies the GRO flow a packet belongs to, i.e. a sequence of packets
/// whose relative order GRO must preserve.
///
/// All of a flow's segments share the same header fields that make up GRO's
/// flow identity, except for IPv4 options and IPv6 extension headers, which
/// [`Perturbations::ipv4_options`] and [`Perturbations::ext_hdr`] may
/// change. GRO treats packets with different extension headers as separate
/// flows that it may reorder relative to each other, and passes ineligible
/// packets (carrying IPv4 options or an IPv6 Fragment header) straight through,
/// ahead of any packets of the same connection it's holding on to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GroFlowKey {
    /// The index of the flow (connection) in [`Scenario::flows`].
    flow: usize,
    /// IPv4 options or IPv6 Next Header + extension headers.
    ip_headers: Vec<u8>,
}

impl GroFlowKey {
    fn new(ip_version: IpVersion, packet: &[u8]) -> Self {
        let mut view = packet;
        let (ip_headers, tcp_offset) = match ip_version {
            IpVersion::V4 => {
                let ip = Ipv4Packet::parse(&mut view, ()).expect("valid IPv4 packet");
                let tcp_offset = ip.header_len();
                (packet[IPV4_HDR_LEN..tcp_offset].to_vec(), tcp_offset)
            }
            IpVersion::V6 => {
                let ip = Ipv6Packet::parse(&mut view, ()).expect("valid IPv6 packet");
                let tcp_offset = ip.header_len();
                let mut key = Vec::new();
                if tcp_offset > IPV6_FIXED_HDR_LEN {
                    key.push(ip.next_header());
                    key.extend_from_slice(&packet[IPV6_FIXED_HDR_LEN..tcp_offset]);
                }
                (key, tcp_offset)
            }
        };
        let src_port = u16::from_be_bytes([packet[tcp_offset], packet[tcp_offset + 1]]);
        Self { flow: usize::from(src_port - FIRST_SRC_PORT), ip_headers }
    }
}

#[ip_test(I)]
fn gro_then_gso_is_identity<I: GsoIpExt>() {
    proptest!(
        Config {
            // Add all failed seeds here.
            failure_persistence: failed_seeds_no_std!(),
            ..Config::default()
        },
        |(scenario in scenario(I::VERSION))| {
            let Scenario { flows, batches } = scenario;

            let mut cursors: Vec<_> = flows
                .iter()
                .map(|flow| FlowCursor {
                    seq: flow.tcp.seq_start,
                    id: match flow.ip {
                        IpFlowSpec::V4 { id_start, .. } => id_start,
                        IpFlowSpec::V6 { .. } => 0,
                    },
                })
                .collect();
            let counters = GroCounters::default();
            // Storage is reused across batches, as it is by the netdevice worker.
            let mut storage = GroBufferStorage::new();
            for (batch_idx, batch) in batches.iter().enumerate() {
                let mut expected: BTreeMap<GroFlowKey, Vec<Vec<u8>>> = BTreeMap::new();
                let mut actual: BTreeMap<GroFlowKey, Vec<Vec<u8>>> = BTreeMap::new();

                let items: Vec<_> = batch
                    .iter()
                    .map(|segment| {
                        let bytes =
                            build_packet(&flows[segment.flow], &mut cursors[segment.flow], segment);
                        expected
                            .entry(GroFlowKey::new(I::VERSION, &bytes))
                            .or_default()
                            .push(bytes.clone());
                        GroInputItem {
                            buffer: TestBuffer { bytes, contiguous: segment.contiguous },
                            target: PureIpTarget(I::VERSION),
                            checksum_offload: ChecksumRxOffloading::Offloaded(None),
                        }
                    })
                    .collect();

                let mut gro = storage.coalesce(
                    items.into_iter(),
                    // TODO(https://fxbug.dev/555942793): Run this test against UDP as well.
                    GroTransportProtocolConfig { tcp: true, udp: false },
                    &counters,
                );
                while let Some(mut item) = gro.next() {
                    let frame = item.buffers.slice_mut().to_vec();
                    let packets = match item.gso_info {
                        None => vec![frame],
                        Some(gso_info) => {
                            // Every frame GRO coalesces must be segmentable, or
                            // it would violate the MTU on egress.
                            let segments = match segment_packet_bytes::<I>(&frame, gso_info) {
                                Ok(segments) => segments,
                                Err(err) => {
                                    return Err(TestCaseError::fail(format!(
                                        "GSO failed with {err:?} on frame {frame:?}"
                                    )));
                                }
                            };
                            // GSO derives the segment count from `gso_size`
                            // alone, but consumers of `GsoInfo` rely on
                            // `gso_segs` (e.g. eBPF's `skb->gso_segs` and IPv4
                            // ID reservation), so the two must agree.
                            prop_assert_eq!(
                                segments.len(),
                                usize::from(gso_info.gso_segs.get()),
                                "gso_segs mismatch for {:?} on frame {:?}",
                                gso_info,
                                frame
                            );
                            segments
                        }
                    };
                    for packet in packets {
                        actual
                            .entry(GroFlowKey::new(I::VERSION, &packet))
                            .or_default()
                            .push(packet);
                    }
                }

                prop_assert_eq!(
                    expected.keys().collect::<Vec<_>>(),
                    actual.keys().collect::<Vec<_>>(),
                    "batch {} GRO flows differ",
                    batch_idx
                );
                for (flow, (expected, actual)) in expected.values().zip(actual.values()).enumerate()
                {
                    prop_assert_eq!(
                        expected.len(),
                        actual.len(),
                        "batch {} GRO flow {} packet count differs",
                        batch_idx,
                        flow
                    );
                    for (i, (expected, actual)) in expected.iter().zip(actual.iter()).enumerate() {
                        prop_assert_eq!(
                            expected,
                            actual,
                            "batch {} GRO flow {} packet {} differs",
                            batch_idx,
                            flow,
                            i
                        );
                    }
                }
            }
        }
    );
}
