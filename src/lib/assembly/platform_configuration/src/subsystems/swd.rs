// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subsystems::prelude::*;
use anyhow::{Context, Result, anyhow, bail};
use assembly_config_capabilities::{Config, ConfigNestedValueType, ConfigValueType};
use assembly_config_schema::platform_settings::swd_config::{
    DEFAULT_DELIVERY_BLOB_TYPE, OtaConfigs, PolicyConfig, PolicyLabels, SwdConfig, SwdTrustStore,
    UpdateChecker, VerificationFailureAction,
};
use assembly_constants::FileEntry;
use assembly_images_config::VolumeConfig;
use camino::Utf8PathBuf;
use std::fs::File;

// openssl pkey -in src/sys/pkg/bin/system-updater/keys/manifest_dev_key.pem -pubout -outform DER | tail -c 32 | xxd -p -c 32
const OTA_MANIFEST_DEV_PUBLIC_KEY: &str =
    "b1d9c9414b0a97a225da46ce6ae05753fa69cf722da706132ced72ccf48213e9";
const OTA_MANIFEST_PUBLIC_KEY_HEX_LEN: usize = 64;
const CUP_PUBLIC_KEY_MAX_SIZE: u32 = 512;
// Value of fuchsia.pkgcache.PostCommitGcEarliestBootSeconds that disables post-commit garbage
// collection in pkg-cache, which treats any negative value as disabled.
const POST_COMMIT_GC_DISABLED: i32 = -1;
// Extra concurrency headroom for system-updater's ConcurrentBlobFetches above pkg-cache's
// BlobFetchConcurrencyLimit so pkg-cache's fetch queue stays fed across IPC/presence checks,
// image staging, and recovery blob verification (matches the 2 vs. 5 component defaults).
const SYSTEM_UPDATER_CONCURRENT_BLOB_FETCHES_HEADROOM: u16 = 3;

/// SWD Configuration implementation detail which clarifies different subsystem behavior, derived
/// from the PolicyLabels
#[derive(Debug)]
pub struct PolicyLabelDetails {
    enable_dynamic_configuration: bool,
    persisted_repos_dir: bool,
    disable_executability_restrictions: bool,
}

#[allow(dead_code)]
impl PolicyLabelDetails {
    fn from_policy_labels(policy_labels: &PolicyLabels) -> Self {
        match policy_labels {
            PolicyLabels::BaseComponentsOnly => PolicyLabelDetails {
                enable_dynamic_configuration: false,
                disable_executability_restrictions: false,
                persisted_repos_dir: false,
            },
            PolicyLabels::LocalDynamicConfig => PolicyLabelDetails {
                enable_dynamic_configuration: true,
                disable_executability_restrictions: false,
                persisted_repos_dir: false,
            },
            PolicyLabels::Unrestricted => PolicyLabelDetails {
                enable_dynamic_configuration: true,
                disable_executability_restrictions: true,
                persisted_repos_dir: true,
            },
        }
    }
}

pub(crate) struct SwdSubsystemConfig;
impl DefineSubsystemConfiguration<(&SwdConfig, &VolumeConfig)> for SwdSubsystemConfig {
    /// Configures the SWD system. If a specific field is not specified, a
    /// default will be used based on the feature set level and the build type.
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        configs: &(&SwdConfig, &VolumeConfig),
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let (subsystem_config, volume_config) = *configs;
        match &subsystem_config.update_checker {
            // The product set a specific update checker. Use that one.
            Some(update_checker) => {
                Self::set_update_checker(update_checker, context.build_type, builder)?;
                Self::set_policy_by_build_type(context.build_type, context, builder)?;
            }
            // The product does not specify. Set based on feature set level.
            None => {
                match context.feature_set_level {
                    // Standard has an update checker
                    FeatureSetLevel::Standard => {
                        let update_checker =
                            UpdateChecker::default_by_build_type(context.build_type);
                        Self::set_update_checker(&update_checker, context.build_type, builder)?;
                        Self::set_policy_by_build_type(context.build_type, context, builder)?;
                    }
                    // Utility has no update checker
                    FeatureSetLevel::Utility => {
                        builder.platform_bundle("no_update_checker")?;
                    }
                    // Bootstrap and Embeddable have neither an update checker nor the system-update
                    // realm, so do not include `no_update_checker` AIB that requires the realm.
                    FeatureSetLevel::Bootstrap => {}
                    FeatureSetLevel::Embeddable => {}
                };
            }
        }

        match context.feature_set_level {
            FeatureSetLevel::Standard => builder.platform_bundle("system_update_committer")?,
            // Utility is for non-main systems such as recovery (never a slot-booted main OS),
            // which should not commit the system, but should report the system is committed to
            // unblock GC.
            FeatureSetLevel::Utility => builder.platform_bundle("null_update_committer")?,
            // Bootstrap and Embeddable have no system-update realm.
            FeatureSetLevel::Bootstrap | FeatureSetLevel::Embeddable => {}
        }

        for tuf_config in &subsystem_config.tuf_config_paths {
            let path: Utf8PathBuf = tuf_config.clone();
            let filename = path.file_name().ok_or_else(|| {
                anyhow!("Failed to get the filename from the tuf config: {}", tuf_config)
            })?;
            builder.package("pkg-resolver").config_data(FileEntry {
                source: tuf_config.clone(),
                destination: format!("repositories/{filename}"),
            })?;
        }

        if subsystem_config.include_configurator {
            builder.platform_bundle("system_update_configurator")?;
        }

        builder.set_config_capability(
            "fuchsia.pkgcache.AllPackagesExecutable",
            Config::new(ConfigValueType::Bool, (context.build_type == &BuildType::Eng).into()),
        )?;
        builder.set_config_capability(
            "fuchsia.pkgcache.RequireSystemImage",
            Config::new(ConfigValueType::Bool, true.into()),
        )?;
        builder.set_config_capability(
            "fuchsia.pkgcache.EnableUpgradablePackages",
            Config::new(ConfigValueType::Bool, subsystem_config.enable_upgradable_packages.into()),
        )?;
        let use_driver_blob_paging = matches!(volume_config, VolumeConfig::Fxfs);
        builder.set_config_capability(
            "fuchsia.pkgcache.UseDriverBlobPaging",
            Config::new(ConfigValueType::Bool, use_driver_blob_paging.into()),
        )?;
        if subsystem_config.post_commit_gc_earliest_boot_seconds.is_some() {
            context.ensure_feature_set_level(
                &[FeatureSetLevel::Standard, FeatureSetLevel::Utility],
                "Post-commit garbage collection",
            )?;
        }
        let post_commit_gc_earliest_boot_seconds = subsystem_config
            .post_commit_gc_earliest_boot_seconds
            .map(i32::from)
            .unwrap_or(POST_COMMIT_GC_DISABLED);
        builder.set_config_capability(
            "fuchsia.pkgcache.PostCommitGcEarliestBootSeconds",
            Config::new(ConfigValueType::Int32, post_commit_gc_earliest_boot_seconds.into()),
        )?;

        if let Some(limit) = subsystem_config.blob_fetch_concurrency_limit {
            context.ensure_feature_set_level(
                &[FeatureSetLevel::Standard, FeatureSetLevel::Utility],
                "Blob fetch concurrency limit",
            )?;
            builder.set_config_capability(
                "fuchsia.pkgcache.BlobFetchConcurrencyLimit",
                Config::new(ConfigValueType::Uint16, limit.get().into()),
            )?;
            builder.set_config_capability(
                "fuchsia.system-updater.ConcurrentBlobFetches",
                Config::new(
                    ConfigValueType::Uint16,
                    limit
                        .get()
                        .saturating_add(SYSTEM_UPDATER_CONCURRENT_BLOB_FETCHES_HEADROOM)
                        .into(),
                ),
            )?;
        } else {
            builder.set_config_capability(
                "fuchsia.pkgcache.BlobFetchConcurrencyLimit",
                Config::new_void(),
            )?;
            builder.set_config_capability(
                "fuchsia.system-updater.ConcurrentBlobFetches",
                Config::new_void(),
            )?;
        }

        let delivery_blob_type =
            subsystem_config.delivery_blob_type.unwrap_or(DEFAULT_DELIVERY_BLOB_TYPE);
        match (delivery_blob_type, volume_config) {
            (1 | 2, _) | (3, VolumeConfig::Fxfs) => {}
            (3, VolumeConfig::Fvm(_)) => {
                bail!("delivery_blob_type 3 is only supported with Fxfs");
            }
            _ => {
                bail!("Invalid delivery_blob_type {delivery_blob_type}; expected 1, 2, or 3");
            }
        }
        builder.set_config_capability(
            "fuchsia.pkgresolver.DeliveryBlobType",
            Config::new(ConfigValueType::Uint32, delivery_blob_type.into()),
        )?;

        let manifest_public_keys = if subsystem_config.ota_manifest_public_keys.is_empty()
            && matches!(context.build_type, BuildType::UserDebug | BuildType::Eng)
        {
            // Include a default dev key in userdebug and eng builds.
            [OTA_MANIFEST_DEV_PUBLIC_KEY].into()
        } else {
            for key in &subsystem_config.ota_manifest_public_keys {
                if key.len() != OTA_MANIFEST_PUBLIC_KEY_HEX_LEN {
                    bail!(
                        "OTA manifest public key must be {} hex characters, but {:?} has {}",
                        OTA_MANIFEST_PUBLIC_KEY_HEX_LEN,
                        key,
                        key.len(),
                    );
                }
            }
            (&*subsystem_config.ota_manifest_public_keys).into()
        };

        builder.set_config_capability(
            "fuchsia.system-updater.ManifestPublicKeys",
            Config::new(
                ConfigValueType::Vector {
                    nested_type: ConfigNestedValueType::String {
                        max_size: OTA_MANIFEST_PUBLIC_KEY_HEX_LEN as u32,
                    },
                    max_count: 10,
                },
                manifest_public_keys,
            ),
        )?;

        builder.set_config_capability(
            "fuchsia.system-updater.ExcessiveUpdateDurationSeconds",
            match subsystem_config.excessive_update_duration_seconds {
                Some(d) => Config::new(ConfigValueType::Uint32, d.into()),
                None => Config::new_void(),
            },
        )?;

        if matches!(context.feature_set_level, FeatureSetLevel::Standard | FeatureSetLevel::Utility)
        {
            let bundle_name = match subsystem_config.trust_store {
                SwdTrustStore::Public => "swd_trust_store_public",
                SwdTrustStore::Restricted => "swd_trust_store_restricted",
            };
            builder.platform_bundle(bundle_name)?;
        }

        Ok(())
    }
}

impl SwdSubsystemConfig {
    /// Configure which AIB to select based on the UpdateChecker
    fn set_update_checker(
        update_checker: &UpdateChecker,
        build_type: &BuildType,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        match update_checker {
            UpdateChecker::OmahaClient(OtaConfigs {
                channels_path,
                policy_config,
                include_empty_eager_config,
                cup_public_key,
                ..
            }) => {
                if *include_empty_eager_config {
                    if build_type == &BuildType::User {
                        bail!("The empty_eager_config cannot be enabled on user builds");
                    }
                    if cup_public_key.is_some() {
                        bail!(
                            "include_empty_eager_config and cup_public_key cannot both be enabled"
                        );
                    }
                    builder.platform_bundle("omaha_client_empty_eager_config")?;
                }

                builder.platform_bundle("omaha_client")?;
                builder.set_config_capability(
                    "fuchsia.omaha.PeriodicIntervalMinutes",
                    Config::new(
                        ConfigValueType::Uint16,
                        policy_config.periodic_interval_minutes.into(),
                    ),
                )?;
                builder.set_config_capability(
                    "fuchsia.omaha.StartupDelaySeconds",
                    Config::new(
                        ConfigValueType::Uint16,
                        policy_config.startup_delay_seconds.into(),
                    ),
                )?;
                builder.set_config_capability(
                    "fuchsia.omaha.AllowRebootWhenIdle",
                    Config::new(ConfigValueType::Bool, policy_config.allow_reboot_when_idle.into()),
                )?;
                builder.set_config_capability(
                    "fuchsia.omaha.RetryDelaySeconds",
                    Config::new(ConfigValueType::Uint16, policy_config.retry_delay_seconds.into()),
                )?;
                builder.set_config_capability(
                    "fuchsia.omaha.FuzzPercentageRange",
                    Config::new(ConfigValueType::Uint8, policy_config.fuzz_percentage_range.into()),
                )?;

                let (cup_public_key_id, cup_public_key_pem) = match cup_public_key {
                    Some(cup_public_key) => {
                        if cup_public_key.key.is_empty() {
                            bail!("cup_public_key.key must not be empty");
                        }
                        if cup_public_key.key.len() > CUP_PUBLIC_KEY_MAX_SIZE as usize {
                            bail!(
                                "cup_public_key.key exceeds maximum length of {} bytes (got {})",
                                CUP_PUBLIC_KEY_MAX_SIZE,
                                cup_public_key.key.len(),
                            );
                        }
                        cup_public_key.key.parse::<p256::ecdsa::VerifyingKey>().context(
                            "cup_public_key.key is not a valid PEM-encoded ECDSA P-256 public key",
                        )?;
                        (
                            Config::new(ConfigValueType::Uint64, cup_public_key.id.into()),
                            Config::new(
                                ConfigValueType::String { max_size: CUP_PUBLIC_KEY_MAX_SIZE },
                                cup_public_key.key.clone().into(),
                            ),
                        )
                    }
                    None => (Config::new_void(), Config::new_void()),
                };
                builder.set_config_capability(
                    "fuchsia.omaha.AllowVbmetaCupPublicKeyOverride",
                    Config::new(ConfigValueType::Bool, (build_type != &BuildType::User).into()),
                )?;
                builder.set_config_capability("fuchsia.omaha.CupPublicKeyId", cup_public_key_id)?;
                builder.set_config_capability("fuchsia.omaha.CupPublicKey", cup_public_key_pem)?;

                if let Some(channel_config) = channels_path {
                    builder.package("omaha-client").config_data(FileEntry {
                        source: channel_config.clone(),
                        destination: "channel_config.json".into(),
                    })?;
                }
            }
            UpdateChecker::SystemUpdateChecker => {
                builder.platform_bundle("system_update_checker")?;
            }
            UpdateChecker::ProductProvided => {
                builder.platform_bundle("product_provided_update_checker")?;
            }
        }
        Ok(())
    }

    fn set_policy_by_build_type(
        build_type: &BuildType,
        context: &ConfigurationContext<'_>,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let gendir = context.get_gendir().context("Getting gendir for swd")?;

        let policy = PolicyLabels::default_by_build_type(build_type);
        let policy = PolicyLabelDetails::from_policy_labels(&policy);

        let write_config = |name: &str, value: serde_json::Value| -> Result<Utf8PathBuf> {
            let path = gendir.join(name);
            let file = File::create(&path).with_context(|| format!("Creating config: {name}"))?;
            serde_json::to_writer_pretty(file, &value)
                .with_context(|| format!("Writing config: {name}"))?;
            Ok(path)
        };

        if policy.persisted_repos_dir {
            let source = write_config(
                "pkg_resolver_repo_config.json",
                serde_json::json!({
                    "persisted_repos_dir": "repos",
                }),
            )?;
            builder
                .package("pkg-resolver")
                .config_data(FileEntry { source, destination: "persisted_repos_dir.json".into() })
                .context("Adding persisted repos dir config")?;
        }

        if policy.enable_dynamic_configuration {
            let source = write_config(
                "pkg_resolver_config.json",
                serde_json::json!({
                    "enable_dynamic_configuration": true,
                }),
            )?;
            builder
                .package("pkg-resolver")
                .config_data(FileEntry { source, destination: "config.json".into() })
                .context("Adding dynamic configuration config")?;
        }

        if policy.disable_executability_restrictions {
            builder.platform_bundle("pkgfs_disable_executability_restrictions")?;
        }

        Ok(())
    }
}

impl DefaultByBuildType for UpdateChecker {
    fn default_by_build_type(build_type: &BuildType) -> Self {
        match build_type {
            BuildType::Eng => UpdateChecker::SystemUpdateChecker,
            BuildType::UserDebug => UpdateChecker::OmahaClient(OtaConfigs {
                channels_path: None,
                server_url: None,
                policy_config: PolicyConfig::default(),
                include_empty_eager_config: false,
                cup_public_key: None,
            }),
            BuildType::User => UpdateChecker::OmahaClient(OtaConfigs {
                channels_path: None,
                server_url: None,
                policy_config: PolicyConfig::default(),
                include_empty_eager_config: false,
                cup_public_key: None,
            }),
        }
    }
}
impl DefaultByBuildType for PolicyLabels {
    fn default_by_build_type(build_type: &BuildType) -> Self {
        match build_type {
            BuildType::Eng => PolicyLabels::Unrestricted,
            BuildType::UserDebug => PolicyLabels::LocalDynamicConfig,
            BuildType::User => PolicyLabels::BaseComponentsOnly,
        }
    }
}

/// SWD Configuration implementation detail which allows the product owner to define custom failure
/// recovery rules for the system-update-committer
#[derive(Clone, Debug, PartialEq)]
struct VerificationFailureConfigDetails {
    enable: bool,
    blobfs: String,
}

impl VerificationFailureConfigDetails {
    #[allow(dead_code)]
    fn from_verification_failure_config(vfc: VerificationFailureAction) -> Self {
        match vfc {
            VerificationFailureAction::Reboot => VerificationFailureConfigDetails {
                enable: true,
                blobfs: "reboot_on_failure".to_string(),
            },
            VerificationFailureAction::Disabled => {
                VerificationFailureConfigDetails { enable: false, blobfs: "ignore".to_string() }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subsystems::ConfigurationBuilderImpl;
    use assembly_config_schema::platform_settings::swd_config::CupPublicKey;
    use std::num::NonZeroU16;
    use test_case::test_case;

    #[test]
    fn test_swd_config_default_from_build_type_eng() {
        let build_type = &BuildType::Eng;
        let config = SwdConfig {
            policy: None,
            update_checker: None,
            on_verification_failure: VerificationFailureAction::default(),
            tuf_config_paths: vec![],
            ..Default::default()
        };
        let policy = config.policy.value_or_default_from_build_type(build_type);
        let update_checker = config.update_checker.value_or_default_from_build_type(build_type);
        let on_verification_failure = VerificationFailureAction::default();

        assert_eq!(policy, PolicyLabels::Unrestricted);
        assert_eq!(update_checker, UpdateChecker::SystemUpdateChecker);
        assert_eq!(on_verification_failure, VerificationFailureAction::Reboot);
    }
    #[test]
    fn test_swd_config_default_from_build_type_userdebug() {
        let build_type = &BuildType::UserDebug;
        let config = SwdConfig {
            policy: None,
            update_checker: None,
            on_verification_failure: VerificationFailureAction::default(),
            tuf_config_paths: vec![],
            ..Default::default()
        };
        let policy = config.policy.value_or_default_from_build_type(build_type);
        let update_checker = config.update_checker.value_or_default_from_build_type(build_type);
        let on_verification_failure = VerificationFailureAction::default();

        assert_eq!(policy, PolicyLabels::LocalDynamicConfig);
        assert_eq!(
            update_checker,
            UpdateChecker::OmahaClient(OtaConfigs {
                channels_path: None,
                server_url: None,
                policy_config: PolicyConfig::default(),
                include_empty_eager_config: false,
                cup_public_key: None,
            })
        );
        assert_eq!(on_verification_failure, VerificationFailureAction::Reboot);
    }
    #[test]
    fn test_swd_config_default_from_build_type_user() {
        let build_type = &BuildType::User;
        let config = SwdConfig {
            policy: None,
            update_checker: None,
            on_verification_failure: VerificationFailureAction::default(),
            tuf_config_paths: vec![],
            ..Default::default()
        };
        let policy = config.policy.value_or_default_from_build_type(build_type);
        let update_checker = config.update_checker.value_or_default_from_build_type(build_type);
        let on_verification_failure = VerificationFailureAction::default();

        assert_eq!(policy, PolicyLabels::BaseComponentsOnly);
        assert_eq!(
            update_checker,
            UpdateChecker::OmahaClient(OtaConfigs {
                channels_path: None,
                server_url: None,
                policy_config: PolicyConfig::default(),
                include_empty_eager_config: false,
                cup_public_key: None,
            })
        );
        assert_eq!(on_verification_failure, VerificationFailureAction::Reboot);
    }

    #[test]
    fn test_swd_trust_store_config() {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &Default::default(),
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        // Case 1: Default (should be public)
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig::default();
            let result = SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            );
            assert!(result.is_ok());
            let completed_config = builder.build();
            assert!(completed_config.bundles.contains("swd_trust_store_public"));
            assert!(!completed_config.bundles.contains("swd_trust_store_restricted"));
        }

        // Case 2: Explicitly "restricted"
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig { trust_store: SwdTrustStore::Restricted, ..Default::default() };
            let result = SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            );
            assert!(result.is_ok());
            let completed_config = builder.build();
            assert!(completed_config.bundles.contains("swd_trust_store_restricted"));
            assert!(!completed_config.bundles.contains("swd_trust_store_public"));
        }

        // Case 3: Explicitly "public"
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig { trust_store: SwdTrustStore::Public, ..Default::default() };
            let result = SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            );
            assert!(result.is_ok());
            let completed_config = builder.build();
            assert!(completed_config.bundles.contains("swd_trust_store_public"));
            assert!(!completed_config.bundles.contains("swd_trust_store_restricted"));
        }
    }

    #[test]
    fn test_excessive_update_duration_seconds_config() {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &Default::default(),
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        // Default: None -> void
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig::default();
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            let completed_config = builder.build();
            assert_eq!(
                completed_config
                    .configuration_capabilities
                    .get("fuchsia.system-updater.ExcessiveUpdateDurationSeconds"),
                Some(&Config::new_void()),
            );
        }

        // Configured: Some(3600) -> Uint32(3600)
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config =
                SwdConfig { excessive_update_duration_seconds: Some(3600), ..Default::default() };
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            let completed_config = builder.build();
            assert_eq!(
                completed_config
                    .configuration_capabilities
                    .get("fuchsia.system-updater.ExcessiveUpdateDurationSeconds"),
                Some(&Config::new(ConfigValueType::Uint32, 3600.into())),
            );
        }
    }

    #[test]
    fn test_use_driver_blob_paging_config() {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &Default::default(),
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        // Default with Fxfs: true
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig::default();
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            let completed_config = builder.build();
            assert_eq!(
                completed_config
                    .configuration_capabilities
                    .get("fuchsia.pkgcache.UseDriverBlobPaging"),
                Some(&Config::new(ConfigValueType::Bool, true.into())),
            );
        }

        // Default with Fvm: false
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig::default();
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fvm(Default::default())),
                &mut builder,
            )
            .unwrap();
            let completed_config = builder.build();
            assert_eq!(
                completed_config
                    .configuration_capabilities
                    .get("fuchsia.pkgcache.UseDriverBlobPaging"),
                Some(&Config::new(ConfigValueType::Bool, false.into())),
            );
        }
    }

    #[test]
    fn test_post_commit_gc_earliest_boot_seconds_config() {
        let board_config = Default::default();
        let make_context = |feature_set_level| ConfigurationContext {
            feature_set_level,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };
        let context = make_context(&FeatureSetLevel::Standard);

        // Default: disabled
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig::default();
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            let completed_config = builder.build();
            assert_eq!(
                completed_config
                    .configuration_capabilities
                    .get("fuchsia.pkgcache.PostCommitGcEarliestBootSeconds"),
                Some(&Config::new(ConfigValueType::Int32, (-1).into())),
            );
        }

        // Configured: 0 and 300 on Standard and Utility
        for level in [&FeatureSetLevel::Standard, &FeatureSetLevel::Utility] {
            let context = make_context(level);
            for seconds in [0u16, 300] {
                let mut builder: ConfigurationBuilderImpl = Default::default();
                let config = SwdConfig {
                    post_commit_gc_earliest_boot_seconds: Some(seconds),
                    ..Default::default()
                };
                SwdSubsystemConfig::define_configuration(
                    &context,
                    &(&config, &VolumeConfig::Fxfs),
                    &mut builder,
                )
                .unwrap();
                let completed_config = builder.build();
                assert_eq!(
                    completed_config
                        .configuration_capabilities
                        .get("fuchsia.pkgcache.PostCommitGcEarliestBootSeconds"),
                    Some(&Config::new(ConfigValueType::Int32, seconds.into())),
                );
            }
        }

        // Disallowed when configured on Bootstrap or Embeddable, allowed when unset (None)
        for level in [&FeatureSetLevel::Bootstrap, &FeatureSetLevel::Embeddable] {
            let context = make_context(level);

            let mut builder: ConfigurationBuilderImpl = Default::default();
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&SwdConfig::default(), &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            assert_eq!(
                builder
                    .build()
                    .configuration_capabilities
                    .get("fuchsia.pkgcache.PostCommitGcEarliestBootSeconds"),
                Some(&Config::new(ConfigValueType::Int32, (-1).into())),
            );

            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config =
                SwdConfig { post_commit_gc_earliest_boot_seconds: Some(300), ..Default::default() };
            assert!(
                SwdSubsystemConfig::define_configuration(
                    &context,
                    &(&config, &VolumeConfig::Fxfs),
                    &mut builder,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn test_delivery_blob_type_config() {
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &Default::default(),
            gendir: Default::default(),
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        // Default: None -> Uint32(1)
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig::default();
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            let completed_config = builder.build();
            assert_eq!(
                completed_config
                    .configuration_capabilities
                    .get("fuchsia.pkgresolver.DeliveryBlobType"),
                Some(&Config::new(ConfigValueType::Uint32, 1.into())),
            );
        }

        // Configured: Some(2) -> Uint32(2)
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig { delivery_blob_type: Some(2), ..Default::default() };
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            let completed_config = builder.build();
            assert_eq!(
                completed_config
                    .configuration_capabilities
                    .get("fuchsia.pkgresolver.DeliveryBlobType"),
                Some(&Config::new(ConfigValueType::Uint32, 2.into())),
            );
        }

        // Configured: Some(3) is valid on Fxfs, rejected on FVM/Blobfs.
        {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig { delivery_blob_type: Some(3), ..Default::default() };
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            assert_eq!(
                builder
                    .build()
                    .configuration_capabilities
                    .get("fuchsia.pkgresolver.DeliveryBlobType"),
                Some(&Config::new(ConfigValueType::Uint32, 3.into())),
            );

            let mut fvm_builder: ConfigurationBuilderImpl = Default::default();
            assert!(
                SwdSubsystemConfig::define_configuration(
                    &context,
                    &(&config, &VolumeConfig::Fvm(Default::default())),
                    &mut fvm_builder,
                )
                .is_err()
            );
        }

        // Invalid values (0 / Reserved and >= 4) are rejected.
        for invalid in [0, 4] {
            let mut builder: ConfigurationBuilderImpl = Default::default();
            let config = SwdConfig { delivery_blob_type: Some(invalid), ..Default::default() };
            assert!(
                SwdSubsystemConfig::define_configuration(
                    &context,
                    &(&config, &VolumeConfig::Fxfs),
                    &mut builder,
                )
                .is_err()
            );
        }
    }

    const TEST_CUP_PUBLIC_KEY_PEM: &str = "-----BEGIN PUBLIC KEY-----\n\
        MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEHKz/tV8vLO/YnYnrN0smgRUkUoAt\n\
        7qCZFgaBN9g5z3/EgaREkjBNfvZqwRe+/oOo0I8VXytS+fYY3URwKQSODw==\n\
        -----END PUBLIC KEY-----";

    #[test]
    fn test_cup_public_key_config() {
        let cup_public_key = CupPublicKey { id: 16, key: TEST_CUP_PUBLIC_KEY_PEM.to_string() };

        for build_type in [BuildType::User, BuildType::UserDebug, BuildType::Eng] {
            let tempdir = tempfile::tempdir().unwrap();
            let gendir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
            let context = ConfigurationContext {
                feature_set_level: &FeatureSetLevel::Standard,
                build_type: &build_type,
                board_config: &Default::default(),
                gendir,
                resource_dir: Default::default(),
                developer_only_options: Default::default(),
            };

            // Unset: capabilities are void.
            {
                let config = SwdConfig {
                    update_checker: Some(UpdateChecker::OmahaClient(OtaConfigs::default())),
                    ..Default::default()
                };
                let mut builder: ConfigurationBuilderImpl = Default::default();
                SwdSubsystemConfig::define_configuration(
                    &context,
                    &(&config, &VolumeConfig::Fxfs),
                    &mut builder,
                )
                .unwrap();
                let completed = builder.build();
                let expected_allow_vbmeta_override = match build_type {
                    BuildType::User => false,
                    BuildType::UserDebug | BuildType::Eng => true,
                };
                assert_eq!(
                    completed
                        .configuration_capabilities
                        .get("fuchsia.omaha.AllowVbmetaCupPublicKeyOverride"),
                    Some(&Config::new(
                        ConfigValueType::Bool,
                        expected_allow_vbmeta_override.into()
                    )),
                );
                assert_eq!(
                    completed.configuration_capabilities.get("fuchsia.omaha.CupPublicKeyId"),
                    Some(&Config::new_void()),
                );
                assert_eq!(
                    completed.configuration_capabilities.get("fuchsia.omaha.CupPublicKey"),
                    Some(&Config::new_void()),
                );
            }

            // Configured: capabilities carry key ID and PEM without touching pkg-resolver.
            {
                let config = SwdConfig {
                    update_checker: Some(UpdateChecker::OmahaClient(OtaConfigs {
                        cup_public_key: Some(cup_public_key.clone()),
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                let mut builder: ConfigurationBuilderImpl = Default::default();
                SwdSubsystemConfig::define_configuration(
                    &context,
                    &(&config, &VolumeConfig::Fxfs),
                    &mut builder,
                )
                .unwrap();
                let completed = builder.build();

                assert!(completed.bundles.contains("omaha_client"));
                assert!(!completed.bundles.contains("omaha_client_empty_eager_config"));
                assert_eq!(
                    completed.configuration_capabilities.get("fuchsia.omaha.CupPublicKeyId"),
                    Some(&Config::new(ConfigValueType::Uint64, 16u64.into())),
                );
                assert_eq!(
                    completed.configuration_capabilities.get("fuchsia.omaha.CupPublicKey"),
                    Some(&Config::new(
                        ConfigValueType::String { max_size: CUP_PUBLIC_KEY_MAX_SIZE },
                        TEST_CUP_PUBLIC_KEY_PEM.into(),
                    )),
                );
                if let Some(pkg_resolver_config) = completed.package_configs.get("pkg-resolver") {
                    assert!(
                        !pkg_resolver_config.config_data.contains_key("eager_package_config.json")
                    );
                }
            }
        }
    }

    #[test]
    fn test_cup_public_key_validation() {
        let tempdir = tempfile::tempdir().unwrap();
        let gendir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::UserDebug,
            board_config: &Default::default(),
            gendir,
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        let invalid_configs = [
            // Conflicts with include_empty_eager_config.
            OtaConfigs {
                include_empty_eager_config: true,
                cup_public_key: Some(CupPublicKey {
                    id: 16,
                    key: TEST_CUP_PUBLIC_KEY_PEM.to_string(),
                }),
                ..Default::default()
            },
            // Empty key string.
            OtaConfigs {
                cup_public_key: Some(CupPublicKey { id: 16, key: String::new() }),
                ..Default::default()
            },
            // Exceeds max size.
            OtaConfigs {
                cup_public_key: Some(CupPublicKey {
                    id: 16,
                    key: "a".repeat(CUP_PUBLIC_KEY_MAX_SIZE as usize + 1),
                }),
                ..Default::default()
            },
            // Not valid PEM.
            OtaConfigs {
                cup_public_key: Some(CupPublicKey { id: 16, key: "not-a-valid-pem".to_string() }),
                ..Default::default()
            },
            // Truncated / malformed PEM.
            OtaConfigs {
                cup_public_key: Some(CupPublicKey {
                    id: 16,
                    key: "-----BEGIN PUBLIC KEY-----\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQc=\n-----END PUBLIC KEY-----"
                        .to_string(),
                }),
                ..Default::default()
            },
            // Valid PEM for a non-P-256 key (Ed25519 SPKI).
            OtaConfigs {
                cup_public_key: Some(CupPublicKey {
                    id: 16,
                    key: "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\n-----END PUBLIC KEY-----"
                        .to_string(),
                }),
                ..Default::default()
            },
        ];

        for ota_configs in invalid_configs {
            let config = SwdConfig {
                update_checker: Some(UpdateChecker::OmahaClient(ota_configs)),
                ..Default::default()
            };
            let mut builder: ConfigurationBuilderImpl = Default::default();
            assert!(
                SwdSubsystemConfig::define_configuration(
                    &context,
                    &(&config, &VolumeConfig::Fxfs),
                    &mut builder,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn test_system_update_committer_selection() {
        let board_config = Default::default();
        let tempdir = tempfile::tempdir().unwrap();
        let gendir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();

        let cases = [
            // Standard uses the real committer with default or explicit update checker.
            (FeatureSetLevel::Standard, SwdConfig::default(), Some("system_update_committer")),
            (
                FeatureSetLevel::Standard,
                SwdConfig {
                    update_checker: Some(UpdateChecker::ProductProvided),
                    ..Default::default()
                },
                Some("system_update_committer"),
            ),
            // Utility uses the null committer with default or explicit update checker.
            (FeatureSetLevel::Utility, SwdConfig::default(), Some("null_update_committer")),
            (
                FeatureSetLevel::Utility,
                SwdConfig {
                    update_checker: Some(UpdateChecker::ProductProvided),
                    ..Default::default()
                },
                Some("null_update_committer"),
            ),
            // Bootstrap and Embeddable have no system-update realm, so include neither committer.
            (FeatureSetLevel::Bootstrap, SwdConfig::default(), None),
            (FeatureSetLevel::Embeddable, SwdConfig::default(), None),
        ];

        for (level, swd_config, expected_bundle) in &cases {
            let context = ConfigurationContext {
                feature_set_level: level,
                build_type: &BuildType::UserDebug,
                board_config: &board_config,
                gendir: gendir.clone(),
                resource_dir: Default::default(),
                developer_only_options: Default::default(),
            };
            let mut builder: ConfigurationBuilderImpl = Default::default();
            SwdSubsystemConfig::define_configuration(
                &context,
                &(swd_config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .unwrap();
            let completed = builder.build();
            assert_eq!(
                completed.bundles.contains("system_update_committer"),
                *expected_bundle == Some("system_update_committer"),
                "unexpected system_update_committer for {level:?}"
            );
            assert_eq!(
                completed.bundles.contains("null_update_committer"),
                *expected_bundle == Some("null_update_committer"),
                "unexpected null_update_committer for {level:?}"
            );
        }
    }

    #[test_case(FeatureSetLevel::Standard)]
    #[test_case(FeatureSetLevel::Utility)]
    fn test_blob_fetch_concurrency_limit_config(feature_set_level: FeatureSetLevel) {
        // Guards that `system-updater` gets +3 headroom above `pkg-cache`'s limit on both
        // supported feature set levels so `pkg-cache`'s fetch queue stays fed.
        let tempdir = tempfile::tempdir().unwrap();
        let gendir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
        let context = ConfigurationContext {
            feature_set_level: &feature_set_level,
            gendir,
            ..ConfigurationContext::default_for_tests()
        };
        let config =
            SwdConfig { blob_fetch_concurrency_limit: NonZeroU16::new(8), ..Default::default() };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        SwdSubsystemConfig::define_configuration(
            &context,
            &(&config, &VolumeConfig::Fxfs),
            &mut builder,
        )
        .unwrap();
        let completed = builder.build();
        assert_eq!(
            completed.configuration_capabilities.get("fuchsia.pkgcache.BlobFetchConcurrencyLimit"),
            Some(&Config::new(ConfigValueType::Uint16, 8u16.into())),
        );
        assert_eq!(
            completed
                .configuration_capabilities
                .get("fuchsia.system-updater.ConcurrentBlobFetches"),
            Some(&Config::new(ConfigValueType::Uint16, 11u16.into())),
        );
    }

    #[test]
    fn test_blob_fetch_concurrency_limit_config_saturates() {
        // Guards that adding `system-updater` headroom saturates at `u16::MAX` rather than
        // overflowing when a product sets the maximum possible limit.
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Utility,
            ..ConfigurationContext::default_for_tests()
        };
        let max_config = SwdConfig {
            blob_fetch_concurrency_limit: NonZeroU16::new(u16::MAX),
            ..Default::default()
        };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        SwdSubsystemConfig::define_configuration(
            &context,
            &(&max_config, &VolumeConfig::Fxfs),
            &mut builder,
        )
        .unwrap();
        let completed = builder.build();
        assert_eq!(
            completed.configuration_capabilities.get("fuchsia.pkgcache.BlobFetchConcurrencyLimit"),
            Some(&Config::new(ConfigValueType::Uint16, u16::MAX.into())),
        );
        assert_eq!(
            completed
                .configuration_capabilities
                .get("fuchsia.system-updater.ConcurrentBlobFetches"),
            Some(&Config::new(ConfigValueType::Uint16, u16::MAX.into())),
        );
    }

    #[test_case(FeatureSetLevel::Bootstrap)]
    #[test_case(FeatureSetLevel::Embeddable)]
    fn test_blob_fetch_concurrency_limit_config_disallowed_feature_set_levels(
        feature_set_level: FeatureSetLevel,
    ) {
        // Guards that configuring blob fetch concurrency fails assembly on feature set levels
        // without the SWD components rather than silently accepting an ineffective setting.
        let context = ConfigurationContext {
            feature_set_level: &feature_set_level,
            build_type: &BuildType::Eng,
            ..ConfigurationContext::default_for_tests()
        };
        let config =
            SwdConfig { blob_fetch_concurrency_limit: NonZeroU16::new(8), ..Default::default() };
        let mut builder: ConfigurationBuilderImpl = Default::default();
        assert!(
            SwdSubsystemConfig::define_configuration(
                &context,
                &(&config, &VolumeConfig::Fxfs),
                &mut builder,
            )
            .is_err()
        );
    }
}
