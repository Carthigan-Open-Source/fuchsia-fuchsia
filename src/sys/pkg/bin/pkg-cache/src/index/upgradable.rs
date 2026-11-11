// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::frozen_index::{BaseIndex, CacheIndex};
use fidl_fuchsia_pkg as fpkg;
use fuchsia_hash::Hash;
use fuchsia_url::fuchsia_pkg::{PinnedAbsolutePackageUrl, UnpinnedAbsolutePackageUrl};
use log::error;
use std::collections::{HashMap, HashSet};

/// Tracks upgradable package URLs and the hashes they currently resolve to.
#[derive(Debug, Default)]
pub(super) struct UpgradableIndex {
    packages: HashMap<UnpinnedAbsolutePackageUrl, Hash>,
}

impl UpgradableIndex {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Resolves `url` to its current hash, falling back to `cache_packages` if not overridden by
    /// `SetUpgradableUrls`.
    pub(super) fn get_hash(
        &self,
        url: &UnpinnedAbsolutePackageUrl,
        cache_packages: &CacheIndex,
    ) -> Option<Hash> {
        self.packages
            .get(url)
            .or_else(|| cache_packages.root_package_urls_and_hashes().get(url))
            .copied()
    }

    /// Associates upgradable package URLs with their hashes.
    pub(super) fn set_upgradable_urls(
        &mut self,
        pinned_urls: Vec<fpkg::PackageUrl>,
        base_packages: &BaseIndex,
    ) -> Result<(), fpkg::SetUpgradableUrlsError> {
        let mut partial_set = false;
        for fpkg::PackageUrl { url } in pinned_urls {
            let url = match url.parse::<PinnedAbsolutePackageUrl>() {
                Ok(url) => url,
                Err(e) => {
                    error!("failed to parse pinned url {url:?}: {e:?}");
                    partial_set = true;
                    continue;
                }
            };
            if base_packages.root_package_urls_and_hashes().contains_key(url.as_unpinned()) {
                error!("upgrade base package {} is not allowed", url.as_unpinned());
                partial_set = true;
                continue;
            }
            let (unpinned, hash) = url.into_unpinned_and_hash();
            self.packages.insert(unpinned, hash);
        }

        if partial_set { Err(fpkg::SetUpgradableUrlsError::PartialSet) } else { Ok(()) }
    }

    /// Returns the root meta.far hashes of all currently registered upgradable packages.
    pub(super) fn protected_packages(&self) -> HashSet<Hash> {
        self.packages.values().copied().collect()
    }
}
