// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hardware-agnostic USB Type-C Port Manager (TCPM) CC decoding and port state machine.
//!
//! | TCPC driver's role | Item |
//! | :-- | :-- |
//! | Implements | [`PortController`]: port controller hardware operations |
//! | Implements | [`Typec`]: partner callbacks |
//! | Configures | [`TypecConfig`]: timing, retry backoff, initial [`PortType`], and feature flags |
//! | Embeds | [`TypecPort`]: synchronized port state and actor scope |
//! | Calls | [`TypecExt`]: events, queries, and Inspect diagnostics |
//! | Reports | [`CcStatus`] and [`RoleControl`]: CC line state and presented terminations |

mod actor;
mod cc;
mod inspect;
mod port;
mod power;
mod runner;
mod source;
mod state;
mod typec;

pub use cc::{Accessory, CcPinState, CcStatus, CcTermination, PowerRole, RoleControl, RpValue};
pub use fidl_next_fuchsia_hardware_usb_connector::Orientation;
pub use port::{
    AttachInfo, DebounceDirection, PortType, RecoveryConfig, TryRole, TypecConfig, TypecPort,
    TypecState, TypecStatus,
};
pub use typec::{DisableReason, PortController, Typec, TypecExt};

/// Test-only helpers for synchronizing with a [`TypecPort`] actor.
pub mod testing {
    pub use crate::typec::TypecTestExt;
}

#[cfg(test)]
mod tests;
