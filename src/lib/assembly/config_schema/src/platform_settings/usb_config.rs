// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Platform configuration options for usb.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct UsbConfig {
    /// Set this if the platform has a USB peripheral device that needs to be configured.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub peripheral: UsbPeripheralConfig,

    /// Set this to `true` to enable the USB policy and health services.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_policy: Option<bool>,
}

/// Configure how the USB peripheral subsystem should work.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct UsbPeripheralConfig {
    /// Optional list of functions that will be published by the USB peripheral driver
    /// on boards that provide `fuchsia::usb_peripheral_support`.
    ///
    /// Functions are validated for duplicates, compatibility with the product's
    /// `feature_set_level` and `build_type`, and supported multi-function composite
    /// PID combinations (`["cdc", "test"]`, `["cdc", "adb"]`,
    /// `["adb", "vsock_bridge"]`, `["cdc", "vsock_bridge"]`, `["cdc", "fastboot"]`,
    /// `["fastboot", "vsock_bridge"]`, `["cdc", "adb", "vsock_bridge"]`,
    /// `["cdc", "adb", "fastboot"]`, and `["cdc", "fastboot", "vsock_bridge"]`). On
    /// boards without `fuchsia::usb_peripheral_support`, assembly emits an empty
    /// function list and omits peripheral function bundles.
    ///
    /// See `UsbPeripheralFunction` for the supported functions and their eligibility.
    /// An explicit empty list (`[]`) disables all peripheral functions.
    /// If omitted, the platform selects defaults based on `build_type` and
    /// `feature_set_level`:
    /// - `user`: `[]` (no peripheral functions).
    /// - `userdebug` / `eng` on `utility` / `standard`: `["cdc", "vsock_bridge"]`.
    /// - `userdebug` / `eng` on `bootstrap` / `embeddable`: `["cdc"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub functions: Option<Vec<UsbPeripheralFunction>>,
}

/// Supported USB peripheral functions and their allowed `(feature_set_level, build_type)`
/// combinations:
/// - `adb`: `utility` / `standard` on `userdebug` / `eng`.
/// - `cdc`: `utility` / `standard` on all build types; `bootstrap` / `embeddable` on
///   `userdebug` / `eng`.
/// - `fastboot`: `utility` / `standard` on `userdebug` / `eng`.
/// - `vsock_bridge`: `utility` / `standard` on `userdebug` / `eng`.
/// - `rndis`: `utility` / `standard` on all build types; `bootstrap` / `embeddable` on
///   `userdebug` / `eng`.
/// - `test`: `utility` / `standard` on `eng`.
/// - `ums`: `utility` / `standard` on `eng`.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum UsbPeripheralFunction {
    Adb,
    Cdc,
    Fastboot,
    VsockBridge,
    Rndis,
    Test,
    Ums,
}

impl std::fmt::Display for UsbPeripheralFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UsbPeripheralFunction::Adb => write!(f, "adb"),
            UsbPeripheralFunction::Cdc => write!(f, "cdc"),
            UsbPeripheralFunction::Fastboot => write!(f, "fastboot"),
            UsbPeripheralFunction::VsockBridge => write!(f, "vsock_bridge"),
            UsbPeripheralFunction::Rndis => write!(f, "rndis"),
            UsbPeripheralFunction::Test => write!(f, "test"),
            UsbPeripheralFunction::Ums => write!(f, "ums"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_serialization_usb_config() {
        crate::common::tests::assert_default_serializes_to_from_empty::<UsbConfig>();
    }

    #[test]
    fn test_default_serialization_usb_peripheral_config() {
        crate::common::tests::assert_default_serializes_to_from_empty::<UsbPeripheralConfig>();
    }
}
