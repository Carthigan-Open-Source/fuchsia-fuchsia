// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use derivative::Derivative;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Platform configuration options for the starnix area.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PlatformStarnixConfig {
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enabled: bool,

    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enable_android_support: bool,

    /// If true, starnix_kernel will do an operation to prefetch its binary into memory before
    /// starting up. This is a strategy to mitigate execution delays from demand paging. See
    /// https://fxbug.dev/515805843
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub prefetch_kernel: bool,

    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub socket_mark: SocketMarkTreatment,

    // Whether the network manager feature should be enabled.
    // Should be enabled alongside `SocketMarkTreatment` and
    // the `include_socket_proxy` assembly argument.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub network_manager: NetworkManagerTreatment,

    // Enables exposing the wakeup test ioctl device to userspace. This is used
    // for testing wakeup latency.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub enable_wakeup_test: bool,

    /// Whether `remotevol` mounts the Fxfs volume in-process rather than over FIDL.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub remotevol_in_process: bool,

    /// Optional absolute `fuchsia-pkg://` component URL of the `starnix_kernel` component
    /// launched by `starnix_runner`.
    ///
    /// When omitted, `starnix_runner` launches its default subpackaged kernel
    /// (`"starnix_kernel#meta/starnix_kernel.cm"`). Products can override this with a
    /// product-provided `fuchsia-pkg://` component URL (for example, a vendor-specific
    /// `starnix_kernel` package) without replacing `starnix_runner`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_url: Option<String>,

    /// Optional list of FIDL service capability names exposed by board/product drivers (from
    /// `#boot-drivers`, `#base-drivers`, and `#full-drivers` on eng builds) to merge into the
    /// `starnix-vendor-driver-services` dictionary and route to Starnix kernels.
    ///
    /// Custom `starnix_kernel` manifests can then `use` these services via
    /// `from: "parent/starnix-vendor-driver-services"` without modifying public `.cml` manifests.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub vendor_driver_services: Vec<String>,
}

/// How starnix treats socket marks.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema, Derivative)]
#[derivative(Default)]
#[serde(rename_all = "snake_case")]
pub enum SocketMarkTreatment {
    /// Marks are propagated to the networking stack.
    #[derivative(Default)]
    SharedWithNetstack,
}

/// Whether the network manager feature should be included in the Starnix container.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema, Derivative)]
#[derivative(Default)]
#[serde(rename_all = "snake_case")]
pub enum NetworkManagerTreatment {
    /// Do not include the network manager feature.
    Disabled,
    /// Include the network manager feature.
    #[derivative(Default)]
    Enabled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_starnix_config_defaults() {
        let original = PlatformStarnixConfig::default();
        let serialized = serde_json::to_value(&original).expect("serialization failed");
        assert_eq!(serialized, json!({}));
        let deserialized: PlatformStarnixConfig =
            serde_json::from_value(serialized).expect("deserialization failed");
        assert_eq!(original, deserialized);
    }

    #[test]
    fn test_starnix_config_kernel_url_and_vendor_driver_services() {
        let json = json!({
            "enabled": true,
            "kernel_url": "fuchsia-pkg://fuchsia.com/vendor_starnix_kernel#meta/starnix_kernel.cm",
            "vendor_driver_services": [
                "fuchsia.vendor.foo.Service",
                "fuchsia.vendor.bar.Service",
            ],
        });
        let config: PlatformStarnixConfig =
            serde_json::from_value(json.clone()).expect("deserialization failed");
        assert!(config.enabled);
        assert_eq!(
            config.kernel_url.as_deref(),
            Some("fuchsia-pkg://fuchsia.com/vendor_starnix_kernel#meta/starnix_kernel.cm")
        );
        assert_eq!(
            config.vendor_driver_services,
            vec!["fuchsia.vendor.foo.Service", "fuchsia.vendor.bar.Service"]
        );

        let serialized = serde_json::to_value(&config).expect("serialization failed");
        assert_eq!(serialized, json);
    }
}
