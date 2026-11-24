// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subsystems::prelude::*;
use anyhow::bail;
use assembly_config_capabilities::{Config, ConfigNestedValueType, ConfigValueType};
use assembly_config_schema::platform_settings::starnix_config::PlatformStarnixConfig;
use assembly_config_schema::platform_settings::usb_config::{UsbConfig, UsbPeripheralFunction};
use assembly_constants::BoardFeature;

pub(crate) struct UsbSubsystem;

// LINT.IfChange
const CDC_MASK: u8 = 1 << 0;
const UMS_MASK: u8 = 1 << 1;
const RNDIS_MASK: u8 = 1 << 2;
const ADB_MASK: u8 = 1 << 3;
const FASTBOOT_MASK: u8 = 1 << 4;
const TEST_MASK: u8 = 1 << 5;
const VSOCK_BRIDGE_MASK: u8 = 1 << 6;

const fn function_mask(function: &UsbPeripheralFunction) -> u8 {
    match function {
        UsbPeripheralFunction::Cdc => CDC_MASK,
        UsbPeripheralFunction::Ums => UMS_MASK,
        UsbPeripheralFunction::Rndis => RNDIS_MASK,
        UsbPeripheralFunction::Adb => ADB_MASK,
        UsbPeripheralFunction::Fastboot => FASTBOOT_MASK,
        UsbPeripheralFunction::Test => TEST_MASK,
        UsbPeripheralFunction::VsockBridge => VSOCK_BRIDGE_MASK,
    }
}

/// Returns true if `usb-peripheral` supports the combined function bitmask
/// (matching `PeripheralConfigParser::AddFunctions` and `kPidLookup` in
/// `//src/devices/usb/drivers/usb-peripheral/config-parser.h`).
const fn is_supported_function_combination(mask: u8) -> bool {
    const CDC_AND_TEST: u8 = CDC_MASK | TEST_MASK;
    const CDC_AND_ADB: u8 = CDC_MASK | ADB_MASK;
    const ADB_AND_VSOCK_BRIDGE: u8 = ADB_MASK | VSOCK_BRIDGE_MASK;
    const CDC_AND_VSOCK_BRIDGE: u8 = CDC_MASK | VSOCK_BRIDGE_MASK;
    const CDC_AND_FASTBOOT: u8 = CDC_MASK | FASTBOOT_MASK;
    const FASTBOOT_AND_VSOCK_BRIDGE: u8 = FASTBOOT_MASK | VSOCK_BRIDGE_MASK;
    const CDC_AND_ADB_AND_VSOCK_BRIDGE: u8 = CDC_MASK | ADB_MASK | VSOCK_BRIDGE_MASK;
    const CDC_AND_ADB_AND_FASTBOOT: u8 = CDC_MASK | ADB_MASK | FASTBOOT_MASK;
    const CDC_AND_FASTBOOT_AND_VSOCK_BRIDGE: u8 = CDC_MASK | FASTBOOT_MASK | VSOCK_BRIDGE_MASK;

    matches!(
        mask,
        0 | CDC_MASK
            | UMS_MASK
            | RNDIS_MASK
            | ADB_MASK
            | FASTBOOT_MASK
            | TEST_MASK
            | VSOCK_BRIDGE_MASK
            | CDC_AND_TEST
            | CDC_AND_ADB
            | ADB_AND_VSOCK_BRIDGE
            | CDC_AND_VSOCK_BRIDGE
            | CDC_AND_FASTBOOT
            | FASTBOOT_AND_VSOCK_BRIDGE
            | CDC_AND_ADB_AND_VSOCK_BRIDGE
            | CDC_AND_ADB_AND_FASTBOOT
            | CDC_AND_FASTBOOT_AND_VSOCK_BRIDGE
    )
}
// LINT.ThenChange(//src/devices/usb/drivers/usb-peripheral/config-parser.h)

fn default_peripheral_functions(
    feature_set_level: &FeatureSetLevel,
    build_type: &BuildType,
) -> &'static [UsbPeripheralFunction] {
    match (feature_set_level, build_type) {
        (_, BuildType::User) => &[],
        (
            FeatureSetLevel::Utility | FeatureSetLevel::Standard,
            BuildType::UserDebug | BuildType::Eng,
        ) => &[UsbPeripheralFunction::Cdc, UsbPeripheralFunction::VsockBridge],
        (
            FeatureSetLevel::Bootstrap | FeatureSetLevel::Embeddable,
            BuildType::UserDebug | BuildType::Eng,
        ) => &[UsbPeripheralFunction::Cdc],
    }
}

fn bundles_for_function(
    context: &ConfigurationContext<'_>,
    function: &UsbPeripheralFunction,
) -> anyhow::Result<&'static [&'static str]> {
    let item = format!("USB peripheral function '{function}'");
    match function {
        UsbPeripheralFunction::Adb => {
            context.ensure_build_type_and_feature_set_level(
                &[BuildType::UserDebug, BuildType::Eng],
                &[FeatureSetLevel::Utility, FeatureSetLevel::Standard],
                &item,
            )?;
            Ok(&["usb_adb_function"])
        }
        UsbPeripheralFunction::Cdc => match context.feature_set_level {
            FeatureSetLevel::Bootstrap | FeatureSetLevel::Embeddable => {
                context.ensure_build_type(&[BuildType::UserDebug, BuildType::Eng], &item)?;
                Ok(&["usb_cdc_function_boot"])
            }
            FeatureSetLevel::Utility | FeatureSetLevel::Standard => Ok(&["usb_cdc_function_base"]),
        },
        UsbPeripheralFunction::Fastboot => {
            context.ensure_build_type_and_feature_set_level(
                &[BuildType::UserDebug, BuildType::Eng],
                &[FeatureSetLevel::Utility, FeatureSetLevel::Standard],
                &item,
            )?;
            Ok(&["fastbootd_usb_support"])
        }
        UsbPeripheralFunction::VsockBridge => {
            context.ensure_build_type_and_feature_set_level(
                &[BuildType::UserDebug, BuildType::Eng],
                &[FeatureSetLevel::Utility, FeatureSetLevel::Standard],
                &item,
            )?;
            // `vsock_service` is a dependency of `core_realm_development_access_rcs_usb`.
            Ok(&["core_realm_development_access_rcs_usb", "vsock_service"])
        }
        UsbPeripheralFunction::Rndis => {
            if matches!(
                context.feature_set_level,
                FeatureSetLevel::Bootstrap | FeatureSetLevel::Embeddable
            ) {
                context.ensure_build_type(&[BuildType::UserDebug, BuildType::Eng], &item)?;
            }
            Ok(&["usb_rndis_function"])
        }
        UsbPeripheralFunction::Test => {
            context.ensure_build_type_and_feature_set_level(
                &[BuildType::Eng],
                &[FeatureSetLevel::Utility, FeatureSetLevel::Standard],
                &item,
            )?;
            Ok(&["usb_zero_function_base"])
        }
        UsbPeripheralFunction::Ums => {
            context.ensure_build_type_and_feature_set_level(
                &[BuildType::Eng],
                &[FeatureSetLevel::Utility, FeatureSetLevel::Standard],
                &item,
            )?;
            Ok(&["usb_ums_function"])
        }
    }
}

impl DefineSubsystemConfiguration<(&UsbConfig, &PlatformStarnixConfig)> for UsbSubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        (usb, starnix): &(&UsbConfig, &PlatformStarnixConfig),
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        // Include xHCI driver through a platform AIB.
        if context.board_config.provides_feature(BoardFeature::Xhci) {
            builder.platform_bundle("xhci_driver")?;
        }
        if context.board_config.provides_feature(BoardFeature::UsbHost) {
            builder.platform_bundle("usb_bus_driver")?;
            builder.platform_bundle("usb_host_drivers")?;
        }
        if context.board_config.provides_feature(BoardFeature::UsbBus) {
            builder.platform_bundle("usb_bus_driver")?;
        }

        let has_peripheral_support =
            context.board_config.provides_feature(BoardFeature::UsbPeripheralSupport);
        // `usb-policy` is an eager component whose required capabilities
        // (`fuchsia.hardware.usb.peripheral.Service` and
        // `fuchsia.hardware.usb.policy.Service`, see `usb-policy.cml`) are only
        // served on boards with USB peripheral hardware.
        if has_peripheral_support {
            let enable_policy = usb.enable_policy.unwrap_or(
                matches!(
                    context.feature_set_level,
                    FeatureSetLevel::Utility | FeatureSetLevel::Standard
                ) && matches!(context.build_type, BuildType::UserDebug | BuildType::Eng),
            );
            if enable_policy {
                builder.platform_bundle("usb_policy")?;
                if starnix.enabled {
                    builder.platform_bundle("usb_policy_starnix")?;
                }
            }
        }

        let requested_functions = usb.peripheral.functions.as_deref().unwrap_or_else(|| {
            default_peripheral_functions(context.feature_set_level, context.build_type)
        });

        let mut combined_mask: u8 = 0;
        let mut usb_peripheral_functions: Vec<String> = Vec::new();
        for function in requested_functions {
            let mask = function_mask(function);
            if combined_mask & mask != 0 {
                bail!("Duplicate USB peripheral function '{function}'");
            }
            combined_mask |= mask;
            let bundles = bundles_for_function(context, function)?;
            if has_peripheral_support {
                for bundle in bundles {
                    builder.platform_bundle(bundle)?;
                }
                usb_peripheral_functions.push(function.to_string());
            }
        }
        if !is_supported_function_combination(combined_mask) {
            let names: Vec<String> = requested_functions.iter().map(ToString::to_string).collect();
            bail!(
                "Unsupported USB peripheral function combination [{}]; usb-peripheral has no composite PID for this combination",
                names.join(", "),
            );
        }

        builder.set_config_capability(
            "fuchsia.usb.PeripheralConfig.Functions",
            Config::new(
                ConfigValueType::Vector {
                    nested_type: ConfigNestedValueType::String { max_size: 32 },
                    max_count: 8,
                },
                usb_peripheral_functions.into(),
            ),
        )?;

        match context.feature_set_level {
            FeatureSetLevel::Bootstrap | FeatureSetLevel::Embeddable => {
                builder.platform_bundle("usb_peripheral_drivers_boot")?;
            }
            FeatureSetLevel::Utility | FeatureSetLevel::Standard => {
                builder.platform_bundle("usb_peripheral_drivers_base")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompletedConfiguration;
    use crate::subsystems::ConfigurationBuilderImpl;
    use assembly_config_schema::board_config::BoardConfig;
    use assembly_config_schema::platform_settings::usb_config::UsbPeripheralConfig;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn configure_usb(
        feature_set_level: FeatureSetLevel,
        build_type: BuildType,
        board_features: &[BoardFeature],
        functions: Option<Vec<UsbPeripheralFunction>>,
    ) -> anyhow::Result<CompletedConfiguration> {
        let board_config = BoardConfig {
            provided_features: board_features.iter().map(|f| f.as_ref().to_string()).collect(),
            ..Default::default()
        };
        let context = ConfigurationContext {
            feature_set_level: &feature_set_level,
            build_type: &build_type,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let usb_config =
            UsbConfig { peripheral: UsbPeripheralConfig { functions }, enable_policy: None };
        let mut builder = ConfigurationBuilderImpl::default();
        UsbSubsystem::define_configuration(
            &context,
            &(&usb_config, &PlatformStarnixConfig::default()),
            &mut builder,
        )?;
        Ok(builder.build())
    }

    fn assert_usb_peripheral(
        completed: &CompletedConfiguration,
        expected_functions: &[&str],
        expected_bundles: &[&str],
    ) {
        assert_eq!(
            completed.configuration_capabilities["fuchsia.usb.PeripheralConfig.Functions"].value(),
            json!(expected_functions),
        );
        let expected: BTreeSet<String> = expected_bundles.iter().map(|s| s.to_string()).collect();
        assert_eq!(completed.bundles, expected);
    }

    #[test]
    fn test_usb_features_usb_bus_and_xhci() {
        let completed = configure_usb(
            FeatureSetLevel::Standard,
            BuildType::Eng,
            &[BoardFeature::Xhci, BoardFeature::UsbBus],
            None,
        )
        .unwrap();

        assert!(completed.bundles.contains("xhci_driver"));
        assert!(completed.bundles.contains("usb_bus_driver"));
        assert!(!completed.bundles.contains("usb_host_drivers"));
    }

    #[test]
    fn test_usb_host_feature_includes_usb_bus() {
        let completed = configure_usb(
            FeatureSetLevel::Standard,
            BuildType::Eng,
            &[BoardFeature::UsbHost],
            None,
        )
        .unwrap();

        assert!(completed.bundles.contains("usb_bus_driver"));
        assert!(completed.bundles.contains("usb_host_drivers"));
        assert!(!completed.bundles.contains("xhci_driver"));
    }

    #[test]
    fn test_usb_peripheral_defaults() {
        let cases: &[(FeatureSetLevel, BuildType, &[&str], &[&str])] = &[
            (FeatureSetLevel::Embeddable, BuildType::User, &[], &["usb_peripheral_drivers_boot"]),
            (FeatureSetLevel::Bootstrap, BuildType::User, &[], &["usb_peripheral_drivers_boot"]),
            (FeatureSetLevel::Utility, BuildType::User, &[], &["usb_peripheral_drivers_base"]),
            (FeatureSetLevel::Standard, BuildType::User, &[], &["usb_peripheral_drivers_base"]),
            (
                FeatureSetLevel::Embeddable,
                BuildType::UserDebug,
                &["cdc"],
                &["usb_cdc_function_boot", "usb_peripheral_drivers_boot"],
            ),
            (
                FeatureSetLevel::Embeddable,
                BuildType::Eng,
                &["cdc"],
                &["usb_cdc_function_boot", "usb_peripheral_drivers_boot"],
            ),
            (
                FeatureSetLevel::Bootstrap,
                BuildType::UserDebug,
                &["cdc"],
                &["usb_cdc_function_boot", "usb_peripheral_drivers_boot"],
            ),
            (
                FeatureSetLevel::Bootstrap,
                BuildType::Eng,
                &["cdc"],
                &["usb_cdc_function_boot", "usb_peripheral_drivers_boot"],
            ),
            (
                FeatureSetLevel::Utility,
                BuildType::UserDebug,
                &["cdc", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
            (
                FeatureSetLevel::Utility,
                BuildType::Eng,
                &["cdc", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::UserDebug,
                &["cdc", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::Eng,
                &["cdc", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
        ];

        for (level, build_type, expected_functions, expected_bundles) in cases {
            let completed =
                configure_usb(*level, *build_type, &[BoardFeature::UsbPeripheralSupport], None)
                    .unwrap();
            assert_usb_peripheral(&completed, expected_functions, expected_bundles);
        }
    }

    #[test]
    fn test_usb_peripheral_without_board_feature() {
        for functions in
            [None, Some(vec![UsbPeripheralFunction::Cdc, UsbPeripheralFunction::VsockBridge])]
        {
            let completed =
                configure_usb(FeatureSetLevel::Standard, BuildType::Eng, &[], functions).unwrap();
            assert_usb_peripheral(&completed, &[], &["usb_peripheral_drivers_base"]);
        }

        // Validation still catches product-level errors even without UsbPeripheralSupport.
        let dup_err = configure_usb(
            FeatureSetLevel::Standard,
            BuildType::Eng,
            &[],
            Some(vec![UsbPeripheralFunction::Cdc, UsbPeripheralFunction::Cdc]),
        )
        .err()
        .expect("Expected duplicate error without board feature");
        assert!(dup_err.to_string().contains("Duplicate USB peripheral function"));

        let disallowed_err = configure_usb(
            FeatureSetLevel::Standard,
            BuildType::User,
            &[],
            Some(vec![UsbPeripheralFunction::VsockBridge]),
        )
        .err()
        .expect("Expected disallowed function error without board feature");
        assert!(disallowed_err.to_string().contains("can only be enabled on the following"));

        let combo_err = configure_usb(
            FeatureSetLevel::Utility,
            BuildType::UserDebug,
            &[],
            Some(vec![UsbPeripheralFunction::Adb, UsbPeripheralFunction::Fastboot]),
        )
        .err()
        .expect("Expected unsupported combination error without board feature");
        assert!(combo_err.to_string().contains("Unsupported USB peripheral function combination"));
    }

    #[test]
    fn test_usb_peripheral_explicit_allowed_functions() {
        type AllowedCase = (
            FeatureSetLevel,
            BuildType,
            Vec<UsbPeripheralFunction>,
            &'static [&'static str],
            &'static [&'static str],
        );
        let cases: Vec<AllowedCase> = vec![
            (
                FeatureSetLevel::Standard,
                BuildType::Eng,
                vec![],
                &[],
                &["usb_peripheral_drivers_base", "usb_policy"],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::User,
                vec![UsbPeripheralFunction::Cdc],
                &["cdc"],
                &["usb_cdc_function_base", "usb_peripheral_drivers_base"],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::User,
                vec![UsbPeripheralFunction::Rndis],
                &["rndis"],
                &["usb_peripheral_drivers_base", "usb_rndis_function"],
            ),
            (
                FeatureSetLevel::Bootstrap,
                BuildType::Eng,
                vec![UsbPeripheralFunction::Cdc],
                &["cdc"],
                &["usb_cdc_function_boot", "usb_peripheral_drivers_boot"],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::UserDebug,
                vec![UsbPeripheralFunction::Adb, UsbPeripheralFunction::Cdc],
                &["adb", "cdc"],
                &[
                    "usb_adb_function",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                ],
            ),
            (
                FeatureSetLevel::Utility,
                BuildType::UserDebug,
                vec![UsbPeripheralFunction::Adb, UsbPeripheralFunction::VsockBridge],
                &["adb", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "usb_adb_function",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
            (
                FeatureSetLevel::Utility,
                BuildType::UserDebug,
                vec![UsbPeripheralFunction::Fastboot, UsbPeripheralFunction::Cdc],
                &["fastboot", "cdc"],
                &[
                    "fastbootd_usb_support",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                ],
            ),
            (
                FeatureSetLevel::Utility,
                BuildType::UserDebug,
                vec![UsbPeripheralFunction::Fastboot, UsbPeripheralFunction::VsockBridge],
                &["fastboot", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "fastbootd_usb_support",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::UserDebug,
                vec![
                    UsbPeripheralFunction::Cdc,
                    UsbPeripheralFunction::Adb,
                    UsbPeripheralFunction::VsockBridge,
                ],
                &["cdc", "adb", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "usb_adb_function",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::UserDebug,
                vec![
                    UsbPeripheralFunction::Cdc,
                    UsbPeripheralFunction::Adb,
                    UsbPeripheralFunction::Fastboot,
                ],
                &["cdc", "adb", "fastboot"],
                &[
                    "fastbootd_usb_support",
                    "usb_adb_function",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                ],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::UserDebug,
                vec![
                    UsbPeripheralFunction::Cdc,
                    UsbPeripheralFunction::Fastboot,
                    UsbPeripheralFunction::VsockBridge,
                ],
                &["cdc", "fastboot", "vsock_bridge"],
                &[
                    "core_realm_development_access_rcs_usb",
                    "fastbootd_usb_support",
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "vsock_service",
                ],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::Eng,
                vec![UsbPeripheralFunction::Cdc, UsbPeripheralFunction::Test],
                &["cdc", "test"],
                &[
                    "usb_cdc_function_base",
                    "usb_peripheral_drivers_base",
                    "usb_policy",
                    "usb_zero_function_base",
                ],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::Eng,
                vec![UsbPeripheralFunction::Ums],
                &["ums"],
                &["usb_peripheral_drivers_base", "usb_policy", "usb_ums_function"],
            ),
            (
                FeatureSetLevel::Bootstrap,
                BuildType::UserDebug,
                vec![UsbPeripheralFunction::Rndis],
                &["rndis"],
                &["usb_peripheral_drivers_boot", "usb_rndis_function"],
            ),
        ];

        for (level, build_type, functions, expected_functions, expected_bundles) in cases {
            let completed = configure_usb(
                level,
                build_type,
                &[BoardFeature::UsbPeripheralSupport],
                Some(functions),
            )
            .unwrap();
            assert_usb_peripheral(&completed, expected_functions, expected_bundles);
        }
    }

    #[test]
    fn test_usb_peripheral_duplicate_functions_fail() {
        let err = configure_usb(
            FeatureSetLevel::Standard,
            BuildType::Eng,
            &[BoardFeature::UsbPeripheralSupport],
            Some(vec![UsbPeripheralFunction::Cdc, UsbPeripheralFunction::Cdc]),
        )
        .err()
        .expect("Expected duplicate function error");
        assert!(err.to_string().contains("Duplicate USB peripheral function 'cdc'"));
    }

    #[test]
    fn test_usb_peripheral_unsupported_combinations_fail() {
        let unsupported_cases = [
            (
                FeatureSetLevel::Standard,
                BuildType::User,
                vec![UsbPeripheralFunction::Cdc, UsbPeripheralFunction::Rndis],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::UserDebug,
                vec![UsbPeripheralFunction::Adb, UsbPeripheralFunction::Fastboot],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::Eng,
                vec![UsbPeripheralFunction::Test, UsbPeripheralFunction::Ums],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::Eng,
                vec![UsbPeripheralFunction::Rndis, UsbPeripheralFunction::Ums],
            ),
            (
                FeatureSetLevel::Standard,
                BuildType::Eng,
                vec![
                    UsbPeripheralFunction::Cdc,
                    UsbPeripheralFunction::Adb,
                    UsbPeripheralFunction::Fastboot,
                    UsbPeripheralFunction::VsockBridge,
                ],
            ),
        ];

        for (level, build_type, functions) in unsupported_cases {
            let names: Vec<String> = functions.iter().map(ToString::to_string).collect();
            let err = configure_usb(
                level,
                build_type,
                &[BoardFeature::UsbPeripheralSupport],
                Some(functions),
            )
            .err()
            .unwrap_or_else(|| {
                panic!(
                    "Expected unsupported combination error for {names:?} on {level}/{build_type}"
                )
            });
            assert!(
                err.to_string().contains("Unsupported USB peripheral function combination"),
                "Unexpected error for {names:?} on {level}/{build_type}: {err}",
            );
        }
    }

    #[test]
    fn test_usb_peripheral_explicit_disallowed_functions_fail() {
        let disallowed_cases = [
            (FeatureSetLevel::Standard, BuildType::User, vec![UsbPeripheralFunction::VsockBridge]),
            (FeatureSetLevel::Standard, BuildType::User, vec![UsbPeripheralFunction::Adb]),
            (FeatureSetLevel::Standard, BuildType::User, vec![UsbPeripheralFunction::Fastboot]),
            (FeatureSetLevel::Standard, BuildType::User, vec![UsbPeripheralFunction::Test]),
            (FeatureSetLevel::Bootstrap, BuildType::User, vec![UsbPeripheralFunction::Rndis]),
            (FeatureSetLevel::Embeddable, BuildType::User, vec![UsbPeripheralFunction::Rndis]),
            (FeatureSetLevel::Standard, BuildType::User, vec![UsbPeripheralFunction::Ums]),
            (FeatureSetLevel::Standard, BuildType::UserDebug, vec![UsbPeripheralFunction::Ums]),
            (FeatureSetLevel::Bootstrap, BuildType::Eng, vec![UsbPeripheralFunction::Ums]),
            (FeatureSetLevel::Embeddable, BuildType::Eng, vec![UsbPeripheralFunction::Ums]),
            (
                FeatureSetLevel::Standard,
                BuildType::User,
                vec![UsbPeripheralFunction::Cdc, UsbPeripheralFunction::VsockBridge],
            ),
            (FeatureSetLevel::Bootstrap, BuildType::User, vec![UsbPeripheralFunction::Cdc]),
            (FeatureSetLevel::Embeddable, BuildType::User, vec![UsbPeripheralFunction::Cdc]),
            (FeatureSetLevel::Bootstrap, BuildType::Eng, vec![UsbPeripheralFunction::VsockBridge]),
            (FeatureSetLevel::Bootstrap, BuildType::Eng, vec![UsbPeripheralFunction::Adb]),
            (FeatureSetLevel::Bootstrap, BuildType::Eng, vec![UsbPeripheralFunction::Fastboot]),
            (FeatureSetLevel::Bootstrap, BuildType::Eng, vec![UsbPeripheralFunction::Test]),
            (FeatureSetLevel::Embeddable, BuildType::UserDebug, vec![UsbPeripheralFunction::Adb]),
            (
                FeatureSetLevel::Embeddable,
                BuildType::UserDebug,
                vec![UsbPeripheralFunction::Fastboot],
            ),
            (FeatureSetLevel::Standard, BuildType::UserDebug, vec![UsbPeripheralFunction::Test]),
        ];

        for (level, build_type, functions) in disallowed_cases {
            let names: Vec<String> = functions.iter().map(ToString::to_string).collect();
            let err = configure_usb(
                level,
                build_type,
                &[BoardFeature::UsbPeripheralSupport],
                Some(functions),
            )
            .err()
            .unwrap_or_else(|| {
                panic!("Expected error for disallowed functions {names:?} on {level}/{build_type}")
            });
            assert!(
                err.to_string().contains("can only be enabled on the following"),
                "Unexpected error for {names:?} on {level}/{build_type}: {err}",
            );
        }
    }
}
