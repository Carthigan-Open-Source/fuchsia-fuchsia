// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Packet filtering framework.

#![no_std]
#![warn(
    missing_docs,
    unreachable_patterns,
    clippy::useless_conversion,
    clippy::redundant_clone,
    clippy::precedence
)]

extern crate alloc;

mod actions;
mod api;
mod conntrack;
mod context;
mod logic;
mod matchers;
mod packets;
mod state;

use logic::nat::NatConfig;

/// A connection as tracked by conntrack.
pub type ConntrackConnection<I, A, BT> = conntrack::Connection<I, NatConfig<I, A, BT>, BT>;

pub use actions::MarkAction;
pub use api::FilterApi;
pub use conntrack::{
    ConnectionDirection, Table, TransportTuple, Tuple, WeakConnection as WeakConntrackConnection,
    WeakConnectionError,
};
pub use context::{
    DualStackSocketLookup, EitherIpProto, FilterBindingsContext, FilterBindingsTypes,
    FilterContext, FilterIpContext, FrameDestination, LocalFrameDestination, Marks, NatContext,
    PacketType, SocketEgressFilterResult, SocketInfo, SocketIngressFilterResult, SocketLookup,
    SocketLookupInfo, SocketLookupProtocol, SocketLookupTuple, SocketOpsFilter,
    SocketOpsFilterBindingContext,
};
pub use logic::{
    Accept, DropOrReject, DropPacket, FilterHandler, FilterImpl, FilterTimerId, IngressStopReason,
    IngressVerdict, Interfaces, ProofOfEgressCheck, Verdict,
};
pub use matchers::{BindingsPacketMatcher, PacketMatcher, TransportProtocolMatcher};
pub use packets::{
    DynTransportSerializer, DynamicTransportSerializer, FilterIpExt, FilterIpPacket,
    ForwardedPacket, IcmpMessage, IpPacket, MaybeTransportPacket, MaybeTransportPacketMut,
    RawIpBody, TransportPacketSerializer, TxPacket,
};
pub use state::validation::{ValidRoutines, ValidationError};
pub use state::{
    Action, FilterIpMetadata, FilterPacketMetadata, Hook, IpRoutines, NatRoutines, RejectType,
    Routine, Routines, Rule, State, TransparentProxy, UninstalledRoutine,
};

/// Testing-related utilities for use by other crates.
#[cfg(any(test, feature = "testutils"))]
pub mod testutil {
    pub use crate::logic::testutil::NoopImpl;
    pub use crate::packets::testutil::new_filter_egress_ip_packet;
    pub use crate::state::testutil::FakePacketMetadata;
    use net_types::ip::{Ip, IpVersion};
    use packet::FragmentedByteSlice;

    use crate::{
        DualStackSocketLookup, FilterIpExt, IpPacket, Marks, PacketType, SocketEgressFilterResult,
        SocketInfo, SocketIngressFilterResult, SocketLookup, SocketLookupInfo, SocketLookupTuple,
        SocketOpsFilter,
    };

    /// No-op implementation of `SocketLookup`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct NoOpSocketLookup;

    impl<I: Ip, D> SocketLookup<I, D> for NoOpSocketLookup {
        fn lookup(
            &mut self,
            _tuple: SocketLookupTuple<I>,
            _device: &D,
        ) -> Option<SocketLookupInfo<D>> {
            None
        }
    }

    #[cfg(test)]
    pub(crate) trait TestIpExt:
        crate::context::testutil::TestIpExt + crate::packets::testutil::internal::TestIpExt
    {
    }

    #[cfg(test)]
    impl<I> TestIpExt for I where
        I: crate::context::testutil::TestIpExt + crate::packets::testutil::internal::TestIpExt
    {
    }

    /// No-op implementation of `SocketOpsFilter`.
    pub struct NoOpSocketOpsFilter;

    impl<D> SocketOpsFilter<D> for NoOpSocketOpsFilter {
        fn on_egress<I: FilterIpExt, P: IpPacket<I>>(
            &self,
            _packet: &P,
            _device: &D,
            _socket_info: SocketInfo,
            _marks: &Marks,
            _gso_info: Option<netstack3_base::GsoInfo>,
            _socket_lookup: &mut dyn DualStackSocketLookup<D>,
        ) -> SocketEgressFilterResult {
            SocketEgressFilterResult::Pass { congestion: false }
        }

        fn on_ingress(
            &self,
            _ip_version: IpVersion,
            _packet: FragmentedByteSlice<'_, &[u8]>,
            _header_len: usize,
            _device: &D,
            _socket_info: SocketInfo,
            _marks: &Marks,
            _packet_type: PacketType,
            _gso_info: Option<netstack3_base::GsoInfo>,
            _socket_lookup: &mut dyn DualStackSocketLookup<D>,
        ) -> SocketIngressFilterResult {
            SocketIngressFilterResult::Accept
        }
    }
}
