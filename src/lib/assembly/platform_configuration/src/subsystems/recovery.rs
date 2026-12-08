// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::fs::File;

use crate::subsystems::prelude::*;
use anyhow::Context;
use assembly_config_capabilities::{Config, ConfigValueType};
use assembly_config_schema::platform_settings::recovery_config::{RecoveryConfig, SystemRecovery};
use assembly_constants::{BoardFeature, FileEntry, PackageDestination, PackageSetDestination};

pub(crate) struct RecoverySubsystem;

impl DefineSubsystemConfiguration<RecoveryConfig> for RecoverySubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        config: &RecoveryConfig,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let gendir = context.get_gendir().context("getting gen dir for recovery subsystem")?;

        if let Some(mapping) = &config.factory_reset_trigger_config {
            // If configuration is provided for the factory-reset-trigger component, include it
            // and the configuration in the build.

            builder.platform_bundle("factory_reset_trigger")?;

            let config = serde_json::json!({
                "version": "1",
                "content": {
                    "channel_indices": mapping
                }
            });

            let config_file_path = gendir.join("forced-fdr-channel-indices.config");
            let config_file = File::create(&config_file_path).with_context(|| {
                format!("Creating factory-reset-trigger config file: {config_file_path}")
            })?;
            serde_json::to_writer_pretty(config_file, &config).with_context(|| {
                format!("Writing factory-reset-trigger config file: {config_file_path}")
            })?;

            builder
                .package("factory-reset-trigger")
                .config_data(FileEntry {
                    source: config_file_path,
                    destination: "forced-fdr-channel-indices.config".into(),
                })
                .context("Adding factory-reset-trigger config data entry")?;
        }

        if config.has_factory_reset(*context.feature_set_level) {
            builder.platform_bundle("factory_reset")?;
        }

        if let Some(system_recovery) = &config.system_recovery {
            match system_recovery {
                SystemRecovery::Fdr => {
                    context
                        .ensure_feature_set_level(&[FeatureSetLevel::Utility], "System Recovery")?;
                    builder.platform_bundle("recovery_fdr")?;
                    configure_platform_system_recovery(context, config, builder)?;
                }
                SystemRecovery::Android(android_recovery_config) => {
                    context.ensure_feature_set_level(
                        &[FeatureSetLevel::Utility],
                        "Android System Recovery",
                    )?;
                    builder.platform_bundle("recovery_android")?;
                    if context.board_config.provides_feature(BoardFeature::UsbPeripheralSupport) {
                        builder.platform_bundle("usb_adb_function")?;
                        builder.platform_bundle("fastbootd_usb_support")?;
                    }
                    configure_platform_system_recovery(context, config, builder)?;
                    builder.set_config_capability(
                        "fuchsia.adb.IsRecovery",
                        Config::new(ConfigValueType::Bool, true.into()),
                    )?;
                    builder.set_config_capability(
                        "fuchsia.fastboot.UseAndroidBcb",
                        Config::new(ConfigValueType::Bool, true.into()),
                    )?;
                    builder.set_config_capability(
                        "fuchsia.recovery.android.TouchScreenEnabled",
                        Config::new(
                            ConfigValueType::Bool,
                            android_recovery_config.touch_screen_enabled.into(),
                        ),
                    )?;
                    let vertical_margin = match (
                        android_recovery_config.vertical_margin,
                        android_recovery_config.top_margin,
                    ) {
                        (Some(_), Some(_)) => {
                            anyhow::bail!(
                                "Cannot set both vertical_margin and deprecated top_margin"
                            )
                        }
                        (Some(margin), None) | (None, Some(margin)) => margin.get(),
                        (None, None) => 0,
                    };
                    builder.set_config_capability(
                        "fuchsia.recovery.android.VerticalMargin",
                        Config::new(ConfigValueType::Uint16, vertical_margin.into()),
                    )?;
                }
                SystemRecovery::Bootfs(_) => {
                    // Handled in `BootstrapSubsystem` so a single subsystem owns the `bootstrap`
                    // compiled package.
                }
            }
        }

        // system-recovery-fdr needs to know the board's display rotation so that it can
        // appropriately display the logo.
        //
        // This needs to always be set, in case recovery is being added by products directly,
        // and not via assembly.
        if let Some(display_rotation) = &context.board_config.platform.graphics.display.rotation {
            builder.set_config_capability(
                "fuchsia.recovery.DisplayRotation",
                Config::new(
                    ConfigValueType::Uint16,
                    u16::try_from(*display_rotation)
                        .context("converting 'display_rotation' to 16-bits")?
                        .into(),
                ),
            )?;
        } else {
            builder
                .set_config_capability("fuchsia.recovery.DisplayRotation", Config::new_void())?;
        }
        Ok(())
    }
}

/// Helper function to configure platform-provided system recovery
fn configure_platform_system_recovery(
    context: &ConfigurationContext<'_>,
    config: &RecoveryConfig,
    builder: &mut dyn ConfigurationBuilder,
) -> anyhow::Result<()> {
    // Create the recovery domain configuration package
    let directory = builder
        .add_domain_config(PackageSetDestination::Blob(PackageDestination::SystemRecoveryConfig))
        .directory("system-recovery-config");

    let logo_source = if let Some(logo) = &config.logo {
        logo.clone()
    } else {
        context.get_resource("fuchsia-logo.riv")
    };
    directory
        .entry(FileEntry { source: logo_source, destination: "logo.riv".to_owned() })
        .context("Adding logo to system-recovery-config")?;

    if let Some(instructions_source) = &config.instructions {
        directory
            .entry(FileEntry {
                source: instructions_source.clone(),
                destination: "instructions.txt".to_owned(),
            })
            .context("Adding instructions.txt to system-recovery-config")?;
    }

    if config.check_for_managed_mode {
        directory
            .entry_from_contents("check_fdr_restriction.json", "{}")
            .context("Adding check_fdr_restriction.json to system-recovery_config")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subsystems::ConfigurationBuilderImpl;
    use assembly_config_schema::board_config::BoardConfig;
    use assembly_config_schema::platform_settings::recovery_config::AndroidRecoveryConfig;
    use camino::Utf8Path;
    use std::num::NonZeroU16;
    use tempfile::tempdir;

    #[test]
    fn test_android_recovery_bundles_fastboot_usb_support() {
        let board_config = BoardConfig {
            provided_features: vec![BoardFeature::UsbPeripheralSupport.as_ref().to_string()],
            ..Default::default()
        };
        let dir = tempdir().unwrap();
        let dir_path = Utf8Path::from_path(dir.path()).unwrap();
        let resource_dir = dir_path.join("resources");
        std::fs::create_dir_all(&resource_dir).unwrap();
        std::fs::write(resource_dir.join("fuchsia-logo.riv"), []).unwrap();

        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Utility,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: dir_path.join("gen"),
            resource_dir,
            developer_only_options: Default::default(),
        };
        let recovery_config = RecoveryConfig {
            system_recovery: Some(SystemRecovery::Android(AndroidRecoveryConfig::default())),
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();

        RecoverySubsystem::define_configuration(&context, &recovery_config, &mut builder).unwrap();
        let completed = builder.build();
        assert!(completed.bundles.contains("recovery_android"));
        assert!(completed.bundles.contains("usb_adb_function"));
        assert!(completed.bundles.contains("fastbootd_usb_support"));
        assert_eq!(
            completed.configuration_capabilities.get("fuchsia.fastboot.UseAndroidBcb"),
            Some(&Config::new(ConfigValueType::Bool, true.into())),
        );
    }

    fn configure_android_recovery(
        android_config: AndroidRecoveryConfig,
    ) -> anyhow::Result<crate::common::CompletedConfiguration> {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Utility,
            build_type: &BuildType::UserDebug,
            ..ConfigurationContext::default_for_tests()
        };
        let config = RecoveryConfig {
            system_recovery: Some(SystemRecovery::Android(android_config)),
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        RecoverySubsystem::define_configuration(&context, &config, &mut builder)?;
        Ok(builder.build())
    }

    #[test]
    fn test_android_recovery_vertical_margin() {
        let completed = configure_android_recovery(AndroidRecoveryConfig {
            vertical_margin: NonZeroU16::new(120),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            completed.configuration_capabilities.get("fuchsia.recovery.android.VerticalMargin"),
            Some(&Config::new(ConfigValueType::Uint16, 120u16.into())),
        );
    }

    #[test]
    fn test_android_recovery_deprecated_top_margin_fallback() {
        let completed = configure_android_recovery(AndroidRecoveryConfig {
            top_margin: NonZeroU16::new(165),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            completed.configuration_capabilities.get("fuchsia.recovery.android.VerticalMargin"),
            Some(&Config::new(ConfigValueType::Uint16, 165u16.into())),
        );
    }

    #[test]
    fn test_android_recovery_rejects_both_vertical_and_top_margin() {
        let err = configure_android_recovery(AndroidRecoveryConfig {
            vertical_margin: NonZeroU16::new(120),
            top_margin: NonZeroU16::new(165),
            ..Default::default()
        })
        .err()
        .expect("expected error when both vertical_margin and top_margin are set");
        assert!(err.to_string().contains("vertical_margin"), "unexpected error: {err:#}");
    }
}
