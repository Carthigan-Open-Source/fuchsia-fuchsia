// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Declares the API for configuring IPsec within the netstack.

use core::marker::PhantomData;

use net_types::ip::{Ip, IpVersionMarker};
use netstack3_base::{
    ContextPair, DeviceIdContext, ExistsError, NotFoundError, StrongDeviceIdentifier as _,
};

use crate::internal::ipsec::sa::{
    InboundSa, InboundSaKey, IpsecDeviceMarker, IpsecInboundSadContext,
};

/// The IPsec API.
pub struct IpsecApi<I: Ip, D, C> {
    ctx: C,
    _ip_mark: IpVersionMarker<I>,
    _device_mark: PhantomData<D>,
}

impl<I: Ip, D, C> IpsecApi<I, D, C> {
    /// Constructs a new IPsec API.
    pub fn new(ctx: C) -> Self {
        Self { ctx, _ip_mark: IpVersionMarker::new(), _device_mark: PhantomData }
    }
}

impl<I: Ip, D: IpsecDeviceMarker, C> IpsecApi<I, D, C>
where
    C: ContextPair,
    C::CoreContext: IpsecInboundSadContext<I, D>,
{
    fn core_ctx(&mut self) -> &mut C::CoreContext {
        let Self { ctx, _ip_mark, _device_mark } = self;
        ctx.core_ctx()
    }

    /// Adds an inbound Security Association identified by `key`.
    ///
    /// Returns an error if an inbound SA with the same key already exists.
    pub fn add_inbound_sa(
        &mut self,
        key: InboundSaKey<I>,
        sa: InboundSa<I, <C::CoreContext as DeviceIdContext<D>>::DeviceId>,
    ) -> Result<(), ExistsError> {
        let InboundSa { src_addr, device } = sa;
        let device = device.downgrade();
        self.core_ctx().with_inbound_sad_mut(|sad| sad.insert(key, InboundSa { src_addr, device }))
    }

    /// Removes the inbound Security Association identified by `key`.
    ///
    /// Returns an error if no such inbound SA exists.
    pub fn remove_inbound_sa(&mut self, key: InboundSaKey<I>) -> Result<(), NotFoundError> {
        self.core_ctx().with_inbound_sad_mut(|sad| sad.remove(&key)).map(|_sa| ())
    }
}
