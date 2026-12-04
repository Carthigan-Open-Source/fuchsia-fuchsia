// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subsystems::prelude::*;
use anyhow::{Context, ensure};
use assembly_config_capabilities::{Config, ConfigNestedValueType, ConfigValueType};
use assembly_config_schema::platform_settings::connectivity_config::{
    PlatformConnectivityConfig, WlanPolicyLayer,
};
use assembly_config_schema::platform_settings::starnix_config::{
    NetworkManagerTreatment, PlatformStarnixConfig, SocketMarkTreatment,
};
use assembly_constants::BoardFeature;
use fuchsia_url::fuchsia_pkg::AbsoluteComponentUrl;
use starnix_features::{Feature, FeatureAndArgs};

// LINT.IfChange(kernel_url_max_size)
const KERNEL_URL_MAX_SIZE: u32 = 256;
// LINT.ThenChange(//src/starnix/runner/meta/starnix_runner.cml:kernel_url_max_size)

pub(crate) struct StarnixSubsystem;
impl DefineSubsystemConfiguration<(&PlatformStarnixConfig, &PlatformConnectivityConfig)>
    for StarnixSubsystem
{
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        configs: &(&PlatformStarnixConfig, &PlatformConnectivityConfig),
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let (starnix_config, connectivity_config) = *configs;
        let PlatformStarnixConfig {
            enabled,
            enable_android_support,
            socket_mark,
            network_manager,
            enable_wakeup_test,
            prefetch_kernel,
            remotevol_in_process,
            kernel_url,
        } = starnix_config;

        if *enabled {
            ensure!(
                *context.feature_set_level == FeatureSetLevel::Standard,
                "Starnix is only supported in the default feature set level"
            );
            ensure!(
                *context.build_type != BuildType::User,
                "Starnix is not supported on user builds."
            );
            builder.platform_bundle("starnix_support")?;

            let has_fullmac = context.board_config.provides_feature(BoardFeature::WlanFullmac);
            let has_softmac = context.board_config.provides_feature(BoardFeature::WlanSoftmac);
            let has_wifi = *enable_android_support && (has_fullmac || has_softmac);
            let has_wakeup_test = if *enable_wakeup_test {
                ensure!(
                    *context.build_type != BuildType::User,
                    "The wakeup_test feature is not supported on user builds."
                );
                true
            } else {
                false
            };
            if has_wifi {
                ensure!(
                    matches!(connectivity_config.wlan.policy_layer, WlanPolicyLayer::ViaWlanix),
                    "Android Wi-fi requires the Wlanix policy layer to be enabled"
                );
            }
            if *enable_android_support {
                builder.set_config_capability(
                    "fuchsia.starnix.runner.EnableDataCollection",
                    Config::new(
                        ConfigValueType::Bool,
                        (*context.build_type == BuildType::UserDebug).into(),
                    ),
                )?;
                builder.platform_bundle("hvdcp_opti_support")?;
                builder.platform_bundle("nanohub_support")?;
                builder.platform_bundle("fastrpc_support")?;
                builder.platform_bundle("erofs_support")?;
                if connectivity_config.mdns.config.is_none() {
                    builder.platform_bundle("mdns_wired_only")?;
                }
            } else {
                builder.set_config_capability(
                    "fuchsia.starnix.runner.EnableDataCollection",
                    Config::new(ConfigValueType::Bool, false.into()),
                )?;
            }
            let kernel_url_config = match kernel_url {
                Some(url) => {
                    let parsed = AbsoluteComponentUrl::parse(url)
                        .with_context(|| {
                            format!(
                                "platform.starnix.kernel_url must be a valid absolute `fuchsia-pkg://` component URL, got `{url}`"
                            )
                        })?
                        .to_string();
                    ensure!(
                        parsed.len() <= KERNEL_URL_MAX_SIZE as usize,
                        "platform.starnix.kernel_url exceeds maximum length of {KERNEL_URL_MAX_SIZE} bytes"
                    );
                    Config::new(
                        ConfigValueType::String { max_size: KERNEL_URL_MAX_SIZE },
                        parsed.into(),
                    )
                }
                None => Config::new_void(),
            };
            builder.set_config_capability("fuchsia.starnix.runner.KernelUrl", kernel_url_config)?;
            builder.set_config_capability(
                "fuchsia.starnix.mcu.ExpectReady",
                Config::new(ConfigValueType::Bool, (*enable_android_support).into()),
            )?;
            builder.set_config_capability(
                "fuchsia.starnix.fastrpc.ExpectReady",
                Config::new(ConfigValueType::Bool, (*enable_android_support).into()),
            )?;
            builder.set_config_capability(
                "fuchsia.starnix.config.Prefetch",
                Config::new(ConfigValueType::Bool, (*prefetch_kernel).into()),
            )?;
            builder.set_config_capability(
                "fuchsia.starnix.config.container.ExtraFeatures",
                Config::new(
                    ConfigValueType::Vector {
                        nested_type: ConfigNestedValueType::String { max_size: 1024 },
                        max_count: 1024,
                    },
                    [
                        match socket_mark {
                            SocketMarkTreatment::SharedWithNetstack => None,
                        },
                        match network_manager {
                            NetworkManagerTreatment::Disabled => None,
                            NetworkManagerTreatment::Enabled => Some(FeatureAndArgs {
                                feature: Feature::NetworkManager,
                                raw_args: None,
                            }),
                        },
                        has_wifi
                            .then_some(FeatureAndArgs { feature: Feature::Wifi, raw_args: None }),
                        has_wakeup_test.then_some(FeatureAndArgs {
                            feature: Feature::WakeupTest,
                            raw_args: None,
                        }),
                        remotevol_in_process.then_some(FeatureAndArgs {
                            feature: Feature::RemotevolInProcess,
                            raw_args: None,
                        }),
                    ]
                    .into_iter()
                    .flatten()
                    .map(|feature: FeatureAndArgs| feature.to_string())
                    .collect::<Vec<_>>()
                    .into(),
                ),
            )?;
        } else {
            ensure!(
                kernel_url.is_none(),
                "platform.starnix.kernel_url cannot be set when starnix is disabled."
            );
            builder.set_config_capability(
                "fuchsia.starnix.mcu.ExpectReady",
                Config::new(ConfigValueType::Bool, false.into()),
            )?;
            builder.set_config_capability(
                "fuchsia.starnix.fastrpc.ExpectReady",
                Config::new(ConfigValueType::Bool, false.into()),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompletedConfiguration;
    use crate::subsystems::ConfigurationBuilderImpl;
    use assembly_config_schema::BoardConfig;
    use assembly_config_schema::platform_settings::connectivity_config::MdnsConfig;

    fn define_starnix_config(
        starnix_config: PlatformStarnixConfig,
    ) -> anyhow::Result<CompletedConfiguration> {
        let board_config: BoardConfig = Default::default();
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        StarnixSubsystem::define_configuration(
            &context,
            &(&starnix_config, &PlatformConnectivityConfig::default()),
            &mut builder,
        )?;
        Ok(builder.build())
    }

    #[test]
    fn test_define_configuration_with_wifi_support_requires_wlanix() {
        let mut board_config: BoardConfig = Default::default();
        board_config.provided_features.push("fuchsia::wlan_fullmac".into());

        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        let starnix_config = PlatformStarnixConfig {
            enabled: true,
            enable_android_support: true,
            ..Default::default()
        };

        let connectivity_config = PlatformConnectivityConfig { ..Default::default() };

        let mut builder: ConfigurationBuilderImpl = Default::default();

        let result = StarnixSubsystem::define_configuration(
            &context,
            &(&starnix_config, &connectivity_config),
            &mut builder,
        );

        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("Android Wi-fi requires the Wlanix policy layer to be enabled")
        );
    }

    #[test]
    fn test_define_configuration_remotevol_in_process() {
        let board_config: BoardConfig = Default::default();

        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        let starnix_config = PlatformStarnixConfig {
            enabled: true,
            remotevol_in_process: true,
            ..Default::default()
        };

        let connectivity_config = PlatformConnectivityConfig { ..Default::default() };

        let mut builder: ConfigurationBuilderImpl = Default::default();

        StarnixSubsystem::define_configuration(
            &context,
            &(&starnix_config, &connectivity_config),
            &mut builder,
        )
        .unwrap();

        let config = builder.build();
        assert_eq!(
            config.configuration_capabilities["fuchsia.starnix.config.container.ExtraFeatures"]
                .value(),
            serde_json::json!(["network_manager", "remotevol_in_process"])
        );
    }

    #[test]
    fn test_define_configuration_mdns_wired_only_for_android() {
        let board_config: BoardConfig = Default::default();
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        // Android Starnix without an explicit product mdns.config includes mdns_wired_only.
        let mut builder: ConfigurationBuilderImpl = Default::default();
        StarnixSubsystem::define_configuration(
            &context,
            &(
                &PlatformStarnixConfig {
                    enabled: true,
                    enable_android_support: true,
                    ..Default::default()
                },
                &PlatformConnectivityConfig::default(),
            ),
            &mut builder,
        )
        .unwrap();
        assert!(builder.build().bundles.contains("mdns_wired_only"));

        // An explicit product mdns.config suppresses the default mdns_wired_only bundle.
        let mut builder: ConfigurationBuilderImpl = Default::default();
        StarnixSubsystem::define_configuration(
            &context,
            &(
                &PlatformStarnixConfig {
                    enabled: true,
                    enable_android_support: true,
                    ..Default::default()
                },
                &PlatformConnectivityConfig {
                    mdns: MdnsConfig {
                        config: Some("custom_mdns.config".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ),
            &mut builder,
        )
        .unwrap();
        assert!(!builder.build().bundles.contains("mdns_wired_only"));

        // Non-Android Starnix (e.g. workbench) does not restrict mDNS media.
        let mut builder: ConfigurationBuilderImpl = Default::default();
        StarnixSubsystem::define_configuration(
            &context,
            &(
                &PlatformStarnixConfig {
                    enabled: true,
                    enable_android_support: false,
                    ..Default::default()
                },
                &PlatformConnectivityConfig::default(),
            ),
            &mut builder,
        )
        .unwrap();
        assert!(!builder.build().bundles.contains("mdns_wired_only"));
    }

    #[test]
    fn test_define_configuration_kernel_url_default() {
        // When Starnix is enabled with no explicit kernel_url, emits void so starnix_runner's
        // manifest default (`starnix_kernel#meta/starnix_kernel.cm`) is used.
        let config =
            define_starnix_config(PlatformStarnixConfig { enabled: true, ..Default::default() })
                .unwrap();
        assert_eq!(
            config.configuration_capabilities["fuchsia.starnix.runner.KernelUrl"],
            Config::new_void()
        );

        // When Starnix is disabled, fuchsia.starnix.runner.KernelUrl is omitted since
        // starnix_support is not included.
        let config = define_starnix_config(PlatformStarnixConfig::default()).unwrap();
        assert!(
            !config.configuration_capabilities.contains_key("fuchsia.starnix.runner.KernelUrl")
        );
    }

    #[test]
    fn test_define_configuration_kernel_url_custom() {
        let absolute_url = "fuchsia-pkg://fuchsia.com/vendor_starnix_kernel#meta/starnix_kernel.cm";
        let config = define_starnix_config(PlatformStarnixConfig {
            enabled: true,
            kernel_url: Some(absolute_url.to_string()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            config.configuration_capabilities["fuchsia.starnix.runner.KernelUrl"].value(),
            serde_json::json!(absolute_url)
        );

        // A URL of exactly KERNEL_URL_MAX_SIZE bytes must be accepted.
        let prefix = "fuchsia-pkg://fuchsia.com/vendor_starnix_kernel#meta/";
        let suffix = ".cm";
        let max_resource = "a".repeat(KERNEL_URL_MAX_SIZE as usize - prefix.len() - suffix.len());
        let max_len_url = format!("{prefix}{max_resource}{suffix}");
        assert_eq!(max_len_url.len(), KERNEL_URL_MAX_SIZE as usize);
        let config = define_starnix_config(PlatformStarnixConfig {
            enabled: true,
            kernel_url: Some(max_len_url.clone()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            config.configuration_capabilities["fuchsia.starnix.runner.KernelUrl"].value(),
            serde_json::json!(max_len_url)
        );
    }

    #[test]
    fn test_define_configuration_kernel_url_invalid() {
        // Invalid component URLs (unparsable, missing resource fragment, relative, path
        // traversal, control characters) must all be rejected.
        for invalid_url in [
            "not a valid url",
            "fuchsia-pkg://fuchsia.com/vendor_starnix_kernel",
            "starnix_kernel#meta/starnix_kernel.cm",
            "vendor_starnix_kernel#meta/starnix_kernel.cm",
            "fuchsia-pkg://fuchsia.com/other/../vendor_starnix_kernel#meta/starnix_kernel.cm",
            "fuchsia-pkg://fuchsia.com/vendor_starnix_kernel\t#meta/starnix_kernel.cm",
        ] {
            let err = define_starnix_config(PlatformStarnixConfig {
                enabled: true,
                kernel_url: Some(invalid_url.to_string()),
                ..Default::default()
            })
            .err()
            .unwrap_or_else(|| panic!("expected invalid URL `{invalid_url}` to be rejected"));
            assert!(
                err.to_string().contains("must be a valid absolute `fuchsia-pkg://` component URL"),
                "unexpected error for `{invalid_url}`: {err}"
            );
        }

        // URL exceeding KERNEL_URL_MAX_SIZE bytes (while keeping each resource path segment within
        // fuchsia_url's 255-byte limit so the KERNEL_URL_MAX_SIZE check is exercised).
        let prefix = "fuchsia-pkg://fuchsia.com/vendor_starnix_kernel#meta/";
        let suffix = ".cm";
        let long_resource =
            "a".repeat(KERNEL_URL_MAX_SIZE as usize - prefix.len() - suffix.len() + 1);
        let too_long_url = format!("{prefix}{long_resource}{suffix}");
        assert_eq!(too_long_url.len(), KERNEL_URL_MAX_SIZE as usize + 1);
        let err = define_starnix_config(PlatformStarnixConfig {
            enabled: true,
            kernel_url: Some(too_long_url),
            ..Default::default()
        })
        .err()
        .expect("expected overly long kernel_url to be rejected");
        assert!(
            err.to_string().contains("exceeds maximum length"),
            "unexpected error for overly long URL: {err}"
        );

        // Setting kernel_url when Starnix is disabled fails.
        let err = define_starnix_config(PlatformStarnixConfig {
            enabled: false,
            kernel_url: Some(
                "fuchsia-pkg://fuchsia.com/vendor_starnix_kernel#meta/starnix_kernel.cm"
                    .to_string(),
            ),
            ..Default::default()
        })
        .err()
        .expect("expected kernel_url when Starnix is disabled to be rejected");
        assert!(
            err.to_string().contains("cannot be set when starnix is disabled"),
            "unexpected error for disabled Starnix: {err}"
        );
    }
}
