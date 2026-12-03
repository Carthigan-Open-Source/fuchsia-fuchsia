// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A Wi-Fi node: a netemul realm with just a netstack, on the WLAN network next to the Thread
//! Border Routers, standing for e.g. a phone on the home Wi-Fi.

use crate::realm::{self, WLAN_INTERFACE_NAME};
use anyhow::Context as _;
use std::net::Ipv6Addr;

/// A Wi-Fi node of a [`crate::ThreadTestNetwork`]: unlike a [`crate::Node`], it runs no Thread
/// stack.
pub struct WifiNode<'a> {
    // Dropped first: it holds a clone of `realm`.
    wlan_interface: netemul::TestInterface<'a>,
    realm: netemul::TestRealm<'a>,
}

impl<'a> WifiNode<'a> {
    /// Creates the node's realm and its WLAN client interface on `wlan`.
    pub(crate) async fn new(
        sandbox: &'a netemul::TestSandbox,
        wlan: &netemul::TestNetwork<'a>,
        name: &str,
    ) -> Result<WifiNode<'a>, anyhow::Error> {
        let realm = sandbox
            .create_realm(name.to_string(), [realm::netstack_child()])
            .context("creating realm")?;
        let wlan_interface = realm::join_wlan(&realm, wlan, name).await?;
        Ok(WifiNode { wlan_interface, realm })
    }

    /// The node's name, also the name of its realm.
    pub fn name(&self) -> &str {
        self.realm.name()
    }

    /// The node's realm.
    pub fn realm(&self) -> &netemul::TestRealm<'a> {
        &self.realm
    }

    /// The node's WLAN client interface.
    pub fn wlan_interface(&self) -> &netemul::TestInterface<'a> {
        &self.wlan_interface
    }

    /// Waits until the node has an IPv6 address beyond link-local on its WLAN interface, and
    /// returns it: see [`realm::wait_for_routable_address`].
    pub async fn wait_for_routable_address(&self) -> Ipv6Addr {
        realm::wait_for_routable_address(&self.realm, WLAN_INTERFACE_NAME)
            .await
            .unwrap_or_else(|e| panic!("waiting for {:?}'s routable address: {e:?}", self.name()))
    }
}

impl std::fmt::Debug for WifiNode<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { wlan_interface: _, realm } = self;
        f.debug_struct("WifiNode").field("name", &realm.name()).finish_non_exhaustive()
    }
}
