// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Exposes an Fxfs volume in-process through the [`SyncIo`] and [`SyncIoDirectory`] traits.
//!
//! `SyncIo` methods may be called from threads that don't run a `fuchsia_async` executor, so they
//! drive Fxfs futures inline with `futures::executor::block_on`. Code reachable from `SyncIo`
//! therefore must not rely on an implicit executor (`fasync::Task::spawn`, `EHandle::local()`,
//! timers, ...).

// Needed for tests calling `VolumesDirectory::mount_remote_volume` under optimization.
#![recursion_limit = "256"]

use anyhow::{Error, anyhow};
use async_trait::async_trait;
use fidl::endpoints::ClientEnd;
use fidl_fuchsia_fxfs as ffxfs;
use fidl_fuchsia_io as fio;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{self, Filesystem, SyncOptions, TruncateGuard};
use fxfs::lsm_tree::LSMTree;
use fxfs::lsm_tree::persistent_layer::SyncPersistentLayer;
use fxfs::lsm_tree::types::Layer;
use fxfs::object_store::allocator::Reservation;
use fxfs::object_store::transaction::{
    self, LockKeys, LockManager, Transaction, TransactionConcurrencyLimiter, TransactionSink,
};
use fxfs::object_store::{ObjectKey, ObjectStoreTrait, ObjectValue};
use fxfs_platform::fuchsia::layer_pager::VmoLayerObject;
use std::ops::ControlFlow;
use std::sync::Arc;
use storage_units::BlockSize;
use sync_io_client::{
    AllocateMode, Factory, SyncIo, SyncIoDirectory, XattrSetMode, zxio_fsverity_descriptor_t,
};

#[cfg(test)]
mod testing;

/// An Fxfs volume mounted in-process, exposing nodes via `SyncIo`.
pub struct Volume {
    store: Arc<RemoteObjectStore>,
    root_directory_object_id: u64,
}

impl Volume {
    /// Creates a new `Volume` from the outputs of `fuchsia.fs.startup.Volume/MountRemote`.
    ///
    /// # Errors
    ///
    /// Returns an error if `info.block_size` is invalid or if any of the layer VMOs in
    /// `initial_layers` cannot be mapped and opened.
    pub fn new(
        info: ffxfs::VolumeInfo,
        initial_layers: ffxfs::LayerSet,
        _remote_volume: ClientEnd<ffxfs::RemoteVolumeMarker>,
    ) -> Result<Self, Error> {
        let block_size = BlockSize::new(info.block_size)
            .ok_or_else(|| anyhow!("invalid block size: {}", info.block_size))?;
        let filesystem = RemoteFilesystem::new(block_size);
        let store = RemoteObjectStore::new(filesystem, info.store_object_id, initial_layers)?;
        Ok(Self { store, root_directory_object_id: info.root_directory_object_id })
    }

    /// Returns a `SyncIo` handle to the root directory.
    pub fn root(&self) -> LocalFxIo {
        LocalFxIo { kind: NodeKind::Directory(self.root_directory_object_id) }
    }
}

impl std::fmt::Debug for Volume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Volume")
            .field("root_directory_object_id", &self.root_directory_object_id)
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

/// Client-side [`Filesystem`] implementation for a remotely mounted volume.
struct RemoteFilesystem {
    block_size: BlockSize,
    options: filesystem::Options,
    lock_manager: LockManager,
}

impl RemoteFilesystem {
    fn new(block_size: BlockSize) -> Arc<Self> {
        Arc::new(Self {
            block_size,
            options: filesystem::Options::default(),
            lock_manager: LockManager::default(),
        })
    }
}

impl std::fmt::Debug for RemoteFilesystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteFilesystem").field("block_size", &self.block_size).finish()
    }
}

#[async_trait]
impl TransactionSink for RemoteFilesystem {
    async fn new_transaction<'a>(
        self: Arc<Self>,
        _txn_locks: LockKeys,
        _options: transaction::Options<'a>,
    ) -> Result<Transaction<'a>, Error> {
        // TODO(https://fxbug.dev/570053552): Implement new_transaction.
        Err(FxfsError::NotSupported.into())
    }

    async fn check_space(&self) -> Result<(), Error> {
        // TODO(https://fxbug.dev/570053552): Implement check_space.
        Err(FxfsError::NotSupported.into())
    }

    fn reserve(&self, _owner_object_id: Option<u64>, _amount: u64) -> Option<Reservation> {
        // TODO(https://fxbug.dev/570053552): Implement reserve.
        None
    }

    async fn commit(&self, _transaction: &mut Transaction<'_>) -> Result<u64, Error> {
        // TODO(https://fxbug.dev/570053552): Implement commit.
        Err(FxfsError::NotSupported.into())
    }

    async fn commit_with_callback<'a>(
        &self,
        _transaction: &mut Transaction<'_>,
        _callback: Box<dyn FnOnce(u64) + Send + 'a>,
    ) -> Result<u64, Error> {
        // TODO(https://fxbug.dev/570053552): Implement commit_with_callback.
        Err(FxfsError::NotSupported.into())
    }

    fn downgrade_locks(&self, lock_keys: &LockKeys) {
        self.lock_manager.downgrade_locks(lock_keys);
    }

    fn drop_transaction(&self, transaction: &mut Transaction<'_>) {
        self.lock_manager.drop_transaction(transaction);
    }

    fn lock_manager(&self) -> &LockManager {
        &self.lock_manager
    }

    fn transaction_limiter(&self) -> &TransactionConcurrencyLimiter {
        // TODO(https://fxbug.dev/570053552): Implement transaction_limiter.
        todo!("https://fxbug.dev/570053552: Implement transaction_limiter")
    }
}

#[async_trait]
impl Filesystem for RemoteFilesystem {
    fn queue_tombstone_object(&self, _store_object_id: u64, _object_id: u64) {
        // TODO(https://fxbug.dev/570053552): Implement queue_tombstone_object.
        todo!("https://fxbug.dev/570053552: Implement queue_tombstone_object")
    }

    async fn tombstone_object(
        &self,
        _store_object_id: u64,
        _object_id: u64,
        _truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error> {
        // TODO(https://fxbug.dev/570053552): Implement tombstone_object.
        Err(FxfsError::NotSupported.into())
    }

    fn options(&self) -> &filesystem::Options {
        &self.options
    }

    fn block_size(&self) -> BlockSize {
        self.block_size
    }

    fn get_info(&self) -> filesystem::Info {
        // TODO(https://fxbug.dev/570053552): Implement get_info.
        todo!("https://fxbug.dev/570053552: Implement get_info")
    }

    async fn sync(&self, _options: SyncOptions<'_>) -> Result<(), Error> {
        // TODO(https://fxbug.dev/570053552): Implement sync.
        Err(FxfsError::NotSupported.into())
    }
}

/// Client-side [`ObjectStoreTrait`] implementation backed by read-only layer VMOs.
struct RemoteObjectStore {
    filesystem: Arc<RemoteFilesystem>,
    store_object_id: u64,
    tree: LSMTree<ObjectKey, ObjectValue>,
}

impl RemoteObjectStore {
    fn new(
        filesystem: Arc<RemoteFilesystem>,
        store_object_id: u64,
        initial_layers: ffxfs::LayerSet,
    ) -> Result<Arc<Self>, Error> {
        let block_size = filesystem.block_size();
        let mut layers: Vec<Arc<dyn Layer<ObjectKey, ObjectValue>>> =
            Vec::with_capacity(initial_layers.layers.len());
        for layer_file in initial_layers.layers {
            let vmo_object =
                Arc::new(VmoLayerObject::new(layer_file.vmo, layer_file.object_id, block_size)?);
            let layer = SyncPersistentLayer::<ObjectKey, ObjectValue>::open(vmo_object)?;
            layers.push(layer);
        }
        let tree = LSMTree::new(fxfs::object_store::merge::merge, None);
        tree.set_layers(layers);
        Ok(Arc::new(Self { filesystem, store_object_id, tree }))
    }
}

impl std::fmt::Debug for RemoteObjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteObjectStore")
            .field("store_object_id", &self.store_object_id)
            .field("filesystem", &self.filesystem)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ObjectStoreTrait for RemoteObjectStore {
    async fn purge(
        &self,
        object_id: u64,
        truncate_guard: Option<&TruncateGuard<'_>>,
    ) -> Result<(), Error> {
        self.filesystem.tombstone_object(self.store_object_id, object_id, truncate_guard).await
    }

    fn purge_async(&self, object_id: u64) {
        self.filesystem.queue_tombstone_object(self.store_object_id, object_id);
    }

    fn tree(&self) -> &LSMTree<ObjectKey, ObjectValue> {
        &self.tree
    }

    fn filesystem(&self) -> Arc<dyn Filesystem> {
        self.filesystem.clone()
    }
}

impl AsRef<dyn ObjectStoreTrait> for RemoteObjectStore {
    fn as_ref(&self) -> &dyn ObjectStoreTrait {
        self
    }
}

#[derive(Debug)]
enum NodeKind {
    Directory(u64),
    // TODO(https://fxbug.dev/570053552): Add files and symlinks.
}

/// A handle to a node in a `Volume`. Implements `SyncIo`.
#[derive(Debug)]
pub struct LocalFxIo {
    kind: NodeKind,
}

impl SyncIo for LocalFxIo {
    type Directory = LocalFxIoDirectory;

    fn attr_get(
        &self,
        _query: fio::NodeAttributesQuery,
    ) -> Result<(fio::MutableNodeAttributes, fio::ImmutableNodeAttributes), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement attr_get.
        match &self.kind {
            NodeKind::Directory(_object_id) => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    fn attr_set(&self, _attributes: fio::MutableNodeAttributes) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement attr_set.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn query_filesystem(&self) -> Result<fio::FilesystemInfo, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement query_filesystem for remote volumes.
        match &self.kind {
            NodeKind::Directory(_object_id) => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    fn open<F: Factory<Self>>(
        &self,
        _path: &str,
        _flags: fio::Flags,
        _create_attributes: Option<fio::MutableNodeAttributes>,
        _query: fio::NodeAttributesQuery,
        _factory: F,
    ) -> Result<F::Result, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement open.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn open_pipelined<F: Factory<Self>>(
        &self,
        _paths: &[&str],
        _flags: fio::Flags,
        _query: fio::NodeAttributesQuery,
        _factory_fn: impl FnMut() -> F,
    ) -> impl Iterator<Item = Result<F::Result, zx::Status>> {
        // TODO(https://fxbug.dev/570053552): Implement open_pipelined.
        std::iter::once(Err(zx::Status::NOT_SUPPORTED))
    }

    fn link_into(&self, _target_dir: &Self, _name: &str) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement link_into.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn unlink(&self, _name: &str, _flags: fio::UnlinkFlags) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement unlink.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn rename(
        &self,
        _old_path: &str,
        _new_directory: &Self,
        _new_path: &str,
    ) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement rename.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn create_symlink(&self, _name: &str, _target: &[u8]) -> Result<Self, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement create_symlink.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn read_partial(&self, _offset: u64, _max: usize) -> Result<(Vec<u8>, bool), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement read_partial.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn write(&self, _offset: u64, _data: &[u8]) -> Result<usize, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement write.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn supports_vectored(&self) -> bool {
        // TODO(https://fxbug.dev/570053552): Support vectored I/O.
        false
    }

    unsafe fn readv(
        &self,
        _offset: u64,
        _iovecs: &mut [zx::sys::zx_iovec_t],
    ) -> Result<usize, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement readv.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn writev(&self, _offset: u64, _iovecs: &[zx::sys::zx_iovec_t]) -> Result<usize, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement writev.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn truncate(&self, _length: u64) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement truncate.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn vmo_get(&self, _flags: zx::VmarFlags) -> Result<zx::Vmo, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement vmo_get.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn sync(&self) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement sync.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn enable_verity(&self, _descriptor: &zxio_fsverity_descriptor_t) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement enable_verity.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn allocate(&self, _offset: u64, _len: u64, _mode: AllocateMode) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement allocate.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn xattr_get(&self, _name: &[u8]) -> Result<Vec<u8>, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement xattr_get.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn xattr_set(
        &self,
        _name: &[u8],
        _value: &[u8],
        _mode: XattrSetMode,
    ) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement xattr_set.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn xattr_remove(&self, _name: &[u8]) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement xattr_remove.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn xattr_list(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement xattr_list.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn open_directory(&self) -> Result<Self::Directory, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement open_directory.
        Err(zx::Status::NOT_SUPPORTED)
    }
}

/// A stateful directory iterator. Implements `SyncIoDirectory`.
// TODO(https://fxbug.dev/570053552): Hold the directory and iteration state once readdir is
// implemented.
#[derive(Debug)]
pub struct LocalFxIoDirectory;

impl SyncIoDirectory for LocalFxIoDirectory {
    fn seek(&self, _new_index: u64) -> Result<u64, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement seek.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn readdir<B, S: FnMut(u64, fio::DirentType, &[u8]) -> ControlFlow<B, ()>>(
        &self,
        _sink: S,
    ) -> Result<Option<B>, zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement readdir.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn sync(&self) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/570053552): Implement sync.
        Err(zx::Status::NOT_SUPPORTED)
    }

    fn clone_proxy(&self) -> Result<Option<fio::DirectorySynchronousProxy>, zx::Status> {
        // This directory is not backed by a FIDL connection.
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use crate::testing::TestVolume;
    use fidl_fuchsia_io as fio;
    use futures::executor::block_on;
    use fxfs::errors::FxfsError;
    use fxfs::filesystem::{Filesystem, SyncOptions};
    use fxfs::object_store::transaction::{self, LockKeys, TransactionSink};
    use fxfs::object_store::{ObjectKey, ObjectKind, ObjectStoreTrait, ObjectValue};
    use sync_io_client::SyncIo;

    #[fuchsia::test]
    fn create_and_teardown() {
        let test_volume = TestVolume::new();
        let _root = test_volume.volume().root();
    }

    #[fuchsia::test]
    fn remote_filesystem() {
        let test_volume = TestVolume::new();
        let fs = &test_volume.volume().store.filesystem;
        assert!(fs.is_remote());
        assert_ne!(fs.block_size().get(), 0);
        assert!(fs.layer_pager().is_none());
        assert!(!fs.options().read_only);
        assert!(!fs.image_builder_mode());
        assert!(fs.metadata_reservation().is_none());
        assert!(!fs.is_system_store(1));
        assert!(fs.reserve(None, 0).is_none());

        let err = block_on(
            fs.clone().new_transaction(LockKeys::default(), transaction::Options::default()),
        )
        .expect_err("new_transaction should fail");
        assert!(FxfsError::NotSupported.matches(&err));

        let err = block_on(fs.check_space()).expect_err("check_space should fail");
        assert!(FxfsError::NotSupported.matches(&err));

        let err =
            block_on(fs.tombstone_object(1, 2, None)).expect_err("tombstone_object should fail");
        assert!(FxfsError::NotSupported.matches(&err));

        let err = block_on(fs.sync(SyncOptions::default())).expect_err("sync should fail");
        assert!(FxfsError::NotSupported.matches(&err));
    }

    #[fuchsia::test]
    fn remote_object_store() {
        let test_volume = TestVolume::new();
        let store: &dyn ObjectStoreTrait = test_volume.volume().store.as_ref().as_ref();
        assert!(store.filesystem().is_remote());

        let root_id = test_volume.root_directory_object_id();
        let item = block_on(store.tree().find(&ObjectKey::object(root_id)))
            .expect("find root directory failed")
            .expect("root directory should exist in layer set");
        assert_eq!(item.key, ObjectKey::object(root_id));
        assert!(
            matches!(item.value, ObjectValue::Object { kind: ObjectKind::Directory { .. }, .. }),
            "unexpected root directory value: {:?}",
            item.value,
        );

        let err = block_on(store.purge(root_id, None)).expect_err("purge should fail");
        assert!(FxfsError::NotSupported.matches(&err));
    }

    #[fuchsia::test]
    fn unimplemented_op_returns_not_supported() {
        let test_volume = TestVolume::new();
        let root = test_volume.volume().root();
        assert_eq!(
            root.attr_get(fio::NodeAttributesQuery::ID).err(),
            Some(zx::Status::NOT_SUPPORTED)
        );
        assert_eq!(root.query_filesystem().err(), Some(zx::Status::NOT_SUPPORTED));
        assert_eq!(root.open_directory().err(), Some(zx::Status::NOT_SUPPORTED));
    }
}
