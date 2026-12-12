// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::TestEnv;
use fidl_fuchsia_io as fio;
use fuchsia_pkg_testing::{PackageBuilder, SystemImageBuilder};

#[fuchsia::test]
async fn expose_pkgfs_ctl_validation_missing_file() {
    let blobfs = blobfs_ramdisk::BlobfsRamdisk::builder().impl_from_env().start().await.unwrap();
    let base_package_with_missing_blob = PackageBuilder::new("has-missing-blob")
        .add_resource_at("missing-blob", b"missing-blob-contents".as_slice())
        .build()
        .await
        .unwrap();
    let system_image_package =
        SystemImageBuilder::new().static_packages(&[&base_package_with_missing_blob]).build().await;
    base_package_with_missing_blob.write_to_blobfs(&blobfs).await;
    system_image_package.write_to_blobfs(&blobfs).await;
    let mut missing_blob = None;
    for blob_info in base_package_with_missing_blob.content_blob_files() {
        let hash = blob_info.merkle.to_string();
        let () = blobfs
            .root_dir_proxy()
            .unwrap()
            .unlink(&hash, &fio::UnlinkOptions::default())
            .await
            .unwrap()
            .unwrap();
        assert!(missing_blob.is_none());
        missing_blob = Some(hash);
    }
    let env = TestEnv::builder()
        .blobfs_and_system_image_hash(blobfs, Some(*system_image_package.hash()))
        .build()
        .await;

    let missing = fuchsia_fs::directory::open_file(
        &env.proxies.pkgfs,
        "ctl/validation/missing",
        fio::PERM_READABLE,
    )
    .await
    .unwrap();

    assert_eq!(
        fuchsia_fs::file::read(&missing).await.unwrap(),
        format!("{}\n", missing_blob.unwrap()).into_bytes()
    );

    let () = env.stop().await;
}

#[fuchsia::test]
async fn expose_system_image_package_as_system_directory() {
    let system_image_package = SystemImageBuilder::new().build().await;
    let env =
        TestEnv::builder().blobfs_from_system_image(&system_image_package).await.build().await;

    system_image_package.verify_contents(&env.system_dir().await).await.unwrap();

    let () = env.stop().await;
}

#[fuchsia::test]
async fn pkgfs_ctl_validation_missing_considers_bootfs_blobs_and_reports_absent_blobs() {
    let in_bootfs_content = b"in-bootfs-contents";
    let in_bootfs_hash = fuchsia_merkle::root_from_slice(in_bootfs_content);
    let absent_content = b"absent-from-both-contents";
    let absent_hash = fuchsia_merkle::root_from_slice(absent_content);

    let base_pkg = PackageBuilder::new("partial-bootfs-base")
        .add_resource_at("in-bootfs", in_bootfs_content.as_slice())
        .add_resource_at("absent", absent_content.as_slice())
        .build()
        .await
        .unwrap();
    let system_image = SystemImageBuilder::new().static_packages(&[&base_pkg]).build().await;
    let (base_meta_far, _) = base_pkg.contents();

    let blobfs = blobfs_ramdisk::BlobfsRamdisk::builder().impl_from_env().start().await.unwrap();
    let env = TestEnv::builder()
        .blobfs_and_system_image_hash(blobfs, Some(*system_image.hash()))
        .add_bootfs_package(&system_image)
        .add_bootfs_blob(base_meta_far.merkle, base_meta_far.contents)
        .add_bootfs_blob(in_bootfs_hash, in_bootfs_content.to_vec())
        .build()
        .await;

    let missing = fuchsia_fs::directory::open_file(
        &env.proxies.pkgfs,
        "ctl/validation/missing",
        fio::PERM_READABLE,
    )
    .await
    .unwrap();
    assert_eq!(
        fuchsia_fs::file::read(&missing).await.unwrap(),
        format!("{absent_hash}\n").into_bytes()
    );

    let () = env.stop().await;
}
