// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::collections::BTreeMap;
use std::num::NonZeroU16;

use assembly_container::WalkPaths;
use camino::Utf8PathBuf;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::FeatureSetLevel;
use crate::common::option_path_schema;

/// Platform configuration options for recovery.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema, WalkPaths)]
#[serde(default, deny_unknown_fields)]
pub struct RecoveryConfig {
    /// Include the factory-reset-trigger package, and configure it using the given file.
    ///
    /// This is a a map of channel names to indices, when the current OTA
    /// channel matches one of the names in the file, if a stored index is less
    /// than the index value in the file, a factory reset is triggered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub factory_reset_trigger_config: Option<BTreeMap<String, i32>>,

    /// Which system_recovery implementation to include
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_recovery: Option<SystemRecovery>,

    /// The path to the logo for the recovery process to use.
    ///
    /// This must be a rive file (.riv).
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<Utf8PathBuf>,

    /// The path to the instructions to display.
    ///
    /// This file must be raw text for displaying.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Utf8PathBuf>,

    /// Perform a managed-mode check before doing an FDR.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub check_for_managed_mode: bool,
}

impl RecoveryConfig {
    /// Returns true if the configuration includes the `factory_reset` component.
    pub fn has_factory_reset(&self, feature_set_level: FeatureSetLevel) -> bool {
        // factory_reset is required by the standard feature set level, and when system_recovery
        // is enabled.
        feature_set_level == FeatureSetLevel::Standard || self.system_recovery.is_some()
    }
}

/// Which system recovery implementation to include in the image
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema, WalkPaths)]
#[serde(rename_all = "snake_case")]
pub enum SystemRecovery {
    Fdr,
    Android(AndroidRecoveryConfig),
    Bootfs(BootfsRecoveryConfig),
}

/// Details of Android recovery if it is selected.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema, WalkPaths)]
#[serde(default, deny_unknown_fields)]
pub struct AndroidRecoveryConfig {
    /// Enable touch screen input in recovery UI.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub touch_screen_enabled: bool,

    /// Vertical margin in pixels applied to the recovery UI. Defaults to 0 when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vertical_margin: Option<NonZeroU16>,

    /// Pre-rendered localized grayscale PNG text strips for Android recovery UI.
    #[walk_paths]
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub localized_text_images: LocalizedTextImages,
}

/// Pre-rendered AOSP recovery text-image PNG strips for Android recovery UI.
///
/// Each field accepts an 8-bit grayscale, non-interlaced PNG strip produced by
/// AOSP's `RecoveryImageGenerator`, containing vertically stacked locale blocks
/// with inline pixel-row headers. Omitted, missing, or unmatched status strips
/// fall back to built-in English text at runtime; localized menus fall back to
/// English as a whole if any strip is missing, overflows, or mixes languages.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, JsonSchema, WalkPaths)]
#[serde(default, deny_unknown_fields)]
pub struct LocalizedTextImages {
    /// Localized strip for the "Erasing" status message.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub erasing: Option<Utf8PathBuf>,

    /// Localized strip for the "Error!" status message.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Utf8PathBuf>,

    /// Localized strip for the boot-failure wipe-data menu header.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wipe_data_menu_header: Option<Utf8PathBuf>,

    /// Localized strip for the "Try again" menu item.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub try_again: Option<Utf8PathBuf>,

    /// Localized strip for the "Factory data reset" menu item.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub factory_data_reset: Option<Utf8PathBuf>,

    /// Localized strip for the wipe-data confirmation header.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wipe_data_confirmation: Option<Utf8PathBuf>,

    /// Localized strip for the "Cancel" wipe-data menu item.
    #[schemars(schema_with = "option_path_schema")]
    #[walk_paths]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancel_wipe_data: Option<Utf8PathBuf>,
}

/// Details of bootfs recovery if it is selected
// Avoid using Default trait since product_component_url is required.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema, WalkPaths)]
#[serde(rename_all = "snake_case")]
pub struct BootfsRecoveryConfig {
    /// Url of the product-provided bootfs recovery component
    pub product_component_url: String,

    /// Don't start on startup
    #[serde(default)] // Default to false.
    #[serde(skip_serializing_if = "crate::common::is_default")]
    pub disable_eager_startup: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use assembly_container::FileType;
    use serde_json::json;

    #[test]
    fn test_default_serialization_recovery_config() {
        crate::common::tests::assert_default_serializes_to_from_empty::<RecoveryConfig>();
    }

    #[test]
    fn test_default_serialization_android_recovery_config() {
        crate::common::tests::assert_default_serializes_to_from_empty::<AndroidRecoveryConfig>();
    }

    #[test]
    fn test_default_serialization_localized_text_images() {
        crate::common::tests::assert_default_serializes_to_from_empty::<LocalizedTextImages>();
    }

    // Guards `#[walk_paths]` propagation from `RecoveryConfig` through
    // `SystemRecovery::Android` into `LocalizedTextImages` so assembly rewrites
    // and stages every configured strip path.
    #[test]
    fn test_recovery_config_walk_paths() {
        let mut config = RecoveryConfig {
            system_recovery: Some(SystemRecovery::Android(AndroidRecoveryConfig {
                localized_text_images: LocalizedTextImages {
                    erasing: Some("src/erasing_text.png".into()),
                    error: Some("src/error_text.png".into()),
                    wipe_data_menu_header: Some("src/wipe_data_menu_header_text.png".into()),
                    try_again: Some("src/try_again_text.png".into()),
                    factory_data_reset: Some("src/factory_data_reset_text.png".into()),
                    wipe_data_confirmation: Some("src/wipe_data_confirmation_text.png".into()),
                    cancel_wipe_data: Some("src/cancel_wipe_data_text.png".into()),
                },
                ..Default::default()
            })),
            ..Default::default()
        };
        let mut paths = Vec::new();
        config
            .walk_paths_with_dest(
                &mut |path: &mut Utf8PathBuf, dest: Utf8PathBuf, file_type: FileType| {
                    paths.push((path.clone(), dest, file_type));
                    Ok(())
                },
                "dest".into(),
            )
            .unwrap();
        assert_eq!(
            paths,
            vec![
                (
                    "src/erasing_text.png".into(),
                    "dest/system_recovery/Android/localized_text_images/erasing".into(),
                    FileType::Unknown,
                ),
                (
                    "src/error_text.png".into(),
                    "dest/system_recovery/Android/localized_text_images/error".into(),
                    FileType::Unknown,
                ),
                (
                    "src/wipe_data_menu_header_text.png".into(),
                    "dest/system_recovery/Android/localized_text_images/wipe_data_menu_header"
                        .into(),
                    FileType::Unknown,
                ),
                (
                    "src/try_again_text.png".into(),
                    "dest/system_recovery/Android/localized_text_images/try_again".into(),
                    FileType::Unknown,
                ),
                (
                    "src/factory_data_reset_text.png".into(),
                    "dest/system_recovery/Android/localized_text_images/factory_data_reset".into(),
                    FileType::Unknown,
                ),
                (
                    "src/wipe_data_confirmation_text.png".into(),
                    "dest/system_recovery/Android/localized_text_images/wipe_data_confirmation"
                        .into(),
                    FileType::Unknown,
                ),
                (
                    "src/cancel_wipe_data_text.png".into(),
                    "dest/system_recovery/Android/localized_text_images/cancel_wipe_data".into(),
                    FileType::Unknown,
                ),
            ]
        );
    }

    #[test]
    fn test_recovery_config_with_bootfs() {
        let config = RecoveryConfig {
            system_recovery: Some(SystemRecovery::Bootfs(BootfsRecoveryConfig {
                product_component_url: "url".into(),
                disable_eager_startup: true,
            })),
            ..Default::default()
        };
        let serialized = serde_json::to_value(&config).expect("serialization failed");
        let deserialized: RecoveryConfig =
            serde_json::from_value(serialized).expect("deserialization failed");
        assert_eq!(config, deserialized);
    }

    #[test]
    fn test_bootfs_recovery_config_defaults() {
        // BootfsRecoveryConfig doesn't implement Default, but we can test that
        // the fields with defaults are handled correctly when missing from JSON.
        let product_component_url = "fuchsia-pkg://fuchsia.com/recovery#meta/recovery.cm";
        let json = json!({
            "product_component_url": product_component_url
        });
        let config: BootfsRecoveryConfig =
            serde_json::from_value(json).expect("deserialization failed");

        assert_eq!(config.product_component_url, product_component_url);
        assert!(!config.disable_eager_startup); // Default is false.
    }

    #[test]
    fn test_recovery_config_check_for_managed_mode() {
        let config = RecoveryConfig { check_for_managed_mode: true, ..Default::default() };
        let serialized = serde_json::to_value(&config).expect("serialization failed");
        let deserialized: RecoveryConfig =
            serde_json::from_value(serialized).expect("deserialization failed");
        assert_eq!(config, deserialized);
    }
}
