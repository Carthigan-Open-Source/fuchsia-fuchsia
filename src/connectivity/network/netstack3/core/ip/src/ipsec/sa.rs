// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The IPsec Security Association Database (SAD).

use lock_order::lock::{OrderedLockAccess, OrderedLockRef};
use net_types::ip::{GenericOverIp, Ip};
use netstack3_base::sync::{BindingsSyncTypes, RwLock};
use netstack3_base::{Device, DeviceIdContext, ExistsError, IpDeviceAddr, NotFoundError};
use netstack3_hashmap::{HashMap, hash_map};
use packet_formats::esp::Spi;

/// Marker trait for IPsec devices.
///
/// Only IPsec device types implement this trait, restricting IPsec contexts and
/// APIs to IPsec device IDs.
pub trait IpsecDeviceMarker: Device {}

/// The outer source or destination address of an IPsec Security Association.
///
/// Multicast SAs are not supported, so both source and destination addresses
/// must be specified, non-mapped, and non-multicast.
pub type SaAddr<A> = IpDeviceAddr<A>;

/// The key identifying an inbound Security Association in the SAD.
///
/// Inbound SAs are keyed by their SPI and destination address (rather than
/// including the source address, or keying by SPI alone as RFC 4301 Section 4.1
/// allows for unicast SAs). Existing implementations (Linux and the BSDs) do
/// this because the source address might change (e.g. due to NAT or roaming).
/// Multicast SAs and RFC 4301 Section 4.1 longest-match lookup are not
/// supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InboundSaKey<I: Ip> {
    /// The Security Parameters Index.
    pub spi: Spi,
    /// The destination address of the outer header, i.e. the address of the
    /// local tunnel endpoint.
    pub dst_addr: SaAddr<I::Addr>,
}

/// An inbound IPsec Security Association (SA).
///
/// `I` is the IP version of the outer header of packets protected by the SA.
// TODO(https://fxbug.dev/577712161): Only ESP in tunnel mode with the NULL
// encryption algorithm is supported. Add the encryption algorithm and keys, and
// the anti-replay window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundSa<I: Ip, D> {
    /// The source address of the outer header, i.e. the address of the remote
    /// tunnel endpoint.
    pub src_addr: SaAddr<I::Addr>,
    /// The IPsec device on which packets decapsulated using this SA are
    /// received.
    pub device: D,
}

/// The Security Association Database for inbound SAs.
///
/// Inbound SAs are identified by [`InboundSaKey`].
pub struct InboundSad<I: Ip, D> {
    sas: HashMap<InboundSaKey<I>, InboundSa<I, D>>,
}

impl<I: Ip, D> Default for InboundSad<I, D> {
    fn default() -> Self {
        Self { sas: HashMap::default() }
    }
}

impl<I: Ip, D> InboundSad<I, D> {
    /// Inserts an SA identified by `key`.
    ///
    /// Returns an error if an SA with the same key already exists.
    pub(crate) fn insert(
        &mut self,
        key: InboundSaKey<I>,
        sa: InboundSa<I, D>,
    ) -> Result<(), ExistsError> {
        match self.sas.entry(key) {
            hash_map::Entry::Occupied(_) => Err(ExistsError),
            hash_map::Entry::Vacant(entry) => {
                let _: &mut InboundSa<I, D> = entry.insert(sa);
                Ok(())
            }
        }
    }

    /// Removes the SA identified by `key`.
    ///
    /// Returns an error if no such SA exists.
    pub(crate) fn remove(
        &mut self,
        key: &InboundSaKey<I>,
    ) -> Result<InboundSa<I, D>, NotFoundError> {
        self.sas.remove(key).ok_or(NotFoundError)
    }
}

/// The IPsec state for IP version `I`.
#[derive(GenericOverIp)]
#[generic_over_ip(I, Ip)]
pub struct IpsecState<I: Ip, D, BT: BindingsSyncTypes> {
    inbound_sad: RwLock<InboundSad<I, D>, BT::RwLock>,
}

impl<I: Ip, D, BT: BindingsSyncTypes> Default for IpsecState<I, D, BT> {
    fn default() -> Self {
        Self { inbound_sad: Default::default() }
    }
}

impl<I: Ip, D, BT: BindingsSyncTypes> OrderedLockAccess<InboundSad<I, D>> for IpsecState<I, D, BT> {
    type Lock = RwLock<InboundSad<I, D>, BT::RwLock>;
    fn ordered_lock_access(&self) -> OrderedLockRef<'_, Self::Lock> {
        OrderedLockRef::new(&self.inbound_sad)
    }
}

/// Provides access to the inbound SAD.
pub trait IpsecInboundSadContext<I: Ip, D: IpsecDeviceMarker>: DeviceIdContext<D> {
    /// Calls the function with an immutable reference to the inbound SAD.
    fn with_inbound_sad<O, F: FnOnce(&InboundSad<I, Self::WeakDeviceId>) -> O>(
        &mut self,
        cb: F,
    ) -> O;

    /// Calls the function with a mutable reference to the inbound SAD.
    fn with_inbound_sad_mut<O, F: FnOnce(&mut InboundSad<I, Self::WeakDeviceId>) -> O>(
        &mut self,
        cb: F,
    ) -> O;
}
