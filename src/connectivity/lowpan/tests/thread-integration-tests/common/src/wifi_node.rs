// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A Wi-Fi node: a netemul realm with a netstack (and optionally `mdns`) on the WLAN network next
//! to the Thread Border Routers, standing for e.g. a phone or host on the home Wi-Fi.

use crate::realm::{self, WLAN_INTERFACE_NAME};
use crate::test_services::NameProviderService;
use anyhow::Context as _;
use fidl::endpoints::DiscoverableProtocolMarker;
use fidl_fuchsia_device as fdevice;
use fidl_fuchsia_netemul as fnetemul;
use std::net::Ipv6Addr;

const NAME_PROVIDER_CHILD: &str = "name-provider";

/// A Wi-Fi node of a [`crate::ThreadTestNetwork`]: unlike a [`crate::Node`], it runs no Thread
/// stack.
pub struct WifiNode<'a> {
    // Dropped first: it holds a clone of `realm`.
    wlan_interface: netemul::TestInterface<'a>,
    realm: netemul::TestRealm<'a>,
    // Dropped after `realm`, so the mock `NameProvider` child is served until the realm shuts down.
    // Present if and only if this Wi-Fi node runs `mdns`.
    name_provider: Option<NameProviderService>,
}

impl<'a> WifiNode<'a> {
    /// Creates the node's realm and its WLAN client interface on `wlan`.
    pub(crate) async fn new(
        sandbox: &'a netemul::TestSandbox,
        wlan: &netemul::TestNetwork<'a>,
        name: &str,
    ) -> Result<WifiNode<'a>, anyhow::Error> {
        Self::create(sandbox, wlan, name, false).await
    }

    /// Creates the node's realm and its WLAN client interface on `wlan`, also running `mdns`.
    pub(crate) async fn new_with_mdns(
        sandbox: &'a netemul::TestSandbox,
        wlan: &netemul::TestNetwork<'a>,
        name: &str,
    ) -> Result<WifiNode<'a>, anyhow::Error> {
        Self::create(sandbox, wlan, name, true).await
    }

    async fn create(
        sandbox: &'a netemul::TestSandbox,
        wlan: &netemul::TestNetwork<'a>,
        name: &str,
        with_mdns: bool,
    ) -> Result<WifiNode<'a>, anyhow::Error> {
        let mut children = vec![realm::netstack_child()];
        let name_provider = if with_mdns {
            let (service, dir) =
                NameProviderService::serve(name.to_string()).context("serving NameProvider")?;
            children.push(fnetemul::ChildDef {
                source: Some(fnetemul::ChildSource::Mock(dir)),
                name: Some(NAME_PROVIDER_CHILD.to_string()),
                exposes: Some(vec![fdevice::NameProviderMarker::PROTOCOL_NAME.to_string()]),
                ..Default::default()
            });
            children.push(realm::mdns_child(NAME_PROVIDER_CHILD));
            Some(service)
        } else {
            None
        };
        let realm = sandbox.create_realm(name.to_string(), children).context("creating realm")?;
        let wlan_interface = realm::join_wlan(&realm, wlan, name).await?;
        Ok(WifiNode { wlan_interface, realm, name_provider })
    }

    /// Stops `mdns` on this Wi-Fi node if it was started, before the WLAN interface is dropped.
    pub(crate) async fn stop_mdns(&self) -> Result<(), anyhow::Error> {
        if self.name_provider.is_some() {
            self.realm.stop_child_component(realm::MDNS_CHILD).await.context("stopping mdns")?;
        }
        Ok(())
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

    /// Connects to an mDNS protocol exposed by this Wi-Fi node's `mdns` child.
    ///
    /// Panics if this Wi-Fi node was not created with `add_wifi_node_with_mdns`.
    #[track_caller]
    pub fn connect_to_mdns<P: DiscoverableProtocolMarker>(&self) -> P::Proxy {
        assert!(
            self.name_provider.is_some(),
            "Wi-Fi node {:?} was created without mdns; use add_wifi_node_with_mdns",
            self.name(),
        );
        self.realm.connect_to_protocol_from_child::<P>(realm::MDNS_CHILD).unwrap_or_else(|err| {
            panic!("connecting to {} on Wi-Fi node {:?}: {err:?}", P::PROTOCOL_NAME, self.name())
        })
    }

    /// Waits until the node has an IPv6 address beyond link-local on its WLAN interface, and
    /// returns it: see [`realm::wait_for_routable_address`].
    pub async fn wait_for_routable_address(&self) -> Ipv6Addr {
        realm::wait_for_routable_address(&self.realm, WLAN_INTERFACE_NAME).await
    }
}

impl std::fmt::Debug for WifiNode<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { wlan_interface: _, realm, name_provider } = self;
        f.debug_struct("WifiNode")
            .field("name", &realm.name())
            .field("has_mdns", &name_provider.is_some())
            .finish_non_exhaustive()
    }
}
