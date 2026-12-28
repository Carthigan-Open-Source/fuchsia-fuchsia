// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Generic Segmentation Offload (GSO) support.

use alloc::vec::Vec;
use core::marker::PhantomData;

use net_types::ip::{Ip, IpAddress, IpVersionMarker, Ipv4, Ipv6};
use netstack3_base::{
    ChecksumRxOffloading, Counter, GsoInfo, Ipv4IdMode, MAX_GSO_PAYLOAD_LEN,
    MaybeSegmentableTransportSerializer, NetworkParsingContext, NetworkSerializationContext,
    SegmentablePayload, SegmentableTransportBuilder, TransportSegmentInfo,
};
use netstack3_filter::ForwardedPacket;
use packet::{
    Buf, BufferMut, EmptyBuf, FragmentedBytesMut, GrowBuffer as _, InnerPacketBuilder,
    InnerSerializer, LayoutBufferAlloc, NestablePacketBuilder, NestableSerializer as _, Nested,
    PacketBuilder, PacketConstraints, ParsablePacket as _, SerializationContext, SerializeError,
    SerializeTarget, Serializer as _,
};
use packet_formats::ip::{FragmentOffset, IpExt, IpPacket as _, IpProto, Ipv4Proto, Ipv6Proto};
use packet_formats::ipv4::{
    HDR_PREFIX_LEN, Ipv4Header, Ipv4PacketBuilder, Ipv4PacketBuilderWithOptions,
};
use packet_formats::ipv6::{
    Ipv6PacketBuilder, Ipv6PacketBuilderWithExtensionHeaders, Ipv6PacketBuilderWithHbhOptions,
};
use packet_formats::tcp::options::TcpOptionsRef;
use packet_formats::tcp::{TcpParseArgs, TcpSegment, TcpSegmentBuilderWithOptions};
use packet_formats::udp::{UdpChecksumBehavior, UdpPacket, UdpPacketBuilder, UdpParseArgs};

use crate::internal::fragmentation::{
    AsFragmentableIpPacketBuilder, FragmentationError, FragmentationIpExt,
};

/// Reasons a packet can't be segmented in software.
#[derive(Debug, Eq, PartialEq)]
pub enum GsoError {
    /// The packet's headers couldn't be parsed.
    Parse,
    /// The packet doesn't carry a protocol that can be segmented in software.
    NotSegmentable,
    /// The packet carries headers that can't be faithfully replicated into
    /// each segment, e.g. IPv4 options or an IPv6 Fragment header.
    UnsupportedHeaders,
    /// The packet's payload is longer than [`MAX_GSO_PAYLOAD_LEN`].
    PayloadTooLong,
}

/// An IP version extension trait providing the version-specific parts of
/// software segmentation.
pub trait GsoIpExt:
    IpExt<PacketBuilder<NetworkSerializationContext>: AsSegmentableIpPacketBuilder<Self>>
    + FragmentationIpExt
{
    /// The IP header template for the segments of a forwarded packet.
    type ForwardedSegmentBuilder<'a>: SegmentableIpPacketBuilder<Self>;

    /// Returns a template IP header builder for the segments of `packet`.
    ///
    /// Returns an error if `packet` carries headers that can't be replicated
    /// into each segment.
    //
    // NB: impls must spell out `packet`'s type via `Self::Packet` (rather than
    // a concrete packet type) to keep `'a` early-bound, matching this
    // declaration.
    fn try_segmented_packet_builder<'a>(
        packet: Self::Packet<&'a [u8]>,
    ) -> Result<Self::ForwardedSegmentBuilder<'a>, GsoError>;
}

impl GsoIpExt for Ipv4 {
    type ForwardedSegmentBuilder<'a> = Ipv4PacketBuilder;

    fn try_segmented_packet_builder<'a>(
        packet: <Self as IpExt>::Packet<&'a [u8]>,
    ) -> Result<Self::ForwardedSegmentBuilder<'a>, GsoError> {
        // Options would have to be copied into every segment. Packets only
        // reach this path with `GsoInfo` attached by GRO, which refuses to
        // coalesce packets carrying options, so this is a defensive check.
        if packet.header_len() != HDR_PREFIX_LEN {
            return Err(GsoError::UnsupportedHeaders);
        }
        // A fragment doesn't carry a complete transport payload, so it can't
        // be segmented.
        if packet.fragment_offset() != FragmentOffset::ZERO || packet.mf_flag() {
            return Err(GsoError::UnsupportedHeaders);
        }
        Ok(Ipv4Header::builder(&packet))
    }
}

impl GsoIpExt for Ipv6 {
    type ForwardedSegmentBuilder<'a> = ForwardedIpv6SegmentBuilder<'a>;

    fn try_segmented_packet_builder<'a>(
        packet: <Self as IpExt>::Packet<&'a [u8]>,
    ) -> Result<Self::ForwardedSegmentBuilder<'a>, GsoError> {
        // A fragment doesn't carry a complete transport payload, so it can't
        // be segmented. Packets only reach this path with `GsoInfo` attached
        // by GRO, which refuses to coalesce packets carrying a Fragment
        // header, so this is a defensive check.
        //
        // Any other extension headers are replicated verbatim into every
        // segment.
        packet
            .into_builder_with_extension_headers()
            .map(ForwardedIpv6SegmentBuilder)
            .ok_or(GsoError::UnsupportedHeaders)
    }
}

/// The IP header of a segment of a forwarded IPv6 packet.
///
/// Carries the fixed header along with any extension headers of the forwarded
/// packet, borrowed from the packet's bytes.
///
/// Per RFC 8200 Section 4.5, routers don't fragment IPv6 packets, so unlike a
/// bare [`Ipv6PacketBuilder`], segments built with this type refuse to be
/// fragmented. Segments that don't fit the egress MTU instead fail to send,
/// causing the forwarding path to generate an ICMPv6 Packet Too Big error.
#[derive(Clone, Debug)]
pub struct ForwardedIpv6SegmentBuilder<'a>(Ipv6PacketBuilderWithExtensionHeaders<&'a [u8]>);

impl<'a> SegmentableIpPacketBuilder<Ipv6> for ForwardedIpv6SegmentBuilder<'a> {
    type SegmentBuilder = Self;

    fn segment_builder(&self, _index: u16, _gso_info: GsoInfo) -> Self {
        // No header fields need to be updated.
        self.clone()
    }
}

impl AsFragmentableIpPacketBuilder<Ipv6> for ForwardedIpv6SegmentBuilder<'_> {
    type Builder<'a>
        = <Ipv6PacketBuilder as AsFragmentableIpPacketBuilder<Ipv6>>::Builder<'a>
    where
        Self: 'a;

    fn try_as_fragmentable(&self) -> Result<Self::Builder<'_>, FragmentationError> {
        // Forwarded packets that were reassembled on ingress must be
        // re-fragmented to their original size on egress (see the
        // `FragmentableIpSerializer` impl for `ForwardedPacket`). That never
        // applies here: segments only come from packets coalesced by GRO, and
        // GRO doesn't coalesce fragmented packets (it rejects IPv6 packets
        // carrying a Fragment header), so a segmented packet can't have been
        // reassembled.
        Err(FragmentationError::NotAllowed)
    }
}

impl NestablePacketBuilder for ForwardedIpv6SegmentBuilder<'_> {
    fn constraints(&self) -> PacketConstraints {
        let Self(builder) = self;
        builder.constraints()
    }
}

impl PacketBuilder<NetworkSerializationContext> for ForwardedIpv6SegmentBuilder<'_> {
    fn context_state(&self) -> <NetworkSerializationContext as SerializationContext>::ContextState {
        let Self(builder) = self;
        PacketBuilder::<NetworkSerializationContext>::context_state(builder)
    }

    fn serialize(
        &self,
        context: &mut NetworkSerializationContext,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    ) {
        let Self(builder) = self;
        builder.serialize(context, target, body)
    }
}

/// A [`packet::Serializer`] the IP egress path may be able to split into
/// segments.
///
/// This is the transport-layer segmentation counterpart of
/// [`FragmentableIpSerializer`]: rather than serializing the packet and parsing
/// it back, implementations hand out the header builders and payload they
/// already hold, which a [`GsoSegmenter`] stamps onto each segment.
pub trait MaybeSegmentableIpSerializer<I: GsoIpExt> {
    /// Where packets of this type requiring segmentation come from.
    const SOURCE: GsoSource;

    /// The IP header template for every segment.
    type IpBuilder<'a>: SegmentableIpPacketBuilder<I>
    where
        Self: 'a;

    /// The transport header template for every segment.
    type TransportBuilder<'a>: SegmentableTransportBuilder
    where
        Self: 'a;

    /// The transport payload split across the segments.
    type Payload: SegmentablePayload + ?Sized;

    /// Returns a segmenter splitting this packet into `gso_info`-sized
    /// segments.
    ///
    /// Returns an error if the packet can't be segmented in software.
    fn try_segmenter(
        &self,
        gso_info: GsoInfo,
    ) -> Result<
        GsoSegmenter<'_, I, Self::IpBuilder<'_>, Self::TransportBuilder<'_>, Self::Payload>,
        GsoError,
    >;
}

impl<I, B> MaybeSegmentableIpSerializer<I> for ForwardedPacket<I, B>
where
    I: GsoIpExt,
    B: BufferMut,
{
    const SOURCE: GsoSource = GsoSource::Forwarded;

    type IpBuilder<'a>
        = I::ForwardedSegmentBuilder<'a>
    where
        Self: 'a;
    type TransportBuilder<'a>
        = ParsedForwardedTransport<'a, I::Addr>
    where
        Self: 'a;
    type Payload = [u8];

    fn try_segmenter(
        &self,
        gso_info: GsoInfo,
    ) -> Result<GsoSegmenter<'_, I, Self::IpBuilder<'_>, Self::TransportBuilder<'_>, [u8]>, GsoError>
    {
        segmenter_from_packet_bytes(self.buffer().as_ref(), gso_info)
    }
}

impl<I, S, B> MaybeSegmentableIpSerializer<I> for Nested<S, B>
where
    I: GsoIpExt,
    S: MaybeSegmentableTransportSerializer,
    B: AsSegmentableIpPacketBuilder<I>,
{
    // Packets the stack hasn't serialized yet were generated locally.
    const SOURCE: GsoSource = GsoSource::Local;

    type IpBuilder<'a>
        = &'a B::Builder
    where
        Self: 'a;
    type TransportBuilder<'a>
        = &'a S::Builder
    where
        Self: 'a;
    type Payload = S::Payload;

    fn try_segmenter(
        &self,
        gso_info: GsoInfo,
    ) -> Result<GsoSegmenter<'_, I, &'_ B::Builder, &'_ S::Builder, S::Payload>, GsoError> {
        let ip_builder = self.outer().try_as_segmentable()?;
        let (transport_builder, payload) =
            self.inner().try_as_segmentable().ok_or(GsoError::NotSegmentable)?;
        GsoSegmenter::new(ip_builder, transport_builder, payload, gso_info)
    }
}

/// A type that may be viewed as the IP header template for a packet's
/// segments.
pub trait AsSegmentableIpPacketBuilder<I: GsoIpExt> {
    /// The segment header template borrowed from this type.
    type Builder: SegmentableIpPacketBuilder<I>;

    /// Attempts to borrow a segment header template, returning an error if
    /// this builder's headers can't be replicated into every segment.
    fn try_as_segmentable(&self) -> Result<&Self::Builder, GsoError>;
}

impl AsSegmentableIpPacketBuilder<Ipv4> for Ipv4PacketBuilder {
    type Builder = Self;

    fn try_as_segmentable(&self) -> Result<&Self, GsoError> {
        Ok(self)
    }
}

impl AsSegmentableIpPacketBuilder<Ipv6> for Ipv6PacketBuilder {
    type Builder = Self;

    fn try_as_segmentable(&self) -> Result<&Self, GsoError> {
        Ok(self)
    }
}

impl<O> AsSegmentableIpPacketBuilder<Ipv4> for Ipv4PacketBuilderWithOptions<'_, O> {
    type Builder = !;

    fn try_as_segmentable(&self) -> Result<&!, GsoError> {
        // GSO doesn't currently support IPv4 options.
        Err(GsoError::UnsupportedHeaders)
    }
}

impl<O> AsSegmentableIpPacketBuilder<Ipv6> for Ipv6PacketBuilderWithHbhOptions<'_, O> {
    type Builder = !;

    fn try_as_segmentable(&self) -> Result<&!, GsoError> {
        // GSO doesn't currently support IPv6 extension headers.
        Err(GsoError::UnsupportedHeaders)
    }
}

/// A template for the IP header of each of the segments a packet is split into.
///
/// This is IP-layer counterpart of [`SegmentableTransportBuilder`].
pub trait SegmentableIpPacketBuilder<I: GsoIpExt> {
    /// The builder for a single segment's IP header.
    type SegmentBuilder: PacketBuilder<NetworkSerializationContext>
        + NestablePacketBuilder
        + AsFragmentableIpPacketBuilder<I>;

    /// Returns the header builder for the Nth segment, where N is a zero-based
    /// ordinal given by `index`.
    fn segment_builder(&self, index: u16, gso_info: GsoInfo) -> Self::SegmentBuilder;
}

impl SegmentableIpPacketBuilder<Ipv4> for Ipv4PacketBuilder {
    type SegmentBuilder = Self;

    fn segment_builder(&self, index: u16, gso_info: GsoInfo) -> Self {
        let GsoInfo { ipv4_id_mode, gso_size: _, gso_segs: _ } = gso_info;
        let mut builder = self.clone();
        match ipv4_id_mode {
            Some(Ipv4IdMode::Fixed) => {}
            Some(Ipv4IdMode::Incrementing) | None => {
                builder.id(self.read_id().wrapping_add(index));
            }
        }
        builder
    }
}

impl SegmentableIpPacketBuilder<Ipv6> for Ipv6PacketBuilder {
    type SegmentBuilder = Self;

    fn segment_builder(&self, _index: u16, _gso_info: GsoInfo) -> Self {
        // No header fields need to be updated.
        self.clone()
    }
}

impl SegmentableIpPacketBuilder<Ipv4> for ! {
    type SegmentBuilder = Ipv4PacketBuilder;

    fn segment_builder(&self, _index: u16, _gso_info: GsoInfo) -> Ipv4PacketBuilder {
        match *self {}
    }
}

impl SegmentableIpPacketBuilder<Ipv6> for ! {
    type SegmentBuilder = Ipv6PacketBuilder;

    fn segment_builder(&self, _index: u16, _gso_info: GsoInfo) -> Ipv6PacketBuilder {
        match *self {}
    }
}

// Allow both owned builders and builder references to be used as segment header
// templates.
impl<I: GsoIpExt, T: SegmentableIpPacketBuilder<I>> SegmentableIpPacketBuilder<I> for &T {
    type SegmentBuilder = T::SegmentBuilder;

    fn segment_builder(&self, index: u16, gso_info: GsoInfo) -> T::SegmentBuilder {
        T::segment_builder(*self, index, gso_info)
    }
}

/// The transport header template recovered by parsing a [`ForwardedPacket`].
#[derive(Clone, Debug)]
pub enum ParsedForwardedTransport<'a, A: IpAddress> {
    /// A TCP segment header.
    Tcp(TcpSegmentBuilderWithOptions<A, TcpOptionsRef<&'a [u8]>>),
    /// A UDP header.
    Udp(UdpPacketBuilder<A>),
}

impl<A: IpAddress> ParsedForwardedTransport<'_, A> {
    /// Returns the serialized header length shared by every segment.
    fn header_len(&self) -> usize {
        match self {
            Self::Tcp(builder) => builder.constraints().header_len(),
            Self::Udp(builder) => builder.constraints().header_len(),
        }
    }
}

impl<A: IpAddress> SegmentableTransportBuilder for ParsedForwardedTransport<'_, A> {
    fn segment_constraints(&self, segment: TransportSegmentInfo) -> PacketConstraints {
        match self {
            Self::Tcp(builder) => builder.segment_constraints(segment),
            Self::Udp(builder) => builder.segment_constraints(segment),
        }
    }

    fn segment_context_state(
        &self,
        segment: TransportSegmentInfo,
    ) -> <NetworkSerializationContext as SerializationContext>::ContextState {
        match self {
            Self::Tcp(builder) => builder.segment_context_state(segment),
            Self::Udp(builder) => builder.segment_context_state(segment),
        }
    }

    fn serialize_segment(
        &self,
        segment: TransportSegmentInfo,
        context: &mut NetworkSerializationContext,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    ) {
        match self {
            Self::Tcp(builder) => builder.serialize_segment(segment, context, target, body),
            Self::Udp(builder) => builder.serialize_segment(segment, context, target, body),
        }
    }
}

/// The transport header builder for a single segment, stamped from a
/// [`SegmentableTransportBuilder`] template.
pub(crate) struct TransportSegmentBuilder<'a, B: ?Sized> {
    template: &'a B,
    segment: TransportSegmentInfo,
}

impl<B: SegmentableTransportBuilder + ?Sized> NestablePacketBuilder
    for TransportSegmentBuilder<'_, B>
{
    fn constraints(&self) -> PacketConstraints {
        let Self { template, segment } = self;
        template.segment_constraints(*segment)
    }
}

impl<B: SegmentableTransportBuilder + ?Sized> PacketBuilder<NetworkSerializationContext>
    for TransportSegmentBuilder<'_, B>
{
    fn context_state(&self) -> <NetworkSerializationContext as SerializationContext>::ContextState {
        let Self { template, segment } = self;
        template.segment_context_state(*segment)
    }

    fn serialize(
        &self,
        context: &mut NetworkSerializationContext,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    ) {
        let Self { template, segment } = self;
        template.serialize_segment(*segment, context, target, body)
    }
}

/// A contiguous range of a [`SegmentablePayload`], implementing
/// [`InnerPacketBuilder`] for serializing a single segment's body.
pub(crate) struct PayloadSlice<'a, P: ?Sized> {
    payload: &'a P,
    offset: usize,
    len: usize,
}

impl<P: SegmentablePayload + ?Sized> InnerPacketBuilder for PayloadSlice<'_, P> {
    fn bytes_len(&self) -> usize {
        self.len
    }

    fn serialize(&self, buffer: &mut [u8]) {
        let Self { payload, offset, len } = self;
        assert_eq!(buffer.len(), *len);
        payload.copy_slice(*offset, buffer);
    }
}

/// The serializer for a single segment produced by a [`GsoSegmenter`].
type SegmentSerializer<'a, P, B, IB> = Nested<
    Nested<InnerSerializer<PayloadSlice<'a, P>, EmptyBuf>, TransportSegmentBuilder<'a, B>>,
    IB,
>;

/// Splits a single oversized packet into discrete segments.
///
/// Created via [`MaybeSegmentableIpSerializer::try_segmenter`], which fails if
/// the packet doesn't require (or doesn't support) software segmentation.
///
/// The header templates may be owned or borrowed (see
/// [`SegmentableIpPacketBuilder`] and [`SegmentableTransportBuilder`]); either
/// way, they are only copied once per emitted segment.
pub struct GsoSegmenter<'a, I: GsoIpExt, IB, B, P: ?Sized> {
    /// The template for each segment's IP header.
    ip_builder: IB,
    /// The template for each segment's transport header.
    transport_builder: B,
    /// The transport payload being split.
    payload: &'a P,
    /// The length of `payload`.
    payload_len: u16,
    /// The number of payload bytes already emitted.
    consumed: u16,
    /// The index of the next segment to be emitted.
    index: u16,
    gso_info: GsoInfo,
    _marker: PhantomData<I>,
}

impl<'a, I, IB, B, P> GsoSegmenter<'a, I, IB, B, P>
where
    I: GsoIpExt,
    IB: SegmentableIpPacketBuilder<I>,
    B: SegmentableTransportBuilder,
    P: SegmentablePayload + ?Sized,
{
    fn new(
        ip_builder: IB,
        transport_builder: B,
        payload: &'a P,
        gso_info: GsoInfo,
    ) -> Result<Self, GsoError> {
        let payload_len = payload.payload_len();
        if payload_len > usize::from(MAX_GSO_PAYLOAD_LEN) {
            return Err(GsoError::PayloadTooLong);
        }
        let payload_len =
            u16::try_from(payload_len).expect("payload length is at most MAX_GSO_PAYLOAD_LEN");
        Ok(Self {
            ip_builder,
            transport_builder,
            payload,
            payload_len,
            consumed: 0,
            index: 0,
            gso_info,
            _marker: PhantomData,
        })
    }

    /// Returns the serializer for the next segment and whether more segments
    /// are pending, or `None` once every segment has been emitted.
    ///
    /// Segments borrow the transport header template and payload from the
    /// segmenter, so this isn't an [`Iterator`].
    pub(crate) fn next_segment(
        &mut self,
    ) -> Option<(SegmentSerializer<'_, P, B, IB::SegmentBuilder>, bool)> {
        let Self {
            ip_builder,
            transport_builder,
            payload,
            payload_len,
            consumed,
            index,
            gso_info,
            _marker: _,
        } = self;
        let GsoInfo { gso_size: max_segment_body, gso_segs: _, ipv4_id_mode: _ } = gso_info;

        let remaining = *payload_len - *consumed;
        if remaining == 0 {
            return None;
        }
        let take = remaining.min(max_segment_body.get());
        let has_more = take < remaining;
        // `GsoSegmenter::new` already verified `*payload_len == payload.payload_len()`,
        // and `*consumed + take <= *payload_len`.
        let segment_body = PayloadSlice {
            payload: *payload,
            offset: usize::from(*consumed),
            len: usize::from(take),
        };
        let transport_builder = TransportSegmentBuilder {
            template: &*transport_builder,
            segment: TransportSegmentInfo { offset: *consumed, has_more },
        };
        let ip_builder = ip_builder.segment_builder(*index, *gso_info);

        *consumed += take;
        *index = index.checked_add(1).expect("number of segments cannot exceed u16::MAX");

        Some((
            segment_body.into_serializer().wrap_in(transport_builder).wrap_in(ip_builder),
            has_more,
        ))
    }
}

/// Transport protocols supported for software GSO segmentation.
enum GsoTransportProtocol {
    Tcp,
    Udp,
}

impl GsoTransportProtocol {
    fn try_from_ip_proto<I: IpExt>(proto: I::Proto) -> Result<Self, GsoError> {
        let ip_proto = I::map_ip_in(
            proto,
            |proto| match proto {
                Ipv4Proto::Proto(proto) => Some(proto),
                Ipv4Proto::Icmp | Ipv4Proto::Igmp | Ipv4Proto::Other(_) => None,
            },
            |proto| match proto {
                Ipv6Proto::Proto(proto) => Some(proto),
                Ipv6Proto::Icmpv6 | Ipv6Proto::NoNextHeader | Ipv6Proto::Other(_) => None,
            },
        )
        .ok_or(GsoError::NotSegmentable)?;
        match ip_proto {
            IpProto::Tcp => Ok(Self::Tcp),
            IpProto::Udp => Ok(Self::Udp),
            IpProto::Ipv4Encap | IpProto::Ipv6Encap | IpProto::Esp | IpProto::Reserved => {
                Err(GsoError::NotSegmentable)
            }
        }
    }
}

/// Creates a segmenter from a parsed IP packet and its body slice.
///
/// `ip_body` is passed separately (rather than obtained via `IpPacket::body`)
/// so the returned segmenter borrows from `'a` instead of `packet`, allowing
/// `packet` to be consumed by [`GsoIpExt::try_segmented_packet_builder`].
fn segmenter_from_packet<'a, I: GsoIpExt>(
    packet: I::Packet<&'a [u8]>,
    ip_body: &'a [u8],
    gso_info: GsoInfo,
) -> Result<
    GsoSegmenter<
        'a,
        I,
        I::ForwardedSegmentBuilder<'a>,
        ParsedForwardedTransport<'a, I::Addr>,
        [u8],
    >,
    GsoError,
> {
    let proto = GsoTransportProtocol::try_from_ip_proto::<I>(packet.proto())?;
    let (src_ip, dst_ip) = (packet.src_ip(), packet.dst_ip());
    let ip_builder = I::try_segmented_packet_builder(packet)?;
    let (transport_builder, payload) = parse_transport(proto, src_ip, dst_ip, ip_body)?;

    GsoSegmenter::new(ip_builder, transport_builder, payload, gso_info)
}

/// Creates a segmenter for the IP packet serialized in `packet_bytes`.
///
/// Recovers the builders by parsing the packet, which is only necessary when
/// the stack doesn't hold them anymore; see
/// [`MaybeSegmentableIpSerializer::try_segmenter`].
fn segmenter_from_packet_bytes<I: GsoIpExt>(
    packet_bytes: &[u8],
    gso_info: GsoInfo,
) -> Result<
    GsoSegmenter<
        '_,
        I,
        I::ForwardedSegmentBuilder<'_>,
        ParsedForwardedTransport<'_, I::Addr>,
        [u8],
    >,
    GsoError,
> {
    let mut buffer = packet_bytes;
    let packet = <I as IpExt>::Packet::parse(&mut buffer, ()).map_err(|_| GsoError::Parse)?;
    // Re-slice the IP body from `packet_bytes` for transport parsing because
    // `packet` is consumed by `segmenter_from_packet`.
    let meta = packet.parse_metadata();
    let ip_body = &packet_bytes[meta.header_len()..][..meta.body_len()];
    segmenter_from_packet(packet, ip_body, gso_info)
}

/// Parses the transport header and payload from `ip_body`.
fn parse_transport<A: IpAddress>(
    proto: GsoTransportProtocol,
    src_ip: A,
    dst_ip: A,
    ip_body: &[u8],
) -> Result<(ParsedForwardedTransport<'_, A>, &[u8]), GsoError> {
    let mut transport_bytes = ip_body;
    // GRO produced this packet after verifying the transport-layer checksums of
    // the source packets, so there's no need to verify the checksum of the
    // coalesced packet here.
    let mut parsing_context = NetworkParsingContext::new(ChecksumRxOffloading::FullyOffloaded);
    match proto {
        GsoTransportProtocol::Tcp => {
            let tcp = TcpSegment::parse(
                &mut transport_bytes,
                TcpParseArgs::with_context(src_ip, dst_ip, &mut parsing_context),
            )
            .map_err(|_| GsoError::Parse)?;
            let (builder, body) = tcp.into_builder_and_body(src_ip, dst_ip);
            Ok((ParsedForwardedTransport::Tcp(builder), body))
        }
        GsoTransportProtocol::Udp => {
            let udp = UdpPacket::parse(
                &mut transport_bytes,
                UdpParseArgs::with_context(src_ip, dst_ip, &mut parsing_context),
            )
            .map_err(|_| GsoError::Parse)?;
            let (builder, body) = udp.into_builder_and_body(
                src_ip,
                dst_ip,
                UdpChecksumBehavior::PreserveUnchecksummed,
            );
            Ok((ParsedForwardedTransport::Udp(builder), body))
        }
    }
}

/// Serialized GSO segments stored contiguously in a single flat buffer.
///
/// Every non-final segment has identical length `segment_len` (same link
/// prefix, IP header, transport header, and `gso_size` payload), and the final
/// segment has length in `1..=segment_len`, so [`Self::iter`] yields each
/// segment via [`slice::chunks`] without per-segment heap allocations.
#[derive(Debug, Eq, PartialEq)]
pub struct GsoSegments {
    buf: Vec<u8>,
    segment_len: usize,
}

impl GsoSegments {
    /// Returns an iterator over the serialized bytes of each segment.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        self.buf.chunks(self.segment_len)
    }
}

/// Prefix-free serialized IPv4 or IPv6 GSO segments produced from an
/// [`IpExt::Packet`], carrying the IP version in its type so segments can be
/// iterated as parsed packets without relying on caller discipline.
#[derive(Debug, Eq, PartialEq)]
pub struct GsoPacketSegments<I: Ip>(GsoSegments, IpVersionMarker<I>);

impl<I: IpExt> GsoPacketSegments<I> {
    /// Returns an iterator over the parsed IP packets of each segment.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = I::Packet<&[u8]>> {
        let Self(segments, IpVersionMarker { .. }) = self;
        segments.iter().map(|mut seg_bytes| {
            I::Packet::parse(&mut seg_bytes, ()).expect("GSO segment must be a valid IP packet")
        })
    }
}

/// A [`LayoutBufferAlloc`] that appends serialized bytes into a single flat
/// `Vec<u8>`.
struct AppendVecAlloc<'a>(&'a mut Vec<u8>);

impl<'a> LayoutBufferAlloc<Buf<&'a mut [u8]>> for AppendVecAlloc<'a> {
    type Error = !;

    fn layout_alloc(
        self,
        prefix: usize,
        body: usize,
        suffix: usize,
    ) -> Result<Buf<&'a mut [u8]>, Self::Error> {
        let Self(buf) = self;
        let start = buf.len();
        buf.resize(start + prefix + body + suffix, 0);
        Ok(Buf::new(&mut buf[start..], prefix..(prefix + body)))
    }
}

/// Segments a parsed coalesced IP packet into serialized buffers stored in a
/// single flat allocation, each prefixed verbatim with `prefix`.
///
/// Returns an error if `packet` is not segmentable, including when its
/// transport payload is empty.
#[inline(never)]
pub fn segment_packet_with_prefix<I: GsoIpExt>(
    packet: I::Packet<&[u8]>,
    gso_info: GsoInfo,
    prefix: &[u8],
) -> Result<GsoSegments, GsoError> {
    let ip_hdr_len = packet.parse_metadata().header_len();
    let mut segmenter = segmenter_from_packet::<I>(packet.as_ref(), packet.body(), gso_info)?;
    if segmenter.payload_len == 0 {
        return Err(GsoError::NotSegmentable);
    }

    let per_seg_hdr_len = prefix.len() + ip_hdr_len + segmenter.transport_builder.header_len();
    let segment_len = per_seg_hdr_len + usize::from(gso_info.gso_size.get());
    let total_bytes =
        usize::from(gso_info.gso_segs.get()) * per_seg_hdr_len + usize::from(segmenter.payload_len);
    let mut buf = Vec::with_capacity(total_bytes);

    while let Some((segment, _has_more)) = segmenter.next_segment() {
        buf.extend_from_slice(prefix);
        let serialized = segment
            .serialize_new_buf(
                &mut NetworkSerializationContext::default(),
                PacketConstraints::UNCONSTRAINED,
                AppendVecAlloc(&mut buf),
            )
            .map_err(|err| match err {
                SerializeError::SizeLimitExceeded => GsoError::PayloadTooLong,
            })?;
        debug_assert_eq!(serialized.prefix_len(), 0);
        debug_assert_eq!(serialized.suffix_len(), 0);
    }

    Ok(GsoSegments { buf, segment_len })
}

/// Segments a parsed coalesced IP packet into serialized IP packets stored in a
/// single flat allocation.
///
/// Returns an error if `packet` is not segmentable, including when its
/// transport payload is empty.
pub fn segment_packet<I: GsoIpExt>(
    packet: I::Packet<&[u8]>,
    gso_info: GsoInfo,
) -> Result<GsoPacketSegments<I>, GsoError> {
    segment_packet_with_prefix::<I>(packet, gso_info, &[])
        .map(|segments| GsoPacketSegments(segments, IpVersionMarker::new()))
}

/// Where a packet requiring software segmentation came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GsoSource {
    /// The packet is being forwarded.
    ///
    /// Only GRO attaches GSO metadata to received packets, so forwarded packets
    /// requiring segmentation must have been coalesced by GRO.
    Forwarded,
    /// The packet was generated by the local stack as a large segment.
    Local,
}

/// Counters kept by the IP stack pertaining to software segmentation, kept
/// separately for each [`GsoSource`].
#[derive(Default, Debug)]
#[cfg_attr(
    any(test, feature = "testutils"),
    derive(PartialEq, netstack3_macros::CounterCollection)
)]
pub struct GsoCounters<C = Counter> {
    /// Counters for [`GsoSource::Forwarded`] frames.
    pub forwarded: GsoSourceCounters<C>,
    /// Counters for [`GsoSource::Local`] frames.
    pub local: GsoSourceCounters<C>,
}

impl GsoCounters {
    pub(crate) fn for_source(&self, source: GsoSource) -> &GsoSourceCounters {
        let Self { forwarded, local } = self;
        match source {
            GsoSource::Forwarded => forwarded,
            GsoSource::Local => local,
        }
    }
}

/// Software segmentation counters for frames from a single [`GsoSource`].
#[derive(Default, Debug)]
#[cfg_attr(
    any(test, feature = "testutils"),
    derive(PartialEq, netstack3_macros::CounterCollection)
)]
pub struct GsoSourceCounters<C = Counter> {
    /// The number of IP frames requiring segmentation on egress.
    pub segmentation_required: C,
    /// The total number of segments produced by segmentation.
    pub segments: C,
    /// The number of [`GsoError::Parse`] errors encountered.
    pub error_parse: C,
    /// The number of [`GsoError::NotSegmentable`] errors encountered.
    pub error_not_segmentable: C,
    /// The number of [`GsoError::UnsupportedHeaders`] errors encountered.
    pub error_unsupported_headers: C,
    /// The number of [`GsoError::PayloadTooLong`] errors encountered.
    pub error_payload_too_long: C,
}

impl GsoSourceCounters {
    pub(crate) fn error_counter(&self, error: &GsoError) -> &Counter {
        match error {
            GsoError::Parse => &self.error_parse,
            GsoError::NotSegmentable => &self.error_not_segmentable,
            GsoError::UnsupportedHeaders => &self.error_unsupported_headers,
            GsoError::PayloadTooLong => &self.error_payload_too_long,
        }
    }
}

/// GSO test utilities.
#[cfg(any(test, feature = "testutils"))]
pub(crate) mod testutil {
    use alloc::vec::Vec;

    use netstack3_base::{GsoInfo, NetworkSerializationContext};
    use packet::Serializer as _;

    use super::{GsoError, GsoIpExt, segmenter_from_packet_bytes};

    /// Segments the IP packet serialized in `packet_bytes` according to
    /// `gso_info` and returns the serialized segments, in order.
    ///
    /// Returns a [`GsoError`] if the packet can't be segmented, e.g. if its
    /// headers don't parse or it doesn't carry a segmentable transport.
    ///
    /// Panics if a segment fails to serialize.
    pub fn segment_packet_bytes<I: GsoIpExt>(
        packet_bytes: &[u8],
        gso_info: GsoInfo,
    ) -> Result<Vec<Vec<u8>>, GsoError> {
        let mut segmenter = segmenter_from_packet_bytes::<I>(packet_bytes, gso_info)?;
        let mut segments = Vec::new();
        while let Some((segment, _has_more)) = segmenter.next_segment() {
            segments.push(
                segment
                    .serialize_vec_outer(&mut NetworkSerializationContext::default())
                    .map_err(|(err, _serializer)| err)
                    .expect("serialize segment")
                    .unwrap_b()
                    .into_inner(),
            );
        }
        Ok(segments)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloc::vec::Vec;
    use core::num::NonZeroU16;

    use ip_test_macro::ip_test;
    use net_types::Witness as _;
    use net_types::ip::{Ip, IpVersion};
    use netstack3_base::FragmentedPayload;
    use netstack3_base::testutil::{TEST_ADDRS_V4, TEST_ADDRS_V6, TestIpExt};
    use netstack3_filter::{DynTransportSerializer, FilterIpExt};
    use packet::{Buf, ParseBuffer as _, Serializer};
    use packet_formats::icmp::{IcmpEchoRequest, IcmpIpExt, IcmpPacketBuilder, IcmpZeroCode};
    use packet_formats::ip::{IpPacketBuilder as _, IpProto};
    use packet_formats::ipv4::Ipv4Packet;
    use packet_formats::ipv4::options::Ipv4Option;
    use packet_formats::ipv6::ext_hdrs::{
        ExtensionHeaderOptionAction, HopByHopOption, HopByHopOptionData,
    };
    use packet_formats::ipv6::{
        IPV6_FIXED_HDR_LEN, IPV6_PAYLOAD_LEN_BYTE_RANGE, Ipv6Packet,
        Ipv6PacketBuilderWithFragmentHeader,
    };
    use packet_formats::tcp::TcpSegmentBuilder;
    use packet_formats::tcp::options::{
        TcpOptions as _, TcpOptionsBuilder, TcpSackBlock, TimestampOption,
    };
    use test_case::{test_case, test_matrix};

    const SRC_PORT: NonZeroU16 = NonZeroU16::new(1234).unwrap();
    const DST_PORT: NonZeroU16 = NonZeroU16::new(80).unwrap();
    const SEQ_NUM: u32 = 100;
    const TTL: u8 = 64;
    /// The payload length in the split segments (aside from a potentially
    /// shorter last segment).
    const GSO_SIZE: NonZeroU16 = NonZeroU16::new(100).unwrap();
    /// The number of segments a [`PAYLOAD_LEN`]-long payload splits into.
    const NUM_SEGMENTS: usize = 3;
    /// The payload length of the final, partially filled segment of
    /// [`PAYLOAD_LEN`].
    const LAST_SEGMENT_LEN: usize = GSO_SIZE.get() as usize / 2;
    /// A payload length that splits into [`NUM_SEGMENTS`] segments, the last
    /// one partially filled.
    const PAYLOAD_LEN: usize = (NUM_SEGMENTS - 1) * GSO_SIZE.get() as usize + LAST_SEGMENT_LEN;
    /// The TCP Timestamp option carried by the packets under test.
    const TIMESTAMP: TimestampOption = TimestampOption::new(1, 2);
    /// The TCP SACK blocks carried by the packets under test.
    static SACK_BLOCKS: [TcpSackBlock; 2] = [TcpSackBlock::new(10, 20), TcpSackBlock::new(30, 40)];

    /// Where a [`GsoSegmenter`] under test gets its header templates from.
    #[derive(Clone, Copy, Debug)]
    enum PacketSource {
        /// Parsed from the bytes of a serialized packet, as for packets
        /// coalesced by GRO.
        Bytes,
        /// Borrowed from the builders of a packet that hasn't been serialized,
        /// as for packets generated by the socket layer.
        Serializer,
        /// Borrowed from the builders of a packet that hasn't been serialized,
        /// through a type-erased [`DynTransportSerializer`].
        DynSerializer,
    }

    fn gso_info<I: Ip>(id_mode: Ipv4IdMode) -> GsoInfo {
        let ipv4_id_mode = match I::VERSION {
            IpVersion::V4 => Some(id_mode),
            IpVersion::V6 => None,
        };
        GsoInfo {
            gso_size: GSO_SIZE,
            gso_segs: NonZeroU16::new(NUM_SEGMENTS as u16).unwrap(),
            ipv4_id_mode,
        }
    }

    /// The transport-layer serializer for the TCP packets under test.
    type TcpTransportSerializer<P, I> = Nested<
        InnerSerializer<P, EmptyBuf>,
        TcpSegmentBuilderWithOptions<<I as Ip>::Addr, TcpOptionsBuilder<'static>>,
    >;

    /// Returns a serializer for a TCP segment carrying `payload`, shaped like
    /// the one the TCP socket layer hands to the IP socket layer.
    fn new_tcp_transport_serializer<I: TestIpExt, P: InnerPacketBuilder>(
        payload: P,
        fin: bool,
        psh: bool,
    ) -> TcpTransportSerializer<P, I> {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        let mut prefix_builder =
            TcpSegmentBuilder::new(src_ip, dst_ip, SRC_PORT, DST_PORT, SEQ_NUM, None, u16::MAX);
        prefix_builder.fin(fin);
        prefix_builder.psh(psh);
        // Only options that may appear on data segments are included: options
        // that are only valid during the handshake (e.g. MSS or Window Scale)
        // are never seen by GSO.
        let options = TcpOptionsBuilder {
            timestamp: Some(TIMESTAMP),
            sack_blocks: Some(&SACK_BLOCKS),
            ..Default::default()
        };
        payload.into_serializer().wrap_in(
            TcpSegmentBuilderWithOptions::new(prefix_builder, options).expect("create builder"),
        )
    }

    /// Returns the IP header builder for the TCP packets under test.
    fn new_ip_builder<I: TestIpExt>() -> I::PacketBuilder<NetworkSerializationContext> {
        I::PacketBuilder::new(
            I::TEST_ADDRS.local_ip.get(),
            I::TEST_ADDRS.remote_ip.get(),
            TTL,
            IpProto::Tcp.into(),
        )
    }

    /// Returns a serializer for a TCP packet carrying `payload`, shaped like
    /// the one the TCP socket layer hands to the IP layer.
    fn new_tcp_serializer<'a, I: TestIpExt + GsoIpExt>(
        payload: &'a [u8],
        fin: bool,
        psh: bool,
    ) -> impl MaybeSegmentableIpSerializer<I> + Serializer<NetworkSerializationContext> + 'a {
        new_tcp_transport_serializer::<I, _>(payload, fin, psh).wrap_in(new_ip_builder::<I>())
    }

    /// Serializes a TCP packet with `payload` for IP version `I`.
    fn new_tcp_packet<I: TestIpExt + GsoIpExt>(payload: &[u8], fin: bool, psh: bool) -> Vec<u8> {
        new_tcp_serializer::<I>(payload, fin, psh)
            .serialize_vec_outer_no_reuse(&mut NetworkSerializationContext::default())
            .expect("serialize packet")
            .into_inner()
    }

    /// Creates a TCP packet carrying `payload` and splits it into
    /// `gso_info`-sized segments, returning each segment serialized.
    fn create_and_segment_tcp_packet<I: TestIpExt + GsoIpExt + FilterIpExt>(
        source: PacketSource,
        payload: &[u8],
        fin: bool,
        psh: bool,
        gso_info: GsoInfo,
    ) -> Vec<Buf<Vec<u8>>> {
        match source {
            PacketSource::Bytes => {
                let packet = new_tcp_packet::<I>(payload, fin, psh);
                collect_segments(
                    segmenter_from_packet_bytes::<I>(&packet, gso_info).expect("create segmenter"),
                )
            }
            PacketSource::Serializer => {
                let serializer = new_tcp_serializer::<I>(payload, fin, psh);
                collect_segments(serializer.try_segmenter(gso_info).expect("create segmenter"))
            }
            PacketSource::DynSerializer => {
                // Split `payload` across two discontiguous slices to exercise
                // `FragmentedPayload` behind `DynTransportSerializer` as well.
                let mid = payload.len() / 2;
                let frag = FragmentedPayload::new([&payload[..mid], &payload[mid..]]);
                let mut transport = new_tcp_transport_serializer::<I, _>(frag, fin, psh);
                let serializer =
                    DynTransportSerializer::<I>::new(&mut transport).wrap_in(new_ip_builder::<I>());
                collect_segments(serializer.try_segmenter(gso_info).expect("create segmenter"))
            }
        }
    }

    /// Collects all the segments produced by `segmenter`.
    fn collect_segments<I, IB, B, P>(
        mut segmenter: GsoSegmenter<'_, I, IB, B, P>,
    ) -> Vec<Buf<Vec<u8>>>
    where
        I: GsoIpExt,
        IB: SegmentableIpPacketBuilder<I>,
        B: SegmentableTransportBuilder,
        P: SegmentablePayload + ?Sized,
    {
        let mut segments = Vec::new();
        let mut expect_more = true;
        while let Some((segment, has_more)) = segmenter.next_segment() {
            // `has_more` must agree with the segmenter running out of segments.
            assert!(expect_more);
            expect_more = has_more;
            let segment = segment
                .serialize_vec_outer(&mut NetworkSerializationContext::default())
                .map_err(|(err, _serializer)| err)
                .expect("serialize segment")
                .unwrap_b();
            segments.push(segment);
        }
        assert!(!expect_more);
        segments
    }

    /// Parses the IP header of `buf`, asserting that its fields match what's
    /// expected for protocol `proto` and segment `index`.
    fn check_ip_packet<I: TestIpExt>(
        buf: &mut Buf<Vec<u8>>,
        proto: IpProto,
        index: u16,
        id_mode: Ipv4IdMode,
    ) {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        let packet = buf.parse::<<I as IpExt>::Packet<_>>().expect("parse IP packet");
        assert_eq!(packet.src_ip(), src_ip);
        assert_eq!(packet.dst_ip(), dst_ip);
        assert_eq!(packet.proto(), proto.into());
        assert_eq!(packet.ttl(), TTL);
        I::map_ip_in(
            &packet,
            |packet| {
                let expected_id = match id_mode {
                    Ipv4IdMode::Fixed => 0,
                    Ipv4IdMode::Incrementing => index,
                };
                assert_eq!(packet.id(), expected_id);
            },
            |_packet| {},
        );
    }

    /// Parses `buf` and returns its TCP payload, asserting that the
    /// headers match what's expected of the segment at `index`.
    fn check_tcp_ip_packet<I: TestIpExt>(
        buf: &mut Buf<Vec<u8>>,
        index: u16,
        id_mode: Ipv4IdMode,
        fin: bool,
        psh: bool,
    ) -> Vec<u8> {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        check_ip_packet::<I>(buf, IpProto::Tcp, index, id_mode);

        let tcp = buf
            .parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(src_ip, dst_ip))
            .expect("parse TCP segment");
        assert_eq!(tcp.src_port(), SRC_PORT);
        assert_eq!(tcp.dst_port(), DST_PORT);
        assert_eq!(tcp.fin(), fin);
        assert_eq!(tcp.psh(), psh);
        assert_eq!(tcp.options().timestamp(), Some(&TIMESTAMP));
        assert_eq!(tcp.options().sack_blocks(), Some(&SACK_BLOCKS[..]));
        tcp.body().to_vec()
    }

    /// Parses `buf` and returns its UDP payload, asserting that the
    /// headers match what's expected of the datagram at `index`.
    fn check_udp_datagram<I: TestIpExt>(
        buf: &mut Buf<Vec<u8>>,
        index: u16,
        id_mode: Ipv4IdMode,
    ) -> Vec<u8> {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        check_ip_packet::<I>(buf, IpProto::Udp, index, id_mode);

        // Parsing validates each datagram's length and checksum.
        let udp = buf
            .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(src_ip, dst_ip))
            .expect("parse UDP packet");
        assert_eq!(udp.src_port(), Some(SRC_PORT));
        assert_eq!(udp.dst_port(), DST_PORT);
        assert!(udp.checksummed());
        udp.body().to_vec()
    }

    #[ip_test(I)]
    #[test_matrix(
        [PacketSource::Bytes, PacketSource::Serializer, PacketSource::DynSerializer],
        [Ipv4IdMode::Incrementing, Ipv4IdMode::Fixed],
        [LAST_SEGMENT_LEN, usize::from(GSO_SIZE.get())],
        [true, false],
        [true, false]
    )]
    fn segments_tcp_packet<I: TestIpExt + GsoIpExt + FilterIpExt>(
        source: PacketSource,
        id_mode: Ipv4IdMode,
        last_segment_len: usize,
        fin: bool,
        psh: bool,
    ) {
        let payload = netstack3_base::testutil::test_payload(
            (NUM_SEGMENTS - 1) * usize::from(GSO_SIZE.get()) + last_segment_len,
        );
        let mut segments =
            create_and_segment_tcp_packet::<I>(source, &payload, fin, psh, gso_info::<I>(id_mode));
        let num_segments = segments.len();
        assert_eq!(num_segments, NUM_SEGMENTS);

        let mut collected = Vec::new();
        for (index, segment) in segments.iter_mut().enumerate() {
            let last = index == num_segments - 1;
            // FIN and PSH are only kept on the last segment.
            let expect_fin = last && fin;
            let expect_psh = last && psh;
            let body = check_tcp_ip_packet::<I>(
                segment,
                u16::try_from(index).unwrap(),
                id_mode,
                expect_fin,
                expect_psh,
            );
            assert_eq!(
                body.len(),
                if last { last_segment_len } else { usize::from(GSO_SIZE.get()) }
            );
            collected.extend_from_slice(&body);
        }
        assert_eq!(collected, payload);
    }

    /// Returns a serializer for a UDP datagram carrying `payload`, shaped like
    /// the one the UDP socket layer hands to the IP socket layer.
    fn new_udp_transport_serializer<I: TestIpExt>(
        payload: &[u8],
    ) -> Nested<Buf<Vec<u8>>, UdpPacketBuilder<I::Addr>> {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        Buf::new(payload.to_vec(), ..).wrap_in(UdpPacketBuilder::new(
            src_ip,
            dst_ip,
            Some(SRC_PORT),
            DST_PORT,
        ))
    }

    /// Creates a UDP packet carrying `payload` and splits it into
    /// `gso_info`-sized datagrams, returning each one serialized.
    fn create_and_segment_udp_packet<I: TestIpExt + GsoIpExt + FilterIpExt>(
        source: PacketSource,
        payload: &[u8],
        gso_info: GsoInfo,
    ) -> Vec<Buf<Vec<u8>>> {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        let ip_builder = I::PacketBuilder::new(src_ip, dst_ip, TTL, IpProto::Udp.into());
        let mut transport = new_udp_transport_serializer::<I>(payload);
        match source {
            PacketSource::Bytes => {
                let packet = transport
                    .wrap_in(ip_builder)
                    .serialize_vec_outer(&mut NetworkSerializationContext::default())
                    .map_err(|(err, _serializer)| err)
                    .expect("serialize packet")
                    .unwrap_b()
                    .into_inner();
                collect_segments(
                    segmenter_from_packet_bytes::<I>(&packet, gso_info).expect("create segmenter"),
                )
            }
            PacketSource::Serializer => {
                let serializer = transport.wrap_in(ip_builder);
                collect_segments(serializer.try_segmenter(gso_info).expect("create segmenter"))
            }
            PacketSource::DynSerializer => {
                let serializer =
                    DynTransportSerializer::<I>::new(&mut transport).wrap_in(ip_builder);
                collect_segments(serializer.try_segmenter(gso_info).expect("create segmenter"))
            }
        }
    }

    #[ip_test(I)]
    #[test_matrix(
        [PacketSource::Bytes, PacketSource::Serializer, PacketSource::DynSerializer],
        [Ipv4IdMode::Incrementing, Ipv4IdMode::Fixed],
        [LAST_SEGMENT_LEN, usize::from(GSO_SIZE.get())]
    )]
    fn segments_udp_packet<I: TestIpExt + GsoIpExt + FilterIpExt>(
        source: PacketSource,
        id_mode: Ipv4IdMode,
        last_segment_len: usize,
    ) {
        let payload = netstack3_base::testutil::test_payload(
            (NUM_SEGMENTS - 1) * usize::from(GSO_SIZE.get()) + last_segment_len,
        );
        let mut segments =
            create_and_segment_udp_packet::<I>(source, &payload, gso_info::<I>(id_mode));
        let num_segments = segments.len();
        assert_eq!(num_segments, NUM_SEGMENTS);

        let mut collected = Vec::new();
        for (index, segment) in segments.iter_mut().enumerate() {
            let last = index == num_segments - 1;
            let body = check_udp_datagram::<I>(segment, u16::try_from(index).unwrap(), id_mode);
            assert_eq!(
                body.len(),
                if last { last_segment_len } else { usize::from(GSO_SIZE.get()) }
            );
            collected.extend_from_slice(&body);
        }
        assert_eq!(collected, payload);
    }

    #[test]
    fn segments_unchecksummed_ipv4_udp_packet() {
        let src_ip = Ipv4::TEST_ADDRS.local_ip.get();
        let dst_ip = Ipv4::TEST_ADDRS.remote_ip.get();
        let payload = netstack3_base::testutil::test_payload(PAYLOAD_LEN);
        let ip_builder = Ipv4PacketBuilder::new(src_ip, dst_ip, TTL, IpProto::Udp.into());
        let udp_builder =
            UdpPacketBuilder::new_unchecksummed(src_ip, dst_ip, Some(SRC_PORT), DST_PORT);
        let packet = Buf::new(payload.clone(), ..)
            .wrap_in(udp_builder)
            .wrap_in(ip_builder)
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .map_err(|(err, _serializer)| err)
            .expect("serialize packet")
            .unwrap_b()
            .into_inner();
        let mut segments = collect_segments(
            segmenter_from_packet_bytes::<Ipv4>(
                &packet,
                gso_info::<Ipv4>(Ipv4IdMode::Incrementing),
            )
            .expect("create segmenter"),
        );
        assert_eq!(segments.len(), NUM_SEGMENTS);

        let mut collected = Vec::new();
        for segment in &mut segments {
            let ip = segment.parse::<Ipv4Packet<_>>().expect("parse IPv4 segment");
            let mut body = ip.body();
            let udp = UdpPacket::parse(&mut body, UdpParseArgs::new(src_ip, dst_ip))
                .expect("parse UDP segment");
            assert!(!udp.checksummed());
            collected.extend_from_slice(udp.body());
        }
        assert_eq!(collected, payload);
    }

    #[ip_test(I)]
    #[test_case(false; "concrete")]
    #[test_case(true; "dyn")]
    fn rejects_non_tcp_or_udp_serializer<I: TestIpExt + GsoIpExt + FilterIpExt>(
        dyn_serializer: bool,
    ) {
        let payload = netstack3_base::testutil::test_payload(PAYLOAD_LEN);
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        let mut transport = Buf::new(payload, ..).wrap_in(IcmpPacketBuilder::<I, _>::new(
            src_ip,
            dst_ip,
            IcmpZeroCode,
            IcmpEchoRequest::new(1, 2),
        ));
        let ip_builder = I::PacketBuilder::new(src_ip, dst_ip, TTL, I::ICMP_IP_PROTO);
        let gso_info = gso_info::<I>(Ipv4IdMode::Incrementing);
        let err = if dyn_serializer {
            DynTransportSerializer::<I>::new(&mut transport)
                .wrap_in(ip_builder)
                .try_segmenter(gso_info)
                .err()
        } else {
            transport.wrap_in(ip_builder).try_segmenter(gso_info).err()
        };
        assert_eq!(err, Some(GsoError::NotSegmentable));
    }

    #[ip_test(I)]
    #[test_case(PacketSource::Bytes; "bytes")]
    #[test_case(PacketSource::Serializer; "serializer")]
    #[test_case(PacketSource::DynSerializer; "dyn_serializer")]
    fn segments_advance_sequence_numbers<I: TestIpExt + GsoIpExt + FilterIpExt>(
        source: PacketSource,
    ) {
        let payload = netstack3_base::testutil::test_payload(PAYLOAD_LEN);
        let fin = false;
        let psh = true;
        let seq_nums: Vec<u32> = create_and_segment_tcp_packet::<I>(
            source,
            &payload,
            fin,
            psh,
            gso_info::<I>(Ipv4IdMode::Incrementing),
        )
        .into_iter()
        .map(|mut segment| {
            let _ = segment.parse::<<I as IpExt>::Packet<_>>().expect("parse IP packet");
            segment
                .parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(
                    I::TEST_ADDRS.local_ip.get(),
                    I::TEST_ADDRS.remote_ip.get(),
                ))
                .expect("parse TCP segment")
                .seq_num()
        })
        .collect();
        let gso_size = u32::from(GSO_SIZE.get());
        let expected: Vec<u32> =
            (0..NUM_SEGMENTS).map(|i| SEQ_NUM + u32::try_from(i).unwrap() * gso_size).collect();
        assert_eq!(seq_nums, expected);
    }

    #[ip_test(I)]
    fn rejects_non_tcp_or_udp<I: TestIpExt + GsoIpExt + IcmpIpExt>() {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        let packet = Buf::new(netstack3_base::testutil::test_payload(PAYLOAD_LEN), ..)
            .wrap_in(IcmpPacketBuilder::<I, _>::new(
                src_ip,
                dst_ip,
                IcmpZeroCode,
                IcmpEchoRequest::new(1, 2),
            ))
            .wrap_in(I::PacketBuilder::new(src_ip, dst_ip, TTL, I::ICMP_IP_PROTO))
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .map_err(|(err, _serializer)| err)
            .expect("serialize packet")
            .unwrap_b()
            .into_inner();
        assert_eq!(
            segmenter_from_packet_bytes::<I>(&packet, gso_info::<I>(Ipv4IdMode::Incrementing))
                .err(),
            Some(GsoError::NotSegmentable)
        );
    }

    #[test]
    fn rejects_unparseable_packet() {
        let packet = [0u8; 8];
        assert_eq!(
            segmenter_from_packet_bytes::<Ipv6>(
                &packet[..],
                gso_info::<Ipv6>(Ipv4IdMode::Incrementing)
            )
            .err(),
            Some(GsoError::Parse)
        );
    }

    #[ip_test(I)]
    fn rejects_truncated_udp_packet<I: TestIpExt + GsoIpExt>() {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        let packet =
            serialize_packet(Buf::new([0u8; 4].to_vec(), ..).wrap_in(I::PacketBuilder::new(
                src_ip,
                dst_ip,
                TTL,
                IpProto::Udp.into(),
            )));
        assert_eq!(
            segmenter_from_packet_bytes::<I>(&packet, gso_info::<I>(Ipv4IdMode::Incrementing))
                .err(),
            Some(GsoError::Parse)
        );
    }

    #[test]
    fn rejects_ipv4_packet_with_options() {
        let src_ip = TEST_ADDRS_V4.local_ip.get();
        let dst_ip = TEST_ADDRS_V4.remote_ip.get();
        let packet = Buf::new(netstack3_base::testutil::test_payload(PAYLOAD_LEN), ..)
            .wrap_in(TcpSegmentBuilder::new(
                src_ip,
                dst_ip,
                SRC_PORT,
                DST_PORT,
                SEQ_NUM,
                None,
                u16::MAX,
            ))
            .wrap_in(
                Ipv4PacketBuilderWithOptions::new(
                    Ipv4PacketBuilder::new(src_ip, dst_ip, TTL, IpProto::Tcp.into()),
                    [Ipv4Option::RouterAlert { data: 0 }],
                )
                .expect("create builder"),
            )
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .map_err(|(err, _serializer)| err)
            .expect("serialize packet")
            .unwrap_b()
            .into_inner();
        assert_eq!(
            segmenter_from_packet_bytes::<Ipv4>(
                &packet,
                gso_info::<Ipv4>(Ipv4IdMode::Incrementing)
            )
            .err(),
            Some(GsoError::UnsupportedHeaders)
        );
    }

    #[test_case(true, FragmentOffset::ZERO; "more_fragments")]
    #[test_case(false, FragmentOffset::new(1).unwrap(); "nonzero_offset")]
    fn rejects_ipv4_fragment(mf: bool, fragment_offset: FragmentOffset) {
        let src_ip = TEST_ADDRS_V4.local_ip.get();
        let dst_ip = TEST_ADDRS_V4.remote_ip.get();
        let mut ip_builder = Ipv4PacketBuilder::new(src_ip, dst_ip, TTL, IpProto::Udp.into());
        ip_builder.mf_flag(mf);
        ip_builder.fragment_offset(fragment_offset);
        let packet = serialize_packet(
            new_udp_transport_serializer::<Ipv4>(&netstack3_base::testutil::test_payload(
                PAYLOAD_LEN,
            ))
            .wrap_in(ip_builder),
        );
        assert_eq!(
            segmenter_from_packet_bytes::<Ipv4>(
                &packet,
                gso_info::<Ipv4>(Ipv4IdMode::Incrementing)
            )
            .err(),
            Some(GsoError::UnsupportedHeaders)
        );
    }

    /// Returns a serialized IPv6 TCP packet carrying a [`PAYLOAD_LEN`]-long
    /// payload behind the IP builder returned by `ip_builder`.
    fn new_ipv6_tcp_packet<IB>(ip_builder: impl FnOnce(Ipv6PacketBuilder) -> IB) -> Vec<u8>
    where
        IB: PacketBuilder<NetworkSerializationContext> + NestablePacketBuilder,
    {
        let src_ip = TEST_ADDRS_V6.local_ip.get();
        let dst_ip = TEST_ADDRS_V6.remote_ip.get();
        Buf::new(netstack3_base::testutil::test_payload(PAYLOAD_LEN), ..)
            .wrap_in(TcpSegmentBuilder::new(
                src_ip,
                dst_ip,
                SRC_PORT,
                DST_PORT,
                SEQ_NUM,
                None,
                u16::MAX,
            ))
            .wrap_in(ip_builder(Ipv6PacketBuilder::new(src_ip, dst_ip, TTL, IpProto::Tcp.into())))
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .map_err(|(err, _serializer)| err)
            .expect("serialize packet")
            .unwrap_b()
            .into_inner()
    }

    #[test]
    fn segments_ipv6_packet_with_extension_headers() {
        let src_ip = TEST_ADDRS_V6.local_ip.get();
        let dst_ip = TEST_ADDRS_V6.remote_ip.get();
        let packet = new_ipv6_tcp_packet(|ip| {
            Ipv6PacketBuilderWithHbhOptions::new(
                ip,
                &[HopByHopOption {
                    action: ExtensionHeaderOptionAction::SkipAndContinue,
                    mutable: false,
                    data: HopByHopOptionData::RouterAlert { data: 0 },
                }],
            )
            .expect("create builder")
        });
        // The fixed header plus an 8-byte Hop-by-Hop Options header.
        let header_len = IPV6_FIXED_HDR_LEN + 8;

        let segments = collect_segments(
            segmenter_from_packet_bytes::<Ipv6>(&packet, gso_info::<Ipv6>(Ipv4IdMode::Fixed))
                .expect("create segmenter"),
        );
        assert_eq!(segments.len(), NUM_SEGMENTS);

        let (len_start, len_end) =
            (IPV6_PAYLOAD_LEN_BYTE_RANGE.start, IPV6_PAYLOAD_LEN_BYTE_RANGE.end);
        let mut collected = Vec::new();
        for mut segment in segments {
            // Everything but the payload length is reproduced verbatim.
            assert_eq!(segment.as_ref()[..len_start], packet[..len_start]);
            assert_eq!(segment.as_ref()[len_end..header_len], packet[len_end..header_len]);
            let _ = segment.parse::<Ipv6Packet<_>>().expect("parse IP packet");
            let tcp = segment
                .parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(src_ip, dst_ip))
                .expect("parse TCP segment");
            collected.extend_from_slice(tcp.body());
        }
        assert_eq!(collected, netstack3_base::testutil::test_payload(PAYLOAD_LEN));
    }

    #[test]
    fn rejects_ipv6_packet_with_fragment_header() {
        // An atomic fragment: a complete packet that nonetheless carries a
        // Fragment header.
        let packet = new_ipv6_tcp_packet(|ip| {
            Ipv6PacketBuilderWithFragmentHeader::new(ip, FragmentOffset::ZERO, false, 0x1234)
        });
        assert_eq!(
            segmenter_from_packet_bytes::<Ipv6>(&packet, gso_info::<Ipv6>(Ipv4IdMode::Fixed)).err(),
            Some(GsoError::UnsupportedHeaders)
        );
    }

    #[ip_test(I)]
    #[test_case(0, true; "first")]
    #[test_case(50, false; "last")]
    fn dyn_transport_segment_builder_matches_concrete<I: TestIpExt>(offset: u16, has_more: bool) {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        let mut prefix_builder =
            TcpSegmentBuilder::new(src_ip, dst_ip, SRC_PORT, DST_PORT, SEQ_NUM, None, u16::MAX);
        prefix_builder.fin(true);
        prefix_builder.psh(true);
        let template = TcpSegmentBuilderWithOptions::new(
            prefix_builder,
            TcpOptionsBuilder { timestamp: Some(TIMESTAMP), ..Default::default() },
        )
        .expect("create builder");
        let dyn_template: &dyn SegmentableTransportBuilder = &template;

        let segment = TransportSegmentInfo { offset, has_more };
        let concrete_segment = TransportSegmentBuilder { template: &template, segment };
        let dyn_segment = TransportSegmentBuilder { template: dyn_template, segment };
        assert_eq!(concrete_segment.constraints(), dyn_segment.constraints());
        assert_eq!(
            PacketBuilder::<NetworkSerializationContext>::context_state(&concrete_segment),
            PacketBuilder::<NetworkSerializationContext>::context_state(&dyn_segment)
        );

        let payload = netstack3_base::testutil::test_payload(10);
        let concrete = Buf::new(payload.clone(), ..)
            .wrap_in(concrete_segment)
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .map_err(|(err, _serializer)| err)
            .expect("serialize segment")
            .unwrap_b();
        let dynamic = Buf::new(payload, ..)
            .wrap_in(dyn_segment)
            .serialize_vec_outer(&mut NetworkSerializationContext::default())
            .map_err(|(err, _serializer)| err)
            .expect("serialize segment")
            .unwrap_b();
        assert_eq!(concrete.as_ref(), dynamic.as_ref());
    }

    fn serialize_packet<S: Serializer<NetworkSerializationContext>>(serializer: S) -> Vec<u8> {
        serializer
            .serialize_new_buf(
                &mut NetworkSerializationContext::default(),
                PacketConstraints::UNCONSTRAINED,
                packet::new_buf_vec,
            )
            .expect("serialize packet")
            .into_inner()
    }

    /// Serializes a UDP IP packet carrying `payload` for IP version `I`.
    fn new_udp_ip_packet<I: TestIpExt + GsoIpExt>(payload: &[u8]) -> Vec<u8> {
        let src_ip = I::TEST_ADDRS.local_ip.get();
        let dst_ip = I::TEST_ADDRS.remote_ip.get();
        serialize_packet(new_udp_transport_serializer::<I>(payload).wrap_in(I::PacketBuilder::new(
            src_ip,
            dst_ip,
            TTL,
            IpProto::Udp.into(),
        )))
    }

    fn new_gso_ip_packet<I: TestIpExt + GsoIpExt>(
        proto: &GsoTransportProtocol,
        payload: &[u8],
    ) -> Vec<u8> {
        match proto {
            GsoTransportProtocol::Tcp => new_tcp_packet::<I>(payload, true, true),
            GsoTransportProtocol::Udp => new_udp_ip_packet::<I>(payload),
        }
    }

    fn check_gso_segment<I: TestIpExt>(
        proto: &GsoTransportProtocol,
        ip_buf: &mut Buf<Vec<u8>>,
        index: usize,
        id_mode: Ipv4IdMode,
        last: bool,
    ) -> Vec<u8> {
        let index = u16::try_from(index).unwrap();
        match proto {
            GsoTransportProtocol::Tcp => {
                check_tcp_ip_packet::<I>(ip_buf, index, id_mode, last, last)
            }
            GsoTransportProtocol::Udp => check_udp_datagram::<I>(ip_buf, index, id_mode),
        }
    }

    #[ip_test(I)]
    #[test_case(
        GsoTransportProtocol::Udp, NUM_SEGMENTS, LAST_SEGMENT_LEN, 0;
        "udp_multi_short_last_no_prefix"
    )]
    #[test_case(
        GsoTransportProtocol::Udp, NUM_SEGMENTS, usize::from(GSO_SIZE.get()), 14;
        "udp_multi_equal_with_prefix"
    )]
    #[test_case(
        GsoTransportProtocol::Udp, 1, LAST_SEGMENT_LEN, 14;
        "udp_single_segment_with_prefix"
    )]
    #[test_case(
        GsoTransportProtocol::Tcp, NUM_SEGMENTS, LAST_SEGMENT_LEN, 14;
        "tcp_multi_short_last_with_prefix"
    )]
    #[test_case(
        GsoTransportProtocol::Tcp, 1, LAST_SEGMENT_LEN, 0;
        "tcp_single_segment_no_prefix"
    )]
    fn segment_with_prefix<I: TestIpExt + GsoIpExt>(
        proto: GsoTransportProtocol,
        expected_segs: usize,
        last_segment_len: usize,
        prefix_len: usize,
    ) {
        let id_mode = Ipv4IdMode::Incrementing;
        let payload = netstack3_base::testutil::test_payload(
            (expected_segs - 1) * usize::from(GSO_SIZE.get()) + last_segment_len,
        );
        let packet_bytes = new_gso_ip_packet::<I>(&proto, &payload);
        let prefix: Vec<u8> = (0u8..u8::try_from(prefix_len).unwrap()).collect();
        let info = GsoInfo {
            gso_size: GSO_SIZE,
            gso_segs: NonZeroU16::new(u16::try_from(expected_segs).unwrap()).unwrap(),
            ipv4_id_mode: match I::VERSION {
                IpVersion::V4 => Some(id_mode),
                IpVersion::V6 => None,
            },
        };

        let mut buf = packet_bytes.as_slice();
        let parsed = buf.parse::<<I as IpExt>::Packet<_>>().expect("parse IP packet");
        let segments = segment_packet_with_prefix::<I>(parsed, info, &prefix)
            .expect("segment packet with prefix");
        assert_eq!(segments.iter().count(), expected_segs);
        let mut collected = Vec::new();
        for (index, segment) in segments.iter().enumerate() {
            assert_eq!(&segment[..prefix.len()], prefix.as_slice());
            let mut ip_buf = Buf::new(segment[prefix.len()..].to_vec(), ..);
            let last = index == expected_segs - 1;
            let body = check_gso_segment::<I>(&proto, &mut ip_buf, index, id_mode, last);
            assert_eq!(
                body.len(),
                if last { last_segment_len } else { usize::from(GSO_SIZE.get()) }
            );
            collected.extend_from_slice(&body);
        }
        assert_eq!(collected, payload);
    }

    #[ip_test(I)]
    #[test_case(GsoTransportProtocol::Udp, NUM_SEGMENTS, LAST_SEGMENT_LEN; "udp_multi_short_last")]
    #[test_case(GsoTransportProtocol::Udp, 1, LAST_SEGMENT_LEN; "udp_single_segment")]
    #[test_case(GsoTransportProtocol::Tcp, NUM_SEGMENTS, LAST_SEGMENT_LEN; "tcp_multi_short_last")]
    fn segment_parsed_packet<I: TestIpExt + GsoIpExt>(
        proto: GsoTransportProtocol,
        expected_segs: usize,
        last_segment_len: usize,
    ) {
        let id_mode = Ipv4IdMode::Incrementing;
        let payload = netstack3_base::testutil::test_payload(
            (expected_segs - 1) * usize::from(GSO_SIZE.get()) + last_segment_len,
        );
        let packet_bytes = new_gso_ip_packet::<I>(&proto, &payload);
        let info = GsoInfo {
            gso_size: GSO_SIZE,
            gso_segs: NonZeroU16::new(u16::try_from(expected_segs).unwrap()).unwrap(),
            ipv4_id_mode: match I::VERSION {
                IpVersion::V4 => Some(id_mode),
                IpVersion::V6 => None,
            },
        };

        let mut buf = packet_bytes.as_slice();
        let parsed = buf.parse::<<I as IpExt>::Packet<_>>().expect("parse IP packet");
        let segments = segment_packet::<I>(parsed, info).expect("segment parsed packet");
        let mut collected = Vec::new();
        let mut count = 0;
        for (index, seg_packet) in segments.iter().enumerate() {
            let mut ip_buf = Buf::new(seg_packet.to_vec(), ..);
            let last = index == expected_segs - 1;
            let body = check_gso_segment::<I>(&proto, &mut ip_buf, index, id_mode, last);
            assert_eq!(
                body.len(),
                if last { last_segment_len } else { usize::from(GSO_SIZE.get()) }
            );
            collected.extend_from_slice(&body);
            count += 1;
        }
        assert_eq!(count, expected_segs);
        assert_eq!(collected, payload);
    }

    #[ip_test(I)]
    #[test_case(GsoTransportProtocol::Udp; "udp")]
    #[test_case(GsoTransportProtocol::Tcp; "tcp")]
    fn segment_packet_rejects_empty_payload<I: TestIpExt + GsoIpExt>(proto: GsoTransportProtocol) {
        let packet_bytes = new_gso_ip_packet::<I>(&proto, &[]);
        let info = gso_info::<I>(Ipv4IdMode::Incrementing);
        let mut buf = packet_bytes.as_slice();
        let parsed = buf.parse::<<I as IpExt>::Packet<_>>().expect("parse IP packet");
        assert_eq!(
            segment_packet_with_prefix::<I>(parsed.as_ref(), info, &[]).as_ref(),
            Err(&GsoError::NotSegmentable)
        );
        assert_eq!(segment_packet::<I>(parsed, info).as_ref(), Err(&GsoError::NotSegmentable));
    }
}
