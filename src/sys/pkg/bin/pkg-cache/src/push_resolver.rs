// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::index::PackageIndex;
use crate::package_resolver::{self, SubpackageError};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_pkg as fpkg;
use fuchsia_hash::Hash;
use fuchsia_inspect as finspect;
use fuchsia_trace as ftrace;
use fuchsia_url::RelativePackageUrl;
use fuchsia_url::fuchsia_pkg::AbsolutePackageUrl;
use std::sync::Arc;

/// Resolves upgradable packages registered via `fuchsia.pkg/PackageCache.SetUpgradableUrls`,
/// falling back to the cache index when upgradable packages are enabled and a URL has not been
/// upgraded. Always uses open package tracking.
pub(crate) struct Resolver {
    package_index: Arc<PackageIndex>,
    authenticator: context_authenticator::ContextAuthenticator,
    open_packages: crate::RootDirCache,
    executability_decider: crate::executability::Decider,
    scope: package_directory::ExecutionScope,
    inspect: package_resolver::Inspect,
}

impl Resolver {
    pub(crate) fn new(
        package_index: Arc<PackageIndex>,
        authenticator: context_authenticator::ContextAuthenticator,
        open_packages: crate::RootDirCache,
        executability_decider: crate::executability::Decider,
        scope: package_directory::ExecutionScope,
        inspect: finspect::Node,
    ) -> Arc<Self> {
        Arc::new(Self {
            package_index,
            authenticator,
            open_packages,
            executability_decider,
            scope,
            inspect: package_resolver::Inspect::new(inspect, c"push resolve"),
        })
    }

    async fn resolve_impl(
        &self,
        url: &AbsolutePackageUrl,
        inspect: &finspect::Node,
        trace_id: ftrace::Id,
    ) -> Result<Arc<crate::CachedRootDir>, Error> {
        // TODO(https://fxbug.dev/542690903): Add eager package support.

        let AbsolutePackageUrl::Unpinned(url) = url else {
            return Err(Error::PinnedUrl);
        };
        // `cleanup_guard` keeps the resolved package protected from GC even if `SetUpgradableUrls`
        // replaces its URL before `resolve_impl` inserts it into `open_packages`.
        let (pkg_id, cleanup_guard) = {
            let _guard = ftrace::async_enter!(trace_id, c"app", c"lookup");
            self.package_index.open_upgradable(url).await.ok_or(Error::PackageNotFound)?
        };
        inspect.record_string("hash", pkg_id.to_string());
        let res = self
            .open_packages
            .get_or_insert(pkg_id, None)
            .await
            .map_err(|source| Error::CreatingRootDir { source, pkg_id });
        // Explicitly drop to guarantee it lives across open package insertion.
        drop(cleanup_guard);
        res
    }
}

impl package_resolver::PackageResolver for Resolver {
    const NAME: &'static str = "push";
    type Error = Error;
    type Dir = crate::CachedRootDir;

    async fn resolve(&self, url: &AbsolutePackageUrl) -> Result<Arc<crate::CachedRootDir>, Error> {
        self.inspect
            .record_resolve(url, async |inspect, trace_id| {
                self.resolve_impl(url, inspect, trace_id).await
            })
            .await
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

    fn flags(&self, package: &Hash) -> fio::Flags {
        self.executability_decider.decide(*package).into()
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
    #[error("upgradable packages must not be pinned")]
    PinnedUrl,

    #[error("the package URL was not found in the upgradable index")]
    PackageNotFound,

    #[error("creating root dir for {pkg_id}")]
    CreatingRootDir {
        #[source]
        source: package_directory::Error,
        pkg_id: Hash,
    },
}

impl From<&Error> for fpkg::ResolveError {
    fn from(err: &Error) -> Self {
        match err {
            Error::PinnedUrl => Self::InvalidUrl,
            Error::PackageNotFound => Self::PackageNotFound,
            Error::CreatingRootDir { .. } => Self::Io,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package_resolver::PackageResolver as _;
    use crate::test_utils::{
        expect_get_vmo_async, get_meta_far, next_get_vmo_async, respond_get_vmo,
    };
    use assert_matches::assert_matches;
    use fidl_fuchsia_fxfs as ffxfs;
    use fuchsia_async as fasync;
    use std::collections::{HashMap, HashSet};
    use std::pin::pin;
    use std::task::Poll;

    async fn read_protected_blobs(
        package_index: &PackageIndex,
        initialized: crate::index::UpgradablePackagesInitialized,
        blob_reader_stream: &mut ffxfs::BlobReaderRequestStream,
        meta_fars: &HashMap<Hash, Vec<u8>>,
    ) -> HashSet<Hash> {
        let gc_guard = package_index.acquire_gc_lock(initialized).await;
        let mut protected_blobs_future = pin!(gc_guard.protected_blobs());
        loop {
            if let Poll::Ready(blobs) =
                fasync::TestExecutor::poll_until_stalled(&mut protected_blobs_future).await
            {
                return blobs;
            }
            let (blob_hash, responder) = next_get_vmo_async(blob_reader_stream).await;
            respond_get_vmo(responder, &meta_fars[&blob_hash]);
        }
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn resolve_keeps_replaced_upgradable_package_protected_until_opened() {
        let (blobfs, _blobfs_dir_stream, mut blob_reader_stream, _) = blobfs::Client::new_test();
        let base_index = Arc::new(crate::BaseIndex::new_test_only(HashSet::new(), []));
        let cache_index = Arc::new(crate::CacheIndex::new_test_only(HashSet::new(), []));
        let package_index =
            Arc::new(PackageIndex::new(blobfs.clone(), Some(Arc::clone(&cache_index))));

        let bootfs = fidl::endpoints::create_proxy::<fio::DirectoryMarker>().0;
        let (_, open_packages) = crate::root_dir::new(bootfs, blobfs).await.unwrap();

        let authenticator = context_authenticator::ContextAuthenticator::new();
        let scope = vfs::execution_scope::ExecutionScope::new();
        let inspector = finspect::Inspector::default();
        let executability_decider = crate::executability::Decider::new(
            system_image::ExecutabilityRestrictions::Enforce,
            Arc::clone(&base_index),
        );
        let resolver = Resolver::new(
            Arc::clone(&package_index),
            authenticator,
            open_packages.clone(),
            executability_decider,
            scope,
            inspector.root().create_child("resolver"),
        );

        let url: AbsolutePackageUrl = "fuchsia-pkg://fuchsia.com/upgradable".parse().unwrap();
        let old_content = Hash::from([1u8; 32]);
        let old_meta = Hash::from([2u8; 32]);
        let old_meta_bytes = get_meta_far("upgradable", [old_content], []);

        let new_content = Hash::from([3u8; 32]);
        let new_meta = Hash::from([4u8; 32]);
        let new_meta_bytes = get_meta_far("upgradable", [new_content], []);

        let meta_fars =
            HashMap::from([(old_meta, old_meta_bytes.clone()), (new_meta, new_meta_bytes)]);

        package_index
            .set_upgradable_urls(
                vec![fpkg::PackageUrl { url: format!("{url}?hash={old_meta}") }],
                &base_index,
            )
            .await
            .unwrap();
        let initialized = package_index.wait_until_upgradable_packages_initialized().await;

        // Start resolving `url`; `Resolver::resolve` obtains a `CleanupGuard` for `old_meta` and
        // pauses inside `open_packages.get_or_insert` while reading `old_meta` from `BlobReader`.
        let mut resolve_future = pin!(resolver.resolve(&url));
        assert!(fasync::TestExecutor::poll_until_stalled(&mut resolve_future).await.is_pending());
        let get_old_meta_responder = expect_get_vmo_async(&mut blob_reader_stream, old_meta).await;

        // Replace `url` with `new_meta` before `resolve_future` inserts `old_meta` into
        // `open_packages`.
        package_index
            .set_upgradable_urls(
                vec![fpkg::PackageUrl { url: format!("{url}?hash={new_meta}") }],
                &base_index,
            )
            .await
            .unwrap();
        assert!(open_packages.list().is_empty());

        // `cleanup_guard` held inside `Resolver::resolve` keeps `old_meta` and `old_content`
        // protected in `PackageIndex` alongside `new_meta` and `new_content`.
        assert_eq!(
            read_protected_blobs(&package_index, initialized, &mut blob_reader_stream, &meta_fars)
                .await,
            HashSet::from([old_meta, old_content, new_meta, new_content])
        );

        // Complete the `BlobReader` request so `Resolver::resolve` inserts `old_meta` into
        // `open_packages` and drops `cleanup_guard` upon returning.
        respond_get_vmo(get_old_meta_responder, &old_meta_bytes);
        let old_root_dir = resolve_future.await.unwrap();
        assert_eq!(*old_root_dir.hash(), old_meta);
        assert_eq!(
            open_packages.list().into_iter().map(|dir| *dir.hash()).collect::<Vec<_>>(),
            vec![old_meta]
        );

        // Once `Resolver::resolve` returns, `PackageIndex` only protects `new_meta` (while
        // `old_meta` remains protected via `open_packages` until `old_root_dir` is dropped).
        assert_eq!(
            read_protected_blobs(&package_index, initialized, &mut blob_reader_stream, &meta_fars)
                .await,
            HashSet::from([new_meta, new_content])
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn resolve_rejects_pinned_url_without_waiting_for_initialization() {
        let (blobfs, _, _, _) = blobfs::Client::new_test();
        let base_index = Arc::new(crate::BaseIndex::new_test_only(HashSet::new(), []));
        let cache_index = Arc::new(crate::CacheIndex::new_test_only(HashSet::new(), []));
        let package_index = Arc::new(PackageIndex::new(blobfs.clone(), Some(cache_index)));
        let bootfs = fidl::endpoints::create_proxy::<fio::DirectoryMarker>().0;
        let (_, open_packages) = crate::root_dir::new(bootfs, blobfs).await.unwrap();
        let inspector = finspect::Inspector::default();
        let resolver = Resolver::new(
            package_index,
            context_authenticator::ContextAuthenticator::new(),
            open_packages,
            crate::executability::Decider::new(
                system_image::ExecutabilityRestrictions::Enforce,
                base_index,
            ),
            vfs::execution_scope::ExecutionScope::new(),
            inspector.root().create_child("resolver"),
        );

        let pinned_url: AbsolutePackageUrl =
            format!("fuchsia-pkg://fuchsia.com/upgradable?hash={}", Hash::from([0u8; 32]))
                .parse()
                .unwrap();
        assert_matches!(resolver.resolve(&pinned_url).await, Err(Error::PinnedUrl));
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn resolve_returns_package_not_found_when_disabled() {
        let (blobfs, _, _, _) = blobfs::Client::new_test();
        let base_index = Arc::new(crate::BaseIndex::new_test_only(HashSet::new(), []));
        let package_index = Arc::new(PackageIndex::new(blobfs.clone(), None));
        let bootfs = fidl::endpoints::create_proxy::<fio::DirectoryMarker>().0;
        let (_, open_packages) = crate::root_dir::new(bootfs, blobfs).await.unwrap();
        let inspector = finspect::Inspector::default();
        let resolver = Resolver::new(
            package_index,
            context_authenticator::ContextAuthenticator::new(),
            open_packages,
            crate::executability::Decider::new(
                system_image::ExecutabilityRestrictions::Enforce,
                base_index,
            ),
            vfs::execution_scope::ExecutionScope::new(),
            inspector.root().create_child("resolver"),
        );

        let url: AbsolutePackageUrl = "fuchsia-pkg://fuchsia.com/upgradable".parse().unwrap();
        assert_matches!(resolver.resolve(&url).await, Err(Error::PackageNotFound));
    }
}
