// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use assembly_container::WalkPaths;
use camino::Utf8PathBuf;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU8;

const DEFAULT_MAX_PREVIOUS_BOOTS: NonZeroU8 = NonZeroU8::MIN;

fn is_default_max_previous_boots(val: &NonZeroU8) -> bool {
    *val == DEFAULT_MAX_PREVIOUS_BOOTS
}

/// Configuration options for the forensics area.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema, WalkPaths)]
#[serde(default, deny_unknown_fields)]
pub struct ForensicsConfig {
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub feedback: FeedbackConfig,

    #[walk_paths]
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub cobalt: CobaltConfig,
}

/// Configuration options for the feedback configuration area.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FeedbackConfig {
    /// The disk size tier of the device. This affects report and snapshot persistence limits,
    /// as well as on-disk log buffer size.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub disk_size: DiskSize,

    /// Configuration options for persisted system logs across reboots.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub persisted_logs: PersistedLogsConfig,

    /// The URL of the component, if any, that exposes the fuchsia.feedback.DeviceIdProvider
    /// protocol and should be added to the core realm.
    ///
    /// Specifying this flag will tell Feedback to retrieve the device ID via the
    /// fuchsia.feedback.DeviceIdProvider FIDL protocol rather than using its local implementation.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub component_url_for_remote_feedback_id: FeedbackIdComponentUrl,

    /// Whether to include the last few kernel logs in the last reboot info.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub include_kernel_logs_in_last_reboot_info: bool,

    /// Configuration options for excluding items from snapshots.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub snapshot_exclusion: SnapshotExclusionConfig,

    /// How a device should interpret a spontaneous reboot, which occurs when a device did not cold
    /// boot and the kernel and bootloader cannot determine why a device shutdown (in other words,
    /// the Zircon reboot reason is "UNKNOWN").
    ///
    /// Note that this flag will only be used as the reboot reason for spontaneous reboots. For
    /// non-spontaneous reboots, other signals will be available and will be used to determine the
    /// reboot reason.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub spontaneous_reboot_reason: SpontaneousRebootReason,

    /// Whether the device on which this product runs supports user-initiated poweroffs.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub supports_user_initiated_poweroffs: bool,
}

/// Configuration options for persisted system logs across reboots.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PersistedLogsConfig {
    /// The maximum number of previous boots for which system logs will be
    /// persisted. Must be between 1 and 9, inclusive. Defaults to 1.
    #[serde(skip_serializing_if = "is_default_max_previous_boots")]
    pub max_previous_boots: NonZeroU8,

    // TODO(https://fxbug.dev/540147629): Remove Option wrapper and fallback to
    // disk_size once all products set total_size_kib explicitly.
    /// The total size of persisted system logs in KiB. Must be at least 128.
    ///
    /// If `max_previous_boots` is greater than 1, the current boot and all
    /// retained previous boots share this budget. Otherwise, it only bounds
    /// the current boot's logs, and previous boot logs do not consume this
    /// budget. If unset, falls back to the size derived from `disk_size`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_size_kib: Option<u32>,
}

impl Default for PersistedLogsConfig {
    fn default() -> Self {
        Self { max_previous_boots: DEFAULT_MAX_PREVIOUS_BOOTS, total_size_kib: None }
    }
}

/// Configuration options for excluding items from snapshots.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SnapshotExclusionConfig {
    /// A list of annotations that should not be collected.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub excluded_annotations: Vec<String>,
}

/// Configuration options for the cobalt configuration area.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema, WalkPaths)]
#[serde(default, deny_unknown_fields)]
pub struct CobaltConfig {
    #[schemars(schema_with = "crate::option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<Utf8PathBuf>,
}

#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackIdComponentUrl {
    #[default]
    None,

    /// The URL of the component, if any, that connects the fuchsia.feedback.DeviceIdProvider and
    /// google.flashts.Reader protocols.
    FlashTs(String),

    /// The URL of the component, if any, that connects the fuchsia.feedback.DeviceIdProvider and
    /// fuchsia.sysinfo.SysInfo protocols.
    SysInfo(String),
}

#[derive(Copy, Clone, Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
// LINT.IfChange
#[serde(rename_all = "snake_case")]
pub enum SpontaneousRebootReason {
    #[default]
    Spontaneous,

    /// The spontaneous reboot is likely because of a user disconnecting, then reconnecting their
    /// device's power supply in rapid succession.
    BriefPowerLoss,

    /// The spontaneous reboot is likely because of a user triggering a hardware reset.
    HardReset,
}
// LINT.ThenChange(//src/developer/forensics/feedback/config.cc)

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DiskSize {
    #[default]
    Small,
    Medium,
    Large,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_forensics_config_default_serialization() {
        assert_eq!(
            serde_json::to_value(ForensicsConfig::default()).unwrap(),
            serde_json::json!({})
        );
        crate::common::tests::default_serialization_helper::<ForensicsConfig>();
    }

    #[test]
    fn test_feedback_config_default_serialization() {
        assert_eq!(serde_json::to_value(FeedbackConfig::default()).unwrap(), serde_json::json!({}));
        crate::common::tests::default_serialization_helper::<FeedbackConfig>();
    }

    #[test]
    fn test_persisted_logs_config_default_serialization() {
        assert_eq!(
            serde_json::to_value(PersistedLogsConfig::default()).unwrap(),
            serde_json::json!({})
        );
        crate::common::tests::default_serialization_helper::<PersistedLogsConfig>();
    }
}
