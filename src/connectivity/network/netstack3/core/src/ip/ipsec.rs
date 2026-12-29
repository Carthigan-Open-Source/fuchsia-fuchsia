// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementations for IPsec that integrate with traits/types from foreign
//! modules.

use lock_order::lock::{DelegatedOrderedLockAccess, LockLevelFor};
use lock_order::relation::LockBefore;
use netstack3_device::ipsec::{IpsecDevice, IpsecWeakDeviceId};
use netstack3_ip::IpLayerIpExt;
use netstack3_ip::ipsec::{InboundSad, IpsecInboundSadContext, IpsecState};

use crate::context::prelude::*;
use crate::{BindingsContext, BindingsTypes, CoreCtx, StackState, lock_ordering};

#[netstack3_macros::instantiate_ip_impl_block(I)]
impl<I: IpLayerIpExt, BC: BindingsContext, L: LockBefore<lock_ordering::IpsecInboundSad<I>>>
    IpsecInboundSadContext<I, IpsecDevice> for CoreCtx<'_, BC, L>
{
    fn with_inbound_sad<O, F: FnOnce(&InboundSad<I, Self::WeakDeviceId>) -> O>(
        &mut self,
        cb: F,
    ) -> O {
        let sad = self.read_lock::<lock_ordering::IpsecInboundSad<I>>();
        cb(&sad)
    }

    fn with_inbound_sad_mut<O, F: FnOnce(&mut InboundSad<I, Self::WeakDeviceId>) -> O>(
        &mut self,
        cb: F,
    ) -> O {
        let mut sad = self.write_lock::<lock_ordering::IpsecInboundSad<I>>();
        cb(&mut sad)
    }
}

impl<I: IpLayerIpExt, BT: BindingsTypes>
    DelegatedOrderedLockAccess<InboundSad<I, IpsecWeakDeviceId<BT>>> for StackState<BT>
{
    type Inner = IpsecState<I, IpsecWeakDeviceId<BT>, BT>;
    fn delegate_ordered_lock_access(&self) -> &Self::Inner {
        self.ipsec_state()
    }
}

impl<I: IpLayerIpExt, BT: BindingsTypes> LockLevelFor<StackState<BT>>
    for lock_ordering::IpsecInboundSad<I>
{
    type Data = InboundSad<I, IpsecWeakDeviceId<BT>>;
}
