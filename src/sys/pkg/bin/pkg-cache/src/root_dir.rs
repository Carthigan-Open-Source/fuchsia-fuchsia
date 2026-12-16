// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::blob_storage::CurrentBootBlobs;

// Keeping the types as parameters instead of erasing them makes it easier to ensure that all of the
// RootDirs created by pkg-cache are backed by CurrentBootBlobs.
pub(crate) type RootDir = package_directory::RootDir<CurrentBootBlobs>;
pub(crate) type CachedRootDir = package_directory::CachedRootDir<CurrentBootBlobs>;
pub(crate) type RootDirCache = package_directory::RootDirCache<CurrentBootBlobs>;

/// Creates RootDirs backed by [`CurrentBootBlobs`] (preferentially using bootfs and then blobfs
/// when opening blobs).
#[derive(Debug, Clone)]
pub(crate) struct RootDirFactory {
    blobs: CurrentBootBlobs,
}

impl RootDirFactory {
    fn new(blobs: CurrentBootBlobs) -> Self {
        Self { blobs }
    }

    /// Create a RootDir for `hash`.
    pub(crate) async fn create(
        &self,
        hash: fuchsia_hash::Hash,
    ) -> Result<RootDir, package_directory::Error> {
        package_directory::RootDir::new_raw(self.blobs.clone(), hash).await
    }
}

/// Create a [`RootDirFactory`] and a [`RootDirCache`] whose RootDirs read blobs from `blobs`.
pub(crate) fn new(blobs: CurrentBootBlobs) -> (RootDirFactory, RootDirCache) {
    (RootDirFactory::new(blobs.clone()), RootDirCache::new(blobs))
}

/// Like calling [`new`] with an empty bootfs and the supplied `blobfs`.
#[cfg(test)]
pub(crate) fn new_test(blobfs: blobfs::Client) -> (RootDirFactory, RootDirCache) {
    new(CurrentBootBlobs::new_test(blobfs))
}
