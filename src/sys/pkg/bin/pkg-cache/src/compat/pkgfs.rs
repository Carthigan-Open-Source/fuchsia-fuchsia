// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::blob_storage::CurrentBootBlobs;
use std::sync::Arc;

mod validation;

/// Make the pkgfs compatibility directory, which has the following structure:
///   ./ctl/validation/missing
pub fn make_dir(
    base_packages: Arc<crate::BaseIndex>,
    current_boot_blobs: CurrentBootBlobs,
) -> Arc<dyn vfs::directory::entry::DirectoryEntry> {
    vfs::pseudo_directory! {
        "ctl" => vfs::pseudo_directory! {
            "validation" => validation::Validation::new(
                current_boot_blobs,
                base_packages,
            )
        },
    }
}
