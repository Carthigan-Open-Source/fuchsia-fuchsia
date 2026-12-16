// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use explicit::UnreachableExt as _;
use net_types::SpecifiedAddr;
use net_types::ip::Ip;
use netstack3_base::{
    AnyDevice, DeviceIdContext, IpExt, Mms, TxMetadataBindingsTypes, Uninstantiable,
    UninstantiableWrapper,
};
use netstack3_filter::{FilterIpExt, Tuple};

use crate::internal::base::{BaseTransportIpContext, HopLimits, IpLayerIpExt};
use crate::internal::device::Ipv6LinkLayerAddr;
use crate::internal::path_mtu::{PmtuDstAddr, PmtuHandler, PmtuSrcAddr};
use crate::internal::socket::{
    DeviceIpSocketHandler, IpSock, IpSockCreationError, IpSockSendError, IpSocketArgs,
    IpSocketCreator, IpSocketHandler, MmsError, RouteResolutionOptions, SendAndRouteOptions,
    TransportGsoInfo,
};

impl<I: IpExt, C, P: DeviceIdContext<AnyDevice>> BaseTransportIpContext<I, C>
    for UninstantiableWrapper<P>
{
    type DevicesWithAddrIter<'s> = UninstantiableWrapper<core::iter::Empty<P::DeviceId>>;
    fn with_devices_with_assigned_addr<O, F: FnOnce(Self::DevicesWithAddrIter<'_>) -> O>(
        &mut self,
        _addr: SpecifiedAddr<I::Addr>,
        _cb: F,
    ) -> O {
        self.uninstantiable_unreachable()
    }
    fn get_default_hop_limits(&mut self, _device: Option<&Self::DeviceId>) -> HopLimits {
        self.uninstantiable_unreachable()
    }
    fn get_original_destination(&mut self, _tuple: &Tuple<I>) -> Option<(I::Addr, u16)> {
        self.uninstantiable_unreachable()
    }
}

impl<I, BC, P> IpSocketCreator<I, BC> for UninstantiableWrapper<P>
where
    I: IpExt,
    P: DeviceIdContext<AnyDevice>,
{
    fn new_ip_socket(
        &mut self,
        _ctx: &mut BC,
        _args: IpSocketArgs<'_, Self::DeviceId, I, dyn RouteResolutionOptions<I> + '_>,
    ) -> Result<IpSock<I, Self::WeakDeviceId>, IpSockCreationError> {
        self.uninstantiable_unreachable()
    }
}

impl<I: IpExt + FilterIpExt, BC: TxMetadataBindingsTypes, P: DeviceIdContext<AnyDevice>>
    IpSocketHandler<I, BC> for UninstantiableWrapper<P>
{
    fn send_ip_packet<S>(
        &mut self,
        _ctx: &mut BC,
        _socket: &IpSock<I, Self::WeakDeviceId>,
        _body: S,
        _gso_info: Option<TransportGsoInfo>,
        _options: &dyn SendAndRouteOptions<I>,
        _tx_metadata: BC::TxMetadata,
    ) -> Result<(), IpSockSendError> {
        self.uninstantiable_unreachable()
    }

    fn confirm_reachable(
        &mut self,
        _bindings_ctx: &mut BC,
        _socket: &IpSock<I, Self::WeakDeviceId>,
        _options: &dyn RouteResolutionOptions<I>,
    ) {
        self.uninstantiable_unreachable()
    }
}

impl<I: Ip, BC, P> PmtuHandler<I, BC> for UninstantiableWrapper<P> {
    fn update_pmtu_if_less(
        &mut self,
        _bindings_ctx: &mut BC,
        _src_ip: PmtuSrcAddr<I::Addr>,
        _dst_ip: PmtuDstAddr<I::Addr>,
        _new_mtu: I::Mtu,
    ) -> I::Mtu {
        self.uninstantiable_unreachable()
    }
}

impl<I: IpLayerIpExt, C, P: DeviceIpSocketHandler<I, C>> DeviceIpSocketHandler<I, C>
    for UninstantiableWrapper<P>
{
    fn get_mms(
        &mut self,
        _bindings_ctx: &mut C,
        _ip_sock: &IpSock<I, Self::WeakDeviceId>,
        _options: &dyn RouteResolutionOptions<I>,
    ) -> Result<Mms, MmsError> {
        self.uninstantiable_unreachable()
    }
}

impl Ipv6LinkLayerAddr for Uninstantiable {
    fn as_bytes(&self) -> &[u8] {
        self.uninstantiable_unreachable()
    }

    fn eui64_iid(&self) -> [u8; 8] {
        self.uninstantiable_unreachable()
    }
}
