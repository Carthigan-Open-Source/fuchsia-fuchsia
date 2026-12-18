// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

pub mod direct_input;
mod input_device;
mod input_event_relay;
mod input_file;
mod lid_touch_gate;

pub mod test_injection;
pub mod uinput;

pub const RELAY_MINOR_RANGE: std::ops::Range<u32> = 0..64;
pub const DIRECT_INPUT_MINOR_RANGE: std::ops::Range<u32> = 64..128;

pub use direct_input::{ButtonShortcutProcessor, DirectInputManager, query_ownership_event};
pub use input_device::*;
pub use input_event_relay::*;
pub use input_file::*;
pub use lid_touch_gate::{LidTouchGateArgError, LidTouchGateConfig, parse_lid_touch_gate_args};
pub use test_injection::{InputDeviceRegistry, serve_input_device_registry};

use fidl_fuchsia_ui_views as fuiviews;
use starnix_core::task::Kernel;
use std::sync::Arc;

/// Helper to obtain or initialize the shared `DirectInputManager` for a `Kernel`.
///
/// `view_ref` is only used when the manager is created by this call.
pub fn get_or_init_direct_input(
    kernel: &Kernel,
    view_ref: Option<fuiviews::ViewRef>,
) -> Arc<DirectInputManager> {
    get_or_init_direct_input_with_lid_gate(kernel, view_ref, LidTouchGateConfig::default())
}

/// Like [`get_or_init_direct_input`], configuring lid-switch-based touch gating for direct input
/// and any [`InputEventsRelay`] attached to the returned manager.
pub fn get_or_init_direct_input_with_lid_gate(
    kernel: &Kernel,
    view_ref: Option<fuiviews::ViewRef>,
    lid_gate_config: LidTouchGateConfig,
) -> Arc<DirectInputManager> {
    (*kernel.expando.get_or_init(|| {
        DirectInputManager::connect_and_start_with_lid_gate(
            kernel.weak_self.clone(),
            None,
            view_ref,
            lid_gate_config,
        )
    }))
    .clone()
}
