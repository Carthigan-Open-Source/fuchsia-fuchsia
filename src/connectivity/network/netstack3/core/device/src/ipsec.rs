// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! IPsec devices.
//!
//! An IPsec device is a point-to-point virtual device with no link layer, used
//! for route-based IPsec. Packets routed to an IPsec device are protected by
//! IPsec and sent over an underlying device, and packets decapsulated by IPsec
//! are received on the IPsec device.

use net_types::ip::Mtu;
use netstack3_base::{ChecksumOffloadSpec, Device, Inspectable, Inspector, NeverBuffer};

use crate::internal::base::DeviceReceiveFrameSpec;
use crate::internal::id::{BaseDeviceId, BasePrimaryDeviceId, BaseWeakDeviceId};
use crate::internal::queue::DeviceBufferSpec;
use crate::internal::state::DeviceStateSpec;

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
pub struct IpsecDeviceState {
    /// The MTU this device was created with.
    pub mtu: Mtu,
}

/// Counters for IPsec devices.
pub struct IpsecDeviceCounters;

impl Inspectable for IpsecDeviceCounters {
    fn record<I: Inspector>(&self, _inspector: &mut I) {}
}

impl DeviceStateSpec for IpsecDevice {
    type State<BT: crate::DeviceLayerTypes> = IpsecDeviceState;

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
        IpsecDeviceState { mtu }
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
