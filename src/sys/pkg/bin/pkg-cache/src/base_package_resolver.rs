// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::package_resolver::{self, SubpackageError};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_pkg as fpkg;
use fuchsia_hash::Hash;
use fuchsia_url::RelativePackageUrl;
use fuchsia_url::fuchsia_pkg::AbsolutePackageUrl;
use std::sync::Arc;

const FLAGS: fio::Flags = fio::PERM_READABLE.union(fio::PERM_EXECUTABLE);

/// The package resolver implementation used by the base component resolver.
pub(crate) struct Resolver {
    base_index: Arc<crate::BaseIndex>,
    authenticator: context_authenticator::ContextAuthenticator,
    open_packages: crate::RootDirCache,
    scope: package_directory::ExecutionScope,
}

impl Resolver {
    pub(crate) fn new(
        base_index: Arc<crate::BaseIndex>,
        authenticator: context_authenticator::ContextAuthenticator,
        open_packages: crate::RootDirCache,
        scope: package_directory::ExecutionScope,
    ) -> Arc<Self> {
        Arc::new(Self { base_index, authenticator, open_packages, scope })
    }

    pub(crate) fn lookup(&self, url: &AbsolutePackageUrl) -> Result<fuchsia_hash::Hash, Error> {
        // TODO(https://fxbug.dev/335388895): Remove zero-variant fallback once variant is gone.
        // Base packages must have a variant of zero, and the variant is cleared before adding the
        // URL to the base_packages map. Clients are allowed to specify or omit the variant (clients
        // generally omit so we minimize the number of allocations in that case).
        let mut url_storage;
        let url = match url.variant() {
            Some(variant) if variant.is_zero() => {
                url_storage = url.clone();
                url_storage.clear_variant();
                &url_storage
            }
            _ => url,
        };
        match url {
            AbsolutePackageUrl::Pinned(pinned) => {
                // Resolution of pinned packages is used by CM to save memory by recreating
                // component declarations on demand (by re-resolving them) instead of caching them.
                // TODO(https://fxbug.dev/452379656): Implement handle-based contexts for package
                // resolution, migrate CM to using said contexts to re-resolve packages instead of
                // making pinned resolves, and then re-forbid pinned resolves here.
                match self.base_index.url_to_hash(pinned.as_unpinned()) {
                    Some(index_hash) if index_hash == &pinned.hash() => Ok(*index_hash),
                    Some(index_hash) => Err(Error::MismatchedPin {
                        pinned_hash: pinned.hash(),
                        index_hash: *index_hash,
                    }),
                    None => Err(Error::PackageNotInIndex),
                }
            }
            AbsolutePackageUrl::Unpinned(url) => match self.base_index.url_to_hash(url) {
                Some(index_hash) => Ok(*index_hash),
                None => Err(Error::PackageNotInIndex),
            },
        }
    }
}

impl package_resolver::PackageResolver for Resolver {
    const NAME: &'static str = "base";
    type Error = Error;
    type Dir = crate::CachedRootDir;

    async fn resolve(&self, url: &AbsolutePackageUrl) -> Result<Arc<crate::CachedRootDir>, Error> {
        let pkg_id = self.lookup(url)?;
        self.open_packages.get_or_insert(pkg_id, None).await.map_err(Error::CreatePackageDirectory)
    }

    async fn resolve_subpackage(
        &self,
        superpackage: Hash,
        url: &RelativePackageUrl,
    ) -> Result<Arc<crate::CachedRootDir>, SubpackageError> {
        package_resolver::resolve_subpackage_with_open_package_tracking(
            &self.open_packages,
            superpackage,
            url,
        )
        .await
    }

    fn flags(&self, _package: &Hash) -> fio::Flags {
        FLAGS
    }

    fn authenticator(&self) -> &context_authenticator::ContextAuthenticator {
        &self.authenticator
    }

    fn scope(&self) -> &package_directory::ExecutionScope {
        &self.scope
    }
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum Error {
    #[error("hash in URL does not match hash in index, url: {pinned_hash}, index: {index_hash}")]
    MismatchedPin { pinned_hash: fuchsia_hash::Hash, index_hash: fuchsia_hash::Hash },

    #[error("create package directory")]
    CreatePackageDirectory(#[source] package_directory::Error),

    #[error("the package URL was not found in the index")]
    PackageNotInIndex,
}

impl From<&Error> for fidl_fuchsia_component_resolution::ResolverError {
    fn from(err: &Error) -> fidl_fuchsia_component_resolution::ResolverError {
        use Error::*;
        use fidl_fuchsia_component_resolution::ResolverError as ferror;
        match err {
            MismatchedPin { .. } => ferror::InvalidArgs,
            CreatePackageDirectory(_) => ferror::Io,
            PackageNotInIndex => ferror::PackageNotFound,
        }
    }
}

impl From<Error> for fidl_fuchsia_component_resolution::ResolverError {
    fn from(err: Error) -> fidl_fuchsia_component_resolution::ResolverError {
        (&err).into()
    }
}

impl From<&Error> for fpkg::ResolveError {
    fn from(err: &Error) -> fpkg::ResolveError {
        use Error::*;
        use fpkg::ResolveError as ferror;
        match err {
            MismatchedPin { .. } => ferror::InvalidUrl,
            CreatePackageDirectory(_) => ferror::Io,
            PackageNotInIndex => ferror::PackageNotFound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package_resolver::PackageResolver as _;
    use assert_matches::assert_matches;
    use std::collections::HashSet;

    #[fuchsia::test]
    async fn resolve_rejects_pinned_url_that_does_not_match_base_package_hash() {
        let resolver = Resolver::new(
            Arc::new(crate::BaseIndex::new_test_only(
                HashSet::new(),
                [("fuchsia-pkg://fuchsia.test/name".parse().unwrap(), [0; 32].into())],
            )),
            context_authenticator::ContextAuthenticator::new(),
            crate::root_dir::new_test(blobfs::Client::new_test().0).await.1,
            vfs::execution_scope::ExecutionScope::new(),
        );
        assert_matches!(
            resolver
                .resolve(
                    &"fuchsia-pkg://fuchsia.test/name?\
                        hash=1111111111111111111111111111111111111111111111111111111111111111"
                        .parse()
                        .unwrap()
                )
                .await,
            Err(Error::MismatchedPin{pinned_hash, index_hash})
                if pinned_hash == [17; 32].into() && index_hash == [0; 32].into()
        )
    }

    #[fuchsia::test]
    async fn resolve_clears_zero_variant() {
        let pkg = fuchsia_pkg_testing::PackageBuilder::new("name").build().await.unwrap();
        let blobfs = blobfs_ramdisk::BlobfsRamdisk::start().await.unwrap();
        pkg.write_to_blobfs(&blobfs).await;
        let open_packages = crate::root_dir::new_test(blobfs.client()).await.1;
        let resolver = Resolver::new(
            Arc::new(crate::BaseIndex::new_test_only(
                HashSet::new(),
                [("fuchsia-pkg://fuchsia.test/name".parse().unwrap(), *pkg.hash())],
            )),
            context_authenticator::ContextAuthenticator::new(),
            open_packages,
            vfs::execution_scope::ExecutionScope::new(),
        );

        let root_dir =
            resolver.resolve(&"fuchsia-pkg://fuchsia.test/name/0".parse().unwrap()).await.unwrap();

        assert_eq!(root_dir.hash(), pkg.hash());
    }

    #[fuchsia::test]
    async fn resolve_allows_pinned_url_that_matches_base_package_hash() {
        let pkg = fuchsia_pkg_testing::PackageBuilder::new("name").build().await.unwrap();
        let blobfs = blobfs_ramdisk::BlobfsRamdisk::start().await.unwrap();
        pkg.write_to_blobfs(&blobfs).await;
        let open_packages = crate::root_dir::new_test(blobfs.client()).await.1;
        let resolver = Resolver::new(
            Arc::new(crate::BaseIndex::new_test_only(
                HashSet::new(),
                [("fuchsia-pkg://fuchsia.test/name".parse().unwrap(), *pkg.hash())],
            )),
            context_authenticator::ContextAuthenticator::new(),
            open_packages,
            vfs::execution_scope::ExecutionScope::new(),
        );
        let url = format!("fuchsia-pkg://fuchsia.test/name?hash={}", pkg.hash());

        let root_dir = resolver.resolve(&url.parse().unwrap()).await.unwrap();

        assert_eq!(root_dir.hash(), pkg.hash());
    }

    #[fuchsia::test]
    async fn resolve_does_not_clear_non_zero_variant() {
        let resolver = Resolver::new(
            Arc::new(crate::BaseIndex::new_test_only(
                HashSet::new(),
                [("fuchsia-pkg://fuchsia.test/name".parse().unwrap(), [0u8; 32].into())],
            )),
            context_authenticator::ContextAuthenticator::new(),
            crate::root_dir::new_test(blobfs::Client::new_test().0).await.1,
            vfs::execution_scope::ExecutionScope::new(),
        );
        assert_matches!(
            resolver.resolve(&"fuchsia-pkg://fuchsia.test/name/1".parse().unwrap()).await,
            Err(Error::PackageNotInIndex)
        );
    }
}
