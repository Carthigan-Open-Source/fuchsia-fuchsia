// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuse_attr::{create_dir_attr, create_file_attr, create_symlink_attr};
use crate::fuse_errors::FxfsResult;
use event_listener::{Event, Listener as _};
use fuchsia_sync::Mutex;
use fuse3::raw::prelude::*;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{FxFilesystem, OpenFxFilesystem};
use fxfs::log::info;
use fxfs::object_handle::ObjectProperties;
use fxfs::object_store::transaction::{LockKey, lock_keys};
use fxfs::object_store::volume::root_volume;
use fxfs::object_store::{
    DataObjectHandle, Directory, HandleOptions, NewChildStoreOptions, ObjectDescriptor, ObjectKey,
    ObjectKind, ObjectStore, ObjectValue, StoreOptions, Timestamp,
};
use fxfs_crypto::Crypt;
use rustc_hash::FxHashMap as HashMap;
use std::collections::hash_map::Entry;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::process;
use std::sync::{Arc, OnceLock};
use storage_device::DeviceHolder;
use storage_device::fake_device::FakeDevice;
use storage_device::file_backed_device::FileBackedDevice;

const DEFAULT_DEVICE_BLOCK_SIZE: u32 = 512;
const DEFAULT_DEVICE_SIZE: u64 = 1024u64.pow(4);

/// FUSE assumes that the root directory has an object id of 1,
/// which needs to be casted to be correct root directory id in Fxfs.
const DEFAULT_FUSE_ROOT: u64 = 1;
const DEFAULT_VOLUME_NAME: &str = "fxfs";

/// In-memory fake devices are used for unit tests.
const IN_MEMORY_DEVICE_BLOCK_COUNT: u64 = 8192;

/// CLOSE_EVENT listens to the signals from user to gracefully close the filesystem.
static CLOSE_EVENT: OnceLock<Event> = OnceLock::new();

fn register_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGTERM, handle_sigterm as *const () as usize);
        // Listen to SIGINT to gracefully close the filesystem with Ctrl+C.
        libc::signal(libc::SIGINT, handle_sigterm as *const () as usize);
    }
}

/// Handler for the kernel signal.
extern "C" fn handle_sigterm(_signal: i32) {
    register_signal_handlers();
    info!("Kernel signal received");
    CLOSE_EVENT.get().unwrap().notify(usize::MAX);
}

enum OpenObject {
    File(Arc<DataObjectHandle<ObjectStore>>),
    Directory(Arc<Directory<ObjectStore>>),
}

#[derive(Clone, Copy)]
enum ExpectedObjectKind {
    File,
    Directory,
}

impl OpenObject {
    fn check_kind(&self, expected: ExpectedObjectKind) -> FxfsResult<()> {
        match (self, expected) {
            (OpenObject::File(_), ExpectedObjectKind::File)
            | (OpenObject::Directory(_), ExpectedObjectKind::Directory) => Ok(()),
            (OpenObject::Directory(_), ExpectedObjectKind::File) => Err(FxfsError::NotFile.into()),
            (OpenObject::File(_), ExpectedObjectKind::Directory) => Err(FxfsError::NotDir.into()),
        }
    }
}

struct CachedObject {
    object: OpenObject,
    open_count: u32,
    to_be_purged: bool,
}

pub struct FuseFs {
    pub fs: OpenFxFilesystem,
    pub default_store: Arc<ObjectStore>,
    pub mount_path: String,
    // Each entry in object_handle_cache stores an open file or directory handle, a counter that is
    // incremented on open/create/opendir and decremented on release/releasedir, and whether the
    // object was unlinked/replaced while open and must be tombstoned on final release.
    object_handle_cache: Mutex<HashMap<u64, CachedObject>>,
}

impl FuseFs {
    /// Initialize the filesystem with a fake in-memory device.
    pub async fn new_in_memory(mount_path: String) -> Self {
        let device = DeviceHolder::new(FakeDevice::new(
            IN_MEMORY_DEVICE_BLOCK_COUNT,
            DEFAULT_DEVICE_BLOCK_SIZE,
        ));
        let crypt = None;
        FuseFs::new(device, crypt, mount_path).await
    }

    /// Initialize the filesystem by creating a new file-backed device.
    pub async fn new_file_backed(device_path: &str, mount_path: String) -> Self {
        let file = FuseFs::create_file(device_path);
        let device = DeviceHolder::new(FileBackedDevice::new(file, DEFAULT_DEVICE_BLOCK_SIZE));
        let crypt = None;
        FuseFs::new(device, crypt, mount_path).await
    }

    /// Initialize the filesystem by opening an existing file-backed device.
    pub async fn open_file_backed(device_path: &str, mount_path: String) -> Self {
        let file = FuseFs::create_file(device_path);
        let device = DeviceHolder::new(FileBackedDevice::new(file, DEFAULT_DEVICE_BLOCK_SIZE));
        let crypt = None;
        FuseFs::open(device, crypt, mount_path).await
    }

    /// Create a file on disk that is used for file-backed device.
    pub fn create_file(path: &str) -> File {
        let path_buf = PathBuf::from(path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path_buf.as_path())
            .unwrap_or_else(|e| panic!("failed to create {:?}: {:?}", path_buf.as_path(), e));
        file.set_len(DEFAULT_DEVICE_SIZE).expect("failed to truncate file");
        file
    }

    /// Create a new FxFilesystem using given device and cryption, with a root volume initialized.
    pub async fn new(
        device: DeviceHolder,
        crypt: Option<Arc<dyn Crypt>>,
        mount_path: String,
    ) -> Self {
        let fs = FxFilesystem::new_empty(device).await.expect("fxfs new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        root_volume
            .new_volume(
                DEFAULT_VOLUME_NAME,
                NewChildStoreOptions {
                    options: StoreOptions { crypt: crypt.clone(), ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .expect("new_volume failed");
        let default_store = root_volume
            .volume(
                DEFAULT_VOLUME_NAME,
                StoreOptions { crypt: crypt.clone(), ..StoreOptions::default() },
            )
            .await
            .expect("failed to open default store");

        Self { fs, default_store, mount_path, object_handle_cache: Mutex::new(HashMap::default()) }
    }

    /// Open an existing FxFilesystem using given device and cryption
    pub async fn open(
        device: DeviceHolder,
        crypt: Option<Arc<dyn Crypt>>,
        mount_path: String,
    ) -> Self {
        let fs = FxFilesystem::open(device).await.expect("new_empty failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let default_store = root_volume
            .volume(
                DEFAULT_VOLUME_NAME,
                StoreOptions { crypt: crypt.clone(), ..StoreOptions::default() },
            )
            .await
            .expect("failed to open default store");

        Self { fs, default_store, mount_path, object_handle_cache: Mutex::new(HashMap::default()) }
    }

    /// Listen to the signals to gracefully close the filesystem.
    pub async fn notify_destroy(&self) -> tokio::task::JoinHandle<()> {
        register_signal_handlers();
        CLOSE_EVENT.set(Event::new()).unwrap();
        let fs_clone = self.fs.clone();
        let mount_path = self.mount_path.clone();

        let handle = tokio::spawn(async move {
            let listener = CLOSE_EVENT.get().unwrap().listen();
            listener.wait();
            fs_clone.close().await.expect("Close failed");
            info!("FUSE-Fxfs filesystem was gracefully closed");

            info!("Trying to unmount directory: {:?} ...", mount_path.as_str());
            process::Command::new("umount").args([mount_path.as_str()]).output().unwrap_or_else(
                |e| panic!("failed to unmount directory {:?}: {:?}", mount_path.as_str(), e),
            );
            info!("{:?} is successfully unmounted", mount_path);

            process::exit(0);
        });
        handle
    }

    /// FUSE assumes that inode 1 is the root of a filesystem, which needs
    /// to be changed to the correct root directory object id of Fxfs.
    pub fn fuse_inode_to_object_id(&self, inode: u64) -> u64 {
        match inode {
            DEFAULT_FUSE_ROOT => self.default_store.root_directory_object_id(),
            _ => inode,
        }
    }

    /// Get the object store of Fxfs's root directory.
    pub async fn root_dir(&self) -> FxfsResult<Directory<ObjectStore>> {
        Directory::open(&self.default_store, self.default_store.root_directory_object_id()).await
    }

    /// Return true if `object_id` has an active tombstone graveyard entry (`ObjectValue::Some`,
    /// distinct from legacy `ObjectValue::Trim` entries).
    pub async fn is_in_graveyard(&self, object_id: u64) -> FxfsResult<bool> {
        Ok(matches!(self.default_store.graveyard_entry(object_id).await?, Some(ObjectValue::Some)))
    }

    /// Open the directory with specified object id.
    pub async fn open_dir(&self, object_id: u64) -> FxfsResult<Arc<Directory<ObjectStore>>> {
        if let Some(entry) = self.object_handle_cache.lock().get(&object_id) {
            return match &entry.object {
                OpenObject::Directory(dir) => Ok(dir.clone()),
                OpenObject::File(_) => Err(FxfsError::NotDir.into()),
            };
        }
        if self.is_in_graveyard(object_id).await? {
            return Err(FxfsError::NotFound.into());
        }
        Ok(Arc::new(Directory::open(&self.default_store, object_id).await?))
    }

    /// Insert a newly created open file handle into the cache with open count 1.
    pub fn insert_open_file(&self, object_id: u64, handle: Arc<DataObjectHandle<ObjectStore>>) {
        let prev = self.object_handle_cache.lock().insert(
            object_id,
            CachedObject { object: OpenObject::File(handle), open_count: 1, to_be_purged: false },
        );
        assert!(prev.is_none(), "newly created object {} already in cache", object_id);
    }

    /// Mark `object_id` to be purged on final release if it is currently open.
    /// Return `Some(object_id)` if the object has no open handles and should be tombstoned now,
    /// or `None` if tombstoning is deferred until the last open handle is released.
    pub fn mark_to_be_purged(&self, object_id: u64) -> Option<u64> {
        let mut cache = self.object_handle_cache.lock();
        if let Some(entry) = cache.get_mut(&object_id) {
            entry.to_be_purged = true;
            if let OpenObject::Directory(dir) = &entry.object {
                dir.set_deleted();
            }
            None
        } else {
            Some(object_id)
        }
    }

    /// Return true if `object_id` is open and pending purge on final release.
    pub fn is_to_be_purged(&self, object_id: u64) -> bool {
        self.object_handle_cache.lock().get(&object_id).is_some_and(|entry| entry.to_be_purged)
    }

    /// Get the handle of an object with specified id.
    pub async fn get_object_handle(
        &self,
        object_id: u64,
    ) -> FxfsResult<Arc<DataObjectHandle<ObjectStore>>> {
        // Check in the cache if the handle of requested object exists.
        // Functions that have a matching create/open call should have the object handle in cache.
        if let Some(entry) = self.object_handle_cache.lock().get(&object_id) {
            return match &entry.object {
                OpenObject::File(object_handle) => {
                    info!("Cache hit for handle of object {}", object_id);
                    Ok(object_handle.clone())
                }
                OpenObject::Directory(_) => Err(FxfsError::NotFile.into()),
            };
        }

        // If object handle is not in cache, then it is called by functions that do not have a
        // matching create/open call. Hence do not store the handle in cache.
        if self.is_in_graveyard(object_id).await? {
            return Err(FxfsError::NotFound.into());
        }
        let handle = Arc::new(
            ObjectStore::open_object(&self.default_store, object_id, HandleOptions::default())
                .await?,
        );

        Ok(handle)
    }

    fn try_increment_cached_object(
        &self,
        object_id: u64,
        expected: ExpectedObjectKind,
    ) -> FxfsResult<bool> {
        let mut cache = self.object_handle_cache.lock();
        if let Some(entry) = cache.get_mut(&object_id) {
            entry.object.check_kind(expected)?;
            entry.open_count += 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn load_open_object(
        &self,
        object_id: u64,
        expected: ExpectedObjectKind,
    ) -> FxfsResult<()> {
        if self.try_increment_cached_object(object_id, expected)? {
            return Ok(());
        }

        // Serialize against concurrent unlink/rmdir/rename commits and tombstoning for this object.
        let _guard = self
            .fs
            .lock_manager()
            .read_lock(lock_keys![LockKey::object(self.default_store.store_object_id(), object_id)])
            .await;

        if self.try_increment_cached_object(object_id, expected)? {
            return Ok(());
        }

        if self.is_in_graveyard(object_id).await? {
            return Err(FxfsError::NotFound.into());
        }

        let opened = match expected {
            ExpectedObjectKind::File => OpenObject::File(Arc::new(
                ObjectStore::open_object(&self.default_store, object_id, HandleOptions::default())
                    .await?,
            )),
            ExpectedObjectKind::Directory => OpenObject::Directory(Arc::new(
                Directory::open(&self.default_store, object_id).await?,
            )),
        };

        let mut cache = self.object_handle_cache.lock();
        match cache.entry(object_id) {
            Entry::Occupied(mut occupied) => {
                occupied.get().object.check_kind(expected)?;
                occupied.get_mut().open_count += 1;
            }
            Entry::Vacant(vacant) => {
                vacant.insert(CachedObject { object: opened, open_count: 1, to_be_purged: false });
            }
        }
        Ok(())
    }

    /// Load the handle of an object with specified id into cache.
    /// Increase the cache counter by 1 if the handle is already in cache.
    pub async fn load_object_handle(&self, object_id: u64) -> FxfsResult<()> {
        self.load_open_object(object_id, ExpectedObjectKind::File).await
    }

    /// Load the handle of a directory with specified id into cache.
    /// Increase the cache counter by 1 if the handle is already in cache.
    pub async fn load_dir_handle(&self, object_id: u64) -> FxfsResult<()> {
        self.load_open_object(object_id, ExpectedObjectKind::Directory).await
    }

    /// Reduce the counter of object handle with specified id in cache by 1.
    /// Remove the object from cache and tombstone it if marked to be purged once the counter
    /// reaches 0.
    pub async fn release_object_handle(&self, object_id: u64) -> FxfsResult<()> {
        let removed = {
            let mut cache = self.object_handle_cache.lock();
            if let Some(entry) = cache.get_mut(&object_id) {
                if entry.open_count == 1 {
                    cache.remove(&object_id)
                } else {
                    entry.open_count -= 1;
                    None
                }
            } else {
                panic!(
                    "release does not have a matching open/create: {} not found in cache.",
                    object_id
                );
            }
        };

        if let Some(entry) = removed {
            let to_be_purged = entry.to_be_purged;
            drop(entry);
            if to_be_purged {
                self.fs
                    .tombstone_object(self.default_store.store_object_id(), object_id, None)
                    .await?;
            }
        }
        Ok(())
    }

    /// Get the properties of an object with specified id.
    pub async fn get_object_properties(
        &self,
        object_id: u64,
        object_type: ObjectDescriptor,
    ) -> FxfsResult<ObjectProperties> {
        if object_type == ObjectDescriptor::File {
            let handle = self.get_object_handle(object_id).await?;
            handle.get_properties().await
        } else if object_type == ObjectDescriptor::Directory {
            let dir = self.open_dir(object_id).await?;
            dir.get_properties().await
        } else {
            panic!("Invalid input object type");
        }
    }

    /// Get the type of an object with specified id.
    pub async fn get_object_type(&self, object_id: u64) -> FxfsResult<ObjectDescriptor> {
        if let Some(entry) = self.object_handle_cache.lock().get(&object_id) {
            info!("Cache hit for handle of object {}", object_id);
            return Ok(match entry.object {
                OpenObject::File(_) => ObjectDescriptor::File,
                OpenObject::Directory(_) => ObjectDescriptor::Directory,
            });
        }

        if self.is_in_graveyard(object_id).await? {
            return Err(FxfsError::NotFound.into());
        }

        self.default_store
            .tree()
            .find_map(&ObjectKey::object(object_id), |item| match item.value {
                ObjectValue::Object { kind, .. } => match kind {
                    ObjectKind::Directory { .. } => Ok(ObjectDescriptor::Directory),
                    ObjectKind::File { .. } => Ok(ObjectDescriptor::File),
                    ObjectKind::Symlink { .. }
                    | ObjectKind::EncryptedSymlink { .. }
                    | ObjectKind::NonInlineSymlink { .. } => Ok(ObjectDescriptor::Symlink),
                    _ => Err(FxfsError::Inconsistent.into()),
                },
                _ => Err(FxfsError::Inconsistent.into()),
            })
            .await?
            .ok_or(FxfsError::NotFound)?
    }

    /// Create the FUSE-style attribute for an object based on its type.
    pub async fn create_object_attr(
        &self,
        object_id: u64,
        object_type: ObjectDescriptor,
    ) -> FxfsResult<FileAttr> {
        match object_type {
            ObjectDescriptor::Directory => {
                let properties = self.get_object_properties(object_id, object_type.clone()).await?;
                Ok(create_dir_attr(
                    object_id,
                    properties.data_attribute_size,
                    properties.creation_time,
                    properties.modification_time,
                    properties.refs as u32,
                ))
            }
            ObjectDescriptor::File => {
                let properties = self.get_object_properties(object_id, object_type.clone()).await?;
                // Objects in the graveyard keep a single on-disk ref, so report 0 links while
                // unlinked open handles remain.
                let nlink = if self.is_to_be_purged(object_id) && properties.refs == 1 {
                    0
                } else {
                    properties.refs as u32
                };
                Ok(create_file_attr(
                    object_id,
                    properties.data_attribute_size,
                    properties.creation_time,
                    properties.modification_time,
                    nlink,
                ))
            }
            // Volume attributes are treated as directory attributes.
            ObjectDescriptor::Volume => {
                let properties = self.get_object_properties(object_id, object_type.clone()).await?;
                Ok(create_dir_attr(
                    object_id,
                    properties.data_attribute_size,
                    properties.creation_time,
                    properties.modification_time,
                    properties.refs as u32,
                ))
            }
            ObjectDescriptor::Symlink => {
                Ok(create_symlink_attr(object_id, Timestamp::now(), Timestamp::now()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::fuse_fs::FuseFs;
    use fxfs::object_handle::ObjectHandle;
    use fxfs::object_store::transaction::{LockKey, Options, lock_keys};

    /// Load object handle for three times, then continuously release the object handle.
    /// Check the handle counter value after each release.
    #[fuchsia::test]
    async fn test_load_object_handle_and_release_object_handle() {
        let fs = FuseFs::new_in_memory(String::new()).await;
        let dir = fs.root_dir().await.expect("root_dir failed");
        let mut transaction = fs
            .fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(fs.default_store.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let file =
            dir.create_child_file(&mut transaction, "foo").await.expect("create_child_file failed");
        transaction.commit().await.expect("transaction commit failed");
        let object_id = file.object_id();

        fs.load_object_handle(object_id).await.expect("load_object_handle failed");
        fs.load_object_handle(object_id).await.expect("load_object_handle failed");
        fs.load_object_handle(object_id).await.expect("load_object_handle failed");
        {
            let cache = fs.object_handle_cache.lock();
            let handle = cache.get(&object_id);
            assert!(handle.is_some());
            assert_eq!(handle.unwrap().open_count, 3);
        }

        fs.release_object_handle(object_id).await.expect("release_object_handle failed");
        fs.release_object_handle(object_id).await.expect("release_object_handle failed");
        {
            let cache = fs.object_handle_cache.lock();
            let handle = cache.get(&object_id);
            assert!(handle.is_some());
            assert_eq!(handle.unwrap().open_count, 1);
        }

        fs.release_object_handle(object_id).await.expect("release_object_handle failed");
        {
            let cache = fs.object_handle_cache.lock();
            let handle = cache.get(&object_id);
            assert!(handle.is_none());
        }

        fs.fs.close().await.expect("failed to close filesystem");
    }
}
