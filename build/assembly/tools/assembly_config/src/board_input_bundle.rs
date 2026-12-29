// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::BoardInputBundleArgs;

use anyhow::{Context, Result, bail};
use assembly_config_schema::{
    BoardInputBundle, BoardProvidedConfig, PackageDetails, PackageSet, PackagedDriverDetails,
    SecurityConfig,
};
use assembly_container::AssemblyContainer;
use assembly_release_info::ReleaseInfo;
use assembly_util::{get_release_repository, get_release_version};
use camino::Utf8PathBuf;
use fuchsia_archive::Utf8Reader;
use fuchsia_pkg::PackageManifest;
use fuchsia_url::fuchsia_pkg::AbsoluteComponentUrl;
use serde::{Deserialize, Serialize};
use std::fs::File;

pub fn new(args: &BoardInputBundleArgs) -> Result<()> {
    let BoardInputBundleArgs {
        name,
        include_in,
        output,
        drivers,
        base_packages,
        bootfs_packages,
        bootfs_or_base_packages,
        energy_model_config,
        kernel_boot_args,
        battery_manager_config,
        power_manager_config,
        system_power_mode_config,
        cpu_manager_config,
        thermal_config,
        thread_roles,
        triage_detect_configs,
        power_metrics_recorder_config,
        sysmem_format_costs_config,
        tee_realm_url,
        version,
        version_file,
        repo,
        repo_file,
        depfile,
    } = args.to_owned();

    // Collect the drivers.
    let mut collected_drivers = vec![];
    if let Some(drivers_path) = drivers {
        let drivers_config: DriversInformationHelper =
            assembly_util::read_config(&drivers_path).context("Loading driver information")?;
        for driver in drivers_config.drivers {
            let DriverInformation { package, set, components } = driver;
            collected_drivers.push(PackagedDriverDetails {
                package: package.into(),
                set,
                components,
            })
        }
    }

    // Collect the packages.
    let mut packages = vec![];
    for (pkg_set, pkgs) in [
        (PackageSet::Base, base_packages),
        (PackageSet::Bootfs, bootfs_packages),
        (PackageSet::BootfsOrBase, bootfs_or_base_packages),
    ] {
        for package_manifest_path in pkgs {
            packages.push(PackageDetails {
                package: package_manifest_path.into(),
                set: pkg_set.clone(),
            })
        }
    }

    if let Some(url_str) = &tee_realm_url {
        let parsed = AbsoluteComponentUrl::parse(url_str)
            .with_context(|| format!("Invalid tee_realm_url `{url_str}`"))?;
        let expected_pkg = parsed.package_url().name();
        let expected_resource = parsed.resource().as_str();
        let mut matched_manifest = None;
        for pkg in &packages {
            if !matches!(pkg.set, PackageSet::Base | PackageSet::BootfsOrBase) {
                continue;
            }
            let manifest = PackageManifest::try_load_from(&pkg.package)
                .with_context(|| format!("Loading package manifest: {}", pkg.package))?;
            if manifest.name() == expected_pkg {
                matched_manifest = Some(manifest);
                break;
            }
        }
        let Some(manifest) = matched_manifest else {
            bail!(
                "tee_realm_url `{url_str}` references package `{expected_pkg}`, \
                 which is not included in this board input bundle's base or bootfs_or_base packages"
            );
        };
        let meta_far_blob = manifest
            .blobs()
            .iter()
            .find(|b| b.path == PackageManifest::META_FAR_BLOB_PATH)
            .with_context(|| format!("Package `{expected_pkg}` is missing meta.far"))?;
        let meta_far_file = File::open(&meta_far_blob.source_path)
            .with_context(|| format!("Opening meta.far: {}", meta_far_blob.source_path))?;
        let meta_far = Utf8Reader::new(meta_far_file)
            .with_context(|| format!("Reading meta.far: {}", meta_far_blob.source_path))?;
        if !meta_far.list().any(|entry| entry.path() == expected_resource) {
            bail!(
                "tee_realm_url `{url_str}` references component `{expected_resource}`, \
                 which is not present in package `{expected_pkg}`"
            );
        }
    }

    // Create the configuration.
    let configuration = if battery_manager_config.is_some()
        || cpu_manager_config.is_some()
        || energy_model_config.is_some()
        || power_manager_config.is_some()
        || power_metrics_recorder_config.is_some()
        || system_power_mode_config.is_some()
        || thermal_config.is_some()
        || !thread_roles.is_empty()
        || !triage_detect_configs.is_empty()
        || !sysmem_format_costs_config.is_empty()
        || tee_realm_url.is_some()
    {
        Some(BoardProvidedConfig {
            battery_manager: battery_manager_config.as_ref().map(|f| f.into()),
            cpu_manager: cpu_manager_config.as_ref().map(|f| f.into()),
            energy_model: energy_model_config.as_ref().map(|f| f.into()),
            power_manager: power_manager_config.as_ref().map(|f| f.into()),
            power_metrics_recorder: power_metrics_recorder_config.as_ref().map(|f| f.into()),
            system_power_mode: system_power_mode_config.as_ref().map(|f| f.into()),
            thermal: thermal_config.as_ref().map(|f| f.into()),
            thread_roles: thread_roles.iter().map(|f| f.into()).collect(),
            triage_detect_configs: triage_detect_configs.iter().map(|f| f.into()).collect(),
            sysmem_format_costs: sysmem_format_costs_config.iter().map(|f| f.into()).collect(),
            security: SecurityConfig { tee_realm_url: tee_realm_url.clone() },
        })
    } else {
        None
    };

    // Create the BoardInputBundle.
    let bundle = BoardInputBundle {
        name: name.to_string(),
        include_in: include_in.clone(),
        drivers: collected_drivers,
        packages,
        kernel_boot_args: kernel_boot_args.clone().into_iter().collect(),
        configuration,
        release_info: ReleaseInfo {
            name: name.to_string(),
            repository: get_release_repository(repo, repo_file)?,
            version: get_release_version(version, version_file)?,
        },
    };
    bundle.write_to_dir(output, depfile.as_ref())?;

    Ok(())
}

/// Helper struct for deserializing the driver information file that's passed to
/// the creation of a board input bundle.  This is its own type so that it
/// can be exactly matched to the CLI arguments, and separately versioned from
/// internal types used by assembly.
// LINT.IfChange
#[derive(Default, Debug, Serialize, Deserialize)]
struct DriversInformationHelper {
    drivers: Vec<DriverInformation>,
}

/// Each packaged driver's information
#[derive(Debug, Serialize, Deserialize)]
struct DriverInformation {
    /// The path (relative to the current working dir) of the package manifest
    package: Utf8PathBuf,

    /// Which set this package belongs to.
    set: PackageSet,

    /// The driver components within the package, e.g. meta/foo.cm.
    components: Vec<Utf8PathBuf>,
}
// LINT.ThenChange(//build/assembly/board_input_bundle.gni)

#[cfg(test)]
mod tests {
    use super::*;
    use assembly_config_schema::IncludeInBuildType;
    use fuchsia_pkg::PackageBuilder;
    use tempfile::tempdir;

    fn write_test_package(dir: &camino::Utf8Path, name: &str, resources: &[&str]) -> Utf8PathBuf {
        let pkg_dir = dir.join(format!("{name}_pkg"));
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let meta_far = pkg_dir.join("meta.far");
        let manifest_path = pkg_dir.join("package_manifest.json");
        let mut builder = PackageBuilder::new_platform_internal_package(name);
        for resource in resources {
            builder.add_contents_to_far(*resource, b"", &pkg_dir).unwrap();
        }
        builder.manifest_path(&manifest_path);
        builder.build(&pkg_dir, &meta_far).unwrap();
        manifest_path
    }

    fn base_args(output: Utf8PathBuf) -> BoardInputBundleArgs {
        BoardInputBundleArgs {
            name: "test_bib".into(),
            include_in: IncludeInBuildType::All,
            output,
            drivers: None,
            base_packages: vec![],
            bootfs_packages: vec![],
            bootfs_or_base_packages: vec![],
            cpu_manager_config: None,
            energy_model_config: None,
            kernel_boot_args: vec![],
            battery_manager_config: None,
            power_manager_config: None,
            power_metrics_recorder_config: None,
            system_power_mode_config: None,
            thermal_config: None,
            thread_roles: vec![],
            sysmem_format_costs_config: vec![],
            triage_detect_configs: vec![],
            tee_realm_url: None,
            version: Some("1.0".into()),
            version_file: None,
            repo: Some("test_repo".into()),
            repo_file: None,
            depfile: None,
        }
    }

    // Verifies that a valid `tee_realm_url` matching a packaged realm is written
    // into `configuration.security.tee_realm_url`.
    #[test]
    fn test_valid_tee_realm_url() {
        let tmp = tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let manifest = write_test_package(&root, "trusty_realm", &["meta/trusty_realm.cm"]);
        let out = root.join("bib");
        let url = "fuchsia-pkg://fuchsia.com/trusty_realm#meta/trusty_realm.cm";

        let mut args = base_args(out.clone());
        args.base_packages = vec![manifest];
        args.tee_realm_url = Some(url.into());
        new(&args).expect("valid tee_realm_url should succeed");

        let bib = BoardInputBundle::from_dir(&out).unwrap();
        assert_eq!(bib.configuration.unwrap().security.tee_realm_url.as_deref(), Some(url));
    }

    // Verifies that empty, malformed, and unpackaged `tee_realm_url` values are
    // rejected when generating a board input bundle.
    #[test]
    fn test_invalid_and_missing_package_tee_realm_url() {
        let tmp = tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let other_manifest = write_test_package(&root, "other_pkg", &[]);

        for bad_url in ["", "not-a-url", "fuchsia-pkg://fuchsia.com/missing_resource"] {
            let mut args = base_args(root.join("bad_url_bib"));
            args.tee_realm_url = Some(bad_url.into());
            let err = new(&args).expect_err("malformed URL must fail");
            assert!(err.to_string().contains("Invalid tee_realm_url"), "unexpected error: {err}");
        }

        let mut args = base_args(root.join("missing_pkg_bib"));
        args.base_packages = vec![other_manifest];
        args.tee_realm_url =
            Some("fuchsia-pkg://fuchsia.com/trusty_realm#meta/trusty_realm.cm".into());
        let err = new(&args).expect_err("missing package must fail");
        assert!(
            err.to_string().contains(
                "not included in this board input bundle's base or bootfs_or_base packages"
            ),
            "unexpected error: {err}"
        );
    }

    // Verifies that `tee_realm_url` rejects packages placed only in
    // `bootfs_packages` and accepts `bootfs_or_base_packages`.
    #[test]
    fn test_tee_realm_url_requires_base_eligible_package_set() {
        let tmp = tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let manifest = write_test_package(&root, "trusty_realm", &["meta/trusty_realm.cm"]);
        let url = "fuchsia-pkg://fuchsia.com/trusty_realm#meta/trusty_realm.cm";

        let mut bootfs_args = base_args(root.join("bootfs_bib"));
        bootfs_args.bootfs_packages = vec![manifest.clone()];
        bootfs_args.tee_realm_url = Some(url.into());
        let err = new(&bootfs_args).expect_err("bootfs-only package must fail");
        assert!(
            err.to_string().contains("base or bootfs_or_base packages"),
            "unexpected error: {err}"
        );

        let mut bootfs_or_base_args = base_args(root.join("bootfs_or_base_bib"));
        bootfs_or_base_args.bootfs_or_base_packages = vec![manifest];
        bootfs_or_base_args.tee_realm_url = Some(url.into());
        new(&bootfs_or_base_args).expect("bootfs_or_base package should succeed");
    }

    // Verifies that `tee_realm_url` rejects a URL whose component manifest is
    // absent from the matched package's `meta.far`.
    #[test]
    fn test_missing_component_manifest_in_tee_realm_url() {
        let tmp = tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let manifest = write_test_package(&root, "trusty_realm", &["meta/other.cm"]);

        let mut args = base_args(root.join("missing_component_bib"));
        args.base_packages = vec![manifest];
        args.tee_realm_url =
            Some("fuchsia-pkg://fuchsia.com/trusty_realm#meta/trusty_realm.cm".into());
        let err = new(&args).expect_err("missing component manifest must fail");
        assert!(
            err.to_string().contains("not present in package `trusty_realm`"),
            "unexpected error: {err}"
        );
    }
}
