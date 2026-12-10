// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{Container, Filesystem, FilesystemLauncher, FxfsFsckError};
use crate::crypt;
use crate::device::constants::{BLOB_VOLUME_LABEL, DATA_VOLUME_LABEL, UNENCRYPTED_VOLUME_LABEL};
use anyhow::{Context, Error};
use async_trait::async_trait;
use crypt_policy::{Policy, get_policy};
use fidl_fuchsia_fs_startup::CheckOptions;
use fs_management::filesystem::ServingMultiVolumeFilesystem;
use std::collections::HashSet;

pub struct FxfsContainer {
    fs: ServingMultiVolumeFilesystem,
    is_ramdisk: bool,
}

impl FxfsContainer {
    pub fn new(fs: ServingMultiVolumeFilesystem, is_ramdisk: bool) -> Self {
        Self { fs, is_ramdisk }
    }

    async fn crypt_policy(&self) -> Result<Policy, Error> {
        if self.is_ramdisk { Ok(Policy::Null) } else { get_policy().await }
    }
}

#[async_trait]
impl Container for FxfsContainer {
    fn fs(&mut self) -> &mut ServingMultiVolumeFilesystem {
        &mut self.fs
    }

    fn into_fs(self: Box<Self>) -> ServingMultiVolumeFilesystem {
        self.fs
    }

    fn blobfs_volume_label(&self) -> &'static str {
        BLOB_VOLUME_LABEL
    }

    async fn maybe_check_blob_volume(&mut self) -> Result<(), Error> {
        self.fs
            .check_volume(
                BLOB_VOLUME_LABEL,
                CheckOptions { repair_warnings: Some(true), ..Default::default() },
            )
            .await
            .context(FxfsFsckError)
            .context("Failed to verify the blob volume")
    }

    async fn serve_data(&mut self, launcher: &FilesystemLauncher) -> Result<Filesystem, Error> {
        let volumes: HashSet<String> = self.get_volumes().await?.into_iter().collect();
        // If we have all the expected volumes, try to unlock the data volume. If we are missing
        // any volumes, or if unlocking fails, we reformat the data and unencrypted volumes.
        let mut expected =
            HashSet::from([BLOB_VOLUME_LABEL, DATA_VOLUME_LABEL, UNENCRYPTED_VOLUME_LABEL]);
        for volume in volumes {
            expected.remove(volume.as_str());
        }
        if expected.is_empty() {
            let policy = self.crypt_policy().await?;
            match crypt::fxfs::unlock_data_volume(&mut self.fs, &launcher.config, policy).await {
                Ok(Some((crypt_service, _, volume))) => {
                    return Ok(Filesystem::ServingVolumeInMultiVolume(Some(crypt_service), volume));
                }
                Ok(None) => {
                    log::warn!(
                        "could not find keybag. Perhaps the keys were shredded? \
                         Reformatting the data and unencrypted volumes."
                    );
                }
                Err(error) => {
                    if crypt_policy::is_key_service_unavailable(&error) {
                        if launcher.config.ramdisk_image {
                            return Err(error.context("key service unavailable in recovery"));
                        }
                        // Panic to force a reboot rather than falling through to format_data() and
                        // wiping data. Returning `Err` here would only be logged by
                        // `device_handler` without terminating fshost.
                        panic!(
                            "unlock_data_volume failed because key service is unavailable: {:?}",
                            error
                        );
                    }
                    launcher.report_corruption("fxfs", &error);
                    log::error!(
                        error:?;
                        "unlock_data_volume failed. Reformatting the data and unencrypted volumes."
                    );
                }
            }
        } else {
            log::warn!("The following volumes were expected but not found: {:?}", expected);
        }
        self.format_data(launcher).await
    }

    async fn format_data(&mut self, launcher: &FilesystemLauncher) -> Result<Filesystem, Error> {
        let policy = self.crypt_policy().await?;
        self.remove_all_non_blob_volumes().await?;
        let (crypt_service, _, volume) =
            crypt::fxfs::init_data_volume(&mut self.fs, &launcher.config, policy)
                .await
                .context("initializing data volume encryption")?;

        Ok(Filesystem::ServingVolumeInMultiVolume(Some(crypt_service), volume))
    }

    async fn shred_data(&mut self) -> Result<(), Error> {
        crypt::fxfs::shred_key_bag(&self.fs).await
    }

    fn data_requires_zxcrypt(&self, _launcher: &FilesystemLauncher) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_fs_startup::{VolumeRequest, VolumeRequestStream};
    use fuchsia_sync::Mutex;
    use futures::TryStreamExt;
    use std::sync::Arc;
    use vfs::execution_scope::ExecutionScope;

    #[fuchsia::test]
    async fn maybe_check_blob_volume_sets_repair_warnings() {
        let received_repair_warnings = Arc::new(Mutex::new(None));
        let received_clone = received_repair_warnings.clone();
        let exposed_dir = vfs::pseudo_directory! {
            "volumes" => vfs::pseudo_directory! {
                BLOB_VOLUME_LABEL => vfs::service::host(move |mut stream: VolumeRequestStream| {
                    let received = received_clone.clone();
                    async move {
                        while let Ok(Some(request)) = stream.try_next().await {
                            match request {
                                VolumeRequest::Check { options, responder } => {
                                    *received.lock() = Some(options.repair_warnings);
                                    let _ = responder.send(Ok(()));
                                }
                                other => panic!("unexpected VolumeRequest: {other:?}"),
                            }
                        }
                    }
                }),
            },
        };
        let scope = ExecutionScope::new();
        let exposed_dir_proxy = vfs::directory::serve_read_only(exposed_dir, scope.clone());
        let mut container = FxfsContainer::new(
            ServingMultiVolumeFilesystem::from_exposed_dir(exposed_dir_proxy),
            false,
        );
        container.maybe_check_blob_volume().await.expect("maybe_check_blob_volume failed");
        assert_eq!(*received_repair_warnings.lock(), Some(Some(true)));
        scope.shutdown();
    }
}
