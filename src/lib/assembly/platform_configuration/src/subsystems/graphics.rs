// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subsystems::prelude::*;
use assembly_config_capabilities::{Config, ConfigNestedValueType, ConfigValueType};
use assembly_config_schema::board_config::Architecture;
use assembly_config_schema::platform_settings::graphics_config::{
    FakeDisplayConfig, GraphicsConfig,
};
use assembly_config_schema::platform_settings::ui_config::PlatformUiConfig;
use assembly_constants::BoardFeature;

pub(crate) struct GraphicsSubsystemConfig;
impl DefineSubsystemConfiguration<(&GraphicsConfig, &PlatformUiConfig)>
    for GraphicsSubsystemConfig
{
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        config: &(&GraphicsConfig, &PlatformUiConfig),
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let (graphics_config, ui_config) = *config;
        let virtcon_config = &graphics_config.virtual_console;

        let enable_virtual_console =
            match (context.build_type, context.feature_set_level, virtcon_config.enable) {
                // Use the value if one was specified.
                (_, _, Some(enable_virtual_console)) => enable_virtual_console,
                // If unspecified, virtcon is disabled if it's a user build-type
                (assembly_config_schema::BuildType::User, _, _) => false,
                // If neither of those, disable if we're targeting embeddable as well.
                (_, FeatureSetLevel::Embeddable, _) => false,
                // Otherwise, enable virtcon.
                (_, _, _) => true,
            };

        if enable_virtual_console {
            builder.platform_bundle("virtcon")?;
        }

        if *context.feature_set_level == FeatureSetLevel::Standard
            && context.board_config.provides_feature(BoardFeature::VulkanGpu)
        {
            builder.platform_bundle("vulkan_loader")?;

            // LINT.IfChange(vulkan_loader_lavapipe)
            let default_lavapipe = *context.build_type == BuildType::Eng
                && context.board_config.provides_feature(BoardFeature::VulkanLavapipe);
            // LINT.ThenChange(//src/lib/assembly/platform_configuration/src/subsystems/component.rs:vulkan_loader_lavapipe)

            // On x64 non-eng builds, disable magma by default; enable it on x64 eng
            // builds (for published ICDs) and on other architectures.
            let default_magma = context.board_config.arch != Architecture::X64
                || *context.build_type == BuildType::Eng;
            let default_goldfish = true;

            let allow_magma = graphics_config.vulkan_icd.allow_magma.unwrap_or(default_magma);
            let allow_goldfish =
                graphics_config.vulkan_icd.allow_goldfish.unwrap_or(default_goldfish);
            let allow_lavapipe =
                graphics_config.vulkan_icd.allow_lavapipe.unwrap_or(default_lavapipe);

            // Lavapipe requires userspace JIT and insecure execmem, which is disallowed
            // on physical hardware in userdebug. Restrict userdebug lavapipe to x64
            // (emulators).
            let allowed_build_types = match context.board_config.arch {
                Architecture::X64 => &[BuildType::Eng, BuildType::UserDebug][..],
                _ => &[BuildType::Eng][..],
            };
            if allow_lavapipe {
                context.ensure_build_type(allowed_build_types, "vulkan_icd lavapipe")?;
                builder.platform_bundle("lavapipe_pkg")?;
                builder.core_shard(&context.get_resource("lavapipe.core_shard.cml"));
            } else {
                builder.core_shard(&context.get_resource("lavapipe-disabled.core_shard.cml"));
            }

            // LavapipeIcdUrl is not configurable in assembly; it uses the vulkan_loader.cml default.
            builder.set_config_capability(
                "fuchsia.vulkan.loader.AllowMagmaIcds",
                Config::new_bool(allow_magma),
            )?;
            builder.set_config_capability(
                "fuchsia.vulkan.loader.AllowGoldfishIcd",
                Config::new_bool(allow_goldfish),
            )?;
            builder.set_config_capability(
                "fuchsia.vulkan.loader.AllowLavapipeIcd",
                Config::new_bool(allow_lavapipe),
            )?;
        }

        match &graphics_config.fake_display {
            FakeDisplayConfig::Values(values) => {
                if !ui_config.enabled {
                    anyhow::bail!(
                        "graphics.fake_display cannot be configured when ui.enabled is false"
                    );
                }
                builder.platform_bundle("fake_display_stack_host")?;
                builder.set_config_capability(
                    "fuchsia.display.testing.ActiveWidthPx",
                    Config::new(ConfigValueType::Uint32, values.width.into()),
                )?;
                builder.set_config_capability(
                    "fuchsia.display.testing.ActiveHeightPx",
                    Config::new(ConfigValueType::Uint32, values.height.into()),
                )?;
            }
            FakeDisplayConfig::OnWithDefaultValues => {
                if !ui_config.enabled {
                    anyhow::bail!(
                        "graphics.fake_display cannot be configured when ui.enabled is false"
                    );
                }
                builder.platform_bundle("fake_display_stack_host")?;
                builder.set_config_capability(
                    "fuchsia.display.testing.ActiveWidthPx",
                    Config::new_void(),
                )?;
                builder.set_config_capability(
                    "fuchsia.display.testing.ActiveHeightPx",
                    Config::new_void(),
                )?;
            }

            // TODO(https://fxbug.dev/543145106): Remove BoardFeature::FakeDisplay and force product configs
            // to set the fake display settings.
            FakeDisplayConfig::Off => {
                if context.board_config.provides_feature(BoardFeature::FakeDisplay)
                    && ui_config.enabled
                {
                    builder.platform_bundle("fake_display_stack_host")?;
                    builder.set_config_capability(
                        "fuchsia.display.testing.ActiveWidthPx",
                        Config::new_void(),
                    )?;
                    builder.set_config_capability(
                        "fuchsia.display.testing.ActiveHeightPx",
                        Config::new_void(),
                    )?;
                }
            }
        }

        builder.set_config_capability("fuchsia.virtcon.BufferCount", Config::new_void())?;

        if let Some(scheme) = &virtcon_config.color_scheme {
            builder.set_config_capability(
                "fuchsia.virtcon.ColorScheme",
                Config::new(ConfigValueType::String { max_size: 20 }, scheme.to_string().into()),
            )?;
        } else {
            builder.set_config_capability("fuchsia.virtcon.ColorScheme", Config::new_void())?;
        }

        builder.set_config_capability(
            "fuchsia.virtcon.Disable",
            Config::new(ConfigValueType::Bool, (!enable_virtual_console).into()),
        )?;

        if let Some(rotation) = context.board_config.platform.graphics.display.rotation {
            builder.set_config_capability(
                "fuchsia.virtcon.DisplayRotation",
                Config::new(ConfigValueType::Uint32, rotation.into()),
            )?;
        } else {
            builder.set_config_capability("fuchsia.virtcon.DisplayRotation", Config::new_void())?;
        }

        if !virtcon_config.dpi.is_empty() {
            builder.set_config_capability(
                "fuchsia.virtcon.DotsPerInch",
                Config::new(
                    ConfigValueType::Vector {
                        nested_type: ConfigNestedValueType::Uint32,
                        max_count: 10,
                    },
                    virtcon_config.dpi.clone().into(),
                ),
            )?;
        } else {
            builder.set_config_capability("fuchsia.virtcon.DotsPerInch", Config::new_void())?;
        }

        builder.set_config_capability("fuchsia.virtcon.FontSize", Config::new_void())?;
        builder.set_config_capability("fuchsia.virtcon.KeepLogVisible", Config::new_void())?;
        builder.set_config_capability("fuchsia.virtcon.ShowLogo", Config::new_bool(true))?;
        if let Some(keymap) = &virtcon_config.keymap {
            builder.set_config_capability(
                "fuchsia.virtcon.KeyMap",
                Config::new(ConfigValueType::String { max_size: 10 }, keymap.as_str().into()),
            )?;
        } else {
            builder.set_config_capability("fuchsia.virtcon.KeyMap", Config::new_void())?;
        }

        builder.set_config_capability("fuchsia.virtcon.KeyRepeat", Config::new_void())?;

        let rounded_corners = context.board_config.platform.graphics.display.rounded_corners;
        builder.set_config_capability(
            "fuchsia.virtcon.RoundedCorners",
            Config::new(ConfigValueType::Bool, rounded_corners.into()),
        )?;

        builder.set_config_capability("fuchsia.virtcon.ScrollbackRows", Config::new_void())?;

        // Display capture is only needed for integration tests on `eng` builds.
        // Disabling it on `user` and `userdebug` builds reduces the hardware
        // DMA exfiltration surface on boards without an IOMMU.
        let enable_capture = *context.build_type == BuildType::Eng;
        builder.set_config_capability(
            "fuchsia.display.EnableCapture",
            Config::new_bool(enable_capture),
        )?;

        let fallback_horizontal_size_mm =
            context.board_config.platform.graphics.display.fallback_horizontal_size_mm.unwrap_or(0);
        builder.set_config_capability(
            "fuchsia.display.FallbackHorizontalSizeMm",
            Config::new(ConfigValueType::Uint32, fallback_horizontal_size_mm.into()),
        )?;

        let fallback_vertical_size_mm =
            context.board_config.platform.graphics.display.fallback_vertical_size_mm.unwrap_or(0);
        builder.set_config_capability(
            "fuchsia.display.FallbackVerticalSizeMm",
            Config::new(ConfigValueType::Uint32, fallback_vertical_size_mm.into()),
        )?;

        match context.feature_set_level {
            FeatureSetLevel::Bootstrap | FeatureSetLevel::Embeddable => {
                builder.platform_bundle("display_drivers_boot")?;
            }
            FeatureSetLevel::Utility | FeatureSetLevel::Standard => {
                builder.platform_bundle("display_drivers_base")?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ConfigurationBuilderImpl;
    use assembly_config_schema::BoardConfig;
    use assembly_config_schema::platform_settings::graphics_config::{VirtconConfig, VulkanIcd};

    #[test]
    fn test_user_default() {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::User,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig { ..Default::default() };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(config.bundles, ["display_drivers_base".to_string()].into());
    }

    // Security regression guard (https://fxbug.dev/520582239): hardware display
    // capture exposes an unisolated DMA read surface on boards without an IOMMU,
    // so it must remain disabled on `user` and `userdebug` builds while staying
    // enabled on `eng` builds for integration tests.
    #[test]
    fn test_display_capture_disabled_on_non_eng_builds() {
        for (build_type, expected) in
            [(BuildType::Eng, true), (BuildType::UserDebug, false), (BuildType::User, false)]
        {
            let context = ConfigurationContext {
                feature_set_level: &FeatureSetLevel::Standard,
                build_type: &build_type,
                ..ConfigurationContext::default_for_tests()
            };
            let config = GraphicsConfig::default();
            let mut builder = ConfigurationBuilderImpl::default();
            GraphicsSubsystemConfig::define_configuration(
                &context,
                &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
                &mut builder,
            )
            .unwrap();
            let config = builder.build();
            assert_eq!(
                config.configuration_capabilities.get("fuchsia.display.EnableCapture"),
                Some(&Config::new_bool(expected)),
                "unexpected EnableCapture value for {build_type:?}"
            );
        }
    }

    #[test]
    fn test_user_virtcon_disabled() {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::User,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            virtual_console: VirtconConfig { enable: Some(false), ..Default::default() },
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(config.bundles, ["display_drivers_base".to_string()].into());
    }

    #[test]
    fn test_user_virtcon_enabled() {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::User,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            virtual_console: VirtconConfig { enable: Some(true), ..Default::default() },
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(
            config.bundles,
            ["display_drivers_base".to_string(), "virtcon".to_string()].into()
        );
    }

    #[test]
    fn test_fake_display_ui_enabled() {
        let board_config = BoardConfig {
            provided_features: vec!["fuchsia::fake_display".to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig { ..Default::default() };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(
            config.bundles,
            ["display_drivers_base".to_string(), "fake_display_stack_host".to_string()].into()
        );
    }

    #[test]
    fn test_fake_display_ui_disabled() {
        let board_config = BoardConfig {
            provided_features: vec!["fuchsia::fake_display".to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig { ..Default::default() };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: false, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(config.bundles, ["display_drivers_base".to_string()].into());
    }

    #[test]
    fn test_vulkan_loader_default() {
        let board_config = BoardConfig {
            provided_features: vec![BoardFeature::VulkanGpu.as_ref().to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::User,
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig { ..Default::default() };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig::default()),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(
            config.bundles,
            ["display_drivers_base".to_string(), "vulkan_loader".to_string()].into()
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowMagmaIcds"),
            Some(&Config::new_bool(false))
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowGoldfishIcd"),
            Some(&Config::new_bool(true))
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowLavapipeIcd"),
            Some(&Config::new_bool(false))
        );
        assert!(
            !config.configuration_capabilities.contains_key("fuchsia.vulkan.loader.LavapipeIcdUrl")
        );
    }

    #[test]
    fn test_vulkan_loader_lavapipe() {
        let board_config = BoardConfig {
            provided_features: vec![BoardFeature::VulkanGpu.as_ref().to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::UserDebug,
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            vulkan_icd: VulkanIcd {
                allow_magma: Some(false),
                allow_goldfish: Some(false),
                allow_lavapipe: Some(true),
            },
            virtual_console: VirtconConfig { enable: Some(false), ..Default::default() },
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig::default()),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(
            config.bundles,
            [
                "display_drivers_base".to_string(),
                "vulkan_loader".to_string(),
                "lavapipe_pkg".to_string()
            ]
            .into()
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowMagmaIcds"),
            Some(&Config::new_bool(false))
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowGoldfishIcd"),
            Some(&Config::new_bool(false))
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowLavapipeIcd"),
            Some(&Config::new_bool(true))
        );
        assert!(
            !config.configuration_capabilities.contains_key("fuchsia.vulkan.loader.LavapipeIcdUrl")
        );
    }

    #[test]
    fn test_vulkan_loader_lavapipe_arm64_userdebug_fails() {
        let board_config = BoardConfig {
            arch: Architecture::ARM64,
            provided_features: vec![BoardFeature::VulkanGpu.as_ref().to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::UserDebug,
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            vulkan_icd: VulkanIcd {
                allow_magma: Some(false),
                allow_goldfish: Some(false),
                allow_lavapipe: Some(true),
            },
            virtual_console: VirtconConfig { enable: Some(false), ..Default::default() },
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        let result = GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig::default()),
            &mut builder,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_vulkan_loader_lavapipe_arm64_eng() {
        let board_config = BoardConfig {
            arch: Architecture::ARM64,
            provided_features: vec![BoardFeature::VulkanGpu.as_ref().to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            vulkan_icd: VulkanIcd {
                allow_magma: Some(false),
                allow_goldfish: Some(false),
                allow_lavapipe: Some(true),
            },
            virtual_console: VirtconConfig { enable: Some(false), ..Default::default() },
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig::default()),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert!(config.bundles.contains("lavapipe_pkg"));
    }

    #[test]
    fn test_vulkan_loader_lavapipe_user_fails() {
        let board_config = BoardConfig {
            provided_features: vec![BoardFeature::VulkanGpu.as_ref().to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::User,
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            vulkan_icd: VulkanIcd {
                allow_magma: Some(false),
                allow_goldfish: Some(false),
                allow_lavapipe: Some(true),
            },
            virtual_console: VirtconConfig { enable: Some(false), ..Default::default() },
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        let result = GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig::default()),
            &mut builder,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_vulkan_loader_lavapipe_default_from_board_feature() {
        let board_config = BoardConfig {
            arch: Architecture::ARM64,
            provided_features: vec![
                BoardFeature::VulkanGpu.as_ref().to_string(),
                BoardFeature::VulkanLavapipe.as_ref().to_string(),
            ],
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig { ..Default::default() };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig::default()),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowLavapipeIcd"),
            Some(&Config::new_bool(true))
        );
        assert!(config.bundles.contains("lavapipe_pkg"));
    }

    #[test]
    fn test_vulkan_loader_lavapipe_disabled_without_board_feature() {
        let board_config = BoardConfig {
            arch: Architecture::X64,
            provided_features: vec![BoardFeature::VulkanGpu.as_ref().to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig { ..Default::default() };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig::default()),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.vulkan.loader.AllowLavapipeIcd"),
            Some(&Config::new_bool(false))
        );
        assert!(!config.bundles.contains("lavapipe_pkg"));
    }

    #[test]
    fn test_fake_display_custom_dimensions() {
        use assembly_config_schema::platform_settings::graphics_config::{
            FakeDisplayConfig, FakeDisplayValues,
        };

        let board_config = BoardConfig {
            provided_features: vec!["fuchsia::fake_display".to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            fake_display: FakeDisplayConfig::Values(FakeDisplayValues {
                width: 1080,
                height: 2410,
            }),
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveWidthPx"),
            Some(&Config::new(ConfigValueType::Uint32, 1080.into()))
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveHeightPx"),
            Some(&Config::new(ConfigValueType::Uint32, 2410.into()))
        );
    }

    // TODO(https://fxbug.dev/543145106): Remove BoardFeature::FakeDisplay and force product configs
    // to set the fake display settings.
    #[test]
    fn test_fake_display_from_product_config_without_board_feature() {
        use assembly_config_schema::platform_settings::graphics_config::{
            FakeDisplayConfig, FakeDisplayValues,
        };

        let board_config = BoardConfig::default();
        let context = ConfigurationContext {
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            fake_display: FakeDisplayConfig::Values(FakeDisplayValues {
                width: 1080,
                height: 2410,
            }),
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert!(config.bundles.contains("fake_display_stack_host"));
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveWidthPx"),
            Some(&Config::new(ConfigValueType::Uint32, 1080.into()))
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveHeightPx"),
            Some(&Config::new(ConfigValueType::Uint32, 2410.into()))
        );
    }

    #[test]
    fn test_fake_display_on_with_default_values() {
        use assembly_config_schema::platform_settings::graphics_config::FakeDisplayConfig;

        let board_config = BoardConfig::default();
        let context = ConfigurationContext {
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig {
            fake_display: FakeDisplayConfig::OnWithDefaultValues,
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert!(config.bundles.contains("fake_display_stack_host"));
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveWidthPx"),
            Some(&Config::new_void())
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveHeightPx"),
            Some(&Config::new_void())
        );
    }

    #[test]
    fn test_fake_display_from_board_config_backward_compatibility() {
        let board_config = BoardConfig {
            provided_features: vec!["fuchsia::fake_display".to_string()],
            ..Default::default()
        };
        let context = ConfigurationContext {
            board_config: &board_config,
            ..ConfigurationContext::default_for_tests()
        };
        let config = GraphicsConfig::default();
        let mut builder = ConfigurationBuilderImpl::default();
        GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: true, ..Default::default() }),
            &mut builder,
        )
        .unwrap();
        let config = builder.build();
        assert!(config.bundles.contains("fake_display_stack_host"));
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveWidthPx"),
            Some(&Config::new_void())
        );
        assert_eq!(
            config.configuration_capabilities.get("fuchsia.display.testing.ActiveHeightPx"),
            Some(&Config::new_void())
        );
    }

    #[test]
    fn test_fake_display_error_when_ui_disabled() {
        use assembly_config_schema::platform_settings::graphics_config::{
            FakeDisplayConfig, FakeDisplayValues,
        };

        let context = ConfigurationContext::default_for_tests();
        let config = GraphicsConfig {
            fake_display: FakeDisplayConfig::Values(FakeDisplayValues { width: 720, height: 1280 }),
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        let result = GraphicsSubsystemConfig::define_configuration(
            &context,
            &(&config, &PlatformUiConfig { enabled: false, ..Default::default() }),
            &mut builder,
        );
        assert!(result.is_err());
        assert_eq!(
            result.unwrap_err().to_string(),
            "graphics.fake_display cannot be configured when ui.enabled is false"
        );
    }
}
