// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementations of traits defined in foreign modules for the types defined
//! in the ipsec module.

use lock_order::lock::LockLevelFor;
use lock_order::relation::LockBefore;
use net_types::ip::Ip;
use netstack3_base::DeviceIdContext;
use netstack3_device::ipsec::{
    DynamicIpsecDeviceState, IpsecDevice, IpsecDeviceId, IpsecDeviceStateContext,
    IpsecPrimaryDeviceId, IpsecWeakDeviceId,
};
use netstack3_device::{DeviceCollectionContext, DeviceConfigurationContext, IpLinkDeviceState};
use netstack3_ip::nud::NudUserConfig;

use crate::context::prelude::*;
use crate::device::integration;
use crate::{BindingsContext, BindingsTypes, CoreCtx};

impl<BT: BindingsTypes, L> DeviceIdContext<IpsecDevice> for CoreCtx<'_, BT, L> {
    type DeviceId = IpsecDeviceId<BT>;
    type WeakDeviceId = IpsecWeakDeviceId<BT>;
}

impl<'a, BT, L> DeviceCollectionContext<IpsecDevice, BT> for CoreCtx<'a, BT, L>
where
    BT: BindingsTypes,
    L: LockBefore<crate::lock_ordering::DeviceLayerState>,
{
    fn insert(&mut self, device: IpsecPrimaryDeviceId<BT>) {
        let mut devices = self.write_lock::<crate::lock_ordering::DeviceLayerState>();
        let strong = device.clone_strong();
        assert!(devices.ipsec.insert(strong, device).is_none());
    }

    fn remove(&mut self, device: &IpsecDeviceId<BT>) -> Option<IpsecPrimaryDeviceId<BT>> {
        let mut devices = self.write_lock::<crate::lock_ordering::DeviceLayerState>();
        devices.ipsec.remove(device)
    }
}

impl<'a, BT, L> DeviceConfigurationContext<IpsecDevice> for CoreCtx<'a, BT, L>
where
    BT: BindingsTypes,
{
    fn with_nud_config<I: Ip, O, F: FnOnce(Option<&NudUserConfig>) -> O>(
        &mut self,
        _device_id: &Self::DeviceId,
        f: F,
    ) -> O {
        // IPsec devices don't support NUD.
        f(None)
    }

    fn with_nud_config_mut<I: Ip, O, F: FnOnce(Option<&mut NudUserConfig>) -> O>(
        &mut self,
        _device_id: &Self::DeviceId,
        f: F,
    ) -> O {
        // IPsec devices don't support NUD.
        f(None)
    }
}

impl<BT: BindingsTypes> LockLevelFor<IpLinkDeviceState<IpsecDevice, BT>>
    for crate::lock_ordering::IpsecDeviceDynamicState
{
    type Data = DynamicIpsecDeviceState;
}

impl<BC: BindingsContext, L: LockBefore<crate::lock_ordering::IpsecDeviceDynamicState>>
    IpsecDeviceStateContext for CoreCtx<'_, BC, L>
{
    fn with_ipsec_state<O, F: FnOnce(&DynamicIpsecDeviceState) -> O>(
        &mut self,
        device_id: &Self::DeviceId,
        cb: F,
    ) -> O {
        let mut state = integration::device_state(self, device_id);
        let dynamic_state = state.read_lock::<crate::lock_ordering::IpsecDeviceDynamicState>();
        cb(&dynamic_state)
    }

    fn with_ipsec_state_mut<O, F: FnOnce(&mut DynamicIpsecDeviceState) -> O>(
        &mut self,
        device_id: &Self::DeviceId,
        cb: F,
    ) -> O {
        let mut state = integration::device_state(self, device_id);
        let mut dynamic_state = state.write_lock::<crate::lock_ordering::IpsecDeviceDynamicState>();
        cb(&mut dynamic_state)
    }
}
