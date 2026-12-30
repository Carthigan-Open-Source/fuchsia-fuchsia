// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! IPsec devices.
//!
//! An IPsec device is a point-to-point virtual device with no link layer, used
//! for route-based IPsec. Packets routed to an IPsec device are protected by
//! IPsec and sent over an underlying device, and packets decapsulated by IPsec
//! are received on the IPsec device.

use lock_order::lock::{OrderedLockAccess, OrderedLockRef};
use net_types::ip::Mtu;
use netstack3_base::sync::RwLock;
use netstack3_base::{
    ChecksumOffloadSpec, Device, DeviceIdContext, Inspectable, Inspector, NeverBuffer,
};
use netstack3_ip::ipsec::IpsecDeviceMarker;

use crate::internal::base::{DeviceLayerTypes, DeviceReceiveFrameSpec};
use crate::internal::id::{BaseDeviceId, BasePrimaryDeviceId, BaseWeakDeviceId};
use crate::internal::queue::DeviceBufferSpec;
use crate::internal::state::{DeviceStateSpec, IpLinkDeviceState};

/// A weak device ID identifying an IPsec device.
///
/// This device ID is like [`WeakDeviceId`] but specifically for IPsec devices.
///
/// [`WeakDeviceId`]: crate::device::WeakDeviceId
pub type IpsecWeakDeviceId<BT> = BaseWeakDeviceId<IpsecDevice, BT>;

/// A strong device ID identifying an IPsec device.
///
/// This device ID is like [`DeviceId`] but specifically for IPsec devices.
///
/// [`DeviceId`]: crate::device::DeviceId
pub type IpsecDeviceId<BT> = BaseDeviceId<IpsecDevice, BT>;

/// The primary reference for an IPsec device.
pub type IpsecPrimaryDeviceId<BT> = BasePrimaryDeviceId<IpsecDevice, BT>;

/// IPsec device domain.
#[derive(Copy, Clone)]
pub enum IpsecDevice {}

impl Device for IpsecDevice {}

impl IpsecDeviceMarker for IpsecDevice {}

impl<BT> DeviceBufferSpec<BT> for IpsecDevice {
    type TxBuffer = NeverBuffer;
    type TxAllocator = ();
}

/// Properties used to create an IPsec device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpsecDeviceCreationProperties {
    /// The MTU of the device.
    pub mtu: Mtu,
}

/// State for an IPsec device.
pub struct IpsecDeviceState<BT: DeviceLayerTypes> {
    /// The device's dynamic state.
    dynamic_state: RwLock<DynamicIpsecDeviceState, BT::RwLock>,
}

/// Dynamic state for an IPsec device.
pub struct DynamicIpsecDeviceState {
    /// The MTU of the device.
    pub(crate) mtu: Mtu,
}

/// Provides access to an IPsec device's state.
pub trait IpsecDeviceStateContext: DeviceIdContext<IpsecDevice> {
    /// Calls the function with an immutable reference to the IPsec device's
    /// dynamic state.
    fn with_ipsec_state<O, F: FnOnce(&DynamicIpsecDeviceState) -> O>(
        &mut self,
        device_id: &Self::DeviceId,
        cb: F,
    ) -> O;

    /// Calls the function with a mutable reference to the IPsec device's
    /// dynamic state.
    fn with_ipsec_state_mut<O, F: FnOnce(&mut DynamicIpsecDeviceState) -> O>(
        &mut self,
        device_id: &Self::DeviceId,
        cb: F,
    ) -> O;
}

/// Gets the MTU of the given [`IpsecDevice`].
pub fn get_mtu<CC: IpsecDeviceStateContext>(core_ctx: &mut CC, device_id: &CC::DeviceId) -> Mtu {
    core_ctx.with_ipsec_state(device_id, |DynamicIpsecDeviceState { mtu }| *mtu)
}

/// Updates the MTU of the given [`IpsecDevice`].
pub fn set_mtu<CC: IpsecDeviceStateContext>(
    core_ctx: &mut CC,
    device_id: &CC::DeviceId,
    new_mtu: Mtu,
) {
    core_ctx.with_ipsec_state_mut(device_id, |DynamicIpsecDeviceState { mtu }| *mtu = new_mtu)
}

impl<BT: DeviceLayerTypes> OrderedLockAccess<DynamicIpsecDeviceState>
    for IpLinkDeviceState<IpsecDevice, BT>
{
    type Lock = RwLock<DynamicIpsecDeviceState, BT::RwLock>;
    fn ordered_lock_access(&self) -> OrderedLockRef<'_, Self::Lock> {
        OrderedLockRef::new(&self.link.dynamic_state)
    }
}

/// Counters for IPsec devices.
pub struct IpsecDeviceCounters;

impl Inspectable for IpsecDeviceCounters {
    fn record<I: Inspector>(&self, _inspector: &mut I) {}
}

impl DeviceStateSpec for IpsecDevice {
    type State<BT: crate::DeviceLayerTypes> = IpsecDeviceState<BT>;

    type External<BT: crate::DeviceLayerTypes> = BT::IpsecDeviceState;

    type CreationProperties = IpsecDeviceCreationProperties;

    type Counters = IpsecDeviceCounters;

    type TimerId<D: netstack3_base::WeakDeviceIdentifier> = !;

    fn new_device_state<
        CC: netstack3_base::CoreTimerContext<Self::TimerId<CC::WeakDeviceId>, BC>
            + netstack3_base::DeviceIdContext<Self>,
        BC: crate::DeviceLayerTypes + netstack3_base::TimerContext<netstack3_base::MonotonicTimer>,
    >(
        _bindings_ctx: &mut BC,
        _self_id: CC::WeakDeviceId,
        IpsecDeviceCreationProperties { mtu }: Self::CreationProperties,
        _tx_allocator: <Self as DeviceBufferSpec<BC>>::TxAllocator,
    ) -> Self::State<BC>
    where
        Self: DeviceBufferSpec<BC>,
    {
        IpsecDeviceState { dynamic_state: RwLock::new(DynamicIpsecDeviceState { mtu }) }
    }

    const IS_LOOPBACK: bool = false;

    const DEBUG_TYPE: &'static str = "IPsec";

    fn tx_offload_spec<BT: crate::DeviceLayerTypes>(
        _state: &Self::State<BT>,
    ) -> Option<ChecksumOffloadSpec> {
        None
    }
}

impl DeviceReceiveFrameSpec for IpsecDevice {
    // Bindings never delivers frames to IPsec devices, so make it impossible to
    // instantiate it. Packets decapsulated by IPsec are received from within
    // the IP layer instead.
    //
    // TODO(https://fxbug.dev/577472820): Since received packets bypass the
    // device layer, deliver decapsulated packets to device sockets from the
    // IP layer receive path.
    type FrameMetadata<D> = !;
}
