// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::subsystems::prelude::*;
use anyhow::ensure;
use assembly_config_schema::Architecture;
use assembly_config_schema::product_settings::BuildInfoConfig;
use assembly_constants::{FileEntry, PackageDestination, PackageSetDestination};

/// Flip to `true` locally or in a trybot CL to select the experimental VX
/// `build-info-service` AIB (`build_info_vx`, arm64 `eng` only) instead of the
/// default C++ `build_info` AIB.
const USE_VX: bool = false;

fn configure_bundle(
    context: &ConfigurationContext<'_>,
    builder: &mut dyn ConfigurationBuilder,
    use_vx: bool,
) -> anyhow::Result<()> {
    // `build-info-service` sits alongside `build_info.core_shard.cml` in
    // `core_realm`, which is included in `standard` and `utility` even when
    // `product.build_info` is `None`. Build-type gating (`eng` only) is
    // enforced by `build_info_vx`'s `allowed_in` list.
    match context.feature_set_level {
        FeatureSetLevel::Standard | FeatureSetLevel::Utility => {
            if use_vx {
                ensure!(
                    context.board_config.arch == Architecture::ARM64,
                    "build_info USE_VX is only supported on arm64"
                );
                builder.platform_bundle("build_info_vx")?;
            } else {
                builder.platform_bundle("build_info")?;
            }
        }
        FeatureSetLevel::Bootstrap | FeatureSetLevel::Embeddable => {
            ensure!(
                !use_vx,
                "build_info USE_VX is only supported on standard and utility feature sets"
            );
        }
    }
    Ok(())
}

pub(crate) struct BuildInfoSubsystem;
impl DefineSubsystemConfiguration<Option<BuildInfoConfig>> for BuildInfoSubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        build_info: &Option<BuildInfoConfig>,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        configure_bundle(context, builder, USE_VX)?;

        if let Some(build_info) = &build_info {
            let dir = builder
                .add_domain_config(PackageSetDestination::Blob(PackageDestination::BuildInfo))
                .skip_expose()
                .directory("data");
            dir.entry_from_contents("board", &context.board_config.name)?;
            dir.entry_from_contents("product", &build_info.name)?;
            dir.entry(FileEntry {
                source: build_info.version.clone(),
                destination: "version".into(),
            })?;
            dir.entry(FileEntry {
                source: build_info.version.clone(),
                destination: "product_version".into(),
            })?;
            dir.entry(FileEntry {
                source: context.get_resource("version.txt"),
                destination: "platform_version".into(),
            })?;
            dir.entry(FileEntry {
                source: build_info.jiri_snapshot.clone(),
                destination: "snapshot".into(),
            })?;
            dir.entry(FileEntry {
                source: build_info.latest_commit_date.clone(),
                destination: "latest-commit-date".into(),
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ConfigurationBuilderImpl;
    use assembly_config_schema::BoardConfig;

    // `build_info_vx` is empty on non-arm64 architectures rather than failing
    // `allowed_in`, so the subsystem must reject x64 explicitly when enabled.
    #[test]
    fn test_use_vx_rejected_on_x64() {
        let board = BoardConfig { arch: Architecture::X64, ..Default::default() };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board,
            ..ConfigurationContext::default_for_tests()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(configure_bundle(&context, &mut builder, true).is_err());
    }

    // `build_info_vx` is empty on riscv64; guard against silently omitting
    // `build-info-service` when flipping `USE_VX`.
    #[test]
    fn test_use_vx_rejected_on_riscv64() {
        let board = BoardConfig { arch: Architecture::RISCV64, ..Default::default() };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Standard,
            build_type: &BuildType::Eng,
            board_config: &board,
            ..ConfigurationContext::default_for_tests()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(configure_bundle(&context, &mut builder, true).is_err());
    }

    // Bootstrap does not emit either AIB, so `allowed_in` cannot catch an
    // accidental `USE_VX = true` without this explicit check.
    #[test]
    fn test_use_vx_rejected_on_bootstrap() {
        let board = BoardConfig { arch: Architecture::ARM64, ..Default::default() };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Bootstrap,
            build_type: &BuildType::Eng,
            board_config: &board,
            ..ConfigurationContext::default_for_tests()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(configure_bundle(&context, &mut builder, true).is_err());
    }

    // Embeddable does not emit either AIB, so `allowed_in` cannot catch an
    // accidental `USE_VX = true` without this explicit check.
    #[test]
    fn test_use_vx_rejected_on_embeddable() {
        let board = BoardConfig { arch: Architecture::ARM64, ..Default::default() };
        let context = ConfigurationContext {
            feature_set_level: &FeatureSetLevel::Embeddable,
            build_type: &BuildType::Eng,
            board_config: &board,
            ..ConfigurationContext::default_for_tests()
        };
        let mut builder = ConfigurationBuilderImpl::default();
        assert!(configure_bundle(&context, &mut builder, true).is_err());
    }
}
