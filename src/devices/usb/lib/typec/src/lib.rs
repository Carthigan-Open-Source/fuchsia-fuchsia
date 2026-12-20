// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hardware-agnostic USB Type-C CC decoding and port state machine.
//!
//! | TCPC driver's role | Item |
//! | :-- | :-- |
//! | Configures | [`TypecConfig`]: timings, [`PortType`], feature flags |
//! | Implements | [`PortController`]: port controller hardware operations (`&mut self`) |
//! | Implements | [`Typec`]: partner callbacks (receiving [`AttachInfo`] on attach) |
//! | Implements | [`IrqHandler`]: optional high-priority interrupt handler on [`PortHandle`]'s IRQ lane |
//! | Drives | [`TypecPort`]: single-owner `&mut self` engine, timers, and snapshots |
//! | Spawns | [`PortHandle`] / [`spawn_port`] / [`PortActorSetup`]: optional single-task actor shell |
//! | Reports | [`CcStatus`] and [`RoleControl`]: CC line state and presented terminations |

mod actor;
mod cc;
mod engine;
mod error;
mod inspect;
mod port;
mod power;
mod runner;
mod source;
mod state;
mod timer;
mod typec;

pub use actor::{
    IrqHandler, PortActorSetup, PortHandle, PortStatusReader, spawn_port, spawn_port_with,
};
pub use cc::{Accessory, CcPinState, CcStatus, CcTermination, PowerRole, RoleControl, RpValue};
pub use engine::TypecPort;
pub use error::{Error, Result};
pub use fidl_next_fuchsia_hardware_usb_connector::Orientation;
pub use port::{
    AttachInfo, DebounceDirection, PortType, TryRole, TypecConfig, TypecInspectSnapshot,
    TypecState, TypecStatus,
};
pub use timer::{EnableStatus, PendingTimer, TimerOutcome};
pub use typec::{DisableReason, PortController, Typec};

/// Test synchronization helpers for [`PortHandle`].
pub mod testing {
    pub use crate::actor::testing::PortTestExt;
}

#[cfg(test)]
mod tests;
