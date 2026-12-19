// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::BlobfsContents;
use crate::base_package::BasePackage;

use anyhow::{Context, Result};
use assembly_fxfs::{CompressionAlgorithm, FxfsBuilder};
use assembly_images_config::{FilesystemImageMode, Fxfs, FxfsBlobFormat};
use camino::{Utf8Path, Utf8PathBuf};
use fuchsia_hash::Hash;
use image_assembly_config::ImageAssemblyConfig;
use std::collections::{HashMap, HashSet};

pub struct ConstructedFxfs {
    /// The path to the raw Fxfs image, which can be mounted and used directly.
    pub image_path: Utf8PathBuf,
    /// The path to the Fxfs image in the Android Sparse format, which can be used for flashing and
    /// paving.
    pub sparse_image_path: Utf8PathBuf,
    /// A description of all blob contents in the Fxfs images.
    pub contents: BlobfsContents,
}

/// Constructs an Fxfs image containing all requested base packages.
pub async fn construct_fxfs(
    gendir: impl AsRef<Utf8Path>,
    image_config: &ImageAssemblyConfig,
    base_package: &BasePackage,
    fxfs_config: &Fxfs,
) -> Result<ConstructedFxfs> {
    let mut contents = BlobfsContents {
        maximum_contents_size: fxfs_config.maximum_contents_size,
        ..Default::default()
    };
    let is_ramdisk = matches!(image_config.image_mode, FilesystemImageMode::Ramdisk);
    // Do not compress blobs in Fxfs ramdisks to avoid double compression, since the ZBI already
    // compresses the ramdisk.
    let blob_format = if is_ramdisk {
        None
    } else {
        match fxfs_config.blob_format {
            FxfsBlobFormat::Uncompressed => None,
            FxfsBlobFormat::Zstd => Some(CompressionAlgorithm::Zstd),
            FxfsBlobFormat::Lz4 => Some(CompressionAlgorithm::Lz4),
        }
    };
    let mut fxfs_builder = FxfsBuilder::new(blob_format);
    if let Some(size) = fxfs_config.size_bytes {
        fxfs_builder.set_size(size);
    }

    // Add the base and cache packages.
    for package_manifest_path in &image_config.base {
        fxfs_builder.add_package_from_path(package_manifest_path)?;
    }
    for package_manifest_path in &image_config.cache {
        fxfs_builder.add_package_from_path(package_manifest_path)?;
    }

    // Add the base package and its contents.
    fxfs_builder.add_package_from_path(&base_package.manifest_path)?;

    // In ramdisk mode, both bootfs and Fxfs live inside the same ZBI and pkg-cache reads blobs
    // from bootfs before falling back to blobfs. Collect the bootfs blob hashes to deduplicate
    // against in ramdisk mode (None for non-ramdisk images).
    let deduplicated_bootfs_blobs: Option<HashSet<Hash>> = if is_ramdisk {
        let (_, blobs) =
            crate::zbi::collect_bootfs_packages_and_blobs(&image_config.bootfs_packages)?;
        Some(blobs.into_iter().map(|b| b.merkle).collect())
    } else {
        None
    };

    // Strip the deduplicated bootfs blobs from the Fxfs image so they are not stored twice in the
    // ZBI.
    if let Some(blobs) = &deduplicated_bootfs_blobs {
        fxfs_builder.remove_blobs(blobs);
    }

    // Build the fxfs and store the merkle to size map.
    let image_path = gendir.as_ref().join("fxfs.blk");
    let sparse_image_path = gendir.as_ref().join("fxfs.sparse.blk");
    let blobs_json_path = fxfs_builder
        .build(gendir, &image_path, Some(&sparse_image_path))
        .await
        .context("Failed to build the Fxfs image")?;
    let mut merkle_size_map = assembly_fxfs::read_blobs_json(blobs_json_path)
        .map(|blobs_json| {
            blobs_json
                .iter()
                .map(|e| (e.merkle.to_string(), e.used_space_in_blobfs))
                .collect::<HashMap<String, u64>>()
        })
        .context("Failed to parse blobs JSON")?;
    // BlobfsContents::add_base_package/add_cache_package looks up every blob from the full
    // package manifests and fails if any merkle is missing. Blobs removed above in ramdisk mode
    // are served from bootfs instead and occupy 0 bytes in Fxfs.
    if let Some(blobs) = &deduplicated_bootfs_blobs {
        for hash in blobs {
            merkle_size_map.entry(hash.to_string()).or_insert(0);
        }
    }
    for package_manifest_path in &image_config.base {
        contents.add_base_package(package_manifest_path, &merkle_size_map)?;
    }
    for package_manifest_path in &image_config.cache {
        contents.add_cache_package(package_manifest_path, &merkle_size_map)?;
    }
    contents.add_base_package(&base_package.manifest_path, &merkle_size_map)?;
    Ok(ConstructedFxfs { image_path, sparse_image_path, contents })
}

#[cfg(test)]
mod tests {
    use super::{ConstructedFxfs, construct_fxfs};

    use crate::AssembledSystem;
    use crate::base_package::construct_base_package;

    use assembly_images_config::{FilesystemImageMode, Fxfs};
    use assembly_release_info::SystemReleaseInfo;
    use camino::{Utf8Path, Utf8PathBuf};
    use fuchsia_pkg::{BlobInfo, MetaPackage, PackageManifestBuilder, SubpackageInfo};
    use image_assembly_config::ImageAssemblyConfig;
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;
    // Generates a package manifest to be used for testing. The file is written
    // into `dir`, and the location is returned. The `name` is used in the blob
    // file names to make each manifest somewhat unique.
    // TODO(https://fxbug.dev/42156958): See if we can share this with BasePackage.
    pub fn generate_test_manifest_file(
        dir: impl AsRef<Utf8Path>,
        name: impl AsRef<str>,
    ) -> Utf8PathBuf {
        // Create a data file for the package.
        let data_file_name = format!("{}_data.txt", name.as_ref());
        let data_path = dir.as_ref().join(&data_file_name);
        let data_file = File::create(&data_path).unwrap();
        write!(&data_file, "bleh").unwrap();

        // Create the manifest.
        let manifest_path = dir.as_ref().join(format!("{}.json", name.as_ref()));
        let manifest_file = File::create(&manifest_path).unwrap();
        serde_json::to_writer(
            &manifest_file,
            &json!({
                    "version": "1",
                    "repository": "testrepository.com",
                    "package": {
                        "name": name.as_ref(),
                        "version": "1",
                    },
                    "blobs": [
                        {
                            "source_path": format!("path/to/{}/meta.far", name.as_ref()),
                            "path": "meta/",
                            "merkle":
                                "0000000000000000000000000000000000000000000000000000000000000000",
                            "size": 1
                        },
                        {
                            "source_path": &data_path,
                            "path": &data_file_name,
                            "merkle":
                                "1111111111111111111111111111111111111111111111111111111111111111",
                            "size": 1
                        },
                    ],
                }
            ),
        )
        .unwrap();
        manifest_path
    }

    #[fuchsia_async::run_singlethreaded(test)]
    async fn construct() {
        let tmp = tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();

        let image_config = ImageAssemblyConfig::new_for_testing("kernel");

        // Create a fake base package.
        let system_manifest = generate_test_manifest_file(dir, "extra_base");
        let base_manifest = generate_test_manifest_file(dir, "test_static");
        let cache_manifest = generate_test_manifest_file(dir, "test_cache");
        let mut product_config = ImageAssemblyConfig::new_for_testing("kernel");
        product_config.system.push(system_manifest);
        product_config.base.push(base_manifest);
        product_config.cache.push(cache_manifest);

        // Construct the base package.
        let mut assembled_system = AssembledSystem {
            images: Default::default(),
            board_name: "my_board".into(),
            partitions_config: None,
            system_release_info: SystemReleaseInfo::new_for_testing(),
            platform_tools: vec![],
            delivery_blob_type: None,
        };
        let base_package =
            construct_base_package(&mut assembled_system, dir, "system_image", &product_config)
                .unwrap();

        let size_byteses = vec![None, Some(32 * 1024 * 1024)];
        for size_bytes in size_byteses {
            let ConstructedFxfs { image_path, sparse_image_path, contents: blobs } =
                construct_fxfs(
                    dir,
                    &image_config,
                    &base_package,
                    &Fxfs { size_bytes, ..Default::default() },
                )
                .await
                .unwrap();

            // Ensure something was created.
            assert!(image_path.exists());
            assert!(sparse_image_path.exists());
            if let Some(size) = size_bytes {
                assert_eq!(size, std::fs::metadata(image_path).unwrap().len());
            }

            // Ensure the blobs match expectations.
            let blobs = blobs.relativize(dir).unwrap();
            assert!(!blobs.packages.base.metadata.is_empty());
            assert!(blobs.packages.cache.metadata.is_empty());
        }
    }
    #[fuchsia_async::run_singlethreaded(test)]
    async fn construct_ramdisk_deduplicates_bootfs_blobs() {
        // Guards the end-to-end ramdisk deduplication contract: blobs present in bootfs packages
        // (including subpackages) must be omitted from the built Fxfs image, while BlobfsContents
        // must still succeed by recording 0 used_space_in_blobfs for omitted blobs instead of
        // failing on missing merkles.
        let tmp = tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap();

        let sub_meta_path = dir.join("sub_meta.far");
        std::fs::write(&sub_meta_path, b"sub-meta").unwrap();
        let sub_meta = BlobInfo {
            source_path: sub_meta_path.into_string(),
            path: "meta/".into(),
            merkle: fuchsia_merkle::root_from_slice(b"sub-meta"),
            size: 8,
        };

        let sub_shared_path = dir.join("sub_shared.bin");
        std::fs::write(&sub_shared_path, b"sub-shared").unwrap();
        let sub_shared = BlobInfo {
            source_path: sub_shared_path.into_string(),
            path: "data/sub_shared".into(),
            merkle: fuchsia_merkle::root_from_slice(b"sub-shared"),
            size: 10,
        };

        let sub_manifest_path = dir.join("shared_sub.json");
        let sub_manifest = PackageManifestBuilder::new(MetaPackage::from_name_and_variant_zero(
            "shared_sub".parse().unwrap(),
        ))
        .add_blob(sub_meta.clone())
        .add_blob(sub_shared.clone())
        .build();
        serde_json::to_writer(File::create(&sub_manifest_path).unwrap(), &sub_manifest).unwrap();
        let sub_info = SubpackageInfo {
            manifest_path: sub_manifest_path.into_string(),
            name: "shared_sub".into(),
            merkle: sub_meta.merkle,
        };

        let shared_path = dir.join("shared.bin");
        std::fs::write(&shared_path, b"shared").unwrap();
        let shared = BlobInfo {
            source_path: shared_path.into_string(),
            path: "data/shared".into(),
            merkle: fuchsia_merkle::root_from_slice(b"shared"),
            size: 6,
        };

        let unique_path = dir.join("unique.bin");
        std::fs::write(&unique_path, b"unique").unwrap();
        let unique = BlobInfo {
            source_path: unique_path.into_string(),
            path: "data/unique".into(),
            merkle: fuchsia_merkle::root_from_slice(b"unique"),
            size: 6,
        };

        let bootfs_meta_path = dir.join("bootfs_meta.far");
        std::fs::write(&bootfs_meta_path, b"bootfs-meta").unwrap();
        let bootfs_manifest_path = dir.join("bootfs_pkg.json");
        let bootfs_manifest = PackageManifestBuilder::new(MetaPackage::from_name_and_variant_zero(
            "bootfs_pkg".parse().unwrap(),
        ))
        .add_blob(BlobInfo {
            source_path: bootfs_meta_path.into_string(),
            path: "meta/".into(),
            merkle: fuchsia_merkle::root_from_slice(b"bootfs-meta"),
            size: 11,
        })
        .add_blob(shared.clone())
        .add_subpackage(sub_info.clone())
        .build();
        serde_json::to_writer(File::create(&bootfs_manifest_path).unwrap(), &bootfs_manifest)
            .unwrap();

        let base_meta_path = dir.join("base_meta.far");
        std::fs::write(&base_meta_path, b"base-meta").unwrap();
        let base_meta = BlobInfo {
            source_path: base_meta_path.into_string(),
            path: "meta/".into(),
            merkle: fuchsia_merkle::root_from_slice(b"base-meta"),
            size: 9,
        };
        let base_manifest_path = dir.join("base_pkg.json");
        let base_manifest = PackageManifestBuilder::new(MetaPackage::from_name_and_variant_zero(
            "base_pkg".parse().unwrap(),
        ))
        .add_blob(base_meta.clone())
        .add_blob(shared.clone())
        .add_blob(unique.clone())
        .add_subpackage(sub_info)
        .build();
        serde_json::to_writer(File::create(&base_manifest_path).unwrap(), &base_manifest).unwrap();

        let mut image_config = ImageAssemblyConfig::new_for_testing("kernel");
        image_config.image_mode = FilesystemImageMode::Ramdisk;
        image_config.bootfs_packages.push(bootfs_manifest_path);
        image_config.base.push(base_manifest_path);

        let mut assembled_system = AssembledSystem {
            images: Default::default(),
            board_name: "my_board".into(),
            partitions_config: None,
            system_release_info: SystemReleaseInfo::new_for_testing(),
            platform_tools: vec![],
            delivery_blob_type: None,
        };
        let base_package =
            construct_base_package(&mut assembled_system, dir, "system_image", &image_config)
                .unwrap();

        let ramdisk =
            construct_fxfs(dir, &image_config, &base_package, &Fxfs::default()).await.unwrap();

        let base_pkg_blobs: HashMap<&str, u64> = ramdisk
            .contents
            .packages
            .base
            .metadata
            .iter()
            .find(|p| p.name == "base_pkg")
            .unwrap()
            .blobs
            .iter()
            .map(|b| (b.path.as_str(), b.used_space_in_blobfs))
            .collect();
        assert_eq!(base_pkg_blobs["data/shared"], 0);
        assert_eq!(base_pkg_blobs["shared_sub/meta/"], 0);
        assert_eq!(base_pkg_blobs["shared_sub/data/sub_shared"], 0);
        assert!(base_pkg_blobs["meta/"] > 0);
        assert!(base_pkg_blobs["data/unique"] > 0);

        let ramdisk_merkles: HashSet<String> =
            assembly_fxfs::read_blobs_json(dir.join("blobs.json"))
                .unwrap()
                .into_iter()
                .map(|e| e.merkle)
                .collect();
        assert!(!ramdisk_merkles.contains(&shared.merkle.to_string()));
        assert!(!ramdisk_merkles.contains(&sub_meta.merkle.to_string()));
        assert!(!ramdisk_merkles.contains(&sub_shared.merkle.to_string()));
        assert!(ramdisk_merkles.contains(&base_meta.merkle.to_string()));
        assert!(ramdisk_merkles.contains(&unique.merkle.to_string()));
        assert!(ramdisk_merkles.contains(&base_package.merkle.to_string()));
    }
}
