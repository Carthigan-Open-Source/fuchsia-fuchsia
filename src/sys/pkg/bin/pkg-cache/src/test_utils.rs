// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::package_resolver::{PackageResolver, SubpackageError};
use fidl_fuchsia_component_resolution as fcomponent_resolution;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_pkg as fpkg;
use fuchsia_hash::Hash;
use fuchsia_pkg::{MetaContents, MetaPackage, MetaSubpackages};
use fuchsia_url::RelativePackageUrl;
use fuchsia_url::fuchsia_pkg::AbsolutePackageUrl;
use std::collections::BTreeMap;
use std::convert::TryInto as _;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;

pub fn add_meta_far_to_blobfs(
    blobfs: &fuchsia_pkg_testing::blobfs::Fake,
    hash: impl Into<Hash>,
    package_name: impl Into<String>,
    needed_blobs: impl IntoIterator<Item = Hash>,
    subpackages: impl IntoIterator<Item = Hash>,
) {
    let meta_far = get_meta_far(package_name, needed_blobs, subpackages);
    blobfs.add_blob(hash.into(), meta_far);
}

pub fn get_meta_far(
    package_name: impl Into<String>,
    needed_blobs: impl IntoIterator<Item = Hash>,
    subpackages: impl IntoIterator<Item = Hash>,
) -> Vec<u8> {
    let meta_subpackages =
        MetaSubpackages::from_iter(subpackages.into_iter().enumerate().map(|(i, hash)| {
            (fuchsia_url::RelativePackageUrl::parse(&format!("subpackage-{i}")).unwrap(), hash)
        }));
    let mut meta_subpackages_bytes = Vec::new();
    meta_subpackages.serialize(&mut meta_subpackages_bytes).unwrap();

    get_meta_far_with_subpackages_bytes(package_name, needed_blobs, meta_subpackages_bytes)
}

/// Like `get_meta_far`, but uses `subpackages_bytes` as the contents of the subpackages manifest
/// as-is, e.g. to create a meta.far with an invalid subpackages manifest.
pub fn get_meta_far_with_subpackages_bytes(
    package_name: impl Into<String>,
    needed_blobs: impl IntoIterator<Item = Hash>,
    subpackages_bytes: impl AsRef<[u8]>,
) -> Vec<u8> {
    let meta_contents = MetaContents::from_map(
        needed_blobs
            .into_iter()
            .enumerate()
            .map(|(i, hash)| (format!("{i}-{hash}"), hash))
            .collect(),
    )
    .unwrap();
    let mut meta_contents_bytes = Vec::new();
    meta_contents.serialize(&mut meta_contents_bytes).unwrap();

    let meta_package =
        MetaPackage::from_name_and_variant_zero(package_name.into().try_into().unwrap());
    let mut meta_package_bytes = Vec::new();
    meta_package.serialize(&mut meta_package_bytes).unwrap();

    let mut path_content_map: BTreeMap<&str, (u64, Box<dyn io::Read + '_>)> = BTreeMap::new();
    for (path, content) in [
        (MetaContents::PATH, meta_contents_bytes.as_slice()),
        (MetaPackage::PATH, meta_package_bytes.as_slice()),
        (MetaSubpackages::PATH, subpackages_bytes.as_ref()),
    ] {
        path_content_map.insert(path, (content.len() as u64, Box::new(content)));
    }
    let mut meta_far = Vec::new();
    fuchsia_archive::write(&mut meta_far, path_content_map).unwrap();
    meta_far
}

pub fn blob_to_vmo(contents: &[u8]) -> zx::Vmo {
    let vmo = zx::Vmo::create(contents.len() as u64).unwrap();
    vmo.write(contents, 0).unwrap();
    vmo
}

pub fn respond_get_vmo(responder: fidl_fuchsia_fxfs::BlobReaderGetVmoResponder, contents: &[u8]) {
    responder.send(Ok(blob_to_vmo(contents))).unwrap();
}

pub async fn next_get_vmo_async(
    blob_reader_stream: &mut fidl_fuchsia_fxfs::BlobReaderRequestStream,
) -> (Hash, fidl_fuchsia_fxfs::BlobReaderGetVmoResponder) {
    match futures::StreamExt::next(blob_reader_stream).await {
        Some(Ok(fidl_fuchsia_fxfs::BlobReaderRequest::GetVmo { blob_hash, responder })) => {
            (Hash::from(blob_hash), responder)
        }
        other => panic!("unexpected blob reader request: {other:?}"),
    }
}

pub async fn expect_get_vmo_async(
    blob_reader_stream: &mut fidl_fuchsia_fxfs::BlobReaderRequestStream,
    expected_hash: Hash,
) -> fidl_fuchsia_fxfs::BlobReaderGetVmoResponder {
    let (blob_hash, responder) = next_get_vmo_async(blob_reader_stream).await;
    assert_eq!(blob_hash, expected_hash);
    responder
}

pub fn expect_get_vmo(
    executor: &mut fuchsia_async::TestExecutor,
    blob_reader_stream: &mut fidl_fuchsia_fxfs::BlobReaderRequestStream,
    expected_hash: Hash,
) -> fidl_fuchsia_fxfs::BlobReaderGetVmoResponder {
    match executor
        .run_until_stalled(&mut pin!(expect_get_vmo_async(blob_reader_stream, expected_hash)))
    {
        Poll::Ready(responder) => responder,
        Poll::Pending => panic!("BlobReaderRequest::GetVmo stalled"),
    }
}

pub fn next_get_vmo(
    executor: &mut fuchsia_async::TestExecutor,
    blob_reader_stream: &mut fidl_fuchsia_fxfs::BlobReaderRequestStream,
) -> (Hash, fidl_fuchsia_fxfs::BlobReaderGetVmoResponder) {
    match executor.run_until_stalled(&mut pin!(next_get_vmo_async(blob_reader_stream))) {
        Poll::Ready(res) => res,
        Poll::Pending => panic!("BlobReaderRequest::GetVmo stalled"),
    }
}

/// A package resolver that panics if it is asked to resolve or serve a package, for testing what
/// is rejected before a resolver is reached.
pub struct UnreachablePackageResolver {
    authenticator: context_authenticator::ContextAuthenticator,
    scope: package_directory::ExecutionScope,
}

impl UnreachablePackageResolver {
    pub fn new() -> Self {
        Self {
            authenticator: context_authenticator::ContextAuthenticator::new(),
            scope: package_directory::ExecutionScope::new(),
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum UnreachablePackageResolverError {}

impl From<&UnreachablePackageResolverError> for fpkg::ResolveError {
    fn from(error: &UnreachablePackageResolverError) -> Self {
        match *error {}
    }
}

impl From<&UnreachablePackageResolverError> for fcomponent_resolution::ResolverError {
    fn from(error: &UnreachablePackageResolverError) -> Self {
        match *error {}
    }
}

impl PackageResolver for UnreachablePackageResolver {
    const NAME: &'static str = "unreachable";
    type Error = UnreachablePackageResolverError;
    type Dir = crate::CachedRootDir;

    async fn resolve(
        &self,
        url: &AbsolutePackageUrl,
    ) -> Result<Arc<crate::CachedRootDir>, UnreachablePackageResolverError> {
        panic!("unexpected resolve of {url}");
    }

    async fn resolve_subpackage(
        &self,
        superpackage: Hash,
        url: &RelativePackageUrl,
    ) -> Result<Arc<crate::CachedRootDir>, SubpackageError> {
        panic!("unexpected resolve of subpackage {url} of {superpackage}");
    }

    fn flags(&self, package: &Hash) -> fio::Flags {
        panic!("unexpected serving of {package}");
    }

    fn authenticator(&self) -> &context_authenticator::ContextAuthenticator {
        &self.authenticator
    }

    fn scope(&self) -> &package_directory::ExecutionScope {
        &self.scope
    }
}
