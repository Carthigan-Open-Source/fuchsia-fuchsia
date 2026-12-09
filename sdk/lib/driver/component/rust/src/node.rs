// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::sync::OnceLock;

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
pub type Offer = df_next::Offer;

/// A client end for a `fuchsia.driver.framework/Node`, returned by [`Node::add_owned_child`].
pub type NodeClientEnd = fidl_next::ClientEnd<df_next::Node>;

/// A client end for a `fuchsia.driver.framework/NodeController`, returned by [`Node::add_child`]
/// and [`Node::add_owned_child`].
pub type NodeControllerClientEnd = fidl_next::ClientEnd<df_next::NodeController>;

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
        args: df_next::NodeAddArgs,
    ) -> Result<(NodeClientEnd, NodeControllerClientEnd), Status> {
        let (child_controller, child_controller_server) =
            fidl_next::fuchsia::create_channel::<df_next::NodeController>();
        let (child_node, child_node_server) = fidl_next::fuchsia::create_channel::<df_next::Node>();
        self.client()
            .add_child(args, child_controller_server, Some(child_node_server))
            .await
            .map_err(|err| {
                error!("transport error trying to create child node: {err}");
                Status::INTERNAL
            })?
            .map_err(|err| {
                error!("failed to create child node: {err:?}");
                Status::INTERNAL
            })?;
        Ok((child_node, child_controller))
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
        args: df_next::NodeAddArgs,
    ) -> Result<NodeControllerClientEnd, Status> {
        let (child_controller, child_controller_server) =
            fidl_next::fuchsia::create_channel::<df_next::NodeController>();
        self.client()
            .add_child(args, child_controller_server, None::<fidl_next::ServerEnd<df_next::Node>>)
            .await
            .map_err(|err| {
                error!("transport error trying to create child node: {err}");
                Status::INTERNAL
            })?
            .map_err(|err| {
                error!("failed to create child node: {err:?}");
                Status::INTERNAL
            })?;
        Ok(child_controller)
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

/// A builder for adding a child node to an existing [`Node`].
pub struct NodeBuilder(df_next::NodeAddArgs);

impl NodeBuilder {
    /// Creates a new [`NodeBuilder`] with the given `node_name` already set.
    pub fn new(node_name: impl Into<String>) -> Self {
        Self(df_next::NodeAddArgs { name: Some(node_name.into()), ..Default::default() })
    }

    /// Adds a property to the node. The `key` argument is something that can convert to a
    /// [`String`]. The `value` argument is something that can convert into a [`PropertyValue`],
    /// which includes strings, [`u32`] integers, and [`bool`] values.
    pub fn add_property(mut self, key: impl Into<String>, value: impl Into<PropertyValue>) -> Self {
        let key = key.into();
        let value = value.into().0;
        self.0.properties2.get_or_insert_with(Vec::new).push(df_next::NodeProperty2 { key, value });
        self
    }

    /// Adds a service offer to the node. The `offer` can be built with the
    /// [`ServiceOffer`] builder.
    pub fn add_offer(mut self, offer: Offer) -> Self {
        self.0.offers2.get_or_insert_with(Vec::new).push(offer);
        self
    }

    /// Sets the devfs arguments for the child node.
    pub fn devfs_args(mut self, devfs_args: df_next::DevfsAddArgs) -> Self {
        self.0.devfs_args = Some(devfs_args);
        self
    }

    /// Exports the child node to devfs under `/dev/class/{class_name}` using the given
    /// `fuchsia.device.fs/Connector` client channel. Prefer FIDL service capabilities in new
    /// drivers.
    ///
    /// `class_name` must be declared via `capabilities[].devfs_class` in `.dml` (or
    /// `program.devfs_class_names` in raw `.cml`); when omitted entirely, `driver_manager`
    /// currently falls back to a transition allowlist for unmigrated drivers. Disallowed
    /// names (or nodes without an owning driver component) fail `Node.AddChild` with
    /// `fuchsia.driver.framework/NodeError.UNSUPPORTED_ARGS`, which [`Node::add_child`] and
    /// [`Node::add_owned_child`] log and map to [`Status::INTERNAL`].
    pub fn add_devfs_connector(
        mut self,
        class_name: impl Into<String>,
        connector: zx::Channel,
    ) -> Self {
        self.0.devfs_args = Some(df_next::DevfsAddArgs {
            connector: Some(fidl_next::ClientEnd::from_untyped(connector)),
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
    pub fn build(self) -> df_next::NodeAddArgs {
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
    fn node_builder_sets_fields() {
        let (connector, _server) = zx::Channel::create();
        let offer =
            df_next::Offer::ZirconTransport(fidl_next_fuchsia_component_decl::Offer::Service(
                fidl_next_fuchsia_component_decl::OfferService {
                    source_name: Some("test.Service".to_string()),
                    target_name: Some("test.Service".to_string()),
                    ..Default::default()
                },
            ));
        let args: df_next::NodeAddArgs = NodeBuilder::new("child")
            .add_property("key", "value")
            .add_offer(offer)
            .add_devfs_connector("block", connector)
            .build();
        assert_eq!(args.name.as_deref(), Some("child"));
        assert_eq!(args.devfs_args.as_ref().and_then(|d| d.class_name.as_deref()), Some("block"));
        assert_eq!(args.offers2.as_ref().map(Vec::len), Some(1));
        assert_eq!(args.properties2.as_ref().map(Vec::len), Some(1));

        let (next_connector, _next_server) =
            fidl_next::fuchsia::create_channel::<fidl_next_fuchsia_device_fs::Connector>();
        let next_args = NodeBuilder::new("next-devfs")
            .devfs_args(DevfsAddArgs {
                connector: Some(next_connector),
                class_name: Some("next".to_string()),
                ..Default::default()
            })
            .build();
        assert_eq!(
            next_args.devfs_args.as_ref().and_then(|d| d.class_name.as_deref()),
            Some("next")
        );
    }
}
