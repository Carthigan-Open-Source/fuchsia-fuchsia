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

pub(crate) struct BuildInfoSubsystem;
impl DefineSubsystemConfiguration<Option<BuildInfoConfig>> for BuildInfoSubsystem {
    fn define_configuration(
        context: &ConfigurationContext<'_>,
        build_info: &Option<BuildInfoConfig>,
        builder: &mut dyn ConfigurationBuilder,
    ) -> anyhow::Result<()> {
        // `build-info-service` sits alongside `build_info.core_shard.cml` in
        // `core_realm`, which is included in `standard` and `utility` even when
        // `product.build_info` is `None`. Build-type gating (`eng` only) is
        // enforced by `build_info_vx`'s `allowed_in` list.
        match context.feature_set_level {
            FeatureSetLevel::Standard | FeatureSetLevel::Utility => {
                if USE_VX {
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
                    !USE_VX,
                    "build_info USE_VX is only supported on standard and utility feature sets"
                );
            }
        }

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
