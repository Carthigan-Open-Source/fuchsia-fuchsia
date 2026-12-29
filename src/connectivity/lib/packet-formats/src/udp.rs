// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Parsing and serialization of UDP packets.
//!
//! The UDP packet format is defined in [RFC 768].
//!
//! [RFC 768]: https://datatracker.ietf.org/doc/html/rfc768

use core::fmt::Debug;
#[cfg(test)]
use core::fmt::{self, Formatter};
use core::num::{NonZeroU16, TryFromIntError};
use core::ops::Range;

use net_types::ip::{Ip, IpAddress, IpVersionMarker, Ipv4Addr};
use packet::{
    BufferView, BufferViewMut, ByteSliceInnerPacketBuilder, EmptyBuf, FragmentedBytesMut, FromRaw,
    InnerPacketBuilder, MaybeParsed, NestablePacketBuilder, NoOpParsingContext,
    NoOpSerializationContext, PacketBuilder, PacketConstraints, ParsablePacket, ParseMetadata,
    PartialPacketBuilder, SerializationContext, SerializeTarget, Serializer,
};
use zerocopy::byteorder::network_endian::U16;
use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Ref, SplitByteSlice, SplitByteSliceMut, Unaligned,
};

use crate::error::{ParseError, ParseResult};
use crate::ip::IpProto;
use crate::transport::{
    TransportChecksumAction, compute_transport_checksum_parts,
    compute_transport_checksum_serialize, compute_transport_pseudo_header_partial_checksum,
    recover_transport_payload_partial_sum,
};

/// The size of a UDP header in bytes.
pub const HEADER_BYTES: usize = 8;

/// The offset of the checksum field, in bytes, from the start of a UDP header.
pub const CHECKSUM_OFFSET: usize = 6;

const CHECKSUM_RANGE: Range<usize> = CHECKSUM_OFFSET..CHECKSUM_OFFSET + 2;

#[derive(Debug, KnownLayout, FromBytes, IntoBytes, Immutable, Unaligned)]
#[repr(C)]
struct Header {
    src_port: U16,
    dst_port: U16,
    length: U16,
    checksum: [u8; 2],
}

impl Header {
    fn checksummed(&self) -> bool {
        self.checksum != U16::ZERO
    }

    pub fn set_src_port(&mut self, new: u16) {
        let old = self.src_port;
        let new = U16::from(new);
        if old == new {
            return; // Short-circuit to skip checksum work.
        }

        self.src_port = new;
        if self.checksummed() {
            self.checksum =
                internet_checksum::update(self.checksum, old.as_bytes(), new.as_bytes());
            sanitize_checksum(&mut self.checksum);
        }
    }

    pub fn set_dst_port(&mut self, new: NonZeroU16) {
        let old = self.dst_port;
        let new = U16::from(new.get());
        if old == new {
            return; // Short-circuit to skip checksum work.
        }

        self.dst_port = new;
        if self.checksummed() {
            self.checksum =
                internet_checksum::update(self.checksum, old.as_bytes(), new.as_bytes());
            sanitize_checksum(&mut self.checksum);
        }
    }

    pub fn update_checksum_pseudo_header_address<A: IpAddress>(&mut self, old: A, new: A) {
        if old == new {
            return; // Short-circuit to skip checksum work.
        }

        if self.checksummed() {
            self.checksum = internet_checksum::update(self.checksum, old.bytes(), new.bytes());
            sanitize_checksum(&mut self.checksum);
        }
    }

    pub fn set_length(&mut self, new: u16) {
        let old = self.length;
        let new = U16::from(new);
        if old == new {
            return; // Short-circuit to skip checksum work.
        }

        self.length = new;
        if self.checksummed() {
            self.checksum =
                internet_checksum::update(self.checksum, old.as_bytes(), new.as_bytes());
            sanitize_checksum(&mut self.checksum);
        }
    }

    pub fn set_checksum(&mut self, mut checksum: [u8; 2]) {
        sanitize_checksum(&mut checksum);
        self.checksum = checksum;
    }
}

/// A UDP packet.
///
/// A `UdpPacket` shares its underlying memory with the byte slice it was parsed
/// from or serialized to, meaning that no copying or extra allocation is
/// necessary.
///
/// A `UdpPacket` - whether parsed using `parse` or created using `serialize` -
/// maintains the invariant that the checksum is always valid.
pub struct UdpPacket<B> {
    header: Ref<B, Header>,
    body: B,
}

/// Context for parsing UDP packets that may be subject to hardware checksum offloading.
pub trait UdpParseContext {
    /// `f` must verify the packet's checksum and return the result. It will be
    /// called if checksum verification is needed.
    fn verify_checksum_if_needed<E>(&mut self, f: impl FnOnce() -> Result<(), E>) -> Result<(), E>;
}

impl UdpParseContext for NoOpParsingContext {
    fn verify_checksum_if_needed<E>(&mut self, f: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        f()
    }
}

/// Arguments required to parse a UDP packet.
pub struct UdpParseArgs<A: IpAddress, C> {
    src_ip: A,
    dst_ip: A,
    context: C,
}

impl<A: IpAddress> UdpParseArgs<A, NoOpParsingContext> {
    /// Construct a new `UdpParseArgs`.
    pub fn new(src_ip: A, dst_ip: A) -> Self {
        UdpParseArgs { src_ip, dst_ip, context: NoOpParsingContext }
    }
}

impl<A: IpAddress, C> UdpParseArgs<A, C> {
    /// Construct a new `UdpParseArgs` with a parsing context.
    pub fn with_context(src_ip: A, dst_ip: A, context: C) -> Self {
        UdpParseArgs { src_ip, dst_ip, context }
    }
}

impl<B: SplitByteSlice, A: IpAddress, C: UdpParseContext>
    FromRaw<UdpPacketRaw<B>, UdpParseArgs<A, C>> for UdpPacket<B>
{
    type Error = ParseError;

    fn try_from_raw_with(
        raw: UdpPacketRaw<B>,
        UdpParseArgs { src_ip, dst_ip, mut context }: UdpParseArgs<A, C>,
    ) -> Result<Self, Self::Error> {
        // See for details: https://en.wikipedia.org/wiki/User_Datagram_Protocol#Packet_structure
        let (header, body) = match raw.inner {
            UdpPacketRawInner::Complete { header, body } => (header, body),
            UdpPacketRawInner::Truncated { .. } => {
                return debug_err!(Err(ParseError::Format), "too few bytes for header");
            }
        };
        let body = body.ok_or_else(|_| debug_err!(ParseError::Format, "incomplete body"))?;

        // A 0 checksum indicates that the checksum wasn't computed. In IPv6,
        // the checksum is mandatory, so reject it unconditionally even when
        // checksum verification is skipped (e.g. hardware offload).
        if header.checksum == [0, 0] && A::Version::VERSION.is_v6() {
            return debug_err!(Err(ParseError::Format), "missing checksum");
        }

        context.verify_checksum_if_needed(|| {
            // In IPv4, a 0 checksum indicates that the checksum wasn't
            // computed and shouldn't be validated.
            if header.checksum != [0, 0] {
                let parts = [Ref::bytes(&header), body.deref().as_ref()];
                let checksum = compute_transport_checksum_parts(
                    src_ip,
                    dst_ip,
                    IpProto::Udp.into(),
                    parts.iter(),
                )
                .ok_or_else(debug_err_fn!(ParseError::Format, "packet too large"))?;

                // Even the checksum is transmitted as 0xFFFF, the checksum of
                // the whole UDP packet should still be 0. This is because in
                // 1's complement, it is not possible to produce +0(0) from
                // adding non-zero 16-bit words. Since our 0xFFFF ensures there
                // is at least one non-zero 16-bit word, the addition can only
                // produce -0(0xFFFF) and after negation, it is still 0. A test
                // `test_udp_checksum_0xffff` is included to make sure this is
                // true.
                if checksum != [0, 0] {
                    return debug_err!(
                        Err(ParseError::Checksum),
                        "invalid checksum {:X?}",
                        header.checksum,
                    );
                }
            }

            Ok(())
        })?;

        if header.dst_port.get() == 0 {
            return debug_err!(Err(ParseError::Format), "zero destination port");
        }

        Ok(UdpPacket { header, body })
    }
}

impl<B: SplitByteSlice, A: IpAddress, C: UdpParseContext> ParsablePacket<B, UdpParseArgs<A, C>>
    for UdpPacket<B>
{
    type Error = ParseError;

    fn parse_metadata(&self) -> ParseMetadata {
        ParseMetadata::from_packet(Ref::bytes(&self.header).len(), self.body.len(), 0)
    }

    fn parse<BV: BufferView<B>>(buffer: BV, args: UdpParseArgs<A, C>) -> ParseResult<Self> {
        UdpPacketRaw::<B>::parse(buffer, IpVersionMarker::<A::Version>::default())
            .and_then(|u| UdpPacket::try_from_raw_with(u, args))
    }
}

/// Controls whether a [`UdpPacketBuilder`] constructed from a [`UdpPacket`]
/// computes a checksum.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UdpChecksumBehavior {
    /// Always compute a checksum, even if the original packet omitted one.
    AlwaysCompute,
    /// Preserve checksum omission on IPv4 if the original packet was
    /// unchecksummed; IPv6 always computes a checksum.
    PreserveUnchecksummed,
}

impl<B: SplitByteSlice> UdpPacket<B> {
    /// The packet body.
    pub fn body(&self) -> &[u8] {
        self.body.deref()
    }

    /// Returns the contents of the packet as a pair of slices.
    pub fn as_bytes(&self) -> [&[u8]; 2] {
        [&Ref::bytes(&self.header), self.body.deref()]
    }

    /// Consumes this packet and returns the body.
    ///
    /// Note that the returned `B` has the same lifetime as the buffer from
    /// which this packet was parsed. By contrast, the [`body`] method returns a
    /// slice with the same lifetime as the receiver.
    ///
    /// [`body`]: UdpPacket::body
    pub fn into_body(self) -> B {
        self.body
    }

    /// The source UDP port, if any.
    ///
    /// The source port is optional, and may have been omitted by the sender.
    pub fn src_port(&self) -> Option<NonZeroU16> {
        NonZeroU16::new(self.header.src_port.get())
    }

    /// The destination UDP port.
    pub fn dst_port(&self) -> NonZeroU16 {
        // Infallible because it was validated in parse.
        NonZeroU16::new(self.header.dst_port.get()).unwrap()
    }

    /// Did this packet have a checksum?
    ///
    /// On IPv4, the sender may optionally omit the checksum. If this function
    /// returns false, the sender omitted the checksum, and `parse` will not
    /// have validated it.
    ///
    /// On IPv6, it is guaranteed that `checksummed` will return true because
    /// IPv6 requires a checksum, and so any UDP packet missing one will fail
    /// validation in `parse`.
    pub fn checksummed(&self) -> bool {
        self.header.checksummed()
    }

    /// The packet's checksum field.
    pub fn checksum(&self) -> [u8; 2] {
        self.header.checksum
    }

    /// The total length of the packet (header and body).
    pub fn total_packet_len(&self) -> usize {
        Ref::bytes(&self.header).len() + self.body.len()
    }

    /// Recovers the 1's complement partial sum of the UDP packet body
    /// (payload) without hashing the payload bytes.
    ///
    /// The sender computes `udp_checksum = ~(sum(pseudo_hdr) +
    /// sum(udp_hdr_csum_zero) + sum(payload))`. In 1's complement arithmetic
    /// (RFC 1624), subtracting a sum `S` is equivalent to adding `~S`.
    ///
    /// Removing the pseudo header and the wire header subtracts
    /// `sum(pseudo_hdr) + sum(udp_hdr_csum_zero) + sum(udp_checksum)`. Adding
    /// `udp_checksum` back cancels out the checksum field subtraction and
    /// leaves exactly `~sum(payload)`. Inverting that produces the partial sum
    /// `sum(payload)`.
    ///
    /// Returns `Ok(None)` if the packet does not carry a checksum
    /// (`!self.checksummed()`), or an error if the UDP packet exceeds the
    /// maximum length representable by the IP pseudo-header.
    pub fn recover_payload_partial_sum<I: Ip>(
        &self,
        src_ip: I::Addr,
        dst_ip: I::Addr,
    ) -> Result<Option<[u8; 2]>, TryFromIntError> {
        if !self.checksummed() {
            return Ok(None);
        }
        recover_transport_payload_partial_sum::<I>(
            self.checksum(),
            src_ip,
            dst_ip,
            IpProto::Udp.into(),
            self.total_packet_len(),
            &[Ref::bytes(&self.header)],
        )
        .map(Some)
    }

    /// Constructs a builder with the same contents as this packet.
    ///
    /// The returned builder always computes a checksum, even if this packet
    /// omitted one. Use [`UdpPacket::into_builder_and_body`] with
    /// [`UdpChecksumBehavior::PreserveUnchecksummed`] to preserve checksum omission on IPv4.
    pub fn builder<A: IpAddress>(&self, src_ip: A, dst_ip: A) -> UdpPacketBuilder<A> {
        UdpPacketBuilder {
            src_ip,
            dst_ip,
            src_port: self.src_port(),
            dst_port: Some(self.dst_port()),
            checksummed: true,
        }
    }

    /// Consumes this packet and returns a builder with the same header contents
    /// alongside the packet body.
    ///
    /// `checksum` controls whether the returned builder computes a checksum on
    /// IPv4 when this packet omitted one; IPv6 always computes a checksum.
    pub fn into_builder_and_body<A: IpAddress>(
        self,
        src_ip: A,
        dst_ip: A,
        checksum: UdpChecksumBehavior,
    ) -> (UdpPacketBuilder<A>, B) {
        let checksummed = match checksum {
            UdpChecksumBehavior::AlwaysCompute => true,
            UdpChecksumBehavior::PreserveUnchecksummed => {
                A::Version::VERSION.is_v6() || self.checksummed()
            }
        };
        let builder = UdpPacketBuilder {
            src_ip,
            dst_ip,
            src_port: self.src_port(),
            dst_port: Some(self.dst_port()),
            checksummed,
        };
        (builder, self.body)
    }

    /// Consumes this packet and constructs a [`Serializer`] with the same
    /// contents.
    ///
    /// The returned `Serializer` has the [`Buffer`] type [`EmptyBuf`], which
    /// means it is not able to reuse the buffer backing this `UdpPacket` when
    /// serializing, and will always need to allocate a new buffer.
    ///
    /// By consuming `self` instead of taking it by-reference, `into_serializer`
    /// is able to return a `Serializer` whose lifetime is restricted by the
    /// lifetime of the buffer from which this `UdpPacket` was parsed rather
    /// than by the lifetime on `&self`, which may be more restricted.
    ///
    /// [`Buffer`]: packet::Serializer::Buffer
    pub fn into_serializer<'a, A: IpAddress>(
        self,
        src_ip: A,
        dst_ip: A,
    ) -> impl Serializer<NoOpSerializationContext, Buffer = EmptyBuf> + Debug + 'a
    where
        B: 'a,
    {
        self.builder(src_ip, dst_ip)
            .wrap_body(ByteSliceInnerPacketBuilder(self.body).into_serializer())
    }
}

// NOTE: Any setters exposed on `UdpPacket` must keep the checksum up to date
// (when present) so that, combined with checksum validation in
// `UdpPacket::parse`, a `UdpPacket` maintains a valid checksum.
impl<B: SplitByteSliceMut> UdpPacket<B> {
    /// Set the source port of the UDP packet.
    pub fn set_src_port(&mut self, new: u16) {
        self.header.set_src_port(new)
    }

    /// Set the destination port of the UDP packet.
    pub fn set_dst_port(&mut self, new: NonZeroU16) {
        self.header.set_dst_port(new);
    }

    /// Update the checksum to reflect an updated address in the pseudo header.
    pub fn update_checksum_pseudo_header_address<A: IpAddress>(&mut self, old: A, new: A) {
        self.header.update_checksum_pseudo_header_address(old, new);
    }
}

impl<B: zerocopy::CloneableByteSlice + Clone> Clone for UdpPacket<B> {
    fn clone(&self) -> Self {
        UdpPacket { header: self.header.clone(), body: self.body.clone() }
    }
}

/// The minimal information required from a UDP packet header.
///
/// A `UdpFlowHeader` may be the result of a partially parsed UDP packet in
/// [`UdpPacketRaw`].
#[derive(Debug, Default, KnownLayout, FromBytes, IntoBytes, Immutable, Unaligned, PartialEq)]
#[repr(C)]
struct UdpFlowHeader {
    src_port: U16,
    dst_port: U16,
}

/// A mutable view of a complete fixed UDP header (`HEADER_BYTES` bytes).
///
/// Obtained via [`UdpPacketRaw::header_mut`] when the packet contains a
/// complete 8-byte fixed header, guaranteeing that fields beyond the flow
/// header (the length and checksum) are present before allowing mutation.
#[derive(Debug)]
pub struct UdpHeaderMut<'a>(&'a mut Header);

impl UdpHeaderMut<'_> {
    /// Sets the length field of the UDP header and updates the checksum for the
    /// header length field change.
    ///
    /// Note that this does not update the checksum for the IP pseudo-header's
    /// length field.
    pub fn set_length(&mut self, new: u16) {
        self.0.set_length(new);
    }

    /// Sets the checksum field of the UDP header.
    ///
    /// A checksum of `[0, 0]` is converted to `[0xFF, 0xFF]` per RFC 768.
    pub fn set_checksum(&mut self, checksum: [u8; 2]) {
        self.0.set_checksum(checksum);
    }

    /// Updates the checksum to reflect an updated address in the pseudo header.
    pub fn update_checksum_pseudo_header_address<A: IpAddress>(&mut self, old: A, new: A) {
        self.0.update_checksum_pseudo_header_address(old, new);
    }
}

#[derive(Debug)]
enum UdpPacketRawInner<B: SplitByteSlice> {
    Complete { header: Ref<B, Header>, body: MaybeParsed<B, B> },
    Truncated { flow: Ref<B, UdpFlowHeader>, rest: B },
}

/// A partially-parsed and not yet validated UDP packet.
///
/// A `UdpPacketRaw` shares its underlying memory with the byte slice it was
/// parsed from or serialized to, meaning that no copying or extra allocation is
/// necessary.
///
/// Parsing a `UdpPacketRaw` from raw data will succeed as long as at least 4
/// bytes are available, which will be extracted as a [`UdpFlowHeader`] that
/// contains the UDP source and destination ports. A `UdpPacketRaw` is, then,
/// guaranteed to always have at least that minimal information available.
///
/// [`UdpPacket`] provides a [`FromRaw`] implementation that can be used to
/// validate a `UdpPacketRaw`.
pub struct UdpPacketRaw<B: SplitByteSlice> {
    inner: UdpPacketRawInner<B>,
}

impl<B, I> ParsablePacket<B, IpVersionMarker<I>> for UdpPacketRaw<B>
where
    B: SplitByteSlice,
    I: Ip,
{
    type Error = ParseError;

    fn parse_metadata(&self) -> ParseMetadata {
        match &self.inner {
            UdpPacketRawInner::Complete { header, body } => {
                ParseMetadata::from_packet(Ref::bytes(header).len(), body.len(), 0)
            }
            UdpPacketRawInner::Truncated { flow, rest } => {
                let header_len = Ref::bytes(flow).len() + rest.len();
                ParseMetadata::from_packet(header_len, 0, 0)
            }
        }
    }

    fn parse<BV: BufferView<B>>(mut buffer: BV, _args: IpVersionMarker<I>) -> ParseResult<Self> {
        // See for details: https://en.wikipedia.org/wiki/User_Datagram_Protocol#Packet_structure

        let header = if let Some(header) = buffer.take_obj_front::<Header>() {
            header
        } else {
            let flow = buffer
                .take_obj_front::<UdpFlowHeader>()
                .ok_or_else(debug_err_fn!(ParseError::Format, "too few bytes for flow header"))?;
            // if we can't parse an entire header, just return early since
            // there's no way to look into how many body bytes to consume:
            return Ok(UdpPacketRaw {
                inner: UdpPacketRawInner::Truncated { flow, rest: buffer.take_rest_front() },
            });
        };
        let buffer_len = buffer.len();

        fn get_udp_body_length<I: Ip>(header: &Header, remaining_buff_len: usize) -> Option<usize> {
            // IPv6 supports jumbograms, so a UDP packet may be greater than
            // 2^16 bytes in size. In this case, the size doesn't fit in the
            // 16-bit length field in the header, and so the length field is set
            // to zero to indicate this.
            //
            // Per RFC 2675 Section 4, we only do that if the UDP header plus
            // data is actually more than 65535.
            if I::VERSION.is_v6()
                && header.length.get() == 0
                && remaining_buff_len.saturating_add(HEADER_BYTES) >= (u16::MAX as usize)
            {
                return Some(remaining_buff_len);
            }

            usize::from(header.length.get()).checked_sub(HEADER_BYTES)
        }

        let body = if let Some(body_len) = get_udp_body_length::<I>(&header, buffer_len) {
            if body_len <= buffer_len {
                // Discard any padding left by the previous layer. The unwrap is safe
                // and the subtraction is always valid because body_len is guaranteed
                // to not exceed buffer.len()
                let _: B = buffer.take_back(buffer_len - body_len).unwrap();
                MaybeParsed::Complete(buffer.into_rest())
            } else {
                // buffer does not contain all the body bytes
                MaybeParsed::Incomplete(buffer.into_rest())
            }
        } else {
            // body_len can't be calculated because it's less than the header
            // length, consider all the rest of the buffer padding and return
            // an incomplete empty body.
            let _: B = buffer.take_rest_back();
            MaybeParsed::Incomplete(buffer.into_rest())
        };

        Ok(UdpPacketRaw { inner: UdpPacketRawInner::Complete { header, body } })
    }
}

impl<B: SplitByteSlice> UdpPacketRaw<B> {
    /// The source UDP port, if any.
    ///
    /// The source port is optional, and may have been omitted by the sender.
    pub fn src_port(&self) -> Option<NonZeroU16> {
        let src_port = match &self.inner {
            UdpPacketRawInner::Complete { header, .. } => header.src_port,
            UdpPacketRawInner::Truncated { flow, .. } => flow.src_port,
        };
        NonZeroU16::new(src_port.get())
    }

    /// The destination UDP port.
    ///
    /// UDP packets must not have a destination port of 0; thus, if this
    /// function returns `None`, then the packet is malformed.
    pub fn dst_port(&self) -> Option<NonZeroU16> {
        let dst_port = match &self.inner {
            UdpPacketRawInner::Complete { header, .. } => header.dst_port,
            UdpPacketRawInner::Truncated { flow, .. } => flow.dst_port,
        };
        NonZeroU16::new(dst_port.get())
    }

    /// Constructs a builder with the same contents as this packet.
    ///
    /// Note that, since `UdpPacketRaw` does not validate its header fields,
    /// it's possible for `builder` to produce a `UdpPacketBuilder` which
    /// describes an invalid UDP packet. In particular, it's possible that its
    /// destination port will be zero, which is illegal.
    pub fn builder<A: IpAddress>(&self, src_ip: A, dst_ip: A) -> UdpPacketBuilder<A> {
        UdpPacketBuilder {
            src_ip,
            dst_ip,
            src_port: self.src_port(),
            dst_port: self.dst_port(),
            checksummed: true,
        }
    }

    /// Consumes this packet and constructs a [`Serializer`] with the same
    /// contents.
    ///
    /// Returns `None` if the body was not fully parsed.
    ///
    /// This method has the same validity caveats as [`builder`].
    ///
    /// The returned `Serializer` has the [`Buffer`] type [`EmptyBuf`], which
    /// means it is not able to reuse the buffer backing this `UdpPacket` when
    /// serializing, and will always need to allocate a new buffer.
    ///
    /// By consuming `self` instead of taking it by-reference, `into_serializer`
    /// is able to return a `Serializer` whose lifetime is restricted by the
    /// lifetime of the buffer from which this `UdpPacket` was parsed rather
    /// than by the lifetime on `&self`, which may be more restricted.
    ///
    /// [`builder`]: UdpPacketRaw::builder
    /// [`Buffer`]: packet::Serializer::Buffer
    pub fn into_serializer<'a, A: IpAddress>(
        self,
        src_ip: A,
        dst_ip: A,
    ) -> Option<impl Serializer<NoOpSerializationContext, Buffer = EmptyBuf> + 'a>
    where
        B: 'a,
    {
        let builder = self.builder(src_ip, dst_ip);
        match self.inner {
            UdpPacketRawInner::Complete { header: _, body } => body
                .complete()
                .ok()
                .map(|body| builder.wrap_body(ByteSliceInnerPacketBuilder(body).into_serializer())),
            UdpPacketRawInner::Truncated { .. } => None,
        }
    }
}

impl<B: SplitByteSliceMut> UdpPacketRaw<B> {
    /// Set the source port of the UDP packet.
    pub fn set_src_port(&mut self, new: u16) {
        match &mut self.inner {
            UdpPacketRawInner::Complete { header, .. } => header.set_src_port(new),
            UdpPacketRawInner::Truncated { flow, .. } => {
                flow.src_port = U16::from(new);

                // We don't have the checksum, so there's nothing to update.
            }
        }
    }

    /// Set the destination port of the UDP packet.
    pub fn set_dst_port(&mut self, new: NonZeroU16) {
        match &mut self.inner {
            UdpPacketRawInner::Complete { header, .. } => header.set_dst_port(new),
            UdpPacketRawInner::Truncated { flow, .. } => {
                flow.dst_port = U16::from(new.get());

                // We don't have the checksum, so there's nothing to update.
            }
        }
    }

    /// Returns a mutable view of the complete fixed UDP header, or `None` if
    /// the header was truncated (`< HEADER_BYTES` bytes).
    pub fn header_mut(&mut self) -> Option<UdpHeaderMut<'_>> {
        match &mut self.inner {
            UdpPacketRawInner::Complete { header, .. } => Some(UdpHeaderMut(&mut *header)),
            UdpPacketRawInner::Truncated { .. } => None,
        }
    }
}

/// UDP packet context relevant to serialization.
pub struct UdpEnvelope;

/// A trait for UDP serialization contexts.
pub trait UdpSerializationContext: SerializationContext {
    /// Converts a `UdpEnvelope` into the serialization context's state.
    fn envelope_to_state(envelope: UdpEnvelope) -> Self::ContextState;

    /// Returns the checksum action to take based on the serialization context.
    fn checksum_action(&mut self) -> TransportChecksumAction;
}

impl UdpSerializationContext for NoOpSerializationContext {
    fn envelope_to_state(_envelope: UdpEnvelope) -> Self::ContextState {
        ()
    }

    fn checksum_action(&mut self) -> TransportChecksumAction {
        TransportChecksumAction::ComputeFull
    }
}

/// A builder for UDP packets.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct UdpPacketBuilder<A: IpAddress> {
    src_ip: A,
    dst_ip: A,
    src_port: Option<NonZeroU16>,
    dst_port: Option<NonZeroU16>,
    checksummed: bool,
}

impl<A: IpAddress> UdpPacketBuilder<A> {
    /// Constructs a new `UdpPacketBuilder`.
    pub fn new(
        src_ip: A,
        dst_ip: A,
        src_port: Option<NonZeroU16>,
        dst_port: NonZeroU16,
    ) -> UdpPacketBuilder<A> {
        UdpPacketBuilder { src_ip, dst_ip, src_port, dst_port: Some(dst_port), checksummed: true }
    }

    /// Returns the source port for the builder.
    pub fn src_port(&self) -> Option<NonZeroU16> {
        self.src_port
    }

    /// Returns the destination port for the builder.
    pub fn dst_port(&self) -> Option<NonZeroU16> {
        self.dst_port
    }

    /// Sets the source IP address for the builder.
    pub fn set_src_ip(&mut self, addr: A) {
        self.src_ip = addr;
    }

    /// Sets the destination IP address for the builder.
    pub fn set_dst_ip(&mut self, addr: A) {
        self.dst_ip = addr;
    }

    /// Sets the source port for the builder.
    pub fn set_src_port(&mut self, port: u16) {
        self.src_port = NonZeroU16::new(port);
    }

    /// Sets the destination port for the builder.
    pub fn set_dst_port(&mut self, port: NonZeroU16) {
        self.dst_port = Some(port);
    }

    fn serialize_header(&self, body_len: usize, mut buffer: &mut [u8]) {
        // See for details: https://en.wikipedia.org/wiki/User_Datagram_Protocol#Packet_structure

        let total_len = buffer.len() + body_len;

        // `write_obj_front` consumes the extent of the receiving slice, but
        // that behavior is undesirable here: at the end of this method, we
        // write the checksum back into the header. To avoid this, we re-slice
        // header before calling `write_obj_front`; the re-slice will be
        // consumed, but `target.header` is unaffected.
        (&mut buffer)
            .write_obj_front(&Header {
                src_port: U16::new(self.src_port.map_or(0, NonZeroU16::get)),
                dst_port: U16::new(self.dst_port.map_or(0, NonZeroU16::get)),
                length: U16::new(total_len.try_into().unwrap_or_else(|_| {
                    if A::Version::VERSION.is_v6() {
                        // See comment in `constraints()`.
                        0u16
                    } else {
                        panic!(
                            "total UDP packet length of {total_len} bytes \
                            overflows 16-bit length field of UDP header"
                        )
                    }
                })),
                // Initialize the checksum to 0 so that we will get the correct
                // value when we compute it below (or leave it 0 if unchecksummed).
                checksum: [0, 0],
            })
            .expect("too few bytes for UDP header");
    }
}

impl UdpPacketBuilder<Ipv4Addr> {
    /// Constructs a new `UdpPacketBuilder` that omits the UDP checksum.
    ///
    /// Per RFC 768, omitting the UDP checksum (setting the checksum field to
    /// zero) is permitted for IPv4 only.
    pub fn new_unchecksummed(
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: Option<NonZeroU16>,
        dst_port: NonZeroU16,
    ) -> UdpPacketBuilder<Ipv4Addr> {
        UdpPacketBuilder { src_ip, dst_ip, src_port, dst_port: Some(dst_port), checksummed: false }
    }
}

impl<A: IpAddress> NestablePacketBuilder for UdpPacketBuilder<A> {
    fn constraints(&self) -> PacketConstraints {
        PacketConstraints::new(
            HEADER_BYTES,
            0,
            0,
            if A::Version::VERSION.is_v4() {
                (1 << 16) - 1 - HEADER_BYTES
            } else {
                // IPv6 supports jumbograms, so a UDP packet may be greater than
                // 2^16 bytes. In this case, the size doesn't fit in the 16-bit
                // length field in the header, and so the length field is set to
                // zero. That means that, from this packet's perspective,
                // there's no effective limit on the body size.
                usize::MAX
            },
        )
    }
}

impl<A: IpAddress, C: UdpSerializationContext> PacketBuilder<C> for UdpPacketBuilder<A> {
    fn context_state(&self) -> C::ContextState {
        C::envelope_to_state(UdpEnvelope)
    }

    fn serialize(
        &self,
        context: &mut C,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    ) {
        self.serialize_header(body.len(), target.header);

        if !self.checksummed {
            debug_assert!(A::Version::VERSION.is_v4(), "only IPv4 allows omitting UDP checksum");
            return;
        }

        let checksum = match context.checksum_action() {
            TransportChecksumAction::ComputeFull => compute_transport_checksum_serialize(
                self.src_ip,
                self.dst_ip,
                IpProto::Udp.into(),
                target,
                body,
            )
            .map(|mut c| {
                sanitize_checksum(&mut c);
                c
            }),
            TransportChecksumAction::ComputePartial => {
                compute_transport_pseudo_header_partial_checksum(
                    self.src_ip,
                    self.dst_ip,
                    IpProto::Udp.into(),
                    target,
                    body,
                )
            }
        }
        .unwrap(); // Not expected to fail since we were able to serialize the packet.

        target.header[CHECKSUM_RANGE].copy_from_slice(&checksum[..]);
    }
}

impl<A: IpAddress, C: UdpSerializationContext> PartialPacketBuilder<C> for UdpPacketBuilder<A> {
    fn partial_serialize(&self, _context: &mut C, body_len: usize, buffer: &mut [u8]) {
        self.serialize_header(body_len, buffer);
    }
}

#[inline]
fn sanitize_checksum(checksum_bytes: &mut [u8; 2]) {
    // As Per RFC 768:
    //   If the computed checksum is zero, it is transmitted as all ones
    //   (the equivalent in one's complement arithmetic).
    if *checksum_bytes == [0, 0] {
        *checksum_bytes = [0xFF, 0xFF];
    }
}

// needed by Result::unwrap_err in the tests below
#[cfg(test)]
impl<B> Debug for UdpPacket<B> {
    fn fmt(&self, fmt: &mut Formatter<'_>) -> fmt::Result {
        write!(fmt, "UdpPacket")
    }
}

#[cfg(test)]
mod tests {
    use assert_matches::assert_matches;
    use byteorder::{ByteOrder, NetworkEndian};
    use net_types::ip::{Ipv4, Ipv6, Ipv6Addr};
    use packet::{
        Buf, GrowBuffer as _, NestableSerializer as _, ParseBuffer, ParseBufferMut,
        PartialSerializeResult, PartialSerializer as _, SerializeError, new_buf_vec,
    };
    use test_case::{test_case, test_matrix};

    use super::*;
    use crate::ethernet::{EthernetFrame, EthernetFrameLengthCheck};
    use crate::ipv4::{Ipv4Header, Ipv4Packet};
    use crate::ipv6::{Ipv6Header, Ipv6Packet};
    use crate::testutil::*;
    use crate::transport::add_transport_pseudo_header_checksum;
    use packet::NoOpSerializationContext;

    const TEST_SRC_IPV4: Ipv4Addr = Ipv4Addr::new([1, 2, 3, 4]);
    const TEST_DST_IPV4: Ipv4Addr = Ipv4Addr::new([5, 6, 7, 8]);
    const TEST_SRC_IPV6: Ipv6Addr =
        Ipv6Addr::from_bytes([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    const TEST_DST_IPV6: Ipv6Addr =
        Ipv6Addr::from_bytes([17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32]);

    #[test]
    fn test_parse_serialize_full_ipv4() {
        use crate::testdata::dns_request_v4::*;

        let mut buf = ETHERNET_FRAME.bytes;
        let frame = buf.parse_with::<_, EthernetFrame<_>>(EthernetFrameLengthCheck::Check).unwrap();
        verify_ethernet_frame(&frame, ETHERNET_FRAME);

        let mut body = frame.body();
        let ip_packet = body.parse::<Ipv4Packet<_>>().unwrap();
        verify_ipv4_packet(&ip_packet, IPV4_PACKET);

        let mut body = ip_packet.body();
        let udp_packet = body
            .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(
                ip_packet.src_ip(),
                ip_packet.dst_ip(),
            ))
            .unwrap();
        verify_udp_packet(&udp_packet, UDP_PACKET);

        let buffer = udp_packet
            .body()
            .into_serializer()
            .wrap_in(udp_packet.builder(ip_packet.src_ip(), ip_packet.dst_ip()))
            .wrap_in(ip_packet.builder())
            .wrap_in(frame.builder())
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap();
        assert_eq!(buffer.as_ref(), ETHERNET_FRAME.bytes);
    }

    #[test]
    fn test_parse_serialize_full_ipv6() {
        use crate::testdata::dns_request_v6::*;

        let mut buf = ETHERNET_FRAME.bytes;
        let frame = buf.parse_with::<_, EthernetFrame<_>>(EthernetFrameLengthCheck::Check).unwrap();
        verify_ethernet_frame(&frame, ETHERNET_FRAME);

        let mut body = frame.body();
        let ip_packet = body.parse::<Ipv6Packet<_>>().unwrap();
        verify_ipv6_packet(&ip_packet, IPV6_PACKET);

        let mut body = ip_packet.body();
        let udp_packet = body
            .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(
                ip_packet.src_ip(),
                ip_packet.dst_ip(),
            ))
            .unwrap();
        verify_udp_packet(&udp_packet, UDP_PACKET);

        let buffer = udp_packet
            .body()
            .into_serializer()
            .wrap_in(udp_packet.builder(ip_packet.src_ip(), ip_packet.dst_ip()))
            .wrap_in(ip_packet.builder())
            .wrap_in(frame.builder())
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap();
        assert_eq!(buffer.as_ref(), ETHERNET_FRAME.bytes);
    }

    #[test]
    fn test_parse() {
        // source port of 0 (meaning none) is allowed, as is a missing checksum
        let mut buf = &[0, 0, 1, 2, 0, 8, 0, 0][..];
        let packet = buf
            .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4))
            .unwrap();
        assert!(packet.src_port().is_none());
        assert_eq!(packet.dst_port().get(), NetworkEndian::read_u16(&[1, 2]));
        assert!(!packet.checksummed());
        assert!(packet.body().is_empty());

        // length of 0 is allowed in IPv6 if the body is long enough
        let mut buf = vec![0_u8, 0, 1, 2, 0, 0, 0xBF, 0x12];
        buf.extend((0..u16::MAX).into_iter().map(|p| p as u8));
        let bv = &mut &buf[..];
        let packet = bv
            .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(TEST_SRC_IPV6, TEST_DST_IPV6))
            .unwrap();
        assert!(packet.src_port().is_none());
        assert_eq!(packet.dst_port().get(), NetworkEndian::read_u16(&[1, 2]));
        assert!(packet.checksummed());
        assert_eq!(packet.body().len(), u16::MAX as usize);
    }

    fn new_test_udp_builder() -> UdpPacketBuilder<Ipv4Addr> {
        UdpPacketBuilder::new(
            TEST_SRC_IPV4,
            TEST_DST_IPV4,
            NonZeroU16::new(1),
            NonZeroU16::new(2).unwrap(),
        )
    }

    #[test]
    fn test_serialize() {
        let mut buf = new_test_udp_builder()
            .wrap_body(EmptyBuf)
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap();
        assert_eq!(buf.as_ref(), [0, 1, 0, 2, 0, 8, 239, 199]);
        let packet = buf
            .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4))
            .unwrap();
        // assert that when we parse those bytes, we get the values we set in
        // the builder
        assert_eq!(packet.src_port().unwrap().get(), 1);
        assert_eq!(packet.dst_port().get(), 2);
        assert!(packet.checksummed());
    }

    #[test]
    fn test_serialize_zeroes() {
        // Test that UdpPacket::serialize properly zeroes memory before serializing
        // the header.
        let mut buf_0 = [0; HEADER_BYTES];
        let _: Buf<&mut [u8]> = new_test_udp_builder()
            .wrap_body(Buf::new(&mut buf_0[..], HEADER_BYTES..))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_a();
        let mut buf_1 = [0xFF; HEADER_BYTES];
        let _: Buf<&mut [u8]> = new_test_udp_builder()
            .wrap_body(Buf::new(&mut buf_1[..], HEADER_BYTES..))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_a();
        assert_eq!(buf_0, buf_1);
    }

    #[test]
    fn test_parse_error() {
        // Test that while a given byte pattern optionally succeeds, zeroing out
        // certain bytes causes failure. `zero` is a list of byte indices to
        // zero out that should cause failure.
        fn test_zero<I: IpAddress>(
            src: I,
            dst: I,
            succeeds: bool,
            zero: &[usize],
            err: ParseError,
        ) {
            // Set checksum to zero so that, in IPV4, it will be ignored. In
            // IPv6, this /is/ the test.
            let mut buf = [1, 2, 3, 4, 0, 8, 0, 0];
            if succeeds {
                let mut buf = &buf[..];
                assert!(buf.parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(src, dst)).is_ok());
            }
            for idx in zero {
                buf[*idx] = 0;
            }
            let mut buf = &buf[..];
            assert_eq!(
                buf.parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(src, dst)).unwrap_err(),
                err
            );
        }

        // destination port of 0 is disallowed
        test_zero(TEST_SRC_IPV4, TEST_DST_IPV4, true, &[2, 3], ParseError::Format);
        // length of 0 is disallowed in IPv4
        test_zero(TEST_SRC_IPV4, TEST_DST_IPV4, true, &[4, 5], ParseError::Format);
        // missing checksum is disallowed in IPv6; this won't succeed ahead of
        // time because the checksum bytes are already zero
        test_zero(TEST_SRC_IPV6, TEST_DST_IPV6, false, &[], ParseError::Format);

        // 2^32 overflows on 32-bit platforms
        #[cfg(target_pointer_width = "64")]
        {
            // total length of 2^32 or greater is disallowed in IPv6
            let mut buf = vec![0u8; 1 << 32];
            (&mut buf[..HEADER_BYTES]).copy_from_slice(&[0, 0, 1, 2, 0, 0, 0xFF, 0xE4]);
            assert_eq!(
                (&buf[..])
                    .parse_with::<_, UdpPacket<_>>(UdpParseArgs::new(TEST_SRC_IPV6, TEST_DST_IPV6))
                    .unwrap_err(),
                ParseError::Format
            );
        }
    }

    #[test_case(TEST_SRC_IPV4, TEST_DST_IPV4, true; "ipv4 skip")]
    #[test_case(TEST_SRC_IPV4, TEST_DST_IPV4, false; "ipv4 validate")]
    #[test_case(TEST_SRC_IPV6, TEST_DST_IPV6, true; "ipv6 skip")]
    #[test_case(TEST_SRC_IPV6, TEST_DST_IPV6, false; "ipv6 validate")]
    fn test_parse_invalid_checksum<A: IpAddress>(src: A, dst: A, skip: bool) {
        let mut buf =
            UdpPacketBuilder::new(src, dst, NonZeroU16::new(1), NonZeroU16::new(2).unwrap())
                .wrap_body(EmptyBuf)
                .serialize_vec_outer(&mut NoOpSerializationContext)
                .unwrap()
                .as_ref()
                .to_vec();

        // Corrupt the checksum.
        buf[CHECKSUM_OFFSET] ^= 0xFF;
        buf[CHECKSUM_OFFSET + 1] ^= 0xFF;

        let mut bv = &buf[..];
        let res = bv.parse_with::<_, UdpPacket<_>>(UdpParseArgs::with_context(
            src,
            dst,
            ForceSkipChecksumValidation(skip),
        ));
        if skip {
            assert_matches!(res, Ok(_));
        } else {
            assert_matches!(res, Err(ParseError::Checksum));
        }
    }

    #[test_case(true; "skip")]
    #[test_case(false; "validate")]
    fn test_parse_ipv6_missing_checksum_always_rejected(skip: bool) {
        let mut buf = UdpPacketBuilder::new(
            TEST_SRC_IPV6,
            TEST_DST_IPV6,
            NonZeroU16::new(1),
            NonZeroU16::new(2).unwrap(),
        )
        .wrap_body(EmptyBuf)
        .serialize_vec_outer(&mut NoOpSerializationContext)
        .unwrap()
        .as_ref()
        .to_vec();

        buf[CHECKSUM_OFFSET] = 0;
        buf[CHECKSUM_OFFSET + 1] = 0;

        let mut bv = &buf[..];
        let res = bv.parse_with::<_, UdpPacket<_>>(UdpParseArgs::with_context(
            TEST_SRC_IPV6,
            TEST_DST_IPV6,
            ForceSkipChecksumValidation(skip),
        ));
        assert_matches!(res, Err(ParseError::Format));
    }

    #[test]
    #[should_panic(expected = "too few bytes for UDP header")]
    fn test_serialize_fail_header_too_short() {
        let mut buf = [0u8; 7];
        let mut buf = [&mut buf[..]];
        let buf = FragmentedBytesMut::new(&mut buf[..]);
        let (header, body, footer) = buf.try_split_contiguous(..).unwrap();
        let builder =
            UdpPacketBuilder::new(TEST_SRC_IPV4, TEST_DST_IPV4, None, NonZeroU16::new(1).unwrap());
        builder.serialize(
            &mut NoOpSerializationContext,
            &mut SerializeTarget { header, footer },
            body,
        );
    }

    #[test]
    #[should_panic(expected = "total UDP packet length of 65536 bytes overflows 16-bit length \
                               field of UDP header")]
    fn test_serialize_fail_packet_too_long_ipv4() {
        let mut buf = [0u8; 1 << 16];
        let mut buf = [&mut buf[..]];
        let buf = FragmentedBytesMut::new(&mut buf[..]);
        let (header, body, footer) = buf.try_split_contiguous(HEADER_BYTES..).unwrap();
        let builder =
            UdpPacketBuilder::new(TEST_SRC_IPV4, TEST_DST_IPV4, None, NonZeroU16::new(1).unwrap());
        builder.serialize(
            &mut NoOpSerializationContext,
            &mut SerializeTarget { header, footer },
            body,
        );
    }

    #[test]
    fn test_partial_parse() {
        use core::ops::Deref as _;

        // Try to get something with only the flow header:
        let buf = [0, 0, 1, 2, 10, 20];
        let mut bv = &buf[..];
        let packet =
            bv.parse_with::<_, UdpPacketRaw<_>>(IpVersionMarker::<Ipv4>::default()).unwrap();
        assert_matches!(
            &packet.inner,
            UdpPacketRawInner::Truncated { flow, rest } => {
                assert_eq!(
                    flow.deref(),
                    &UdpFlowHeader { src_port: U16::new(0), dst_port: U16::new(0x0102) }
                );
                assert_eq!(*rest, &buf[4..]);
            }
        );
        assert_eq!(packet.src_port(), None);
        assert_eq!(packet.dst_port(), NonZeroU16::new(0x0102));
        assert!(
            UdpPacket::try_from_raw_with(packet, UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4))
                .is_err()
        );

        // Check that we fail if flow header is not retrievable:
        for len in 0..4 {
            let mut bv = &buf[..len];
            assert!(
                bv.parse_with::<_, UdpPacketRaw<_>>(IpVersionMarker::<Ipv4>::default()).is_err()
            );
        }

        // Check that 4..HEADER_BYTES bytes succeed as a truncated header:
        let mut short_hdr = [0, 1, 0, 2, 0, 8, 0];
        for len in 4..HEADER_BYTES {
            let mut bv = &mut short_hdr[..len];
            let mut packet =
                UdpPacketRaw::parse_mut(&mut bv, IpVersionMarker::<Ipv4>::default()).unwrap();
            assert_matches!(packet.inner, UdpPacketRawInner::Truncated { .. });
            assert!(packet.header_mut().is_none());
        }
        // A full HEADER_BYTES header exposes `header_mut()`:
        let mut full_hdr = [0, 1, 0, 2, 0, 8, 0, 0];
        let mut bv = &mut full_hdr[..];
        let mut packet =
            UdpPacketRaw::parse_mut(&mut bv, IpVersionMarker::<Ipv4>::default()).unwrap();
        assert_matches!(packet.inner, UdpPacketRawInner::Complete { .. });
        assert!(packet.header_mut().is_some());

        // Get an incomplete body:
        let mut buf = [0, 0, 1, 2, 0, 30, 0, 0, 10, 20];
        let mut bv = &buf[..];
        let packet =
            bv.parse_with::<_, UdpPacketRaw<_>>(IpVersionMarker::<Ipv4>::default()).unwrap();
        assert_matches!(
            &packet.inner,
            UdpPacketRawInner::Complete { header, body } => {
                assert_eq!(Ref::bytes(header), &buf[..8]);
                assert_eq!(body.incomplete().unwrap(), &buf[8..]);
            }
        );
        assert!(
            UdpPacket::try_from_raw_with(packet, UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4))
                .is_err()
        );
        let mut bv = &mut buf[..];
        assert!(
            UdpPacketRaw::parse_mut(&mut bv, IpVersionMarker::<Ipv4>::default())
                .unwrap()
                .header_mut()
                .is_some()
        );

        // Incomplete empty body if total length in header is less than 8:
        let buf = [0, 0, 1, 2, 0, 6, 0, 0, 10, 20];
        let mut bv = &buf[..];
        let packet =
            bv.parse_with::<_, UdpPacketRaw<_>>(IpVersionMarker::<Ipv4>::default()).unwrap();
        assert_matches!(
            &packet.inner,
            UdpPacketRawInner::Complete { header, body } => {
                assert_eq!(Ref::bytes(header), &buf[..8]);
                assert_eq!(body.incomplete().unwrap(), []);
            }
        );
        assert!(
            UdpPacket::try_from_raw_with(packet, UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4))
                .is_err()
        );

        // IPv6 allows zero-length body, which will just be the rest of the
        // buffer, but only as long as it has more than 65535 bytes, otherwise
        // it'll just be interpreted as an invalid length:
        let buf = [0, 0, 1, 2, 0, 0, 0, 0, 10, 20];
        let mut bv = &buf[..];
        let packet =
            bv.parse_with::<_, UdpPacketRaw<_>>(IpVersionMarker::<Ipv6>::default()).unwrap();
        assert_matches!(
            &packet.inner,
            UdpPacketRawInner::Complete { header, body } => {
                assert_eq!(Ref::bytes(header), &buf[..8]);
                assert_eq!(body.incomplete().unwrap(), []);
            }
        );
        // Now try same thing but with a body that's actually big enough to
        // justify len being 0.
        let mut buf = vec![0, 0, 1, 2, 0, 0, 0, 0, 10, 20];
        buf.extend((0..u16::MAX).into_iter().map(|x| x as u8));
        let bv = &mut &buf[..];
        let packet =
            bv.parse_with::<_, UdpPacketRaw<_>>(IpVersionMarker::<Ipv6>::default()).unwrap();
        assert_matches!(
            &packet.inner,
            UdpPacketRawInner::Complete { header, body } => {
                assert_eq!(Ref::bytes(header), &buf[..8]);
                assert_eq!(body.complete().unwrap(), &buf[8..]);
            }
        );
    }

    #[test]
    fn test_partial_parse_undo_parse() {
        let bytes = [0, 1, 0, 2, 0, 8, 0];
        for len in 4..HEADER_BYTES {
            let mut buf = Buf::new(bytes[..len].to_vec(), ..);
            let packet =
                buf.parse_with::<_, UdpPacketRaw<_>>(IpVersionMarker::<Ipv4>::default()).unwrap();
            let meta = ParsablePacket::<_, IpVersionMarker<Ipv4>>::parse_metadata(&packet);
            assert_eq!(buf.as_ref(), &[]);
            buf.undo_parse(meta);
            assert_eq!(buf.as_ref(), &bytes[..len]);
        }
    }

    #[test]
    fn test_serialization_checksum_actions() {
        let body = [0x12, 0x34];
        let serializer = new_test_udp_builder().wrap_body(body.into_serializer());

        // Create checksum over pseudo-header.
        let mut c = internet_checksum::Checksum::new();
        add_transport_pseudo_header_checksum::<Ipv4>(
            &mut c,
            TEST_SRC_IPV4,
            TEST_DST_IPV4,
            IpProto::Udp.into(),
            HEADER_BYTES + body.len(),
        )
        .expect("failed to update checksum");

        // ComputePartial should produce the uncomplemented pseudo-header checksum.
        let buf = serializer
            .serialize_vec_outer(&mut ForceChecksumAction(TransportChecksumAction::ComputePartial))
            .unwrap();
        let [c0, c1] = c.checksum();
        assert_eq!(&buf.as_ref()[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 2], [!c0, !c1]);

        // ComputeFull should produce a checksum that verifies.
        let buf = serializer
            .serialize_vec_outer(&mut ForceChecksumAction(TransportChecksumAction::ComputeFull))
            .unwrap();

        c.add_bytes(buf.as_ref());
        assert_eq!(c.checksum(), [0, 0]);
    }

    #[test]
    fn test_udp_checksum_0xffff() {
        // Test the behavior when a UDP packet has to flip its checksum field.
        let serializer = UdpPacketBuilder::new(
            Ipv4Addr::new([0, 0, 0, 0]),
            Ipv4Addr::new([0, 0, 0, 0]),
            None,
            NonZeroU16::new(1).unwrap(),
        )
        .wrap_body((&[0xFF, 0xD9]).into_serializer());
        let buf = serializer.serialize_vec_outer(&mut NoOpSerializationContext).unwrap();
        // The serializer has flipped the bits for us.
        // Normally, 0xFFFF can't be checksum because -0
        // can not be produced by adding non-negtive 16-bit
        // words
        assert_eq!(&buf.as_ref()[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 2], [0xFF, 0xFF]);

        // When validating the checksum, just add'em up.
        let mut c = internet_checksum::Checksum::new();
        c.add_bytes(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 17, 0, 10]);
        c.add_bytes(buf.as_ref());
        assert!(c.checksum() == [0, 0]);
    }

    #[test]
    fn test_udp_checksum_partial_update_0xffff() {
        const DST_PORT: NonZeroU16 = NonZeroU16::new(1).unwrap();
        const ADDR: Ipv4Addr = Ipv4::UNSPECIFIED_ADDRESS;
        let serializer = UdpPacketBuilder::new(ADDR, ADDR, None, DST_PORT)
            .wrap_body((&[0xff, 0xd9]).into_serializer());
        let mut buf = serializer.serialize_vec_outer(&mut NoOpSerializationContext).unwrap();
        let mut packet = buf
            .parse_with_mut::<_, UdpPacket<_>>(UdpParseArgs::new(ADDR, ADDR))
            .expect("parse should succeed");
        assert_eq!(packet.header.checksum, [0xFF, 0xFF]);

        // Verify 0x0000 is set to 0xFFFF when updating the source port.
        packet.set_src_port(0); // No-Op.
        assert_eq!(packet.header.checksum, [0xFF, 0xFF]);
        packet.set_src_port(1234);
        assert_ne!(packet.header.checksum, [0xFF, 0xFF]);
        packet.set_src_port(0); // Real Change.
        assert_eq!(packet.header.checksum, [0xFF, 0xFF]);

        // Verify 0x0000 is set to 0xFFFF when updating the destination port.
        packet.set_dst_port(DST_PORT); // No-Op.
        assert_eq!(packet.header.checksum, [0xFF, 0xFF]);
        packet.set_dst_port(NonZeroU16::new(1234).unwrap());
        assert_ne!(packet.header.checksum, [0xFF, 0xFF]);
        packet.set_dst_port(DST_PORT); // Real Change.
        assert_eq!(packet.header.checksum, [0xFF, 0xFF]);

        // Verify 0x0000 is set to 0xFFFF when updating the pseudo header addr.
        packet.update_checksum_pseudo_header_address(ADDR, ADDR); // No-Op.
        assert_eq!(packet.header.checksum, [0xFF, 0xFF]);
        const OTHER_ADDR: Ipv4Addr = Ipv4Addr::new([123, 124, 125, 126]);
        packet.update_checksum_pseudo_header_address(ADDR, OTHER_ADDR);
        assert_ne!(packet.header.checksum, [0xFF, 0xFF]);
        packet.update_checksum_pseudo_header_address(OTHER_ADDR, ADDR); // Real Change.
        assert_eq!(packet.header.checksum, [0xFF, 0xFF]);
    }

    #[test]
    fn test_serialize_ipv4_max_body_len() {
        const MAX_BODY_LEN: usize = u16::MAX as usize - HEADER_BYTES;
        let max_body = vec![0u8; MAX_BODY_LEN];
        let buf = new_test_udp_builder()
            .wrap_body(Buf::new(max_body, ..))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .expect("maximum valid IPv4 UDP body should serialize");
        assert_eq!(buf.as_ref().len(), usize::from(u16::MAX));

        for oversized_len in [MAX_BODY_LEN + 1, usize::from(u16::MAX), usize::from(u16::MAX) + 100]
        {
            let oversized_body = vec![0u8; oversized_len];
            let (err, _serializer) = new_test_udp_builder()
                .wrap_body(Buf::new(oversized_body, ..))
                .serialize_vec_outer(&mut NoOpSerializationContext)
                .unwrap_err();
            assert_eq!(err, SerializeError::SizeLimitExceeded);

            let (header, total_size) = assert_matches!(
                new_test_udp_builder()
                    .wrap_body(Buf::new(vec![0u8; oversized_len], ..))
                    .partial_serialize(&mut NoOpSerializationContext, new_buf_vec),
                Ok(PartialSerializeResult::NewBuffer { buffer, total_size }) => (buffer, total_size)
            );
            assert_eq!(header.as_ref().len(), HEADER_BYTES);
            assert_eq!(NetworkEndian::read_u16(&header.as_ref()[4..6]), u16::MAX);
            assert_eq!(total_size, usize::from(u16::MAX));
        }
    }

    #[test_case(TEST_SRC_IPV4, TEST_DST_IPV4, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]; "ipv4_even")]
    #[test_case(TEST_SRC_IPV4, TEST_DST_IPV4, &[1, 2, 3, 4, 5, 6, 7, 8, 9]; "ipv4_odd")]
    #[test_case(TEST_SRC_IPV6, TEST_DST_IPV6, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]; "ipv6_even")]
    #[test_case(TEST_SRC_IPV6, TEST_DST_IPV6, &[1, 2, 3, 4, 5, 6, 7, 8, 9]; "ipv6_odd")]
    fn test_recover_payload_partial_sum<A: IpAddress>(src: A, dst: A, payload: &[u8]) {
        let buf = UdpPacketBuilder::new(src, dst, NonZeroU16::new(1), NonZeroU16::new(2).unwrap())
            .wrap_body(payload.into_serializer())
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b();

        let mut slice = buf.as_ref();
        let packet = UdpPacket::parse(&mut slice, UdpParseArgs::new(src, dst)).unwrap();

        let recovered = packet.recover_payload_partial_sum::<A::Version>(src, dst).unwrap();
        let expected_csum = internet_checksum::checksum(payload);
        assert_eq!(recovered, Some([!expected_csum[0], !expected_csum[1]]));
    }

    #[test]
    fn test_recover_payload_partial_sum_unchecksummed() {
        let buf = UdpPacketBuilder::new_unchecksummed(
            TEST_SRC_IPV4,
            TEST_DST_IPV4,
            NonZeroU16::new(1),
            NonZeroU16::new(2).unwrap(),
        )
        .wrap_body((&[1, 2, 3, 4]).into_serializer())
        .serialize_vec_outer(&mut NoOpSerializationContext)
        .unwrap()
        .unwrap_b();

        let mut slice = buf.as_ref();
        let packet =
            UdpPacket::parse(&mut slice, UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4)).unwrap();
        assert_eq!(
            packet.recover_payload_partial_sum::<Ipv4>(TEST_SRC_IPV4, TEST_DST_IPV4),
            Ok(None)
        );
    }

    #[test_case(TransportChecksumAction::ComputeFull; "compute_full")]
    #[test_case(TransportChecksumAction::ComputePartial; "compute_partial")]
    fn test_udp_builder_new_unchecksummed(action: TransportChecksumAction) {
        let buf = UdpPacketBuilder::new_unchecksummed(
            TEST_SRC_IPV4,
            TEST_DST_IPV4,
            NonZeroU16::new(1),
            NonZeroU16::new(2).unwrap(),
        )
        .wrap_body((&[1, 2, 3, 4]).into_serializer())
        .serialize_vec_outer(&mut ForceChecksumAction(action))
        .unwrap()
        .unwrap_b();

        let mut slice = buf.as_ref();
        let packet =
            UdpPacket::parse(&mut slice, UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4)).unwrap();
        assert!(!packet.checksummed());
        assert_eq!(packet.checksum(), [0, 0]);
        assert_eq!(packet.body(), &[1, 2, 3, 4]);
    }

    #[test_matrix(
        [(TEST_SRC_IPV4, TEST_DST_IPV4), (TEST_SRC_IPV6, TEST_DST_IPV6)],
        [true, false],
        [UdpChecksumBehavior::AlwaysCompute, UdpChecksumBehavior::PreserveUnchecksummed]
    )]
    fn test_udp_into_builder_and_body_checksum<A: IpAddress>(
        (src_ip, dst_ip): (A, A),
        input_checksummed: bool,
        checksum_behavior: UdpChecksumBehavior,
    ) {
        // Construct and parse the input packet over IPv4 because unchecksummed
        // UDP packets are only valid in IPv4; passing IPv6 `src_ip`/`dst_ip` to
        // `into_builder_and_body` exercises the IPv6-always-checksummed guard.
        let input_builder = if input_checksummed {
            UdpPacketBuilder::new(
                TEST_SRC_IPV4,
                TEST_DST_IPV4,
                NonZeroU16::new(1),
                NonZeroU16::new(2).unwrap(),
            )
        } else {
            UdpPacketBuilder::new_unchecksummed(
                TEST_SRC_IPV4,
                TEST_DST_IPV4,
                NonZeroU16::new(1),
                NonZeroU16::new(2).unwrap(),
            )
        };
        let input_buf = input_builder
            .wrap_body((&[1, 2, 3, 4]).into_serializer())
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b();
        let mut slice = input_buf.as_ref();
        let packet =
            UdpPacket::parse(&mut slice, UdpParseArgs::new(TEST_SRC_IPV4, TEST_DST_IPV4)).unwrap();
        assert_eq!(packet.checksummed(), input_checksummed);

        let expect_checksummed = match checksum_behavior {
            UdpChecksumBehavior::AlwaysCompute => true,
            UdpChecksumBehavior::PreserveUnchecksummed => {
                A::Version::VERSION.is_v6() || input_checksummed
            }
        };
        let (rebuilt_builder, body) =
            packet.into_builder_and_body(src_ip, dst_ip, checksum_behavior);
        let rebuilt_buf = rebuilt_builder
            .wrap_body(body.into_serializer())
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b();
        let mut slice = rebuilt_buf.as_ref();
        let rebuilt = UdpPacket::parse(&mut slice, UdpParseArgs::new(src_ip, dst_ip)).unwrap();
        assert_eq!(rebuilt.checksummed(), expect_checksummed);
    }

    #[test]
    fn test_udp_raw_set_length() {
        // Checksummed packet: updates length and incrementally updates checksum.
        let mut buf = new_test_udp_builder()
            .wrap_body(Buf::new(vec![1, 2, 3, 4], ..))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b();
        let orig_len = u16::try_from(buf.as_ref().len()).unwrap();
        let orig_csum = [buf.as_ref()[CHECKSUM_OFFSET], buf.as_ref()[CHECKSUM_OFFSET + 1]];
        let new_len = orig_len + 10;

        {
            let mut slice = buf.as_mut();
            let mut raw =
                UdpPacketRaw::parse_mut(&mut slice, IpVersionMarker::<Ipv4>::default()).unwrap();
            let mut hdr = raw.header_mut().expect("complete UDP header");
            // Setting the same length is a no-op.
            hdr.set_length(orig_len);
            assert_eq!(hdr.0.length.get(), orig_len);
            assert_eq!(hdr.0.checksum, orig_csum);

            // Setting a new length updates both the length and checksum.
            hdr.set_length(new_len);
            let expected_csum = internet_checksum::update(
                orig_csum,
                &orig_len.to_be_bytes(),
                &new_len.to_be_bytes(),
            );
            assert_eq!(hdr.0.length.get(), new_len);
            assert_eq!(hdr.0.checksum, expected_csum);
        }

        // Unchecksummed IPv4 packet: updates length while keeping checksum 0.
        let mut unchecksummed = UdpPacketBuilder::new_unchecksummed(
            TEST_SRC_IPV4,
            TEST_DST_IPV4,
            NonZeroU16::new(1),
            NonZeroU16::new(2).unwrap(),
        )
        .wrap_body(Buf::new(vec![1, 2, 3, 4], ..))
        .serialize_vec_outer(&mut NoOpSerializationContext)
        .unwrap()
        .unwrap_b();
        {
            let mut slice = unchecksummed.as_mut();
            let mut raw =
                UdpPacketRaw::parse_mut(&mut slice, IpVersionMarker::<Ipv4>::default()).unwrap();
            let mut hdr = raw.header_mut().expect("complete UDP header");
            hdr.set_length(new_len + 4);
            assert_eq!(hdr.0.length.get(), new_len + 4);
            assert_eq!(hdr.0.checksum, [0, 0]);
        }

        // Verify 0x0000 checksum is sanitized to 0xFFFF when updating length.
        const DST_PORT: NonZeroU16 = NonZeroU16::new(1).unwrap();
        const ADDR: Ipv4Addr = Ipv4::UNSPECIFIED_ADDRESS;
        let mut buf = UdpPacketBuilder::new(ADDR, ADDR, None, DST_PORT)
            .wrap_body((&[0xff, 0xd9]).into_serializer())
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b();
        let orig_len = u16::try_from(buf.as_ref().len()).unwrap();
        let mut slice = buf.as_mut();
        let mut raw =
            UdpPacketRaw::parse_mut(&mut slice, IpVersionMarker::<Ipv4>::default()).unwrap();
        let mut hdr = raw.header_mut().expect("complete UDP header");
        assert_eq!(hdr.0.checksum, [0xFF, 0xFF]);
        hdr.set_length(orig_len + 8);
        assert_ne!(hdr.0.checksum, [0xFF, 0xFF]);
        hdr.set_length(orig_len);
        assert_eq!(hdr.0.checksum, [0xFF, 0xFF]);
    }

    #[test]
    fn test_udp_raw_set_checksum() {
        let mut buf = new_test_udp_builder()
            .wrap_body(Buf::new(vec![1, 2, 3, 4], ..))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .unwrap()
            .unwrap_b();

        let mut slice = buf.as_mut();
        let mut raw =
            UdpPacketRaw::parse_mut(&mut slice, IpVersionMarker::<Ipv4>::default()).unwrap();
        let mut hdr = raw.header_mut().expect("complete UDP header");
        hdr.set_checksum([0x12, 0x34]);
        assert_eq!(hdr.0.checksum, [0x12, 0x34]);

        // RFC 768: computed checksum of 0x0000 is transmitted as 0xFFFF.
        hdr.set_checksum([0, 0]);
        assert_eq!(hdr.0.checksum, [0xFF, 0xFF]);
    }
}
