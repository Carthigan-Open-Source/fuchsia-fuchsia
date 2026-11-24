// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tests for some of the filesystem corruption handling paths. These naturally have a lot of error
//! messages since corruption is Bad, so they are in their own test package that allows error logs.

pub mod config;
use config::{blob_fs_type, data_fs_name, data_fs_spec, data_fs_type, new_builder, volumes_spec};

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
    assert!(text.contains("Layer file"), "unexpected attachment: {text}");
    assert!(
        !text.contains("corrupt_unencrypted_layer_marker"),
        "unexpected marker leaked in attachment: {text}"
    );

    // tear_down() asserts that no duplicate `fuchsia-fxfs-corruption` report was filed by fshost.
    fixture.tear_down().await;
}
