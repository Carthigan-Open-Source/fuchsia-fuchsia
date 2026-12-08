// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared test fakes for `fuchsia.power.broker` FIDL protocols.
//!
//! This crate provides in-process servers for testing components that interact with Fuchsia Power
//! Broker without spinning up the full Power Broker component:
//!
//! - [`FakeTopology`] and [`FakeElement`]: serve `Topology::AddElement` and `Topology::Lease` with
//!   explicit test-driven power level transitions, plus optional manual `LeaseToken` satisfaction
//!   and drop waiting (see [`FakeTopology::with_auto_satisfy_leases`]).
//! - [`FakeElementControl`] and [`BasicElementRunner`]: serve `ElementControl` and `ElementRunner`.
//! - [`FakeLessor`] and [`FakeLeaseControl`]: serve standalone or element-attached `Lessor` and
//!   hanging-get `LeaseControl` channels.
//! - [`FakeElementInfoProvider`] and [`FakeStatus`]: serve `ElementInfoProviderService` and
//!   hanging-get / FIFO-queued `Status` channels.
//!
//! # Example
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

#![deny(clippy::await_holding_lock)]

mod element_control;
mod element_info_provider;
mod lessor;
mod runner;
mod status;
mod topology;

pub use element_control::{
    DependencyError, DependencyFilter, DependencyTokenError, FakeElementControl,
    RecordedLevelDependency,
};
pub use element_info_provider::FakeElementInfoProvider;
pub use lessor::{FakeLeaseControl, FakeLessor};
pub use runner::BasicElementRunner;
pub use status::FakeStatus;
pub use topology::{DirectLeaseRecord, FakeElement, FakeTopology, RecordedLeaseDependency};
