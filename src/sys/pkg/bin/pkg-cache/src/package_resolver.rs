// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The package resolution that pkg-cache's package resolvers have in common.
//!
//! Each resolver implements [`PackageResolver`] with what is specific to it. This module
//! implements the rest once: the `fuchsia.pkg/PackageResolver` protocol, URL parsing, resolution
//! contexts, serving the directories of resolved packages, and inspect/tracing for resolves.

use anyhow::{Context as _, anyhow};
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_component_resolution as fcomponent_resolution;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_pkg as fpkg;
use fuchsia_hash::Hash;
use fuchsia_inspect as finspect;
use fuchsia_sync::Mutex;
use fuchsia_trace as ftrace;
use fuchsia_url::RelativePackageUrl;
use fuchsia_url::fuchsia_pkg::{AbsolutePackageUrl, PackageUrl};
use futures::stream::TryStreamExt as _;
use log::{error, warn};
use std::borrow::Cow;
use std::ffi::CStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const INSPECT_RECENT_RESOLVE_COUNT: usize = 50;

/// What differs between pkg-cache's package resolvers.
///
/// [`serve_request_stream`], [`resolve_and_serve`] and [`resolve_with_context_and_serve`]
/// implement the rest of package resolution on top of this trait.
pub(crate) trait PackageResolver: Send + Sync + 'static {
    /// The suffix of the resolver's `fuchsia.pkg.PackageResolver-*` capability, e.g. "base". Used
    /// in logs.
    const NAME: &'static str;

    /// Why [`Self::resolve`] or [`Self::get_hash`] failed.
    type Error: ToFidlError<fpkg::ResolveError> + std::error::Error + Send + Sync + 'static;

    /// The type of the directories of resolved packages: [`crate::CachedRootDir`] if open package
    /// tracking protects resolved packages from garbage collection, [`crate::RootDir`] if it does
    /// not.
    type Dir: PackageDir;

    /// Resolves `url` to the directory of a package whose blobs are all present.
    async fn resolve(&self, url: &AbsolutePackageUrl) -> Result<Arc<Self::Dir>, Self::Error>;

    /// Resolves the subpackage `url` of the package with hash `superpackage`. `superpackage` comes
    /// from a resolution context that was created with [`Self::authenticator`].
    async fn resolve_subpackage(
        &self,
        superpackage: Hash,
        url: &RelativePackageUrl,
    ) -> Result<Arc<Self::Dir>, SubpackageError>;

    /// Returns the hash that `url` resolves to, without opening the package.
    ///
    /// The default implementation returns `None`, which is for resolvers that do not support
    /// `fuchsia.pkg/PackageResolver.GetHash`.
    async fn get_hash(&self, _url: &AbsolutePackageUrl) -> Option<Result<Hash, Self::Error>> {
        None
    }

    /// The rights that the directory of `package` is served with.
    fn flags(&self, package: &Hash) -> fio::Flags;

    /// Creates and authenticates the resolution contexts of resolved packages.
    fn authenticator(&self) -> &context_authenticator::ContextAuthenticator;

    /// The scope that the directories of resolved packages are served on.
    fn scope(&self) -> &package_directory::ExecutionScope;
}

/// The directory of a resolved package: [`crate::RootDir`] or [`crate::CachedRootDir`].
pub(crate) trait PackageDir: vfs::directory::entry_container::Directory {
    fn as_root_dir(&self) -> &crate::RootDir;
}

impl PackageDir for crate::RootDir {
    fn as_root_dir(&self) -> &crate::RootDir {
        self
    }
}

impl PackageDir for crate::CachedRootDir {
    fn as_root_dir(&self) -> &crate::RootDir {
        self
    }
}

/// Converts an error to the FIDL error `T` that it is reported as.
///
/// This is `for<'a> &'a Self: Into<T>` in a form that can bound an associated type, like
/// [`PackageResolver::Error`], without every user of the associated type repeating the bound.
pub(crate) trait ToFidlError<T> {
    fn to_fidl_error(&self) -> T;
}

impl<E, T> ToFidlError<T> for E
where
    for<'a> &'a E: Into<T>,
{
    fn to_fidl_error(&self) -> T {
        self.into()
    }
}

/// Serves `fuchsia.pkg/PackageResolver` with `resolver`.
pub(crate) async fn serve_request_stream<R: PackageResolver>(
    stream: fpkg::PackageResolverRequestStream,
    resolver: Arc<R>,
) -> anyhow::Result<()> {
    stream
        .map_err(anyhow::Error::new)
        .try_for_each_concurrent(None, |request| async {
            match request {
                fpkg::PackageResolverRequest::Resolve { package_url, dir, responder } => {
                    let result = resolve_unparsed_and_serve(resolver.as_ref(), &package_url, dir)
                        .await
                        .map_err(|error| log_error::<R>("resolve", &package_url, error));
                    responder.send(result.as_ref().map_err(|error| *error)).with_context(|| {
                        format!("sending fuchsia.pkg/PackageResolver-{}.Resolve response", R::NAME)
                    })
                }
                fpkg::PackageResolverRequest::ResolveWithContext {
                    package_url,
                    context,
                    dir,
                    responder,
                } => {
                    let result = resolve_with_context_unparsed_and_serve(
                        resolver.as_ref(),
                        &package_url,
                        context,
                        dir,
                    )
                    .await
                    .map_err(|error| log_error::<R>("resolve with context", &package_url, error));
                    responder.send(result.as_ref().map_err(|error| *error)).with_context(|| {
                        format!(
                            "sending fuchsia.pkg/PackageResolver-{}.ResolveWithContext response",
                            R::NAME
                        )
                    })
                }
                fpkg::PackageResolverRequest::GetHash { package_url, responder } => {
                    let result = get_hash_unparsed(resolver.as_ref(), &package_url).await;
                    responder
                        .send(result.as_ref().map_err(|status| status.into_raw()))
                        .with_context(|| {
                            format!(
                                "sending fuchsia.pkg/PackageResolver-{}.GetHash response",
                                R::NAME
                            )
                        })
                }
            }
        })
        .await
}

async fn resolve_unparsed_and_serve<R: PackageResolver>(
    resolver: &R,
    url: &str,
    dir: ServerEnd<fio::DirectoryMarker>,
) -> Result<fpkg::ResolutionContext, Error<R::Error>> {
    let (context, _) =
        resolve_and_serve(resolver, &url.parse().map_err(Error::InvalidUrl)?, dir).await?;
    Ok(context)
}

async fn resolve_with_context_unparsed_and_serve<R: PackageResolver>(
    resolver: &R,
    url: &str,
    context: fpkg::ResolutionContext,
    dir: ServerEnd<fio::DirectoryMarker>,
) -> Result<fpkg::ResolutionContext, Error<R::Error>> {
    let (context, _) = resolve_with_context_and_serve(
        resolver,
        &PackageUrl::parse(url).map_err(Error::InvalidUrl)?,
        context,
        dir,
    )
    .await?;
    Ok(context)
}

async fn get_hash_unparsed<R: PackageResolver>(
    resolver: &R,
    url: &fpkg::PackageUrl,
) -> Result<fpkg::BlobId, zx::Status> {
    let result = match url.url.parse() {
        Ok(parsed) => resolver.get_hash(&parsed).await.transpose().map_err(Error::Resolve),
        Err(error) => Err(Error::InvalidUrl(error)),
    };
    match result {
        Ok(Some(hash)) => Ok(fpkg::BlobId { merkle_root: hash.into() }),
        Ok(None) => {
            error!(
                "unsupported fuchsia.pkg/PackageResolver-{}.GetHash called with {url:?}",
                R::NAME
            );
            Err(zx::Status::NOT_SUPPORTED)
        }
        Err(error) => Err(resolve_error_to_status(log_error::<R>("get hash", &url.url, error))),
    }
}

/// Logs that `R` failed to `action` the package at `url` and returns the error to reply with.
fn log_error<R: PackageResolver>(
    action: &str,
    url: &str,
    error: Error<R::Error>,
) -> fpkg::ResolveError {
    let fidl_error = (&error).into();
    error!("{} resolver failed to {action} {url}: {:#}", R::NAME, anyhow!(error));
    fidl_error
}

fn resolve_error_to_status(error: fpkg::ResolveError) -> zx::Status {
    match error {
        fpkg::ResolveError::Internal => zx::Status::INTERNAL,
        fpkg::ResolveError::AccessDenied => zx::Status::ACCESS_DENIED,
        fpkg::ResolveError::Io => zx::Status::IO,
        fpkg::ResolveError::BlobNotFound => zx::Status::INTERNAL,
        fpkg::ResolveError::PackageNotFound => zx::Status::NOT_FOUND,
        fpkg::ResolveError::RepoNotFound => zx::Status::NOT_FOUND,
        fpkg::ResolveError::NoSpace => zx::Status::NO_SPACE,
        fpkg::ResolveError::UnavailableBlob => zx::Status::UNAVAILABLE,
        fpkg::ResolveError::UnavailableRepoMetadata => zx::Status::UNAVAILABLE,
        fpkg::ResolveError::InvalidUrl => zx::Status::INVALID_ARGS,
        fpkg::ResolveError::InvalidContext => zx::Status::INVALID_ARGS,
    }
}

/// Tracks active and recent package resolves in inspect and records a trace duration for each
/// resolve.
#[derive(Debug)]
pub(crate) struct Inspect {
    active: finspect::Node,
    recent: Mutex<fuchsia_inspect_contrib::nodes::BoundedListNode>,
    request_count: AtomicU64,
    trace_name: &'static CStr,
    _node: finspect::Node,
}

impl Inspect {
    pub(crate) fn new(node: finspect::Node, trace_name: &'static CStr) -> Self {
        Self {
            active: node.create_child("active"),
            recent: Mutex::new(fuchsia_inspect_contrib::nodes::BoundedListNode::new(
                node.create_child("recent"),
                INSPECT_RECENT_RESOLVE_COUNT,
            )),
            request_count: AtomicU64::new(0),
            trace_name,
            _node: node,
        }
    }

    /// Runs `resolve` while recording it under `active` in inspect and inside a trace duration,
    /// then records its result and end timestamp and moves the inspect node to `recent`.
    pub(crate) async fn record_resolve<T, E>(
        &self,
        url: &AbsolutePackageUrl,
        resolve: impl AsyncFnOnce(&finspect::Node, ftrace::Id) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: std::error::Error,
    {
        let node = self
            .active
            .create_child(self.request_count.fetch_add(1, Ordering::Relaxed).to_string());
        node.record_int("start_boot_ns", zx::BootInstant::get().into_nanos());
        let trace_id = ftrace::Id::new();
        let guard = {
            let url = url.to_string();
            node.record_string("url", &url);
            ftrace::async_enter!(
                trace_id,
                c"app",
                self.trace_name,
                "url" => url.as_str(),
                // An async duration cannot have multiple concurrent child async durations so we
                // include the id as metadata to manually determine the relationship.
                "trace_id" => u64::from(trace_id)
            )
        };
        let res = resolve(&node, trace_id).await;
        let result_str = res.as_ref().err().map_or(Cow::Borrowed("success"), |e| {
            format!("error: {}", crate::stringify_error(e)).into()
        });
        if let Some(o) = guard {
            o.end(&[ftrace::ArgValue::of("result", result_str.as_ref())]);
        }
        node.record_string("result", result_str);
        node.record_int("end_boot_ns", zx::BootInstant::get().into_nanos());
        self.move_node_to_recent(node);
        res
    }

    fn move_node_to_recent(&self, node: finspect::Node) {
        let () =
            self.recent.lock().adopt_entry(node).map(|_: &finspect::Node| ()).unwrap_or_else(|e| {
                warn!("failed to move inspect node to recent: {:#}", anyhow!(e))
            });
    }
}

/// Resolves `url` with `resolver` and serves the directory of the package on `dir`.
///
/// Returns the resolution context of the package and its directory.
pub(crate) async fn resolve_and_serve<R: PackageResolver>(
    resolver: &R,
    url: &AbsolutePackageUrl,
    dir: ServerEnd<fio::DirectoryMarker>,
) -> Result<(fpkg::ResolutionContext, Arc<R::Dir>), Error<R::Error>> {
    let root_dir = resolver.resolve(url).await.map_err(Error::Resolve)?;
    Ok(serve(resolver, root_dir, dir))
}

/// Resolves `url` with `resolver` and serves the directory of the package on `dir`.
///
/// An absolute `url` must come with an empty `context`. A relative `url` is resolved as a
/// subpackage of the package that `context` was created for.
///
/// Returns the resolution context of the package and its directory.
pub(crate) async fn resolve_with_context_and_serve<R: PackageResolver>(
    resolver: &R,
    url: &PackageUrl,
    context: fpkg::ResolutionContext,
    dir: ServerEnd<fio::DirectoryMarker>,
) -> Result<(fpkg::ResolutionContext, Arc<R::Dir>), Error<R::Error>> {
    let root_dir = match url {
        PackageUrl::Absolute(url) => {
            if !context.bytes.is_empty() {
                return Err(Error::ContextWithAbsoluteUrl);
            }
            resolver.resolve(url).await.map_err(Error::Resolve)?
        }
        PackageUrl::Relative(url) => {
            let superpackage = resolver
                .authenticator()
                .clone()
                .authenticate(context)
                .map_err(Error::ContextAuthenticator)?;
            resolver.resolve_subpackage(superpackage, url).await.map_err(Error::Subpackage)?
        }
    };
    Ok(serve(resolver, root_dir, dir))
}

fn serve<R: PackageResolver>(
    resolver: &R,
    root_dir: Arc<R::Dir>,
    dir: ServerEnd<fio::DirectoryMarker>,
) -> (fpkg::ResolutionContext, Arc<R::Dir>) {
    let hash = *root_dir.as_root_dir().hash();
    vfs::directory::serve_on(
        Arc::clone(&root_dir),
        resolver.flags(&hash),
        resolver.scope().clone(),
        dir,
    );
    (resolver.authenticator().clone().create(&hash), root_dir)
}

/// Resolves the subpackage `url` of the package with hash `superpackage` for a resolver that uses
/// open package tracking: the superpackage must still be open, and the subpackage is opened in
/// `open_packages`.
pub(crate) async fn resolve_subpackage_with_open_package_tracking(
    open_packages: &crate::RootDirCache,
    superpackage: Hash,
    url: &RelativePackageUrl,
) -> Result<Arc<crate::CachedRootDir>, SubpackageError> {
    let superpackage_dir = open_packages.get(&superpackage).ok_or_else(|| {
        SubpackageError::SuperpackageNotOpen { superpackage, subpackage: url.clone() }
    })?;
    let subpackage = subpackage_hash(&superpackage_dir, url).await?;
    open_packages
        .get_or_insert(subpackage, None)
        .await
        .map_err(|source| SubpackageError::CreatingSubpackageRootDir { source, subpackage })
}

/// Returns the hash of the subpackage `url` of `superpackage`.
pub(crate) async fn subpackage_hash(
    superpackage: &crate::RootDir,
    url: &RelativePackageUrl,
) -> Result<Hash, SubpackageError> {
    superpackage
        .subpackages()
        .await
        .map_err(SubpackageError::ReadingSubpackages)?
        .subpackages()
        .get(url)
        .copied()
        .ok_or_else(|| SubpackageError::SubpackageNotFound {
            subpackage: url.clone(),
            superpackage: *superpackage.hash(),
        })
}

/// Why a package could not be resolved: for a reason that is common to all resolvers, or for the
/// resolver's own reason `E`.
#[derive(thiserror::Error, Debug)]
pub(crate) enum Error<E> {
    #[error("invalid url")]
    InvalidUrl(#[source] fuchsia_url::ParseError),

    #[error("absolute package URLs must have an empty context")]
    ContextWithAbsoluteUrl,

    #[error("authenticating context")]
    ContextAuthenticator(#[source] context_authenticator::ContextAuthenticatorError),

    #[error(transparent)]
    Subpackage(SubpackageError),

    #[error(transparent)]
    Resolve(E),
}

impl<E: ToFidlError<fpkg::ResolveError>> From<&Error<E>> for fpkg::ResolveError {
    fn from(error: &Error<E>) -> Self {
        match error {
            Error::InvalidUrl(_) => Self::InvalidUrl,
            Error::ContextWithAbsoluteUrl | Error::ContextAuthenticator(_) => Self::InvalidContext,
            Error::Subpackage(error) => error.into(),
            Error::Resolve(error) => error.to_fidl_error(),
        }
    }
}

impl<E: ToFidlError<fcomponent_resolution::ResolverError>> From<&Error<E>>
    for fcomponent_resolution::ResolverError
{
    fn from(error: &Error<E>) -> Self {
        match error {
            Error::InvalidUrl(_)
            | Error::ContextWithAbsoluteUrl
            | Error::ContextAuthenticator(_) => Self::InvalidArgs,
            Error::Subpackage(error) => error.into(),
            Error::Resolve(error) => error.to_fidl_error(),
        }
    }
}

/// Why a subpackage could not be resolved.
#[derive(thiserror::Error, Debug)]
pub(crate) enum SubpackageError {
    #[error(
        "package directory for {superpackage} was not open when resolving subpackage {subpackage}"
    )]
    SuperpackageNotOpen { superpackage: Hash, subpackage: RelativePackageUrl },

    #[error("creating superpackage root dir {superpackage}")]
    CreatingSuperpackageRootDir {
        #[source]
        source: package_directory::Error,
        superpackage: Hash,
    },

    #[error("reading subpackage manifest")]
    ReadingSubpackages(#[source] package_directory::SubpackagesError),

    #[error("subpackage {subpackage} of {superpackage} not found")]
    SubpackageNotFound { subpackage: RelativePackageUrl, superpackage: Hash },

    #[error("creating subpackage root dir {subpackage}")]
    CreatingSubpackageRootDir {
        #[source]
        source: package_directory::Error,
        subpackage: Hash,
    },
}

impl From<&SubpackageError> for fpkg::ResolveError {
    fn from(error: &SubpackageError) -> Self {
        match error {
            SubpackageError::SuperpackageNotOpen { .. } => Self::Internal,
            SubpackageError::CreatingSuperpackageRootDir { .. }
            | SubpackageError::ReadingSubpackages(_)
            | SubpackageError::CreatingSubpackageRootDir { .. } => Self::Io,
            SubpackageError::SubpackageNotFound { .. } => Self::PackageNotFound,
        }
    }
}

impl From<&SubpackageError> for fcomponent_resolution::ResolverError {
    fn from(error: &SubpackageError) -> Self {
        match error {
            SubpackageError::SuperpackageNotOpen { .. } => Self::Internal,
            SubpackageError::CreatingSuperpackageRootDir { .. }
            | SubpackageError::ReadingSubpackages(_)
            | SubpackageError::CreatingSubpackageRootDir { .. } => Self::Io,
            SubpackageError::SubpackageNotFound { .. } => Self::PackageNotFound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{UnreachablePackageResolver, add_meta_far_to_blobfs};
    use assert_matches::assert_matches;
    use diagnostics_assertions::{AnyProperty, assert_data_tree};
    use fuchsia_async as fasync;
    use futures::channel::oneshot;
    use std::pin::pin;

    const SUPERPACKAGE: [u8; 32] = [0; 32];
    const SUBPACKAGE: [u8; 32] = [1; 32];
    // The name that `add_meta_far_to_blobfs` gives the first subpackage.
    const SUBPACKAGE_URL: &str = "subpackage-0";

    /// Returns the open packages of a blobfs that has a superpackage with one subpackage, and the
    /// fake that serves the blobfs.
    async fn open_packages_with_subpackage()
    -> (crate::RootDirCache, fuchsia_pkg_testing::blobfs::Fake) {
        let (blobfs_fake, blobfs) = fuchsia_pkg_testing::blobfs::Fake::new();
        add_meta_far_to_blobfs(
            &blobfs_fake,
            SUPERPACKAGE,
            "superpackage",
            [],
            [Hash::from(SUBPACKAGE)],
        );
        add_meta_far_to_blobfs(&blobfs_fake, SUBPACKAGE, "subpackage", [], []);
        let (_, open_packages) = crate::root_dir::new_test(blobfs).await;
        (open_packages, blobfs_fake)
    }

    #[fuchsia::test]
    async fn get_hash_is_not_supported_by_default() {
        let (proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<fpkg::PackageResolverMarker>();

        let (served, hash) = futures::join!(
            serve_request_stream(stream, Arc::new(UnreachablePackageResolver::new())),
            async move {
                proxy
                    .get_hash(&fpkg::PackageUrl { url: "fuchsia-pkg://fuchsia.test/name".into() })
                    .await
                    .unwrap()
            }
        );

        assert_matches!(served, Ok(()));
        assert_eq!(hash, Err(zx::Status::NOT_SUPPORTED.into_raw()));
    }

    #[fuchsia::test]
    async fn absolute_url_with_context_is_rejected() {
        let resolver = UnreachablePackageResolver::new();
        let context = resolver.authenticator().clone().create(&Hash::from(SUPERPACKAGE));

        assert_matches!(
            resolve_with_context_and_serve(
                &resolver,
                &"fuchsia-pkg://fuchsia.test/name".parse().unwrap(),
                context,
                fidl::endpoints::create_endpoints().1,
            )
            .await,
            Err(Error::ContextWithAbsoluteUrl)
        );
    }

    #[derive(thiserror::Error, Debug)]
    #[error("outer")]
    struct OuterError(#[source] InnerError);

    #[derive(thiserror::Error, Debug)]
    #[error("inner")]
    struct InnerError;

    #[fuchsia::test(allow_stalls = false)]
    async fn inspect_records_active_and_recent_success() {
        let inspector = finspect::Inspector::default();
        let inspect = Inspect::new(inspector.root().create_child("resolver"), c"test resolve");
        let url: AbsolutePackageUrl = "fuchsia-pkg://fuchsia.test/name".parse().unwrap();
        let (tx, rx) = oneshot::channel::<()>();

        let mut resolve_fut = pin!(inspect.record_resolve(&url, async |node, _trace_id| {
            node.record_string("hash", "my-hash");
            rx.await.unwrap();
            Ok::<_, InnerError>(42u32)
        }));
        assert!(fasync::TestExecutor::poll_until_stalled(&mut resolve_fut).await.is_pending());

        assert_data_tree!(
            inspector,
            "root": {
                "resolver": {
                    "active": {
                        "0": {
                            "start_boot_ns": AnyProperty,
                            "url": "fuchsia-pkg://fuchsia.test/name",
                            "hash": "my-hash",
                        },
                    },
                    "recent": {},
                },
            }
        );

        tx.send(()).unwrap();
        assert_eq!(resolve_fut.await.unwrap(), 42u32);

        assert_data_tree!(
            inspector,
            "root": {
                "resolver": {
                    "active": {},
                    "recent": {
                        "0": {
                            "start_boot_ns": AnyProperty,
                            "url": "fuchsia-pkg://fuchsia.test/name",
                            "hash": "my-hash",
                            "result": "success",
                            "end_boot_ns": AnyProperty,
                        },
                    },
                },
            }
        );
    }

    #[fuchsia::test]
    async fn inspect_records_error_chain() {
        let inspector = finspect::Inspector::default();
        let inspect = Inspect::new(inspector.root().create_child("resolver"), c"test resolve");
        let url: AbsolutePackageUrl = "fuchsia-pkg://fuchsia.test/name".parse().unwrap();

        let res: Result<(), OuterError> = inspect
            .record_resolve(&url, async |_node, _trace_id| Err(OuterError(InnerError)))
            .await;
        assert_matches!(res, Err(OuterError(InnerError)));

        assert_data_tree!(
            inspector,
            "root": {
                "resolver": {
                    "active": {},
                    "recent": {
                        "0": {
                            "start_boot_ns": AnyProperty,
                            "url": "fuchsia-pkg://fuchsia.test/name",
                            "result": "error: outer: inner",
                            "end_boot_ns": AnyProperty,
                        },
                    },
                },
            }
        );
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn inspect_drops_cancelled_resolve_from_active() {
        let inspector = finspect::Inspector::default();
        let inspect = Inspect::new(inspector.root().create_child("resolver"), c"test resolve");
        let url: AbsolutePackageUrl = "fuchsia-pkg://fuchsia.test/name".parse().unwrap();

        {
            let mut resolve_fut = pin!(inspect.record_resolve(&url, async |_node, _trace_id| {
                futures::future::pending::<Result<(), InnerError>>().await
            }));
            assert!(fasync::TestExecutor::poll_until_stalled(&mut resolve_fut).await.is_pending());
        }

        assert_data_tree!(
            inspector,
            "root": {
                "resolver": {
                    "active": {},
                    "recent": {},
                },
            }
        );
    }

    #[fuchsia::test]
    async fn subpackage_with_open_package_tracking_is_opened() {
        let (open_packages, _blobfs_fake) = open_packages_with_subpackage().await;
        let _superpackage =
            open_packages.get_or_insert(Hash::from(SUPERPACKAGE), None).await.unwrap();

        let subpackage = resolve_subpackage_with_open_package_tracking(
            &open_packages,
            Hash::from(SUPERPACKAGE),
            &SUBPACKAGE_URL.parse().unwrap(),
        )
        .await
        .unwrap();

        assert_eq!(*subpackage.hash(), Hash::from(SUBPACKAGE));
        assert!(Arc::ptr_eq(&subpackage, &open_packages.get(&Hash::from(SUBPACKAGE)).unwrap()));
    }

    #[fuchsia::test]
    async fn subpackage_with_open_package_tracking_requires_open_superpackage() {
        let (open_packages, _blobfs_fake) = open_packages_with_subpackage().await;

        assert_matches!(
            resolve_subpackage_with_open_package_tracking(
                &open_packages,
                Hash::from(SUPERPACKAGE),
                &SUBPACKAGE_URL.parse().unwrap(),
            )
            .await,
            Err(SubpackageError::SuperpackageNotOpen { superpackage, subpackage })
                if superpackage == Hash::from(SUPERPACKAGE)
                    && subpackage.to_string() == SUBPACKAGE_URL
        );
    }

    #[fuchsia::test]
    async fn subpackage_with_open_package_tracking_not_found() {
        let (open_packages, _blobfs_fake) = open_packages_with_subpackage().await;
        let _superpackage =
            open_packages.get_or_insert(Hash::from(SUPERPACKAGE), None).await.unwrap();

        assert_matches!(
            resolve_subpackage_with_open_package_tracking(
                &open_packages,
                Hash::from(SUPERPACKAGE),
                &"not-a-subpackage".parse().unwrap(),
            )
            .await,
            Err(SubpackageError::SubpackageNotFound { subpackage, superpackage })
                if superpackage == Hash::from(SUPERPACKAGE)
                    && subpackage.to_string() == "not-a-subpackage"
        );
    }
}
