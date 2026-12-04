// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::io::Write as _;

use crate::subsystems::prelude::*;
use crate::util;
use anyhow::Context;
use assembly_config_schema::assembly_input_bundle::{
    CompiledComponentDefinition, CompiledPackageDefinition,
};
use assembly_config_schema::platform_settings::recovery_config::{RecoveryConfig, SystemRecovery};
use assembly_constants::{BootfsCompiledPackageDestination, CompiledPackageDestination};

/// Owns the creation of the `bootstrap` compiled package so that all generated `#bootstrap` CML
/// shards are assembled by a single subsystem.
pub(crate) struct BootstrapSubsystem;

impl DefineSubsystemConfiguration<RecoveryConfig> for BootstrapSubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        recovery_config: &RecoveryConfig,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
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

        let shards: Vec<_> = [recovery_shard].into_iter().flatten().collect();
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
