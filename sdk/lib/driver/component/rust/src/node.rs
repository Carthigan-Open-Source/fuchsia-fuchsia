// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::sync::OnceLock;

use fidl::endpoints::{ClientEnd, Proxy as _};
use fidl_fuchsia_driver_framework as fdf;
use fidl_next_fuchsia_driver_framework as df_next;
use fuchsia_sync::Mutex;
use log::error;
use zx::Status;

mod offers;
mod properties;

pub use df_next::DevfsAddArgs;
pub use offers::*;
pub use properties::*;

/// A service or capability offer passed to [`NodeBuilder::add_offer`] or
/// [`crate::testing::harness::TestHarness::add_offer`].
pub type Offer = fdf::Offer;

/// A client end for a `fuchsia.driver.framework/Node`, returned by [`Node::add_owned_child`].
pub type NodeClientEnd = ClientEnd<fdf::NodeMarker>;

/// A client end for a `fuchsia.driver.framework/NodeController`, returned by [`Node::add_child`]
/// and [`Node::add_owned_child`].
pub type NodeControllerClientEnd = ClientEnd<fdf::NodeControllerMarker>;

/// Offer types accepted by [`NodeBuilder::add_offer`] and
/// [`crate::testing::harness::TestHarness::add_offer`].
///
/// Implemented for both `fidl_next_fuchsia_driver_framework::Offer` and the legacy
/// `fidl_fuchsia_driver_framework::Offer` during the soft transition to `fidl_next`.
pub trait IntoOffer {
    /// Converts the offer into its `fidl_next` representation.
    fn into_offer(self) -> df_next::Offer;
}

impl IntoOffer for df_next::Offer {
    fn into_offer(self) -> df_next::Offer {
        self
    }
}

impl IntoOffer for fdf::Offer {
    fn into_offer(self) -> df_next::Offer {
        crate::testing::harness::convert::convert_df_offer(self)
    }
}

/// Child node arguments accepted by [`Node::add_child`] and [`Node::add_owned_child`].
///
/// Implemented for both `fidl_next_fuchsia_driver_framework::NodeAddArgs` and the legacy
/// `fidl_fuchsia_driver_framework::NodeAddArgs` during the soft transition to `fidl_next`.
pub trait IntoNodeAddArgs {
    /// Converts the arguments into their `fidl_next` representation.
    fn into_node_add_args(self) -> df_next::NodeAddArgs;
}

impl IntoNodeAddArgs for df_next::NodeAddArgs {
    fn into_node_add_args(self) -> df_next::NodeAddArgs {
        self
    }
}

impl IntoNodeAddArgs for fdf::NodeAddArgs {
    fn into_node_add_args(self) -> df_next::NodeAddArgs {
        crate::testing::harness::convert::convert_node_add_args(self)
    }
}

/// Holds on to a `fuchsia.driver.framework/Node` client and provides simplified methods for adding
/// child nodes.
///
/// The `fidl_next` client dispatcher is spawned lazily on the first call to [`Node::client`],
/// [`Node::add_child`], or [`Node::add_owned_child`], so drivers that only hold the node handle
/// to stay alive neither require an active `fuchsia_async` executor at construction nor spawn a
/// background dispatcher task, and dropping an unspawned `Node` closes its channel synchronously.
pub struct Node {
    client_end: Mutex<Option<fidl_next::ClientEnd<df_next::Node>>>,
    client: OnceLock<fidl_next::Client<df_next::Node>>,
}

impl Node {
    /// Adds an owned child node to this node and returns the client ends for its
    /// `Node` and `NodeController`. Use a [`NodeBuilder`] to create the `args` argument.
    ///
    /// If you don't need the `NodeController`, it is safe to drop it, but the node will be removed
    /// if the client end for the `Node` is dropped.
    ///
    /// Logs an error message and returns [`Status::INTERNAL`] if there's an error adding the
    /// child node.
    pub async fn add_owned_child(
        &self,
        args: impl IntoNodeAddArgs,
    ) -> Result<(NodeClientEnd, NodeControllerClientEnd), Status> {
        let (child_controller, child_controller_server) =
            fidl_next::fuchsia::create_channel::<df_next::NodeController>();
        let (child_node, child_node_server) = fidl_next::fuchsia::create_channel::<df_next::Node>();
        self.client()
            .add_child(args.into_node_add_args(), child_controller_server, Some(child_node_server))
            .await
            .map_err(|err| {
                error!("transport error trying to create child node: {err}");
                Status::INTERNAL
            })?
            .map_err(|err| {
                error!("failed to create child node: {err:?}");
                Status::INTERNAL
            })?;
        Ok((
            ClientEnd::new(child_node.into_untyped()),
            ClientEnd::new(child_controller.into_untyped()),
        ))
    }

    /// Adds a child node to this node and returns the client end for its
    /// `NodeController`. Use a [`NodeBuilder`] to create the `args` argument.
    ///
    /// If you don't need the `NodeController`, it is safe to drop it. The driver runtime will
    /// attempt to find a driver to bind the node to.
    ///
    /// Logs an error message and returns [`Status::INTERNAL`] if there's an error adding the
    /// child node.
    pub async fn add_child(
        &self,
        args: impl IntoNodeAddArgs,
    ) -> Result<NodeControllerClientEnd, Status> {
        let (child_controller, child_controller_server) =
            fidl_next::fuchsia::create_channel::<df_next::NodeController>();
        self.client()
            .add_child(
                args.into_node_add_args(),
                child_controller_server,
                None::<fidl_next::ServerEnd<df_next::Node>>,
            )
            .await
            .map_err(|err| {
                error!("transport error trying to create child node: {err}");
                Status::INTERNAL
            })?
            .map_err(|err| {
                error!("failed to create child node: {err:?}");
                Status::INTERNAL
            })?;
        Ok(ClientEnd::new(child_controller.into_untyped()))
    }

    /// Accesses the underlying `fidl_next` `Node` client, spawning its client dispatcher on the
    /// first call.
    pub fn client(&self) -> &fidl_next::Client<df_next::Node> {
        self.client.get_or_init(|| {
            self.client_end.lock().take().expect("Node client_end already taken").spawn()
        })
    }
}

impl From<fidl_next::Client<df_next::Node>> for Node {
    fn from(value: fidl_next::Client<df_next::Node>) -> Self {
        Self { client_end: Mutex::new(None), client: OnceLock::from(value) }
    }
}

impl From<fidl_next::ClientEnd<df_next::Node>> for Node {
    fn from(value: fidl_next::ClientEnd<df_next::Node>) -> Self {
        Self { client_end: Mutex::new(Some(value)), client: OnceLock::new() }
    }
}

impl From<ClientEnd<fdf::NodeMarker>> for Node {
    fn from(value: ClientEnd<fdf::NodeMarker>) -> Self {
        Self::from(fidl_next::ClientEnd::<df_next::Node>::from_untyped(value.into_channel()))
    }
}

impl From<fdf::NodeProxy> for Node {
    fn from(value: fdf::NodeProxy) -> Self {
        let channel = value.into_channel().expect("node proxy must be unique").into_zx_channel();
        Self::from(fidl_next::ClientEnd::<df_next::Node>::from_untyped(channel))
    }
}

/// A builder for adding a child node to an existing [`Node`].
pub struct NodeBuilder(fdf::NodeAddArgs);

impl NodeBuilder {
    /// Creates a new [`NodeBuilder`] with the given `node_name` already set.
    pub fn new(node_name: impl Into<String>) -> Self {
        Self(fdf::NodeAddArgs { name: Some(node_name.into()), ..Default::default() })
    }

    /// Adds a property to the node. The `key` argument is something that can convert to a
    /// [`String`]. The `value` argument is something that can convert into a [`PropertyValue`],
    /// which includes strings, [`u32`] integers, and [`bool`] values.
    pub fn add_property(mut self, key: impl Into<String>, value: impl Into<PropertyValue>) -> Self {
        let key = key.into();
        let value =
            crate::testing::harness::convert::convert_property_value_to_legacy(value.into().0);
        self.0.properties2.get_or_insert_with(Vec::new).push(fdf::NodeProperty2 { key, value });
        self
    }

    /// Adds a service offer to the node. The `offer` can be built with the
    /// [`ServiceOffer`] builder.
    pub fn add_offer(mut self, offer: impl IntoOffer) -> Self {
        self.0
            .offers2
            .get_or_insert_with(Vec::new)
            .push(crate::testing::harness::convert::convert_df_offer_to_legacy(offer.into_offer()));
        self
    }

    /// Sets the devfs arguments for the child node.
    pub fn devfs_args(mut self, devfs_args: df_next::DevfsAddArgs) -> Self {
        self.0.devfs_args =
            Some(crate::testing::harness::convert::convert_devfs_add_args_to_legacy(devfs_args));
        self
    }

    /// Exports the child node to devfs under `/dev/class/{class_name}` using the given
    /// `fuchsia.device.fs/Connector` client channel.
    pub fn add_devfs_connector(
        mut self,
        class_name: impl Into<String>,
        connector: zx::Channel,
    ) -> Self {
        self.0.devfs_args = Some(fdf::DevfsAddArgs {
            connector: Some(ClientEnd::new(connector)),
            class_name: Some(class_name.into()),
            ..Default::default()
        });
        self
    }

    /// Triggers the callback if |condition| is true.
    pub fn pipe_if<F>(self, condition: bool, callback: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        if condition { callback(self) } else { self }
    }

    /// Triggers the callback if |value| has a some value in it.
    pub fn pipe_opt<T, F>(self, value: Option<T>, callback: F) -> Self
    where
        F: FnOnce(Self, T) -> Self,
    {
        if let Some(value) = value { callback(self, value) } else { self }
    }

    /// Finalize the construction of the node for use with [`Node::add_child`] or
    /// [`Node::add_owned_child`].
    pub fn build(self) -> fdf::NodeAddArgs {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_from_client_end_drops_synchronously_without_executor() {
        let (client_end, server_end) = fidl_next::fuchsia::create_channel::<df_next::Node>();
        let server_channel = server_end.into_untyped();
        let node = Node::from(client_end);
        assert!(
            server_channel
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                .is_err()
        );
        drop(node);
        assert_eq!(
            server_channel
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::CHANNEL_PEER_CLOSED),
        );
    }

    #[test]
    fn node_builder_soft_transition_round_trip() {
        let (connector, _server) = zx::Channel::create();
        let next_offer =
            df_next::Offer::ZirconTransport(fidl_next_fuchsia_component_decl::Offer::Service(
                fidl_next_fuchsia_component_decl::OfferService {
                    source_name: Some("test.Service".to_string()),
                    target_name: Some("test.Service".to_string()),
                    ..Default::default()
                },
            ));
        let mut args: fdf::NodeAddArgs = NodeBuilder::new("child")
            .add_property("key", "value")
            .add_offer(next_offer)
            .add_devfs_connector("block", connector)
            .build();
        assert_eq!(args.name.as_deref(), Some("child"));
        assert_eq!(args.devfs_args.as_ref().and_then(|d| d.class_name.as_deref()), Some("block"));

        // Existing callers that mutate legacy `devfs_args` directly continue to compile.
        let (legacy_connector, _legacy_server) = zx::Channel::create();
        args.devfs_args = Some(fdf::DevfsAddArgs {
            connector: Some(ClientEnd::new(legacy_connector)),
            class_name: Some("legacy".to_string()),
            ..Default::default()
        });
        let converted = args.into_node_add_args();
        assert_eq!(converted.name.as_deref(), Some("child"));
        assert_eq!(
            converted.devfs_args.as_ref().and_then(|d| d.class_name.as_deref()),
            Some("legacy")
        );
        assert_eq!(converted.offers2.as_ref().map(Vec::len), Some(1));
        assert_eq!(converted.properties2.as_ref().map(Vec::len), Some(1));

        // New `NodeBuilder::devfs_args` accepting `fidl_next` `DevfsAddArgs` also round-trips.
        let (next_connector, _next_server) =
            fidl_next::fuchsia::create_channel::<fidl_next_fuchsia_device_fs::Connector>();
        let next_args = NodeBuilder::new("next-devfs")
            .devfs_args(DevfsAddArgs {
                connector: Some(next_connector),
                class_name: Some("next".to_string()),
                ..Default::default()
            })
            .build()
            .into_node_add_args();
        assert_eq!(
            next_args.devfs_args.as_ref().and_then(|d| d.class_name.as_deref()),
            Some("next")
        );
    }
}
