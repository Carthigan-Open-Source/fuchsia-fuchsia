// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Constructs that support Generic Receive Offload (GRO) at the device layer.

use alloc::vec::Vec;
use core::num::{NonZeroU16, TryFromIntError};
use core::ops::Range;

use assert_matches::assert_matches;
use derivative::Derivative;
use net_types::ethernet::Mac;
use net_types::for_any_ip_version;
use net_types::ip::{Ip, IpAddress, IpVersion, IpVersionMarker, Ipv4, Ipv4Addr, Ipv6, Ipv6Addr};
use packet::ParsablePacket;
use packet_formats::ethernet::{EtherType, EthernetFrame, EthernetFrameLengthCheck};
use packet_formats::ip::{DscpAndEcn, IpExt, IpProto, Ipv4Proto, Ipv6Proto};
use packet_formats::ipv4::{Ipv4Header, Ipv4Packet, Ipv4PacketRaw};
use packet_formats::ipv6::ext_hdrs::Ipv6ExtensionHeader;
use packet_formats::ipv6::{IPV6_FIXED_HDR_LEN, Ipv6Header, Ipv6Packet, Ipv6PacketRaw};
use packet_formats::tcp::{MAX_OPTIONS_LEN, TcpParseArgs, TcpSegment, TcpSegmentRaw};
use packet_formats::udp::{UdpPacket, UdpPacketRaw, UdpParseArgs};
use static_assertions::const_assert;

use netstack3_base::{
    ChecksumRxOffloading, Counter, GsoInfo, Inspectable, Inspector, InspectorExt as _, Ipv4IdMode,
    MAX_GSO_PAYLOAD_LEN, NetworkParsingContext,
};

/// The maximum length of a coalesced frame.
///
/// Chosen so that the lengths derived from a coalesced frame (IPv4 total
/// length, IPv6 payload length, and the transport packet length that's part of
/// the IP pseudo-header used in transport-layer checksum calculation) always
/// fit in 16 bits (the size allotted for each of these values, with the
/// exception of the transport length in the IPv6 pseudo-header which is 32
/// bits). This is a conservative bound: the frame length also includes the
/// link-layer and IP headers, so each of those lengths is strictly smaller than
/// the frame length.
///
/// Must not exceed [`MAX_GSO_PAYLOAD_LEN`], so that every coalesced frame can
/// be segmented by GSO on egress. Because the frame length includes headers,
/// the coalesced transport payload is strictly smaller than the frame.
const MAX_GRO_FRAME_LEN: u16 = u16::MAX;
// Compared as `usize` because clippy rejects `<=` against `u16::MAX` as always
// true.
const_assert!(MAX_GRO_FRAME_LEN as usize <= MAX_GSO_PAYLOAD_LEN as usize);

/// Returns the number of bytes that can still be coalesced into a frame whose
/// current length is `frame_len`.
fn gro_headroom(frame_len: usize) -> usize {
    usize::from(MAX_GRO_FRAME_LEN).saturating_sub(frame_len)
}

/// A slice view of a buffer, which is either a contiguous slice or linearized
/// into scratch storage.
#[derive(Debug)]
pub enum BufferSlice<'a, 'b> {
    /// A slice view directly into a contiguous buffer.
    Contiguous(&'a mut [u8]),
    /// A slice view into scratch storage after linearizing a non-contiguous
    /// buffer.
    Linearized(&'b mut [u8]),
}

impl BufferSlice<'_, '_> {
    /// Returns an immutable slice view of the buffer.
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Contiguous(s) => s,
            Self::Linearized(s) => s,
        }
    }

    /// Returns a mutable slice view of the buffer.
    pub fn as_slice_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Contiguous(s) => s,
            Self::Linearized(s) => s,
        }
    }
}

/// A buffer that may be backed by a contiguous memory slice.
pub trait MaybeContiguousBuffer {
    /// Obtains a slice view into the buffer, linearizing into `storage` if
    /// necessary, or returning `None` if linearization was required and
    /// `storage` was `None`.
    fn linearized<'a, 'b>(
        &'a mut self,
        storage: Option<&'b mut Vec<u8>>,
    ) -> Option<BufferSlice<'a, 'b>>;

    /// Obtains a slice into the buffer if it's contiguous.
    fn as_contiguous(&self) -> Option<&[u8]>;

    /// Obtains a mutable slice into the buffer without linearizing. Panics if
    /// called on a buffer that's not contiguous.
    fn unwrap_contiguous<'a>(&'a mut self) -> &'a mut [u8] {
        assert_matches!(
            self.linearized(None).expect("must be `Some` if contiguous"),
            BufferSlice::Contiguous(slice) => slice
        )
    }
}

/// Frame type for GRO packet parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroFrameType {
    /// Ethernet frame.
    Ethernet,
    /// Pure IP frame (IPv4 or IPv6).
    PureIp(IpVersion),
}

/// The destination for a buffer involved in GRO (e.g., a device ID). Buffers
/// with different destinations are not coalesced.
pub trait GroBufferDestination: Eq {
    /// Returns the frame type for this destination.
    fn frame_type(&self) -> GroFrameType;
}

/// Ethernet flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EthernetFlowId {
    src_mac: Mac,
    dst_mac: Mac,
    tag: Option<u32>,
}

/// Link layer flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkLayerFlowId {
    Ethernet(EthernetFlowId),
    PureIp,
}

/// Link-layer framing information used to derive GRO eligibility and flow ID.
enum LinkLayerFrame {
    Ethernet { flow_id: EthernetFlowId, ethertype: Option<EtherType> },
    PureIp(IpVersion),
}

impl LinkLayerFrame {
    fn parse<T: GroBufferDestination>(slice: &mut &[u8], target: &T) -> Option<LinkLayerFrame> {
        match target.frame_type() {
            GroFrameType::Ethernet => {
                let frame = EthernetFrame::parse(slice, EthernetFrameLengthCheck::NoCheck).ok()?;
                let flow_id = EthernetFlowId {
                    src_mac: frame.src_mac(),
                    dst_mac: frame.dst_mac(),
                    tag: frame.tag(),
                };
                Some(LinkLayerFrame::Ethernet { flow_id, ethertype: frame.ethertype() })
            }
            GroFrameType::PureIp(ip_version) => Some(LinkLayerFrame::PureIp(ip_version)),
        }
    }

    fn is_eligible_for_gro(&self) -> bool {
        match self {
            Self::Ethernet { .. } => true,
            Self::PureIp(_) => true,
        }
    }

    fn ethertype(&self) -> Option<EtherType> {
        match self {
            Self::Ethernet { ethertype, .. } => *ethertype,
            Self::PureIp(ip_version) => Some(EtherType::from_ip_version(*ip_version)),
        }
    }

    fn flow_id(&self) -> LinkLayerFlowId {
        match self {
            Self::Ethernet { flow_id, .. } => LinkLayerFlowId::Ethernet(*flow_id),
            Self::PureIp(_) => LinkLayerFlowId::PureIp,
        }
    }
}

/// IPv4 flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ipv4FlowId {
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
}

/// IPv6 flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ipv6FlowId {
    src_ip: Ipv6Addr,
    dst_ip: Ipv6Addr,
    flowlabel: u32,
    /// The fixed header's Next Header field. It identifies the first
    /// extension header (if any), which the extension header comparison
    /// doesn't cover. Consistent with Linux.
    next_header: u8,
}

/// IP layer flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpFlowId {
    Ipv4(Ipv4FlowId),
    Ipv6(Ipv6FlowId),
}

impl IpFlowId {
    /// Returns the partial sum of `packet`'s payload, computed from `packet`'s
    /// checksum and this flow's pseudo header addresses.
    fn recover_payload_partial_sum(&self, packet: &TransportPacket<'_>) -> [u8; 2] {
        fn recover<A: IpAddress>(src_ip: A, dst_ip: A, packet: &TransportPacket<'_>) -> [u8; 2] {
            packet
                .recover_payload_partial_sum::<A::Version>(src_ip, dst_ip)
                .expect("transport len fits in IP total length")
        }

        match self {
            IpFlowId::Ipv4(Ipv4FlowId { src_ip, dst_ip }) => recover(*src_ip, *dst_ip, packet),
            IpFlowId::Ipv6(Ipv6FlowId { src_ip, dst_ip, flowlabel: _, next_header: _ }) => {
                recover(*src_ip, *dst_ip, packet)
            }
        }
    }
}

enum IpPacket<'a> {
    V4(Ipv4Packet<&'a [u8]>),
    V6(Ipv6Packet<&'a [u8]>),
}

impl<'a> From<Ipv4Packet<&'a [u8]>> for IpPacket<'a> {
    fn from(packet: Ipv4Packet<&'a [u8]>) -> IpPacket<'a> {
        IpPacket::V4(packet)
    }
}

impl<'a> From<Ipv6Packet<&'a [u8]>> for IpPacket<'a> {
    fn from(packet: Ipv6Packet<&'a [u8]>) -> IpPacket<'a> {
        IpPacket::V6(packet)
    }
}

impl IpPacket<'_> {
    fn total_len(&self) -> usize {
        match self {
            IpPacket::V4(packet) => packet.header_len() + packet.body().len(),
            IpPacket::V6(packet) => packet.header_len() + packet.body().len(),
        }
    }

    fn body_len(&self) -> usize {
        match self {
            IpPacket::V4(packet) => packet.body().len(),
            IpPacket::V6(packet) => packet.body().len(),
        }
    }

    /// The range of the IP extension headers (see [`GroPacket::ip_ext_hdrs`])
    /// in a frame with this packet's header `offsets`.
    fn ext_hdrs_range(&self, offsets: &HeaderOffsets) -> Range<usize> {
        let HeaderOffsets { ip_offset, transport_offset } = *offsets;
        match self {
            // IPv4 packets with options are ineligible.
            IpPacket::V4(_) => transport_offset..transport_offset,
            IpPacket::V6(_) => ip_offset + IPV6_FIXED_HDR_LEN..transport_offset,
        }
    }
}

trait GroIpPacket<I: IpExt> {
    fn is_eligible_for_gro(&self) -> bool;
    fn ip_proto(&self) -> Option<IpProto>;
    fn flow_id(&self) -> IpFlowId;
}

impl GroIpPacket<Ipv4> for Ipv4Packet<&[u8]> {
    fn is_eligible_for_gro(&self) -> bool {
        // Must not be fragmented: the transport headers are only
        // available for flow matching in the first fragment.
        self.fragment_offset() == packet_formats::ip::FragmentOffset::ZERO
            && !self.mf_flag()
            // Must not have options. This is consistent with Linux, which
            // flushes IPv4 packets with options.
            && self.header_len() == packet_formats::ipv4::HDR_PREFIX_LEN
    }

    fn ip_proto(&self) -> Option<IpProto> {
        match self.proto() {
            Ipv4Proto::Proto(proto) => Some(proto),
            Ipv4Proto::Icmp | Ipv4Proto::Igmp | Ipv4Proto::Other(_) => None,
        }
    }

    fn flow_id(&self) -> IpFlowId {
        IpFlowId::Ipv4(Ipv4FlowId { src_ip: self.src_ip(), dst_ip: self.dst_ip() })
    }
}

impl GroIpPacket<Ipv6> for Ipv6Packet<&[u8]> {
    fn is_eligible_for_gro(&self) -> bool {
        // Only extension headers supported by Linux GRO are permitted, so long
        // as they're equal across the flow.
        self.iter_extension_hdrs().all(|ext_hdr| match ext_hdr {
            Ipv6ExtensionHeader::HopByHopOptions { .. }
            | Ipv6ExtensionHeader::Routing { .. }
            | Ipv6ExtensionHeader::DestinationOptions { .. } => true,
            // The transport headers are only available for flow matching in
            // the first fragment, and even an atomic fragment can't be
            // resegmented faithfully.
            Ipv6ExtensionHeader::Fragment { .. } => false,
        })
    }

    fn ip_proto(&self) -> Option<IpProto> {
        match self.proto() {
            Ipv6Proto::Proto(proto) => Some(proto),
            Ipv6Proto::Icmpv6 | Ipv6Proto::NoNextHeader | Ipv6Proto::Other(_) => None,
        }
    }

    fn flow_id(&self) -> IpFlowId {
        IpFlowId::Ipv6(Ipv6FlowId {
            src_ip: self.src_ip(),
            dst_ip: self.dst_ip(),
            flowlabel: self.flowlabel(),
            next_header: self.next_header(),
        })
    }
}

/// TCP flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TcpFlowId {
    src_port: NonZeroU16,
    dst_port: NonZeroU16,
}

/// UDP flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UdpFlowId {
    src_port: Option<NonZeroU16>,
    dst_port: NonZeroU16,
}

/// Transport layer flow identifier for GRO matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportFlowId {
    Tcp(TcpFlowId),
    Udp(UdpFlowId),
}

fn flag_requires_flush(segment: &TcpSegment<&'_ [u8]>) -> bool {
    segment.syn() || segment.fin() || segment.rst() || segment.urg() || segment.psh()
}

/// Returns whether `ip` carries trailing padding after `udp`.
///
/// Such packets cannot be coalesced: coalescing would interleave a seed's
/// padding into the merged UDP payload, and GSO resegmentation cannot preserve
/// per-datagram trailing IP padding (violating the invariant that GSO
/// reproduces the original packets).
fn udp_has_trailing_ip_padding(ip: &IpPacket<'_>, udp: &UdpPacket<&'_ [u8]>) -> bool {
    udp.total_packet_len() != ip.body_len()
}

enum TransportPacket<'a> {
    Tcp(TcpSegment<&'a [u8]>),
    Udp(UdpPacket<&'a [u8]>),
}

impl<'a> TransportPacket<'a> {
    fn parse_gro_eligible<A: IpAddress>(
        transport_view: &mut &'a [u8],
        proto: IpProto,
        src_ip: A,
        dst_ip: A,
        protocols: GroTransportProtocolConfig,
        context: &mut NetworkParsingContext,
    ) -> Option<TransportPacket<'a>> {
        let GroTransportProtocolConfig { tcp, udp } = protocols;
        match proto {
            IpProto::Tcp => tcp
                .then(|| {
                    TcpSegment::parse(
                        transport_view,
                        TcpParseArgs::with_context(src_ip, dst_ip, context),
                    )
                    .ok()
                    .map(TransportPacket::Tcp)
                })
                .flatten(),
            IpProto::Udp => udp
                .then(|| {
                    UdpPacket::parse(
                        transport_view,
                        UdpParseArgs::with_context(src_ip, dst_ip, context),
                    )
                    .ok()
                    .map(TransportPacket::Udp)
                })
                .flatten(),
            IpProto::Ipv4Encap | IpProto::Ipv6Encap | IpProto::Esp | IpProto::Reserved => None,
        }
    }

    fn body(&self) -> &[u8] {
        match self {
            Self::Tcp(tcp) => tcp.body(),
            Self::Udp(udp) => udp.body(),
        }
    }

    fn checksum(&self) -> Option<[u8; 2]> {
        match self {
            Self::Tcp(tcp) => Some(tcp.checksum()),
            Self::Udp(udp) => udp.checksummed().then(|| udp.checksum()),
        }
    }

    fn recover_payload_partial_sum<I: Ip>(
        &self,
        src_ip: I::Addr,
        dst_ip: I::Addr,
    ) -> Result<[u8; 2], TryFromIntError> {
        match self {
            Self::Tcp(tcp) => tcp.recover_payload_partial_sum::<I>(src_ip, dst_ip),
            Self::Udp(udp) => Ok(udp
                .recover_payload_partial_sum::<I>(src_ip, dst_ip)?
                .expect("coalesced UDP packet must be checksummed")),
        }
    }

    fn flow_id(&self) -> TransportFlowId {
        match self {
            Self::Tcp(tcp) => TransportFlowId::Tcp(TcpFlowId {
                src_port: tcp.src_port(),
                dst_port: tcp.dst_port(),
            }),
            Self::Udp(udp) => TransportFlowId::Udp(UdpFlowId {
                src_port: udp.src_port(),
                dst_port: udp.dst_port(),
            }),
        }
    }

    /// Checks if this packet must be flushed to the stack given that it was not
    /// merged into a flow, either because it didn't match one or because it
    /// failed the merge checks.
    ///
    /// If it need not be flushed, it's eligible to become a new flow.
    fn flush_if_not_merged(&self, ip: &IpPacket<'_>) -> bool {
        match self {
            Self::Tcp(tcp) => {
                let is_payload_segment = !tcp.body().is_empty();
                !is_payload_segment || flag_requires_flush(tcp)
            }
            Self::Udp(udp) => udp.body().is_empty() || udp_has_trailing_ip_padding(ip, udp),
        }
    }

    #[cfg(test)]
    fn unwrap_tcp(self) -> TcpSegment<&'a [u8]> {
        match self {
            Self::Tcp(tcp) => tcp,
            Self::Udp(_) => panic!("expected TCP packet"),
        }
    }

    #[cfg(test)]
    fn unwrap_udp(self) -> UdpPacket<&'a [u8]> {
        match self {
            Self::Udp(udp) => udp,
            Self::Tcp(_) => panic!("expected UDP packet"),
        }
    }
}

/// Flow identifier for GRO matching.
///
/// Note: if two packets have matching flow identifiers, it's not necessarily
/// true that they'll be coalesced, but it is true that their fates (coalesced,
/// flushed, or both) are shared.
///
/// The IP extension headers are also part of a flow's identity; see
/// [`GroPacket::ip_ext_hdrs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GroFlowId {
    link_layer: LinkLayerFlowId,
    ip: IpFlowId,
    transport: TransportFlowId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeaderOffsets {
    pub ip_offset: usize,
    pub transport_offset: usize,
}

/// Constructs the checksum offloading indication to include in the GRO output
/// given the input offloading indication and the parsing context used to parse
/// the GRO packet.
fn build_csum_offload_output(
    input: ChecksumRxOffloading,
    context_post_parse: &NetworkParsingContext,
) -> ChecksumRxOffloading {
    let verified = context_post_parse.verified_checksum_count();
    match input {
        ChecksumRxOffloading::FullyOffloaded => ChecksumRxOffloading::FullyOffloaded,
        ChecksumRxOffloading::Offloaded(Some(n)) => {
            ChecksumRxOffloading::Offloaded(Some(n.saturating_add(verified)))
        }
        ChecksumRxOffloading::Offloaded(None) => {
            ChecksumRxOffloading::Offloaded(NonZeroU16::new(verified))
        }
    }
}

/// Parsed packet containing all metadata needed for GRO matching and
/// accumulation.
struct GroPacket<'a> {
    pub flow_id: GroFlowId,
    pub offsets: HeaderOffsets,
    /// The IP header bytes past the fixed header and before the transport
    /// header: IPv6 extension headers (IPv4 options are never present since
    /// packets carrying them are ineligible). These must match the active
    /// flow's exactly for the packet to belong to it.
    pub ip_ext_hdrs: &'a [u8],
    pub ip: IpPacket<'a>,
    pub transport: TransportPacket<'a>,
}

impl<'a> GroPacket<'a> {
    fn parse<T: GroBufferDestination>(
        slice: &'a [u8],
        target: &T,
        protocols: GroTransportProtocolConfig,
        context: &mut NetworkParsingContext,
    ) -> Option<GroPacket<'a>> {
        let total_len = slice.len();
        let mut view = slice;

        let ll_frame =
            LinkLayerFrame::parse(&mut view, target).filter(|f| f.is_eligible_for_gro())?;
        let ethertype = ll_frame.ethertype()?;

        let ip_offset = total_len - view.len();
        let ip_version = ethertype.to_ip_version()?;
        let (ip, ip_flow_id, transport_offset, transport) = for_any_ip_version!(ip_version, I, {
            let ip = <I as IpExt>::Packet::parse(&mut view, ())
                .ok()
                .filter(|p| p.is_eligible_for_gro())?;
            let flow_id = ip.flow_id();
            let proto = ip.ip_proto()?;
            let src = ip.src_ip();
            let dst = ip.dst_ip();

            // NB: the IP parser trims any bytes past the end of the IP payload
            // (e.g. link layer padding) off of `view`, so `total_len -
            // view.len()` would overshoot the start of the transport header by
            // the number of trailing bytes. Derive the offset from the IP
            // header length instead.
            let transport_offset = ip_offset + ip.header_len();
            let transport = TransportPacket::parse_gro_eligible(
                &mut view, proto, src, dst, protocols, context,
            )?;

            (IpPacket::from(ip), flow_id, transport_offset, transport)
        });

        let offsets = HeaderOffsets { ip_offset, transport_offset };
        let ip_ext_hdrs = &slice[ip.ext_hdrs_range(&offsets)];
        let flow_id = GroFlowId {
            link_layer: ll_frame.flow_id(),
            ip: ip_flow_id,
            transport: transport.flow_id(),
        };

        Some(GroPacket { flow_id, offsets, ip_ext_hdrs, ip, transport })
    }

    /// The offset of the end of the IP payload in the frame this packet was
    /// parsed from, as indicated by the length field in its IP header.
    ///
    /// Anything past this point is a trailing byte that is not part of the
    /// packet, typically link layer padding on a frame smaller than the link
    /// layer minimum.
    ///
    /// Note that this can never be past the end of the frame: the IP parsers
    /// reject a frame whose body is shorter than its header claims, so such a
    /// frame never makes it this far.
    fn payload_end(&self) -> usize {
        self.offsets.ip_offset + self.ip.total_len()
    }

    /// Checks if this packet must be flushed to the stack given that it was
    /// not merged into a flow.
    fn flush_if_not_merged(&self, frame_len: usize) -> bool {
        // A frame that is already at the maximum coalesced length can never
        // accept another segment, so don't let it establish a flow. This also
        // guarantees that every flow's accumulated transport packet length can
        // be represented in the IP pseudo-header.
        gro_headroom(frame_len) == 0 || self.transport.flush_if_not_merged(&self.ip)
    }
}

enum CoalesceResult {
    Flush,
    Continue,
}

impl CoalesceResult {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Flush, _) | (_, Self::Flush) => Self::Flush,
            (Self::Continue, Self::Continue) => Self::Continue,
        }
    }
}

/// Encapsulates raw TCP options bytes up to maximum supported options length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TcpOptions {
    bytes: [u8; MAX_OPTIONS_LEN],
    len: usize,
}

impl TcpOptions {
    fn from_slice(slice: &[u8]) -> Self {
        let mut bytes = [0u8; MAX_OPTIONS_LEN];
        // Note: we're depending on TCP segment parsing (specifically
        // `TcpSegmentRaw::parse`) to uphold the invariant that this length is
        // <= `MAX_OPTIONS_LEN`.
        let len = slice.len();
        bytes[..len].copy_from_slice(slice);
        Self { bytes, len }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// The flags that coalesced segments are allowed to disagree on.
const PSH_OR_FIN: u8 = packet_formats::tcp::flags::PSH | packet_formats::tcp::flags::FIN;

/// TCP flow matching criteria and accumulation state.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TcpFlow {
    flags: u8,
    reserved_bits: u8,
    ack: Option<u32>,
    win: u16,
    options: TcpOptions,
    /// The sequence number that the next coalesced segment must start at.
    ///
    /// This only counts payload bytes; it ignores the virtual sequence number
    /// length consumed by a `FIN`. That's fine because anything received after
    /// a `FIN` is discarded by the state machine, so a segment that would only
    /// match the `FIN`-inclusive value can't be usefully coalesced anyways.
    next_seq: u32,
}

impl TcpFlow {
    fn new(segment: &TcpSegment<&'_ [u8]>) -> Self {
        let payload_len = u32::try_from(segment.body().len()).expect("payload len fits in u32");
        let next_seq = segment.seq_num().wrapping_add(payload_len);
        let options = TcpOptions::from_slice(segment.options().bytes());
        Self {
            flags: segment.flags(),
            reserved_bits: segment.reserved_bits(),
            ack: segment.ack_num(),
            win: segment.window_size(),
            options,
            next_seq,
        }
    }

    /// Determines whether a TCP segment already matched to this flow is
    /// permitted to coalesce with it.
    fn can_coalesce(&self, segment: &TcpSegment<&'_ [u8]>) -> bool {
        let Self { flags, reserved_bits, ack, win, options, next_seq } = self;
        // Coalesced segments' flags may only disagree on `PSH` or `FIN`.
        // The coalesced segment will receive the union of the flags.
        (*flags & !PSH_OR_FIN) == (segment.flags() & !PSH_OR_FIN)
            // The reserved bits must match exactly; they may carry semantics
            // that we don't know about.
            && *reserved_bits == segment.reserved_bits()
            && *ack == segment.ack_num()
            && *win == segment.window_size()
            && options.as_bytes() == segment.options().bytes()
            // Sequence numbers must be contiguous.
            && *next_seq == segment.seq_num()
    }

    fn coalesce(&mut self, segment: &TcpSegment<&'_ [u8]>) -> CoalesceResult {
        let added_payload_len =
            u32::try_from(segment.body().len()).expect("payload len fits in u32");
        self.next_seq = segment.seq_num().wrapping_add(added_payload_len);
        self.flags |= segment.flags() & PSH_OR_FIN;
        if flag_requires_flush(segment) { CoalesceResult::Flush } else { CoalesceResult::Continue }
    }

    fn finalize(&self, mut transport_view: &mut [u8], checksum: [u8; 2]) {
        let mut tcp =
            TcpSegmentRaw::parse_mut(&mut transport_view, ()).expect("valid TCP segment header");
        let mut hdr = tcp.header_prefix_mut().expect("complete TCP header prefix");
        hdr.set_checksum(checksum);
        hdr.set_flags(self.flags);
    }
}

/// UDP-specific GRO flow state.
///
/// UDP carries no protocol-specific matching or accumulation state beyond the
/// shared fields on [`TransportFlow`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct UdpFlow;

impl UdpFlow {
    fn can_coalesce(&self, ip: &IpPacket<'_>, packet: &UdpPacket<&'_ [u8]>) -> bool {
        !udp_has_trailing_ip_padding(ip, packet)
    }

    fn coalesce(&mut self, _packet: &UdpPacket<&'_ [u8]>) -> CoalesceResult {
        // No-op: unlike TCP, no UDP header field needs to be accumulated across
        // coalesced datagrams. The length and checksum are updated once in
        // `finalize`.
        CoalesceResult::Continue
    }

    fn finalize(&self, ip: &IpFlow, mut transport_view: &mut [u8], checksum: Option<[u8; 2]>) {
        let udp_len_u16 = u16::try_from(transport_view.len()).expect("UDP length fits in u16");
        for_any_ip_version!(ip.ip_version(), I, {
            let mut udp =
                UdpPacketRaw::parse_mut(&mut transport_view, IpVersionMarker::<I>::default())
                    .expect("valid UDP header");
            let mut hdr = udp.header_mut().expect("complete UDP header");
            if let Some(checksum) = checksum {
                hdr.set_checksum(checksum);
            }
            hdr.set_length(udp_len_u16);
        });
    }
}

/// Protocol-specific transport flow state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TransportProtocolFlow {
    Tcp(TcpFlow),
    Udp(UdpFlow),
}

/// Transport-layer flow accumulation state shared across transport protocols.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TransportFlow {
    /// The accumulated transport checksum, or `None` for an unchecksummed IPv4
    /// UDP flow.
    checksum: Option<[u8; 2]>,
    /// The total length of the first transport packet in the flow (header, any
    /// options, and payload), i.e. the pseudo header length covered by the
    /// accumulated `checksum` (and, for UDP, the UDP header's length field).
    ///
    /// The difference between this and the final coalesced length is applied to
    /// the checksum once in `finalize`.
    orig_len: usize,
    /// Whether the accumulated length of the coalesced transport packet
    /// (header, any options, and payload so far) is odd.
    ///
    /// Determines whether the next coalesced payload starts on an odd byte
    /// offset; see [`TransportFlow::update_checksum`].
    len_is_odd: bool,
    /// The maximum size of the individual packet payloads that comprise the
    /// coalesced packet. These are all required to have the same length, with
    /// the possible exception of the last which is permitted to be shorter.
    ///
    /// This is tracked so that the coalesced packet can be faithfully
    /// resegmented on forwarding (or local delivery for UDP).
    gso_size: NonZeroU16,
    protocol: TransportProtocolFlow,
}

impl TransportFlow {
    fn new(packet: &TransportPacket<'_>) -> Self {
        let payload_len = u16::try_from(packet.body().len()).expect("payload len fits in u16");
        // `TransportPacket::flush_if_not_merged` ensures that only non-empty
        // payloads can start GRO flows.
        let gso_size = NonZeroU16::new(payload_len).expect("payload len is non-zero");
        let checksum = packet.checksum();
        let (total_len, protocol) = match packet {
            TransportPacket::Tcp(tcp) => {
                (tcp.total_segment_len(), TransportProtocolFlow::Tcp(TcpFlow::new(tcp)))
            }
            TransportPacket::Udp(udp) => {
                (udp.total_packet_len(), TransportProtocolFlow::Udp(UdpFlow))
            }
        };
        Self { checksum, orig_len: total_len, len_is_odd: total_len % 2 == 1, gso_size, protocol }
    }

    fn can_coalesce(
        &self,
        current_frame_len: usize,
        ip: &IpPacket<'_>,
        packet: &TransportPacket<'_>,
    ) -> bool {
        let Self { checksum, orig_len: _, len_is_odd: _, gso_size, protocol } = self;
        let payload_len = packet.body().len();
        // All coalesced packets must have size `gso_size` save for the last,
        // which may be smaller but cannot be larger, and checksummed and
        // unchecksummed packets (IPv4 UDP) cannot be mixed in the same flow.
        if payload_len == 0
            || payload_len > usize::from(gso_size.get())
            || payload_len > gro_headroom(current_frame_len)
            || checksum.is_some() != packet.checksum().is_some()
        {
            return false;
        }
        match (protocol, packet) {
            (TransportProtocolFlow::Tcp(flow), TransportPacket::Tcp(tcp)) => flow.can_coalesce(tcp),
            (TransportProtocolFlow::Udp(flow), TransportPacket::Udp(udp)) => {
                flow.can_coalesce(ip, udp)
            }
            (TransportProtocolFlow::Tcp(_), TransportPacket::Udp(_))
            | (TransportProtocolFlow::Udp(_), TransportPacket::Tcp(_)) => {
                unreachable!("mismatched transport protocols can't match the same flow ID")
            }
        }
    }

    /// Updates the accumulated checksum to cover `packet`'s payload.
    ///
    /// The pseudo header (and UDP header) length is not updated here; it is
    /// applied once in `finalize`.
    fn update_checksum(&mut self, ip_flow: &IpFlowId, packet: &TransportPacket<'_>) {
        let Some(checksum) = &mut self.checksum else {
            return;
        };
        let mut partial_sum = ip_flow.recover_payload_partial_sum(packet);
        // The transport checksum is computed by summing the pseudo-header and
        // transport packet two bytes at a time. If the accumulated length is
        // odd, then the newly added payload would start in the middle of a
        // two-byte pair. Because the Internet Checksum is byte-order
        // independent, we can correct for this by swapping the bytes of the new
        // payload's partial sum before adding it to our checksum.
        if self.len_is_odd {
            partial_sum = [partial_sum[1], partial_sum[0]];
        }
        *checksum = internet_checksum::add(*checksum, &partial_sum);
    }

    /// Coalesces a transport packet into this flow.
    ///
    /// Note that this operation does not modify the header of the coalesced
    /// packet. Instead it performs internal bookkeeping and writes header
    /// modifications once in `finalize`.
    fn coalesce(
        &mut self,
        ip_flow: &IpFlowId,
        packet: &TransportPacket<'_>,
        coalesce_into: &mut Vec<u8>,
    ) -> CoalesceResult {
        let body = packet.body();
        coalesce_into.extend_from_slice(body);
        let proto_result = match (&mut self.protocol, packet) {
            (TransportProtocolFlow::Tcp(flow), TransportPacket::Tcp(tcp)) => flow.coalesce(tcp),
            (TransportProtocolFlow::Udp(flow), TransportPacket::Udp(udp)) => flow.coalesce(udp),
            (TransportProtocolFlow::Tcp(_), TransportPacket::Udp(_))
            | (TransportProtocolFlow::Udp(_), TransportPacket::Tcp(_)) => {
                unreachable!("mismatched transport protocols can't be coalesced")
            }
        };
        self.update_checksum(ip_flow, packet);
        self.len_is_odd ^= body.len() % 2 == 1;

        // All GRO'd packets must be the same length, save for the last one,
        // which may be shorter. This allows us to pass a single value up the
        // stack to indicate the original packet size and preserve the original
        // boundaries for forwarding (or local delivery for UDP).
        let size_result = if body.len() < usize::from(self.gso_size.get()) {
            CoalesceResult::Flush
        } else {
            CoalesceResult::Continue
        };
        proto_result.combine(size_result)
    }

    /// Finalizes the coalesced transport packet by updating its header with the
    /// correct checksum (and merged `FIN`/`PSH` flags for TCP, or length for
    /// UDP).
    ///
    /// Returns the GSO segment size (the payload length of each coalesced
    /// packet).
    fn finalize(&self, ip: &IpFlow, transport_view: &mut [u8]) -> NonZeroU16 {
        // By the time the flow is finalized, the view holds exactly the
        // coalesced transport packet: any trailing bytes on the seed frame
        // were trimmed before the first payload was appended.
        let transport_len = transport_view.len();

        // NB: the IPv6 pseudo header carries a 32-bit upper layer length where
        // the IPv4 pseudo header carries a 16-bit transport length.
        // `MAX_GRO_FRAME_LEN` ensures that our transport packet length can be
        // represented by the latter, but we don't bother casting from `usize`
        // because the upper bits must all be zero anyways and thus have no
        // effect on the checksum.
        let checksum = self.checksum.map(|checksum| {
            internet_checksum::update(
                checksum,
                &self.orig_len.to_be_bytes(),
                &transport_len.to_be_bytes(),
            )
        });

        match &self.protocol {
            TransportProtocolFlow::Tcp(tcp_flow) => {
                tcp_flow.finalize(transport_view, checksum.expect("TCP always carries a checksum"))
            }
            TransportProtocolFlow::Udp(udp_flow) => udp_flow.finalize(ip, transport_view, checksum),
        }
        self.gso_size
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ipv4IdState {
    /// Only one packet seen so far with this ID.
    Initial(u16),
    /// IDs are consistent across packets.
    Consistent(u16),
    /// IDs are increasing by 1 across packets; stores the last seen ID.
    Increasing(u16),
}

impl Ipv4IdState {
    fn can_coalesce(&self, next_id: u16) -> bool {
        match self {
            Self::Initial(id) => next_id == *id || next_id == id.wrapping_add(1),
            Self::Consistent(id) => next_id == *id,
            Self::Increasing(prev_id) => next_id == prev_id.wrapping_add(1),
        }
    }

    fn coalesce(&mut self, next_id: u16) {
        *self = match self {
            Self::Initial(id) => {
                if next_id == *id {
                    Self::Consistent(next_id)
                } else if next_id == id.wrapping_add(1) {
                    Self::Increasing(next_id)
                } else {
                    unreachable!("cannot coalesce non-matching ID");
                }
            }
            Self::Consistent(id) => {
                debug_assert_eq!(next_id, *id);
                Self::Consistent(next_id)
            }
            Self::Increasing(_) => Self::Increasing(next_id),
        };
    }
}

/// IPv4 flow post-match fields and header finalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ipv4Flow {
    ttl: u8,
    dscp_and_ecn: DscpAndEcn,
    df_flag: bool,
    id_state: Ipv4IdState,
}

impl Ipv4Flow {
    fn new(packet: &impl Ipv4Header) -> Ipv4Flow {
        Self {
            ttl: packet.ttl(),
            dscp_and_ecn: packet.dscp_and_ecn(),
            df_flag: packet.df_flag(),
            id_state: Ipv4IdState::Initial(packet.id()),
        }
    }

    /// Determines whether an IPv4 packet already matched to this flow is
    /// permitted to coalesce with it.
    fn can_coalesce(&self, packet: &impl Ipv4Header) -> bool {
        let Self { ttl, dscp_and_ecn, df_flag, id_state } = self;
        *ttl == packet.ttl()
            && *dscp_and_ecn == packet.dscp_and_ecn()
            && *df_flag == packet.df_flag()
            && id_state.can_coalesce(packet.id())
    }

    fn coalesce(&mut self, packet: &impl Ipv4Header) {
        self.id_state.coalesce(packet.id());
    }

    /// Finalizes the coalesced IPv4 packet by updating the header with the new
    /// length and checksum.
    fn finalize(&self, mut ip_view: &mut [u8]) {
        let total_len = ip_view.len();
        let mut ip = Ipv4PacketRaw::parse_mut(&mut ip_view, ()).expect("valid IPv4 header");
        let new_len_u16 = u16::try_from(total_len).expect("IP total length fits in u16");
        ip.set_total_len_and_update_checksum(new_len_u16);
    }

    fn ipv4_id_mode(&self) -> Ipv4IdMode {
        match self.id_state {
            Ipv4IdState::Consistent(_) => Ipv4IdMode::Fixed,
            Ipv4IdState::Increasing(_) => Ipv4IdMode::Incrementing,
            Ipv4IdState::Initial(_) => {
                unreachable!("coalesced flow with num_coalesced > 1 cannot be Initial")
            }
        }
    }
}

/// IPv6 flow post-match fields and header finalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ipv6Flow {
    hop_limit: u8,
    dscp_and_ecn: DscpAndEcn,
}

impl Ipv6Flow {
    fn new(packet: &impl Ipv6Header) -> Ipv6Flow {
        Self { hop_limit: packet.hop_limit(), dscp_and_ecn: packet.dscp_and_ecn() }
    }

    /// Determines whether an IPv6 packet already matched to this flow is
    /// permitted to coalesce with it.
    fn can_coalesce(&self, packet: &impl Ipv6Header) -> bool {
        let Self { hop_limit, dscp_and_ecn } = self;
        *hop_limit == packet.hop_limit() && *dscp_and_ecn == packet.dscp_and_ecn()
    }

    fn coalesce(&mut self, _packet: &impl Ipv6Header) {
        // This is a no-op: unlike IPv4, which must track the identification
        // field across coalesced packets, no IPv6 header field needs to be
        // accumulated. The header is updated once in `finalize`.
    }

    /// Finalizes the coalesced IPv6 packet by updating the header with the new
    /// payload length.
    fn finalize(&self, mut ip_view: &mut [u8]) {
        let payload_len = ip_view.len() - IPV6_FIXED_HDR_LEN;
        let mut ip = Ipv6PacketRaw::parse_mut(&mut ip_view, ()).expect("valid IPv6 header");
        let payload_len_u16 = u16::try_from(payload_len).expect("IPv6 payload len fits in u16");
        ip.set_payload_len(payload_len_u16);
    }
}

/// IP-specific flow state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IpFlow {
    Ipv4(Ipv4Flow),
    Ipv6(Ipv6Flow),
}

impl IpFlow {
    fn new(ip: &IpPacket<'_>) -> Self {
        match ip {
            IpPacket::V4(packet) => IpFlow::Ipv4(Ipv4Flow::new(packet)),
            IpPacket::V6(packet) => IpFlow::Ipv6(Ipv6Flow::new(packet)),
        }
    }

    fn can_coalesce(&self, ip: &IpPacket<'_>) -> bool {
        match (self, ip) {
            (Self::Ipv4(flow), IpPacket::V4(packet)) => flow.can_coalesce(packet),
            (Self::Ipv6(flow), IpPacket::V6(packet)) => flow.can_coalesce(packet),
            (Self::Ipv4(_), IpPacket::V6(_)) | (Self::Ipv6(_), IpPacket::V4(_)) => false,
        }
    }

    fn coalesce(&mut self, ip: &IpPacket<'_>) {
        match (self, ip) {
            (Self::Ipv4(flow), IpPacket::V4(packet)) => flow.coalesce(packet),
            (Self::Ipv6(flow), IpPacket::V6(packet)) => flow.coalesce(packet),
            (Self::Ipv4(_), IpPacket::V6(_)) | (Self::Ipv6(_), IpPacket::V4(_)) => {
                unreachable!("mismatched IP versions can't be coalesced")
            }
        }
    }

    fn finalize(&self, ip_view: &mut [u8]) {
        match self {
            Self::Ipv4(flow) => flow.finalize(ip_view),
            Self::Ipv6(flow) => flow.finalize(ip_view),
        }
    }

    fn ip_version(&self) -> IpVersion {
        match self {
            Self::Ipv4(_) => IpVersion::V4,
            Self::Ipv6(_) => IpVersion::V6,
        }
    }

    fn ipv4_id_mode(&self) -> Option<Ipv4IdMode> {
        match self {
            Self::Ipv4(flow) => Some(flow.ipv4_id_mode()),
            Self::Ipv6(_) => None,
        }
    }
}

struct GroFlow<T> {
    target: T,
    flow_id: GroFlowId,
    offsets: HeaderOffsets,
    ip: IpFlow,
    transport: TransportFlow,
    checksum_offload: ChecksumRxOffloading,
    num_coalesced: usize,
}

impl<T: Eq> GroFlow<T> {
    fn new(target: T, parsed: GroPacket<'_>, checksum_offload: ChecksumRxOffloading) -> Self {
        let GroPacket { flow_id, offsets, ip_ext_hdrs: _, ip, transport } = parsed;
        Self {
            target,
            flow_id,
            offsets,
            ip: IpFlow::new(&ip),
            transport: TransportFlow::new(&transport),
            checksum_offload,
            num_coalesced: 1,
        }
    }

    fn matches(
        &self,
        target: &T,
        flow_id: &GroFlowId,
        checksum_offload: ChecksumRxOffloading,
    ) -> bool {
        self.target == *target
            && self.flow_id == *flow_id
            && self.checksum_offload == checksum_offload
    }

    fn can_coalesce(&self, current_frame_len: usize, parsed: &GroPacket<'_>) -> bool {
        self.ip.can_coalesce(&parsed.ip)
            && self.transport.can_coalesce(current_frame_len, &parsed.ip, &parsed.transport)
    }

    fn coalesce(&mut self, parsed: GroPacket<'_>, coalesce_into: &mut Vec<u8>) -> CoalesceResult {
        self.num_coalesced += 1;
        self.ip.coalesce(&parsed.ip);
        self.transport.coalesce(&self.flow_id.ip, &parsed.transport, coalesce_into)
    }

    fn finalize(&self, view: &mut [u8]) -> Option<GsoInfo> {
        let HeaderOffsets { ip_offset, transport_offset } = self.offsets;
        if self.num_coalesced > 1 {
            self.ip.finalize(&mut view[ip_offset..]);
            let gso_size = self.transport.finalize(&self.ip, &mut view[transport_offset..]);
            let ipv4_id_mode = self.ip.ipv4_id_mode();
            // Every coalesced segment carries at least one payload byte and
            // the frame is at most `MAX_GRO_FRAME_LEN` bytes, so the count
            // fits in a `u16`.
            let gso_segs = u16::try_from(self.num_coalesced)
                .ok()
                .and_then(NonZeroU16::new)
                .expect("num_coalesced > 1 and <= MAX_GRO_FRAME_LEN");
            Some(GsoInfo { gso_size, gso_segs, ipv4_id_mode })
        } else {
            None
        }
    }
}

/// The transport protocols for which GRO is enabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroTransportProtocolConfig {
    /// Whether TCP segments may be coalesced.
    pub tcp: bool,
    /// Whether UDP datagrams may be coalesced.
    pub udp: bool,
}

impl GroTransportProtocolConfig {
    /// Returns a configuration with GRO disabled for all protocols.
    pub const fn none() -> Self {
        Self { tcp: false, udp: false }
    }
}

/// An input buffer item for GRO processing.
#[derive(Debug, PartialEq, Eq)]
pub struct GroInputItem<B, T> {
    /// The buffer.
    pub buffer: B,
    /// Target for the incoming frame.
    pub target: T,
    /// Checksum offload state for the incoming frame.
    pub checksum_offload: ChecksumRxOffloading,
}

/// Buffers associated with a GRO output item.
#[derive(Debug)]
pub enum GroOutputBuffers<'a, B, O> {
    /// A single contiguous buffer.
    Contiguous(B),
    /// A single buffer that was linearized into temporary scratch space.
    Linearized {
        /// The linearized slice view into scratch storage.
        slice: &'a mut [u8],
        /// The original buffer.
        buffer: B,
    },
    /// A coalesced set of buffers.
    Coalesced {
        /// The coalesced slice view into coalescing storage.
        slice: &'a mut [u8],
        /// The original buffers that formed this frame.
        buffers: O,
    },
}

impl<'a, B: MaybeContiguousBuffer, O> GroOutputBuffers<'a, B, O> {
    /// Returns a mutable slice view of the frame buffer.
    pub fn slice_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Contiguous(b) => b.unwrap_contiguous(),
            Self::Linearized { slice, .. } | Self::Coalesced { slice, .. } => slice,
        }
    }
}

/// An item yielded by GRO processing.
#[derive(Debug)]
pub struct GroOutputItem<'a, B, T, O> {
    /// Target for the frame.
    pub target: T,
    /// Checksum offload state for the frame.
    pub checksum_offload: ChecksumRxOffloading,
    /// GSO metadata if the frame was coalesced from multiple segments.
    pub gso_info: Option<GsoInfo>,
    /// The buffer(s) associated with this frame.
    pub buffers: GroOutputBuffers<'a, B, O>,
}

/// Generic Receive Offload (GRO) counters.
#[derive(Debug, Default)]
#[cfg_attr(
    any(test, feature = "testutils"),
    derive(PartialEq, netstack3_macros::CounterCollection)
)]
pub struct GroCounters<C = Counter> {
    /// The number of batches that entered GRO.
    ///
    /// GRO only merges frames within a batch, so a batch of `n` frames offers
    /// at most `n - 1` merges and `input_frames - batches` is the number of
    /// merge opportunities.
    batches: C,
    /// The number of frames that entered GRO.
    input_frames: C,
    /// The number of frames produced by GRO.
    ///
    /// `input_frames - output_frames` is the number of frames that were merged
    /// into another frame.
    output_frames: C,
    /// The number of times an active flow was flushed early because a frame
    /// belonging to a different flow arrived when the flow cache was full.
    ///
    /// This indicates that more than [`MAX_ACTIVE_FLOWS`] flows were
    /// interleaved within a batch, costing coalescing opportunities.
    flow_evictions: C,
}

impl Inspectable for GroCounters {
    fn record<I: Inspector>(&self, inspector: &mut I) {
        let Self { batches, input_frames, output_frames, flow_evictions } = self;
        inspector.record_counter("Batches", batches);
        inspector.record_counter("InputFrames", input_frames);
        inspector.record_counter("OutputFrames", output_frames);
        inspector.record_counter("FlowEvictions", flow_evictions);
    }
}

/// The maximum number of concurrent flows tracked by GRO, matching Linux's
/// `MAX_GRO_SKBS`.
const MAX_ACTIVE_FLOWS: usize = 8;

/// Persistent reusable buffer storage for a single GRO flow.
#[derive(Debug, Derivative)]
#[derivative(Default(bound = ""))]
struct FlowBufferStorage<B> {
    /// Buffer for GRO coalescing.
    coalescing_vec: Vec<u8>,
    /// Holds onto the original buffers while building a coalesced frame before
    /// it's passed to the stack.
    coalesced_buffers: Vec<B>,
}

impl<B> FlowBufferStorage<B> {
    fn clear(&mut self) {
        let Self { coalescing_vec, coalesced_buffers } = self;
        coalescing_vec.clear();
        coalesced_buffers.clear();
    }
}

impl<B: MaybeContiguousBuffer> FlowBufferStorage<B> {
    fn build_output<'a, T: Eq>(
        &'a mut self,
        ActiveFlow { seq: _, flow, buffers }: ActiveFlow<B, T>,
    ) -> GroOutputItem<'a, B, T, alloc::vec::Drain<'a, B>> {
        match buffers {
            // Nothing was ever merged into this flow, so its buffer was never
            // copied into the coalescing buffer; hand it back untouched.
            ActiveFlowBuffers::Single { buffer, payload_end: _ } => GroOutputItem {
                target: flow.target,
                checksum_offload: flow.checksum_offload,
                gso_info: None,
                buffers: GroOutputBuffers::Contiguous(buffer),
            },
            ActiveFlowBuffers::Coalesced => {
                let Self { coalescing_vec, coalesced_buffers } = self;

                let gso_info = flow.finalize(&mut coalescing_vec[..]);

                let GroFlow { target, checksum_offload, num_coalesced, .. } = flow;
                let buffers = GroOutputBuffers::Coalesced {
                    slice: &mut coalescing_vec[..],
                    buffers: coalesced_buffers.drain(..num_coalesced),
                };
                GroOutputItem { target, checksum_offload, gso_info, buffers }
            }
        }
    }
}

/// Persistent reusable buffer storage for GRO to save on per-batch allocations.
#[derive(Debug, Derivative)]
#[derivative(Default(bound = ""))]
pub struct GroBufferStorage<B> {
    /// Per-flow buffers for GRO coalescing.
    flow_buffers: [FlowBufferStorage<B>; MAX_ACTIVE_FLOWS],
    /// Buffer for linearization of fragmented buffers.
    linearization_vec: Vec<u8>,
}

impl<B> GroBufferStorage<B> {
    /// Creates a new `GroBufferStorage`.
    pub fn new() -> Self {
        Self::default()
    }

    fn clear(&mut self) {
        let Self { flow_buffers, linearization_vec } = self;
        for flow_buffer in flow_buffers {
            flow_buffer.clear();
        }
        linearization_vec.clear();
    }
}

impl<B: MaybeContiguousBuffer> GroBufferStorage<B> {
    /// Adapts the provided iterator of packet buffers into a GRO iterator.
    pub fn coalesce<'a, I, T>(
        &'a mut self,
        iter: I,
        protocols: GroTransportProtocolConfig,
        counters: &'a GroCounters,
    ) -> GroIter<'a, I, B, T>
    where
        I: Iterator<Item = GroInputItem<B, T>>,
        T: GroBufferDestination,
    {
        let protocols = match iter.size_hint() {
            (_, Some(1)) => GroTransportProtocolConfig::none(),
            _ => protocols,
        };
        GroIter::new(iter, self, counters, protocols)
    }
}

/// The buffers held by an [`ActiveFlow`].
enum ActiveFlowBuffers<B> {
    /// Nothing has been merged into the flow yet, so its seed buffer is still
    /// held verbatim and has not been copied into the coalescing buffer.
    Single {
        buffer: B,
        /// The seed frame's [`GroPacket::payload_end`]; only the bytes before
        /// this point are copied into the coalescing buffer, since any trailing
        /// bytes would be stranded in the middle of the coalesced payload.
        payload_end: usize,
    },
    /// The flow's frame and the buffers that formed it are held by its slot's
    /// [`FlowBufferStorage`].
    Coalesced,
}

/// A [`GroFlow`] along with the buffers it currently holds.
struct ActiveFlow<B, T> {
    /// Monotonically increasing sequence number recording when this flow was
    /// inserted, used to evict and flush flows in oldest-first order.
    seq: usize,
    flow: GroFlow<T>,
    buffers: ActiveFlowBuffers<B>,
}

impl<B, T> ActiveFlow<B, T> {
    /// The length the frame for this flow would have if a payload were merged
    /// into it right now.
    fn frame_len(&self, coalescing_vec_len: usize) -> usize {
        match &self.buffers {
            // Nothing has been merged in yet, so the buffer still holds the
            // seed frame verbatim. Any trailing bytes it carries are dropped on
            // the first merge, so they don't count towards the frame length.
            ActiveFlowBuffers::Single { payload_end, .. } => *payload_end,
            ActiveFlowBuffers::Coalesced => coalescing_vec_len,
        }
    }
}

impl<B: MaybeContiguousBuffer, T: Eq> ActiveFlow<B, T> {
    fn matches(
        &self,
        coalescing_vec: &[u8],
        target: &T,
        parsed: &GroPacket<'_>,
        checksum_offload: ChecksumRxOffloading,
    ) -> bool {
        if !self.flow.matches(target, &parsed.flow_id, checksum_offload) {
            return false;
        }
        // Matching flow IDs fix the link layer and fixed IP header lengths, so
        // equal offsets mean equal-length extension headers.
        if self.flow.offsets != parsed.offsets {
            return false;
        }
        // Equal offsets also mean the flow has no extension headers either.
        if parsed.ip_ext_hdrs.is_empty() {
            return true;
        }
        // Compare the IP extension headers against the flow's frame in place
        // rather than keeping a copy of them in the flow. The offsets match, so
        // the extension headers occupy the same range in both frames.
        let frame: &[u8] = match &self.buffers {
            // See `ActiveFlow::coalesce` for why this buffer is contiguous.
            ActiveFlowBuffers::Single { buffer, payload_end: _ } => {
                buffer.as_contiguous().expect("seed buffer must be contiguous")
            }
            ActiveFlowBuffers::Coalesced => coalescing_vec,
        };
        frame[parsed.ip.ext_hdrs_range(&parsed.offsets)] == *parsed.ip_ext_hdrs
    }

    fn can_coalesce(&self, coalescing_vec_len: usize, parsed: &GroPacket<'_>) -> bool {
        self.flow.can_coalesce(self.frame_len(coalescing_vec_len), parsed)
    }

    /// Merges `parsed` into the flow's frame in `flow_storage`.
    ///
    /// If the flow is still holding its seed buffer verbatim, the seed is first
    /// copied into `flow_storage.coalescing_vec` and the buffer is moved into
    /// `flow_storage.coalesced_buffers`, which must keep the buffers alive
    /// until the frame is handed to the stack.
    fn coalesce(
        &mut self,
        parsed: GroPacket<'_>,
        flow_storage: &mut FlowBufferStorage<B>,
    ) -> CoalesceResult {
        let FlowBufferStorage { coalescing_vec, coalesced_buffers } = flow_storage;
        match core::mem::replace(&mut self.buffers, ActiveFlowBuffers::Coalesced) {
            ActiveFlowBuffers::Single { mut buffer, payload_end } => {
                coalescing_vec.clear();
                coalesced_buffers.clear();
                // Unwrapping is okay here because `ActiveFlowBuffers::Single`
                // is only ever constructed for a buffer that was found to be
                // contiguous; a fragmented buffer is linearized into the
                // coalescing buffer up front and recorded as
                // `ActiveFlowBuffers::Coalesced`.
                //
                // Any trailing bytes (e.g. link layer padding) are dropped;
                // only the packet itself may be coalesced against.
                coalescing_vec.extend_from_slice(&buffer.unwrap_contiguous()[..payload_end]);
                coalesced_buffers.push(buffer);
            }
            ActiveFlowBuffers::Coalesced => {}
        }
        self.flow.coalesce(parsed, coalescing_vec)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferLinearization {
    Contiguous,
    Linearized,
}

/// The subsequent call to `GroIter::next()` must establish this as an active
/// flow.
///
/// To avoid double-linearizing a fragmented buffer, `linearization` indicates
/// whether `buffer` is contiguous or its linearization is still held in the
/// linearization buffer.
struct PendingFlow<B, T> {
    buffer: B,
    flow: GroFlow<T>,
    /// The seed frame's [`GroPacket::payload_end`]; only the bytes before this
    /// point are copied into the coalescing buffer, since any trailing bytes
    /// would be stranded in the middle of the coalesced payload.
    seed_payload_end: usize,
    linearization: BufferLinearization,
}

/// The subsequent call to `GroIter::next()` must flush this buffer.
///
/// To avoid double-linearizing a fragmented buffer, `linearization` indicates
/// whether `buffer` is contiguous or its linearization is still held in the
/// linearization buffer.
struct PendingFlush<B, T> {
    buffer: B,
    target: T,
    linearization: BufferLinearization,
    checksum_offload: ChecksumRxOffloading,
}

enum PendingItem<B, T> {
    NewFlow(PendingFlow<B, T>),
    Flush(PendingFlush<B, T>),
}

/// An iterator adapter for GRO processing.
pub struct GroIter<'a, I, B, T> {
    iter: I,
    storage: &'a mut GroBufferStorage<B>,
    counters: &'a GroCounters,
    /// The active GRO flows that GRO is attempting to match, indexed by slot in
    /// `storage.flow_buffers`.
    active_flows: [Option<ActiveFlow<B, T>>; MAX_ACTIVE_FLOWS],
    /// Monotonically increasing sequence counter assigned to newly inserted
    /// active flows to track insertion age.
    next_flow_seq: usize,
    /// Item pending processing on next iteration.
    pending_item: Option<PendingItem<B, T>>,
    protocols: GroTransportProtocolConfig,
}

impl<'a, I, B, T> GroIter<'a, I, B, T>
where
    B: MaybeContiguousBuffer,
{
    fn new(
        iter: I,
        storage: &'a mut GroBufferStorage<B>,
        counters: &'a GroCounters,
        protocols: GroTransportProtocolConfig,
    ) -> Self {
        counters.batches.increment();
        Self {
            iter,
            storage,
            counters,
            active_flows: core::array::from_fn(|_| None),
            next_flow_seq: 0,
            pending_item: None,
            protocols,
        }
    }

    /// Establishes `pending` as an active flow in the unoccupied `slot`, whose
    /// coalescing buffers are `flow_storage`.
    fn insert_new_flow(
        slot: &mut Option<ActiveFlow<B, T>>,
        flow_storage: &mut FlowBufferStorage<B>,
        linearization_vec: &[u8],
        next_flow_seq: &mut usize,
        PendingFlow { buffer, flow, seed_payload_end, linearization }: PendingFlow<B, T>,
    ) {
        let buffers = match linearization {
            // The buffer is contiguous, so the flow can hold onto it
            // verbatim and defer copying it into the coalescing buffer
            // until something merges into the flow.
            BufferLinearization::Contiguous => {
                ActiveFlowBuffers::Single { buffer, payload_end: seed_payload_end }
            }
            BufferLinearization::Linearized => {
                // The buffer is fragmented and its linearization is in the
                // linearization buffer; move it into this slot's coalescing
                // buffer.
                //
                // Drop any trailing bytes (e.g. link layer padding) from the
                // seed frame; only the packet itself may be coalesced against.
                let FlowBufferStorage { coalescing_vec, coalesced_buffers } = flow_storage;
                coalescing_vec.clear();
                coalescing_vec.extend_from_slice(&linearization_vec[..seed_payload_end]);
                coalesced_buffers.clear();
                coalesced_buffers.push(buffer);
                ActiveFlowBuffers::Coalesced
            }
        };

        let seq = *next_flow_seq;
        *next_flow_seq += 1;
        assert!(slot.replace(ActiveFlow { seq, flow, buffers }).is_none());
    }

    /// Takes the oldest active flow, along with its slot's coalescing buffers.
    fn take_oldest_flow<'s>(
        active_flows: &mut [Option<ActiveFlow<B, T>>; MAX_ACTIVE_FLOWS],
        flow_buffers: &'s mut [FlowBufferStorage<B>; MAX_ACTIVE_FLOWS],
    ) -> Option<(ActiveFlow<B, T>, &'s mut FlowBufferStorage<B>)> {
        let (slot, flow_storage) = active_flows
            .iter_mut()
            .zip(flow_buffers.iter_mut())
            .filter(|(slot, _)| slot.is_some())
            .min_by_key(|(slot, _)| slot.as_ref().map(|flow| flow.seq))?;
        Some((slot.take()?, flow_storage))
    }
}

impl<'a, I, B, T> Drop for GroIter<'a, I, B, T> {
    fn drop(&mut self) {
        self.storage.clear();
    }
}

enum ProcessingResult<'a, B, T, O> {
    Continue,
    Return(GroOutputItem<'a, B, T, O>),
}

impl<'a, I, B, T> GroIter<'a, I, B, T>
where
    B: MaybeContiguousBuffer,
    T: GroBufferDestination,
    I: Iterator<Item = GroInputItem<B, T>>,
{
    /// Advances the iterator and returns the next GRO output item.
    pub fn next<'b>(&'b mut self) -> Option<GroOutputItem<'b, B, T, alloc::vec::Drain<'b, B>>> {
        // Copy the counters reference out so it can be used while the returned
        // item still borrows `self`.
        let counters = self.counters;
        let item = self.next_inner();
        if item.is_some() {
            counters.output_frames.increment();
        }
        item
    }

    fn next_inner<'b>(&'b mut self) -> Option<GroOutputItem<'b, B, T, alloc::vec::Drain<'b, B>>> {
        loop {
            if let Some(i) = self.pending_item.take() {
                match self.process_pending(i) {
                    ProcessingResult::Continue => continue,
                    ProcessingResult::Return(out) => return Some(out),
                };
            }
            if let Some(i) = self.iter.next() {
                match self.process_input(i) {
                    ProcessingResult::Continue => continue,
                    ProcessingResult::Return(out) => return Some(out),
                };
            }
            if let Some((f, flow_storage)) =
                Self::take_oldest_flow(&mut self.active_flows, &mut self.storage.flow_buffers)
            {
                return Some(flow_storage.build_output(f));
            }
            return None;
        }
    }

    fn process_pending<'b>(
        &'b mut self,
        pending: PendingItem<B, T>,
    ) -> ProcessingResult<'b, B, T, alloc::vec::Drain<'b, B>> {
        let Self { storage, active_flows, next_flow_seq, .. } = self;
        let GroBufferStorage { flow_buffers, linearization_vec } = &mut **storage;
        match pending {
            PendingItem::NewFlow(pending) => {
                let (slot, flow_storage) = active_flows
                    .iter_mut()
                    .zip(flow_buffers.iter_mut())
                    .find(|(slot, _)| slot.is_none())
                    .expect("a flow was just flushed to make room for the pending flow");
                Self::insert_new_flow(
                    slot,
                    flow_storage,
                    linearization_vec,
                    next_flow_seq,
                    pending,
                );
                ProcessingResult::Continue
            }
            PendingItem::Flush(pending) => {
                let PendingFlush { buffer, target, linearization, checksum_offload } = pending;

                let buffers = match linearization {
                    BufferLinearization::Contiguous => GroOutputBuffers::Contiguous(buffer),
                    BufferLinearization::Linearized => {
                        GroOutputBuffers::Linearized { buffer, slice: linearization_vec }
                    }
                };
                ProcessingResult::Return(GroOutputItem {
                    target,
                    checksum_offload,
                    gso_info: None,
                    buffers,
                })
            }
        }
    }

    /// Processes a GRO input item and returns the action to be taken as a
    /// result of the processing.
    fn process_input<'b>(
        &'b mut self,
        item: GroInputItem<B, T>,
    ) -> ProcessingResult<'b, B, T, alloc::vec::Drain<'b, B>> {
        let Self {
            storage, counters, active_flows, next_flow_seq, pending_item, protocols, ..
        } = self;
        let GroBufferStorage { flow_buffers, linearization_vec } = &mut **storage;
        let GroInputItem { mut buffer, target, checksum_offload } = item;

        counters.input_frames.increment();
        linearization_vec.clear();
        let buffer_slice = buffer
            .linearized(Some(&mut *linearization_vec))
            .expect("must be `Some` if linearization vec is provided");
        let linearization = match &buffer_slice {
            BufferSlice::Contiguous(_) => BufferLinearization::Contiguous,
            BufferSlice::Linearized(_) => BufferLinearization::Linearized,
        };

        // Implemented as a macro rather than a function or closure because
        // passing `buffer` and `buffer_slice` across a call boundary causes the
        // borrow checker to reject moving `buffer` while it is borrowed by
        // `buffer_slice`. Expanding the pattern match inline allows the borrow
        // to be dropped before moving `buffer` in the `Contiguous` arm.
        macro_rules! return_single_buffer {
            ($csum_offload:expr) => {{
                let buffers = match buffer_slice {
                    BufferSlice::Contiguous(_) => GroOutputBuffers::Contiguous(buffer),
                    BufferSlice::Linearized(slice) => {
                        GroOutputBuffers::Linearized { buffer, slice }
                    }
                };
                return ProcessingResult::Return(GroOutputItem {
                    target,
                    checksum_offload: $csum_offload,
                    gso_info: None,
                    buffers,
                });
            }};
        }

        if *protocols == GroTransportProtocolConfig::none() {
            return_single_buffer!(checksum_offload);
        }

        let mut context = NetworkParsingContext::new(checksum_offload);
        let parsed = GroPacket::parse(buffer_slice.as_slice(), &target, *protocols, &mut context);
        // Note: even if `parse` failed to produce a GRO-eligible packet, it may
        // still have verified the transport checksum so we build the output
        // offloading indication prior to checking the parse result.
        let checksum_offload = build_csum_offload_output(checksum_offload, &context);
        let parsed = match parsed {
            Some(p) => p,
            None => return_single_buffer!(checksum_offload),
        };

        let flush_if_not_merged = parsed.flush_if_not_merged(buffer_slice.as_slice().len());
        let matching = active_flows.iter_mut().zip(flow_buffers.iter_mut()).find_map(
            |(slot, flow_storage)| {
                slot.take_if(|f| {
                    f.matches(&flow_storage.coalescing_vec, &target, &parsed, checksum_offload)
                })
                .map(|active| (active, slot, flow_storage))
            },
        );

        let Some((mut active, slot, flow_storage)) = matching else {
            // The buffer didn't match any active flow, so it was not merged.
            // Insert it as a new active flow (evicting the oldest flow if the
            // cache is full) unless the buffer must be flushed immediately, in
            // which case we just keep the active flows as-is.
            //
            // Note that while this may result in packet re-ordering across
            // separate flows, it will still preserve ordering within any given
            // flow. This is consistent with Linux's implementation of GRO.

            if flush_if_not_merged {
                return_single_buffer!(checksum_offload);
            }

            let seed_payload_end = parsed.payload_end();
            let flow = GroFlow::new(target, parsed, checksum_offload);
            let pending_flow = PendingFlow { buffer, flow, seed_payload_end, linearization };

            if let Some((free_slot, flow_storage)) = active_flows
                .iter_mut()
                .zip(flow_buffers.iter_mut())
                .find(|(slot, _)| slot.is_none())
            {
                Self::insert_new_flow(
                    free_slot,
                    flow_storage,
                    linearization_vec,
                    next_flow_seq,
                    pending_flow,
                );
                return ProcessingResult::Continue;
            }

            counters.flow_evictions.increment();
            let (evicted, flow_storage) = Self::take_oldest_flow(active_flows, flow_buffers)
                .expect("all flow slots are occupied");
            *pending_item = Some(PendingItem::NewFlow(pending_flow));
            return ProcessingResult::Return(flow_storage.build_output(evicted));
        };

        if active.can_coalesce(flow_storage.coalescing_vec.len(), &parsed) {
            let coalesce_result = active.coalesce(parsed, flow_storage);

            flow_storage.coalesced_buffers.push(buffer);

            match coalesce_result {
                CoalesceResult::Flush => {
                    ProcessingResult::Return(flow_storage.build_output(active))
                }
                CoalesceResult::Continue => {
                    *slot = Some(active);
                    ProcessingResult::Continue
                }
            }
        } else {
            // The buffer matched an active flow but could not be merged into
            // it, so that active flow is flushed. The buffer is flushed as well
            // if it must be; otherwise it becomes a new active flow.

            let pending = if flush_if_not_merged {
                PendingItem::Flush(PendingFlush { buffer, target, linearization, checksum_offload })
            } else {
                let seed_payload_end = parsed.payload_end();
                let flow = GroFlow::new(target, parsed, checksum_offload);
                PendingItem::NewFlow(PendingFlow { buffer, flow, seed_payload_end, linearization })
            };
            *pending_item = Some(pending);
            ProcessingResult::Return(flow_storage.build_output(active))
        }
    }
}

#[cfg(any(test, feature = "testutils"))]
pub(crate) mod testutil {
    /// The maximum number of concurrent flows tracked by GRO.
    pub const GRO_MAX_ACTIVE_FLOWS: usize = super::MAX_ACTIVE_FLOWS;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use alloc::vec;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use net_declare::{net_ip_v4, net_ip_v6, net_mac};
    use net_types::ip::{IpAddr, Ipv4, Ipv6};
    use netstack3_base::{CounterCollection as _, NetworkSerializationContext};
    use packet::{Buf, InnerPacketBuilder, NestableSerializer as _, Serializer};
    use packet_formats::arp::{ArpOp, ArpPacketBuilder};
    use packet_formats::ethernet::{EtherType, EthernetFrameBuilder};
    use packet_formats::ip::{FragmentOffset, IpExt, IpProto, Ipv4Proto, Ipv6ExtHdrType};
    use packet_formats::ipv4::options::Ipv4Option;
    use packet_formats::ipv4::{Ipv4PacketBuilder, Ipv4PacketBuilderWithOptions};
    use packet_formats::ipv6::ext_hdrs::{
        ExtensionHeaderOptionAction, HopByHopOption, HopByHopOptionData,
    };
    use packet_formats::ipv6::{
        IPV6_PAYLOAD_LEN_BYTE_RANGE, Ipv6PacketBuilder, Ipv6PacketBuilderWithFragmentHeader,
        Ipv6PacketBuilderWithHbhOptions,
    };
    use packet_formats::tcp::options::{TcpOptionsBuilder, TimestampOption};
    use packet_formats::tcp::{TcpSegmentBuilder, TcpSegmentBuilderWithOptions};
    use packet_formats::udp::UdpPacketBuilder;
    use test_case::test_case;

    impl GroBufferDestination for GroFrameType {
        fn frame_type(&self) -> GroFrameType {
            *self
        }
    }

    /// A buffer that records how GRO used it.
    #[derive(Debug)]
    struct TrackedBuffer {
        buf: Vec<u8>,
        contiguous: bool,
        dropped: Arc<AtomicBool>,
        linearized_count: Arc<AtomicUsize>,
    }

    impl TrackedBuffer {
        fn new(buf: Vec<u8>, contiguous: bool) -> Self {
            Self {
                buf,
                contiguous,
                dropped: Arc::new(AtomicBool::new(false)),
                linearized_count: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// Returns a handle reporting whether this buffer has been dropped.
        fn dropped(&self) -> Arc<AtomicBool> {
            self.dropped.clone()
        }

        /// Returns a handle to the number of times this buffer has been
        /// linearized.
        fn linearized_count(&self) -> Arc<AtomicUsize> {
            self.linearized_count.clone()
        }
    }

    impl Drop for TrackedBuffer {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl MaybeContiguousBuffer for TrackedBuffer {
        fn linearized<'a, 'b>(
            &'a mut self,
            storage: Option<&'b mut Vec<u8>>,
        ) -> Option<BufferSlice<'a, 'b>> {
            if self.contiguous {
                Some(BufferSlice::Contiguous(&mut self.buf[..]))
            } else {
                let storage = storage?;
                let _: usize = self.linearized_count.fetch_add(1, Ordering::SeqCst);
                let frame_length = self.buf.len();
                if storage.len() < frame_length {
                    storage.resize(frame_length, 0);
                }
                let slice = &mut storage[..frame_length];
                slice.copy_from_slice(&self.buf);
                Some(BufferSlice::Linearized(slice))
            }
        }

        fn as_contiguous(&self) -> Option<&[u8]> {
            self.contiguous.then_some(&self.buf[..])
        }
    }

    /// GRO disabled for all protocols.
    const NO_GRO: GroTransportProtocolConfig = GroTransportProtocolConfig::none();
    /// GRO enabled for TCP only.
    const TCP_GRO: GroTransportProtocolConfig =
        GroTransportProtocolConfig { tcp: true, udp: false };
    /// GRO enabled for UDP only.
    const UDP_GRO: GroTransportProtocolConfig =
        GroTransportProtocolConfig { tcp: false, udp: true };
    /// GRO enabled for both TCP and UDP.
    const ALL_GRO: GroTransportProtocolConfig = GroTransportProtocolConfig { tcp: true, udp: true };

    /// Wraps `buffer` in an Ethernet GRO input item.
    fn input_item(buffer: TrackedBuffer) -> GroInputItem<TrackedBuffer, GroFrameType> {
        GroInputItem {
            buffer,
            target: GroFrameType::Ethernet,
            checksum_offload: ChecksumRxOffloading::FullyOffloaded,
        }
    }

    #[test]
    fn process_gro_handles_fragmented() {
        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = vec![
            GroInputItem {
                buffer: TrackedBuffer::new(vec![1, 2, 3], true),
                target: GroFrameType::Ethernet,
                checksum_offload: ChecksumRxOffloading::FullyOffloaded,
            },
            GroInputItem {
                buffer: TrackedBuffer::new(vec![4, 5, 6], false),
                target: GroFrameType::Ethernet,
                checksum_offload: ChecksumRxOffloading::FullyOffloaded,
            },
        ];

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut output = Vec::new();
        let mut gro = storage.coalesce(items.into_iter(), NO_GRO, &counters);
        while let Some(mut item) = gro.next() {
            output.push(item.buffers.slice_mut().to_vec());
        }

        assert_eq!(output, vec![vec![1, 2, 3], vec![4, 5, 6]]);
    }

    const SRC_MAC: Mac = net_mac!("00:11:22:33:44:55");
    const DST_MAC: Mac = net_mac!("66:77:88:99:aa:bb");
    const SRC_IP_V4: Ipv4Addr = net_ip_v4!("192.168.0.1");
    const DST_IP_V4: Ipv4Addr = net_ip_v4!("192.168.0.2");
    const SRC_IP_V6: Ipv6Addr = net_ip_v6!("2001:db8::1");
    const DST_IP_V6: Ipv6Addr = net_ip_v6!("2001:db8::2");

    /// A transport-over-IP frame to feed to GRO.
    ///
    /// Construct with [`frame_spec`], [`tcp_v4`], [`tcp_v6`], [`udp_v4`], or
    /// [`udp_v6`] and override any fields of interest with struct update
    /// syntax.
    #[derive(Clone, Debug)]
    struct FrameSpec {
        /// The IP version to emit, along with its version-specific fields.
        ip: IpSpec,
        /// The transport protocol to emit, along with its protocol-specific fields.
        transport: TransportSpec,
        /// The TTL for IPv4, or the hop limit for IPv6.
        ttl: u8,
        dscp_and_ecn: DscpAndEcn,
        /// IPv6 only: emits a Hop-by-Hop Options extension header carrying a
        /// Router Alert option with this value when set.
        router_alert: Option<u16>,
        /// The minimum Ethernet body length, used to force link layer padding.
        min_body_len: usize,
        payload: &'static [u8],
        /// Whether the frame is presented to GRO as a contiguous buffer.
        contiguous: bool,
    }

    /// The IP-version-specific fields of a [`FrameSpec`].
    #[derive(Clone, Copy, Debug)]
    enum IpSpec {
        V4 { df: bool, id: u16 },
        V6 { flowlabel: u32 },
    }

    /// The transport-protocol-specific fields of a [`FrameSpec`].
    #[derive(Clone, Copy, Debug)]
    enum TransportSpec {
        Tcp(TcpSegmentSpec),
        Udp(UdpDatagramSpec),
    }

    impl From<TcpSegmentSpec> for TransportSpec {
        fn from(spec: TcpSegmentSpec) -> Self {
            Self::Tcp(spec)
        }
    }

    impl From<UdpDatagramSpec> for TransportSpec {
        fn from(spec: UdpDatagramSpec) -> Self {
            Self::Udp(spec)
        }
    }

    /// The TCP-specific fields of a [`FrameSpec`].
    #[derive(Clone, Copy, Debug)]
    struct TcpSegmentSpec {
        seq: u32,
        ack: u32,
        win: u16,
        psh: bool,
        fin: bool,
        syn: bool,
        rst: bool,
        urg: bool,
        /// Emits a TCP timestamp option with this TSval when set.
        timestamp: Option<u32>,
    }

    fn v4() -> IpSpec {
        IpSpec::V4 { df: false, id: 0 }
    }

    fn v6() -> IpSpec {
        IpSpec::V6 { flowlabel: 0 }
    }

    fn tcp(seq: u32) -> TcpSegmentSpec {
        TcpSegmentSpec {
            seq,
            ack: 1000,
            win: 64240,
            psh: false,
            fin: false,
            syn: false,
            rst: false,
            urg: false,
            timestamp: None,
        }
    }

    /// The UDP-specific fields of a [`FrameSpec`].
    #[derive(Clone, Copy, Debug)]
    struct UdpDatagramSpec {
        src_port: NonZeroU16,
        /// Whether to emit a computed UDP checksum (only IPv4 allows omitting it).
        checksummed: bool,
        /// Trailing bytes appended after the UDP datagram inside the IP payload.
        trailing_ip_padding: &'static [u8],
    }

    impl Default for UdpDatagramSpec {
        fn default() -> Self {
            Self { src_port: TEST_SRC_PORT, checksummed: true, trailing_ip_padding: &[] }
        }
    }

    fn frame_spec(
        ip: IpSpec,
        transport: impl Into<TransportSpec>,
        payload: &'static [u8],
    ) -> FrameSpec {
        FrameSpec {
            ip,
            transport: transport.into(),
            ttl: 64,
            dscp_and_ecn: DscpAndEcn::default(),
            router_alert: None,
            min_body_len: 0,
            payload,
            contiguous: true,
        }
    }

    /// Returns a default IPv4 TCP frame carrying `payload` at `seq`.
    fn tcp_v4(seq: u32, payload: &'static [u8]) -> FrameSpec {
        frame_spec(v4(), tcp(seq), payload)
    }

    /// Returns a default IPv6 TCP frame carrying `payload` at `seq` with a
    /// Hop-by-Hop Options extension header carrying a Router Alert option with
    /// value `router_alert`.
    fn tcp_v6_hbh(seq: u32, router_alert: u16, payload: &'static [u8]) -> FrameSpec {
        FrameSpec { router_alert: Some(router_alert), ..tcp_v6(seq, payload) }
    }

    /// Returns a default IPv6 TCP frame carrying `payload` at `seq`.
    fn tcp_v6(seq: u32, payload: &'static [u8]) -> FrameSpec {
        frame_spec(v6(), tcp(seq), payload)
    }

    /// Returns a default IPv4 UDP frame carrying `payload`.
    fn udp_v4(payload: &'static [u8]) -> FrameSpec {
        frame_spec(v4(), UdpDatagramSpec::default(), payload)
    }

    /// Returns a default IPv6 UDP frame carrying `payload`.
    fn udp_v6(payload: &'static [u8]) -> FrameSpec {
        frame_spec(v6(), UdpDatagramSpec::default(), payload)
    }

    fn serialize_tcp<A: IpAddress>(
        TcpSegmentSpec { seq, ack, win, psh, fin, syn, rst, urg, timestamp }: TcpSegmentSpec,
        src: A,
        dst: A,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut tcp =
            TcpSegmentBuilder::new(src, dst, TEST_SRC_PORT, TEST_DST_PORT, seq, Some(ack), win);
        tcp.psh(psh);
        tcp.fin(fin);
        tcp.syn(syn);
        tcp.rst(rst);
        tcp.urg(urg);
        let body = Buf::new(payload.to_vec(), ..);
        match timestamp {
            None => body
                .wrap_in(tcp)
                .serialize_vec_outer(&mut NetworkSerializationContext::default())
                .unwrap()
                .unwrap_b()
                .into_inner(),
            Some(ts_val) => {
                let options = TcpOptionsBuilder {
                    timestamp: Some(TimestampOption::new(ts_val, 0)),
                    ..Default::default()
                };
                let tcp = TcpSegmentBuilderWithOptions::new(tcp, options).unwrap();
                body.wrap_in(tcp)
                    .serialize_vec_outer(&mut NetworkSerializationContext::default())
                    .unwrap()
                    .unwrap_b()
                    .into_inner()
            }
        }
    }

    fn serialize_udp<A: IpAddress>(
        UdpDatagramSpec { src_port, checksummed, trailing_ip_padding }: UdpDatagramSpec,
        src: A,
        dst: A,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut udp_bytes = if checksummed {
            let udp = UdpPacketBuilder::new(src, dst, Some(src_port), TEST_DST_PORT);
            Buf::new(payload.to_vec(), ..)
                .wrap_in(udp)
                .serialize_vec_outer(&mut NetworkSerializationContext::default())
                .unwrap()
                .unwrap_b()
                .into_inner()
        } else {
            let (IpAddr::V4(src), IpAddr::V4(dst)) = (src.into(), dst.into()) else {
                panic!("only IPv4 allows omitting the UDP checksum");
            };
            let udp = UdpPacketBuilder::new_unchecksummed(src, dst, Some(src_port), TEST_DST_PORT);
            Buf::new(payload.to_vec(), ..)
                .wrap_in(udp)
                .serialize_vec_outer(&mut NetworkSerializationContext::default())
                .unwrap()
                .unwrap_b()
                .into_inner()
        };
        udp_bytes.extend_from_slice(trailing_ip_padding);
        udp_bytes
    }

    fn serialize_transport<A: IpAddress>(
        transport: TransportSpec,
        src: A,
        dst: A,
        payload: &[u8],
    ) -> Vec<u8> {
        match transport {
            TransportSpec::Tcp(spec) => serialize_tcp(spec, src, dst, payload),
            TransportSpec::Udp(spec) => serialize_udp(spec, src, dst, payload),
        }
    }

    fn serialize_ip_frame<B: packet::PacketBuilder<NetworkSerializationContext>>(
        transport_bytes: Vec<u8>,
        ip_builder: B,
        ethertype: EtherType,
        min_body_len: usize,
    ) -> Vec<u8> {
        Buf::new(transport_bytes, ..)
            .wrap_in(ip_builder)
            .wrap_in(EthernetFrameBuilder::new(SRC_MAC, DST_MAC, ethertype, min_body_len))
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .map_err(|(err, _serializer)| err)
            .unwrap()
            .unwrap_b()
            .into_inner()
    }

    impl FrameSpec {
        /// Serializes this spec into an Ethernet frame.
        fn build(&self) -> Vec<u8> {
            let FrameSpec {
                ip: ip_spec,
                transport,
                ttl,
                dscp_and_ecn,
                router_alert,
                min_body_len,
                payload,
                contiguous: _,
            } = *self;

            let proto = match transport {
                TransportSpec::Tcp(_) => IpProto::Tcp,
                TransportSpec::Udp(_) => IpProto::Udp,
            };

            match ip_spec {
                IpSpec::V4 { df, id } => {
                    let transport_bytes =
                        serialize_transport(transport, SRC_IP_V4, DST_IP_V4, payload);
                    let mut ip = Ipv4PacketBuilder::new(SRC_IP_V4, DST_IP_V4, ttl, proto.into());
                    ip.dscp_and_ecn(dscp_and_ecn);
                    ip.df_flag(df);
                    ip.id(id);
                    serialize_ip_frame(transport_bytes, ip, EtherType::Ipv4, min_body_len)
                }
                IpSpec::V6 { flowlabel } => {
                    let transport_bytes =
                        serialize_transport(transport, SRC_IP_V6, DST_IP_V6, payload);
                    let mut ip = Ipv6PacketBuilder::new(SRC_IP_V6, DST_IP_V6, ttl, proto.into());
                    ip.dscp_and_ecn(dscp_and_ecn);
                    ip.flowlabel(flowlabel);
                    match router_alert {
                        None => {
                            serialize_ip_frame(transport_bytes, ip, EtherType::Ipv6, min_body_len)
                        }
                        Some(data) => {
                            let hbh_opt = [HopByHopOption {
                                action: ExtensionHeaderOptionAction::SkipAndContinue,
                                mutable: false,
                                data: HopByHopOptionData::RouterAlert { data },
                            }];
                            let ip = Ipv6PacketBuilderWithHbhOptions::new(ip, &hbh_opt).unwrap();
                            serialize_ip_frame(transport_bytes, ip, EtherType::Ipv6, min_body_len)
                        }
                    }
                }
            }
        }
    }

    /// Runs GRO over `frames` and returns the frames it emits along with their
    /// GSO metadata.
    fn run_gro(
        frames: &[FrameSpec],
        protocols: GroTransportProtocolConfig,
    ) -> Vec<(Vec<u8>, Option<GsoInfo>)> {
        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = frames
            .iter()
            .map(|spec| input_item(TrackedBuffer::new(spec.build(), spec.contiguous)))
            .collect();

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut output = Vec::new();
        let mut gro = storage.coalesce(items.into_iter(), protocols, &counters);
        while let Some(mut item) = gro.next() {
            output.push((item.buffers.slice_mut().to_vec(), item.gso_info));
        }
        output
    }

    #[test]
    fn gro_counters() {
        let flow_v6 = |flowlabel: u32, seq: u32, payload: &'static [u8]| FrameSpec {
            ip: IpSpec::V6 { flowlabel },
            ..tcp_v6(seq, payload)
        };
        let max_flows = u32::try_from(MAX_ACTIVE_FLOWS).unwrap();

        // Fill all `MAX_ACTIVE_FLOWS` slots in the flow cache.
        let mut frames: Vec<FrameSpec> = (0..max_flows).map(|i| flow_v6(i, 100, b"a1")).collect();
        frames.extend([
            // Merged into the oldest active flow (flow 0).
            flow_v6(0, 102, b"a2"),
            // Doesn't match any active flow, but is flushed immediately since
            // it carries no payload, so it doesn't evict any active flow.
            flow_v6(max_flows, 200, b""),
            // Cache is full, so this evicts the oldest active flow (flow 0).
            flow_v6(max_flows, 200, b"b1"),
            // Merged into the newly inserted flow (`max_flows`).
            flow_v6(max_flows, 202, b"b2"),
            // Cache is full, so re-introducing flow 0 evicts the next oldest
            // active flow (flow 1).
            flow_v6(0, 104, b"a3"),
        ]);
        let to_items = |frames: &[FrameSpec]| -> Vec<GroInputItem<TrackedBuffer, GroFrameType>> {
            frames
                .iter()
                .map(|spec| input_item(TrackedBuffer::new(spec.build(), spec.contiguous)))
                .collect()
        };

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        // A single-frame batch is counted even though GRO is skipped for it.
        for batch in [to_items(&frames), to_items(&[tcp_v4(106, b"a4")])] {
            let mut gro = storage.coalesce(batch.into_iter(), TCP_GRO, &counters);
            while let Some(_item) = gro.next() {}
        }

        let max_flows_u64 = u64::from(max_flows);
        assert_eq!(
            counters.cast::<u64>(),
            GroCounters {
                batches: 2,
                input_frames: max_flows_u64 + 6,
                output_frames: max_flows_u64 + 4,
                flow_evictions: 2,
            }
        );
    }

    // A fragmented newcomer is linearized straight into the coalescing buffers
    // of the slot freed by evicting the oldest flow.
    #[test_case(true; "contiguous_newcomer")]
    #[test_case(false; "fragmented_newcomer")]
    fn gro_multiflow_cache_and_eviction(newcomer_contiguous: bool) {
        let flow_v6 = |flowlabel: u32, seq: u32, payload: &'static [u8], contiguous: bool| {
            FrameSpec { ip: IpSpec::V6 { flowlabel }, contiguous, ..tcp_v6(seq, payload) }
        };
        let max_flows = u32::try_from(MAX_ACTIVE_FLOWS).unwrap();

        // Interleave two segments across `MAX_ACTIVE_FLOWS` concurrent flows,
        // alternating contiguous and fragmented buffers. All flows should
        // coalesce without any evictions.
        let mut frames = Vec::new();
        for i in 0..max_flows {
            frames.push(flow_v6(i, 100, b"first ", i % 2 == 0));
        }
        for i in 0..max_flows {
            frames.push(flow_v6(i, 106, b"second", i % 2 == 1));
        }
        // Now introduce a `(MAX_ACTIVE_FLOWS + 1)`-th flow, which must evict the
        // oldest flow (flow 0) while leaving flows `1..max_flows` active.
        frames.push(flow_v6(max_flows, 100, b"new ", newcomer_contiguous));
        // Merge another segment into flow 1 (still active) and into `max_flows`.
        frames.push(flow_v6(1, 112, b" third", true));
        frames.push(flow_v6(max_flows, 104, b"flow", false));

        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = frames
            .iter()
            .map(|spec| input_item(TrackedBuffer::new(spec.build(), spec.contiguous)))
            .collect();

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut output = Vec::new();
        let mut gro = storage.coalesce(items.into_iter(), TCP_GRO, &counters);
        while let Some(mut item) = gro.next() {
            let parsed = parse_frame(item.buffers.slice_mut());
            let IpFlowId::Ipv6(Ipv6FlowId { flowlabel, .. }) = parsed.flow_id.ip else {
                panic!("expected IPv6 packet");
            };
            let tcp = parsed.transport.unwrap_tcp();
            output.push((flowlabel, tcp.body().to_vec()));
        }
        drop(gro);

        assert_eq!(counters.flow_evictions.get(), 1);
        assert_eq!(output.len(), MAX_ACTIVE_FLOWS + 1);
        // Flow 0 was evicted first, followed by flows 1..=max_flows in
        // oldest-first order at the end of the batch.
        assert_eq!(output[0], (0, b"first second".to_vec()));
        assert_eq!(output[1], (1, b"first second third".to_vec()));
        for i in 2..max_flows {
            assert_eq!(output[usize::try_from(i).unwrap()], (i, b"first second".to_vec()));
        }
        assert_eq!(output[MAX_ACTIVE_FLOWS], (max_flows, b"new flow".to_vec()));
    }

    #[test]
    fn gro_single_flow_flush_frees_slot_without_evicting_others() {
        let flow_v6 = |flowlabel: u32, seq: u32, payload: &'static [u8], psh: bool| {
            frame_spec(IpSpec::V6 { flowlabel }, TcpSegmentSpec { psh, ..tcp(seq) }, payload)
        };
        let max_flows = u32::try_from(MAX_ACTIVE_FLOWS).unwrap();

        // Fill all `MAX_ACTIVE_FLOWS` slots.
        let mut frames: Vec<FrameSpec> =
            (0..max_flows).map(|i| flow_v6(i, 100, b"part1 ", false)).collect();
        // Flush flow 3 immediately via PSH, freeing its slot in the cache.
        frames.push(flow_v6(3, 106, b"part2.", true));
        // Insert a new flow (`max_flows`); since flow 3's slot was freed, this
        // must not evict any of the other active flows.
        frames.push(flow_v6(max_flows, 100, b"new1 ", false));
        frames.push(flow_v6(max_flows, 105, b"new2.", false));
        // Merge second segments into all remaining original flows.
        for i in (0..max_flows).filter(|&i| i != 3) {
            frames.push(flow_v6(i, 106, b"part2.", false));
        }

        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = frames
            .iter()
            .map(|spec| input_item(TrackedBuffer::new(spec.build(), spec.contiguous)))
            .collect();

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut output = Vec::new();
        let mut gro = storage.coalesce(items.into_iter(), TCP_GRO, &counters);
        while let Some(mut item) = gro.next() {
            let parsed = parse_frame(item.buffers.slice_mut());
            let IpFlowId::Ipv6(Ipv6FlowId { flowlabel, .. }) = parsed.flow_id.ip else {
                panic!("expected IPv6 packet");
            };
            let tcp = parsed.transport.unwrap_tcp();
            output.push((flowlabel, tcp.body().to_vec()));
        }
        drop(gro);

        assert_eq!(counters.flow_evictions.get(), 0);
        assert_eq!(output.len(), MAX_ACTIVE_FLOWS + 1);
        // Flow 3 was flushed mid-batch when the PSH segment arrived.
        assert_eq!(output[0], (3, b"part1 part2.".to_vec()));
        // The remaining flows are flushed at the end of the batch in
        // oldest-first order.
        let expected_order: Vec<u32> = (0..max_flows).filter(|&i| i != 3).collect();
        for (idx, flowlabel) in expected_order.into_iter().enumerate() {
            assert_eq!(output[idx + 1], (flowlabel, b"part1 part2.".to_vec()));
        }
        assert_eq!(output[MAX_ACTIVE_FLOWS], (max_flows, b"new1 new2.".to_vec()));
    }

    /// Parses `frame` as a GRO packet, verifying its checksum.
    #[track_caller]
    fn parse_frame(frame: &[u8]) -> GroPacket<'_> {
        GroPacket::parse(
            frame,
            &GroFrameType::Ethernet,
            ALL_GRO,
            &mut NetworkParsingContext::new(ChecksumRxOffloading::Offloaded(None)),
        )
        .expect("frame is a valid GRO packet")
    }

    #[test_case(
        vec![tcp_v4(100, b"hello "), tcp_v4(106, b"world")],
        vec![b"hello world"]; "coalesces_contiguous")]
    #[test_case(
        vec![
            FrameSpec { contiguous: false, ..tcp_v4(100, b"foo ") },
            FrameSpec { contiguous: false, ..tcp_v4(104, b"bar") },
        ],
        vec![b"foo bar"]; "coalesces_fragmented")]
    #[test_case(
        vec![tcp_v4(100, b"contig "), FrameSpec { contiguous: false, ..tcp_v4(107, b"frag") }],
        vec![b"contig frag"]; "coalesces_contiguous_then_fragmented")]
    #[test_case(
        vec![FrameSpec { contiguous: false, ..tcp_v4(100, b"single") }],
        vec![b"single"]; "lone_fragmented_frame_is_emitted")]
    #[test_case(
        vec![tcp_v4(100, b"first "), tcp_v4(106, b"second"), tcp_v4(112, b"third")],
        vec![b"first secondthird"]; "coalesces_three_frames")]
    #[test_case(
        vec![
            tcp_v6(200, b"ipv6_1"),
            frame_spec(v6(), TcpSegmentSpec { psh: true, ..tcp(206) }, b"ipv6_2"),
        ],
        vec![b"ipv6_1ipv6_2"]; "coalesces_ipv6")]
    #[test_case(
        vec![tcp_v4(100, b"a1"), tcp_v6(200, b"b1"), tcp_v4(102, b"a2"), tcp_v6(202, b"b2")],
        vec![b"a1a2", b"b1b2"]; "interleaved_flows_coalesce")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { ack: 1000, ..tcp(100) }, b"ack1000 "),
            frame_spec(v4(), TcpSegmentSpec { ack: 2000, ..tcp(108) }, b"ack2000"),
        ],
        vec![b"ack1000 ", b"ack2000"]; "ack_mismatch_flushes")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { win: 64240, ..tcp(100) }, b"win64k "),
            frame_spec(v4(), TcpSegmentSpec { win: 32120, ..tcp(107) }, b"win32k"),
        ],
        vec![b"win64k ", b"win32k"]; "window_mismatch_flushes")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { timestamp: Some(1), ..tcp(100) }, b"opt1"),
            frame_spec(v4(), TcpSegmentSpec { timestamp: Some(1), ..tcp(104) }, b"opt2"),
        ],
        vec![b"opt1opt2"]; "matching_options_coalesce")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { timestamp: Some(1), ..tcp(100) }, b"opt1"),
            frame_spec(v4(), TcpSegmentSpec { timestamp: Some(2), ..tcp(104) }, b"mismatch"),
        ],
        vec![b"opt1", b"mismatch"]; "options_mismatch_flushes")]
    #[test_case(
        vec![
            FrameSpec { ttl: 64, ..tcp_v4(100, b"ttl64 ") },
            FrameSpec { ttl: 63, ..tcp_v4(106, b"ttl63") },
        ],
        vec![b"ttl64 ", b"ttl63"]; "ttl_mismatch_flushes")]
    #[test_case(
        vec![
            FrameSpec { ip: IpSpec::V4 { df: true, id: 0 }, ..tcp_v4(100, b"df1 ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 0 }, ..tcp_v4(104, b"df0") },
        ],
        vec![b"df1 ", b"df0"]; "df_flag_mismatch_flushes")]
    #[test_case(
        vec![
            FrameSpec { dscp_and_ecn: DscpAndEcn::new(1, 0), ..tcp_v4(100, b"ecn1 ") },
            FrameSpec { dscp_and_ecn: DscpAndEcn::new(2, 0), ..tcp_v4(105, b"ecn2") },
        ],
        vec![b"ecn1 ", b"ecn2"]; "dscp_ecn_mismatch_flushes")]
    #[test_case(
        vec![
            FrameSpec { ttl: 64, ..tcp_v6(200, b"hop64 ") },
            FrameSpec { ttl: 63, ..tcp_v6(206, b"hop63") },
        ],
        vec![b"hop64 ", b"hop63"]; "hop_limit_mismatch_flushes")]
    #[test_case(
        vec![
            FrameSpec { ip: IpSpec::V6 { flowlabel: 123 }, ..tcp_v6(200, b"lbl1 ") },
            FrameSpec { ip: IpSpec::V6 { flowlabel: 456 }, ..tcp_v6(205, b"lbl2") },
        ],
        vec![b"lbl1 ", b"lbl2"]; "flowlabel_mismatch_flushes")]
    #[test_case(
        vec![tcp_v4(100, b"seq100 "), tcp_v4(200, b"seq200")],
        vec![b"seq100 ", b"seq200"]; "out_of_order_seq_flushes")]
    #[test_case(
        vec![tcp_v4(100, b"seq100 "), tcp_v4(200, b"seq200"), tcp_v4(206, b"seq206")],
        vec![b"seq100 ", b"seq200seq206"]; "merge_failure_starts_new_flow")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { urg: true, ..tcp(100) }, b"urg "),
            frame_spec(v4(), TcpSegmentSpec { urg: false, ..tcp(104) }, b"normal"),
        ],
        vec![b"urg ", b"normal"]; "urg_flag_flushes")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { urg: true, ..tcp(100) }, b"urg1"),
            frame_spec(v4(), TcpSegmentSpec { urg: true, ..tcp(104) }, b"urg2"),
        ],
        vec![b"urg1", b"urg2"]; "consecutive_urg_flags_flush")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { syn: true, ..tcp(100) }, b"syn1"),
            frame_spec(v4(), TcpSegmentSpec { syn: true, ..tcp(104) }, b"syn2"),
        ],
        vec![b"syn1", b"syn2"]; "syn_flag_flushes")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { rst: true, ..tcp(100) }, b"rst1"),
            frame_spec(v4(), TcpSegmentSpec { rst: true, ..tcp(104) }, b"rst2"),
        ],
        vec![b"rst1", b"rst2"]; "rst_flag_flushes")]
    #[test_case(
        vec![
            FrameSpec { ip: IpSpec::V4 { df: false, id: 42 }, ..tcp_v4(100, b"hello ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 42 }, ..tcp_v4(106, b"world ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 42 }, ..tcp_v4(112, b"again") },
        ],
        vec![b"hello world again"]; "consistent_ipv4_ids_coalesce")]
    #[test_case(
        vec![
            FrameSpec { ip: IpSpec::V4 { df: false, id: 100 }, ..tcp_v4(100, b"hello ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 101 }, ..tcp_v4(106, b"world ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 102 }, ..tcp_v4(112, b"again") },
        ],
        vec![b"hello world again"]; "increasing_ipv4_ids_coalesce")]
    #[test_case(
        vec![
            FrameSpec { ip: IpSpec::V4 { df: false, id: u16::MAX }, ..tcp_v4(100, b"hello ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 0 }, ..tcp_v4(106, b"world") },
        ],
        vec![b"hello world"]; "wrapping_ipv4_ids_coalesce")]
    #[test_case(
        vec![
            FrameSpec { ip: IpSpec::V4 { df: false, id: 100 }, ..tcp_v4(100, b"hello ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 105 }, ..tcp_v4(106, b"world") },
        ],
        vec![b"hello ", b"world"]; "ipv4_id_mismatch_flushes")]
    #[test_case(
        vec![
            FrameSpec { ip: IpSpec::V4 { df: false, id: 100 }, ..tcp_v4(100, b"first ") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 100 }, ..tcp_v4(106, b"second") },
            FrameSpec { ip: IpSpec::V4 { df: false, id: 101 }, ..tcp_v4(112, b"third") },
        ],
        vec![b"first second", b"third"]; "ipv4_id_mode_switch_flushes")]
    #[test_case(
        vec![FrameSpec { min_body_len: 46, ..tcp_v4(100, b"abcd") }, tcp_v4(104, b"e")],
        vec![b"abcde"]; "padded_seed_frame_is_trimmed")]
    #[test_case(
        vec![
            FrameSpec { min_body_len: 46, contiguous: false, ..tcp_v4(100, b"abcd") },
            tcp_v4(104, b"e"),
        ],
        vec![b"abcde"]; "linearized_padded_seed_frame_is_trimmed")]
    #[test_case(
        vec![FrameSpec { min_body_len: 46, ..tcp_v4(100, b"a") }, tcp_v4(101, b"normal")],
        vec![b"a", b"normal"]; "unmerged_padded_frame_is_emitted_verbatim")]
    #[test_case(
        vec![tcp_v4(100, b"first "), FrameSpec { min_body_len: 46, ..tcp_v4(106, b"b") }],
        vec![b"first b"]; "padded_second_frame_is_trimmed")]
    #[test_case(
        vec![FrameSpec { min_body_len: 70, ..tcp_v6(200, b"c") }, tcp_v6(201, b"ipv6_normal")],
        vec![b"c", b"ipv6_normal"]; "unmerged_padded_ipv6_frame_is_emitted_verbatim")]
    #[test_case(
        vec![tcp_v4(100, b"short"), tcp_v4(105, b"longer_1"), tcp_v4(113, b"longer_2")],
        vec![b"short", b"longer_1longer_2"];
        "payload_larger_than_gso_size_flushes_and_seeds_new_flow"
    )]
    #[test_case(
        vec![tcp_v4(100, b"data"), tcp_v4(104, b"")],
        vec![b"data", b""]; "empty_payload_in_active_flow_flushes")]
    #[test_case(
        vec![tcp_v4(100, b"odd"), tcp_v4(103, b"len"), tcp_v4(106, b"tcp")],
        vec![b"oddlentcp"]; "coalesces_odd_length_payloads")]
    #[test_case(
        vec![
            frame_spec(v4(), TcpSegmentSpec { timestamp: Some(1), ..tcp(100) }, b"odd"),
            frame_spec(v4(), TcpSegmentSpec { timestamp: Some(1), ..tcp(103) }, b"opt"),
        ],
        vec![b"oddopt"]; "coalesces_odd_length_payloads_with_options")]
    #[test_case(
        vec![tcp_v4(100, b"first "), tcp_v4(106, b"sub"), tcp_v4(109, b"more")],
        vec![b"first sub", b"more"]; "payload_smaller_than_gso_size_terminates_flow")]
    #[test_case(
        vec![
            tcp_v6_hbh(200, 7, b"ext1 "),
            tcp_v6_hbh(205, 7, b"ext2 "),
            tcp_v6_hbh(210, 7, b"ext3"),
        ],
        vec![b"ext1 ext2 ext3"]; "matching_ipv6_ext_hdrs_coalesce")]
    #[test_case(
        vec![
            FrameSpec { contiguous: false, ..tcp_v6_hbh(200, 7, b"ext1 ") },
            FrameSpec { contiguous: false, ..tcp_v6_hbh(205, 7, b"ext2") },
        ],
        vec![b"ext1 ext2"]; "matching_ipv6_ext_hdrs_coalesce_non_contiguous")]
    #[test_case(
        vec![
            tcp_v6_hbh(200, 7, b"ext7 "),
            tcp_v6_hbh(205, 8, b"ext8 "),
            tcp_v6_hbh(205, 7, b"more "),
            tcp_v6_hbh(210, 8, b"again"),
        ],
        vec![b"ext7 more ", b"ext8 again"]; "ipv6_ext_hdrs_mismatch_is_separate_flow")]
    #[test_case(
        vec![tcp_v6_hbh(200, 7, b"ext "), tcp_v6(204, b"none"), tcp_v6_hbh(204, 7, b"more")],
        vec![b"ext more", b"none"]; "ipv6_ext_hdrs_presence_mismatch_is_separate_flow")]
    fn gro_coalescing(frames: Vec<FrameSpec>, expected: Vec<&'static [u8]>) {
        let output = run_gro(&frames, TCP_GRO);
        assert_eq!(output.len(), expected.len(), "wrong number of frames emitted");

        for (index, ((frame, _), payload)) in output.iter().zip(expected.iter()).enumerate() {
            let parsed = parse_frame(&frame[..]);
            let tcp = parsed.transport.unwrap_tcp();
            assert_eq!(tcp.body(), *payload, "frame {index}");
        }
    }

    #[test]
    fn gro_ipv6_first_ext_hdr_type_mismatch_is_separate_flow() {
        const IPV6_NEXT_HEADER_OFFSET: usize = 6;

        // Relabel the second frame's Hop-by-Hop Options header as a
        // Destination Options header, leaving every byte past the fixed header
        // equal to the first frame's.
        let first = tcp_v6_hbh(200, 7, b"hbh ").build();
        let mut second = tcp_v6_hbh(204, 7, b"dst").build();
        let next_header = parse_frame(&second).offsets.ip_offset + IPV6_NEXT_HEADER_OFFSET;
        second[next_header] = Ipv6ExtHdrType::DestinationOptions.into();
        assert_eq!(parse_frame(&first).ip_ext_hdrs, parse_frame(&second).ip_ext_hdrs);

        let items = [first, second].map(|frame| input_item(TrackedBuffer::new(frame, true)));
        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut output = Vec::new();
        let mut gro = storage.coalesce(items.into_iter(), TCP_GRO, &counters);
        while let Some(mut item) = gro.next() {
            output.push(item.buffers.slice_mut().to_vec());
        }
        drop(gro);

        // The frames differ in their first extension header type, so they
        // belong to different flows and are not coalesced.
        let payloads = output
            .iter()
            .map(|frame| {
                let tcp = parse_frame(frame).transport.unwrap_tcp();
                tcp.body().to_vec()
            })
            .collect::<Vec<_>>();
        assert_eq!(payloads, [&b"hbh "[..], &b"dst"[..]]);
    }

    #[test]
    fn gro_coalesced_ipv6_frame_keeps_ext_hdrs() {
        let frames = vec![tcp_v6_hbh(200, 7, b"hello "), tcp_v6_hbh(206, 7, b"world")];
        let seed = frames[0].build();
        let output = run_gro(&frames, TCP_GRO);
        let output = assert_matches!(&output[..], [(output, _)] => output);

        // The coalesced frame carries the seed frame's headers, including its
        // extension headers, verbatim.
        let parsed = parse_frame(output);
        let seed_parsed = parse_frame(&seed);
        assert_eq!(parsed.offsets, seed_parsed.offsets);
        assert!(!parsed.ip_ext_hdrs.is_empty());
        // The headers match the seed's save for the IPv6 payload length.
        let (ip, end) = (parsed.offsets.ip_offset, parsed.offsets.transport_offset);
        let len = ip + IPV6_PAYLOAD_LEN_BYTE_RANGE.start..ip + IPV6_PAYLOAD_LEN_BYTE_RANGE.end;
        assert_eq!(output[..len.start], seed[..len.start]);
        assert_eq!(output[len.end..end], seed[len.end..end]);
        let tcp = parsed.transport.unwrap_tcp();
        assert_eq!(tcp.body(), b"hello world");
    }

    #[test]
    fn gro_disabled_emits_every_frame_unchanged() {
        let frames = vec![tcp_v4(100, b"hello "), tcp_v4(106, b"world")];
        let output = run_gro(&frames, NO_GRO);
        assert_eq!(output, vec![(frames[0].build(), None), (frames[1].build(), None)]);
    }

    #[test_case(true; "contiguous")]
    #[test_case(false; "fragmented")]
    fn gro_emits_unmergeable_frames_unmodified(contiguous: bool) {
        // `URG` segments are never coalesced, so every frame is emitted on its
        // own with its headers and payload untouched.
        let frames = vec![
            FrameSpec {
                contiguous,
                ..frame_spec(v4(), TcpSegmentSpec { urg: true, ..tcp(100) }, b"hello ")
            },
            FrameSpec {
                contiguous,
                ..frame_spec(v4(), TcpSegmentSpec { urg: true, ..tcp(106) }, b"world")
            },
        ];
        let output = run_gro(&frames, TCP_GRO);
        assert_eq!(output.len(), frames.len(), "wrong number of frames emitted");

        for (index, ((frame, _), spec)) in output.iter().zip(frames.iter()).enumerate() {
            let expected = spec.build();
            let parsed = parse_frame(&expected);
            // Trailing bytes (e.g. link layer padding) may or may not be
            // trimmed, so only compare up to the end of the IP packet.
            let packet_end = parsed.payload_end();
            assert!(frame.len() >= packet_end, "frame {index} is truncated");
            assert_eq!(&frame[..packet_end], &expected[..packet_end], "frame {index}");
        }
    }

    #[test]
    fn gro_merges_psh_into_coalesced_frame() {
        let frames = vec![
            tcp_v4(100, b"hello "),
            frame_spec(v4(), TcpSegmentSpec { psh: true, ..tcp(106) }, b"world"),
        ];
        let output = run_gro(&frames, TCP_GRO);
        let output = assert_matches!(&output[..], [(output, _)] => output);

        let parsed = parse_frame(output);
        let tcp = parsed.transport.unwrap_tcp();
        assert_eq!(tcp.body(), b"hello world");
        assert_eq!(tcp.seq_num(), 100);
        assert_eq!(tcp.ack_num(), Some(1000));
        assert_eq!(tcp.window_size(), 64240);
        assert!(tcp.psh());
    }

    #[test]
    fn gro_merges_fin_into_coalesced_frame() {
        let frames = vec![
            tcp_v4(100, b"data "),
            frame_spec(v4(), TcpSegmentSpec { fin: true, ..tcp(105) }, b"fin"),
        ];
        let output = run_gro(&frames, TCP_GRO);
        let output = assert_matches!(&output[..], [(output, _)] => output);

        let parsed = parse_frame(output);
        let tcp = parsed.transport.unwrap_tcp();
        assert_eq!(tcp.body(), b"data fin");
        assert!(tcp.fin());
    }

    #[test]
    fn gro_gso_info_metadata() {
        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();

        // Consistent IPv4 IDs across the flow yield a fixed IP ID.
        let items = vec![
            input_item(TrackedBuffer::new(
                FrameSpec { ip: IpSpec::V4 { df: false, id: 1 }, ..tcp_v4(100, b"first ") }.build(),
                true,
            )),
            input_item(TrackedBuffer::new(
                FrameSpec { ip: IpSpec::V4 { df: false, id: 1 }, ..tcp_v4(106, b"second") }.build(),
                true,
            )),
        ];
        let mut gro = storage.coalesce(items.into_iter(), TCP_GRO, &counters);
        let item = gro.next().unwrap();
        assert_eq!(
            item.gso_info,
            Some(GsoInfo {
                gso_size: NonZeroU16::new(6).unwrap(),
                gso_segs: NonZeroU16::new(2).unwrap(),
                ipv4_id_mode: Some(Ipv4IdMode::Fixed),
            })
        );
        drop(item);
        assert!(gro.next().is_none());
        drop(gro);

        // Increasing IPv4 IDs yield an incrementing IP ID mode.
        let items = vec![
            input_item(TrackedBuffer::new(
                FrameSpec { ip: IpSpec::V4 { df: false, id: 1 }, ..tcp_v4(100, b"first ") }.build(),
                true,
            )),
            input_item(TrackedBuffer::new(
                FrameSpec { ip: IpSpec::V4 { df: false, id: 2 }, ..tcp_v4(106, b"second") }.build(),
                true,
            )),
        ];
        let mut gro = storage.coalesce(items.into_iter(), TCP_GRO, &counters);
        let item = gro.next().unwrap();
        assert_eq!(
            item.gso_info,
            Some(GsoInfo {
                gso_size: NonZeroU16::new(6).unwrap(),
                gso_segs: NonZeroU16::new(2).unwrap(),
                ipv4_id_mode: Some(Ipv4IdMode::Incrementing),
            })
        );
        drop(item);
        assert!(gro.next().is_none());
        drop(gro);

        // IPv6 flows have no IPv4 ID mode.
        let items = vec![
            input_item(TrackedBuffer::new(tcp_v6(100, b"first ").build(), true)),
            input_item(TrackedBuffer::new(tcp_v6(106, b"second").build(), true)),
        ];
        let mut gro = storage.coalesce(items.into_iter(), TCP_GRO, &counters);
        let item = gro.next().unwrap();
        assert_eq!(
            item.gso_info,
            Some(GsoInfo {
                gso_size: NonZeroU16::new(6).unwrap(),
                gso_segs: NonZeroU16::new(2).unwrap(),
                ipv4_id_mode: None
            })
        );
        drop(item);
        assert!(gro.next().is_none());
    }

    #[test]
    fn gro_buffers_not_dropped_until_frame_processed() {
        let pkt1 = tcp_v4(100, b"hello ").build();
        let pkt2 = tcp_v4(106, b"world").build();

        let buffer1 = TrackedBuffer::new(pkt1, true);
        let buffer2 = TrackedBuffer::new(pkt2, true);
        let dropped1 = buffer1.dropped();
        let dropped2 = buffer2.dropped();
        let items = vec![input_item(buffer1), input_item(buffer2)];

        let counters = GroCounters::default();
        let mut gro_state = GroBufferStorage::new();
        let mut gro = gro_state.coalesce(items.into_iter(), TCP_GRO, &counters);

        let item = gro.next();
        assert!(item.is_some());
        let mut item = item.unwrap();
        assert!(item.buffers.slice_mut().ends_with(b"hello world"));

        // While the yielded frame is in use, neither buffer should be dropped!
        assert!(!dropped1.load(Ordering::SeqCst));
        assert!(!dropped2.load(Ordering::SeqCst));

        // When the returned item is dropped, its buffers are dropped.
        drop(item);
        assert!(dropped1.load(Ordering::SeqCst));
        assert!(dropped2.load(Ordering::SeqCst));

        //`GroIter` is a lending iterator so `item` (and by extension any
        // associated buffers) must be dropped before the next call to `next()`.
        let next_item = gro.next();
        assert!(next_item.is_none());
    }

    #[test]
    fn gro_unmerged_flows_are_not_copied() {
        // Nothing merges into either flow, so each hands its buffer back
        // verbatim rather than copying it into the coalescing buffer.
        let first = tcp_v4(100, b"one").build();
        // Not sequential with `first`, so it starts a new flow rather than
        // merging into it.
        let second = tcp_v4(500, b"two").build();
        let items = vec![
            input_item(TrackedBuffer::new(first.clone(), true)),
            input_item(TrackedBuffer::new(second.clone(), true)),
        ];

        let counters = GroCounters::default();
        let mut gro_state = GroBufferStorage::new();
        let mut gro = gro_state.coalesce(items.into_iter(), TCP_GRO, &counters);

        for expected in [first, second] {
            let mut item = gro.next().expect("emits a frame");
            assert_matches!(&mut item.buffers, GroOutputBuffers::Contiguous(buffer) => {
                assert_eq!(buffer.unwrap_contiguous(), &expected[..]);
            });
        }
        assert!(gro.next().is_none());
    }

    #[test_case(vec![tcp_v4(100, b"hello ")]; "single_flow")]
    #[test_case(vec![tcp_v4(100, b"hello "), tcp_v4(106, b"world!")]; "coalescing_flow")]
    fn gro_iter_drop_releases_held_buffers(flow_frames: Vec<FrameSpec>) {
        let mut dropped_handles = Vec::new();
        let mut items: Vec<_> = flow_frames
            .into_iter()
            .map(|spec| {
                let buffer = TrackedBuffer::new(spec.build(), spec.contiguous);
                dropped_handles.push(buffer.dropped());
                input_item(buffer)
            })
            .collect();
        // Trail with a non-GRO packet so `next()` returns while `gro` is still
        // holding the active flow's buffers.
        items.push(input_item(TrackedBuffer::new(vec![0u8; 30], true)));

        let counters = GroCounters::default();
        let mut gro_state = GroBufferStorage::new();
        {
            let mut gro = gro_state.coalesce(items.into_iter(), TCP_GRO, &counters);
            let item = gro.next().expect("emits non-GRO frame");
            drop(item);
            for dropped in &dropped_handles {
                assert!(!dropped.load(Ordering::SeqCst));
            }
        }
        // Dropping `gro` releases all held buffers.
        for dropped in &dropped_handles {
            assert!(dropped.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn gro_interleaved_non_gro_packet() {
        let pkt1 = tcp_v4(100, b"tcp1 ").build();
        let non_gro_pkt = vec![0u8; 30];
        let pkt2 = tcp_v4(105, b"tcp2").build();

        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = vec![
            GroInputItem {
                buffer: TrackedBuffer::new(pkt1, true),
                target: GroFrameType::Ethernet,
                checksum_offload: ChecksumRxOffloading::FullyOffloaded,
            },
            GroInputItem {
                buffer: TrackedBuffer::new(non_gro_pkt.clone(), true),
                target: GroFrameType::Ethernet,
                checksum_offload: ChecksumRxOffloading::FullyOffloaded,
            },
            GroInputItem {
                buffer: TrackedBuffer::new(pkt2, true),
                target: GroFrameType::Ethernet,
                checksum_offload: ChecksumRxOffloading::FullyOffloaded,
            },
        ];

        let counters = GroCounters::default();
        let mut gro_state = GroBufferStorage::new();
        let mut output_frames = Vec::new();
        let mut gro = gro_state.coalesce(items.into_iter(), TCP_GRO, &counters);
        while let Some(mut item) = gro.next() {
            output_frames.push(item.buffers.slice_mut().to_vec());
        }

        // Non-GRO frame is emitted immediately without interrupting the TCP GRO flow.
        assert_eq!(output_frames.len(), 2);
        assert_eq!(output_frames[0], non_gro_pkt);
        assert!(output_frames[1].ends_with(b"tcp1 tcp2"));
    }

    #[test]
    fn gro_buffers_linearized_only_once() {
        let buffer1 = TrackedBuffer::new(tcp_v4(100, b"first ").build(), false);
        let buffer2 = TrackedBuffer::new(tcp_v4(106, b"second").build(), false);
        let buffer3 = TrackedBuffer::new(tcp_v4(112, b"third").build(), false);
        let count1 = buffer1.linearized_count();
        let count2 = buffer2.linearized_count();
        let count3 = buffer3.linearized_count();
        let items = vec![input_item(buffer1), input_item(buffer2), input_item(buffer3)];

        let counters = GroCounters::default();
        let mut gro_state = GroBufferStorage::new();
        let mut output_frames = Vec::new();
        let mut gro = gro_state.coalesce(items.into_iter(), TCP_GRO, &counters);
        while let Some(mut item) = gro.next() {
            output_frames.push(item.buffers.slice_mut().to_vec());
        }

        assert_eq!(output_frames.len(), 1);
        assert!(output_frames[0].ends_with(b"first secondthird"));

        assert_eq!(count1.load(Ordering::SeqCst), 1);
        assert_eq!(count2.load(Ordering::SeqCst), 1);
        assert_eq!(count3.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn gro_transport_offset_ignores_padding() {
        // The transport offset must point at the transport header regardless of
        // any trailing link layer padding, which the IP parser strips from the
        // buffer before the transport header is parsed.
        let pkt_padded = FrameSpec { min_body_len: 46, ..tcp_v4(100, b"a") }.build();
        let pkt = tcp_v4(100, b"a").build();
        assert!(pkt_padded.len() > pkt.len(), "packet should have been padded");

        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        let parsed = GroPacket::parse(&pkt_padded, &GroFrameType::Ethernet, ALL_GRO, &mut context)
            .expect("should parse padded packet");
        // The IP packet ends where the unpadded frame ends; the padding beyond
        // it is not part of the packet.
        assert_eq!(parsed.offsets.ip_offset + parsed.ip.total_len(), pkt.len());
        let padded_offset = parsed.offsets.transport_offset;

        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        let parsed = GroPacket::parse(&pkt, &GroFrameType::Ethernet, ALL_GRO, &mut context)
            .expect("should parse unpadded packet");
        assert_eq!(parsed.offsets.ip_offset + parsed.ip.total_len(), pkt.len());
        assert_eq!(padded_offset, parsed.offsets.transport_offset);

        // The offset points at the TCP source and destination ports.
        assert_eq!(&pkt_padded[padded_offset..padded_offset + 2], &1234u16.to_be_bytes());
        assert_eq!(&pkt_padded[padded_offset + 2..padded_offset + 4], &5678u16.to_be_bytes());
    }

    #[test]
    fn gro_buffers_dropped_when_item_dropped() {
        let buffer1 = TrackedBuffer::new(vec![1, 2, 3], true);
        let buffer2 = TrackedBuffer::new(vec![4, 5, 6], false);
        let dropped1 = buffer1.dropped();
        let dropped2 = buffer2.dropped();
        let items = vec![input_item(buffer1), input_item(buffer2)];

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut gro = storage.coalesce(items.into_iter(), NO_GRO, &counters);

        let mut item1 = gro.next().unwrap();
        assert_eq!(item1.buffers.slice_mut(), &[1, 2, 3]);
        assert!(!dropped1.load(Ordering::SeqCst));
        assert!(!dropped2.load(Ordering::SeqCst));
        drop(item1);
        assert!(dropped1.load(Ordering::SeqCst));
        assert!(!dropped2.load(Ordering::SeqCst));

        let mut item2 = gro.next().unwrap();
        assert_eq!(item2.buffers.slice_mut(), &[4, 5, 6]);
        assert!(dropped1.load(Ordering::SeqCst));
        assert!(!dropped2.load(Ordering::SeqCst));
        drop(item2);
        assert!(dropped2.load(Ordering::SeqCst));
    }

    const TEST_SRC_PORT: NonZeroU16 = NonZeroU16::new(1234).unwrap();
    const TEST_DST_PORT: NonZeroU16 = NonZeroU16::new(5678).unwrap();
    const TEST_FLOWLABEL: u32 = 0x12345;
    const TEST_PAYLOAD: [u8; 12] = *b"hello world!";

    trait TestIpExt: IpExt {
        const SRC_IP: Self::Addr;
        const DST_IP: Self::Addr;
        fn ip_builder(proto: IpProto) -> Self::PacketBuilder<NetworkSerializationContext>;
    }

    impl TestIpExt for Ipv4 {
        const SRC_IP: Ipv4Addr = SRC_IP_V4;
        const DST_IP: Ipv4Addr = DST_IP_V4;
        fn ip_builder(proto: IpProto) -> Ipv4PacketBuilder {
            Ipv4PacketBuilder::new(Self::SRC_IP, Self::DST_IP, 64, Ipv4Proto::Proto(proto))
        }
    }

    impl TestIpExt for Ipv6 {
        const SRC_IP: Ipv6Addr = SRC_IP_V6;
        const DST_IP: Ipv6Addr = DST_IP_V6;
        fn ip_builder(proto: IpProto) -> Ipv6PacketBuilder {
            let mut ip = Ipv6PacketBuilder::new(Self::SRC_IP, Self::DST_IP, 64, proto.into());
            ip.flowlabel(TEST_FLOWLABEL);
            ip
        }
    }

    fn ethernet_builder<I: TestIpExt>() -> EthernetFrameBuilder {
        EthernetFrameBuilder::new(SRC_MAC, DST_MAC, I::ETHER_TYPE, 0)
    }

    fn tcp_builder<I: TestIpExt>() -> TcpSegmentBuilder<I::Addr> {
        TcpSegmentBuilder::new(
            I::SRC_IP,
            I::DST_IP,
            TEST_SRC_PORT,
            TEST_DST_PORT,
            100,
            Some(200),
            1024,
        )
    }

    fn build_ethernet_tcp_packet<I: TestIpExt>() -> Vec<u8> {
        Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<I>())
            .wrap_in(I::ip_builder(IpProto::Tcp))
            .wrap_in(ethernet_builder::<I>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec()
    }

    fn build_pure_ip_tcp_packet<I: TestIpExt>() -> Vec<u8> {
        Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<I>())
            .wrap_in(I::ip_builder(IpProto::Tcp))
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec()
    }

    #[test_case(
        build_ethernet_tcp_packet::<Ipv4>(),
        GroFrameType::Ethernet,
        HeaderOffsets { ip_offset: 14, transport_offset: 34 },
        GroFlowId {
            link_layer: LinkLayerFlowId::Ethernet(EthernetFlowId {
                src_mac: SRC_MAC,
                dst_mac: DST_MAC,
                tag: None,
            }),
            ip: IpFlowId::Ipv4(Ipv4FlowId { src_ip: Ipv4::SRC_IP, dst_ip: Ipv4::DST_IP }),
            transport: TransportFlowId::Tcp(TcpFlowId {
                src_port: TEST_SRC_PORT,
                dst_port: TEST_DST_PORT,
            }),
        };
        "ethernet_ipv4_tcp"
    )]
    #[test_case(
        build_ethernet_tcp_packet::<Ipv6>(),
        GroFrameType::Ethernet,
        HeaderOffsets { ip_offset: 14, transport_offset: 54 },
        GroFlowId {
            link_layer: LinkLayerFlowId::Ethernet(EthernetFlowId {
                src_mac: SRC_MAC,
                dst_mac: DST_MAC,
                tag: None,
            }),
            ip: IpFlowId::Ipv6(Ipv6FlowId {
                src_ip: Ipv6::SRC_IP,
                dst_ip: Ipv6::DST_IP,
                flowlabel: TEST_FLOWLABEL,
                next_header: IpProto::Tcp.into(),
            }),
            transport: TransportFlowId::Tcp(TcpFlowId {
                src_port: TEST_SRC_PORT,
                dst_port: TEST_DST_PORT,
            }),
        };
        "ethernet_ipv6_tcp"
    )]
    #[test_case(
        build_pure_ip_tcp_packet::<Ipv4>(),
        GroFrameType::PureIp(IpVersion::V4),
        HeaderOffsets { ip_offset: 0, transport_offset: 20 },
        GroFlowId {
            link_layer: LinkLayerFlowId::PureIp,
            ip: IpFlowId::Ipv4(Ipv4FlowId { src_ip: Ipv4::SRC_IP, dst_ip: Ipv4::DST_IP }),
            transport: TransportFlowId::Tcp(TcpFlowId {
                src_port: TEST_SRC_PORT,
                dst_port: TEST_DST_PORT,
            }),
        };
        "pure_ip_v4_tcp"
    )]
    #[test_case(
        build_pure_ip_tcp_packet::<Ipv6>(),
        GroFrameType::PureIp(IpVersion::V6),
        HeaderOffsets { ip_offset: 0, transport_offset: 40 },
        GroFlowId {
            link_layer: LinkLayerFlowId::PureIp,
            ip: IpFlowId::Ipv6(Ipv6FlowId {
                src_ip: Ipv6::SRC_IP,
                dst_ip: Ipv6::DST_IP,
                flowlabel: TEST_FLOWLABEL,
                next_header: IpProto::Tcp.into(),
            }),
            transport: TransportFlowId::Tcp(TcpFlowId {
                src_port: TEST_SRC_PORT,
                dst_port: TEST_DST_PORT,
            }),
        };
        "pure_ip_v6_tcp"
    )]
    fn gro_packet_parse_success(
        packet_bytes: Vec<u8>,
        target: GroFrameType,
        expected_offsets: HeaderOffsets,
        expected_flow_id: GroFlowId,
    ) {
        let mut context = NetworkParsingContext::default();
        let parsed = GroPacket::parse(&packet_bytes, &target, ALL_GRO, &mut context)
            .expect("GroPacket::parse should succeed");
        assert_eq!(parsed.offsets, expected_offsets);
        assert_eq!(parsed.flow_id, expected_flow_id);
    }

    #[test]
    fn gro_ineligible_non_ip_ethertype() {
        let arp =
            ArpPacketBuilder::new(ArpOp::Request, SRC_MAC, Ipv4::SRC_IP, DST_MAC, Ipv4::DST_IP);
        let arp_bytes = arp
            .into_serializer()
            .wrap_in(EthernetFrameBuilder::new(SRC_MAC, DST_MAC, EtherType::Arp, 0))
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .unwrap_b()
            .as_ref()
            .to_vec();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&arp_bytes, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_none()
        );
    }

    #[test]
    fn gro_ineligible_ipv4_options() {
        let ip = Ipv4PacketBuilderWithOptions::new(
            Ipv4::ip_builder(IpProto::Tcp),
            [Ipv4Option::RouterAlert { data: 0 }],
        )
        .unwrap();
        let packet = Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<Ipv4>())
            .wrap_in(ip)
            .wrap_in(ethernet_builder::<Ipv4>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_none()
        );
    }

    #[test]
    fn gro_ineligible_ipv4_mf_flag() {
        let mut ip = Ipv4::ip_builder(IpProto::Tcp);
        ip.mf_flag(true);
        let packet = Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<Ipv4>())
            .wrap_in(ip)
            .wrap_in(ethernet_builder::<Ipv4>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_none()
        );
    }

    #[test]
    fn gro_ineligible_ipv4_fragment_offset() {
        let mut ip = Ipv4::ip_builder(IpProto::Tcp);
        ip.fragment_offset(FragmentOffset::new(1).unwrap());
        let packet = Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<Ipv4>())
            .wrap_in(ip)
            .wrap_in(ethernet_builder::<Ipv4>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_none()
        );
    }

    #[test]
    fn gro_eligible_ipv6_extension_headers() {
        let hbh_opt = [HopByHopOption {
            action: ExtensionHeaderOptionAction::SkipAndContinue,
            mutable: false,
            data: HopByHopOptionData::RouterAlert { data: 0 },
        }];
        let ip =
            Ipv6PacketBuilderWithHbhOptions::new(Ipv6::ip_builder(IpProto::Tcp), &hbh_opt).unwrap();
        let packet = Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<Ipv6>())
            .wrap_in(ip)
            .wrap_in(ethernet_builder::<Ipv6>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        let parsed = GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context)
            .expect("packets with extension headers are eligible");
        // 14-byte Ethernet + 40-byte fixed header + 8-byte HBH (Router Alert).
        assert_eq!(parsed.offsets, HeaderOffsets { ip_offset: 14, transport_offset: 62 });
        assert_eq!(parsed.ip_ext_hdrs, &packet[54..62]);
    }

    #[test]
    fn gro_ineligible_ipv6_fragment_header() {
        // Even an atomic fragment (a complete packet that carries a Fragment
        // header) is ineligible.
        let ip = Ipv6PacketBuilderWithFragmentHeader::new(
            Ipv6::ip_builder(IpProto::Tcp),
            FragmentOffset::ZERO,
            false,
            0x1234,
        );
        let packet = Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<Ipv6>())
            .wrap_in(ip)
            .wrap_in(ethernet_builder::<Ipv6>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_none()
        );
    }

    #[test]
    fn gro_ineligible_transport_proto() {
        let ip = Ipv4PacketBuilder::new(Ipv4::SRC_IP, Ipv4::DST_IP, 64, Ipv4Proto::Icmp);
        let packet = Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(ip)
            .wrap_in(ethernet_builder::<Ipv4>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_none()
        );
    }

    /// Runs UDP GRO over datagrams carrying `payloads` and returns the
    /// payloads of the emitted datagrams, verifying their checksums, along
    /// with the emitted GSO metadata.
    fn run_udp_gro(
        ip_version: IpVersion,
        payloads: &[&'static str],
        protocols: GroTransportProtocolConfig,
    ) -> Vec<(Vec<u8>, Option<GsoInfo>)> {
        let make_frame = match ip_version {
            IpVersion::V4 => udp_v4,
            IpVersion::V6 => udp_v6,
        };
        let frames: Vec<_> = payloads.iter().map(|p| make_frame(p.as_bytes())).collect();
        run_gro(&frames, protocols)
            .into_iter()
            .map(|(frame, gso_info)| {
                let parsed = parse_frame(&frame);
                let udp = parsed.transport.unwrap_udp();
                assert_eq!(udp.total_packet_len(), frame.len() - parsed.offsets.transport_offset);
                (udp.body().to_vec(), gso_info)
            })
            .collect()
    }

    #[test_case(&["abcd", "efgh", "ij"], &["abcdefghij"]; "coalesces_with_shorter_last")]
    #[test_case(&["abcd", "efgh"], &["abcdefgh"]; "coalesces_equal_sizes")]
    #[test_case(&["abc", "def", "g"], &["abcdefg"]; "coalesces_odd_lengths")]
    #[test_case(
        &["ab", "cde", "fgh"],
        &["ab", "cdefgh"];
        "larger_than_gso_size_flushes_and_seeds_new_flow"
    )]
    #[test_case(&["abcd", "ef", "ghij"], &["abcdef", "ghij"]; "shorter_datagram_terminates_flow")]
    #[test_case(&["abcd", "", "efgh"], &["abcd", "", "efgh"]; "empty_datagram_flushes")]
    fn gro_udp_coalescing(datagrams: &[&'static str], expected: &[&str]) {
        for ip_version in [IpVersion::V4, IpVersion::V6] {
            let output: Vec<_> =
                run_udp_gro(ip_version, datagrams, UDP_GRO).into_iter().map(|(p, _)| p).collect();
            let expected: Vec<_> = expected.iter().map(|p| p.as_bytes().to_vec()).collect();
            assert_eq!(output, expected, "{ip_version:?}");
        }
    }

    #[test_case(IpVersion::V4)]
    #[test_case(IpVersion::V6)]
    fn gro_udp_gso_info_metadata(ip_version: IpVersion) {
        let output = run_udp_gro(ip_version, &["abcd", "efgh", "ij"], UDP_GRO);
        let ipv4_id_mode = match ip_version {
            IpVersion::V4 => Some(Ipv4IdMode::Fixed),
            IpVersion::V6 => None,
        };
        assert_eq!(
            output,
            vec![(
                b"abcdefghij".to_vec(),
                Some(GsoInfo {
                    gso_size: NonZeroU16::new(4).unwrap(),
                    gso_segs: NonZeroU16::new(3).unwrap(),
                    ipv4_id_mode,
                })
            )]
        );
    }

    #[test]
    fn gro_udp_disabled_emits_every_frame_unchanged() {
        let frames = [udp_v4(b"abcd"), udp_v4(b"efgh")];
        let output = run_gro(&frames, TCP_GRO);
        assert_eq!(output, frames.iter().map(|f| (f.build(), None)).collect::<Vec<_>>());
    }

    #[test]
    fn gro_udp_port_mismatch_uses_separate_flows() {
        let other_port = NonZeroU16::new(TEST_SRC_PORT.get() + 1).unwrap();
        let other = |payload| {
            frame_spec(
                v4(),
                UdpDatagramSpec { src_port: other_port, ..Default::default() },
                payload,
            )
        };
        let frames = [udp_v4(b"abcd"), other(b"efgh"), udp_v4(b"ijkl"), other(b"mnop")];
        let output: Vec<_> = run_gro(&frames, UDP_GRO)
            .into_iter()
            .map(|(frame, gso_info)| {
                let udp = parse_frame(&frame).transport.unwrap_udp();
                (udp.src_port(), udp.body().to_vec(), gso_info.is_some())
            })
            .collect();
        assert_eq!(
            output,
            vec![
                (Some(TEST_SRC_PORT), b"abcdijkl".to_vec(), true),
                (Some(other_port), b"efghmnop".to_vec(), true),
            ]
        );
    }

    #[test]
    fn gro_udp_unchecksummed_coalescing() {
        // IPv4 allows UDP datagrams without a checksum. Consecutive
        // unchecksummed datagrams coalesce while preserving the 0 checksum, and
        // mixing checksummed and unchecksummed datagrams flushes in-order and
        // seeds a new flow.
        let unchecksummed = |payload| {
            frame_spec(v4(), UdpDatagramSpec { checksummed: false, ..Default::default() }, payload)
        };
        let frames = [unchecksummed(b"abcd"), unchecksummed(b"efgh"), unchecksummed(b"ij")];
        let output: Vec<_> = run_gro(&frames, UDP_GRO)
            .into_iter()
            .map(|(frame, gso_info)| {
                let udp = parse_frame(&frame).transport.unwrap_udp();
                (udp.body().to_vec(), udp.checksummed(), gso_info)
            })
            .collect();
        assert_eq!(
            output,
            vec![(
                b"abcdefghij".to_vec(),
                false,
                Some(GsoInfo {
                    gso_size: NonZeroU16::new(4).unwrap(),
                    gso_segs: NonZeroU16::new(3).unwrap(),
                    ipv4_id_mode: Some(Ipv4IdMode::Fixed),
                }),
            )]
        );

        let interleaved = [
            udp_v4(b"1111"),
            unchecksummed(b"2222"),
            unchecksummed(b"3333"),
            udp_v4(b"4444"),
            udp_v4(b"5555"),
        ];
        let output: Vec<_> = run_gro(&interleaved, UDP_GRO)
            .into_iter()
            .map(|(frame, gso_info)| {
                let udp = parse_frame(&frame).transport.unwrap_udp();
                (udp.body().to_vec(), udp.checksummed(), gso_info.is_some())
            })
            .collect();
        assert_eq!(
            output,
            vec![
                (b"1111".to_vec(), true, false),
                (b"22223333".to_vec(), false, true),
                (b"44445555".to_vec(), true, true),
            ]
        );
    }

    #[test_case(ChecksumRxOffloading::default(); "unoffloaded")]
    #[test_case(ChecksumRxOffloading::FullyOffloaded; "offloaded")]
    fn gro_udp_v6_zero_checksum_not_coalesced(checksum_offload: ChecksumRxOffloading) {
        // IPv6 forbids zero UDP checksums (RFC 8200). GRO must reject and pass
        // them through uncoalesced even when RX checksum offload is set.
        let mut frame = udp_v6(b"abcd").build();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        let parsed = GroPacket::parse(&frame, &GroFrameType::Ethernet, UDP_GRO, &mut context)
            .expect("valid v6 UDP frame");
        let csum_offset = parsed.offsets.transport_offset + packet_formats::udp::CHECKSUM_OFFSET;
        frame[csum_offset] = 0;
        frame[csum_offset + 1] = 0;

        let items = [frame.clone(), frame.clone()].into_iter().map(|bytes| GroInputItem {
            buffer: TrackedBuffer::new(bytes, true),
            target: GroFrameType::Ethernet,
            checksum_offload,
        });
        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut gro = storage.coalesce(items, UDP_GRO, &counters);
        let mut output = Vec::new();
        while let Some(mut item) = gro.next() {
            output.push((item.buffers.slice_mut().to_vec(), item.gso_info, item.checksum_offload));
        }
        assert_eq!(
            output,
            vec![(frame.clone(), None, checksum_offload), (frame, None, checksum_offload)]
        );
    }

    #[test_case(IpVersion::V4)]
    #[test_case(IpVersion::V6)]
    fn gro_udp_zero_checksum_converted_to_all_ones(ip_version: IpVersion) {
        let build_udp_frame = |payload: &[u8]| {
            for_any_ip_version!(ip_version, I, {
                Buf::new(payload.to_vec(), ..)
                    .wrap_in(UdpPacketBuilder::new(
                        I::SRC_IP,
                        I::DST_IP,
                        Some(TEST_SRC_PORT),
                        TEST_DST_PORT,
                    ))
                    .wrap_in(I::ip_builder(IpProto::Udp))
                    .wrap_in(ethernet_builder::<I>())
                    .serialize_vec_outer(&mut NetworkSerializationContext::default())
                    .unwrap()
                    .into_inner()
                    .as_ref()
                    .to_vec()
            })
        };
        let run = |payloads: &[&[u8]]| {
            let items: Vec<_> = payloads
                .iter()
                .map(|p| input_item(TrackedBuffer::new(build_udp_frame(p), true)))
                .collect();
            let counters = GroCounters::default();
            let mut storage = GroBufferStorage::new();
            let mut gro = storage.coalesce(items.into_iter(), UDP_GRO, &counters);
            let mut output = Vec::new();
            while let Some(mut item) = gro.next() {
                output.push((item.buffers.slice_mut().to_vec(), item.gso_info));
            }
            output
        };

        // Coalesce two zero-filled 4-byte datagrams to find the base checksum.
        let base_output = run(&[&[0; 4], &[0; 4]]);
        let (base_frame, _) = assert_matches!(&base_output[..], [item] => item);
        let udp = parse_frame(base_frame).transport.unwrap_udp();
        let base_csum = udp.checksum();

        // Placing `base_csum` into the second datagram's first two bytes adds
        // `base_csum = ~S` to the 1's-complement sum `S`, driving the computed
        // checksum to `0x0000`, which RFC 768 requires transmitting as `0xFFFF`.
        let crafted_payload = [base_csum[0], base_csum[1], 0, 0];
        let output = run(&[&[0; 4], &crafted_payload]);
        assert_eq!(output.len(), 1);
        let (frame, gso_info) = &output[0];
        assert!(gso_info.is_some());
        let udp = parse_frame(frame).transport.unwrap_udp();
        assert_eq!(udp.checksum(), [0xFF, 0xFF]);
    }

    #[test_case(IpVersion::V4)]
    #[test_case(IpVersion::V6)]
    fn gro_udp_ineligible_with_ip_padding(ip_version: IpVersion) {
        let ip = match ip_version {
            IpVersion::V4 => v4(),
            IpVersion::V6 => v6(),
        };
        let make_frame = |payload| frame_spec(ip, UdpDatagramSpec::default(), payload);
        // Build a UDP packet with trailing IP padding (UDP length < IP payload
        // length).
        let padded = frame_spec(
            ip,
            UdpDatagramSpec { trailing_ip_padding: b"pad!", ..Default::default() },
            b"abcd",
        );
        let padded_bytes = padded.build();
        let parsed = parse_frame(&padded_bytes);
        assert!(parsed.flush_if_not_merged(padded_bytes.len()));

        // A padded UDP packet cannot seed a GRO flow or merge into an active
        // one, and flushes any active flow in-order.
        let frames = [padded.clone(), make_frame(b"1234"), padded, make_frame(b"5678")];
        let output = run_gro(&frames, UDP_GRO);
        assert_eq!(output, frames.iter().map(|f| (f.build(), None)).collect::<Vec<_>>());
    }

    #[test]
    fn gro_tcp_and_udp_flows_are_kept_separate() {
        let frames = [tcp_v4(100, b"tcp1"), udp_v4(b"udp1"), tcp_v4(104, b"tcp2"), udp_v4(b"udp2")];
        let output = run_gro(&frames, ALL_GRO);
        let payloads: Vec<_> = output
            .iter()
            .map(|(frame, _)| match parse_frame(frame).transport {
                TransportPacket::Tcp(tcp) => tcp.body().to_vec(),
                TransportPacket::Udp(udp) => udp.body().to_vec(),
            })
            .collect();
        assert_eq!(payloads, vec![b"tcp1tcp2".to_vec(), b"udp1udp2".to_vec()]);
    }

    #[test]
    fn gro_corrupt_tcp_checksum() {
        let mut packet = build_ethernet_tcp_packet::<Ipv4>();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        let parsed = GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context)
            .expect("should parse valid packet");
        let checksum_offset =
            parsed.offsets.transport_offset + packet_formats::tcp::CHECKSUM_OFFSET;
        packet[checksum_offset] ^= 0xff;

        // Fails when checksum verification is not offloaded.
        let mut context = NetworkParsingContext::default();
        assert!(
            GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_none()
        );

        // Succeeds when checksum verification is offloaded.
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context).is_some()
        );
    }

    #[test]
    fn gro_ineligible_pure_ip_version_mismatch() {
        let pure_v4 = build_pure_ip_tcp_packet::<Ipv4>();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&pure_v4, &GroFrameType::PureIp(IpVersion::V6), ALL_GRO, &mut context)
                .is_none()
        );

        let pure_v6 = build_pure_ip_tcp_packet::<Ipv6>();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        assert!(
            GroPacket::parse(&pure_v6, &GroFrameType::PureIp(IpVersion::V4), ALL_GRO, &mut context)
                .is_none()
        );
    }

    #[test_case(IpProto::Tcp, TCP_GRO, true; "tcp_enabled")]
    #[test_case(IpProto::Tcp, UDP_GRO, false; "tcp_disabled")]
    #[test_case(IpProto::Udp, UDP_GRO, true; "udp_enabled")]
    #[test_case(IpProto::Udp, TCP_GRO, false; "udp_disabled")]
    fn csum_offload_reflects_protocol_gro_enabled(
        proto: IpProto,
        protocols: GroTransportProtocolConfig,
        expect_verified: bool,
    ) {
        let packet = match proto {
            IpProto::Tcp => build_ethernet_tcp_packet::<Ipv4>(),
            IpProto::Udp => udp_v4(b"hello").build(),
            other => unreachable!("unexpected protocol {other:?}"),
        };
        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = vec![GroInputItem {
            buffer: TrackedBuffer::new(packet, true),
            target: GroFrameType::Ethernet,
            checksum_offload: ChecksumRxOffloading::default(),
        }];

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut gro = GroIter::new(items.into_iter(), &mut storage, &counters, protocols);
        let item = gro.next().unwrap();
        let expected = if expect_verified {
            ChecksumRxOffloading::Offloaded(Some(NonZeroU16::new(1).unwrap()))
        } else {
            ChecksumRxOffloading::default()
        };
        assert_eq!(item.checksum_offload, expected);
    }

    #[test]
    fn preserves_input_csum_offload_on_unparsed_tcp() {
        // Build a packet with IPv4 options: ineligible for GRO, so transport
        // checksum verification is never reached.
        let ip = Ipv4PacketBuilderWithOptions::new(
            Ipv4::ip_builder(IpProto::Tcp),
            [Ipv4Option::RouterAlert { data: 0 }],
        )
        .unwrap();
        let packet = Buf::new(TEST_PAYLOAD.to_vec(), ..)
            .wrap_in(tcp_builder::<Ipv4>())
            .wrap_in(ip)
            .wrap_in(ethernet_builder::<Ipv4>())
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .unwrap()
            .into_inner()
            .as_ref()
            .to_vec();

        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = vec![GroInputItem {
            buffer: TrackedBuffer::new(packet, true),
            target: GroFrameType::Ethernet,
            checksum_offload: ChecksumRxOffloading::default(),
        }];

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut gro = GroIter::new(items.into_iter(), &mut storage, &counters, TCP_GRO);
        let item = gro.next().unwrap();
        assert_eq!(item.checksum_offload, ChecksumRxOffloading::default());
    }

    #[test]
    fn preserves_input_csum_offload_on_corrupt_csum() {
        let mut packet = build_ethernet_tcp_packet::<Ipv4>();
        let mut context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
        let parsed = GroPacket::parse(&packet, &GroFrameType::Ethernet, ALL_GRO, &mut context)
            .expect("should parse valid packet");
        let checksum_offset =
            parsed.offsets.transport_offset + packet_formats::tcp::CHECKSUM_OFFSET;
        packet[checksum_offset] ^= 0xff;

        let items: Vec<GroInputItem<TrackedBuffer, GroFrameType>> = vec![GroInputItem {
            buffer: TrackedBuffer::new(packet, true),
            target: GroFrameType::Ethernet,
            checksum_offload: ChecksumRxOffloading::default(),
        }];

        let counters = GroCounters::default();
        let mut storage = GroBufferStorage::new();
        let mut gro = GroIter::new(items.into_iter(), &mut storage, &counters, TCP_GRO);
        let item = gro.next().unwrap();
        assert_eq!(item.checksum_offload, ChecksumRxOffloading::default());
    }
}
