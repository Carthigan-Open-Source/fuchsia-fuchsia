// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::image_assembly_config_builder::ImageAssemblyConfigBuilder;
use assembly_cli_args::{AssemblyMode, ValidationMode};

use anyhow::{Context, Result, bail};
use assembly_config_schema::developer_overrides::{DeveloperOnlyOptions, DeveloperOverrides};
use assembly_config_schema::platform_settings::swd_config::DEFAULT_DELIVERY_BLOB_TYPE;
use assembly_config_schema::{
    BoardConfig, BoardInputBundle, BoardProvidedConfig, BuildType, FeatureSetLevel, ProductConfig,
    SecurityConfig,
};
use assembly_platform_artifacts::PlatformArtifacts;
use assembly_release_info::SystemReleaseInfo;

use assembly_config_schema::assembly_input_bundle::{
    CompiledComponentDefinition, CompiledPackageDefinition,
};
use assembly_constants::{BlobfsCompiledPackageDestination, CompiledPackageDestination};
use assembly_container::{AssemblyContainer, DirectoryPathBuf};
use assembly_images_config::{FilesystemImageMode, ImagesConfig};
use assembly_tool::ToolProvider;
use camino::{Utf8Path, Utf8PathBuf};
use image_assembly_config::ImageAssemblyConfig;

pub struct ProductAssembly {
    builder: ImageAssemblyConfigBuilder,
    platform_artifacts: PlatformArtifacts,
    product_config: ProductConfig,
    board_config: BoardConfig,
    developer_only_options: Option<DeveloperOnlyOptions>,
    kernel_aib: Utf8PathBuf,
    boot_shim_aib: Utf8PathBuf,
    validation_mode: ValidationMode,
    builder_forensics_file_path: Option<Utf8PathBuf>,
    board_forensics_file_path: Option<Utf8PathBuf>,
    include_example_aib_for_tests: bool,
    mode: AssemblyMode,
}

impl ProductAssembly {
    pub fn new(
        platform_artifacts: PlatformArtifacts,
        mut product_config: ProductConfig,
        mut board_config: BoardConfig,
        include_example_aib_for_tests: bool,
        mode: AssemblyMode,
        developer_overrides: Option<DeveloperOverrides>,
    ) -> Result<Self> {
        // Apply developer overrides first to ensure builder is constructed with all overrides
        let (developer_only_options, builder_overrides) =
            if let Some(overrides) = developer_overrides {
                // Apply the platform and product overrides.
                let product_config_overrides = serde_json::json!({
                    "platform": overrides.platform,
                    "product": overrides.product,
                });
                product_config = product_config
                    .apply_overrides(product_config_overrides)
                    .context("Merging developer overrides into product configuration")?;

                // Apply the board overrides.
                board_config = board_config
                    .apply_overrides(overrides.board)
                    .context("Merging developer overrides into board configuration")?;

                // Reconstitute the developer overrides struct, but with a null platform and product
                // configs, since they've been used to modify the main platform and product
                // configurations.
                let builder_overrides = DeveloperOverrides {
                    platform: serde_json::Value::Null,
                    product: serde_json::Value::Null,
                    board: serde_json::Value::Null,
                    ..overrides
                };

                // If the developer overrides specifies `netboot_mode`, then we override
                // the image mode to 'ramdisk'.
                if builder_overrides.developer_only_options.netboot_mode {
                    product_config.platform.storage.filesystems.image_mode =
                        FilesystemImageMode::Ramdisk;
                }

                (Some(builder_overrides.developer_only_options.clone()), Some(builder_overrides))
            } else {
                (None, None)
            };

        let image_mode = product_config.platform.storage.filesystems.image_mode;
        let mut builder = ImageAssemblyConfigBuilder::new(
            product_config.platform.build_type,
            product_config.platform.feature_set_level,
            board_config.name.clone(),
            board_config.partitions_config.as_ref().map(|p| p.as_utf8_path_buf().clone()),
            image_mode,
            mode,
            SystemReleaseInfo {
                platform: platform_artifacts.release_info.clone(),
                product: product_config.product.release_info.clone(),
                board: board_config.release_info.clone(),
            },
        );

        // Add remaining overrides to constructed builder
        if let Some(builder_overrides) = builder_overrides {
            builder
                .add_developer_overrides(builder_overrides)
                .context("Setting developer overrides")?;
        }

        let kernel_name = match product_config.platform.build_type {
            BuildType::Eng => "zircon_eng",
            BuildType::User => "zircon_user",
            BuildType::UserDebug => "zircon_userdebug",
        };
        let kernel_aib = platform_artifacts.get_bundle(&kernel_name);
        // The emulator support bundle is always added, even to an empty build.
        // The emulator support bundle contains only a QEMU boot shim.
        // Kernel tests can customize this bundle to provide an alternate boot shim.
        //
        // TODO(https://fxbug.dev/408223995): Determine whether we want to expose alternate boot shims via the platform
        // and refactor this if we decide to.
        let boot_shim_aib = platform_artifacts.get_bundle("emulator_support");
        Ok(Self {
            builder,
            platform_artifacts,
            product_config,
            board_config,
            developer_only_options,
            kernel_aib,
            boot_shim_aib,
            validation_mode: ValidationMode::On,
            builder_forensics_file_path: None,
            board_forensics_file_path: None,
            include_example_aib_for_tests,
            mode,
        })
    }

    pub fn set_kernel_aib(&mut self, path: Utf8PathBuf) {
        self.kernel_aib = path;
    }

    pub fn set_boot_shim_aib(&mut self, path: Utf8PathBuf) -> Result<()> {
        if !self.mode.is_test_kernel() {
            bail!("A custom boot shim can only be set with --mode `test-ramdisk` or `test-zbi`");
        }
        self.boot_shim_aib = path;
        Ok(())
    }

    pub fn set_validation_mode(&mut self, validation_mode: ValidationMode) {
        self.validation_mode = validation_mode;
    }

    pub fn write_forensics_files(
        &mut self,
        builder_forensics_file_path: Utf8PathBuf,
        board_forensics_file_path: Utf8PathBuf,
    ) {
        self.builder_forensics_file_path = Some(builder_forensics_file_path);
        self.board_forensics_file_path = Some(board_forensics_file_path);
    }

    pub fn build(
        self,
        tools: &impl ToolProvider,
        outdir: impl AsRef<Utf8Path>,
    ) -> Result<ImageAssemblyConfig> {
        let platform = self.product_config.platform;
        let product = self.product_config.product;
        let board_config = self.board_config;
        let mut builder = self.builder;
        let include_example_aib_for_tests = self.include_example_aib_for_tests;

        builder
            .add_bundle(&self.kernel_aib)
            .with_context(|| format!("Adding kernel ({})", self.kernel_aib))?;
        builder
            .add_bundle(&self.boot_shim_aib)
            .with_context(|| format!("Adding boot shim ({})", self.boot_shim_aib))?;

        // Parse the board's Board Input Bundles, if it has them, and merge their
        // configuration fields into that of the board_config struct.
        let mut board_input_bundles = Vec::new();
        for bundle_path in board_config.input_bundles.values() {
            let bundle = BoardInputBundle::from_dir(&bundle_path)
                .with_context(|| format!("Reading board input bundle: {bundle_path}"))?;
            if bundle.should_be_included(platform.build_type) {
                board_input_bundles.push((bundle_path.clone(), bundle));
            }
        }
        let board_input_bundles = board_input_bundles;

        // Merge `BoardProvidedConfig` per field across all included BIBs so
        // independent subsystem bundles (for example, a dedicated TEE BIB) can
        // coexist while still rejecting conflicting definitions of the same field.
        let board_provided_config = merge_board_provided_configs(
            board_input_bundles
                .iter()
                .filter_map(|(path, bib)| bib.configuration.as_ref().map(|cfg| (path, cfg))),
        )?;

        // Replace board_config with a new one that swaps its empty 'configuration'
        // field for the consolidated one created from the board's input bundles.
        let board_config = BoardConfig { configuration: board_provided_config, ..board_config };

        // Get platform configuration based on the ProductConfig and the BoardConfig.
        let resource_dir = self.platform_artifacts.get_resources();
        let configuration = assembly_platform_configuration::define_configuration(
            self.platform_artifacts.to_owned(),
            &platform,
            &product,
            &board_config,
            &outdir,
            &resource_dir,
            self.developer_only_options.as_ref(),
            include_example_aib_for_tests,
            &self.mode,
        )?;

        if self.mode != AssemblyMode::TestRamdisk {
            builder.set_platform_id(&board_config).context("Setting platform ID")?;
        }

        // Set the info passed to the board driver via ZBI_TYPE_DRV_BOARD_INFO.
        if !self.mode.is_test_kernel() {
            builder.set_driver_board_info(&board_config).context("Setting driver board info")?;
        }

        // Set the configuration for the rest of the packages.
        for (package, config) in configuration.package_configs {
            builder.set_package_config(package, config)?;
        }

        // Add the kernel cmdline arguments
        builder.add_kernel_args(configuration.kernel_args)?;

        // Add the domain config packages.
        for (package, config) in configuration.domain_configs {
            builder.add_domain_config(package, config)?;
        }

        // Add the configuration capabilities.
        builder.add_configuration_capabilities(configuration.configuration_capabilities)?;

        if !self.mode.is_test_kernel() {
            // Add the board's Board Input Bundles, if it has them.
            for (bundle_path, bundle) in board_input_bundles {
                builder
                    .add_board_input_bundle(
                        bundle,
                        platform.feature_set_level == FeatureSetLevel::Bootstrap
                            || platform.feature_set_level == FeatureSetLevel::Embeddable,
                    )
                    .with_context(|| format!("Adding board input bundle from: {bundle_path}"))?;
            }
            // Add the product's Product Input Bundles, if it has them.
            for bundle in self.product_config.product_input_bundles.values() {
                builder.add_product_input_bundle(bundle).with_context(|| {
                    format!("Adding product input bundle: {}", bundle.release_info.name)
                })?;
            }
        }

        // Add the platform Assembly Input Bundles that were chosen by the configuration.
        for platform_bundle_name in &configuration.bundles {
            let platform_bundle_path = self.platform_artifacts.get_bundle(platform_bundle_name);
            builder.add_bundle(&platform_bundle_path).with_context(|| {
                format!("Adding platform bundle {platform_bundle_name} ({platform_bundle_path})")
            })?;
        }

        // Add the core shards.
        if !configuration.core_shards.is_empty() {
            let compiled_package_def: CompiledPackageDefinition = CompiledPackageDefinition {
                name: CompiledPackageDestination::Blob(BlobfsCompiledPackageDestination::Core),
                components: vec![CompiledComponentDefinition {
                    component_name: "core".to_string(),
                    shards: configuration.core_shards.iter().map(Into::into).collect(),
                    cmc_features: vec![],
                }],
                contents: Default::default(),
                includes: Default::default(),
                bootfs_package: Default::default(),
            };
            builder
                .add_compiled_package(&compiled_package_def, "".into())
                .context("Adding core shards")?;
        }

        // Add the bootfs files.
        builder.add_bootfs_files(&configuration.bootfs.files).context("Adding bootfs files")?;

        // Add product-specified packages and configuration
        if product.bootfs_files_package.is_some() {
            let embeddable_or_bootstrap = matches!(
                platform.feature_set_level,
                FeatureSetLevel::Embeddable | FeatureSetLevel::Bootstrap
            );
            if self.mode.is_default() && !embeddable_or_bootstrap {
                bail!(
                    "bootfs files can only be added to the 'embeddable' or 'bootstrap' feature set levels"
                );
            }
        }

        // Add product-specified bootfs files, if present
        if let Some(bootfs_files_package) = product.bootfs_files_package.as_ref() {
            builder
                .add_bootfs_files_package(bootfs_files_package, true)
                .context("Adding product-specified bootfs files")?;
        }

        // Add product-specified packages
        builder
            .add_product_packages(product.packages)
            .context("Adding product-provided packages")?;

        // Add product-specified memory buckets.
        if let Some(buckets) = platform.diagnostics.memory_monitor.buckets {
            builder.add_memory_buckets(&vec![buckets.into()])?;
        }

        // Add any packages compiled by the assembly process itself
        for package in configuration.compiled_packages.values() {
            builder
                .add_compiled_package(package, "".into())
                .context("adding configuration-generated package")?;
        }

        builder
            .add_product_base_drivers(product.base_drivers)
            .context("Adding product-provided base-drivers")?;

        // Add ZBI extra items.
        if let Some(zbi_extra_items_path) = &board_config.zbi_extra_items {
            builder
                .add_zbi_extra_items(zbi_extra_items_path)
                .context("Adding ZBI extra items image")?;
        }

        // Add devicetree binary
        if let Some(devicetree_path) = &board_config.devicetree {
            builder.add_devicetree(devicetree_path).context("Adding devicetree binary")?;
        }
        if let Some(devicetree_overlay_path) = &board_config.devicetree_overlay {
            builder
                .add_devicetree_overlay(devicetree_overlay_path)
                .context("Adding devicetree binary overlay")?;
        }

        // Construct and set the images config
        builder
            .set_images_config(
                ImagesConfig::from_product_and_board(
                    &platform.storage.filesystems,
                    &board_config.filesystems,
                )
                .context("Constructing images config")?,
            )
            .context("Setting images configuration.")?;

        builder.set_delivery_blob_type(
            platform.software_delivery.delivery_blob_type.unwrap_or(DEFAULT_DELIVERY_BLOB_TYPE),
        );

        if let Some(builder_forensics_file_path) = &self.builder_forensics_file_path {
            if let Some(parent_dir) = builder_forensics_file_path.parent() {
                std::fs::create_dir_all(parent_dir)
                    .with_context(|| format!("unable to create outdir: {parent_dir}"))?;
            }
            let builder_forensics_file = std::fs::File::create(&builder_forensics_file_path)
                .with_context(|| {
                    format!(
                        "Failed to create builder forensics files: {builder_forensics_file_path}"
                    )
                })?;
            serde_json::to_writer_pretty(builder_forensics_file, &builder).with_context(|| {
                format!("Writing builder forensics file to: {builder_forensics_file_path}")
            })?;
        }
        if let Some(board_forensics_file_path) = &self.board_forensics_file_path {
            let board_forensics_file = std::fs::File::create(&board_forensics_file_path)
                .with_context(|| {
                    format!("Failed to create builder forensics files: {board_forensics_file_path}")
                })?;
            serde_json::to_writer_pretty(board_forensics_file, &board_config).with_context(
                || format!("Writing board forensics file to: {board_forensics_file_path}"),
            )?;
        }

        let (image_assembly_config, validation_error) =
            builder.build_and_validate(&outdir, tools, self.validation_mode)?;
        if let Some(validation_error) = validation_error {
            return Err(validation_error.into());
        }
        Ok(image_assembly_config)
    }
}

fn merge_board_provided_configs<'a>(
    configs: impl IntoIterator<Item = (&'a DirectoryPathBuf, &'a BoardProvidedConfig)>,
) -> Result<BoardProvidedConfig> {
    fn merge_opt<'a, T: Clone>(
        dest: &mut Option<T>,
        owner: &mut Option<&'a DirectoryPathBuf>,
        src: &Option<T>,
        path: &'a DirectoryPathBuf,
        field: &str,
    ) -> Result<()> {
        if let Some(value) = src {
            if let Some(prev) = owner {
                bail!(
                    "Only one board input bundle can provide configuration.{field}, found:\n  - {prev}\n  - {path}"
                );
            }
            *dest = Some(value.clone());
            *owner = Some(path);
        }
        Ok(())
    }

    fn merge_vec<'a, T: Clone>(
        dest: &mut Vec<T>,
        owner: &mut Option<&'a DirectoryPathBuf>,
        src: &[T],
        path: &'a DirectoryPathBuf,
        field: &str,
    ) -> Result<()> {
        if !src.is_empty() {
            if let Some(prev) = owner {
                bail!(
                    "Only one board input bundle can provide configuration.{field}, found:\n  - {prev}\n  - {path}"
                );
            }
            *dest = src.to_vec();
            *owner = Some(path);
        }
        Ok(())
    }

    let mut merged = BoardProvidedConfig::default();
    let (
        mut cpu_owner,
        mut energy_owner,
        mut battery_owner,
        mut power_owner,
        mut power_metrics_owner,
        mut system_power_owner,
        mut thermal_owner,
        mut thread_roles_owner,
        mut sysmem_owner,
        mut triage_owner,
        mut tee_url_owner,
    ) = Default::default();

    for (path, cfg) in configs {
        let BoardProvidedConfig {
            cpu_manager,
            energy_model,
            battery_manager,
            power_manager,
            power_metrics_recorder,
            system_power_mode,
            thermal,
            thread_roles,
            sysmem_format_costs,
            triage_detect_configs,
            security: SecurityConfig { tee_realm_url },
        } = cfg;
        merge_opt(&mut merged.cpu_manager, &mut cpu_owner, cpu_manager, path, "cpu_manager")?;
        merge_opt(&mut merged.energy_model, &mut energy_owner, energy_model, path, "energy_model")?;
        merge_opt(
            &mut merged.battery_manager,
            &mut battery_owner,
            battery_manager,
            path,
            "battery_manager",
        )?;
        merge_opt(
            &mut merged.power_manager,
            &mut power_owner,
            power_manager,
            path,
            "power_manager",
        )?;
        merge_opt(
            &mut merged.power_metrics_recorder,
            &mut power_metrics_owner,
            power_metrics_recorder,
            path,
            "power_metrics_recorder",
        )?;
        merge_opt(
            &mut merged.system_power_mode,
            &mut system_power_owner,
            system_power_mode,
            path,
            "system_power_mode",
        )?;
        merge_opt(&mut merged.thermal, &mut thermal_owner, thermal, path, "thermal")?;
        merge_vec(
            &mut merged.thread_roles,
            &mut thread_roles_owner,
            thread_roles,
            path,
            "thread_roles",
        )?;
        merge_vec(
            &mut merged.sysmem_format_costs,
            &mut sysmem_owner,
            sysmem_format_costs,
            path,
            "sysmem_format_costs",
        )?;
        merge_vec(
            &mut merged.triage_detect_configs,
            &mut triage_owner,
            triage_detect_configs,
            path,
            "triage_detect_configs",
        )?;
        merge_opt(
            &mut merged.security.tee_realm_url,
            &mut tee_url_owner,
            tee_realm_url,
            path,
            "security.tee_realm_url",
        )?;
    }

    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use assembly_config_schema::assembly_input_bundle::{AssemblyInputBundle, PartialKernelConfig};
    use assembly_config_schema::board_config::HardwareInfo;
    use assembly_tool::testing::FakeToolProvider;
    use image_assembly_config::{DriverBoardInfo, PlatformId};
    use tempfile::TempDir;

    fn build_product_assembly_with_mode(mode: AssemblyMode) -> ImageAssemblyConfig {
        let tmp = TempDir::new().unwrap();
        let root = Utf8Path::from_path(tmp.path()).unwrap();
        let pib_dir = root.join("pibs");
        let outdir = root.join("out");
        std::fs::create_dir_all(&outdir).unwrap();

        let kernel_aib_dir = pib_dir.join("zircon_eng");
        std::fs::create_dir_all(&kernel_aib_dir).unwrap();
        let kernel_aib = AssemblyInputBundle {
            kernel: Some(PartialKernelConfig {
                path: Some("kernel/path".into()),
                args: Vec::new(),
            }),
            ..Default::default()
        };
        serde_json::to_writer(
            std::fs::File::create(kernel_aib_dir.join("assembly_config.json")).unwrap(),
            &kernel_aib,
        )
        .unwrap();

        let emulator_aib_dir = pib_dir.join("emulator_support");
        std::fs::create_dir_all(&emulator_aib_dir).unwrap();
        let emulator_aib = AssemblyInputBundle {
            qemu_kernel: Some("qemu/kernel/path".into()),
            ..Default::default()
        };
        serde_json::to_writer(
            std::fs::File::create(emulator_aib_dir.join("assembly_config.json")).unwrap(),
            &emulator_aib,
        )
        .unwrap();

        let mut platform_artifacts = PlatformArtifacts::empty_for_test();
        platform_artifacts.platform_input_bundle_dir = pib_dir;

        let mut product_config = ProductConfig::default();
        product_config.platform.build_type = BuildType::Eng;
        product_config.platform.storage.filesystems.image_mode = FilesystemImageMode::NoImage;

        let board_config = BoardConfig {
            name: "test-board".into(),
            hardware_info: HardwareInfo {
                name: Some("test-hw-name".into()),
                vendor_id: Some(0x1234),
                product_id: Some(0x5678),
                revision: Some(0x9abc),
            },
            ..Default::default()
        };

        let tools = FakeToolProvider::default();
        let pa = ProductAssembly::new(
            platform_artifacts,
            product_config,
            board_config,
            false,
            mode,
            None,
        )
        .unwrap();
        pa.build(&tools, &outdir).unwrap()
    }

    #[test]
    fn test_ramdisk_mode_omits_platform_id_and_driver_board_info() {
        let config = build_product_assembly_with_mode(AssemblyMode::TestRamdisk);
        assert_eq!(config.platform_id, None);
        assert_eq!(config.driver_board_info, None);
    }

    #[test]
    fn test_zbi_mode_sets_platform_id_without_driver_board_info() {
        let config = build_product_assembly_with_mode(AssemblyMode::TestZBI);
        assert_eq!(
            config.platform_id,
            Some(PlatformId { vendor_id: 0x1234, product_id: 0x5678, name: "test-hw-name".into() })
        );
        assert_eq!(config.driver_board_info, None);
    }

    #[test]
    fn test_non_test_kernel_mode_sets_platform_id_and_driver_board_info() {
        let config = build_product_assembly_with_mode(AssemblyMode::TestNoPlatform);
        assert_eq!(
            config.platform_id,
            Some(PlatformId { vendor_id: 0x1234, product_id: 0x5678, name: "test-hw-name".into() })
        );
        assert_eq!(config.driver_board_info, Some(DriverBoardInfo { revision: 0x9abc }));
    }

    fn build_product_assembly_with_bibs(
        bibs: Vec<BoardInputBundle>,
    ) -> Result<ImageAssemblyConfig> {
        let tmp = TempDir::new().unwrap();
        let root = Utf8Path::from_path(tmp.path()).unwrap();
        let pib_dir = root.join("pibs");
        let outdir = root.join("out");
        std::fs::create_dir_all(&outdir).unwrap();

        let kernel_aib_dir = pib_dir.join("zircon_eng");
        std::fs::create_dir_all(&kernel_aib_dir).unwrap();
        let kernel_aib = AssemblyInputBundle {
            kernel: Some(PartialKernelConfig {
                path: Some("kernel/path".into()),
                args: Vec::new(),
            }),
            ..Default::default()
        };
        serde_json::to_writer(
            std::fs::File::create(kernel_aib_dir.join("assembly_config.json")).unwrap(),
            &kernel_aib,
        )
        .unwrap();

        let emulator_aib_dir = pib_dir.join("emulator_support");
        std::fs::create_dir_all(&emulator_aib_dir).unwrap();
        let emulator_aib = AssemblyInputBundle {
            qemu_kernel: Some("qemu/kernel/path".into()),
            ..Default::default()
        };
        serde_json::to_writer(
            std::fs::File::create(emulator_aib_dir.join("assembly_config.json")).unwrap(),
            &emulator_aib,
        )
        .unwrap();

        let mut input_bundles = std::collections::BTreeMap::new();
        for bib in bibs {
            let bib_dir = root.join(&bib.name);
            let name = bib.name.clone();
            bib.write_to_dir(&bib_dir, None::<Utf8PathBuf>).unwrap();
            input_bundles.insert(name, DirectoryPathBuf::new(bib_dir));
        }

        let mut platform_artifacts = PlatformArtifacts::empty_for_test();
        platform_artifacts.platform_input_bundle_dir = pib_dir;

        let mut product_config = ProductConfig::default();
        product_config.platform.build_type = BuildType::Eng;
        product_config.platform.storage.filesystems.image_mode = FilesystemImageMode::NoImage;

        let board_config =
            BoardConfig { name: "test-board".into(), input_bundles, ..Default::default() };

        let tools = FakeToolProvider::default();
        let pa = ProductAssembly::new(
            platform_artifacts,
            product_config,
            board_config,
            false,
            AssemblyMode::TestNoPlatform,
            None,
        )
        .unwrap();
        pa.build(&tools, &outdir)
    }

    // Verifies that per-field merging combines disjoint `BoardProvidedConfig`
    // fields across separate BIBs, including `security.tee_realm_url`.
    #[test]
    fn test_disjoint_bib_configurations_merge() {
        let tmp = TempDir::new().unwrap();
        let root = Utf8Path::from_path(tmp.path()).unwrap();
        let cpu_cfg = root.join("cpu_manager.json");
        std::fs::write(&cpu_cfg, "{}").unwrap();
        let url = "fuchsia-pkg://test.fuchsia.com/tee#meta/realm.cm";

        let cfg_a =
            BoardProvidedConfig { cpu_manager: Some(cpu_cfg.clone()), ..Default::default() };
        let cfg_b = BoardProvidedConfig {
            security: SecurityConfig { tee_realm_url: Some(url.into()) },
            ..Default::default()
        };
        let path_a = DirectoryPathBuf::new("bib_a".into());
        let path_b = DirectoryPathBuf::new("bib_b".into());
        let merged = merge_board_provided_configs([(&path_a, &cfg_a), (&path_b, &cfg_b)]).unwrap();
        assert_eq!(merged.cpu_manager, Some(cpu_cfg));
        assert_eq!(merged.security.tee_realm_url.as_deref(), Some(url));

        build_product_assembly_with_bibs(vec![
            BoardInputBundle {
                name: "bib_a".into(),
                configuration: Some(cfg_a),
                ..Default::default()
            },
            BoardInputBundle {
                name: "bib_b".into(),
                configuration: Some(cfg_b),
                ..Default::default()
            },
        ])
        .expect("disjoint BIB configurations should build");
    }

    // Verifies that product assembly rejects a board when more than one input
    // bundle declares `configuration.security.tee_realm_url`.
    #[test]
    fn test_multiple_bibs_with_tee_realm_url_fails() {
        let err = build_product_assembly_with_bibs(vec![
            BoardInputBundle {
                name: "bib_a".into(),
                configuration: Some(BoardProvidedConfig {
                    security: SecurityConfig {
                        tee_realm_url: Some(
                            "fuchsia-pkg://test.fuchsia.com/tee_a#meta/realm.cm".into(),
                        ),
                    },
                    ..Default::default()
                }),
                ..Default::default()
            },
            BoardInputBundle {
                name: "bib_b".into(),
                configuration: Some(BoardProvidedConfig {
                    security: SecurityConfig {
                        tee_realm_url: Some(
                            "fuchsia-pkg://test.fuchsia.com/tee_b#meta/realm.cm".into(),
                        ),
                    },
                    ..Default::default()
                }),
                ..Default::default()
            },
        ])
        .unwrap_err();
        assert!(
            err.to_string().contains(
                "Only one board input bundle can provide configuration.security.tee_realm_url"
            ),
            "unexpected error: {err:#}"
        );
    }
}
