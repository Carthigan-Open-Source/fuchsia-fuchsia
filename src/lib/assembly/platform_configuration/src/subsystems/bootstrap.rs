// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::collections::BTreeSet;
use std::io::Write as _;

use crate::subsystems::prelude::*;
use crate::util;
use anyhow::{Context, ensure};
use assembly_config_schema::assembly_input_bundle::{
    CompiledComponentDefinition, CompiledPackageDefinition,
};
use assembly_config_schema::platform_settings::recovery_config::{RecoveryConfig, SystemRecovery};
use assembly_config_schema::platform_settings::starnix_config::PlatformStarnixConfig;
use assembly_constants::{BootfsCompiledPackageDestination, CompiledPackageDestination};
use cml::types::document::Document;
use cml::types::offer::{Offer, OfferFromRef, OfferToRef};

const VENDOR_DRIVER_SERVICES_DICT: &str = "starnix-vendor-driver-services";
const VENDOR_DRIVER_SERVICES_BOOTSTRAP_OFFERS_SHARD: &str =
    "starnix_vendor_driver_services_offers.bootstrap_shard.cml";

/// Owns the creation of the `bootstrap` compiled package so that all generated `#bootstrap` CML
/// shards are assembled by a single subsystem.
pub(crate) struct BootstrapSubsystem;

impl DefineSubsystemConfiguration<(&RecoveryConfig, &PlatformStarnixConfig)>
    for BootstrapSubsystem
{
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        configs: &(&RecoveryConfig, &PlatformStarnixConfig),
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        let (recovery_config, starnix_config) = *configs;

        let recovery_shard = if let Some(SystemRecovery::Bootfs(bootfs_recovery_config)) =
            &recovery_config.system_recovery
        {
            // Bootfs recovery can be part of a product directly and so is allowed at Standard.
            context.ensure_feature_set_level(
                &[FeatureSetLevel::Utility, FeatureSetLevel::Standard],
                "Bootfs Recovery",
            )?;

            let cml_template = context.get_resource("bootfs_recovery.bootstrap_shard.cml.template");
            let cml_template = std::fs::read_to_string(cml_template.clone())
                .with_context(|| format!("Reading template: {cml_template}"))?;

            let cml = util::render_bootfs_cml_template(
                &bootfs_recovery_config.product_component_url,
                !bootfs_recovery_config.disable_eager_startup,
                &cml_template,
            )?;

            let gendir = context.get_gendir().context("getting gen dir for bootstrap subsystem")?;
            let cml_path = gendir.join("bootfs_recovery.cml");
            let mut cml_file = std::fs::File::create(&cml_path)
                .with_context(|| format!("Creating cml file: {cml_path}"))?;
            cml_file
                .write_all(cml.as_bytes())
                .with_context(|| format!("Writing cml file: {cml_path}"))?;
            Some(cml_path)
        } else {
            None
        };

        let starnix_vendor_driver_services_shard = if starnix_config.enabled {
            if !starnix_config.vendor_driver_services.is_empty() {
                let mut service_names =
                    Vec::with_capacity(starnix_config.vendor_driver_services.len());
                let mut seen = BTreeSet::new();
                for service in &starnix_config.vendor_driver_services {
                    let name = cml::Name::new(service).with_context(|| {
                        format!(
                            "invalid service name `{service}` in platform.starnix.vendor_driver_services"
                        )
                    })?;
                    ensure!(
                        seen.insert(name.clone()),
                        "duplicate service `{service}` in platform.starnix.vendor_driver_services"
                    );
                    service_names.push(name);
                }

                // `#full-drivers` is only present on eng builds (see DriverFrameworkSubsystemConfig).
                let mut driver_collections = vec![
                    OfferFromRef::Named(cml::Name::new("boot-drivers")?),
                    OfferFromRef::Named(cml::Name::new("base-drivers")?),
                ];
                if *context.build_type == BuildType::Eng {
                    driver_collections.push(OfferFromRef::Named(cml::Name::new("full-drivers")?));
                }

                // Generates a `#bootstrap` shard merging `vendor_driver_services` from the active
                // driver collections (`#boot-drivers`, `#base-drivers`, and `#full-drivers` on eng
                // builds) into the `starnix-vendor-driver-services` dictionary declared and routed
                // by the `starnix_vendor_driver_services` AIB:
                //
                // {
                //     offer: [
                //         {
                //             service: [
                //                 "fuchsia.vendor.foo.Service",
                //                 ...
                //             ],
                //             from: [
                //                 "#boot-drivers",
                //                 "#base-drivers",
                //                 "#full-drivers", // eng builds only
                //             ],
                //             to: "self/starnix-vendor-driver-services",
                //         },
                //     ],
                // }
                //
                // Component Manager aggregates service instances across all listed driver
                // collections into `self/starnix-vendor-driver-services`, matching
                // `driver-services-for-session`.
                let bootstrap_cml = Document {
                    offer: Some(vec![Offer {
                        service: Some(cml::OneOrMany::Many(service_names)),
                        ..Offer::empty(
                            cml::OneOrMany::Many(driver_collections),
                            OfferToRef::OwnDictionary(cml::Name::new(VENDOR_DRIVER_SERVICES_DICT)?)
                                .into(),
                        )
                    }]),
                    ..Default::default()
                };

                let gendir =
                    context.get_gendir().context("getting gen dir for bootstrap subsystem")?;
                let cml_path = gendir.join(VENDOR_DRIVER_SERVICES_BOOTSTRAP_OFFERS_SHARD);
                let mut cml_file = std::fs::File::create(&cml_path)
                    .with_context(|| format!("Creating cml file: {cml_path}"))?;
                cml_file
                    .write_all(serde_json::to_string_pretty(&bootstrap_cml)?.as_bytes())
                    .with_context(|| format!("Writing cml file: {cml_path}"))?;
                Some(cml_path)
            } else {
                None
            }
        } else {
            ensure!(
                starnix_config.vendor_driver_services.is_empty(),
                "platform.starnix.vendor_driver_services cannot be set when starnix is disabled."
            );
            None
        };

        let shards: Vec<_> =
            [recovery_shard, starnix_vendor_driver_services_shard].into_iter().flatten().collect();
        if !shards.is_empty() {
            let destination =
                CompiledPackageDestination::Boot(BootfsCompiledPackageDestination::Bootstrap);
            builder
                .compiled_package(
                    destination.clone(),
                    CompiledPackageDefinition {
                        name: destination.clone(),
                        components: vec![CompiledComponentDefinition {
                            component_name: "bootstrap".into(),
                            shards,
                            cmc_features: vec![],
                        }],
                        contents: vec![],
                        includes: vec![],
                        bootfs_package: true,
                    },
                )
                .with_context(|| format!("Inserting compiled package: {destination}"))?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subsystems::ConfigurationBuilderImpl;
    use assembly_config_schema::board_config::BoardConfig;
    use assembly_config_schema::platform_settings::recovery_config::BootfsRecoveryConfig;
    use camino::{Utf8Path, Utf8PathBuf};
    use tempfile::tempdir;

    #[test]
    fn test_starnix_vendor_driver_services_eng() {
        let tempdir = tempdir().unwrap();
        let gendir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
        let board_config = BoardConfig::default();
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir,
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        let starnix_config = PlatformStarnixConfig {
            enabled: true,
            vendor_driver_services: vec![
                "fuchsia.vendor.foo.Service".to_string(),
                "fuchsia.vendor.bar.Service".to_string(),
            ],
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        BootstrapSubsystem::define_configuration(
            &context,
            &(&RecoveryConfig::default(), &starnix_config),
            &mut builder,
        )
        .unwrap();

        let config = builder.build();
        assert_eq!(config.compiled_packages.len(), 1);
        let bootstrap_pkg = config
            .compiled_packages
            .get(&CompiledPackageDestination::Boot(BootfsCompiledPackageDestination::Bootstrap))
            .expect("missing bootstrap compiled package");
        assert!(bootstrap_pkg.bootfs_package);
        assert_eq!(bootstrap_pkg.components.len(), 1);
        assert_eq!(bootstrap_pkg.components[0].component_name, "bootstrap");
        assert_eq!(bootstrap_pkg.components[0].shards.len(), 1);
        assert_eq!(
            bootstrap_pkg.components[0].shards[0].file_name(),
            Some(VENDOR_DRIVER_SERVICES_BOOTSTRAP_OFFERS_SHARD)
        );
        let bootstrap_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&bootstrap_pkg.components[0].shards[0]).unwrap(),
        )
        .unwrap();
        assert_eq!(
            bootstrap_json,
            serde_json::json!({
                "offer": [
                    {
                        "service": [
                            "fuchsia.vendor.foo.Service",
                            "fuchsia.vendor.bar.Service"
                        ],
                        "from": ["#boot-drivers", "#base-drivers", "#full-drivers"],
                        "to": "self/starnix-vendor-driver-services"
                    }
                ]
            })
        );
    }

    #[test]
    fn test_starnix_vendor_driver_services_userdebug() {
        let tempdir = tempdir().unwrap();
        let gendir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
        let board_config = BoardConfig::default();
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::UserDebug,
            board_config: &board_config,
            gendir,
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        let starnix_config = PlatformStarnixConfig {
            enabled: true,
            vendor_driver_services: vec!["fuchsia.vendor.foo.Service".to_string()],
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        BootstrapSubsystem::define_configuration(
            &context,
            &(&RecoveryConfig::default(), &starnix_config),
            &mut builder,
        )
        .unwrap();

        let config = builder.build();
        let bootstrap_pkg = config
            .compiled_packages
            .get(&CompiledPackageDestination::Boot(BootfsCompiledPackageDestination::Bootstrap))
            .expect("missing bootstrap compiled package");
        let bootstrap_json: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&bootstrap_pkg.components[0].shards[0]).unwrap(),
        )
        .unwrap();
        // On userdebug builds, `#full-drivers` is not present and must not be referenced.
        assert_eq!(
            bootstrap_json["offer"][0]["from"],
            serde_json::json!(["#boot-drivers", "#base-drivers"])
        );
    }

    #[test]
    fn test_bootfs_recovery_and_starnix_vendor_driver_services_combined() {
        let board_config = BoardConfig::default();
        let dir = tempdir().unwrap();
        let dir_path = Utf8Path::from_path(dir.path()).unwrap();
        let resource_dir = dir_path.join("resources");
        std::fs::create_dir_all(&resource_dir).unwrap();
        std::fs::write(
            resource_dir.join("bootfs_recovery.bootstrap_shard.cml.template"),
            r#"{ children: [{ name: "bootfs_recovery", url: "{{COMPONENT_URL}}", startup: "{{STARTUP}}" }] }"#,
        )
        .unwrap();

        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir: dir_path.join("gen"),
            resource_dir,
            developer_only_options: Default::default(),
        };
        let recovery_config = RecoveryConfig {
            system_recovery: Some(SystemRecovery::Bootfs(BootfsRecoveryConfig {
                product_component_url: "fuchsia-boot:///recovery#meta/recovery.cm".to_string(),
                disable_eager_startup: false,
            })),
            ..Default::default()
        };
        let starnix_config = PlatformStarnixConfig {
            enabled: true,
            vendor_driver_services: vec!["fuchsia.vendor.foo.Service".to_string()],
            ..Default::default()
        };
        let mut builder = ConfigurationBuilderImpl::default();

        BootstrapSubsystem::define_configuration(
            &context,
            &(&recovery_config, &starnix_config),
            &mut builder,
        )
        .unwrap();

        let config = builder.build();
        assert_eq!(config.compiled_packages.len(), 1);
        let bootstrap_pkg = config
            .compiled_packages
            .get(&CompiledPackageDestination::Boot(BootfsCompiledPackageDestination::Bootstrap))
            .expect("missing bootstrap compiled package");
        assert!(bootstrap_pkg.bootfs_package);
        assert_eq!(bootstrap_pkg.components.len(), 1);
        assert_eq!(bootstrap_pkg.components[0].component_name, "bootstrap");
        let shard_names: Vec<_> =
            bootstrap_pkg.components[0].shards.iter().filter_map(|p| p.file_name()).collect();
        assert_eq!(
            shard_names,
            vec!["bootfs_recovery.cml", VENDOR_DRIVER_SERVICES_BOOTSTRAP_OFFERS_SHARD]
        );
    }

    #[test]
    fn test_starnix_vendor_driver_services_invalid() {
        let tempdir = tempdir().unwrap();
        let gendir = Utf8PathBuf::from_path_buf(tempdir.path().to_path_buf()).unwrap();
        let board_config = BoardConfig::default();
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board_config,
            gendir,
            resource_dir: Default::default(),
            developer_only_options: Default::default(),
        };

        // Invalid CML capability name (contains slash).
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(
            BootstrapSubsystem::define_configuration(
                &context,
                &(
                    &RecoveryConfig::default(),
                    &PlatformStarnixConfig {
                        enabled: true,
                        vendor_driver_services: vec!["bad/service".to_string()],
                        ..Default::default()
                    },
                ),
                &mut builder,
            )
            .is_err()
        );

        // Empty capability name.
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(
            BootstrapSubsystem::define_configuration(
                &context,
                &(
                    &RecoveryConfig::default(),
                    &PlatformStarnixConfig {
                        enabled: true,
                        vendor_driver_services: vec![String::new()],
                        ..Default::default()
                    },
                ),
                &mut builder,
            )
            .is_err()
        );

        // Duplicate service name.
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(
            BootstrapSubsystem::define_configuration(
                &context,
                &(
                    &RecoveryConfig::default(),
                    &PlatformStarnixConfig {
                        enabled: true,
                        vendor_driver_services: vec![
                            "fuchsia.vendor.foo.Service".to_string(),
                            "fuchsia.vendor.foo.Service".to_string(),
                        ],
                        ..Default::default()
                    },
                ),
                &mut builder,
            )
            .is_err()
        );

        // Setting vendor_driver_services when Starnix is disabled fails.
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(
            BootstrapSubsystem::define_configuration(
                &context,
                &(
                    &RecoveryConfig::default(),
                    &PlatformStarnixConfig {
                        enabled: false,
                        vendor_driver_services: vec!["fuchsia.vendor.foo.Service".to_string()],
                        ..Default::default()
                    },
                ),
                &mut builder,
            )
            .is_err()
        );
    }
}
