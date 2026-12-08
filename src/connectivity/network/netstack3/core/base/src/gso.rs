// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Transport-layer Generic Segmentation Offload (GSO) support.
//!
//! The IP layer splits oversized packets into segments by stamping per-segment
//! transport and IP headers onto slices of the original payload. This module
//! holds the transport-layer half of that machinery: the traits a transport
//! serializer implements to hand out its header template and payload,
//! including from behind a dyn reference.

use net_types::ip::IpAddress;
use packet::{
    FragmentedBuffer, FragmentedBytesMut, InnerPacketBuilder, InnerSerializer,
    NestablePacketBuilder, Nested, PacketBuilder, PacketConstraints, SerializationContext,
    SerializeTarget,
};
use packet_formats::icmp::{
    IcmpIpExt, IcmpMessage, IcmpPacketBuilder, IcmpSimpleErrorPacketBuilder,
};
#[cfg(any(test, feature = "testutils"))]
use packet_formats::tcp::TcpSegmentBuilder;
use packet_formats::tcp::TcpSegmentBuilderWithOptions;
use packet_formats::udp::UdpPacketBuilder;

use crate::packet::NetworkSerializationContext;
use crate::tcp::base::FragmentedPayload;
use crate::tcp::segment::{Payload, PayloadLen};

/// A transport-layer [`packet::Serializer`] that may carry a payload splittable
/// in software.
pub trait MaybeSegmentableTransportSerializer {
    /// The transport header stamped onto every segment.
    type Builder: SegmentableTransportBuilder + ?Sized;

    /// The transport payload split across the segments.
    type Payload: SegmentablePayload + ?Sized;

    /// Attempts to borrow the transport header template and the payload to
    /// split, returning `None` if this serializer can't be segmented.
    fn try_as_segmentable(&self) -> Option<(&Self::Builder, &Self::Payload)>;
}

impl<A, P, B, O> MaybeSegmentableTransportSerializer
    for Nested<InnerSerializer<P, B>, TcpSegmentBuilderWithOptions<A, O>>
where
    A: IpAddress,
    P: SegmentablePayload,
    O: InnerPacketBuilder + Clone,
{
    type Builder = TcpSegmentBuilderWithOptions<A, O>;
    type Payload = P;

    fn try_as_segmentable(&self) -> Option<(&Self::Builder, &Self::Payload)> {
        Some((self.outer(), self.inner().inner()))
    }
}

impl<A, P> MaybeSegmentableTransportSerializer for Nested<P, UdpPacketBuilder<A>>
where
    A: IpAddress,
    P: SegmentablePayload,
{
    type Builder = UdpPacketBuilder<A>;
    type Payload = P;

    fn try_as_segmentable(&self) -> Option<(&Self::Builder, &Self::Payload)> {
        Some((self.outer(), self.inner()))
    }
}

/// A dyn-compatible equivalent of [`MaybeSegmentableTransportSerializer`].
pub trait DynamicMaybeSegmentableTransportSerializer {
    /// Returns dyn references to the transport header template and the payload
    /// to split, or `None` if this serializer can't be segmented.
    fn dyn_try_as_segmentable<'s>(
        &self,
    ) -> Option<(&(dyn SegmentableTransportBuilder + 's), &(dyn SegmentablePayload + 's))>
    where
        Self: 's;
}

impl<T> DynamicMaybeSegmentableTransportSerializer for T
where
    T: MaybeSegmentableTransportSerializer<Builder: Sized, Payload: Sized>,
{
    fn dyn_try_as_segmentable<'s>(
        &self,
    ) -> Option<(&(dyn SegmentableTransportBuilder + 's), &(dyn SegmentablePayload + 's))>
    where
        Self: 's,
    {
        let (builder, payload) = self.try_as_segmentable()?;
        Some((builder, payload))
    }
}

/// Implements [`MaybeSegmentableTransportSerializer`] for serializers that do
/// not support segmentation.
#[macro_export]
macro_rules! impl_not_segmentable_transport_serializer {
    ([$($generics:tt)*] $ty:ty) => {
        impl<$($generics)*> $crate::MaybeSegmentableTransportSerializer for $ty {
            type Builder = !;
            type Payload = !;

            fn try_as_segmentable(&self) -> Option<(&!, &!)> {
                None
            }
        }
    };
}

impl_not_segmentable_transport_serializer!(
    [S, I: IcmpIpExt, M: IcmpMessage<I>] Nested<S, IcmpPacketBuilder<I, M>>
);
impl_not_segmentable_transport_serializer!(
    [S, I: IcmpIpExt] Nested<S, IcmpSimpleErrorPacketBuilder<I>>
);
impl_not_segmentable_transport_serializer!([S] Nested<S, ()>);
impl_not_segmentable_transport_serializer!([P, B] InnerSerializer<P, B>);
// `netstack3_filter`'s test-only `TcpSegmentBuilder` `TransportPacketSerializer`
// impls (in `core/filter/src/packets.rs`) require this, and the orphan rule
// prevents defining it in `netstack3_filter`.
#[cfg(any(test, feature = "testutils"))]
impl_not_segmentable_transport_serializer!([S, A: IpAddress] Nested<S, TcpSegmentBuilder<A>>);

/// Identifies a single segment emitted during software transport segmentation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransportSegmentInfo {
    /// The byte offset of the first payload byte carried by this segment.
    pub offset: u16,
    /// Whether further segments follow this one.
    pub has_more: bool,
}

/// A template for the transport header of each of the segments a packet is
/// split into.
///
/// Dyn-compatible, so a template can be type-erased behind
/// `&dyn SegmentableTransportBuilder`. Implemented both for owned templates
/// and for references to them, so a template the stack already holds can be
/// used without copying it up front.
pub trait SegmentableTransportBuilder {
    /// The [`NestablePacketBuilder::constraints`] of the segment's header.
    fn segment_constraints(&self, segment: TransportSegmentInfo) -> PacketConstraints;

    /// The [`PacketBuilder::context_state`] of the segment's header.
    fn segment_context_state(
        &self,
        segment: TransportSegmentInfo,
    ) -> <NetworkSerializationContext as SerializationContext>::ContextState;

    /// Serializes the segment's header, as [`PacketBuilder::serialize`] would.
    fn serialize_segment(
        &self,
        segment: TransportSegmentInfo,
        context: &mut NetworkSerializationContext,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    );
}

impl<A: IpAddress, O: InnerPacketBuilder + Clone> SegmentableTransportBuilder
    for TcpSegmentBuilderWithOptions<A, O>
{
    // Segments only differ from the template in their sequence number and
    // flags, neither of which affects the header's layout.
    fn segment_constraints(&self, _segment: TransportSegmentInfo) -> PacketConstraints {
        NestablePacketBuilder::constraints(self)
    }

    // Segments only differ from the template in their sequence number and
    // flags, neither of which affects checksum handling.
    fn segment_context_state(
        &self,
        _segment: TransportSegmentInfo,
    ) -> <NetworkSerializationContext as SerializationContext>::ContextState {
        PacketBuilder::<NetworkSerializationContext>::context_state(self)
    }

    fn serialize_segment(
        &self,
        TransportSegmentInfo { offset, has_more }: TransportSegmentInfo,
        context: &mut NetworkSerializationContext,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    ) {
        let mut builder = self.clone();
        let prefix_builder = builder.prefix_builder_mut();
        let seq_num = prefix_builder.seq_num().wrapping_add(u32::from(offset));
        prefix_builder.set_seq_num(seq_num);
        // TODO(https://fxbug.dev/352585572): Preserve the TCP CWR flag across
        // all segments for forwarded GRO packets (where every coalesced ingress
        // segment carried CWR=1, e.g. Accurate ECN), while ensuring locally
        // generated RFC 3168 ECN packets only emit CWR on the first segment
        // (either via `GsoInfo` or by bypassing GSO for the CWR segment).
        if has_more {
            // PSH and FIN carry end-of-data semantics, so they belong only on
            // the segment carrying the last byte of the payload.
            prefix_builder.psh(false);
            prefix_builder.fin(false);
        }
        builder.serialize(context, target, body)
    }
}

impl<A: IpAddress> SegmentableTransportBuilder for UdpPacketBuilder<A> {
    // Datagram headers don't differ from the template at all, so the header's
    // layout is unchanged.
    fn segment_constraints(&self, _segment: TransportSegmentInfo) -> PacketConstraints {
        NestablePacketBuilder::constraints(self)
    }

    // Datagram headers don't differ from the template at all, so checksum
    // handling is unchanged.
    fn segment_context_state(
        &self,
        _segment: TransportSegmentInfo,
    ) -> <NetworkSerializationContext as SerializationContext>::ContextState {
        PacketBuilder::<NetworkSerializationContext>::context_state(self)
    }

    fn serialize_segment(
        &self,
        _segment: TransportSegmentInfo,
        context: &mut NetworkSerializationContext,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    ) {
        // Each segment is an independent datagram. The length and checksum are
        // computed from the segment's body at serialization time, so no header
        // fields need to be updated.
        self.serialize(context, target, body)
    }
}

impl<T: SegmentableTransportBuilder + ?Sized> SegmentableTransportBuilder for &T {
    fn segment_constraints(&self, segment: TransportSegmentInfo) -> PacketConstraints {
        T::segment_constraints(*self, segment)
    }

    fn segment_context_state(
        &self,
        segment: TransportSegmentInfo,
    ) -> <NetworkSerializationContext as SerializationContext>::ContextState {
        T::segment_context_state(*self, segment)
    }

    fn serialize_segment(
        &self,
        segment: TransportSegmentInfo,
        context: &mut NetworkSerializationContext,
        target: &mut SerializeTarget<'_>,
        body: FragmentedBytesMut<'_, '_>,
    ) {
        T::serialize_segment(*self, segment, context, target, body)
    }
}

impl SegmentableTransportBuilder for ! {
    fn segment_constraints(&self, _segment: TransportSegmentInfo) -> PacketConstraints {
        match *self {}
    }

    fn segment_context_state(
        &self,
        _segment: TransportSegmentInfo,
    ) -> <NetworkSerializationContext as SerializationContext>::ContextState {
        match *self {}
    }

    fn serialize_segment(
        &self,
        _segment: TransportSegmentInfo,
        _context: &mut NetworkSerializationContext,
        _target: &mut SerializeTarget<'_>,
        _body: FragmentedBytesMut<'_, '_>,
    ) {
        match *self {}
    }
}

/// A transport payload that can be split across segments.
///
/// Dyn-compatible, so a payload can be type-erased behind
/// `&dyn SegmentablePayload`.
pub trait SegmentablePayload {
    /// Returns the total length of the payload in bytes.
    fn payload_len(&self) -> usize;

    /// Copies `dst.len()` bytes starting at `offset` into `dst`.
    ///
    /// # Panics
    ///
    /// Panics if `offset .. offset + dst.len()` is out of bounds.
    fn copy_slice(&self, offset: usize, dst: &mut [u8]);
}

impl SegmentablePayload for [u8] {
    fn payload_len(&self) -> usize {
        self.len()
    }

    fn copy_slice(&self, offset: usize, dst: &mut [u8]) {
        let end = offset.checked_add(dst.len()).expect("slice end overflows usize");
        dst.copy_from_slice(&self[offset..end]);
    }
}

impl<B: FragmentedBuffer> SegmentablePayload for B {
    fn payload_len(&self) -> usize {
        FragmentedBuffer::len(self)
    }

    fn copy_slice(&self, offset: usize, dst: &mut [u8]) {
        let end = offset.checked_add(dst.len()).expect("slice end overflows usize");
        self.with_bytes(|bytes| bytes.slice(offset..end).copy_into_slice(dst));
    }
}

impl<'a, const N: usize> SegmentablePayload for FragmentedPayload<'a, N> {
    fn payload_len(&self) -> usize {
        PayloadLen::len(self)
    }

    fn copy_slice(&self, offset: usize, dst: &mut [u8]) {
        assert!(offset <= self.payload_len(), "offset {offset} out of bounds");
        Payload::partial_copy(self, offset, dst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use packet::Buf;

    #[test]
    fn segmentable_payload() {
        const PAYLOAD: [u8; 10] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];

        fn check<P: SegmentablePayload + ?Sized>(payload: &P) {
            assert_eq!(payload.payload_len(), PAYLOAD.len());
            let mut middle = [0u8; 5];
            payload.copy_slice(2, &mut middle);
            assert_eq!(middle, PAYLOAD[2..7]);
            let mut empty = [];
            payload.copy_slice(PAYLOAD.len(), &mut empty);
        }

        // `[u8]` (unsized slice), `Buf<Vec<u8>>` (`FragmentedBuffer`), and `FragmentedPayload`.
        let bytes: &[u8] = &PAYLOAD;
        check(bytes);
        check(&Buf::new(PAYLOAD.to_vec(), ..));
        check(&FragmentedPayload::new([&PAYLOAD[..4], &PAYLOAD[4..]]));
    }
}
