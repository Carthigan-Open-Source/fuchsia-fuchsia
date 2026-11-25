// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Transport-layer Generic Segmentation Offload (GSO) support.
//!
//! The IP layer splits oversized packets into segments by stamping per-segment
//! transport and IP headers onto slices of the original payload. This module
//! holds the transport-layer half of that machinery: the traits a transport
//! serializer implements to hand out its header template and payload.

use net_types::ip::IpAddress;
use packet::{InnerPacketBuilder, InnerSerializer, NestablePacketBuilder, Nested, PacketBuilder};
use packet_formats::icmp::{
    IcmpIpExt, IcmpMessage, IcmpPacketBuilder, IcmpSimpleErrorPacketBuilder,
};
#[cfg(any(test, feature = "testutils"))]
use packet_formats::tcp::TcpSegmentBuilder;
use packet_formats::tcp::TcpSegmentBuilderWithOptions;
use packet_formats::udp::UdpPacketBuilder;

use crate::packet::NetworkSerializationContext;
use crate::tcp::segment::Payload;

/// A transport-layer [`packet::Serializer`] that may carry a payload splittable
/// in software.
pub trait MaybeSegmentableTransportSerializer {
    /// The transport header stamped onto every segment.
    type Builder<'a>: SegmentableTransportBuilder
    where
        Self: 'a;

    /// The transport payload split across the segments.
    type Payload<'a>: Payload + InnerPacketBuilder + Copy
    where
        Self: 'a;

    /// Attempts to extract the transport header template and the payload to
    /// split, returning `None` if this serializer can't be segmented.
    fn try_as_segmentable(&self) -> Option<(Self::Builder<'_>, Self::Payload<'_>)>;
}

impl<A, P, B, O> MaybeSegmentableTransportSerializer
    for Nested<InnerSerializer<P, B>, TcpSegmentBuilderWithOptions<A, O>>
where
    A: IpAddress,
    P: Payload + InnerPacketBuilder + Copy,
    O: InnerPacketBuilder + Clone,
{
    type Builder<'a>
        = &'a TcpSegmentBuilderWithOptions<A, O>
    where
        Self: 'a;
    type Payload<'a>
        = P
    where
        Self: 'a;

    fn try_as_segmentable(&self) -> Option<(&TcpSegmentBuilderWithOptions<A, O>, P)> {
        Some((self.outer(), *self.inner().inner()))
    }
}

/// Implements [`MaybeSegmentableTransportSerializer`] for serializers that do
/// not support segmentation.
#[macro_export]
macro_rules! impl_not_segmentable_transport_serializer {
    ([$($generics:tt)*] $ty:ty) => {
        impl<$($generics)*> $crate::MaybeSegmentableTransportSerializer for $ty {
            type Builder<'x> = ! where Self: 'x;
            type Payload<'x> = &'x [u8] where Self: 'x;

            fn try_as_segmentable(&self) -> Option<(!, &[u8])> {
                None
            }
        }
    };
}

// TODO(https://fxbug.dev/566314871): Support UDP GSO.
impl_not_segmentable_transport_serializer!([S, A: IpAddress] Nested<S, UdpPacketBuilder<A>>);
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

/// A template for the transport header of each of the segments a packet is
/// split into.
///
/// Implemented both for owned builders and for references to them, so a
/// template the stack already holds can be used without copying it up front.
pub trait SegmentableTransportBuilder {
    /// The builder for a single segment's transport header.
    type SegmentBuilder: PacketBuilder<NetworkSerializationContext> + NestablePacketBuilder;

    /// Returns the header builder for the segment carrying the payload bytes
    /// starting at `offset`.
    ///
    /// `has_more` indicates that further segments follow this one.
    fn segment_builder(&self, offset: u16, has_more: bool) -> Self::SegmentBuilder;
}

impl<A: IpAddress, O: InnerPacketBuilder + Clone> SegmentableTransportBuilder
    for TcpSegmentBuilderWithOptions<A, O>
{
    type SegmentBuilder = Self;

    fn segment_builder(&self, offset: u16, has_more: bool) -> Self {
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
        builder
    }
}

impl<T: SegmentableTransportBuilder> SegmentableTransportBuilder for &T {
    type SegmentBuilder = T::SegmentBuilder;

    fn segment_builder(&self, offset: u16, has_more: bool) -> T::SegmentBuilder {
        T::segment_builder(*self, offset, has_more)
    }
}

impl SegmentableTransportBuilder for ! {
    type SegmentBuilder = !;

    fn segment_builder(&self, _offset: u16, _has_more: bool) -> ! {
        match *self {}
    }
}
