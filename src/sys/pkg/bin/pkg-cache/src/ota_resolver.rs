// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::package_resolver::{self, SubpackageError};
use fidl_connector::Connect as _;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_pkg as fpkg;
use fidl_fuchsia_pkg_ext as fpkg_ext;
use fuchsia_hash::Hash;
use fuchsia_inspect as finspect;
use fuchsia_trace as ftrace;
use fuchsia_url::RelativePackageUrl;
use fuchsia_url::fuchsia_pkg::AbsolutePackageUrl;
use std::sync::Arc;

// Packages resolved during OTA never need to be executed.
const FLAGS: fio::Flags = fio::PERM_READABLE;

/// Used only by the system-updater and system-update-checker to resolve packages during OTA, and
/// so:
/// * adds the to-be-resolved package to the retained index before fetching its blobs
/// * to attempt to recover from a partially broken system:
///   * always uses the TUF package authority to resolve the package (e.g. does not short-circuit
///     the package resolve if the pinned URL is found in the base index)
///   * queries `fuchsia.fxfs/BlobCreator.NeedsOverwrite` for every blob (e.g. does not
///     short-circuit the blob write if a blob is readable via `fuchsia.fxfs/BlobReader.GetVmo`)
pub(crate) struct Resolver {
    authority: fidl_connector::ServiceReconnector<fpkg::AuthorityMarker>,
    package_fetcher: crate::package_fetcher::PackageFetcher,
    authenticator: context_authenticator::ContextAuthenticator,
    root_dir_factory: crate::root_dir::RootDirFactory,
    package_index: Arc<crate::index::PackageIndex>,
    scope: package_directory::ExecutionScope,
    inspect: package_resolver::Inspect,
}

impl Resolver {
    pub(crate) fn new(
        authority: fidl_connector::ServiceReconnector<fpkg::AuthorityMarker>,
        package_fetcher: crate::package_fetcher::PackageFetcher,
        authenticator: context_authenticator::ContextAuthenticator,
        root_dir_factory: crate::root_dir::RootDirFactory,
        package_index: Arc<crate::index::PackageIndex>,
        scope: package_directory::ExecutionScope,
        inspect: finspect::Node,
    ) -> Arc<Self> {
        Arc::new(Self {
            authority,
            package_fetcher,
            authenticator,
            root_dir_factory,
            package_index,
            scope,
            inspect: package_resolver::Inspect::new(inspect, c"ota resolve"),
        })
    }

    async fn resolve_impl(
        &self,
        url: &AbsolutePackageUrl,
        inspect: &finspect::Node,
        trace_id: ftrace::Id,
    ) -> Result<Arc<crate::RootDir>, Error> {
        let (fpkg::BlobId { merkle_root }, http_blob_dir) = {
            let _guard = ftrace::async_enter!(trace_id, c"app", c"lookup");
            self.authority
                .connect()
                .map_err(Error::ConnectToAuthority)?
                .lookup(&fpkg::PackageUrl { url: url.as_unpinned().to_string() })
                .await
                .map_err(Error::AuthorityFidl)?
                .map_err(Error::Authority)?
        };
        // TODO(https://fxbug.dev/519687989): Stop allowing pinned URLs to override authorities.
        let pkg_id = url.hash().unwrap_or_else(|| merkle_root.into());
        {
            let _guard = ftrace::async_enter!(trace_id, c"app", c"retain package");
            let () = self.package_index.retain_package(pkg_id).await;
        };
        inspect.record_string("hash", pkg_id.to_string());
        inspect.record_string("blob_source", &http_blob_dir);
        ftrace::async_instant!(trace_id, c"app", c"enqueue fetch");
        self.package_fetcher
            .fetch_retained(
                pkg_id,
                http_blob_dir.parse().map_err(Error::InvalidBlobDirUri)?,
                trace_id,
            )
            .await
            .map_err(Error::PackageFetcher)
    }
}

impl package_resolver::PackageResolver for Resolver {
    const NAME: &'static str = "ota";
    type Error = Error;
    type Dir = crate::RootDir;

    async fn resolve(&self, url: &AbsolutePackageUrl) -> Result<Arc<crate::RootDir>, Error> {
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
    ) -> Result<Arc<crate::RootDir>, SubpackageError> {
        let super_package = self.root_dir_factory.create(superpackage).await.map_err(|source| {
            SubpackageError::CreatingSuperpackageRootDir { source, superpackage }
        })?;
        let subpackage = package_resolver::subpackage_hash(&super_package, url).await?;
        let sub_package =
            self.root_dir_factory.create(subpackage).await.map_err(|source| {
                SubpackageError::CreatingSubpackageRootDir { source, subpackage }
            })?;
        Ok(Arc::new(sub_package))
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
    #[error("connecting to authority")]
    ConnectToAuthority(#[source] anyhow::Error),

    #[error("authority call failed")]
    AuthorityFidl(#[source] fidl::Error),

    #[error("authority lookup failed: {0:?}")]
    Authority(fpkg::AuthorityLookupError),

    #[error("invalid blob dir URI")]
    InvalidBlobDirUri(#[source] http::uri::InvalidUri),

    #[error("forwarding to package fetcher")]
    PackageFetcher(#[source] crate::package_fetcher::Error),
}

impl From<&Error> for fpkg::ResolveError {
    fn from(err: &Error) -> Self {
        use Error::*;
        use fpkg::ResolveError as Err;
        match err {
            ConnectToAuthority(_) => Err::Io,
            AuthorityFidl(_) => Err::Io,
            Authority(e) => fpkg_ext::errors::authority_to_resolve_err(e),
            InvalidBlobDirUri(_) => Err::Internal,
            PackageFetcher(source) => source.into(),
        }
    }
}
