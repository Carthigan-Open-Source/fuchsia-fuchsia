// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tests for some of the filesystem corruption handling paths. These naturally have a lot of error
//! messages since corruption is Bad, so they are in their own test package that allows error logs.

pub mod config;
use assert_matches::assert_matches;
use config::{blob_fs_type, data_fs_name, data_fs_spec, data_fs_type, new_builder, volumes_spec};
use fidl_fuchsia_io as fio;

#[fuchsia::test]
async fn data_reformatted_when_corrupt() {
    let mut builder = new_builder();
    builder.with_disk().format_volumes(volumes_spec()).format_data(data_fs_spec()).corrupt_data();
    let mut fixture = builder.build().await;

    fixture.check_fs_type("data", data_fs_type()).await;
    fixture.check_test_data_file_absent().await;

    // Ensure blobs are not reformatted.
    fixture.check_fs_type("blob", blob_fs_type()).await;
    fixture.check_test_blob().await;

    fixture
        .wait_for_crash_reports(
            1,
            data_fs_name(),
            &format!("fuchsia-{}-corruption", data_fs_name()),
        )
        .await;

    fixture.tear_down().await;
}

#[cfg(feature = "fxblob")]
#[fuchsia::test]
async fn fxfs_volume_fsck_error_reports_once_from_fxfs() {
    let mut builder = new_builder();
    builder
        .with_disk()
        .format_volumes(volumes_spec())
        .format_data(data_fs_spec())
        .corrupt_fxfs_unencrypted();
    let mut fixture = builder.build().await;

    fixture.check_fs_type("data", data_fs_type()).await;
    fixture.check_test_data_file_absent().await;

    // Ensure blobs are not reformatted.
    fixture.check_fs_type("blob", blob_fs_type()).await;
    fixture.check_test_blob().await;

    let reports = fixture.wait_for_crash_reports(1, "fxfs", "fuchsia-fxfs-fsck-error").await;
    let annotations = reports[0].annotations.as_ref().expect("missing annotations");
    let scope = annotations
        .iter()
        .find(|a| a.key == "fxfs.fsck.scope")
        .map(|a| a.value.as_str())
        .expect("missing fxfs.fsck.scope");
    assert_eq!(scope, "volume:unencrypted");
    assert!(
        annotations.iter().any(|a| a.key == "fxfs.fsck.error_count" && a.value != "0"),
        "unexpected annotations: {annotations:?}"
    );
    let attachments = reports[0].attachments.as_ref().expect("missing attachments");
    let err_attachment = attachments
        .iter()
        .find(|a| a.key == "fxfs_fsck_errors.txt")
        .expect("missing fxfs_fsck_errors.txt");
    let mut buf = vec![0u8; err_attachment.value.size as usize];
    err_attachment.value.vmo.read(&mut buf, 0).expect("vmo read failed");
    let text = std::str::from_utf8(&buf).expect("invalid utf8");
    assert!(
        text.contains("Filter for layer files is invalid")
            || text.contains("contains out-of-order records"),
        "unexpected attachment: {text}"
    );
    assert!(
        !text.contains("corrupt_unencrypted_layer_marker"),
        "unexpected marker leaked in attachment: {text}"
    );

    // tear_down() asserts that no duplicate `fuchsia-fxfs-corruption` report was filed by fshost.
    fixture.tear_down().await;
}

#[fuchsia::test]
#[cfg_attr(any(feature = "f2fs-no-zxcrypt", feature = "minfs-no-zxcrypt"), ignore)]
async fn format_rotates_tee_key_invalidating_old_volume() {
    // Boot 1: format the data volume with TEE hardware-derived keys and write a sentinel file.
    let mut builder = new_builder().with_crypt_policy(crypt_policy::Policy::TeeRequired);
    let tee = builder.tee();
    builder.with_disk().format_volumes(volumes_spec());
    let fixture = builder.build().await;

    fixture.check_fs_type("data", data_fs_type()).await;
    assert_eq!(tee.rotate_count(), 1);
    assert_eq!(tee.epoch(), 1);

    let data_dir = fixture.dir("data", fio::PERM_READABLE | fio::PERM_WRITABLE);
    let file = fuchsia_fs::directory::open_file(
        &data_dir,
        "sentinel",
        fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
    )
    .await
    .expect("open sentinel");
    fuchsia_fs::file::write(&file, "old data").await.expect("write sentinel");
    drop(file);
    drop(data_dir);

    let old_disk = fixture.tear_down().await.unwrap();

    // Boot 2: format a fresh data volume using the same TEE. Formatting must rotate the hardware
    // key so any previously wrapped volume keys can no longer be unwrapped.
    let mut builder = new_builder()
        .with_crypt_policy(crypt_policy::Policy::TeeRequired)
        .with_tee_instance(tee.clone());
    builder.with_disk().format_volumes(volumes_spec());
    let fixture = builder.build().await;

    fixture.check_fs_type("data", data_fs_type()).await;
    assert_eq!(tee.rotate_count(), 2);
    assert_eq!(tee.epoch(), 2);
    fixture.tear_down().await;

    // Boot 3: attempt to replay `old_disk`. Unwrapping must fail because the TEE key was rotated
    // in Boot 2, triggering a reformat (and another rotation).
    let mut fixture = new_builder()
        .with_crypt_policy(crypt_policy::Policy::TeeRequired)
        .with_tee_instance(tee.clone())
        .with_disk_from(old_disk)
        .build()
        .await;

    fixture.check_fs_type("data", data_fs_type()).await;
    fixture.check_fs_type("blob", blob_fs_type()).await;
    fixture.check_test_blob().await;
    assert_eq!(tee.rotate_count(), 3);
    assert_eq!(tee.epoch(), 3);
    assert_matches!(
        fuchsia_fs::directory::open_file(
            &fixture.dir("data", fio::PERM_READABLE),
            "sentinel",
            fio::PERM_READABLE,
        )
        .await
        .expect_err("old sentinel should not be readable after key rotation"),
        fuchsia_fs::node::OpenError::OpenError(zx::Status::NOT_FOUND)
    );
    fixture
        .wait_for_crash_reports(
            1,
            data_fs_name(),
            &format!("fuchsia-{}-corruption", data_fs_name()),
        )
        .await;

    fixture.tear_down().await;
}
