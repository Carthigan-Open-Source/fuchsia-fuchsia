// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Capability-split views over `pkg-cache`'s two-tier blob storage:
//!
//! * [`CurrentBootBlobs`] reads and checks readability across `bootfs ∪ blobfs` (preferring
//!   `bootfs`). Blobs in `bootfs` are immutable, verified at boot, and valid only for the current
//!   boot.
//! * [`PersistentBlobWriter`] performs write-necessity checks (`NeedsOverwrite`), writes, and
//!   syncs strictly against persistent `blobfs`, because blobs written during OTA or resolution
//!   must persist across reboots (when `bootfs` may change) and may require format overwrites.
//! * [`PersistentBlobReclaimer`] enumerates and deletes blobs strictly in mutable `blobfs` for
//!   garbage collection.

use anyhow::Context as _;
use fidl::endpoints::ClientEnd;
use fidl_fuchsia_fxfs as ffxfs;
use fidl_fuchsia_io as fio;
use fuchsia_hash::Hash;
use futures::{StreamExt as _, future, stream};
use std::collections::HashSet;
use std::sync::Arc;

/// Maximum number of concurrent `BlobCreator.NeedsOverwrite` calls issued when filtering candidate
/// blobs against blobfs. Emulator testing showed both c++blobfs and fxblob see diminishing returns
/// after ~3 concurrent checks, and querying per blob avoids using `ReadDirents` as a pre-filter
/// (which is slower than tens of individual checks).
const BLOB_PRESENCE_CHECK_CONCURRENCY: usize = 10;

/// Returns the subset of `candidates` for which `keep` resolves to `true`, bounding concurrent
/// blobfs RPCs to [`BLOB_PRESENCE_CHECK_CONCURRENCY`].
async fn filter_blobs<F: Future<Output = bool>>(
    candidates: impl IntoIterator<Item = Hash>,
    keep: impl Fn(Hash) -> F,
) -> HashSet<Hash> {
    stream::iter(candidates)
        .map(|blob| {
            let keep = keep(blob);
            async move { if keep.await { Some(blob) } else { None } }
        })
        .buffer_unordered(BLOB_PRESENCE_CHECK_CONCURRENCY)
        .filter_map(future::ready)
        .collect()
        .await
}

/// The capability-split storage handles produced from `(bootfs, blobfs)`.
#[derive(Debug)]
pub(crate) struct BlobStorage {
    pub(crate) current_boot_blobs: CurrentBootBlobs,
    pub(crate) persistent_writer: PersistentBlobWriter,
    pub(crate) persistent_reclaimer: PersistentBlobReclaimer,
}

impl BlobStorage {
    /// Decomposes `bootfs` and `blobfs` into capability-scoped handles.
    ///
    /// Consuming `blobfs` here ensures other modules in `pkg-cache` can only access the tier and
    /// operations appropriate for their role.
    pub(crate) async fn new(
        bootfs: fio::DirectoryProxy,
        blobfs: blobfs::Client,
    ) -> anyhow::Result<Self> {
        let current_boot_blobs = CurrentBootBlobs::new(bootfs, blobfs.clone()).await?;
        let persistent_writer = PersistentBlobWriter(blobfs.clone());
        let persistent_reclaimer = PersistentBlobReclaimer(blobfs);
        Ok(Self { current_boot_blobs, persistent_writer, persistent_reclaimer })
    }
}

/// Read-only view of all blobs available during the current boot (`bootfs ∪ blobfs`).
///
/// Prefers `bootfs` over `blobfs` when reading or opening blobs, which deduplicates VMOs backed by
/// files present in both (such as `ld.so`) and allows assembly to omit blobs already in `bootfs`
/// from `blobfs`.
///
/// Falls back to `blobfs` if listing `bootfs` fails, allowing `pkg-cache` to treat the
/// `bootfs-blobs` capability as optional.
#[derive(Clone, Debug)]
pub(crate) struct CurrentBootBlobs(
    // Cloning needs to be cheap because it is cloned each time a `RootDir` is created.
    Arc<CurrentBootBlobsInner>,
);

#[derive(Debug)]
struct CurrentBootBlobsInner {
    bootfs: fio::DirectoryProxy,
    bootfs_contents: HashSet<Hash>,
    blobfs: blobfs::Client,
}

impl CurrentBootBlobs {
    async fn new(bootfs: fio::DirectoryProxy, blobfs: blobfs::Client) -> anyhow::Result<Self> {
        let bootfs_contents = match fuchsia_fs::directory::readdir(&bootfs).await {
            Ok(entries) => entries
                .into_iter()
                .filter_map(|entry| {
                    if matches!(entry.kind, fuchsia_fs::directory::DirentKind::File) {
                        Some(entry.name)
                    } else {
                        None
                    }
                })
                .map(|name| name.parse::<Hash>().context("invalid blob name in bootfs"))
                .collect::<Result<_, _>>()?,
            Err(e) => {
                log::warn!(
                    "error reading bootfs blobs directory, will treat as if empty {:#}",
                    anyhow::anyhow!(e)
                );
                HashSet::new()
            }
        };
        Ok(Self(Arc::new(CurrentBootBlobsInner { bootfs, bootfs_contents, blobfs })))
    }

    async fn is_readable_in_blobfs(&self, blob: &Hash) -> bool {
        match self.0.blobfs.blob_status(blob).await {
            // A blob needing format overwrite is still present and readable in this boot.
            Ok(blobfs::BlobStatus::UpToDate | blobfs::BlobStatus::NeedsOverwrite) => true,
            Ok(blobfs::BlobStatus::Absent) => false,
            Err(e) => {
                log::warn!(
                    blob:%;
                    "error checking blob readability in blobfs: {:#}",
                    anyhow::anyhow!(e)
                );
                false
            }
        }
    }

    /// Returns the subset of `candidates` that cannot be read in the current boot (present in
    /// neither `bootfs` nor `blobfs`).
    pub(crate) async fn filter_unreadable(
        &self,
        candidates: impl IntoIterator<Item = Hash>,
    ) -> HashSet<Hash> {
        let not_in_bootfs =
            candidates.into_iter().filter(|blob| !self.0.bootfs_contents.contains(blob));
        filter_blobs(not_in_bootfs, |blob| async move { !self.is_readable_in_blobfs(&blob).await })
            .await
    }

    /// Creates a `CurrentBootBlobs` backed by `blobfs` with an empty `bootfs`.
    #[cfg(test)]
    pub(crate) fn new_test(blobfs: blobfs::Client) -> Self {
        let (bootfs, _stream) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        Self(Arc::new(CurrentBootBlobsInner { bootfs, bootfs_contents: HashSet::new(), blobfs }))
    }

    /// Creates a `CurrentBootBlobs` backed by the supplied `bootfs` directory and `blobfs`.
    #[cfg(test)]
    pub(crate) async fn new_test_with_bootfs(
        bootfs: fio::DirectoryProxy,
        blobfs: blobfs::Client,
    ) -> Self {
        Self::new(bootfs, blobfs).await.unwrap()
    }
}

impl package_directory::NonMetaStorage for CurrentBootBlobs {
    fn open(
        &self,
        blob: &Hash,
        flags: fio::Flags,
        scope: package_directory::ExecutionScope,
        object_request: vfs::ObjectRequestRef<'_>,
    ) -> Result<(), zx::Status> {
        if self.0.bootfs_contents.contains(blob) {
            self.0
                .bootfs
                .open(
                    &blob.to_string(),
                    flags,
                    &object_request.options(),
                    object_request.take().into_channel(),
                )
                .map_err(|e| {
                    log::warn!("Error calling open on bootfs blobs dir for blob {blob}: {e:?}");
                    zx::Status::INTERNAL
                })
        } else {
            package_directory::NonMetaStorage::open(
                &self.0.blobfs,
                blob,
                flags,
                scope,
                object_request,
            )
        }
    }

    async fn get_blob_vmo(
        &self,
        hash: &Hash,
    ) -> Result<zx::Vmo, package_directory::NonMetaStorageError> {
        if self.0.bootfs_contents.contains(hash) {
            package_directory::NonMetaStorage::get_blob_vmo(&self.0.bootfs, hash).await
        } else {
            package_directory::NonMetaStorage::get_blob_vmo(&self.0.blobfs, hash).await
        }
    }

    async fn read_blob(
        &self,
        hash: &Hash,
    ) -> Result<Vec<u8>, package_directory::NonMetaStorageError> {
        if self.0.bootfs_contents.contains(hash) {
            package_directory::NonMetaStorage::read_blob(&self.0.bootfs, hash).await
        } else {
            package_directory::NonMetaStorage::read_blob(&self.0.blobfs, hash).await
        }
    }
}

/// Write-side view of persistent `blobfs` storage.
///
/// Intentionally ignores `bootfs` and does not expose blob reading: callers use this to decide
/// whether a blob must be persisted (or overwritten) in `blobfs` during resolution or OTA, to
/// write blobs, and to sync writes.
#[derive(Clone, Debug)]
pub(crate) struct PersistentBlobWriter(blobfs::Client);

impl PersistentBlobWriter {
    /// Looks up the status of `blob` in persistent `blobfs` via `BlobCreator.NeedsOverwrite`.
    pub(crate) async fn blob_status(
        &self,
        blob: &Hash,
    ) -> Result<blobfs::BlobStatus, blobfs::BlobfsError> {
        self.0.blob_status(blob).await
    }

    /// Returns whether persistent `blobfs` has `blob` and considers it up to date (i.e. does not
    /// need to be written or overwritten).
    pub(crate) async fn is_up_to_date(&self, blob: &Hash) -> bool {
        self.0.blob_present_and_up_to_date(blob).await
    }

    /// Returns the subset of `candidates` that are absent from persistent `blobfs` or need to be
    /// overwritten.
    pub(crate) async fn filter_needing_write(
        &self,
        candidates: impl IntoIterator<Item = Hash>,
    ) -> HashSet<Hash> {
        filter_blobs(candidates, |blob| async move { !self.is_up_to_date(&blob).await }).await
    }

    /// Opens `blob` for writing in persistent `blobfs`.
    pub(crate) async fn open_for_write(
        &self,
        blob: &Hash,
        allow_existing: bool,
    ) -> Result<ClientEnd<ffxfs::BlobWriterMarker>, blobfs::CreateError> {
        self.0.open_blob_for_write(blob, allow_existing).await
    }

    /// Syncs persistent `blobfs`.
    pub(crate) async fn sync(&self) -> Result<(), blobfs::BlobfsError> {
        self.0.sync().await
    }

    #[cfg(test)]
    pub(crate) fn new_test(blobfs: blobfs::Client) -> Self {
        Self(blobfs)
    }
}

/// Deletion-side view of persistent `blobfs` storage for garbage collection.
#[derive(Clone, Debug)]
pub(crate) struct PersistentBlobReclaimer(blobfs::Client);

impl PersistentBlobReclaimer {
    /// Lists all blobs currently stored in persistent `blobfs`.
    pub(crate) async fn list_known_blobs(&self) -> Result<HashSet<Hash>, blobfs::BlobfsError> {
        self.0.list_known_blobs().await
    }

    /// Deletes `blob` from persistent `blobfs` and evicts it from the blob reader cache.
    pub(crate) async fn delete_blob(&self, blob: &Hash) -> Result<(), blobfs::BlobfsError> {
        self.0.delete_blob(blob).await
    }

    #[cfg(test)]
    pub(crate) fn new_test(blobfs: blobfs::Client) -> Self {
        Self(blobfs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use package_directory::NonMetaStorage as _;
    use vfs::directory::helper::DirectlyMutable as _;
    use vfs::execution_scope::ExecutionScope;

    #[fuchsia::test]
    async fn current_boot_blobs_treats_erroring_bootfs_as_empty() {
        let bootfs = fidl::endpoints::create_proxy::<fio::DirectoryMarker>().0;
        let current_boot_blobs =
            CurrentBootBlobs::new(bootfs, blobfs::Client::new_test().0).await.unwrap();
        assert_eq!(current_boot_blobs.0.bootfs_contents, HashSet::new());
    }

    #[fuchsia::test]
    async fn filter_unreadable_checks_bootfs_and_treats_needs_overwrite_as_readable() {
        let bootfs_only = Hash::from([1; 32]);
        let blobfs_up_to_date = Hash::from([2; 32]);
        let blobfs_needs_overwrite = Hash::from([3; 32]);
        let absent = Hash::from([4; 32]);
        let blobfs_error = Hash::from([5; 32]);

        let bootfs_dir = vfs::directory::immutable::simple();
        bootfs_dir
            .add_entry(bootfs_only.to_string(), vfs::file::read_only(b"bootfs-contents"))
            .unwrap();
        let bootfs_proxy = vfs::directory::serve_read_only(bootfs_dir, ExecutionScope::new());

        let (blobfs_client, mut mock) = blobfs::Client::new_mock();
        let storage = BlobStorage::new(bootfs_proxy, blobfs_client).await.unwrap();

        let (unreadable, ()) = futures::join!(
            storage.current_boot_blobs.filter_unreadable([
                bootfs_only,
                blobfs_up_to_date,
                blobfs_needs_overwrite,
                absent,
                blobfs_error,
            ]),
            // `bootfs_only` must not query blobfs at all.
            mock.expect_needs_overwrite_checks([
                (blobfs_up_to_date, Ok(false)),
                (blobfs_needs_overwrite, Ok(true)),
                (absent, Err(zx::Status::NOT_FOUND)),
                (blobfs_error, Err(zx::Status::IO)),
            ])
        );

        assert_eq!(unreadable, HashSet::from([absent, blobfs_error]));
    }

    #[fuchsia::test]
    async fn persistent_writer_ignores_bootfs_and_requires_overwrite() {
        let bootfs_only = Hash::from([1; 32]);
        let blobfs_up_to_date = Hash::from([2; 32]);
        let blobfs_needs_overwrite = Hash::from([3; 32]);

        let bootfs_dir = vfs::directory::immutable::simple();
        bootfs_dir
            .add_entry(bootfs_only.to_string(), vfs::file::read_only(b"bootfs-contents"))
            .unwrap();
        let bootfs_proxy = vfs::directory::serve_read_only(bootfs_dir, ExecutionScope::new());

        let (blobfs_client, mut mock) = blobfs::Client::new_mock();
        let storage = BlobStorage::new(bootfs_proxy, blobfs_client).await.unwrap();

        let (needing_write, ()) = futures::join!(
            storage.persistent_writer.filter_needing_write([
                bootfs_only,
                blobfs_up_to_date,
                blobfs_needs_overwrite,
            ]),
            mock.expect_needs_overwrite_checks([
                (bootfs_only, Err(zx::Status::NOT_FOUND)),
                (blobfs_up_to_date, Ok(false)),
                (blobfs_needs_overwrite, Ok(true)),
            ])
        );

        assert_eq!(needing_write, HashSet::from([bootfs_only, blobfs_needs_overwrite]));
    }

    #[fuchsia::test]
    async fn current_boot_blobs_reads_from_bootfs_then_blobfs() {
        let bootfs_only = Hash::from([1; 32]);
        let in_both = Hash::from([2; 32]);
        let blobfs_only = Hash::from([3; 32]);

        let bootfs_dir = vfs::directory::immutable::simple();
        bootfs_dir
            .add_entry(bootfs_only.to_string(), vfs::file::read_only(b"from-bootfs-only"))
            .unwrap();
        bootfs_dir
            .add_entry(in_both.to_string(), vfs::file::read_only(b"from-bootfs-preferred"))
            .unwrap();
        let bootfs_proxy = vfs::directory::serve_read_only(bootfs_dir, ExecutionScope::new());

        let (blobfs_fake, blobfs_client) = fuchsia_pkg_testing::blobfs::Fake::new();
        blobfs_fake.add_blob(in_both, b"from-blobfs-shadowed");
        blobfs_fake.add_blob(blobfs_only, b"from-blobfs-only");

        let current_boot_blobs =
            CurrentBootBlobs::new_test_with_bootfs(bootfs_proxy, blobfs_client).await;

        assert_eq!(current_boot_blobs.read_blob(&bootfs_only).await.unwrap(), b"from-bootfs-only");
        assert_eq!(current_boot_blobs.read_blob(&in_both).await.unwrap(), b"from-bootfs-preferred");
        assert_eq!(current_boot_blobs.read_blob(&blobfs_only).await.unwrap(), b"from-blobfs-only");

        let vmo = current_boot_blobs.get_blob_vmo(&bootfs_only).await.unwrap();
        let size = vmo.get_content_size().unwrap();
        assert_eq!(vmo.read_to_vec::<u8>(0, size).unwrap(), b"from-bootfs-only");
    }
}
