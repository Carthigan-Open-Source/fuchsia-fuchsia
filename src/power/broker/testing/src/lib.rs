// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared test fakes for `fuchsia.power.broker` FIDL protocols.
//!
//! This crate provides in-process servers for testing components that interact with Fuchsia Power
//! Broker without spinning up the full Power Broker component:
//!
//! - [`FakeTopology`], [`FakeTopologyBuilder`], and [`FakeElement`]: serve
//!   `Topology::AddElement` and `Topology::Lease` with explicit test-driven power level
//!   transitions, optional manual `LeaseToken` satisfaction and drop waiting
//!   ([`LeaseSatisfaction`]), and an opt-in permissive token mode
//!   ([`FakeTopologyBuilder::permissive`]) for tests that only exercise `Topology::Lease` with an
//!   external `DependencyToken`.
//! - [`FakeElementControl`] and [`BasicElementRunner`]: serve `ElementControl` (including opened
//!   `Status` channels) and `ElementRunner`.
//!
//! # Choosing Unit Fakes vs. Real Power Broker
//!
//! Use `power_broker_testing` for deterministic, in-process unit tests of how your component
//! interacts with Power Broker FIDL channels (schema construction, lease acquisition/drop,
//! `SetLevel` reactions, and error handling). If you need full multi-element dependency graph
//! propagation and broker arbitration, use the real Power Broker component in `RealmBuilder`
//! (`//src/power/testing/client/rust`).
//!
//! # Examples
//!
//! Driving an element runner:
//!
//! ```no_run
//! use fidl_fuchsia_power_broker as fpb;
//! use power_broker_testing::{BasicElementRunner, FakeTopology};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let (topology, proxy) = FakeTopology::spawn();
//! let (runner, runner_client) = BasicElementRunner::spawn();
//!
//! proxy
//!     .add_element(fpb::ElementSchema {
//!         element_name: Some("wake_element".to_string()),
//!         initial_current_level: Some(0),
//!         valid_levels: Some(vec![0, 1]),
//!         element_runner: Some(runner_client),
//!         ..Default::default()
//!     })
//!     .await?
//!     .map_err(|err| format!("{err:?}"))?;
//!
//! let element = topology.wait_for_element("wake_element").await;
//! element.set_level(1).await?;
//! runner.wait_for_level(1).await;
//! # Ok(())
//! # }
//! ```
//!
//! Testing a component that calls `Topology::Lease` with an external `DependencyToken`:
//!
//! ```no_run
//! use fidl_fuchsia_power_broker as fpb;
//! use power_broker_testing::FakeTopology;
//!
//! # async fn lease_example(dep_token: fpb::DependencyToken) -> Result<(), Box<dyn std::error::Error>> {
//! let (topology, proxy) = FakeTopology::builder().permissive().spawn();
//! let (client_lease, server_lease) = fpb::LeaseToken::create();
//! proxy
//!     .lease(fpb::LeaseSchema {
//!         lease_token: Some(server_lease),
//!         lease_name: Some("wake".to_string()),
//!         dependencies: Some(vec![fpb::LeaseDependency {
//!             requires_token: Some(dep_token),
//!             requires_level: Some(1),
//!             ..Default::default()
//!         }]),
//!         ..Default::default()
//!     })
//!     .await?
//!     .map_err(|err| format!("{err:?}"))?;
//! let record = topology.next_lease().await;
//! assert!(record.is_active());
//! drop(client_lease);
//! # Ok(())
//! # }
//! ```

#![deny(clippy::await_holding_lock)]

mod element_control;
mod runner;
mod status;
mod topology;

pub use element_control::{
    DependencyError, DependencyFilter, DependencyTokenError, FakeElementControl,
    RecordedLevelDependency,
};
pub use runner::BasicElementRunner;
pub use topology::{
    DirectLeaseRecord, FakeElement, FakeTopology, FakeTopologyBuilder, LeaseSatisfaction,
    RecordedLeaseDependency,
};
