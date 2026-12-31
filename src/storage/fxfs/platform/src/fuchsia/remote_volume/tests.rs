// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::node_cache::CacheSlot;
use super::*;
use crate::fuchsia::driver_pager::{DriverPagerImpl, TestVmoDriverPager};
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::paged_object_handle::FLUSH_BATCH_SIZE;
use crate::fuchsia::pager::{PageInRange, PagerBacked as _};
use crate::fuchsia::volume::READ_AHEAD_SIZE;
use block_server_testing::DeviceMapper;
use fidl::endpoints::create_proxy;
use fuchsia_inspect::Inspector;
use fuchsia_inspect::reader::{Property, read as read_inspect};
use fxfs::filesystem::{FlushReason, ForceMajor, FxFilesystemBuilder, OpenFxFilesystem};
use fxfs::fsck;
use fxfs::hooks::Hooks;
use fxfs::lsm_tree::Query;
use fxfs::lsm_tree::persistent_layer::SyncPersistentLayer;
use fxfs::lsm_tree::types::{BoxedLayerIterator, Existence, Item, Layer, LayerIterator};
use fxfs::object_handle::{LayerObject, ObjectHandle, ReadObjectHandle as _, WriteObjectHandle};
use fxfs::object_store::journal::JournalOptions;
use fxfs::object_store::object_record::{
    BytesAndNodes, ChildValue, EncryptedCasefoldChild, EncryptionKey, FsverityMetadata,
    ObjectAttributes, ObjectDescriptor, PosixOwner, Timestamp,
};
use fxfs::object_store::transaction::{LockKeys, Mutation, Options, ReservationOptions};
use fxfs::object_store::volume::root_volume;
use fxfs::object_store::{
    DirType, Directory, HandleOptions, MAX_INLINE_SYMLINK_SIZE, MAX_INLINE_XATTR_SIZE,
    NewChildStoreOptions, ObjectStoreTrait, ProjectId, RemoteStoreHooks, StoreOptions,
};
use fxfs::serialized_types::Version;
use fxfs_crypt_common::CryptBase;
use fxfs_crypto::{Crypt, KeyPurpose, ObjectType, key_to_cipher};
use fxfs_insecure_crypto::new_insecure_crypt;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::ops::Bound;
use std::sync::atomic::AtomicUsize;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;
use storage_device::DeviceHolder;
use storage_device::fake_device::{FakeDevice, Op};
use storage_units::BlockSize;
use transaction_fifo::{
    CommitResult, FIFO_WRITABLE_SIGNAL, FifoError, FifoWriter, METADATA_SPACE_OFFSET,
    WireTransaction, WireTransactionFlags,
};
use vmo_layer::VmoLayerObject;

const TEST_ID_BATCH_SIZE: u32 = 32;

fn new_test_fs_builder() -> FxFilesystemBuilder {
    FxFilesystemBuilder::new().driver_pager(Some(TestVmoDriverPager::new()))
}

async fn format_test_fs_with_driver_pager(blocks: u64) -> (OpenFxFilesystem, DeviceMapper) {
    let device = DeviceHolder::new(FakeDevice::new(blocks, 512));
    let mapper = DeviceMapper::new((*device).clone()).expect("DeviceMapper::new");
    let driver_pager =
        Arc::new(DriverPagerImpl::new(mapper.proxy()).await.expect("DriverPagerImpl::new"));
    let fs =
        FxFilesystemBuilder::new().driver_pager(Some(driver_pager)).format(device).await.unwrap();
    (fs, mapper)
}

async fn open_test_fs_with_driver_pager(
    device: DeviceHolder,
    read_only: bool,
) -> (OpenFxFilesystem, DeviceMapper) {
    device.reopen(read_only);
    let mapper = DeviceMapper::new((*device).clone()).expect("DeviceMapper::new");
    let driver_pager =
        Arc::new(DriverPagerImpl::new(mapper.proxy()).await.expect("DriverPagerImpl::new"));
    let fs = FxFilesystemBuilder::new()
        .driver_pager(Some(driver_pager))
        .read_only(read_only)
        .open(device)
        .await
        .unwrap();
    (fs, mapper)
}

#[fuchsia::test]
async fn test_remote_volume_layer_set() {
    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("test_remote_vol", Default::default()).await.unwrap();

    let mut transaction =
        store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
    let _file =
        ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
            .await
            .unwrap();
    transaction.commit().await.unwrap();
    store.flush().await.expect("flush failed");

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    let layer_set = remote_vol.get_layer_set().await.expect("get_layer_set failed");
    assert!(!layer_set.layers.is_empty());

    remote_vol.terminate().await;
    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_remote_volume_close_fidl() {
    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("test_remote_vol", Default::default()).await.unwrap();

    let unmounted = Arc::new(AtomicBool::new(false));
    let unmounted_clone = unmounted.clone();
    let unmount_fn: UnmountFn = Box::new(move || {
        Box::pin(async move {
            unmounted_clone.store(true, Ordering::Relaxed);
            Ok(())
        })
    });

    let remote_vol = FxRemoteVolume::new(store.clone(), Some(unmount_fn)).unwrap();

    let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
    remote_vol.serve(server_end.into_stream());

    assert!(!unmounted.load(Ordering::Relaxed));

    // Call Close FIDL method.
    let close_res = proxy.close().await.expect("close FIDL call failed");
    assert!(close_res.is_ok());

    // Verify unmount callback was invoked.
    assert!(unmounted.load(Ordering::Relaxed));

    remote_vol.terminate().await;
    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_remote_volume_query_filesystem() {
    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("test_remote_vol", Default::default()).await.unwrap();

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
    remote_vol.serve(server_end.into_stream());

    let info = proxy
        .query_filesystem()
        .await
        .expect("query_filesystem FIDL failed")
        .map_err(zx::Status::err_from_raw)
        .expect("query_filesystem failed");
    assert_eq!(info, remote_vol.filesystem_info_for_volume());
    assert_eq!(info.fs_id, remote_vol.id());
    assert_eq!(info.block_size, store.block_size().get() as u32);

    drop(proxy);
    remote_vol.terminate().await;
    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_terminate_storage_cancellation_and_concurrency() {
    use std::time::Duration;

    let device = DeviceHolder::new(FakeDevice::new(65536, 512));
    let crypt = Arc::new(new_insecure_crypt());
    let (file_id, device) = {
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol
            .new_volume(
                "enc_vol",
                fxfs::object_store::NewChildStoreOptions {
                    options: fxfs::object_store::StoreOptions {
                        crypt: Some(crypt.clone()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let mut transaction = store
            .new_transaction(
                fxfs::object_store::transaction::LockKeys::default(),
                Options::default(),
            )
            .await
            .unwrap();
        let file =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        let file_id = file.object_id();
        transaction.commit().await.unwrap();
        drop(file);

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        remote_vol.serve(server_end.into_stream());

        // Dirty the VMO through a child handle, then drop the child handle so dirty bytes stay
        // pinned in `node_cache` until `terminate_storage` flushes them.
        {
            let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
            let handle = vmo.paged_handle().unwrap();
            handle.truncate(4096).await.unwrap();
            handle.flush(FlushType::Sync).await.unwrap();
            let child = vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::WRITE).unwrap();
            fasync::unblock(move || {
                child.write(b"survives cancellation", 0).unwrap();
            })
            .await;
        }
        while remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed) == 0 {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        // Hold an active guard on `pager_scope` so `terminate_storage` pauses mid-teardown.
        let hold_guard = remote_vol.pager_scope().try_active_guard().unwrap();

        // Dropping the FIDL client triggers `handle_requests -> unmount -> terminate_storage()`
        // inside `self.scope`.
        drop(proxy);
        while remote_vol.terminate_storage_task.lock().is_none() {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        // Calling `terminate()` cancels `self.scope` while `handle_requests` is suspended
        // inside `terminate_storage()`. Both `terminate()` and a concurrent
        // `terminate_storage()` call must stay pending until teardown completes rather than
        // returning early.
        {
            let mut term_fut = std::pin::pin!(remote_vol.terminate());
            let mut concurrent_term_fut = std::pin::pin!(remote_vol.terminate_storage());
            assert!(futures::poll!(term_fut.as_mut()).is_pending());
            assert!(futures::poll!(concurrent_term_fut.as_mut()).is_pending());
            assert!(store.is_unlocked());

            drop(hold_guard);
            futures::join!(term_fut, concurrent_term_fut);
        }

        assert!(!store.is_unlocked());
        assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
        drop(remote_vol);
        drop(store);
        drop(root_vol);
        fs.close().await.expect("close failed");
        (file_id, fs.take_device().await)
    };

    device.reopen(false);
    let fs = fxfs::filesystem::FxFilesystem::open(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol
        .volume(
            "enc_vol",
            fxfs::object_store::StoreOptions { crypt: Some(crypt), ..Default::default() },
        )
        .await
        .unwrap();
    let handle = ObjectStore::open_object(&store, file_id, HandleOptions::default()).await.unwrap();
    assert_eq!(handle.get_size(), 4096);
    let contents = handle.contents(4096).await.unwrap();
    assert_eq!(&contents[..21], b"survives cancellation");
    drop(handle);
    store.lock().await.unwrap();
    fs.close().await.expect("close failed");
}

#[fuchsia::test(threads = 4)]
async fn test_child_vmo_flags_private_clone_and_zero_children() {
    use std::time::Duration;

    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("child_vmo_vol", Default::default()).await.unwrap();

    let mut transaction = store
        .new_transaction(fxfs::object_store::transaction::LockKeys::default(), Options::default())
        .await
        .unwrap();
    let file = ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
        .await
        .unwrap();
    let file_id = file.object_id();
    transaction.commit().await.unwrap();
    {
        let payload = b"base-bytes!";
        let mut buf = file.allocate_buffer(payload.len()).await;
        buf.as_mut_ptr_slice().copy_from_slice(payload);
        file.write_or_append(Some(0), buf.as_ref()).await.unwrap();
    }
    drop(file);

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    let child_ref = {
        let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
        assert_eq!(vmo.get_child_vmo(fio::VmoFlags::EXECUTE), Err(zx::Status::NOT_SUPPORTED));
        assert_eq!(
            vmo.get_child_vmo(fio::VmoFlags::PRIVATE_CLONE | fio::VmoFlags::SHARED_BUFFER),
            Err(zx::Status::INVALID_ARGS)
        );

        // Writable PRIVATE_CLONE isolates writes and resize without mutating the backing file.
        let cow = vmo
            .get_child_vmo(
                fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::PRIVATE_CLONE,
            )
            .unwrap();
        fasync::unblock(move || {
            let mut out = [0u8; 11];
            cow.read(&mut out, 0).unwrap();
            assert_eq!(&out, b"base-bytes!");
            cow.set_size(8192).unwrap();
            cow.write(b"cow-only!!!", 0).unwrap();
        })
        .await;

        // Read-only PRIVATE_CLONE grants SET_PROPERTY (for name) without WRITE/RESIZE.
        let ro_cow = vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::PRIVATE_CLONE).unwrap();
        ro_cow.set_name(&zx::Name::new("ro-cow").unwrap()).unwrap();
        assert_eq!(ro_cow.set_size(8192), Err(zx::Status::ACCESS_DENIED));
        assert_eq!(ro_cow.set_content_size(&4), Err(zx::Status::ACCESS_DENIED));
        assert_eq!(ro_cow.write(b"x", 0), Err(zx::Status::ACCESS_DENIED));
        drop(ro_cow);

        vmo.get_child_vmo(fio::VmoFlags::READ).unwrap()
    };

    // Backing file contents remain unchanged; child reference keeps `RemoteVmo` cached.
    assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
    assert!(remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

    // Dropping the last child triggers `VMO_ZERO_CHILDREN` and evicts the clean entry.
    drop(child_ref);
    while remote_vol.node_cache.inner.lock().map.contains_key(&file_id) {
        fasync::Timer::new(Duration::from_millis(1)).await;
    }

    // Re-arm a child watch, then verify `terminate()` tears down `pager_scope` and cache
    // cleanly without leaking `RemoteVmo -> FxRemoteVolume`.
    let leaked_ref = remote_vol
        .get_or_load_vmo_locked(file_id)
        .await
        .unwrap()
        .get_child_vmo(fio::VmoFlags::READ)
        .unwrap();
    remote_vol.terminate().await;
    assert!(remote_vol.node_cache.inner.lock().map.is_empty());
    drop(leaked_ref);
    assert_eq!(Arc::strong_count(&remote_vol), 1);

    let check_handle =
        ObjectStore::open_object(&store, file_id, HandleOptions::default()).await.unwrap();
    assert_eq!(check_handle.get_size(), 11);
    assert_eq!(&*check_handle.contents(11).await.unwrap(), b"base-bytes!");
    drop(check_handle);

    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_dirty_pinning_flush_and_remount() {
    use std::time::Duration;

    let device = DeviceHolder::new(FakeDevice::new(65536, 512));
    let (file_id, device) = {
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("dirty_pin_vol", Default::default()).await.unwrap();

        let mut transaction = store
            .new_transaction(
                fxfs::object_store::transaction::LockKeys::default(),
                Options::default(),
            )
            .await
            .unwrap();
        let file =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .unwrap();
        let file_id = file.object_id();
        transaction.commit().await.unwrap();
        drop(file);

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        {
            let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
            let handle = vmo.paged_handle().unwrap();
            handle.truncate(4096).await.unwrap();
            handle.flush(FlushType::Sync).await.unwrap();
            let child = vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::WRITE).unwrap();
            fasync::unblock(move || {
                child.write(b"dirty-pinned", 0).unwrap();
            })
            .await;
        }

        // Wait for `VMO_ZERO_CHILDREN` to run; `open_count` drops to 0 while `dirty` stays
        // Some.
        loop {
            let pinned = {
                let inner = remote_vol.node_cache.inner.lock();
                match inner.map.get(&file_id) {
                    Some(CacheSlot::Entry { weak, dirty }) => {
                        dirty.as_ref().is_some_and(|v| v.open_count() == 0)
                            && weak.strong_count() > 0
                    }
                    _ => false,
                }
            };
            if pinned {
                break;
            }
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        assert!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed) > 0);

        // Flushing all files persists the dirty pages and unpins/evicts the clean entry.
        remote_vol.flush_all_files(FlushType::Sync).await;
        assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
        assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

        remote_vol.terminate().await;
        drop(remote_vol);
        drop(store);
        drop(root_vol);
        fs.close().await.expect("close failed");
        (file_id, fs.take_device().await)
    };

    device.reopen(false);
    let fs = fxfs::filesystem::FxFilesystem::open(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.volume("dirty_pin_vol", Default::default()).await.unwrap();
    let handle = ObjectStore::open_object(&store, file_id, HandleOptions::default()).await.unwrap();
    let contents = handle.contents(4096).await.unwrap();
    assert_eq!(&contents[..12], b"dirty-pinned");
    drop(handle);
    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_failed_last_chance_flush_force_clean() {
    use std::time::Duration;
    use storage_device::fake_device::Op;

    let fail_writes = Arc::new(AtomicBool::new(false));
    let fail_writes_cb = fail_writes.clone();
    let mut fake_device = FakeDevice::new(65536, 512);
    fake_device.set_op_callback(move |op| match op {
        Op::Write if fail_writes_cb.load(Ordering::Relaxed) => {
            Err(anyhow::anyhow!("injected write failure"))
        }
        _ => Ok(()),
    });
    let fs = new_test_fs_builder().format(DeviceHolder::new(fake_device)).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("force_clean_vol", Default::default()).await.unwrap();

    let mut transaction = store
        .new_transaction(fxfs::object_store::transaction::LockKeys::default(), Options::default())
        .await
        .unwrap();
    let file = ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
        .await
        .unwrap();
    let file_id = file.object_id();
    transaction.commit().await.unwrap();
    drop(file);

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    {
        let vmo = remote_vol.get_or_load_vmo_locked(file_id).await.unwrap();
        let handle = vmo.paged_handle().unwrap();
        handle.truncate(4096).await.unwrap();
        handle.flush(FlushType::Sync).await.unwrap();
        let child = vmo.get_child_vmo(fio::VmoFlags::READ | fio::VmoFlags::WRITE).unwrap();
        fasync::unblock(move || {
            child.write(b"lost-on-error", 0).unwrap();
        })
        .await;
    }
    loop {
        let pinned = {
            let inner = remote_vol.node_cache.inner.lock();
            match inner.map.get(&file_id) {
                Some(CacheSlot::Entry { weak, dirty }) => {
                    dirty.as_ref().is_some_and(|v| v.open_count() == 0) && weak.strong_count() > 0
                }
                _ => false,
            }
        };
        if pinned {
            break;
        }
        fasync::Timer::new(Duration::from_millis(1)).await;
    }
    assert!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed) > 0);

    // Fail device writes during `FlushType::LastChance` flush; `force_clean` must discard dirty
    // pages, clear the dirty pin, and return `pager_dirty_byte_count` to 0 without panicking
    // on `PagedObjectHandle::drop`.
    fail_writes.store(true, Ordering::Relaxed);
    remote_vol.flush_all_files(FlushType::LastChance).await;
    fail_writes.store(false, Ordering::Relaxed);

    assert_eq!(remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
    assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

    remote_vol.terminate().await;
    let _ = fs.close().await;
}

#[fuchsia::test]
async fn test_node_cache_placeholder_contention() {
    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("placeholder_vol", Default::default()).await.unwrap();

    let mut transaction = store
        .new_transaction(fxfs::object_store::transaction::LockKeys::default(), Options::default())
        .await
        .unwrap();
    let file = ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
        .await
        .unwrap();
    let file_id = file.object_id();
    transaction.commit().await.unwrap();
    drop(file);

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();

    let p1 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected placeholder")
        }
    };

    let mut waiter_a = std::pin::pin!(remote_vol.node_cache.get_or_reserve(file_id));
    let mut waiter_b = std::pin::pin!(remote_vol.node_cache.get_or_reserve(file_id));
    assert!(futures::poll!(waiter_a.as_mut()).is_pending());
    assert!(futures::poll!(waiter_b.as_mut()).is_pending());

    // Dropping `p1` without committing wakes waiters so one acquires the replacement
    // placeholder.
    drop(p1);
    let p2 = match waiter_a.await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected replacement placeholder after drop")
        }
    };
    assert!(futures::poll!(waiter_b.as_mut()).is_pending());

    let handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let vmo = p2.commit(RemoteVmo::new(handle)).unwrap();

    // Committing `p2` wakes `waiter_b` with a handle to the committed `RemoteVmo`.
    let vmo_b = match waiter_b.await.unwrap() {
        NodeGetResult::Vmo(opened) => opened,
        NodeGetResult::Placeholder(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected committed VMO")
        }
    };
    assert!(Arc::ptr_eq(&*vmo, &*vmo_b));

    drop((vmo, vmo_b));
    remote_vol.terminate().await;
    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_node_cache_evicts_key_unless_superseded() {
    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let crypt = Arc::new(new_insecure_crypt());
    let store = root_vol
        .new_volume(
            "vmo_evict_vol",
            fxfs::object_store::NewChildStoreOptions {
                options: fxfs::object_store::StoreOptions {
                    crypt: Some(crypt),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut transaction = store
        .new_transaction(fxfs::object_store::transaction::LockKeys::default(), Options::default())
        .await
        .unwrap();
    let file = ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
        .await
        .unwrap();
    let file_id = file.object_id();
    transaction.commit().await.unwrap();
    drop(file);
    store.clear_caches();
    assert!(store.key_manager().get(file_id).await.unwrap().is_none());

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();

    // Dropping a committed `RemoteVmo` removes its cache slot and evicts its cached key.
    let p0 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected placeholder")
        }
    };
    let handle0 =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let vmo0 = p0.commit(RemoteVmo::new(handle0)).unwrap();
    let _ = vmo0.paged_handle().unwrap().uncached_handle().get_key(None).await.unwrap();
    assert!(store.key_manager().get(file_id).await.unwrap().is_some());
    drop(vmo0);
    assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));
    assert!(store.key_manager().get(file_id).await.unwrap().is_none());

    // A dead weak entry in `node_cache` does not block `get_or_reserve`, and dropping an
    // uncached/superseded `RemoteVmo` does not evict a live replacement's entry or key.
    let dead_handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let dead_vmo = RemoteVmo::new(dead_handle);
    let dead_weak = Arc::downgrade(&*dead_vmo);
    drop(dead_vmo);
    assert_eq!(dead_weak.strong_count(), 0);
    remote_vol
        .node_cache
        .inner
        .lock()
        .map
        .insert(file_id, CacheSlot::Entry { weak: dead_weak, dirty: None });

    let p1 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected placeholder over dead weak entry")
        }
    };
    let stale_handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let stale_vmo = RemoteVmo::new(stale_handle);
    let live_handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let live_vmo = p1.commit(RemoteVmo::new(live_handle)).unwrap();
    let _ = live_vmo.paged_handle().unwrap().uncached_handle().get_key(None).await.unwrap();
    assert!(store.key_manager().get(file_id).await.unwrap().is_some());

    drop(stale_vmo);
    assert!(matches!(
        remote_vol.node_cache.inner.lock().map.get(&file_id),
        Some(CacheSlot::Entry { weak, .. })
            if std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&*live_vmo))
    ));
    assert!(store.key_manager().get(file_id).await.unwrap().is_some());

    drop(live_vmo);
    assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));
    assert!(store.key_manager().get(file_id).await.unwrap().is_none());

    // Dropping a `RemoteVmo` after `terminate()` locks the encrypted store (clearing
    // `store_info`) must not panic in `RemoteNodeCache::remove`.
    let p2 = match remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected placeholder")
        }
    };
    let after_lock_handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let after_lock_vmo = p2.commit(RemoteVmo::new(after_lock_handle)).unwrap();
    let _ = after_lock_vmo.paged_handle().unwrap().uncached_handle().get_key(None).await.unwrap();
    let after_lock_arc = (*after_lock_vmo).clone();
    drop(after_lock_vmo);

    remote_vol.terminate().await;
    assert!(!store.is_unlocked());
    drop(after_lock_arc);
    assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&file_id));

    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_fs_inspect_volume_data() {
    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("inspect_vol", Default::default()).await.unwrap();

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    assert!(remote_vol.get_volume_data().await.is_some());

    remote_vol.terminate().await;
    assert!(remote_vol.get_volume_data().await.is_none());
    fs.close().await.expect("close failed");
}

#[fuchsia::test(threads = 4)]
async fn test_remote_volume_get_backing_memory_and_stream_io() {
    let env = TestEnv::new_encrypted().await;
    let mut txn = env.store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
    let fscrypt_file = ObjectStore::create_object(
        &env.store,
        &mut txn,
        HandleOptions::default(),
        Some([0u8; 16].into()),
    )
    .await
    .unwrap();
    let fscrypt_file_id = fscrypt_file.object_id();
    txn.commit().await.unwrap();

    let payload = b"encrypted file read test";
    {
        let mut buf = fscrypt_file.allocate_buffer(payload.len()).await;
        buf.as_mut_ptr_slice().copy_from_slice(payload);
        fscrypt_file.write_or_append(Some(0), buf.as_ref()).await.unwrap();
    }
    // Drop the creation handle before `get_backing_memory` opens the cached `RemoteVmo`.
    drop(fscrypt_file);

    let vmo_1 = env
        .get_vmo(fscrypt_file_id, fio::VmoFlags::READ)
        .await
        .expect("get_backing_memory #1 failed");
    let vmo_2 = env
        .get_vmo(fscrypt_file_id, fio::VmoFlags::READ)
        .await
        .expect("get_backing_memory #2 failed");
    assert_eq!(stream_read(&vmo_1, 0, payload.len()).await, payload);
    assert_eq!(vmo_1.write(&[0], 0), Err(zx::Status::ACCESS_DENIED));

    // Dropping the first child VMO preserves the shared `RemoteVmo` and key for the second.
    drop(vmo_1);
    assert_eq!(stream_read(&vmo_2, 0, payload.len()).await, payload);
    drop(vmo_2);

    assert_eq!(
        env.get_vmo(fscrypt_file_id, fio::VmoFlags::EXECUTE).await,
        Err(zx::Status::NOT_SUPPORTED)
    );
    assert_eq!(
        env.get_vmo(env.store.root_directory_object_id(), fio::VmoFlags::READ).await,
        Err(zx::Status::NOT_SUPPORTED)
    );
    assert_eq!(env.get_vmo(999_999, fio::VmoFlags::READ).await, Err(zx::Status::NOT_FOUND));

    env.close().await;
}

fn wire_tx(mutations: Vec<Mutation>) -> WireTransaction {
    WireTransaction { flags: WireTransactionFlags::empty(), mutations }
}

fn borrowed_tx(mutations: Vec<Mutation>) -> WireTransaction {
    WireTransaction { flags: WireTransactionFlags::BORROW_METADATA, mutations }
}

async fn wait_until<F, Fut>(mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = fasync::MonotonicInstant::after(zx::MonotonicDuration::from_seconds(30));
    while !predicate().await {
        assert!(fasync::MonotonicInstant::now() < deadline, "wait_until timed out after 30s");
        fasync::Timer::new(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_millis(5)))
            .await;
    }
}

async fn stream_write(vmo: &zx::Vmo, offset: u64, data: &[u8]) {
    let stream =
        zx::Stream::create(zx::StreamOptions::MODE_READ | zx::StreamOptions::MODE_WRITE, vmo, 0)
            .unwrap();
    let bytes = data.to_vec();
    fuchsia_async::unblock(move || {
        stream.write_at(zx::StreamWriteOptions::empty(), offset, &bytes).unwrap();
    })
    .await;
}

async fn stream_read(vmo: &zx::Vmo, offset: u64, len: usize) -> Vec<u8> {
    let stream = zx::Stream::create(zx::StreamOptions::MODE_READ, vmo, 0).unwrap();
    fuchsia_async::unblock(move || {
        stream.read_at_to_vec(zx::StreamReadOptions::empty(), offset, len).unwrap()
    })
    .await
}

async fn layers_contain_key(
    layers: &[ffxfs::LayerFile],
    block_size: BlockSize,
    key: &ObjectKey,
) -> bool {
    for layer_file in layers {
        let vmo = layer_file.vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let lease = layer_file.lease.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        // SAFETY: Layer VMOs returned by `get_layer_set` are immutable persistent layer files.
        let vmo_obj = Arc::new(
            unsafe { VmoLayerObject::new(vmo, lease, layer_file.object_id, block_size) }.unwrap(),
        );
        let layer: Arc<SyncPersistentLayer<ObjectKey, ObjectValue>> =
            SyncPersistentLayer::open(vmo_obj).unwrap();
        if layer.seek(Bound::Included(key)).await.unwrap().get().map(|i| i.key) == Some(key) {
            return true;
        }
    }
    false
}

pub(crate) struct RemoteVolumeClient {
    pub(crate) writer: Arc<Mutex<FifoWriter<WireCommand>>>,
    pub(crate) proxy: ffxfs::RemoteVolumeProxy,
    pub(crate) fifo_vmo: zx::Vmo,
    id_pool: Mutex<VecDeque<u64>>,
    pub(crate) root_dir_id: u64,
    pub(crate) graveyard_dir_id: u64,
}

impl RemoteVolumeClient {
    pub(crate) fn from_volume_info(
        proxy: ffxfs::RemoteVolumeProxy,
        info: ffxfs::VolumeInfo,
    ) -> Self {
        let writer_vmo = info.fifo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let writer = FifoWriter::<WireCommand>::new(writer_vmo, info.fifo_capacity_slots).unwrap();
        Self {
            writer: Arc::new(Mutex::new(writer)),
            proxy,
            fifo_vmo: info.fifo,
            id_pool: Mutex::new(VecDeque::new()),
            root_dir_id: info.root_directory_object_id,
            graveyard_dir_id: info.graveyard_directory_object_id,
        }
    }

    pub(crate) async fn alloc_object_ids(&self, count: u32) -> Result<Vec<u64>, zx::Status> {
        self.proxy
            .allocate_object_ids(count)
            .await
            .expect("allocate_object_ids FIDL")
            .map_err(zx::Status::err_from_raw)
    }

    pub(crate) async fn alloc_object_id(&self) -> u64 {
        if let Some(id) = self.id_pool.lock().pop_front() {
            return id;
        }
        let batch = self.alloc_object_ids(TEST_ID_BATCH_SIZE).await.unwrap();
        let mut pool = self.id_pool.lock();
        pool.extend(batch);
        pool.pop_front().unwrap()
    }

    pub(crate) async fn wait_for_closed_signal(&self) {
        fasync::OnSignals::new(&self.fifo_vmo, FIFO_CLOSED_SIGNAL)
            .await
            .expect("OnSignals FIFO_CLOSED_SIGNAL failed");
    }

    fn write_cmd(&self, cmd: &WireCommand) -> Result<CommitResult, FifoError> {
        self.writer.lock().write_transaction(cmd)
    }

    pub(crate) fn write_tx(&self, tx: &WireTransaction) -> Result<CommitResult, FifoError> {
        self.write_cmd(&WireCommand::Transaction(tx.clone()))
    }

    fn write_purge(&self, object_id: u64) -> Result<CommitResult, FifoError> {
        self.write_cmd(&WireCommand::Purge { object_id, attribute_id: None })
    }

    fn write_purge_attr(
        &self,
        object_id: u64,
        attribute_id: AttributeId,
    ) -> Result<CommitResult, FifoError> {
        self.write_cmd(&WireCommand::Purge { object_id, attribute_id: Some(attribute_id) })
    }

    pub(crate) async fn get_vmo(
        &self,
        object_id: u64,
        flags: fio::VmoFlags,
    ) -> Result<zx::Vmo, zx::Status> {
        self.proxy
            .get_backing_memory(object_id, flags)
            .await
            .expect("get_backing_memory FIDL")
            .map_err(zx::Status::err_from_raw)
    }

    async fn write_xattr(&self, object_id: u64, value: &[u8]) -> Result<AttributeId, zx::Status> {
        self.proxy
            .write_attribute(object_id, ffxfs::AttributeTarget::NewExtendedAttribute, value)
            .await
            .expect("write_attribute FIDL")
            .map(AttributeId)
            .map_err(zx::Status::err_from_raw)
    }

    async fn write_symlink_data(
        &self,
        object_id: u64,
        value: &[u8],
    ) -> Result<AttributeId, zx::Status> {
        self.proxy
            .write_attribute(object_id, ffxfs::AttributeTarget::Data, value)
            .await
            .expect("write_attribute FIDL")
            .map(AttributeId)
            .map_err(zx::Status::err_from_raw)
    }

    async fn read_attr(
        &self,
        object_id: u64,
        attribute_id: AttributeId,
    ) -> Result<Vec<u8>, zx::Status> {
        self.proxy
            .read_attribute(object_id, attribute_id.raw())
            .await
            .expect("read_attribute FIDL")
            .map_err(zx::Status::err_from_raw)
    }

    async fn sync_with_mode(
        &self,
        object_id: u64,
        mode: ffxfs::SyncMode,
    ) -> Result<(), zx::Status> {
        self.proxy.sync(object_id, mode).await.expect("sync FIDL").map_err(zx::Status::err_from_raw)
    }

    async fn sync(&self, object_id: u64) -> Result<(), zx::Status> {
        self.sync_with_mode(object_id, ffxfs::SyncMode::Full).await
    }

    async fn sync_data_only(&self, object_id: u64) -> Result<(), zx::Status> {
        self.sync_with_mode(object_id, ffxfs::SyncMode::DataOnly).await
    }

    async fn write_file_bytes(&self, object_id: u64, data: &[u8]) {
        let vmo =
            self.get_vmo(object_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        stream_write(&vmo, 0, data).await;
    }

    async fn write_file_bytes_and_sync(&self, object_id: u64, data: &[u8]) {
        self.write_file_bytes(object_id, data).await;
        self.sync(object_id).await.unwrap();
    }

    async fn write_cmd_blocking(
        writer: Arc<Mutex<FifoWriter<WireCommand>>>,
        cmd: WireCommand,
    ) -> Result<CommitResult, FifoError> {
        loop {
            let res = writer.lock().write_transaction(&cmd);
            match res {
                Ok(r) => return Ok(r),
                Err(FifoError::Full) => {
                    let w = writer.clone();
                    fuchsia_async::unblock(move || FifoWriter::wait_for_room(&w)).await?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(crate) async fn make_create_encrypted_file_tx(
        &self,
        crypt: &dyn Crypt,
        file_id: u64,
        name: &str,
    ) -> WireTransaction {
        let (fxfs_key, _unwrapped) =
            crypt.create_key(file_id, KeyPurpose::Data).await.expect("create_key failed");
        let mut tx = self.make_create_file_tx(file_id, name);
        tx.mutations.insert(
            1,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(file_id),
                ObjectValue::keys(vec![(VOLUME_DATA_KEY_ID, EncryptionKey::Fxfs(fxfs_key))].into()),
            ),
        );
        tx
    }

    fn make_create_file_tx(&self, file_id: u64, name: &str) -> WireTransaction {
        wire_tx(vec![
            Mutation::insert_object(
                ObjectKey::object(file_id),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(file_id, AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::Attribute { size: 0, has_overwrite_extents: false },
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::child(self.root_dir_id, name, DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: file_id,
                    object_descriptor: ObjectDescriptor::File,
                }),
            ),
        ])
    }

    fn make_create_tmpfile_tx(&self, file_id: u64) -> WireTransaction {
        wire_tx(vec![
            Mutation::insert_object(
                ObjectKey::object(file_id),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(file_id, AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::Attribute { size: 0, has_overwrite_extents: false },
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(self.graveyard_dir_id, file_id),
                ObjectValue::Some,
            ),
        ])
    }

    fn make_unlink_file_tx(&self, file_id: u64, name: &str) -> WireTransaction {
        borrowed_tx(vec![
            Mutation::replace_or_insert_object(
                ObjectKey::child(self.root_dir_id, name, DirType::Normal),
                ObjectValue::None,
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(self.graveyard_dir_id, file_id),
                ObjectValue::Some,
            ),
        ])
    }

    fn make_update_attributes_tx(&self, file_id: u64) -> WireTransaction {
        borrowed_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::object(file_id),
            ObjectValue::Object {
                kind: ObjectKind::File { refs: 1 },
                attributes: ObjectAttributes {
                    creation_time: Timestamp::now(),
                    modification_time: Timestamp::now(),
                    ..Default::default()
                },
                legacy_allocated_size: 0,
            },
        )])
    }
}

async fn assert_lsm_invariants(store: &ObjectStore) {
    let layer_set = store.tree().layer_set();
    let mut merger = layer_set.merger();
    let mut iter = merger.query(Query::FullScan).await.unwrap();
    while let Some(item) = iter.get() {
        let target_id = match (&item.key.data, item.value) {
            (
                ObjectKeyData::Child { .. }
                | ObjectKeyData::CasefoldChild { .. }
                | ObjectKeyData::EncryptedChild(_)
                | ObjectKeyData::EncryptedCasefoldChild(_),
                ObjectValue::Child(child),
            ) => Some(child.object_id),
            (ObjectKeyData::GraveyardEntry { object_id }, ObjectValue::Some) => Some(*object_id),
            _ => None,
        };
        if let Some(target_id) = target_id {
            let target_obj = store.tree().find(&ObjectKey::object(target_id)).await.unwrap();
            assert!(
                target_obj.is_some_and(|i| !matches!(i.value, ObjectValue::None)),
                "LSM invariant violated: {:?} points to missing object {target_id}",
                item.key
            );
        }
        iter.advance().await.unwrap();
    }
}

#[derive(Clone, Copy, Debug)]
enum TestVolumeMode {
    Unencrypted,
    Encrypted,
}

async fn attach_remote_volume(
    store: Arc<ObjectStore>,
    fifo: Option<(u32, u64)>,
    crypt: Option<Arc<dyn Crypt>>,
    start_consumer: bool,
) -> (Arc<FxRemoteVolume>, RemoteVolumeClient) {
    attach_remote_volume_with_unmount(store, None, fifo, crypt, start_consumer).await
}

async fn attach_remote_volume_with_unmount(
    store: Arc<ObjectStore>,
    unmount_fn: Option<UnmountFn>,
    fifo: Option<(u32, u64)>,
    crypt: Option<Arc<dyn Crypt>>,
    start_consumer: bool,
) -> (Arc<FxRemoteVolume>, RemoteVolumeClient) {
    if let Some(crypt) = &crypt
        && store.is_locked()
    {
        store.unlock(crypt.clone()).await.unwrap();
    }
    let remote_vol = match fifo {
        Some((slots, credits)) => {
            FxRemoteVolume::new_with_fifo(store.clone(), unmount_fn, slots, credits).unwrap()
        }
        None => FxRemoteVolume::new(store.clone(), unmount_fn).unwrap(),
    };
    let (client_proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
    if start_consumer {
        remote_vol.serve(server_end.into_stream());
    } else {
        let rv = remote_vol.clone();
        remote_vol.scope.spawn(async move {
            rv.handle_requests(server_end.into_stream()).await;
        });
    }
    let info = remote_vol.volume_info().unwrap();
    let client = RemoteVolumeClient::from_volume_info(client_proxy, info);
    (remote_vol, client)
}

struct TestEnv {
    fs: OpenFxFilesystem,
    mapper: Option<DeviceMapper>,
    store: Arc<ObjectStore>,
    root_dir: Directory<ObjectStore>,
    remote_vol: Arc<FxRemoteVolume>,
    proxy: ffxfs::RemoteVolumeProxy,
    client: RemoteVolumeClient,
    crypt: Option<Arc<CryptBase>>,
}

impl TestEnv {
    async fn new() -> Self {
        Self::with_mode(TestVolumeMode::Unencrypted).await
    }

    async fn new_with_driver_pager() -> Self {
        let (fs, mapper) = format_test_fs_with_driver_pager(32768).await;
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store =
            root_vol.new_volume("remote_test_vol", NewChildStoreOptions::default()).await.unwrap();
        let mut env = Self::from_store_with_config(
            fs,
            store,
            None,
            Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
            true,
        )
        .await;
        env.mapper = Some(mapper);
        env
    }

    async fn new_encrypted() -> Self {
        Self::with_mode(TestVolumeMode::Encrypted).await
    }

    async fn with_fifo(capacity_slots: u32, initial_credits: u64) -> Self {
        Self::with_config(
            TestVolumeMode::Unencrypted,
            32768,
            Some((capacity_slots, initial_credits)),
            true,
        )
        .await
    }

    async fn with_mode(mode: TestVolumeMode) -> Self {
        Self::with_config(mode, 32768, Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)), true).await
    }

    async fn with_config(
        mode: TestVolumeMode,
        blocks: u64,
        fifo: Option<(u32, u64)>,
        start_consumer: bool,
    ) -> Self {
        let device = DeviceHolder::new(FakeDevice::new(blocks, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let (crypt, store_opts) = match mode {
            TestVolumeMode::Unencrypted => (None, NewChildStoreOptions::default()),
            TestVolumeMode::Encrypted => {
                let crypt = Arc::new(new_insecure_crypt());
                let opts = NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                (Some(crypt), opts)
            }
        };
        let store = root_vol.new_volume("remote_test_vol", store_opts).await.unwrap();
        Self::from_store_with_config(fs, store, crypt, fifo, start_consumer).await
    }

    async fn from_store(
        fs: OpenFxFilesystem,
        store: Arc<ObjectStore>,
        crypt: Option<Arc<CryptBase>>,
    ) -> Self {
        Self::from_store_with_config(fs, store, crypt, None, true).await
    }

    async fn from_store_with_config(
        fs: OpenFxFilesystem,
        store: Arc<ObjectStore>,
        crypt: Option<Arc<CryptBase>>,
        fifo: Option<(u32, u64)>,
        start_consumer: bool,
    ) -> Self {
        let root_dir = Directory::open(&store, store.root_directory_object_id()).await.unwrap();
        let (remote_vol, client) = attach_remote_volume(
            store.clone(),
            fifo,
            crypt.clone().map(|c| c as Arc<dyn Crypt>),
            start_consumer,
        )
        .await;
        let proxy = client.proxy.clone();
        Self { fs, mapper: None, store, root_dir, remote_vol, proxy, client, crypt }
    }

    async fn root_txn(&self) -> fxfs::object_store::transaction::Transaction<'_> {
        self.store
            .new_transaction(
                lock_keys![LockKey::object(
                    self.store.store_object_id(),
                    self.root_dir.object_id(),
                )],
                Options::default(),
            )
            .await
            .unwrap()
    }

    async fn create_file(&self, name: &str) -> u64 {
        let mut txn = self.root_txn().await;
        let oid = self.root_dir.create_child_file(&mut txn, name).await.unwrap().object_id();
        txn.commit().await.unwrap();
        oid
    }

    async fn create_dir(&self, name: &str) -> u64 {
        let mut txn = self.root_txn().await;
        let oid = self.root_dir.create_child_dir(&mut txn, name).await.unwrap().object_id();
        txn.commit().await.unwrap();
        oid
    }

    async fn create_symlink(&self, name: &str, target: &[u8]) -> u64 {
        let mut txn = self.root_txn().await;
        let oid = self.root_dir.create_symlink(&mut txn, target, name).await.unwrap();
        txn.commit().await.unwrap();
        oid
    }

    /// Stages a graveyarded `NonInlineSymlink` with an empty `AttributeId::DATA`. If
    /// `fscrypt_wrapping_key_id` is `Some`, creates and attaches an `FSCRYPT_KEY_ID` symlink
    /// key and returns its cipher so callers can encrypt a target payload.
    async fn stage_non_inline_symlink(
        &self,
        fscrypt_wrapping_key_id: Option<[u8; 16]>,
    ) -> (u64, Option<Arc<dyn fxfs_crypto::Cipher>>) {
        let oid = {
            let mut dummy_txn = self.root_txn().await;
            self.root_dir.create_symlink(&mut dummy_txn, b"x", "__alloc_id").await.unwrap()
        };
        let store_id = self.store.store_object_id();
        let graveyard_dir_id = self.store.graveyard_directory_object_id();
        let mut txn = self
            .store
            .new_transaction(
                lock_keys![LockKey::object(store_id, graveyard_dir_id)],
                Options::default(),
            )
            .await
            .unwrap();
        let now = Timestamp::now();
        txn.add(
            store_id,
            Mutation::insert_object(
                ObjectKey::object(oid),
                ObjectValue::non_inline_symlink(now, now, None),
            ),
        );
        txn.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(oid, AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::attribute(0, false),
            ),
        );
        txn.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(graveyard_dir_id, oid),
                ObjectValue::Some,
            ),
        );
        let cipher = if let Some(wrapping_key_id) = fscrypt_wrapping_key_id {
            let crypt = self.crypt.as_ref().expect("fscrypt requires encrypted store");
            let (key, unwrapped) = <_ as Crypt>::create_key_with_id(
                &**crypt,
                oid,
                wrapping_key_id,
                ObjectType::Symlink,
                fio::FscryptPolicyFlags::empty(),
                fio::FscryptFilenamesMode::Aes256Cts,
            )
            .await
            .unwrap();
            let cipher = key_to_cipher(&key, &unwrapped).unwrap();
            txn.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::keys(oid),
                    ObjectValue::keys(vec![(FSCRYPT_KEY_ID, key)].into()),
                ),
            );
            Some(cipher)
        } else {
            None
        };
        txn.commit().await.unwrap();
        (oid, cipher)
    }

    async fn get_vmo(&self, object_id: u64, flags: fio::VmoFlags) -> Result<zx::Vmo, zx::Status> {
        self.client.get_vmo(object_id, flags).await
    }

    async fn write_xattr(&self, object_id: u64, value: &[u8]) -> Result<AttributeId, zx::Status> {
        self.client.write_xattr(object_id, value).await
    }

    async fn write_symlink_data(
        &self,
        object_id: u64,
        value: &[u8],
    ) -> Result<AttributeId, zx::Status> {
        self.client.write_symlink_data(object_id, value).await
    }

    async fn read_attr(
        &self,
        object_id: u64,
        attribute_id: AttributeId,
    ) -> Result<Vec<u8>, zx::Status> {
        self.client.read_attr(object_id, attribute_id).await
    }

    async fn sync_data_only(&self, object_id: u64) -> Result<(), zx::Status> {
        self.client.sync_data_only(object_id).await
    }

    async fn sync(&self, object_id: u64) -> Result<(), zx::Status> {
        self.client.sync(object_id).await
    }

    async fn write_file_bytes(&self, object_id: u64, data: &[u8]) {
        self.client.write_file_bytes(object_id, data).await;
    }

    async fn write_file_bytes_and_sync(&self, object_id: u64, data: &[u8]) {
        self.client.write_file_bytes_and_sync(object_id, data).await;
    }

    async fn wait_object_exists(&self, id: u64) {
        wait_until(|| async {
            self.store.tree().find(&ObjectKey::object(id)).await.unwrap().is_some()
        })
        .await;
    }

    async fn wait_object_missing(&self, id: u64) {
        wait_until(|| async {
            self.store.tree().find(&ObjectKey::object(id)).await.unwrap().is_none()
                && !self.remote_vol.node_cache.is_purging(id)
        })
        .await;
    }

    /// Terminates the current `FxRemoteVolume` and attaches a fresh FIFO on `self.store`.
    async fn reattach(&mut self) {
        self.remote_vol.terminate().await;
        (self.remote_vol, self.client) = attach_remote_volume(
            self.store.clone(),
            Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
            self.crypt.clone().map(|c| c as Arc<dyn Crypt>),
            true,
        )
        .await;
        self.proxy = self.client.proxy.clone();
    }

    /// Submits `bad_cmd`, verifies the FIFO closes and rejects further writes, then terminates
    /// the closed `FxRemoteVolume` and attaches a fresh FIFO on `self.store`.
    async fn reject_cmd(&mut self, label: &str, bad_cmd: &WireCommand) {
        self.client.write_cmd(bad_cmd).unwrap_or_else(|e| panic!("{label}: write_cmd: {e:?}"));
        self.client.wait_for_closed_signal().await;
        assert!(self.remote_vol.is_closed(), "{label}: expected FIFO closed");
        assert!(self.client.writer.lock().is_closed(), "{label}: expected writer closed");
        assert_eq!(self.client.alloc_object_ids(1).await, Err(zx::Status::BAD_STATE), "{label}");
        let after = self.client.make_create_file_tx(1, "after_close");
        assert_eq!(self.client.write_tx(&after), Err(FifoError::BadState), "{label}");
        self.reattach().await;
    }

    async fn reject_tx(&mut self, label: &str, bad_tx: WireTransaction) {
        self.reject_cmd(label, &WireCommand::Transaction(bad_tx)).await;
    }

    async fn close(self) {
        let _ = self.client.proxy.close().await;
        self.remote_vol.wait().await;
        let _ = self.fs.close().await;
        if let Some(mapper) = self.mapper {
            mapper.close().await;
        }
    }

    async fn close_and_fsck(self) {
        let _ = self.client.proxy.close().await;
        self.remote_vol.wait().await;
        let opts = fsck::FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck::fsck_with_options(self.fs.clone(), &opts).await.expect("fsck failed");
        fsck::fsck_volume_with_options(
            &self.fs,
            &opts,
            self.store.store_object_id(),
            self.crypt.map(|c| c as Arc<dyn Crypt>),
        )
        .await
        .expect("fsck_volume failed");
        self.fs.close().await.unwrap();
        if let Some(mapper) = self.mapper {
            mapper.close().await;
        }
    }

    async fn close_and_take_device(self) -> (DeviceHolder, u64, Option<Arc<dyn Crypt>>) {
        let store_id = self.store.store_object_id();
        self.proxy.close().await.unwrap().unwrap();
        self.remote_vol.wait().await;
        let Self { fs, mapper, store, root_dir, remote_vol, proxy, client, crypt } = self;
        drop((client, proxy, remote_vol, root_dir, store));
        fs.close().await.unwrap();
        if let Some(mapper) = mapper {
            mapper.close().await;
        }
        (fs.take_device().await, store_id, crypt.map(|c| c as Arc<dyn Crypt>))
    }
}

#[fuchsia::test]
async fn test_get_layer_set_requires_vmo_backed_layers_and_rejects_missing_handle() {
    // Without a `DriverPager`, persistent layers have no backing VMO and `get_layer_set` fails
    // with `FxfsError::NotSupported`.
    {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = FxFilesystemBuilder::new().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("no_pager_vol", Default::default()).await.unwrap();
        store.flush().await.expect("flush failed");

        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let err = remote_vol.get_layer_set().await.expect_err("expected NotSupported error");
        assert!(FxfsError::NotSupported.matches(&err), "unexpected error: {err:?}");

        remote_vol.terminate().await;
        drop((remote_vol, store, root_vol));
        fs.close().await.unwrap();
    }

    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("paged_layers_vol", Default::default()).await.unwrap();
    let oid = store.root_directory_object_id();

    let key = ObjectKey::extended_attribute(oid, b"user.test".to_vec());
    let expected_value = b"hello_layer_vmo".to_vec();
    let mut txn = store
        .new_transaction(
            lock_keys![LockKey::object(store.store_object_id(), oid)],
            Options::default(),
        )
        .await
        .unwrap();
    txn.add(
        store.store_object_id(),
        Mutation::replace_or_insert_object(
            key.clone(),
            ObjectValue::inline_extended_attribute(expected_value.clone()),
        ),
    );
    txn.commit().await.unwrap();
    store.flush().await.expect("flush failed");

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    let layer_set = remote_vol.get_layer_set().await.expect("get_layer_set failed");
    assert_eq!(layer_set.layers.len(), 1);
    let layer_file = layer_set.layers.into_iter().next().unwrap();

    let rights = layer_file.vmo.basic_info().unwrap().rights;
    assert!(!rights.contains(zx::Rights::WRITE));
    assert!(!rights.contains(zx::Rights::SIGNAL));
    assert!(rights.contains(zx::Rights::WAIT));
    let lease_rights = layer_file.lease.basic_info().unwrap().rights;
    assert!(!lease_rights.contains(zx::Rights::SIGNAL));
    assert!(!lease_rights.contains(zx::Rights::SIGNAL_PEER));

    let vmo_obj = Arc::new(
        // SAFETY: `get_layer_set` returns read-only handles to immutable persistent layer
        // files whose contents are never mutated while mapped.
        unsafe {
            VmoLayerObject::new(
                layer_file.vmo,
                layer_file.lease,
                layer_file.object_id,
                fs.block_size(),
            )
        }
        .unwrap(),
    );
    let persistent_layer: Arc<SyncPersistentLayer<ObjectKey, ObjectValue>> =
        SyncPersistentLayer::open(vmo_obj.clone()).expect("SyncPersistentLayer::open failed");
    let iter = persistent_layer.seek(Bound::Included(&key)).await.unwrap();
    let item = iter.get().expect("missing xattr in layer VMO");
    assert_eq!(item.key, &key);
    assert_eq!(item.value, &ObjectValue::inline_extended_attribute(expected_value));

    // Verify mapper I/O error signals (`USER_0`) on the backing layer VMO remain visible on
    // the duplicated handle returned by `get_layer_set`.
    assert!(!vmo_obj.has_io_error());
    let backing_layers = store.tree().immutable_layer_set();
    let backing_vmo = backing_layers
        .layers
        .first()
        .and_then(|layer| layer.handle())
        .and_then(|handle| handle.get_vmo())
        .expect("missing backing layer VMO");
    backing_vmo.signal(zx::Signals::empty(), zx::Signals::USER_0).unwrap();
    assert!(vmo_obj.has_io_error());

    // An in-memory `SkipListLayer` (`handle() == None`) in `immutable_layer_set()` fails with
    // `FxfsError::Inconsistent`.
    store.tree().seal();
    let err = remote_vol.get_layer_set().await.expect_err("expected Inconsistent error");
    assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");

    remote_vol.terminate().await;
    fs.close().await.unwrap();
}

#[fuchsia::test(threads = 4)]
async fn test_attribute_rpcs_and_validation() {
    // Part A: Unencrypted volume - WriteAttribute & ReadAttribute across out-of-line xattrs
    // (File, Directory, root_dir, Symlink, NonInlineSymlink) and NonInlineSymlink DATA +
    // input validation.
    {
        let env = TestEnv::new().await;
        let file_id = env.create_file("xattr_file").await;
        let dir_id = env.create_dir("xattr_dir").await;
        let sym_id = env.create_symlink("xattr_sym", b"target").await;
        let non_inline_sym_id = env.create_symlink("non_inline_sym", &[b'x'; 1024]).await;
        let root_dir_id = env.store.root_directory_object_id();

        for (idx, oid) in
            [file_id, dir_id, root_dir_id, sym_id, non_inline_sym_id].into_iter().enumerate()
        {
            let payload: Vec<u8> = (0..(MAX_INLINE_XATTR_SIZE + 5123))
                .map(|i| ((i + idx * 17) & 0xff) as u8)
                .collect();
            let attr_id = env
                .write_xattr(oid, &payload)
                .await
                .expect("write_attribute(NewExtendedAttribute) must succeed");
            assert!(attr_id.is_xattr());
            assert_eq!(
                env.read_attr(oid, attr_id).await.expect("read_attribute must succeed"),
                payload
            );

            // A second staged attribute on the same object allocates a distinct xattr ID.
            let attr_id2 = env
                .write_xattr(oid, &[])
                .await
                .expect("empty write_attribute(NewExtendedAttribute) must succeed");
            assert!(attr_id2.is_xattr());
            assert_ne!(attr_id2, attr_id);
            assert_eq!(env.read_attr(oid, attr_id2).await.unwrap(), Vec::<u8>::new());
        }

        // Maximum-size extended attribute payload succeeds and round-trips cleanly.
        let max_payload = vec![0x5c; MAX_XATTR_VALUE_SIZE];
        let max_attr_id = env
            .write_xattr(file_id, &max_payload)
            .await
            .expect("max-size write_attribute(NewExtendedAttribute) must succeed");
        assert_eq!(env.read_attr(file_id, max_attr_id).await.unwrap(), max_payload);

        // Unencrypted NonInlineSymlink: stage -> WriteAttribute(Data) -> ReadAttribute(DATA)
        // + read_symlink + write-once + link -> BAD_STATE.
        let (staged_sym_id, _) = env.stage_non_inline_symlink(None).await;
        assert_eq!(env.write_symlink_data(staged_sym_id, &[]).await, Err(zx::Status::INVALID_ARGS));
        assert_eq!(
            env.write_symlink_data(staged_sym_id, &vec![b'a'; fxfs_crypto::MAX_SYMLINK_LEN + 1])
                .await,
            Err(zx::Status::BAD_PATH)
        );
        let max_sym_target = vec![b's'; fxfs_crypto::MAX_SYMLINK_LEN];
        assert_eq!(
            env.write_symlink_data(staged_sym_id, &max_sym_target)
                .await
                .expect("write_attribute(Data) on staged NonInlineSymlink must succeed"),
            AttributeId::DATA
        );
        assert_eq!(env.read_attr(staged_sym_id, AttributeId::DATA).await.unwrap(), max_sym_target);
        assert_eq!(env.store.read_symlink(staged_sym_id).await.unwrap(), max_sym_target);
        // Second write to an already-populated staged NonInlineSymlink fails.
        assert_eq!(
            env.write_symlink_data(staged_sym_id, b"overwrite").await,
            Err(zx::Status::ALREADY_EXISTS)
        );
        // Link the symlink and clear GraveyardEntry; ReadAttribute still works, WriteAttribute
        // fails with BAD_STATE.
        {
            let store_id = env.store.store_object_id();
            let graveyard_dir_id = env.store.graveyard_directory_object_id();
            let mut txn = env
                .store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store_id, root_dir_id),
                        LockKey::object(store_id, graveyard_dir_id),
                        LockKey::object(store_id, staged_sym_id),
                    ],
                    Options::default(),
                )
                .await
                .unwrap();
            txn.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::child(root_dir_id, "staged_max_sym", DirType::Normal),
                    ObjectValue::child(staged_sym_id, ObjectDescriptor::Symlink),
                ),
            );
            txn.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_entry(graveyard_dir_id, staged_sym_id),
                    ObjectValue::None,
                ),
            );
            txn.commit().await.unwrap();
        }
        assert_eq!(
            env.write_symlink_data(staged_sym_id, b"after_link").await,
            Err(zx::Status::BAD_STATE)
        );
        assert_eq!(env.read_attr(staged_sym_id, AttributeId::DATA).await.unwrap(), max_sym_target);

        // Already-linked NonInlineSymlink allows ReadAttribute(DATA) and rejects
        // WriteAttribute(Data).
        assert_eq!(
            env.read_attr(non_inline_sym_id, AttributeId::DATA).await.unwrap(),
            vec![b'x'; 1024]
        );
        assert_eq!(
            env.write_symlink_data(non_inline_sym_id, b"nope").await,
            Err(zx::Status::BAD_STATE)
        );

        // Non-NonInlineSymlink objects reject both WriteAttribute(Data) and
        // ReadAttribute(DATA).
        for non_spilled_oid in [file_id, dir_id, root_dir_id, sym_id] {
            assert_eq!(
                env.write_symlink_data(non_spilled_oid, b"bad").await,
                Err(zx::Status::NOT_SUPPORTED)
            );
            assert_eq!(
                env.read_attr(non_spilled_oid, AttributeId::DATA).await,
                Err(zx::Status::NOT_SUPPORTED)
            );
        }

        // Invalid attribute IDs are rejected by ReadAttribute.
        for bad_attr in [
            AttributeId(1),
            AttributeId::FSVERITY_MERKLE,
            AttributeId::PROFILE_RECORDING,
            AttributeId::XATTR_RANGE_END,
            AttributeId(u64::MAX),
        ] {
            assert_eq!(env.read_attr(file_id, bad_attr).await, Err(zx::Status::INVALID_ARGS));
        }
        // Non-existent xattr attribute ID on an existing object returns NOT_FOUND.
        assert_eq!(
            env.read_attr(file_id, AttributeId(AttributeId::XATTR_RANGE_END.raw() - 1)).await,
            Err(zx::Status::NOT_FOUND)
        );

        // Non-file objects reject GetBackingMemory, Truncate, Allocate, and EnableVerity.
        for non_file_oid in [dir_id, sym_id, non_inline_sym_id] {
            assert_eq!(
                env.get_vmo(non_file_oid, fio::VmoFlags::READ).await,
                Err(zx::Status::NOT_SUPPORTED)
            );
            assert_eq!(
                env.proxy.truncate(non_file_oid, 0).await.unwrap(),
                Err(zx::Status::NOT_SUPPORTED.into_raw())
            );
            assert_eq!(
                env.proxy
                    .allocate(non_file_oid, 0, 4096, fio::AllocateMode::empty())
                    .await
                    .unwrap(),
                Err(zx::Status::NOT_SUPPORTED.into_raw())
            );
            assert_eq!(
                env.proxy
                    .enable_verity(non_file_oid, &fio::VerificationOptions::default())
                    .await
                    .unwrap(),
                Err(zx::Status::NOT_SUPPORTED.into_raw())
            );
        }
        let internal_dir_id = env.store.get_or_create_internal_directory_id().await.unwrap();
        let graveyard_dir_id = env.store.graveyard_directory_object_id();
        for bad_oid in [INVALID_OBJECT_ID, graveyard_dir_id, internal_dir_id] {
            assert_eq!(
                env.get_vmo(bad_oid, fio::VmoFlags::READ).await,
                Err(zx::Status::INVALID_ARGS)
            );
            assert_eq!(env.write_xattr(bad_oid, b"bad").await, Err(zx::Status::INVALID_ARGS));
            assert_eq!(
                env.write_symlink_data(bad_oid, b"bad").await,
                Err(zx::Status::INVALID_ARGS)
            );
            assert_eq!(
                env.read_attr(bad_oid, AttributeId::XATTR_RANGE_START).await,
                Err(zx::Status::INVALID_ARGS)
            );
            assert_eq!(
                env.read_attr(bad_oid, AttributeId::DATA).await,
                Err(zx::Status::INVALID_ARGS)
            );
            assert_eq!(
                env.proxy.truncate(bad_oid, 0).await.unwrap(),
                Err(zx::Status::INVALID_ARGS.into_raw())
            );
            assert_eq!(
                env.proxy.allocate(bad_oid, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
                Err(zx::Status::INVALID_ARGS.into_raw())
            );
            assert_eq!(
                env.proxy
                    .enable_verity(bad_oid, &fio::VerificationOptions::default())
                    .await
                    .unwrap(),
                Err(zx::Status::INVALID_ARGS.into_raw())
            );
            assert_eq!(env.sync(bad_oid).await, Err(zx::Status::INVALID_ARGS));
        }
        for (bad_flags, expected) in [
            (fio::VmoFlags::PRIVATE_CLONE | fio::VmoFlags::SHARED_BUFFER, zx::Status::INVALID_ARGS),
            (fio::VmoFlags::READ | fio::VmoFlags::EXECUTE, zx::Status::NOT_SUPPORTED),
        ] {
            assert_eq!(env.get_vmo(file_id, bad_flags).await, Err(expected));
        }
        assert!(matches!(
            env.proxy.get_backing_memory(file_id, fio::VmoFlags::from_bits_retain(1 << 31)).await,
            Err(fidl::Error::InvalidBitsValue)
        ));
        let missing_oid = 999_999;
        assert_eq!(env.get_vmo(missing_oid, fio::VmoFlags::READ).await, Err(zx::Status::NOT_FOUND));
        assert_eq!(env.write_xattr(missing_oid, b"missing").await, Err(zx::Status::NOT_FOUND));
        assert_eq!(
            env.write_symlink_data(missing_oid, b"missing").await,
            Err(zx::Status::NOT_FOUND)
        );
        assert_eq!(
            env.read_attr(missing_oid, AttributeId::XATTR_RANGE_START).await,
            Err(zx::Status::NOT_FOUND)
        );
        assert_eq!(env.read_attr(missing_oid, AttributeId::DATA).await, Err(zx::Status::NOT_FOUND));
        assert_eq!(
            env.proxy.truncate(missing_oid, 0).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );
        assert_eq!(
            env.proxy.allocate(missing_oid, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );
        assert_eq!(env.sync(missing_oid).await, Err(zx::Status::NOT_FOUND));
        assert_eq!(
            env.proxy
                .enable_verity(missing_oid, &fio::VerificationOptions::default())
                .await
                .unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );
        env.sync(dir_id).await.expect("Sync on directory must succeed");
        // Staged graveyarded xattrs and NonInlineSymlinks must pass strict fsck_volume.
        env.close_and_fsck().await;
    }

    // Part B: Encrypted volume - out-of-line xattr RPCs while DATA VMO is open, plus both
    // VOLUME_DATA_KEY_ID and FSCRYPT_KEY_ID NonInlineSymlink WriteAttribute/ReadAttribute.
    {
        let env = TestEnv::new_encrypted().await;
        let enc_file_id = env.create_file("enc_f").await;
        let root_dir_id = env.store.root_directory_object_id();

        let data_vmo = env
            .get_vmo(enc_file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .expect("encrypted DATA VMO open must succeed");
        stream_write(&data_vmo, 0, &[0x31; 4096]).await;

        for (idx, oid) in [enc_file_id, root_dir_id].into_iter().enumerate() {
            let payload = vec![(0xa0 + idx) as u8; MAX_INLINE_XATTR_SIZE + 4096];
            let attr_id = env
                .write_xattr(oid, &payload)
                .await
                .expect("encrypted write_attribute(NewExtendedAttribute) must succeed");
            assert_eq!(
                env.read_attr(oid, attr_id).await.expect("encrypted read_attribute must succeed"),
                payload
            );
        }

        // Standard encrypted (VOLUME_DATA_KEY_ID) NonInlineSymlink.
        let (vol_sym_id, _) = env.stage_non_inline_symlink(None).await;
        let vol_sym_target = vec![b'v'; 512];
        assert_eq!(
            env.write_symlink_data(vol_sym_id, &vol_sym_target)
                .await
                .expect("encrypted VOLUME_DATA_KEY_ID WriteAttribute(Data) must succeed"),
            AttributeId::DATA
        );
        assert_eq!(env.read_attr(vol_sym_id, AttributeId::DATA).await.unwrap(), vol_sym_target);
        assert_eq!(env.store.read_symlink(vol_sym_id).await.unwrap(), vol_sym_target);
        // Verify on-disk payload was actually encrypted with VOLUME_DATA_KEY_ID.
        let raw_vol_bytes = StoreObjectHandle::new(
            env.store.clone(),
            vol_sym_id,
            HandleOptions::default(),
            /* trace: */ false,
        )
        .read_raw_attr(AttributeId::DATA)
        .await
        .unwrap()
        .unwrap();
        assert_eq!(raw_vol_bytes.len(), vol_sym_target.len());
        assert_ne!(raw_vol_bytes.as_ref(), vol_sym_target.as_slice());

        // Fscrypt (FSCRYPT_KEY_ID) NonInlineSymlink: WriteAttribute stores raw ciphertext and
        // ReadAttribute returns raw ciphertext (even when the wrapping key is locked), while
        // ObjectStore::read_symlink decrypts it back to the original plaintext.
        const FSCRYPT_WRAPPING_KEY_ID: [u8; 16] = [0x42; 16];
        const FSCRYPT_RAW_KEY: [u8; 32] = [0xab; 32];
        env.crypt
            .as_ref()
            .unwrap()
            .add_wrapping_key(FSCRYPT_WRAPPING_KEY_ID, FSCRYPT_RAW_KEY)
            .unwrap();
        let (fscrypt_sym_id, fscrypt_cipher) =
            env.stage_non_inline_symlink(Some(FSCRYPT_WRAPPING_KEY_ID)).await;
        let fscrypt_plaintext = vec![b'f'; 600];
        let mut fscrypt_ciphertext = fscrypt_plaintext.clone();
        fscrypt_cipher.unwrap().encrypt_symlink(fscrypt_sym_id, &mut fscrypt_ciphertext).unwrap();
        assert_ne!(fscrypt_ciphertext, fscrypt_plaintext);
        assert_eq!(
            env.write_symlink_data(fscrypt_sym_id, &fscrypt_ciphertext)
                .await
                .expect("fscrypt WriteAttribute(Data) must succeed"),
            AttributeId::DATA
        );
        assert_eq!(
            env.read_attr(fscrypt_sym_id, AttributeId::DATA).await.unwrap(),
            fscrypt_ciphertext
        );
        assert_eq!(env.store.read_symlink(fscrypt_sym_id).await.unwrap(), fscrypt_plaintext);
        // Locking the fscrypt wrapping key must not prevent ReadAttribute from returning the
        // raw ciphertext.
        env.crypt.as_ref().unwrap().forget_wrapping_key(&FSCRYPT_WRAPPING_KEY_ID).unwrap();
        assert_eq!(
            env.read_attr(fscrypt_sym_id, AttributeId::DATA).await.unwrap(),
            fscrypt_ciphertext
        );
        // Re-add wrapping key for strict fsck_volume.
        env.crypt
            .as_ref()
            .unwrap()
            .add_wrapping_key(FSCRYPT_WRAPPING_KEY_ID, FSCRYPT_RAW_KEY)
            .unwrap();

        // Encrypted DATA VMO writes and reads remain intact after xattr handle drops.
        stream_write(&data_vmo, 4096, &[0x62; 4096]).await;
        drop(data_vmo);
        env.sync(enc_file_id).await.unwrap();
        let verify_vmo = env.get_vmo(enc_file_id, fio::VmoFlags::READ).await.unwrap();
        assert_eq!(stream_read(&verify_vmo, 0, 4096).await, vec![0x31; 4096]);
        assert_eq!(stream_read(&verify_vmo, 4096, 4096).await, vec![0x62; 4096]);
        drop(verify_vmo);

        env.close_and_fsck().await;
    }
}

#[fuchsia::test(threads = 4)]
async fn test_stateless_truncate_allocate_sync_and_dirty_vmo_retention() {
    let (device, store_id, file1_id, file2_id, file2_xattr_id) = {
        let env = TestEnv::new().await;
        let (file1_id, file2_id) = (env.create_file("f1").await, env.create_file("f2").await);

        // 1. Write 8 KiB to `file1`, drop VMO without `Sync` -> retained dirty; `Truncate` +
        // `Sync` flushes and evicts cleanly.
        env.write_file_bytes(file1_id, &[0x33; 8192]).await;
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file1_id) }).await;

        env.proxy.truncate(file1_id, 3000).await.unwrap().expect("truncate failed");
        env.sync(file1_id).await.expect("sync failed");
        assert!(!env.remote_vol.node_cache.contains_key(file1_id));
        {
            let vmo = env.get_vmo(file1_id, fio::VmoFlags::READ).await.unwrap();
            assert_eq!(vmo.get_stream_size().unwrap(), 3000);
            assert_eq!(stream_read(&vmo, 0, 4096).await, vec![0x33; 3000]);
        }

        // 2. `Allocate` rejects unsupported modes and oversized ranges without growing `file2`,
        // then valid `Allocate` grows stream size to 4096.
        for unsupported_mode in [
            fio::AllocateMode::KEEP_SIZE,
            fio::AllocateMode::PUNCH_HOLE | fio::AllocateMode::KEEP_SIZE,
            fio::AllocateMode::from_bits_retain(1 << 31),
        ] {
            assert_eq!(
                env.proxy.allocate(file2_id, 0, 4096, unsupported_mode).await.unwrap(),
                Err(zx::Status::NOT_SUPPORTED.into_raw())
            );
        }
        assert_eq!(
            env.proxy.allocate(file2_id, 0, 0, fio::AllocateMode::empty()).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            env.proxy.truncate(file2_id, MAX_FILE_SIZE + 1).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        for (offset, length) in [(MAX_FILE_SIZE, 4096u64), (MAX_FILE_SIZE - 4096, 8192u64)] {
            assert_eq!(
                env.proxy
                    .allocate(file2_id, offset, length, fio::AllocateMode::empty())
                    .await
                    .unwrap(),
                Err(zx::Status::FILE_BIG.into_raw())
            );
        }
        let vmo2 = env.get_vmo(file2_id, fio::VmoFlags::READ).await.unwrap();
        assert_eq!(vmo2.get_stream_size().unwrap(), 0);
        env.proxy
            .allocate(file2_id, 0, 4096, fio::AllocateMode::empty())
            .await
            .unwrap()
            .expect("empty AllocateMode within MAX_FILE_SIZE must succeed");
        assert_eq!(vmo2.get_stream_size().unwrap(), 4096);
        drop(vmo2);
        env.sync(file2_id).await.unwrap();

        // 3. `FxRemoteVolume::minimize_memory()` flushes dirty remote VMOs so closed entries
        // evict.
        {
            let fresh_id = env.create_file("f_min").await;
            env.write_file_bytes(fresh_id, &[0x55; 4096]).await;
            wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(fresh_id) }).await;
            env.remote_vol.minimize_memory().await;
            assert!(!env.remote_vol.node_cache.contains_key(fresh_id));
        }

        // 4. Write dirty data to `file2` without `Sync`, stage and adopt an xattr so it
        // survives the read-write remount, and verify clean `Close` flushes it.
        let file2_xattr_id = env.write_xattr(file2_id, &[0x99; 512]).await.unwrap();
        {
            let store_id = env.store.store_object_id();
            let mut tx = env
                .store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, file2_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            tx.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(file2_id, b"user.ro".to_vec()),
                    ObjectValue::extended_attribute(file2_xattr_id),
                ),
            );
            tx.add(
                store_id,
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_attribute_entry(
                        env.store.graveyard_directory_object_id(),
                        file2_id,
                        file2_xattr_id,
                    ),
                    ObjectValue::None,
                ),
            );
            tx.commit().await.unwrap();
        }
        env.write_file_bytes(file2_id, &[0x77; 4096]).await;
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file2_id) }).await;

        let (device, store_id, _) = env.close_and_take_device().await;
        (device, store_id, file1_id, file2_id, file2_xattr_id)
    };

    device.reopen(false);
    let fs = new_test_fs_builder().open(device).await.expect("reopen failed");
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
    let f1 = ObjectStore::open_object(&store, file1_id, HandleOptions::default()).await.unwrap();
    assert_eq!(f1.get_size(), 3000);
    assert_eq!(&*f1.read_bytes(0..3000).await.unwrap(), &[0x33; 3000][..]);
    let f2 = ObjectStore::open_object(&store, file2_id, HandleOptions::default()).await.unwrap();
    assert_eq!(f2.get_size(), 4096);
    assert_eq!(&*f2.read_bytes(0..4096).await.unwrap(), &[0x77; 4096][..]);
    drop((f1, f2, store, root_vol));
    fsck::fsck(fs.clone()).await.expect("fsck failed");
    fsck::fsck_volume(&fs, store_id, None).await.expect("fsck_volume failed");
    fs.close().await.unwrap();

    // 5. Reopen read-only and verify mutating RPCs fail with `ACCESS_DENIED` while read-only
    // opens, `ReadAttribute`, and `Sync` succeed.
    let device = fs.take_device().await;
    device.reopen(true);
    let ro_fs = new_test_fs_builder().read_only(true).open(device).await.unwrap();
    let ro_store = {
        let ro_root = root_volume(ro_fs.clone()).await.unwrap();
        ro_root.volume("remote_test_vol", StoreOptions::default()).await.unwrap()
    };
    let ro_env = TestEnv::from_store(ro_fs, ro_store, None).await;

    assert_eq!(
        ro_env.get_vmo(file2_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await,
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(ro_env.write_xattr(file2_id, &[0x11; 300]).await, Err(zx::Status::ACCESS_DENIED));
    assert_eq!(
        ro_env.write_symlink_data(file2_id, b"target").await,
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        ro_env.proxy.truncate(file2_id, 0).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    assert_eq!(
        ro_env.proxy.allocate(file2_id, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    assert_eq!(
        ro_env
            .proxy
            .enable_verity(
                file2_id,
                &fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![0; 8]),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    let ro_vmo = ro_env
        .get_vmo(file2_id, fio::VmoFlags::READ)
        .await
        .expect("read-only VMO on read-only FS must succeed");
    assert_eq!(stream_read(&ro_vmo, 0, 4096).await, vec![0x77; 4096]);
    drop(ro_vmo);
    assert_eq!(
        ro_env
            .read_attr(file2_id, file2_xattr_id)
            .await
            .expect("ReadAttribute on read-only FS must succeed"),
        vec![0x99; 512]
    );
    ro_env.sync(file2_id).await.expect("Sync on read-only FS must succeed");
    ro_env.proxy.close().await.unwrap().unwrap();
    ro_env.close().await;
}

#[fuchsia::test(threads = 4)]
async fn test_fsverity_verified_file_is_read_only_across_stateless_rpcs() {
    let env = TestEnv::new_with_driver_pager().await;
    let file_id = env.create_file("verity_file").await;

    let expected_data = vec![0x5a_u8; 4096];
    env.write_file_bytes(file_id, &expected_data).await;
    let verity_opts = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(vec![0x11; 8]),
        ..Default::default()
    };
    env.proxy.enable_verity(file_id, &verity_opts).await.unwrap().expect("enable_verity failed");
    assert_eq!(
        env.proxy.enable_verity(file_id, &verity_opts).await.unwrap(),
        Err(zx::Status::ALREADY_EXISTS.into_raw())
    );

    assert_eq!(
        env.get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await,
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        env.proxy.truncate(file_id, 0).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    assert_eq!(
        env.proxy.allocate(file_id, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );

    let ro_vmo = env
        .get_vmo(file_id, fio::VmoFlags::READ)
        .await
        .expect("read-only get_backing_memory on verified file must succeed");
    assert_eq!(
        zx::Stream::create(zx::StreamOptions::MODE_WRITE, &ro_vmo, 0),
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(stream_read(&ro_vmo, 0, expected_data.len()).await, expected_data);

    let clone_vmo = env
        .get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::PRIVATE_CLONE)
        .await
        .expect("PRIVATE_CLONE on verified file must succeed");
    clone_vmo.write(b"cow_local", 0).unwrap();
    assert_eq!(ro_vmo.read_to_vec::<u8>(0, 9).unwrap(), expected_data[..9]);

    drop((clone_vmo, ro_vmo));
    env.close().await;
}

#[fuchsia::test]
async fn test_concurrent_fidl_requests_do_not_head_of_line_block() {
    let env = TestEnv::new().await;
    let (slow_id, fast_id) =
        (env.create_file("slow_file").await, env.create_file("fast_file").await);

    let placeholder = match env.remote_vol.node_cache.get_or_reserve(slow_id).await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected placeholder for slow_id")
        }
    };

    let mut slow_fut = std::pin::pin!(env.proxy.get_backing_memory(slow_id, fio::VmoFlags::READ));
    assert!(futures::poll!(&mut slow_fut).is_pending());

    let fast_vmo = env
        .get_vmo(fast_id, fio::VmoFlags::READ)
        .await
        .expect("concurrent GetBackingMemory must not head-of-line block behind slow RPC");
    assert!(futures::poll!(&mut slow_fut).is_pending());
    drop(fast_vmo);

    drop(placeholder);
    let slow_vmo = slow_fut.await.unwrap().expect("slow GetBackingMemory should complete");
    drop(slow_vmo);
    env.close().await;
}

#[fuchsia::test(threads = 4)]
async fn test_close_and_terminate_drain_in_flight_rpcs() {
    // 1. `Close()` marks closing, stops admitting new RPCs, and waits for `request_scope` to
    // drain before triggering `unmount` / `terminate_storage`.
    {
        let env = TestEnv::new().await;
        let file_id = env.create_file("close_drain").await;
        let placeholder = match env.remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
                panic!("expected placeholder")
            }
        };

        let mut trunc_fut = std::pin::pin!(env.proxy.truncate(file_id, 1234));
        wait_until(|| async { env.remote_vol.node_cache.has_placeholder_waiter(file_id) }).await;

        let mut close_fut = std::pin::pin!(env.proxy.close());
        wait_until(|| async { env.remote_vol.closing.load(Ordering::Acquire) }).await;
        fasync::Timer::new(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20)))
            .await;

        assert!(futures::poll!(&mut close_fut).is_pending());
        assert!(futures::poll!(&mut trunc_fut).is_pending());
        assert!(env.remote_vol.terminate_storage_task.lock().is_none());

        drop(placeholder);
        trunc_fut.await.unwrap().expect("in-flight truncate must finish before Close");
        close_fut.await.unwrap().expect("Close must succeed once in-flight RPC drains");
        env.remote_vol.wait().await;

        let obj =
            ObjectStore::open_object(&env.store, file_id, HandleOptions::default()).await.unwrap();
        assert_eq!(obj.get_size(), 1234);
        drop(obj);
        env.close_and_fsck().await;
    }

    // 2. `terminate()` cancels the FIDL request stream (`scope`) and still awaits in-flight
    // `request_scope` RPCs before calling `terminate_storage`.
    {
        let env = TestEnv::new().await;
        let file_id = env.create_file("terminate_drain").await;
        let placeholder = match env.remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
                panic!("expected placeholder")
            }
        };

        let mut trunc_fut = std::pin::pin!(env.proxy.truncate(file_id, 2345));
        wait_until(|| async { env.remote_vol.node_cache.has_placeholder_waiter(file_id) }).await;

        let terminate_done = Arc::new(AtomicBool::new(false));
        let terminate_done_cb = terminate_done.clone();
        let remote_vol = env.remote_vol.clone();
        let term_task = fasync::Task::spawn(async move {
            remote_vol.terminate().await;
            terminate_done_cb.store(true, Ordering::Release);
        });

        wait_until(|| async { env.remote_vol.closing.load(Ordering::Acquire) }).await;
        env.remote_vol.scope.on_no_tasks().await;
        fasync::Timer::new(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_millis(20)))
            .await;

        assert!(!terminate_done.load(Ordering::Acquire));
        assert!(env.remote_vol.terminate_storage_task.lock().is_none());
        assert!(futures::poll!(&mut trunc_fut).is_pending());

        drop(placeholder);
        trunc_fut.await.unwrap().expect("in-flight truncate must finish before terminate");
        term_task.await;
        assert!(terminate_done.load(Ordering::Acquire));

        let obj =
            ObjectStore::open_object(&env.store, file_id, HandleOptions::default()).await.unwrap();
        assert_eq!(obj.get_size(), 2345);
        drop(obj);
        env.close_and_fsck().await;
    }
}

#[fuchsia::test(threads = 4)]
async fn test_failed_last_chance_flush_force_cleans_dirty_vmos() {
    let mut fake_device = FakeDevice::new(65536, 512);
    let fail_writes = Arc::new(AtomicBool::new(false));
    let fail_writes_cb = fail_writes.clone();
    fake_device.set_op_callback(move |op| {
        if matches!(op, Op::Write) && fail_writes_cb.load(Ordering::Acquire) {
            Err(zx::Status::IO.into())
        } else {
            Ok(())
        }
    });
    let fs = new_test_fs_builder().format(DeviceHolder::new(fake_device)).await.unwrap();
    let store = {
        let root_vol = root_volume(fs.clone()).await.unwrap();
        root_vol.new_volume("io_err_vol", Default::default()).await.unwrap()
    };
    let env = TestEnv::from_store(fs, store, None).await;

    let closed_oid = env.create_file("closed").await;
    let open_oid = env.create_file("open").await;

    // `closed_oid`: dirty and closed (`open_count == 0`, `dirty.is_some()`).
    let closed_vmo =
        env.get_vmo(closed_oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    stream_write(&closed_vmo, 0, &[0xaa; 8192]).await;
    env.proxy.truncate(closed_oid, 4096).await.unwrap().unwrap();
    drop(closed_vmo);
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(closed_oid) }).await;

    // `open_oid`: dirty with client VMO still open (`open_count > 0`, `dirty.is_none()`) and
    // `PendingShrink::ShrinkTo`, so `LastChance` flush fails before `FlushState` takes pages.
    let open_vmo = env.get_vmo(open_oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    stream_write(&open_vmo, 0, &[0xbb; 8192]).await;
    env.proxy.truncate(open_oid, 4096).await.unwrap().unwrap();

    // Flush setup transactions cleanly, then fail subsequent device writes and commit a small
    // transaction + `flush_device` sync so the journal deterministically terminates before
    // `Close()` runs `LastChance` flush.
    env.fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
    fail_writes.store(true, Ordering::Release);
    let _ = env.create_file("trigger_err").await;
    env.fs
        .sync(SyncOptions { flush_device: true, ..Default::default() })
        .await
        .expect_err("sync must fail and terminate journal once device writes fail");

    assert_eq!(
        env.proxy.close().await.unwrap().map_err(zx::Status::err_from_raw),
        Err(zx::Status::BAD_STATE)
    );
    env.remote_vol.wait().await;
    // `force_clean` removes cache entries so dropping a still-open handle cannot re-pin a
    // dirty strong reference cycle in `node_cache`.
    assert!(!env.remote_vol.node_cache.contains_key(closed_oid));
    assert!(!env.remote_vol.node_cache.contains_key(open_oid));
    drop(open_vmo);
    assert!(!env.remote_vol.node_cache.contains_key(open_oid));
    let TestEnv { fs, store, root_dir, remote_vol, proxy, client, .. } = env;
    drop((client, proxy, remote_vol, root_dir, store));
    let _ = fs.close().await;
}

struct CountingCrypt {
    delegate: Arc<dyn Crypt>,
    unwrap_counts: Mutex<FxHashMap<u64, u64>>,
}

impl CountingCrypt {
    fn new(delegate: Arc<dyn Crypt>) -> Self {
        Self { delegate, unwrap_counts: Mutex::new(FxHashMap::default()) }
    }

    fn unwrap_count(&self, owner: u64) -> u64 {
        self.unwrap_counts.lock().get(&owner).copied().unwrap_or(0)
    }
}

#[async_trait]
impl Crypt for CountingCrypt {
    async fn create_key(
        &self,
        owner: u64,
        purpose: fxfs_crypto::KeyPurpose,
    ) -> Result<(fxfs_crypto::FxfsKey, fxfs_crypto::UnwrappedKey), zx::Status> {
        self.delegate.create_key(owner, purpose).await
    }

    async fn create_key_with_id(
        &self,
        owner: u64,
        wrapping_key_id: fxfs_crypto::WrappingKeyId,
        object_type: ObjectType,
        flags: fio::FscryptPolicyFlags,
        filenames_mode: fio::FscryptFilenamesMode,
    ) -> Result<(EncryptionKey, fxfs_crypto::UnwrappedKey), zx::Status> {
        self.delegate
            .create_key_with_id(owner, wrapping_key_id, object_type, flags, filenames_mode)
            .await
    }

    async fn unwrap_key(
        &self,
        wrapped_key: &fxfs_crypto::WrappedKey,
        owner: u64,
    ) -> Result<fxfs_crypto::UnwrappedKey, zx::Status> {
        *self.unwrap_counts.lock().entry(owner).or_default() += 1;
        self.delegate.unwrap_key(wrapped_key, owner).await
    }
}

#[fuchsia::test(threads = 4)]
async fn test_remote_xattr_preserves_keys_and_avoids_vmo_materialization() {
    let base_crypt = Arc::new(new_insecure_crypt());
    let crypt = Arc::new(CountingCrypt::new(base_crypt.clone()));
    let device = DeviceHolder::new(FakeDevice::new(65536, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let store = {
        let root_vol = root_volume(fs.clone()).await.unwrap();
        root_vol
            .new_volume(
                "counting_crypt_vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    };
    let env = TestEnv::from_store(fs, store, Some(base_crypt)).await;

    // 1. Open `RemoteVmo` on an encrypted file: `WriteAttribute` and `ReadAttribute` reuse its
    // cached handle without evicting `KeyManager` or triggering extra `unwrap_key` calls.
    let open_file_id = env.create_file("open_f").await;
    let data_vmo =
        env.get_vmo(open_file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    wait_until(|| async { env.store.key_manager().get(open_file_id).await.unwrap().is_some() })
        .await;
    let unwraps_after_open = crypt.unwrap_count(open_file_id);

    let payload_a = vec![0xaa; MAX_INLINE_XATTR_SIZE + 1024];
    let xattr_a = env.write_xattr(open_file_id, &payload_a).await.unwrap();
    assert_eq!(env.read_attr(open_file_id, xattr_a).await.unwrap(), payload_a);
    assert!(env.store.key_manager().get(open_file_id).await.unwrap().is_some());
    assert_eq!(crypt.unwrap_count(open_file_id), unwraps_after_open);

    stream_write(&data_vmo, 0, &[0x11; 4096]).await;
    drop(data_vmo);
    env.sync(open_file_id).await.unwrap();
    assert_eq!(crypt.unwrap_count(open_file_id), unwraps_after_open);
    let verify_vmo = env.get_vmo(open_file_id, fio::VmoFlags::READ).await.unwrap();
    assert_eq!(stream_read(&verify_vmo, 0, 4096).await, vec![0x11; 4096]);
    drop(verify_vmo);
    env.sync(open_file_id).await.unwrap();

    // 2. Unopened encrypted file: `WriteAttribute` and `ReadAttribute` use stateless helpers,
    // avoid materializing a `RemoteVmo`, and keep the key in `KeyManager`'s timed cache.
    let unopened_file_id = env.create_file("unopened_f").await;
    env.store.clear_caches();
    assert_eq!(crypt.unwrap_count(unopened_file_id), 0);

    let payload_b = vec![0xbb; MAX_INLINE_XATTR_SIZE + 512];
    let xattr_b = env.write_xattr(unopened_file_id, &payload_b).await.unwrap();
    assert!(!env.remote_vol.node_cache.contains_key(unopened_file_id));
    assert!(env.store.key_manager().get(unopened_file_id).await.unwrap().is_some());
    assert_eq!(crypt.unwrap_count(unopened_file_id), 1);

    assert_eq!(env.read_attr(unopened_file_id, xattr_b).await.unwrap(), payload_b);
    assert!(!env.remote_vol.node_cache.contains_key(unopened_file_id));
    assert_eq!(crypt.unwrap_count(unopened_file_id), 1);

    // 3. Encrypted directory and symlink xattrs succeed statelessly without inserting into
    // `node_cache`.
    let dir_id = env.create_dir("xattr_dir").await;
    let sym_id = env.create_symlink("xattr_sym", b"target").await;
    for (oid, expected) in
        [(dir_id, vec![0xcc; MAX_INLINE_XATTR_SIZE + 256]), (sym_id, vec![0xdd; 4096])]
    {
        let attr_id = env.write_xattr(oid, &expected).await.unwrap();
        assert_eq!(env.read_attr(oid, attr_id).await.unwrap(), expected);
        assert!(!env.remote_vol.node_cache.contains_key(oid));
    }

    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_remote_vmo_operations_preserve_timestamps() {
    let crtime = Timestamp::from_nanos(1_000_000);
    let mtime = Timestamp::from_nanos(2_000_000);
    let ctime = Timestamp::from_nanos(3_000_000);

    async fn create_file_with_timestamps(
        store: &Arc<ObjectStore>,
        root_dir: &Directory<ObjectStore>,
        name: &str,
        initial: &[u8],
        crtime: Timestamp,
        mtime: Timestamp,
        ctime: Timestamp,
    ) -> u64 {
        let store_id = store.store_object_id();
        let mut txn = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_dir.object_id())],
                Options::default(),
            )
            .await
            .unwrap();
        let handle = root_dir.create_child_file(&mut txn, name).await.unwrap();
        let oid = handle.object_id();
        txn.commit().await.unwrap();

        if !initial.is_empty() {
            let mut buf = handle.allocate_buffer(initial.len()).await;
            buf.as_mut_ptr_slice().copy_from_slice(initial);
            handle.write_or_append(Some(0), buf.as_ref()).await.unwrap();
        }
        drop(handle);

        let mut txn = store
            .new_transaction(lock_keys![LockKey::object(store_id, oid)], Options::default())
            .await
            .unwrap();
        let attrs = fio::MutableNodeAttributes {
            creation_time: Some(crtime.as_nanos()),
            modification_time: Some(mtime.as_nanos()),
            ..Default::default()
        };
        store.update_attributes(&mut txn, oid, Some(&attrs), Some(ctime)).await.unwrap();
        txn.commit().await.unwrap();
        oid
    }

    async fn assert_timestamps(
        store: &Arc<ObjectStore>,
        oid: u64,
        crtime: Timestamp,
        mtime: Timestamp,
        ctime: Timestamp,
    ) {
        let value = store.tree().find_value(&ObjectKey::object(oid)).await.unwrap().unwrap();
        match value {
            ObjectValue::Object { attributes, .. } => {
                assert_eq!(attributes.creation_time, crtime, "crtime changed for oid {oid}");
                assert_eq!(attributes.modification_time, mtime, "mtime changed for oid {oid}");
                assert_eq!(attributes.change_time, ctime, "ctime changed for oid {oid}");
            }
            other => panic!("unexpected object value for {oid}: {other:?}"),
        }
    }

    let env = TestEnv::new_with_driver_pager().await;

    let file_a = create_file_with_timestamps(
        &env.store,
        &env.root_dir,
        "ts_a",
        &[0x11; 50],
        crtime,
        mtime,
        ctime,
    )
    .await;
    let file_dirty_unflushed = create_file_with_timestamps(
        &env.store,
        &env.root_dir,
        "ts_dirty_unflushed",
        &[0x22; 50],
        crtime,
        mtime,
        ctime,
    )
    .await;
    let file_clean_grow = create_file_with_timestamps(
        &env.store,
        &env.root_dir,
        "ts_clean_grow",
        &[0x33; 50],
        crtime,
        mtime,
        ctime,
    )
    .await;
    let file_verity = create_file_with_timestamps(
        &env.store,
        &env.root_dir,
        "ts_verity",
        &[0x44; 4096],
        crtime,
        mtime,
        ctime,
    )
    .await;

    // 1. Stream write + Sync must flush data without updating timestamps.
    env.write_file_bytes(file_a, &[0xaa; 50]).await;
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_a) }).await;
    env.sync(file_a).await.unwrap();
    assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
    {
        let h =
            ObjectStore::open_object(&env.store, file_a, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 50);
        assert_eq!(&*h.read_bytes(0..50).await.unwrap(), &[0xaa; 50][..]);
    }

    // 2. Growing Truncate within a clean page sets `dirty_size` and persists size on Sync
    //    without touching timestamps.
    env.proxy.truncate(file_a, 100).await.unwrap().unwrap();
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_a) }).await;
    env.sync(file_a).await.unwrap();
    assert!(!env.remote_vol.node_cache.contains_key(file_a));
    assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
    {
        let h =
            ObjectStore::open_object(&env.store, file_a, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 100);
        let mut expected = vec![0xaa; 50];
        expected.resize(100, 0);
        assert_eq!(&*h.read_bytes(0..100).await.unwrap(), &expected[..]);
    }

    // 3. Shrinking Truncate + Sync preserves timestamps.
    env.proxy.truncate(file_a, 40).await.unwrap().unwrap();
    env.sync(file_a).await.unwrap();
    assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
    {
        let h =
            ObjectStore::open_object(&env.store, file_a, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 40);
        assert_eq!(&*h.read_bytes(0..40).await.unwrap(), &[0xaa; 40][..]);
    }

    // 4. Shrink-then-grow still below on-disk size (40 -> 10 -> 25) + Sync preserves size & ts.
    env.proxy.truncate(file_a, 10).await.unwrap().unwrap();
    env.proxy.truncate(file_a, 25).await.unwrap().unwrap();
    env.sync(file_a).await.unwrap();
    assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
    {
        let h =
            ObjectStore::open_object(&env.store, file_a, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 25);
        let mut expected = vec![0xaa; 10];
        expected.resize(25, 0);
        assert_eq!(&*h.read_bytes(0..25).await.unwrap(), &expected[..]);
    }

    // 5. Shrink-then-grow above on-disk size (25 -> 10 -> 60) + Sync preserves size & ts.
    env.proxy.truncate(file_a, 10).await.unwrap().unwrap();
    env.proxy.truncate(file_a, 60).await.unwrap().unwrap();
    env.sync(file_a).await.unwrap();
    assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
    {
        let h =
            ObjectStore::open_object(&env.store, file_a, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 60);
        let mut expected = vec![0xaa; 10];
        expected.resize(60, 0);
        assert_eq!(&*h.read_bytes(0..60).await.unwrap(), &expected[..]);
    }

    // 6. Dirty page 0 + clean growing Truncate past page boundary (5000) + Sync flushes both
    //    data and trailing size without updating timestamps.
    env.write_file_bytes(file_a, &[0xcc; 60]).await;
    env.proxy.truncate(file_a, 5000).await.unwrap().unwrap();
    env.sync(file_a).await.unwrap();
    assert!(!env.remote_vol.node_cache.contains_key(file_a));
    assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
    {
        let h =
            ObjectStore::open_object(&env.store, file_a, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 5000);
        let mut expected = vec![0xcc; 60];
        expected.resize(5000, 0);
        assert_eq!(&*h.read_bytes(0..5000).await.unwrap(), &expected[..]);
    }

    // 7. Allocate + Sync preserves timestamps.
    env.proxy.allocate(file_a, 0, 8192, fio::AllocateMode::empty()).await.unwrap().unwrap();
    env.sync(file_a).await.unwrap();
    assert_timestamps(&env.store, file_a, crtime, mtime, ctime).await;
    {
        let h =
            ObjectStore::open_object(&env.store, file_a, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 8192);
    }

    // 8. EnableVerity + Sync preserves timestamps.
    let verity_opts = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(vec![0x11; 8]),
        ..Default::default()
    };
    env.proxy.enable_verity(file_verity, &verity_opts).await.unwrap().unwrap();
    env.sync(file_verity).await.unwrap();
    assert_timestamps(&env.store, file_verity, crtime, mtime, ctime).await;

    // 9. Drop dirty VMO and clean growing Truncate without explicit Sync, then Close() ->
    //    reopen and verify sizes, contents, timestamps, and fsck.
    env.write_file_bytes(file_dirty_unflushed, &[0xdd; 60]).await;
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_dirty_unflushed) })
        .await;
    env.proxy.truncate(file_clean_grow, 120).await.unwrap().unwrap();
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_clean_grow) }).await;

    let (device, store_id, _) = env.close_and_take_device().await;
    device.reopen(false);
    let fs = new_test_fs_builder().open(device).await.expect("reopen failed");
    let store = {
        let root_vol = root_volume(fs.clone()).await.unwrap();
        root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap()
    };
    for oid in [file_a, file_dirty_unflushed, file_clean_grow, file_verity] {
        assert_timestamps(&store, oid, crtime, mtime, ctime).await;
    }
    {
        let h = ObjectStore::open_object(&store, file_dirty_unflushed, HandleOptions::default())
            .await
            .unwrap();
        assert_eq!(h.get_size(), 60);
        assert_eq!(&*h.read_bytes(0..60).await.unwrap(), &[0xdd; 60][..]);
    }
    {
        let h = ObjectStore::open_object(&store, file_clean_grow, HandleOptions::default())
            .await
            .unwrap();
        assert_eq!(h.get_size(), 120);
        let mut expected = vec![0x33; 50];
        expected.resize(120, 0);
        assert_eq!(&*h.read_bytes(0..120).await.unwrap(), &expected[..]);
    }
    drop(store);
    fsck::fsck(fs.clone()).await.expect("fsck failed");
    fsck::fsck_volume(&fs, store_id, None).await.expect("fsck_volume failed");
    fs.close().await.unwrap();
}

#[fuchsia::test(threads = 10)]
async fn test_remote_volume_page_fault_and_refault_metrics() {
    let page_size_bytes = storage_units::page_size().get();
    let pages_per_chunk = READ_AHEAD_SIZE / page_size_bytes;
    let file_size = READ_AHEAD_SIZE * 2;

    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("test_remote_refaults_vol", Default::default()).await.unwrap();

    let mut transaction =
        store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
    let handle =
        ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
            .await
            .unwrap();
    let object_id = handle.object_id();
    transaction.commit().await.unwrap();

    {
        let mut buffer = handle.allocate_buffer(file_size as usize).await;
        buffer.as_mut_ptr_slice().fill(0x5au8);
        handle.write_or_append(Some(0), buffer.as_ref()).await.unwrap();
    }
    drop(handle);

    let remote_volume = FxRemoteVolume::new(store.clone(), None).unwrap();
    let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
    remote_volume.serve(server_end.into_stream());

    let page_fault_counter = remote_volume.page_fault_counter().clone();
    assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), 0);
    assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), 0);

    // Initial page fault on chunk 0 via real kernel VMO read counts faults but 0 refaults.
    let backing_vmo = proxy
        .get_backing_memory(object_id, fio::VmoFlags::READ)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("get_backing_memory failed");
    let backing_vmo_clone = backing_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
    let first_page =
        fasync::unblock(move || backing_vmo_clone.read_to_vec::<u8>(0, page_size_bytes))
            .await
            .expect("read failed");
    assert_eq!(first_page, vec![0x5au8; page_size_bytes as usize]);
    assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), pages_per_chunk);
    assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), 0);

    // Simulate kernel eviction and resupply of chunk 0 via `PagerBacked::page_in`.
    let TryOpenResult::Opened(cached_remote_vmo) = remote_volume
        .node_cache
        .get_if_cached(object_id)
        .expect("unexpected purging status")
        .expect("expected cached RemoteVmo")
    else {
        panic!("expected opened RemoteVmo");
    };
    cached_remote_vmo.0.clone().page_in(PageInRange::new(
        0..page_size_bytes,
        cached_remote_vmo.dup(),
        Epoch::global().guard(),
    ));
    Epoch::global().barrier().await;
    assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), pages_per_chunk * 2);
    assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), pages_per_chunk);

    // Truncating to 0 clears supplied state; regrowing and syncing resets refault tracking
    // for the regrown range.
    proxy
        .truncate(object_id, 0)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("truncate shrink failed");
    proxy
        .truncate(object_id, READ_AHEAD_SIZE)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("truncate grow failed");
    proxy
        .sync(object_id, ffxfs::SyncMode::Full)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("sync failed");

    cached_remote_vmo.0.clone().page_in(PageInRange::new(
        0..page_size_bytes,
        cached_remote_vmo.dup(),
        Epoch::global().guard(),
    ));
    Epoch::global().barrier().await;
    assert_eq!(page_fault_counter.read_faults(Ordering::SeqCst), pages_per_chunk * 3);
    assert_eq!(page_fault_counter.read_refaults(Ordering::SeqCst), pages_per_chunk);

    drop(cached_remote_vmo);
    drop(backing_vmo);
    proxy.close().await.unwrap().unwrap();
    remote_volume.wait().await;
    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_allocate_object_ids_fidl() {
    // 1. Unencrypted store: arg bounds, sequential batching, partial cap, NO_RESOURCES, and
    //    teardown release.
    let env = TestEnv::new().await;
    assert_eq!(
        env.proxy.allocate_object_ids(0).await.unwrap(),
        Err(zx::Status::INVALID_ARGS.into_raw())
    );
    assert_eq!(
        env.proxy.allocate_object_ids(ffxfs::MAX_ALLOCATE_OBJECT_IDS + 1).await.unwrap(),
        Err(zx::Status::INVALID_ARGS.into_raw())
    );

    let base_id = env.store.last_object_id().unwrap();
    let first_batch = env.proxy.allocate_object_ids(3).await.unwrap().unwrap();
    assert_eq!(first_batch, vec![base_id + 1, base_id + 2, base_id + 3]);

    let mut total_leased = first_batch.len();
    while total_leased < MAX_OUTSTANDING_LEASED_IDS {
        let batch =
            env.proxy.allocate_object_ids(ffxfs::MAX_ALLOCATE_OBJECT_IDS).await.unwrap().unwrap();
        let expected_len = (ffxfs::MAX_ALLOCATE_OBJECT_IDS as usize)
            .min(MAX_OUTSTANDING_LEASED_IDS - total_leased);
        assert_eq!(batch.len(), expected_len);
        total_leased += batch.len();
    }
    assert_eq!(total_leased, MAX_OUTSTANDING_LEASED_IDS);
    assert_eq!(
        env.proxy.allocate_object_ids(1).await.unwrap(),
        Err(zx::Status::NO_RESOURCES.into_raw())
    );
    assert_eq!(env.remote_vol.object_id_leases.lock().leased_object_ids.len(), total_leased);

    env.proxy.close().await.unwrap().unwrap();
    env.remote_vol.wait().await;
    assert!(env.remote_vol.object_id_leases.lock().leased_object_ids.is_empty());
    assert_eq!(env.remote_vol.handle_allocate_object_ids(1).await, Err(zx::Status::BAD_STATE));
    let TestEnv { fs, store, root_dir, remote_vol, proxy, client, .. } = env;
    drop((client, proxy, remote_vol, root_dir, store));
    fs.close().await.unwrap();
    let device = fs.take_device().await;

    // 2. Read-only mount rejects AllocateObjectIds with ACCESS_DENIED.
    device.reopen(true);
    let ro_fs = new_test_fs_builder().read_only(true).open(device).await.unwrap();
    let ro_store = {
        let ro_root = root_volume(ro_fs.clone()).await.unwrap();
        ro_root.volume("remote_test_vol", StoreOptions::default()).await.unwrap()
    };
    let ro_env = TestEnv::from_store(ro_fs, ro_store, None).await;
    assert_eq!(
        ro_env.proxy.allocate_object_ids(1).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    ro_env.close().await;

    // 3. Encrypted store allocates distinct valid IDs.
    let enc_env = TestEnv::new_encrypted().await;
    let enc_ids = enc_env.proxy.allocate_object_ids(4).await.unwrap().unwrap();
    assert_eq!(enc_ids.len(), 4);
    assert!(enc_ids.iter().all(|&oid| oid != INVALID_OBJECT_ID));
    assert_eq!(enc_ids.iter().copied().collect::<FxHashSet<_>>().len(), 4);
    enc_env.close_and_fsck().await;

    // 4. Low32Bit store allocates <= u32::MAX IDs and unreserves on terminate() and Drop.
    let low32_device = DeviceHolder::new(FakeDevice::new(32768, 512));
    let low32_fs = new_test_fs_builder().format(low32_device).await.unwrap();
    let low32_root = root_volume(low32_fs.clone()).await.unwrap();
    let low32_store = low32_root
        .new_volume(
            "low32_remote_vol",
            NewChildStoreOptions { low_32_bit_object_ids: true, ..Default::default() },
        )
        .await
        .unwrap();
    let low32_env = TestEnv::from_store(low32_fs, low32_store, None).await;
    let low32_ids = low32_env.proxy.allocate_object_ids(4).await.unwrap().unwrap();
    assert_eq!(low32_ids.len(), 4);
    assert!(low32_ids.iter().all(|&oid| oid != INVALID_OBJECT_ID && oid <= u32::MAX as u64));
    assert_eq!(low32_ids.iter().copied().collect::<FxHashSet<_>>().len(), 4);

    low32_env.remote_vol.terminate().await;
    assert!(low32_env.remote_vol.object_id_leases.lock().leased_object_ids.is_empty());
    let extra = low32_env.store.allocate_object_ids(1).await.unwrap();
    assert_eq!(extra.len(), 1);
    drop(extra);

    let drop_vol = FxRemoteVolume::new(low32_env.store.clone(), None).unwrap();
    let drop_ids = drop_vol.handle_allocate_object_ids(4).await.unwrap();
    assert_eq!(drop_ids.len(), 4);
    assert_eq!(drop_vol.object_id_leases.lock().leased_object_ids.len(), 4);
    drop(drop_vol);
    let extra = low32_env.store.allocate_object_ids(1).await.unwrap();
    assert_eq!(extra.len(), 1);
    drop(extra);
    low32_env.close_and_fsck().await;
}
#[fuchsia::test(threads = 4)]
async fn test_remote_volume_open_verity_file() {
    let (fs, mapper) = format_test_fs_with_driver_pager(16384).await;
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("test_remote_verity_vol", Default::default()).await.unwrap();

    let mut transaction =
        store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
    let handle =
        ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
            .await
            .unwrap();
    let object_id = handle.object_id();
    transaction.commit().await.unwrap();

    let payload = b"remote volume verified file payload";
    {
        let mut buf = handle.allocate_buffer(payload.len()).await;
        buf.as_mut_ptr_slice().copy_from_slice(payload);
        handle.write_or_append(Some(0), buf.as_ref()).await.unwrap();
    }
    handle
        .enable_verity(fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![9, 8, 7, 6]),
            ..Default::default()
        })
        .await
        .expect("enable_verity");
    drop(handle);

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
    remote_vol.serve(server_end.into_stream());

    // Mutating RPCs on an uncached verified file must fail without caching/registering a VMO.
    assert_eq!(
        proxy.truncate(object_id, 0).await.unwrap().map_err(zx::Status::err_from_raw),
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        proxy
            .allocate(object_id, 0, 4096, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        proxy
            .enable_verity(
                object_id,
                &fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![9, 8, 7, 6]),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::ALREADY_EXISTS)
    );
    assert_eq!(
        proxy
            .get_backing_memory(object_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        proxy
            .get_backing_memory(object_id, fio::VmoFlags::EXECUTE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::NOT_SUPPORTED)
    );
    assert_eq!(
        proxy
            .get_backing_memory(
                object_id,
                fio::VmoFlags::PRIVATE_CLONE | fio::VmoFlags::SHARED_BUFFER,
            )
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::INVALID_ARGS)
    );
    assert!(!remote_vol.node_cache.inner.lock().map.contains_key(&object_id));

    let child_vmo = proxy
        .get_backing_memory(object_id, fio::VmoFlags::READ)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("get_backing_memory failed");

    {
        let inner = remote_vol.node_cache.inner.lock();
        let Some(CacheSlot::Entry { weak, .. }) = inner.map.get(&object_id) else {
            panic!("expected verity VMO to be cached");
        };
        let vmo = weak.upgrade().expect("cached verity VMO dropped");
        assert!(vmo.is_verity());
    }

    // Requesting WRITE on a verity file must fail with ACCESS_DENIED.
    assert_eq!(
        proxy
            .get_backing_memory(object_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::ACCESS_DENIED)
    );

    let (child_vmo, vmo_bytes) = fasync::unblock(move || {
        let mut out = vec![0u8; payload.len()];
        child_vmo.read(&mut out, 0).expect("child VMO read failed");
        (child_vmo, out)
    })
    .await;
    assert_eq!(&vmo_bytes, payload);

    // Mutating RPCs on a cached verity file fail appropriately, while `Sync` succeeds.
    assert_eq!(
        proxy.truncate(object_id, 0).await.unwrap().map_err(zx::Status::err_from_raw),
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        proxy
            .allocate(object_id, 0, 4096, fio::AllocateMode::empty())
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        proxy
            .enable_verity(
                object_id,
                &fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![9, 8, 7, 6]),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::ALREADY_EXISTS)
    );
    proxy
        .sync(object_id, ffxfs::SyncMode::Full)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("sync on verity file failed");

    // While `child_vmo` is alive the verity VMO stays cached; dropping it triggers
    // `VMO_ZERO_CHILDREN` and evicts the cache entry.
    assert!(remote_vol.node_cache.inner.lock().map.contains_key(&object_id));

    drop(child_vmo);
    while remote_vol.node_cache.inner.lock().map.contains_key(&object_id) {
        fasync::Timer::new(Duration::from_millis(5)).await;
    }

    proxy.close().await.unwrap().unwrap();
    remote_vol.wait().await;
    fs.close().await.expect("close failed");
    mapper.close().await;
}

#[fuchsia::test(threads = 4)]
async fn test_fifo_vmo_rights_and_full_burst() {
    let env = TestEnv::with_config(TestVolumeMode::Unencrypted, 65536, None, true).await;

    // 1. FIFO VMO strips `SET_PROPERTY` and is non-resizable.
    let basic_info = env.client.fifo_vmo.basic_info().expect("basic_info failed");
    assert!(!basic_info.rights.contains(zx::Rights::SET_PROPERTY));
    assert_eq!(env.client.fifo_vmo.set_size(0), Err(zx::Status::UNAVAILABLE));
    assert_eq!(env.client.fifo_vmo.set_content_size(&0), Err(zx::Status::ACCESS_DENIED));
    assert_eq!(
        env.client.fifo_vmo.set_name(&zx::Name::new("tamper").unwrap()),
        Err(zx::Status::ACCESS_DENIED)
    );

    // 2. Default credits support a full `DEFAULT_FIFO_CAPACITY_SLOTS` burst while consumer is
    // paused; the next immediate write hits `Full` and `write_cmd_blocking` recovers once draining
    // resumes.
    let drain_guard = env.remote_vol.drain_state.lock().await;
    let mut created_ids = Vec::with_capacity(DEFAULT_FIFO_CAPACITY_SLOTS as usize + 1);
    for i in 0..DEFAULT_FIFO_CAPACITY_SLOTS {
        let id = env.client.alloc_object_id().await;
        created_ids.push(id);
        env.client
            .write_tx(&env.client.make_create_file_tx(id, &format!("burst_{i}")))
            .expect("full FIFO burst must not fail with spurious NoSpace");
    }
    let extra_id = env.client.alloc_object_id().await;
    let extra_tx = env.client.make_create_file_tx(extra_id, "overflow");
    assert_eq!(env.client.write_tx(&extra_tx), Err(FifoError::Full));

    let blocking_task = fasync::Task::spawn(RemoteVolumeClient::write_cmd_blocking(
        env.client.writer.clone(),
        WireCommand::Transaction(extra_tx),
    ));
    drop(drain_guard);

    blocking_task.await.expect("blocking write after Full must recover");
    created_ids.push(extra_id);
    env.wait_object_exists(extra_id).await;

    assert_lsm_invariants(&env.store).await;
    for id in created_ids {
        assert!(env.store.tree().find(&ObjectKey::object(id)).await.unwrap().is_some());
    }
    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_pushback_metadata_credit_exhaustion_and_replenishment() {
    let env = TestEnv::with_fifo(16, TRANSACTION_METADATA_MAX_AMOUNT).await;

    let id1 = env.client.alloc_object_id().await;
    let id2 = env.client.alloc_object_id().await;

    // Exhaust allocator so consumed journal space cannot be replenished after tx1 commits.
    let hold = env.fs.allocator().reserve_with(None, |limit| limit);

    env.client.write_tx(&env.client.make_create_file_tx(id1, "file1")).expect("write tx1");
    env.wait_object_exists(id1).await;

    let tx2 = env.client.make_create_file_tx(id2, "file2");
    assert_eq!(env.client.write_tx(&tx2), Err(FifoError::NoSpace));

    // Borrowed transactions still succeed while credits are exhausted.
    let update_tx = env.client.make_update_attributes_tx(id1);
    env.client.write_tx(&update_tx).expect("borrowed transaction must succeed");
    wait_until(|| async { env.remote_vol.state.lock().reader.pending_transactions_count() == 0 })
        .await;

    // Release allocator hold and wake consumer to replenish credits.
    drop(hold);
    env.client.write_tx(&update_tx).expect("borrowed transaction to trigger replenishment");
    wait_until(|| async {
        env.client.writer.lock().available_metadata_space() >= TRANSACTION_METADATA_MAX_AMOUNT
    })
    .await;

    env.client.write_tx(&tx2).expect("tx2 succeeds after credit replenishment");
    env.wait_object_exists(id2).await;

    assert_lsm_invariants(&env.store).await;
    env.close().await;
}

#[fuchsia::test]
async fn test_close_and_terminate_drain_fifo_and_await_inflight_rpc() {
    // 1. Clean `Close` drains all remaining queued FIFO transactions.
    {
        let env = TestEnv::with_fifo(16, 4 * TRANSACTION_METADATA_MAX_AMOUNT).await;
        let ids = [
            env.client.alloc_object_id().await,
            env.client.alloc_object_id().await,
            env.client.alloc_object_id().await,
        ];
        for (i, id) in ids.into_iter().enumerate() {
            env.client.write_tx(&env.client.make_create_file_tx(id, &format!("f{i}"))).unwrap();
        }
        assert!(env.client.proxy.close().await.unwrap().is_ok());
        for id in ids {
            assert!(env.store.tree().find(&ObjectKey::object(id)).await.unwrap().is_some());
        }
        assert_lsm_invariants(&env.store).await;
        env.remote_vol.wait().await;
        env.fs.close().await.unwrap();
    }

    // 2. `terminate()` awaits an in-flight `GetBackingMemory` waiting on a node-cache
    // `Placeholder` and drains subsequent queued FIFO transactions.
    {
        let env = TestEnv::with_config(
            TestVolumeMode::Unencrypted,
            32768,
            Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
            false,
        )
        .await;

        let (file_a, file_b) =
            (env.client.alloc_object_id().await, env.client.alloc_object_id().await);
        env.client.write_tx(&env.client.make_create_file_tx(file_a, "file_a")).unwrap();
        env.sync(file_a).await.unwrap();

        // Hold a node-cache `Placeholder` on `file_a` so `GetBackingMemory(file_a)` blocks
        // inside `request_scope`.
        let placeholder = env.remote_vol.node_cache.get_or_reserve(file_a).await.unwrap();

        let mut open_fut =
            env.client.proxy.get_backing_memory(file_a, fio::VmoFlags::READ | fio::VmoFlags::WRITE);
        while !env.remote_vol.node_cache.has_placeholder_waiter(file_a) {
            let _ = futures::poll!(&mut open_fut);
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(1),
            ))
            .await;
        }

        env.client.write_tx(&env.client.make_create_file_tx(file_b, "file_b")).unwrap();
        let term_vol = env.remote_vol.clone();
        let mut terminate_fut = Box::pin(async move { term_vol.terminate().await });
        assert!(futures::poll!(&mut terminate_fut).is_pending());

        drop(placeholder);
        let file_vmo = open_fut
            .await
            .expect("GetBackingMemory FIDL must not be aborted")
            .expect("in-flight GetBackingMemory must succeed");
        drop(file_vmo);

        terminate_fut.await;
        assert!(env.remote_vol.is_closed());
        assert!(env.store.tree().find(&ObjectKey::object(file_a)).await.unwrap().is_some());
        assert!(env.store.tree().find(&ObjectKey::object(file_b)).await.unwrap().is_some());

        fsck::fsck(env.fs.clone()).await.expect("fsck failed");
        fsck::fsck_volume(&env.fs, env.store.store_object_id(), None)
            .await
            .expect("fsck_volume failed");
        env.fs.close().await.unwrap();
    }

    // 3. `Close()` propagates drain failure (`BAD_STATE` after prior FIFO error or
    // `IO_DATA_INTEGRITY` when invalid tx is still queued on `Close`) while still unmounting.
    for start_consumer in [true, false] {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("close_err_vol", Default::default()).await.unwrap();
        let unmounted = Arc::new(AtomicBool::new(false));
        let unmounted_cb = unmounted.clone();
        let unmount_fn: UnmountFn = Box::new(move || {
            Box::pin(async move {
                unmounted_cb.store(true, Ordering::Release);
                Ok(())
            })
        });
        let (remote_vol, client) = attach_remote_volume_with_unmount(
            store.clone(),
            Some(unmount_fn),
            None,
            None,
            start_consumer,
        )
        .await;
        client.write_tx(&wire_tx(vec![])).unwrap();
        if start_consumer {
            client.wait_for_closed_signal().await;
        }
        let expected =
            if start_consumer { zx::Status::BAD_STATE } else { zx::Status::IO_DATA_INTEGRITY };
        assert_eq!(
            client.proxy.close().await.unwrap().map_err(zx::Status::err_from_raw),
            Err(expected),
            "start_consumer={start_consumer}"
        );
        assert!(unmounted.load(Ordering::Acquire), "unmount must still run on Close error");
        remote_vol.wait().await;
        assert!(remote_vol.is_closed());
        fs.close().await.unwrap();
    }

    // 4. `terminate()` completes promptly even if an adversarial peer clears VMO signals.
    {
        let env = TestEnv::with_fifo(16, 4 * TRANSACTION_METADATA_MAX_AMOUNT).await;
        let stop_clearing = Arc::new(AtomicBool::new(false));
        let stop_flag = stop_clearing.clone();
        let peer_vmo = env.client.fifo_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let clear_task = fasync::Task::spawn(async move {
            while !stop_flag.load(Ordering::Acquire) {
                let _ = peer_vmo
                    .signal(FIFO_READABLE_SIGNAL | FIFO_CLOSED_SIGNAL, zx::Signals::empty());
                fasync::Timer::new(fasync::MonotonicInstant::after(
                    zx::MonotonicDuration::from_millis(1),
                ))
                .await;
            }
        });
        // Let the consumer loop enter its idle select wait.
        fasync::Timer::new(fasync::MonotonicInstant::after(zx::MonotonicDuration::from_millis(10)))
            .await;
        env.remote_vol.terminate().await;
        stop_clearing.store(true, Ordering::Release);
        clear_task.await;
        env.fs.close().await.unwrap();
    }
}

#[fuchsia::test(threads = 4)]
async fn test_read_only_remote_volume_rejects_mutations_and_skips_sync() {
    let (device, file_id) = {
        let device = DeviceHolder::new(FakeDevice::new(16384, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.new_volume("ro_vol", Default::default()).await.unwrap();
        let mut txn = store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
        let file = ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
            .await
            .unwrap();
        let file_id = file.object_id();
        txn.commit().await.unwrap();
        drop((file, store, root_vol));
        fs.close().await.unwrap();
        (fs.take_device().await, file_id)
    };

    device.reopen(true);
    let fs = new_test_fs_builder().read_only(true).open(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.volume("ro_vol", StoreOptions::default()).await.unwrap();
    let (remote_vol, client) = attach_remote_volume(store.clone(), None, None, true).await;

    // Read-only `Sync` succeeds as a no-op; mutating RPCs fail with `ACCESS_DENIED`.
    client.sync(file_id).await.expect("read-only Sync must succeed");
    assert_eq!(client.alloc_object_ids(1).await, Err(zx::Status::ACCESS_DENIED));
    assert_eq!(
        client.get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await,
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(client.write_xattr(file_id, b"ro_xattr").await, Err(zx::Status::ACCESS_DENIED));
    assert_eq!(
        client.write_symlink_data(file_id, b"ro_symlink").await,
        Err(zx::Status::ACCESS_DENIED)
    );
    assert_eq!(
        client.proxy.truncate(file_id, 0).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    assert_eq!(
        client.proxy.allocate(file_id, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    assert_eq!(
        client.proxy.enable_verity(file_id, &fio::VerificationOptions::default()).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );

    let before = store.tree().find(&ObjectKey::object(file_id)).await.unwrap().unwrap().value;
    // `BORROW_METADATA` FIFO transaction closes FIFO without applying the mutation.
    let update_tx = borrowed_tx(vec![Mutation::replace_or_insert_object(
        ObjectKey::object(file_id),
        ObjectValue::Object {
            kind: ObjectKind::File { refs: 1 },
            attributes: ObjectAttributes {
                modification_time: Timestamp::from_nanos(123_456_789),
                ..Default::default()
            },
            legacy_allocated_size: 0,
        },
    )]);
    client.write_tx(&update_tx).unwrap();
    client.wait_for_closed_signal().await;
    assert!(remote_vol.is_closed());
    assert_eq!(
        store.tree().find(&ObjectKey::object(file_id)).await.unwrap().unwrap().value,
        before
    );

    let _ = client.proxy.close().await;
    remote_vol.wait().await;
    fs.close().await.unwrap();
}

#[fuchsia::test]
async fn test_fifo_allowlist_flags_and_lease_checks() {
    let mut env = TestEnv::new().await;
    let file_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(file_id, "f1")).unwrap();
    env.client.sync(file_id).await.unwrap();
    let fresh_id = env.client.alloc_object_id().await;

    let mut bad_flags_tx = env.client.make_create_file_tx(fresh_id, "bad_flags");
    bad_flags_tx.flags = WireTransactionFlags::from_bits_retain(1 << 7);

    let mut dup_key_tx = env.client.make_create_file_tx(fresh_id, "dup_key");
    dup_key_tx.mutations.push(dup_key_tx.mutations[0].clone());

    let cases = vec![
        ("empty_tx", wire_tx(vec![])),
        ("unknown_flags", bad_flags_tx),
        ("non_object_store_mutation", wire_tx(vec![Mutation::BeginFlush])),
        (
            "extent_mutation",
            wire_tx(vec![Mutation::insert_object(
                ObjectKey::extent(file_id, AttributeId::DATA, 0..4096),
                ObjectValue::None,
            )]),
        ),
        (
            "graveyard_kind_insert",
            wire_tx(vec![Mutation::insert_object(
                ObjectKey::object(fresh_id),
                ObjectValue::Object {
                    kind: ObjectKind::Graveyard,
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            )]),
        ),
        ("duplicate_key", dup_key_tx),
        (
            "unleased_object_id_insert",
            wire_tx(vec![Mutation::insert_object(
                ObjectKey::object(888_888),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            )]),
        ),
    ];
    for (label, bad_tx) in cases {
        env.reject_tx(label, bad_tx).await;
    }
    assert_lsm_invariants(&env.store).await;
    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_fifo_quota_usage_merge_folding_and_validation() {
    let mut env = TestEnv::new().await;
    let root_dir_id = env.client.root_dir_id;
    let user_key = ObjectKey::posix_owner_usage(root_dir_id, PosixOwner::User(1000));
    let project_key = ObjectKey::project_usage(root_dir_id, ProjectId::new(7).unwrap());

    // Multiple `Operation::Merge` mutations for the same quota usage key in a single
    // `WireTransaction` bypass duplicate-key rejection and fold cleanly into `BytesAndNodes`.
    env.client
        .write_tx(&wire_tx(vec![
            Mutation::merge_object(
                user_key.clone(),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 100, nodes: 2 }),
            ),
            Mutation::merge_object(
                user_key.clone(),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 50, nodes: 1 }),
            ),
            Mutation::merge_object(
                project_key.clone(),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 200, nodes: 3 }),
            ),
            Mutation::merge_object(
                project_key.clone(),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: -40, nodes: -1 }),
            ),
        ]))
        .unwrap();
    env.sync(root_dir_id).await.unwrap();

    assert_eq!(
        env.store.tree().find_value(&user_key).await.unwrap(),
        Some(ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 150, nodes: 3 }))
    );
    assert_eq!(
        env.store.tree().find_value(&project_key).await.unwrap(),
        Some(ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 160, nodes: 2 }))
    );

    // Subtract back to zero so fsck project usage verification stays clean.
    env.client
        .write_tx(&wire_tx(vec![
            Mutation::merge_object(
                user_key.clone(),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: -150, nodes: -3 }),
            ),
            Mutation::merge_object(
                project_key.clone(),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: -160, nodes: -2 }),
            ),
        ]))
        .unwrap();
    env.sync(root_dir_id).await.unwrap();
    assert_eq!(env.store.tree().find_value(&user_key).await.unwrap(), None);
    assert_eq!(env.store.tree().find_value(&project_key).await.unwrap(), None);

    // Non-`BytesAndNodes` quota usage merges are rejected with `IO_DATA_INTEGRITY`.
    env.reject_tx(
        "posix_owner_non_bytes_and_nodes",
        wire_tx(vec![Mutation::merge_object(user_key, ObjectValue::None)]),
    )
    .await;
    env.reject_tx(
        "project_usage_non_bytes_and_nodes",
        wire_tx(vec![Mutation::merge_object(project_key, ObjectValue::Some)]),
    )
    .await;

    // Verify `FifoError` status mapping.
    assert_eq!(map_to_status(FifoError::InvalidState.into()), zx::Status::IO_DATA_INTEGRITY);
    assert_eq!(
        map_to_status(FifoError::InvalidConfiguration.into()),
        zx::Status::IO_DATA_INTEGRITY
    );
    assert_eq!(map_to_status(FifoError::BadState.into()), zx::Status::BAD_STATE);
    assert_eq!(map_to_status(FifoError::NoSpace.into()), zx::Status::NO_SPACE);
    assert_eq!(map_to_status(FifoError::Full.into()), zx::Status::SHOULD_WAIT);
    assert_eq!(map_to_status(FifoError::InvalidBatchState.into()), zx::Status::INTERNAL);

    assert_lsm_invariants(&env.store).await;
    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_fifo_ctime_only_update_not_clobbered_by_dirty_vmo_flush() {
    let env = TestEnv::new().await;
    let file_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(file_id, "ctime_race")).unwrap();

    let crtime0 = Timestamp::from_nanos(1_000_000);
    let mtime0 = Timestamp::from_nanos(2_000_000);
    let ctime0 = Timestamp::from_nanos(3_000_000);
    let ctime1 = Timestamp::from_nanos(4_000_000);
    let ctime2 = Timestamp::from_nanos(5_000_000);

    env.client
        .write_tx(&borrowed_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::object(file_id),
            ObjectValue::Object {
                kind: ObjectKind::File { refs: 1 },
                attributes: ObjectAttributes {
                    creation_time: crtime0,
                    modification_time: mtime0,
                    change_time: ctime0,
                    ..Default::default()
                },
                legacy_allocated_size: 0,
            },
        )]))
        .unwrap();
    env.write_file_bytes_and_sync(file_id, &[0x11; 4096]).await;

    let initial_allocated_size = {
        match env.store.tree().find(&ObjectKey::object(file_id)).await.unwrap().unwrap().value {
            ObjectValue::Object { attributes, legacy_allocated_size, .. } => {
                assert_eq!(attributes.creation_time, crtime0);
                assert_eq!(attributes.modification_time, mtime0);
                assert_eq!(attributes.change_time, ctime0);
                let allocated_size =
                    env.store.get_allocated_size(file_id, legacy_allocated_size).await.unwrap();
                assert!(allocated_size > 0);
                allocated_size
            }
            other => panic!("unexpected value: {other:?}"),
        }
    };

    // 1. Dirty the VMO (without Sync), push a `BORROW_METADATA` `ctime`-only `Object` update
    //    through the FIFO, wait for FIFO drain, then Sync (flushing dirty blocks) and verify
    //    neither `ctime` nor `allocated_size` is clobbered.
    let vmo = env.get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    stream_write(&vmo, 4096, &[0x22; 4096]).await;

    env.client
        .write_tx(&borrowed_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::object(file_id),
            ObjectValue::Object {
                kind: ObjectKind::File { refs: 1 },
                attributes: ObjectAttributes {
                    creation_time: crtime0,
                    modification_time: mtime0,
                    change_time: ctime1,
                    ..Default::default()
                },
                legacy_allocated_size: 0,
            },
        )]))
        .unwrap();
    wait_until(|| async {
        matches!(
            env.store.tree().find(&ObjectKey::object(file_id)).await.unwrap(),
            Some(Item {
                value: ObjectValue::Object { attributes, .. },
                ..
            }) if attributes.change_time == ctime1
        )
    })
    .await;

    match env.store.tree().find(&ObjectKey::object(file_id)).await.unwrap().unwrap().value {
        ObjectValue::Object { attributes, legacy_allocated_size, .. } => {
            assert_eq!(attributes.creation_time, crtime0);
            assert_eq!(attributes.modification_time, mtime0);
            assert_eq!(attributes.change_time, ctime1);
            assert_eq!(
                env.store.get_allocated_size(file_id, legacy_allocated_size).await.unwrap(),
                initial_allocated_size
            );
        }
        other => panic!("unexpected value: {other:?}"),
    }

    drop(vmo);
    env.sync(file_id).await.unwrap();

    match env.store.tree().find(&ObjectKey::object(file_id)).await.unwrap().unwrap().value {
        ObjectValue::Object { attributes, legacy_allocated_size, .. } => {
            assert_eq!(attributes.creation_time, crtime0);
            assert_eq!(attributes.modification_time, mtime0);
            assert_eq!(attributes.change_time, ctime1);
            let allocated_size =
                env.store.get_allocated_size(file_id, legacy_allocated_size).await.unwrap();
            assert!(allocated_size > initial_allocated_size);
            assert_eq!(allocated_size, 8192);
        }
        other => panic!("unexpected value: {other:?}"),
    }
    {
        let h =
            ObjectStore::open_object(&env.store, file_id, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 8192);
        assert_eq!(&*h.read_bytes(0..4096).await.unwrap(), &[0x11; 4096][..]);
        assert_eq!(&*h.read_bytes(4096..8192).await.unwrap(), &[0x22; 4096][..]);
    }

    // 2. Clean growing `Truncate` without Sync + non-borrowing `ctime`-only `Object` update
    //    (`ctime2`), then Sync: verifies both updated size and `ctime2` persist cleanly.
    env.proxy.truncate(file_id, 10000).await.unwrap().unwrap();
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_id) }).await;

    env.client
        .write_tx(&wire_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::object(file_id),
            ObjectValue::Object {
                kind: ObjectKind::File { refs: 1 },
                attributes: ObjectAttributes {
                    creation_time: crtime0,
                    modification_time: mtime0,
                    change_time: ctime2,
                    ..Default::default()
                },
                legacy_allocated_size: 0,
            },
        )]))
        .unwrap();
    wait_until(|| async {
        matches!(
            env.store.tree().find(&ObjectKey::object(file_id)).await.unwrap(),
            Some(Item {
                value: ObjectValue::Object { attributes, .. },
                ..
            }) if attributes.change_time == ctime2
        )
    })
    .await;

    env.sync(file_id).await.unwrap();
    match env.store.tree().find(&ObjectKey::object(file_id)).await.unwrap().unwrap().value {
        ObjectValue::Object { attributes, legacy_allocated_size, .. } => {
            assert_eq!(attributes.creation_time, crtime0);
            assert_eq!(attributes.modification_time, mtime0);
            assert_eq!(attributes.change_time, ctime2);
            assert_eq!(
                env.store.get_allocated_size(file_id, legacy_allocated_size).await.unwrap(),
                8192
            );
        }
        other => panic!("unexpected value: {other:?}"),
    }
    {
        let h =
            ObjectStore::open_object(&env.store, file_id, HandleOptions::default()).await.unwrap();
        assert_eq!(h.get_size(), 10000);
    }

    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_opaque_names_xattrs_symlinks_and_dangling_records_accepted() {
    let env = TestEnv::new().await;

    let (sym_empty_id, sym_id) =
        (env.client.alloc_object_id().await, env.client.alloc_object_id().await);
    let long_name = "x".repeat(fio::MAX_NAME_LENGTH as usize);

    let tx = wire_tx(vec![
        Mutation::insert_object(
            ObjectKey::object(sym_empty_id),
            ObjectValue::Object {
                kind: ObjectKind::Symlink { refs: 1, link: vec![].into() },
                attributes: ObjectAttributes::default(),
                legacy_allocated_size: 0,
            },
        ),
        Mutation::insert_object(
            ObjectKey::object(sym_id),
            ObjectValue::Object {
                kind: ObjectKind::Symlink {
                    refs: 1,
                    link: vec![b'z'; MAX_INLINE_SYMLINK_SIZE].into(),
                },
                attributes: ObjectAttributes {
                    project_id: ProjectId::new(7),
                    ..Default::default()
                },
                legacy_allocated_size: 0,
            },
        ),
        Mutation::replace_or_insert_object(
            ObjectKey::child(env.client.root_dir_id, "", DirType::Normal),
            ObjectValue::Child(ChildValue {
                object_id: sym_empty_id,
                object_descriptor: ObjectDescriptor::Symlink,
            }),
        ),
        Mutation::replace_or_insert_object(
            ObjectKey::child(env.client.root_dir_id, "..", DirType::Normal),
            ObjectValue::Child(ChildValue {
                object_id: 999_998,
                object_descriptor: ObjectDescriptor::File,
            }),
        ),
        Mutation::replace_or_insert_object(
            ObjectKey::child(env.client.root_dir_id, "a/b\0c", DirType::Normal),
            ObjectValue::Child(ChildValue {
                object_id: 999_999,
                object_descriptor: ObjectDescriptor::Directory,
            }),
        ),
        Mutation::replace_or_insert_object(
            ObjectKey::child(999_999, &long_name, DirType::Normal),
            ObjectValue::Child(ChildValue {
                object_id: sym_id,
                object_descriptor: ObjectDescriptor::Symlink,
            }),
        ),
        Mutation::replace_or_insert_object(
            ObjectKey {
                object_id: env.client.root_dir_id,
                data: ObjectKeyData::EncryptedCasefoldChild(EncryptedCasefoldChild {
                    hash_code: 0,
                    name: vec![],
                }),
            },
            ObjectValue::Child(ChildValue {
                object_id: sym_id,
                object_descriptor: ObjectDescriptor::Symlink,
            }),
        ),
        Mutation::replace_or_insert_object(
            ObjectKey::extended_attribute(999_999, vec![]),
            ObjectValue::inline_extended_attribute(vec![0xef; MAX_INLINE_XATTR_SIZE]),
        ),
    ]);
    env.client.write_tx(&tx).unwrap();

    env.client.proxy.close().await.unwrap().unwrap();
    env.remote_vol.wait().await;
    assert!(env.remote_vol.is_closed());

    env.store.flush().await.expect("compacting opaque volume records must succeed");
    assert!(
        env.store
            .tree()
            .find(&ObjectKey::child(999_999, &long_name, DirType::Normal))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        env.store
            .tree()
            .find(&ObjectKey::extended_attribute(999_999, vec![]))
            .await
            .unwrap()
            .is_some()
    );
    fsck::fsck(env.fs.clone()).await.expect("filesystem fsck failed");
    env.fs.close().await.unwrap();
}

#[fuchsia::test]
async fn test_read_only_dirty_journal_does_not_hang() {
    const RECLAIM_SIZE: u64 = 32_768;
    let device = DeviceHolder::new(FakeDevice::new(65536, 4096));
    let fs = new_test_fs_builder()
        .journal_options(JournalOptions { reclaim_size: RECLAIM_SIZE, ..Default::default() })
        .format(device)
        .await
        .unwrap();
    let (file_id, xattr_id, snapshot) = {
        let store = {
            let root_vol = root_volume(fs.clone()).await.unwrap();
            root_vol.new_volume("dirty_ro_vol", Default::default()).await.unwrap()
        };
        let env = TestEnv::from_store(fs, store, None).await;
        let file_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(file_id, "f")).unwrap();
        env.write_file_bytes_and_sync(file_id, b"hello_ro_dirty").await;
        let xattr_id = env.write_xattr(file_id, b"ro_xattr").await.unwrap();
        let xattr_name = b"user.ro".to_vec();
        env.client
            .write_tx(&wire_tx(vec![
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(file_id, xattr_name),
                    ObjectValue::extended_attribute(xattr_id),
                ),
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_attribute_entry(
                        env.client.graveyard_dir_id,
                        file_id,
                        xattr_id,
                    ),
                    ObjectValue::None,
                ),
            ]))
            .unwrap();
        env.sync(file_id).await.unwrap();

        // Pause compactions and commit > 2 * reclaim_size of journal mutations so any naive
        // `check_journal_space()` call on a read-only mount would block indefinitely.
        env.fs.journal().pause_compactions().await;
        for i in 0..96u64 {
            let mut txn = env
                .store
                .new_transaction(
                    lock_keys![LockKey::object(env.store.store_object_id(), file_id)],
                    Options { skip_journal_checks: true, ..Default::default() },
                )
                .await
                .unwrap();
            txn.add(
                env.store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(file_id, format!("user.pad_{i}").into_bytes()),
                    ObjectValue::inline_extended_attribute(vec![0xab; 1024]),
                ),
            );
            txn.commit().await.unwrap();
        }
        env.fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
        let snapshot = env.fs.device().snapshot().unwrap();
        env.fs.journal().resume_compactions();
        env.close().await;
        (file_id, xattr_id, snapshot)
    };

    snapshot.reopen(true);
    let ro_fs = new_test_fs_builder()
        .journal_options(JournalOptions { reclaim_size: RECLAIM_SIZE, ..Default::default() })
        .read_only(true)
        .open(snapshot)
        .await
        .unwrap();
    let root_vol = root_volume(ro_fs.clone()).await.unwrap();
    let store = root_vol.volume("dirty_ro_vol", StoreOptions::default()).await.unwrap();
    let (remote_vol, client) = attach_remote_volume(store, None, None, true).await;

    let vmo = client.get_vmo(file_id, fio::VmoFlags::READ).await.unwrap();
    assert_eq!(stream_read(&vmo, 0, 14).await, b"hello_ro_dirty");
    drop(vmo);
    assert_eq!(client.read_attr(file_id, xattr_id).await.unwrap(), b"ro_xattr");
    client.sync(file_id).await.unwrap();

    let _ = client.proxy.close().await;
    remote_vol.wait().await;
    ro_fs.close().await.unwrap();
}

#[fuchsia::test]
async fn test_pushback_metadata_credit_replenished_by_truncate_and_sync() {
    let env = TestEnv::with_fifo(16, TRANSACTION_METADATA_MAX_AMOUNT).await;
    let big_file = env.client.alloc_object_id().await;
    let consumed_file = env.client.alloc_object_id().await;
    let next_file = env.client.alloc_object_id().await;

    env.client.write_tx(&env.client.make_create_file_tx(big_file, "big")).unwrap();
    env.write_file_bytes_and_sync(big_file, &vec![0x5a; 256 * 1024]).await;

    // Exhaust allocator headroom so consuming one credit leaves < 1 tx credit remaining.
    let hold = env.fs.allocator().reserve_with(None, |limit| limit);
    env.client.write_tx(&env.client.make_create_file_tx(consumed_file, "consumed")).unwrap();
    env.wait_object_exists(consumed_file).await;
    assert!(env.client.writer.lock().available_metadata_space() < TRANSACTION_METADATA_MAX_AMOUNT);
    assert_eq!(
        env.client.write_tx(&env.client.make_create_file_tx(next_file, "next")),
        Err(FifoError::NoSpace)
    );
    drop(hold);

    // Truncate + Sync runs `try_replenish_credits()` without any `BORROW_METADATA` FIFO tx.
    env.proxy.truncate(big_file, 0).await.unwrap().expect("truncate failed");
    env.sync(big_file).await.unwrap();
    wait_until(|| async {
        env.client.writer.lock().available_metadata_space() >= TRANSACTION_METADATA_MAX_AMOUNT
    })
    .await;

    env.client
        .write_tx(&env.client.make_create_file_tx(next_file, "next"))
        .expect("funded tx must succeed after Truncate + Sync replenished credits");
    env.wait_object_exists(next_file).await;
    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_full_fifo_drain_all_and_close_concurrent_write() {
    // 1. `drain_all_pending` drains a full `DEFAULT_FIFO_CAPACITY_SLOTS` FIFO in a single batch.
    {
        let env = TestEnv::with_config(TestVolumeMode::Unencrypted, 65536, None, false).await;
        let mut ids = Vec::with_capacity(DEFAULT_FIFO_CAPACITY_SLOTS as usize);
        for i in 0..DEFAULT_FIFO_CAPACITY_SLOTS {
            let id = env.client.alloc_object_id().await;
            ids.push(id);
            env.client.write_tx(&env.client.make_create_file_tx(id, &format!("full_{i}"))).unwrap();
        }
        let target_id = *ids.last().unwrap();
        let vmo = env.get_vmo(target_id, fio::VmoFlags::READ).await.unwrap();
        drop(vmo);
        assert_eq!(env.remote_vol.state.lock().reader.pending_transactions_count(), 0);
        for id in ids {
            assert!(env.store.tree().find(&ObjectKey::object(id)).await.unwrap().is_some());
        }
        env.close_and_fsck().await;
    }

    // 2. Concurrent peer write during `DrainMode::Close` closes the FIFO with `BAD_STATE`.
    {
        let hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>> = Arc::new(Mutex::new(None));
        let hook_clone = hook.clone();
        let device = DeviceHolder::new(FakeDevice::new(65536, 512));
        let fs = new_test_fs_builder()
            .post_commit_hook(move || {
                if let Some(cb) = hook_clone.lock().take() {
                    cb();
                }
                futures::future::ready(()).boxed()
            })
            .format(device)
            .await
            .unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store =
            root_vol.new_volume("close_concurrent_write", Default::default()).await.unwrap();
        let (remote_vol, client) = attach_remote_volume(
            store.clone(),
            Some((4, DEFAULT_INITIAL_METADATA_CREDITS)),
            None,
            false,
        )
        .await;

        let id1 = client.alloc_object_id().await;
        let id2 = client.alloc_object_id().await;
        client.write_tx(&client.make_create_file_tx(id1, "first")).unwrap();
        let tx2 = client.make_create_file_tx(id2, "concurrent_during_close");
        let writer = client.writer.clone();
        *hook.lock() = Some(Box::new(move || {
            writer.lock().write_transaction(&WireCommand::Transaction(tx2)).unwrap();
        }));

        let res = client.proxy.close().await.unwrap();
        assert_eq!(res, Err(zx::Status::BAD_STATE.into_raw()));
        assert!(remote_vol.is_closed());
        assert!(store.tree().find(&ObjectKey::object(id1)).await.unwrap().is_some());
        assert!(store.tree().find(&ObjectKey::object(id2)).await.unwrap().is_none());
        remote_vol.wait().await;
        fs.close().await.unwrap();
    }
}

#[fuchsia::test]
async fn test_remote_volume_requires_minimum_version() {
    struct OldVersionLayer(Arc<dyn Layer<ObjectKey, ObjectValue>>);

    #[async_trait]
    impl Layer<ObjectKey, ObjectValue> for OldVersionLayer {
        fn handle(&self) -> Option<&dyn LayerObject> {
            self.0.handle()
        }
        async fn seek(
            &self,
            bound: std::ops::Bound<&ObjectKey>,
        ) -> Result<BoxedLayerIterator<'_, ObjectKey, ObjectValue>, Error> {
            self.0.seek(bound).await
        }
        fn len(&self) -> usize {
            self.0.len()
        }
        async fn key_exists(&self, key: &ObjectKey) -> Result<Existence, Error> {
            self.0.key_exists(key).await
        }
        fn lock(&self) -> Option<Arc<DropEvent>> {
            self.0.lock()
        }
        async fn close(&self) {
            self.0.close().await
        }
        fn get_version(&self) -> Version {
            Version { major: REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION.major - 1, minor: 0 }
        }
    }

    let device = DeviceHolder::new(FakeDevice::new(32768, 512));
    let fs = new_test_fs_builder().format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("pre_v68_vol", Default::default()).await.unwrap();
    store.flush().await.unwrap();

    let orig_layers: Vec<Arc<dyn Layer<ObjectKey, ObjectValue>>> =
        store.tree().immutable_layer_set().layers.iter().map(|l| (**l).clone()).collect();
    let old_layers = orig_layers
        .iter()
        .map(|l| Arc::new(OldVersionLayer(l.clone())) as Arc<dyn Layer<ObjectKey, ObjectValue>>)
        .collect();
    store.tree().set_layers(old_layers);
    assert!(store.tree().get_earliest_version() < REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION);

    let err = FxRemoteVolume::new(store.clone(), None).unwrap_err();
    assert!(FxfsError::Unavailable.matches(&err), "expected Unavailable, got {err:?}");

    store.flush_with_reason(FlushReason::UpgradeVersion).await.unwrap();
    assert!(store.tree().get_earliest_version() >= REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION);

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    remote_vol.terminate().await;
    drop(store);
    drop(root_vol);
    fs.close().await.unwrap();
}

#[fuchsia::test]
async fn test_error_propagation_closes_fifo_and_wakes_waiters() {
    // 1. Journal termination closes FIFO, wakes a blocked writer and pending `WatchLayers`,
    // and causes subsequent FIFO/FIDL calls to fail with `BAD_STATE`.
    {
        let env = TestEnv::with_fifo(2, 4 * TRANSACTION_METADATA_MAX_AMOUNT).await;
        let (id1, id2, id3) = (
            env.client.alloc_object_id().await,
            env.client.alloc_object_id().await,
            env.client.alloc_object_id().await,
        );
        let drain_guard = env.remote_vol.drain_state.lock().await;
        env.client.write_tx(&env.client.make_create_file_tx(id1, "f1")).unwrap();
        env.client.write_tx(&env.client.make_create_file_tx(id2, "f2")).unwrap();
        assert_eq!(
            env.client.write_tx(&env.client.make_create_file_tx(id3, "f3")),
            Err(FifoError::Full)
        );

        // Pre-assert `FIFO_WRITABLE_SIGNAL` while full so we deterministically observe
        // `wait_for_room` clear it and drop `writer.lock()` right before `vmo.wait_one`.
        env.client.fifo_vmo.signal(zx::Signals::empty(), FIFO_WRITABLE_SIGNAL).unwrap();
        let writer = env.client.writer.clone();
        let writer_task = fasync::Task::spawn(async move {
            fuchsia_async::unblock(move || FifoWriter::wait_for_room(&writer)).await
        });
        wait_until(|| async {
            env.client
                .fifo_vmo
                .wait_one(FIFO_WRITABLE_SIGNAL, zx::MonotonicInstant::INFINITE_PAST)
                .to_result()
                == Err(zx::Status::TIMED_OUT)
        })
        .await;
        drop(env.client.writer.lock());

        let watch_fut = env.client.proxy.watch_layers();
        wait_until(|| async { env.remote_vol.state.lock().layer_watcher.is_some() }).await;

        env.fs.journal().terminate();
        drop(drain_guard);

        assert_eq!(writer_task.await, Err(FifoError::BadState));
        assert_eq!(watch_fut.await.unwrap(), Err(zx::Status::BAD_STATE.into_raw()));
        assert!(env.remote_vol.is_closed());
        assert_eq!(
            env.client.write_tx(&env.client.make_create_file_tx(id3, "f3")),
            Err(FifoError::BadState)
        );
        assert_eq!(
            env.client.proxy.watch_layers().await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        assert_eq!(env.client.alloc_object_ids(1).await, Err(zx::Status::BAD_STATE));
        assert_eq!(env.client.get_vmo(id1, fio::VmoFlags::READ).await, Err(zx::Status::BAD_STATE));
        assert_eq!(
            env.client.proxy.truncate(id1, 0).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        assert_eq!(
            env.client.proxy.allocate(id1, 0, 4096, fio::AllocateMode::empty()).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        assert_eq!(env.client.sync(id1).await, Err(zx::Status::BAD_STATE));
        assert_eq!(
            env.client
                .proxy
                .enable_verity(id1, &fio::VerificationOptions::default())
                .await
                .unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        env.close().await;
    }

    // 2. Maliciously inflating `available_metadata_space` in the shared VMO header closes FIFO.
    {
        let env = TestEnv::new().await;
        env.client
            .fifo_vmo
            .write(
                &(DEFAULT_INITIAL_METADATA_CREDITS * 10).to_ne_bytes(),
                METADATA_SPACE_OFFSET as u64,
            )
            .unwrap();
        let id1 = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(id1, "tamper")).unwrap();
        wait_until(|| async { env.remote_vol.is_closed() }).await;
        env.close().await;
    }
}

#[fuchsia::test]
async fn test_compaction_seal_watch_layers_and_post_seal_isolation() {
    let env = TestEnv::new().await;

    // 1. Pre-seal transaction left in FIFO without waking consumer is drained by `begin_flush`
    // during `store.flush()` and published as `LayerSet { sequence: 1 }`.
    let f1 = env.client.alloc_object_id().await;
    let drain_guard = env.remote_vol.drain_state.lock().await;
    let res1 = env.client.write_tx(&env.client.make_create_file_tx(f1, "f1")).unwrap();
    assert_eq!(res1.new_layer_seq, None);
    assert_eq!(res1.layers_sealed, 0);
    env.client.fifo_vmo.signal(FIFO_READABLE_SIGNAL, zx::Signals::empty()).unwrap();
    assert_eq!(env.remote_vol.state.lock().reader.pending_transactions_count(), 1);
    drop(drain_guard);

    env.store.flush().await.expect("flush 1 failed");
    let set1 = env.client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(set1.sequence, 1);
    assert_eq!(set1.layers.len(), 1);
    assert!(layers_contain_key(&set1.layers, env.fs.block_size(), &ObjectKey::object(f1)).await);

    // 2. Post-seal transaction reports `new_layer_seq == Some(1)` and stays isolated in the
    // mutable layer (not in `immutable_layer_set`).
    let f2 = env.client.alloc_object_id().await;
    let res2 = env.client.write_tx(&env.client.make_create_file_tx(f2, "f2")).unwrap();
    assert_eq!(res2.new_layer_seq, Some(1));
    assert_eq!(res2.layers_sealed, 1);
    env.wait_object_exists(f2).await;

    {
        let immutable = env.store.tree().immutable_layer_set();
        assert!(immutable.find_map(&ObjectKey::object(f1), |_| ()).await.unwrap().is_some());
        assert!(immutable.find_map(&ObjectKey::object(f2), |_| ()).await.unwrap().is_none());
    }

    // 3. Multiple flushes coalesce in `WatchLayers` to the latest sequence.
    env.store.flush().await.unwrap();
    let f3 = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(f3, "f3")).unwrap();
    env.wait_object_exists(f3).await;
    env.store.flush().await.unwrap();

    let coalesced = env.client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(coalesced.sequence, 3);

    // 4. Concurrent `WatchLayers` returns `ALREADY_BOUND` to the second caller; a subsequent
    // flush wakes the first watcher.
    let fut1 = env.client.proxy.watch_layers();
    let fut2 = env.client.proxy.watch_layers();
    assert_eq!(fut2.await.unwrap(), Err(zx::Status::ALREADY_BOUND.into_raw()));

    let f4 = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(f4, "f4")).unwrap();
    env.wait_object_exists(f4).await;
    env.store.flush().await.unwrap();

    assert_eq!(fut1.await.unwrap().unwrap().sequence, 4);
    assert_eq!(env.remote_vol.get_layer_set().await.unwrap().sequence, 4);

    assert_lsm_invariants(&env.store).await;
    env.close().await;
}

#[fuchsia::test]
async fn test_journal_compact_isolates_malformed_pre_seal_fifo_entry() {
    let env = TestEnv::new().await;
    let root_vol = root_volume(env.fs.clone()).await.unwrap();
    let healthy_store = root_vol.new_volume("healthy_vol", Default::default()).await.unwrap();

    let valid_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(valid_id, "before_corrupt")).unwrap();
    env.client.sync(valid_id).await.unwrap();

    // Queue a malformed pre-seal entry without waking the consumer so `begin_flush` encounters
    // it during `force_compact()`.
    let drain_guard = env.remote_vol.drain_state.lock().await;
    env.client.write_tx(&wire_tx(vec![])).unwrap();
    env.client.fifo_vmo.signal(FIFO_READABLE_SIGNAL, zx::Signals::empty()).unwrap();
    drop(drain_guard);

    env.fs
        .journal()
        .force_compact()
        .await
        .expect("journal compaction must isolate malformed remote FIFO entry");

    env.client.wait_for_closed_signal().await;
    assert!(env.remote_vol.is_closed());
    assert!(!env.fs.journal().is_terminated(), "host journal must remain healthy");
    assert_eq!(
        env.client.proxy.watch_layers().await.unwrap(),
        Err(zx::Status::BAD_STATE.into_raw())
    );

    // Sibling volume continues committing transactions and flushing normally.
    let mut txn =
        healthy_store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
    let healthy_file =
        ObjectStore::create_object(&healthy_store, &mut txn, HandleOptions::default(), None)
            .await
            .unwrap();
    txn.commit().await.unwrap();
    drop(healthy_file);
    healthy_store.flush().await.expect("sibling volume flush must succeed");

    fsck::fsck_volume(&env.fs, healthy_store.store_object_id(), None)
        .await
        .expect("healthy fsck failed");
    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_compaction_seals_without_deadlock_during_active_object_lock() {
    let env = TestEnv::new().await;

    let f1 = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(f1, "f1")).unwrap();
    env.client.sync(f1).await.unwrap();
    env.store.flush().await.expect("initial flush failed");

    let initial_set = env.client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(initial_set.sequence, 1);
    assert_eq!(initial_set.layers.len(), 1);
    drop(initial_set);

    let before_mtime = match env.store.tree().find_value(&ObjectKey::object(f1)).await.unwrap() {
        Some(ObjectValue::Object { attributes, .. }) => attributes.modification_time,
        other => panic!("expected f1 Object record, got {other:?}"),
    };

    // Hold a server-side `txn_lock` on `f1` (simulating an in-flight server data operation).
    // Because FIFO transactions commit without acquiring `LockKey::object`, compaction can still
    // seal and drain queued FIFO mutations on `f1` immediately without deadlocking.
    let obj_lock = env
        .fs
        .lock_manager()
        .txn_lock(lock_keys![LockKey::object(env.store.store_object_id(), f1)])
        .await;

    let f2 = env.client.alloc_object_id().await;
    let drain_guard = env.remote_vol.drain_state.lock().await;
    env.client
        .write_tx(&borrowed_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::object(f1),
            ObjectValue::Object {
                kind: ObjectKind::File { refs: 1 },
                attributes: ObjectAttributes {
                    modification_time: Timestamp::from_nanos(
                        before_mtime.as_nanos().saturating_add(1),
                    ),
                    ..Default::default()
                },
                legacy_allocated_size: 0,
            },
        )]))
        .unwrap();
    env.client.write_tx(&env.client.make_create_file_tx(f2, "f2")).unwrap();
    env.client.fifo_vmo.signal(FIFO_READABLE_SIGNAL, zx::Signals::empty()).unwrap();
    drop(drain_guard);

    let watch_fut = env.client.proxy.watch_layers();
    wait_until(|| async { env.remote_vol.state.lock().layer_watcher.is_some() }).await;

    env.fs
        .journal()
        .force_compact()
        .await
        .expect("force_compact must seal without deadlocking during active object lock");

    let next_set = watch_fut.await.unwrap().unwrap();
    assert_eq!(next_set.sequence, 2);
    assert!(
        layers_contain_key(&next_set.layers, env.fs.block_size(), &ObjectKey::object(f2)).await,
        "sealed LayerSet (sequence 2) must contain f2"
    );
    match env.store.tree().find_value(&ObjectKey::object(f1)).await.unwrap() {
        Some(ObjectValue::Object { attributes, .. }) => {
            assert_eq!(
                attributes.modification_time,
                Timestamp::from_nanos(before_mtime.as_nanos().saturating_add(1))
            );
        }
        other => panic!("expected updated f1 Object record, got {other:?}"),
    }

    drop(obj_lock);
    drop(next_set);
    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_driver_pager_defers_reaping_until_client_drops_layer_lease() {
    let pager = TestVmoDriverPager::new();
    let device = DeviceHolder::new(FakeDevice::new(32768, 512));
    let fs = new_test_fs_builder().driver_pager(Some(pager.clone())).format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("paged_layers_vol", Default::default()).await.unwrap();
    let (remote_vol, client) = attach_remote_volume(
        store.clone(),
        Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
        None,
        true,
    )
    .await;

    let f1 = client.alloc_object_id().await;
    client.write_tx(&client.make_create_file_tx(f1, "f1")).unwrap();
    client.sync(f1).await.unwrap();
    store.flush().await.expect("epoch 1 flush failed");

    let set1 = client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(set1.sequence, 1);
    assert_eq!(set1.layers.len(), 1);
    let l1_file = set1.layers.into_iter().next().unwrap();
    let l1_id = l1_file.object_id;

    // Also issue a second lease for `l1` via `get_layer_set()` to verify multi-lease tracking.
    let set1_dup = remote_vol.get_layer_set().await.expect("get_layer_set failed");
    assert_eq!(set1_dup.layers.len(), 1);
    assert_eq!(set1_dup.layers[0].object_id, l1_id);

    // Client maps the epoch 1 layer VMO into its address space while retaining its lease.
    let l1_vmo_obj = Arc::new(
        // SAFETY: Epoch 1 layer files are sealed and immutable while mapped.
        unsafe { VmoLayerObject::new(l1_file.vmo, l1_file.lease, l1_id, fs.block_size()) }
            .expect("VmoLayerObject::new failed"),
    );
    let l1_layer: Arc<SyncPersistentLayer<ObjectKey, ObjectValue>> =
        SyncPersistentLayer::open(l1_vmo_obj.clone()).expect("SyncPersistentLayer::open failed");
    let f1_key = ObjectKey::object(f1);
    assert!(
        l1_layer
            .seek(Bound::Included(&f1_key))
            .await
            .unwrap()
            .get()
            .is_some_and(|item| item.key == &f1_key)
    );

    // Compact epoch 1 into epoch 2 while the client still holds both leases on `l1`.
    let f2 = client.alloc_object_id().await;
    client.write_tx(&client.make_create_file_tx(f2, "f2")).unwrap();
    client.sync(f2).await.unwrap();
    store
        .flush_with_reason(FlushReason::Journal(ForceMajor::True))
        .await
        .expect("epoch 2 major compaction failed");

    let set2 = client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(set2.sequence, 2);
    assert_eq!(set2.layers.len(), 1);
    let l2_id = set2.layers[0].object_id;
    assert_ne!(l2_id, l1_id, "major compaction must replace epoch 1 layer");
    assert!(layers_contain_key(&set2.layers, fs.block_size(), &f1_key).await);
    assert!(layers_contain_key(&set2.layers, fs.block_size(), &ObjectKey::object(f2)).await);

    // Drop the duplicate lease first; `l1` must remain open and un-reaped while `l1_vmo_obj`
    // still retains its layer lease.
    drop(set1_dup);
    fasync::Timer::new(std::time::Duration::from_millis(20)).await;
    assert!(
        !pager.is_closed(l1_id),
        "superseded layer {l1_id} must not be closed while any client layer lease is live"
    );
    assert!(
        fs.root_store().tree().find(&ObjectKey::object(l1_id)).await.unwrap().is_some(),
        "superseded layer {l1_id} must remain in root_store while any client layer lease is live"
    );
    assert!(
        l1_layer
            .seek(Bound::Included(&f1_key))
            .await
            .unwrap()
            .get()
            .is_some_and(|item| item.key == &f1_key),
        "epoch 1 layer must remain readable across compaction"
    );

    // Dropping the client's layer mapping drops the final `l1` lease, asserting
    // `EVENTPAIR_PEER_CLOSED` and triggering deferred `close_layer()` and tombstoning.
    drop(l1_layer);
    drop(l1_vmo_obj);
    wait_until(|| async {
        pager.is_closed(l1_id)
            && fs.root_store().tree().find(&ObjectKey::object(l1_id)).await.unwrap().is_none()
    })
    .await;

    // Dropping `set2` closes `l2`'s only lease so the next major compaction reaps `l2` inline.
    drop(set2);
    let f3 = client.alloc_object_id().await;
    client.write_tx(&client.make_create_file_tx(f3, "f3")).unwrap();
    client.sync(f3).await.unwrap();
    store
        .flush_with_reason(FlushReason::Journal(ForceMajor::True))
        .await
        .expect("epoch 3 major compaction failed");

    let set3 = client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(set3.sequence, 3);
    assert_eq!(set3.layers.len(), 1);
    assert_ne!(set3.layers[0].object_id, l2_id, "major compaction must replace epoch 2 layer");
    assert!(
        pager.is_closed(l2_id),
        "superseded layer {l2_id} with no live leases must be closed inline during flush"
    );
    assert!(
        fs.root_store().tree().find(&ObjectKey::object(l2_id)).await.unwrap().is_none(),
        "superseded layer {l2_id} with no live leases must be tombstoned inline"
    );

    drop(set3);
    client.proxy.close().await.unwrap().unwrap();
    remote_vol.wait().await;
    fsck::fsck(fs.clone()).await.expect("fsck failed");
    fsck::fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck_volume failed");
    drop((store, root_vol));
    fs.close().await.unwrap();
}

#[fuchsia::test(threads = 4)]
async fn test_unmount_with_pinned_layer_lease_completes_cleanly() {
    let env = TestEnv::new().await;
    let f1 = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(f1, "f1")).unwrap();
    env.client.sync(f1).await.unwrap();
    env.store.flush().await.expect("epoch 1 flush failed");

    let pinned_set = env.client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(pinned_set.sequence, 1);
    assert_eq!(pinned_set.layers.len(), 1);

    let f2 = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(f2, "f2")).unwrap();
    env.client.sync(f2).await.unwrap();
    env.store
        .flush_with_reason(FlushReason::Journal(ForceMajor::True))
        .await
        .expect("epoch 2 major compaction failed");

    // Close and fsck while the client still holds `pinned_set`'s `LayerFile.lease`.
    // `terminate_storage_inner` must wake and drain `layer_reap_scope` before flushing the
    // graveyard rather than hanging on the live lease.
    env.close_and_fsck().await;
    drop(pinned_set);
}

#[fuchsia::test(threads = 4)]
async fn test_pinned_superseded_layers_cap_closes_fifo_and_reclaims() {
    let pager = TestVmoDriverPager::new();
    let device = DeviceHolder::new(FakeDevice::new(32768, 512));
    let fs = new_test_fs_builder().driver_pager(Some(pager.clone())).format(device).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("pinned_cap_vol", Default::default()).await.unwrap();
    let (remote_vol, client) = attach_remote_volume(
        store.clone(),
        Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
        None,
        true,
    )
    .await;

    let mut retained_sets = Vec::new();
    let mut superseded_layer_ids = Vec::new();
    for i in 0..=(MAX_PINNED_SUPERSEDED_LAYERS + 1) {
        let fid = client.alloc_object_id().await;
        client.write_tx(&client.make_create_file_tx(fid, &format!("cap_{i}"))).unwrap();
        client.sync(fid).await.unwrap();
        let reason = if i == 0 {
            FlushReason::Journal(ForceMajor::False)
        } else {
            FlushReason::Journal(ForceMajor::True)
        };
        store.flush_with_reason(reason).await.expect("flush failed");
        // Pin `MAX_PINNED_SUPERSEDED_LAYERS` superseded layers (`i == 1..=MAX`), then exceed the
        // cap on `i == MAX + 1`.
        if i <= MAX_PINNED_SUPERSEDED_LAYERS {
            let set = client.proxy.watch_layers().await.unwrap().unwrap();
            assert_eq!(set.layers.len(), 1);
            superseded_layer_ids.push(set.layers[0].object_id);
            retained_sets.push(set);
        }
    }

    // Exceeding `MAX_PINNED_SUPERSEDED_LAYERS` closes the FIFO, wakes existing deferred reap tasks,
    // and reclaims all superseded layers.
    assert!(remote_vol.is_closed());
    remote_vol.layer_reap_scope.on_no_tasks().await;
    assert_eq!(remote_vol.state.lock().pinned_superseded_layers, 0);
    fs.graveyard().flush().await;
    for lid in superseded_layer_ids {
        assert!(pager.is_closed(lid), "superseded layer {lid} must be closed");
        assert!(
            fs.root_store().tree().find(&ObjectKey::object(lid)).await.unwrap().is_none(),
            "superseded layer {lid} must be tombstoned"
        );
    }

    drop(retained_sets);
    let _ = client.proxy.close().await;
    remote_vol.wait().await;
    fsck::fsck(fs.clone()).await.expect("fsck failed");
    fsck::fsck_volume(&fs, store.store_object_id(), None).await.expect("fsck_volume failed");
    drop((store, root_vol));
    fs.close().await.unwrap();
}

#[fuchsia::test(threads = 4)]
async fn test_sealed_no_compaction_on_clean_encrypted_store() {
    let env = TestEnv::with_mode(TestVolumeMode::Encrypted).await;
    let _f1 = env.create_file("enc_f1").await;
    env.store.flush().await.expect("initial flush failed");

    let set1 = env.client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(set1.sequence, 1);
    let layers_before: Vec<u64> = env
        .store
        .tree()
        .immutable_layer_set()
        .layers
        .iter()
        .filter_map(|l| l.handle().map(|h| h.object_id()))
        .collect();
    assert_eq!(layers_before.len(), 1);

    // 1. Direct `RemoteStoreHooks::begin_flush` on a clean encrypted store must return `Ok(None)`
    // and deliver coalesced `sequence == 2` internally without writing a layer.
    let mut begin_txn = env
        .store
        .new_transaction(
            lock_keys![],
            Options {
                skip_journal_checks: true,
                reservation: ReservationOptions::Borrowed,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    begin_txn.add(env.store.store_object_id(), Mutation::BeginFlush);
    let res = env
        .remote_vol
        .begin_flush(&env.store, FlushReason::Journal(ForceMajor::False), begin_txn)
        .await
        .expect("begin_flush failed");
    assert_eq!(res, None);
    let set2 = env.client.proxy.watch_layers().await.unwrap().unwrap();
    assert_eq!(set2.sequence, 2);
    let layers_after_part1: Vec<u64> = env
        .store
        .tree()
        .immutable_layer_set()
        .layers
        .iter()
        .filter_map(|l| l.handle().map(|h| h.object_id()))
        .collect();
    assert_eq!(layers_after_part1, layers_before);

    // 2. Through `ObjectStore::flush()`: a pending-only FIFO entry that fails validation
    // triggers `flush_unlocked`, skips compaction via `begin_flush` returning `Ok(None)`, and
    // exits cleanly without writing a new layer or consuming an encrypted `cached_keys` entry.
    let drain_guard = env.remote_vol.drain_state.lock().await;
    env.client.write_tx(&wire_tx(vec![])).unwrap();
    env.client.fifo_vmo.signal(FIFO_READABLE_SIGNAL, zx::Signals::empty()).unwrap();
    drop(drain_guard);

    env.store.flush().await.expect("clean encrypted store flush must succeed");
    assert!(env.remote_vol.is_closed());
    let layers_after_part2: Vec<u64> = env
        .store
        .tree()
        .immutable_layer_set()
        .layers
        .iter()
        .filter_map(|l| l.handle().map(|h| h.object_id()))
        .collect();
    assert_eq!(layers_after_part2, layers_before);

    drop((set1, set2));
    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_get_layer_set_clears_matching_pending_layer_set() {
    let env = TestEnv::new().await;
    let _f1 = env.create_file("f1").await;
    env.store.flush().await.expect("initial flush failed");

    assert_eq!(
        env.remote_vol.state.lock().pending_layer_set.as_ref().map(|layers| layers.sequence),
        Some(1)
    );

    let layer_set = env.remote_vol.get_layer_set().await.unwrap();
    assert_eq!(layer_set.sequence, 1);
    assert_eq!(layer_set.layers.len(), 1);
    assert!(env.remote_vol.state.lock().pending_layer_set.is_none());
    assert!(env.remote_vol.state.lock().layer_leases.contains_key(&layer_set.layers[0].object_id));

    let proxy = env.client.proxy.clone();
    let watch_task = fasync::Task::spawn(async move { proxy.watch_layers().await });
    wait_until(|| async { env.remote_vol.state.lock().layer_watcher.is_some() }).await;

    let _f2 = env.create_file("f2").await;
    env.store.flush().await.expect("second flush failed");
    let next_set = watch_task.await.expect("watch_layers FIDL").expect("watch_layers error");
    assert_eq!(next_set.sequence, 2);

    drop((layer_set, next_set));
    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 10)]
async fn test_remote_volume_enable_verity_with_internal_refs_and_cache_sweep() {
    let (fs, mapper) = format_test_fs_with_driver_pager(32768).await;
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("test_remote_internal_refs", Default::default()).await.unwrap();

    let mut transaction =
        store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
    let handle =
        ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
            .await
            .unwrap();
    let object_id = handle.object_id();
    transaction.commit().await.unwrap();
    drop(handle);

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
    remote_vol.serve(server_end.into_stream());

    let write_vmo = proxy
        .get_backing_memory(object_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("get_backing_memory failed");

    let payload = b"remote volume verity with internal refs";
    let write_vmo = fasync::unblock(move || {
        let stream = zx::Stream::create(
            zx::StreamOptions::MODE_READ | zx::StreamOptions::MODE_WRITE,
            &write_vmo,
            0,
        )
        .expect("Stream::create failed");
        stream.write_at(zx::StreamWriteOptions::empty(), 0, payload).expect("stream write failed");
        write_vmo
    })
    .await;

    // Hold internal references matching `flush_all`/`minimize_memory` (`open_cached_vmos`) and an
    // in-flight pager request (`try_keep_open`).
    let cached_nodes = remote_vol.node_cache.open_cached_vmos();
    assert_eq!(cached_nodes.len(), 1);
    let old_vmo = (*cached_nodes[0]).clone();
    let pager_ref = old_vmo.clone().try_keep_open().ok().expect("try_keep_open failed");

    let verity_options = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(vec![1, 2, 3, 4]),
        ..Default::default()
    };

    // `enable_verity` must fail with `UNAVAILABLE` while a child VMO is still alive.
    assert_eq!(
        proxy
            .enable_verity(object_id, &verity_options)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::UNAVAILABLE)
    );
    drop(write_vmo);

    // Once all child VMOs are dropped, `enable_verity` must succeed even while concurrent internal
    // `OpenedNode` references are held.
    proxy
        .enable_verity(object_id, &verity_options)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("enable_verity must succeed despite internal refs");

    // Duplicating an existing `OpenedNode` after `verity_transition` is `Replaced` must not panic.
    let pager_ref_dup = pager_ref.dup();
    drop(pager_ref_dup);

    // Late flushes on the replaced `RemoteVmo` must no-op cleanly.
    cached_nodes[0]
        .paged_handle()
        .unwrap()
        .flush(FlushType::Sync)
        .await
        .expect("late flush should no-op");

    // `open_cached_vmos` must skip the verity `RemoteVmo` cleanly without deadlocking even when
    // releasing `Arc<RemoteVmo>` outside `self.inner.lock()`.
    assert!(remote_vol.node_cache.open_cached_vmos().is_empty());

    // Fetch the driver-paged VMO via `GetBackingMemory` and verify the data reads back.
    let verity_vmo = proxy
        .get_backing_memory(object_id, fio::VmoFlags::READ)
        .await
        .unwrap()
        .map_err(zx::Status::err_from_raw)
        .expect("get_backing_memory after enable_verity failed");
    let read_bytes = fasync::unblock(move || {
        let mut buf = vec![0u8; payload.len()];
        verity_vmo.read(&mut buf, 0).expect("verity VMO read failed");
        buf
    })
    .await;
    assert_eq!(&read_bytes, payload);

    drop(pager_ref);
    drop(cached_nodes);
    drop(old_vmo);

    // Exercise `open_cached_vmos` again while the verity `RemoteVmo` is closed.
    assert!(remote_vol.node_cache.open_cached_vmos().is_empty());

    proxy.close().await.unwrap().unwrap();
    remote_vol.wait().await;
    fs.close().await.expect("close failed");
    mapper.close().await;
}

#[fuchsia::test(threads = 10)]
async fn test_remote_volume_wait_for_verity_transition_commit_and_rollback() {
    let device = DeviceHolder::new(FakeDevice::new(32768, 512));
    let mapper = DeviceMapper::new((*device).clone()).expect("DeviceMapper::new");
    let driver_pager =
        Arc::new(DriverPagerImpl::new(mapper.proxy()).await.expect("DriverPagerImpl::new"));
    let (mut hooks, fs_hooks) = Hooks::new();
    let fs = FxFilesystemBuilder::new()
        .driver_pager(Some(driver_pager))
        .hooks(fs_hooks)
        .format(device)
        .await
        .unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol
        .new_volume("test_remote_wait_verity_transition", Default::default())
        .await
        .unwrap();

    let mut transaction =
        store.new_transaction(LockKeys::default(), Options::default()).await.unwrap();
    let handle1 =
        ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
            .await
            .unwrap();
    let commit_oid = handle1.object_id();
    let handle2 =
        ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
            .await
            .unwrap();
    let rollback_oid = handle2.object_id();
    transaction.commit().await.unwrap();
    drop((handle1, handle2));

    let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
    let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
    remote_vol.serve(server_end.into_stream());

    let verity_options = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(vec![9, 8, 7, 6]),
        ..Default::default()
    };

    // Write and flush both files so `enable_verity` enters its verity commit without needing an
    // earlier flush transaction while `lock_commits()` is held.
    let payload_commit = b"remote volume wait_for_verity_transition commit";
    let payload_rollback = b"remote volume wait_for_verity_transition rollback";
    let mut cached_vmos = Vec::new();
    for (oid, payload) in [(commit_oid, &payload_commit[..]), (rollback_oid, &payload_rollback[..])]
    {
        let write_vmo = proxy
            .get_backing_memory(oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("get_backing_memory failed");
        let data = payload.to_vec();
        let write_vmo = fasync::unblock(move || {
            let stream = zx::Stream::create(
                zx::StreamOptions::MODE_READ | zx::StreamOptions::MODE_WRITE,
                &write_vmo,
                0,
            )
            .expect("Stream::create failed");
            stream.write_at(zx::StreamWriteOptions::empty(), 0, &data).expect("stream write");
            write_vmo
        })
        .await;
        proxy
            .sync(oid, ffxfs::SyncMode::Full)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("sync failed");
        let vmo_arc = {
            let opened = remote_vol.node_cache.open_cached_vmos();
            opened
                .into_iter()
                .find(|v| v.object_id() == oid)
                .map(|v| (*v).clone())
                .expect("expected cached RemoteVmo")
        };
        drop(write_vmo);
        while vmo_arc.open_count() > 0 {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        cached_vmos.push(vmo_arc);
    }
    let rollback_vmo = cached_vmos.pop().expect("rollback_vmo");
    let commit_vmo = cached_vmos.pop().expect("commit_vmo");

    // Part 1: Pause `enable_verity` before commit and verify concurrent `GetBackingMemory`
    // (READ and WRITE), `Sync`, and `Truncate` wait in `wait_for_verity_transition`, then observe
    // the committed driver-paged verity VMO once released.
    {
        let commit_guard = fs.lock_commits().await;
        let enable_fut = proxy.enable_verity(commit_oid, &verity_options);
        let enable_task = fasync::Task::spawn(async move {
            enable_fut.await.unwrap().map_err(zx::Status::err_from_raw)
        });

        while !commit_vmo.is_verity_transition() {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        // Pre-commit `try_keep_open` must succeed while `Transitioning` (and fail once `Replaced`).
        let pre_commit_pager_ref =
            commit_vmo.clone().try_keep_open().ok().expect("pre-commit try_keep_open should work");
        drop(pre_commit_pager_ref);

        let mut get_read_fut = pin!(proxy.get_backing_memory(commit_oid, fio::VmoFlags::READ));
        let mut get_write_fut =
            pin!(proxy.get_backing_memory(commit_oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE));
        let mut sync_fut = pin!(proxy.sync(commit_oid, ffxfs::SyncMode::Full));
        let mut truncate_fut = pin!(proxy.truncate(commit_oid, 0));
        let mut get_descriptor_fut = pin!(proxy.get_verity_descriptor(commit_oid));
        let mut take_modified_fut = pin!(proxy.take_modified(commit_oid));

        assert!(futures::poll!(&mut get_read_fut).is_pending());
        assert!(futures::poll!(&mut get_write_fut).is_pending());
        assert!(futures::poll!(&mut sync_fut).is_pending());
        assert!(futures::poll!(&mut truncate_fut).is_pending());
        assert!(futures::poll!(&mut get_descriptor_fut).is_pending());
        assert!(futures::poll!(&mut take_modified_fut).is_pending());

        // Give the server tasks time to enter `wait_for_verity_transition` and verify they remain
        // parked until `enable_verity` finishes.
        fasync::Timer::new(Duration::from_millis(20)).await;
        assert!(futures::poll!(&mut get_read_fut).is_pending());
        assert!(futures::poll!(&mut get_write_fut).is_pending());
        assert!(futures::poll!(&mut sync_fut).is_pending());
        assert!(futures::poll!(&mut truncate_fut).is_pending());
        assert!(futures::poll!(&mut get_descriptor_fut).is_pending());
        assert!(futures::poll!(&mut take_modified_fut).is_pending());

        drop(commit_guard);

        enable_task.await.expect("enable_verity commit should succeed");
        assert!(commit_vmo.clone().try_keep_open().is_err());

        let verity_vmo = get_read_fut
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("parked GetBackingMemory(READ) should succeed");
        let read_bytes = fasync::unblock(move || {
            let mut buf = vec![0u8; payload_commit.len()];
            verity_vmo.read(&mut buf, 0).expect("verity VMO read failed");
            buf
        })
        .await;
        assert_eq!(&read_bytes, payload_commit);

        assert_eq!(
            get_write_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Err(zx::Status::ACCESS_DENIED)
        );
        sync_fut
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("parked Sync should succeed");
        assert_eq!(
            truncate_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Err(zx::Status::ACCESS_DENIED)
        );
        let (got_opts, got_root) = get_descriptor_fut
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("parked GetVerityDescriptor should succeed after commit");
        assert_eq!(got_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(got_opts.salt, verity_options.salt);
        assert_eq!(got_root.len(), 32);
        assert_eq!(
            take_modified_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Ok(false),
            "parked TakeModified should observe false once enable_verity commits"
        );
    }

    // Part 2: Fail `enable_verity` on commit and verify parked `GetBackingMemory(READ | WRITE)`,
    // `GetVerityDescriptor`, `TakeModified`, and `Truncate` waiters unblock on
    // `abort_verity_transition` and succeed on the restored file. `rollback_vmo` keeps the
    // cached `RemoteVmo` alive across rollback (with `num_children == 0`), and `TakeModified` is
    // verified in a separate rollback pass from `Truncate` so `Truncate` clearing `modified` on
    // success cannot race with `TakeModified`.
    {
        let fail_next_commit = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_next_commit.clone();
        hooks.set_pre_commit(move |_| {
            if fail_flag.swap(false, Ordering::Relaxed) {
                return Err(anyhow!(FxfsError::NoSpace));
            }
            Ok(())
        });

        // Hold `LockKey::object` so `enable_verity` parks in `VerityTransitionState::Transitioning`
        // before attempting its transaction commit (and hitting `pre_commit`).
        let lock_txn = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), rollback_oid)],
                Options::default(),
            )
            .await
            .unwrap();
        let enable_fut = proxy.enable_verity(rollback_oid, &verity_options);
        let enable_task = fasync::Task::spawn(async move {
            enable_fut.await.unwrap().map_err(zx::Status::err_from_raw)
        });

        while !rollback_vmo.is_verity_transition() {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        let mut get_write_fut = pin!(
            proxy.get_backing_memory(rollback_oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
        );
        let mut get_descriptor_fut = pin!(proxy.get_verity_descriptor(rollback_oid));
        let mut take_modified_fut = pin!(proxy.take_modified(rollback_oid));

        assert!(futures::poll!(&mut get_write_fut).is_pending());
        assert!(futures::poll!(&mut get_descriptor_fut).is_pending());
        assert!(futures::poll!(&mut take_modified_fut).is_pending());
        fasync::Timer::new(Duration::from_millis(20)).await;
        assert!(futures::poll!(&mut get_write_fut).is_pending());
        assert!(futures::poll!(&mut get_descriptor_fut).is_pending());
        assert!(futures::poll!(&mut take_modified_fut).is_pending());

        drop(lock_txn);

        assert_eq!(enable_task.await, Err(zx::Status::NO_SPACE));
        assert!(!fail_next_commit.load(Ordering::Relaxed));
        assert!(!rollback_vmo.is_verity_transition());
        assert!(remote_vol.node_cache.contains_key(rollback_oid));

        assert_eq!(
            take_modified_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Ok(true),
            "parked TakeModified should preserve live kernel modified state after rollback"
        );
        let restored_vmo = get_write_fut
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("parked GetBackingMemory(WRITE) should succeed after rollback");
        assert_eq!(
            get_descriptor_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_SUPPORTED)
        );
        drop(restored_vmo);
        wait_until(|| async { rollback_vmo.open_count() == 0 }).await;

        // Second rollback pass: verify parked `Truncate` unblocks and succeeds on rollback.
        fail_next_commit.store(true, Ordering::Relaxed);
        let lock_txn = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), rollback_oid)],
                Options::default(),
            )
            .await
            .unwrap();
        let enable_fut = proxy.enable_verity(rollback_oid, &verity_options);
        let enable_task = fasync::Task::spawn(async move {
            enable_fut.await.unwrap().map_err(zx::Status::err_from_raw)
        });

        wait_until(|| async { rollback_vmo.is_verity_transition() }).await;

        let mut truncate_fut = pin!(proxy.truncate(rollback_oid, 16));
        assert!(futures::poll!(&mut truncate_fut).is_pending());
        fasync::Timer::new(Duration::from_millis(20)).await;
        assert!(futures::poll!(&mut truncate_fut).is_pending());

        drop(lock_txn);

        assert_eq!(enable_task.await, Err(zx::Status::NO_SPACE));
        assert!(!fail_next_commit.load(Ordering::Relaxed));
        assert!(!rollback_vmo.is_verity_transition());
        truncate_fut
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw)
            .expect("parked Truncate should succeed after rollback");
    }

    drop((commit_vmo, rollback_vmo));
    proxy.close().await.unwrap().unwrap();
    remote_vol.wait().await;
    fs.close().await.expect("close failed");
    mapper.close().await;
}

async fn allocated_size_of(store: &ObjectStore, object_id: u64) -> u64 {
    match store.tree().find_value(&ObjectKey::object(object_id)).await.unwrap() {
        Some(ObjectValue::Object { legacy_allocated_size, .. }) => {
            store.get_allocated_size(object_id, legacy_allocated_size).await.unwrap()
        }
        _ => 0,
    }
}

#[fuchsia::test(threads = 4)]
async fn test_purge_object_immediate_and_deferred_while_open() {
    let env = TestEnv::new().await;

    // 1. Clean unlinked objects (`Directory` and `Symlink`) purge immediately.
    let dir_id = env.create_dir("clean_dir").await;
    let sym_id = env.create_symlink("clean_sym", b"target").await;
    let mut unlink_dir_tx = env.client.make_unlink_file_tx(dir_id, "clean_dir");
    unlink_dir_tx.mutations.push(Mutation::replace_or_insert_object(
        ObjectKey::object(env.client.root_dir_id),
        ObjectValue::Object {
            kind: ObjectKind::Directory { sub_dirs: 0, dir_type: DirType::Normal },
            attributes: ObjectAttributes::default(),
            legacy_allocated_size: 0,
        },
    ));
    for (oid, tx) in
        [(dir_id, unlink_dir_tx), (sym_id, env.client.make_unlink_file_tx(sym_id, "clean_sym"))]
    {
        env.client.write_tx(&tx).unwrap();
        env.client.write_purge(oid).unwrap();
        env.wait_object_missing(oid).await;
    }

    // 2. Retained dirty VMO (`open_count == 0`, `dirty: Some`) discards dirty pages cleanly.
    let retained_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(retained_id, "retained")).unwrap();
    env.write_file_bytes(retained_id, &[0x44; 32768]).await;
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(retained_id) }).await;
    env.client.write_tx(&env.client.make_unlink_file_tx(retained_id, "retained")).unwrap();
    env.client.write_purge(retained_id).unwrap();
    assert_eq!(env.sync(retained_id).await, Err(zx::Status::NOT_FOUND));
    assert_eq!(env.remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
    env.fs.graveyard().flush().await;
    assert!(env.store.tree().find(&ObjectKey::object(retained_id)).await.unwrap().is_none());
    assert!(!env.remote_vol.node_cache.is_purging(retained_id));

    // 3. Open dirty child VMO defers tombstoning, blocks RPCs and periodic flushes, and reaps
    // once dropped.
    let deferred_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(deferred_id, "deferred")).unwrap();
    let xattr_id = env.write_xattr(deferred_id, &[0x9c; 512]).await.unwrap();
    let child_vmo =
        env.get_vmo(deferred_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    stream_write(&child_vmo, 0, &[0xee; 8192]).await;
    wait_until(|| async { env.remote_vol.node_cache.contains_key(deferred_id) }).await;

    let pre_purge_alloc = allocated_size_of(&env.store, deferred_id).await;
    assert_eq!(pre_purge_alloc, 4096);

    env.client.write_tx(&env.client.make_unlink_file_tx(deferred_id, "deferred")).unwrap();
    env.client.write_purge(deferred_id).unwrap();
    assert_eq!(env.sync(deferred_id).await, Err(zx::Status::NOT_FOUND));
    assert!(env.remote_vol.node_cache.is_purging(deferred_id));
    assert_eq!(env.get_vmo(deferred_id, fio::VmoFlags::READ).await, Err(zx::Status::NOT_FOUND));
    assert_eq!(env.write_xattr(deferred_id, &[0x11; 300]).await, Err(zx::Status::NOT_FOUND));
    assert_eq!(env.read_attr(deferred_id, xattr_id).await, Err(zx::Status::NOT_FOUND));
    assert!(
        !env.remote_vol.node_cache.open_cached_vmos().iter().any(|n| n.object_id() == deferred_id)
    );

    env.fs.graveyard().flush().await;
    assert!(env.store.tree().find(&ObjectKey::object(deferred_id)).await.unwrap().is_some());
    BackgroundFlushTarget::flush_periodic(env.remote_vol.as_ref()).await;
    stream_write(&child_vmo, 8192, &[0xab; 4096]).await;
    BackgroundFlushTarget::flush_periodic(env.remote_vol.as_ref()).await;
    assert_eq!(allocated_size_of(&env.store, deferred_id).await, pre_purge_alloc);

    drop(child_vmo);
    env.wait_object_missing(deferred_id).await;
    env.fs.graveyard().flush().await;
    assert_eq!(allocated_size_of(&env.store, deferred_id).await, 0);
    assert!(!env.remote_vol.node_cache.is_purging(deferred_id));

    // 4. `Placeholder::commit` racing with `mark_purging` aborts with `NOT_FOUND` and queues reap.
    let race_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(race_id, "race_commit")).unwrap();
    env.client.write_tx(&env.client.make_unlink_file_tx(race_id, "race_commit")).unwrap();
    env.sync(env.client.root_dir_id).await.unwrap();
    let placeholder = match env.remote_vol.node_cache.get_or_reserve(race_id).await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
            panic!("expected placeholder")
        }
    };
    let handle =
        ObjectStore::open_object(&env.remote_vol, race_id, HandleOptions::default()).await.unwrap();
    env.remote_vol.node_cache.mark_purging(race_id);
    assert!(env.remote_vol.node_cache.is_purging(race_id));
    assert_eq!(placeholder.commit(RemoteVmo::new(handle)).err(), Some(zx::Status::NOT_FOUND));
    env.wait_object_missing(race_id).await;

    // 5. Dropping an uncommitted `Placeholder` after `mark_purging` wakes parked waiters with
    // `NOT_FOUND` and transitions `PurgeState::Deferred -> Queued` to reap the object.
    {
        let drop_race_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(drop_race_id, "race_drop")).unwrap();
        env.client.write_tx(&env.client.make_unlink_file_tx(drop_race_id, "race_drop")).unwrap();
        env.sync(env.client.root_dir_id).await.unwrap();
        let placeholder =
            match env.remote_vol.node_cache.get_or_reserve(drop_race_id).await.unwrap() {
                NodeGetResult::Placeholder(p) => p,
                NodeGetResult::Vmo(_) | NodeGetResult::VerityTransition(_) => {
                    panic!("expected placeholder")
                }
            };
        struct WakeCounter(AtomicUsize);
        impl Wake for WakeCounter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let wakes = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(wakes.clone());
        let mut waiter = pin!(env.remote_vol.node_cache.get_or_reserve(drop_race_id));
        assert!(Future::poll(waiter.as_mut(), &mut Context::from_waker(&waker)).is_pending());
        assert!(env.remote_vol.has_placeholder_waiter_for_test(drop_race_id));
        env.remote_vol.node_cache.mark_purging(drop_race_id);
        assert!(env.remote_vol.node_cache.is_purging(drop_race_id));
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
        assert!(env.remote_vol.has_placeholder_waiter_for_test(drop_race_id));
        assert!(env.store.tree().exists(&ObjectKey::object(drop_race_id)).await.unwrap());
        drop(placeholder);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            Future::poll(waiter.as_mut(), &mut Context::from_waker(&waker)),
            Poll::Ready(Err(zx::Status::NOT_FOUND))
        ));
        env.wait_object_missing(drop_race_id).await;
    }

    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_purge_xattr_reclaims_via_graveyard() {
    let payload = vec![0x7a_u8; MAX_INLINE_XATTR_SIZE + 4096];
    let name = b"user.big_xattr".to_vec();

    // 1. Out-of-line xattr purge queues asynchronous graveyard reaping off `drain_state`, so
    // draining a `Purge(oid, Some(attr_id))` cannot AB-BA deadlock with a foreground RPC holding
    // `LockKey::object(store_id, oid)`.
    let (device, crash_oid, crash_attr) = {
        let mut env = TestEnv::new().await;
        let oid = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(oid, "xattr_file")).unwrap();
        let attr_id = env.write_xattr(oid, &payload).await.unwrap();
        env.client
            .write_tx(&wire_tx(vec![
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(oid, name.clone()),
                    ObjectValue::extended_attribute(attr_id),
                ),
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_attribute_entry(env.client.graveyard_dir_id, oid, attr_id),
                    ObjectValue::None,
                ),
            ]))
            .unwrap();
        env.sync(oid).await.unwrap();
        let before_alloc = allocated_size_of(&env.store, oid).await;
        assert!(before_alloc > 0);

        env.client
            .write_tx(&borrowed_tx(vec![
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(oid, name.clone()),
                    ObjectValue::None,
                ),
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_attribute_entry(env.client.graveyard_dir_id, oid, attr_id),
                    ObjectValue::Some,
                ),
            ]))
            .unwrap();
        // Hold `LockKey::object(store_id, oid)` across `Purge` drain to prove `handle_wire_purge`
        // does not acquire the object lock under `drain_state`.
        let obj_lock = env
            .fs
            .lock_manager()
            .write_lock(lock_keys![LockKey::object(env.store.store_object_id(), oid)])
            .await;
        env.client.write_purge_attr(oid, attr_id).unwrap();
        env.remote_vol.drain_all_pending().await.unwrap();
        assert!(env.remote_vol.node_cache.is_attribute_purging(oid, attr_id));

        // While the attribute purge is queued behind `obj_lock`, duplicate `Purge` rejects and
        // closes the FIFO without blocking on `obj_lock`. Release `obj_lock` before `terminate()`
        // (which flushes the graveyard).
        env.client
            .write_cmd(&WireCommand::Purge { object_id: oid, attribute_id: Some(attr_id) })
            .unwrap();
        env.client.wait_for_closed_signal().await;
        assert!(env.remote_vol.is_closed());
        drop(obj_lock);
        env.reattach().await;
        env.fs.graveyard().flush().await;
        assert!(!env.remote_vol.node_cache.is_attribute_purging(oid, attr_id));

        assert_eq!(allocated_size_of(&env.store, oid).await, 0);
        assert!(
            env.store
                .tree()
                .find_value(&ObjectKey::attribute(oid, attr_id, AttributeKey::Attribute))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            env.store
                .tree()
                .find_value(&ObjectKey::graveyard_attribute_entry(
                    env.client.graveyard_dir_id,
                    oid,
                    attr_id,
                ))
                .await
                .unwrap()
                .is_none()
        );

        // Also verify a FIFO transaction trying to re-link a queued purging attribute is rejected.
        let attr_id2 = env.write_xattr(oid, &payload).await.unwrap();
        let obj_lock2 = env
            .fs
            .lock_manager()
            .write_lock(lock_keys![LockKey::object(env.store.store_object_id(), oid)])
            .await;
        env.client.write_purge_attr(oid, attr_id2).unwrap();
        env.remote_vol.drain_all_pending().await.unwrap();
        assert!(env.remote_vol.node_cache.is_attribute_purging(oid, attr_id2));
        env.client
            .write_tx(&wire_tx(vec![Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(oid, name),
                ObjectValue::extended_attribute(attr_id2),
            )]))
            .unwrap();
        env.client.wait_for_closed_signal().await;
        assert!(env.remote_vol.is_closed());
        drop(obj_lock2);
        env.reattach().await;
        env.fs.graveyard().flush().await;
        assert_eq!(allocated_size_of(&env.store, oid).await, 0);

        // 2. Abandoned staged xattr left in graveyard is reaped by `initial_reap` on remount.
        let crash_attr = env.write_xattr(oid, &payload).await.unwrap();
        assert!(allocated_size_of(&env.store, oid).await > 0);
        let (device, _, _) = env.close_and_take_device().await;
        (device, oid, crash_attr)
    };

    device.reopen(false);
    let fs = fxfs::filesystem::FxFilesystem::open(device).await.unwrap();
    let store = root_volume(fs.clone())
        .await
        .unwrap()
        .volume("remote_test_vol", StoreOptions::default())
        .await
        .unwrap();
    fs.graveyard().flush().await;
    assert_eq!(allocated_size_of(&store, crash_oid).await, 0);
    assert!(
        store
            .tree()
            .find_value(&ObjectKey::attribute(crash_oid, crash_attr, AttributeKey::Attribute))
            .await
            .unwrap()
            .is_none()
    );
    fsck::fsck_with_options(
        fs.clone(),
        &fsck::FsckOptions { fail_on_warning: true, ..Default::default() },
    )
    .await
    .unwrap();
    drop(store);
    fs.close().await.unwrap();
}

#[fuchsia::test(threads = 4)]
#[ignore = "TODO(https://fxbug.dev/599438011): fails until unfunded extra journal space is supported"]
async fn test_purge_full_disk_replenishes_credits() {
    let env = TestEnv::new().await;

    // File with data extents to free via `Purge(oid, None)`.
    let victim_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(victim_id, "victim")).unwrap();
    env.write_file_bytes_and_sync(victim_id, &[0xcd; 256 * 1024]).await;

    // Out-of-line xattrs are capped below `TRANSACTION_METADATA_MAX_AMOUNT`, so allocate three
    // 60 KiB xattrs whose combined reclamation exceeds one transaction credit unit.
    let xattr_host = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(xattr_host, "xattr_host")).unwrap();
    let mut xattrs = Vec::new();
    let mut link_mutations = Vec::new();
    for idx in 0..3 {
        let name = format!("user.big_{idx}").into_bytes();
        let attr_id = env.write_xattr(xattr_host, &[0xb0; 60 * 1024]).await.unwrap();
        link_mutations.push(Mutation::replace_or_insert_object(
            ObjectKey::extended_attribute(xattr_host, name.clone()),
            ObjectValue::extended_attribute(attr_id),
        ));
        link_mutations.push(Mutation::replace_or_insert_object(
            ObjectKey::graveyard_attribute_entry(env.client.graveyard_dir_id, xattr_host, attr_id),
            ObjectValue::None,
        ));
        xattrs.push((name, attr_id));
    }
    env.client.write_tx(&wire_tx(link_mutations)).unwrap();
    env.sync(xattr_host).await.unwrap();

    // Reattach with 0 free space so FIFO starts with 0 credits.
    env.client.proxy.close().await.unwrap().unwrap();
    env.remote_vol.wait().await;
    let hold = env.fs.allocator().reserve_with(None, |avail| avail);
    let (remote_vol, client) = attach_remote_volume(env.store.clone(), None, None, true).await;
    assert_eq!(client.writer.lock().available_metadata_space(), 0);

    let new_id1 = client.alloc_object_id().await;
    assert_eq!(
        client.write_tx(&client.make_create_file_tx(new_id1, "rec1")),
        Err(FifoError::NoSpace)
    );

    // Asynchronous xattr purges replenish credits via `did_tombstone_attribute` while `hold` is
    // active.
    let mut unlink_mutations = Vec::new();
    for (name, attr_id) in &xattrs {
        unlink_mutations.push(Mutation::replace_or_insert_object(
            ObjectKey::extended_attribute(xattr_host, name.clone()),
            ObjectValue::None,
        ));
        unlink_mutations.push(Mutation::replace_or_insert_object(
            ObjectKey::graveyard_attribute_entry(client.graveyard_dir_id, xattr_host, *attr_id),
            ObjectValue::Some,
        ));
    }
    client.write_tx(&borrowed_tx(unlink_mutations)).unwrap();
    for (_, attr_id) in &xattrs {
        client.write_purge_attr(xattr_host, *attr_id).unwrap();
    }
    wait_until(|| async {
        client.writer.lock().available_metadata_space() >= TRANSACTION_METADATA_MAX_AMOUNT
    })
    .await;
    client.write_tx(&client.make_create_file_tx(new_id1, "rec1")).unwrap();

    // Drain credits again, then unlink `victim_id` via `BORROW_METADATA` + `Purge` and verify
    // `did_tombstone_object` replenishes credits automatically.
    client.sync(new_id1).await.unwrap();
    let leftover = client.writer.lock().available_metadata_space();
    assert!(leftover > 0);
    {
        let drain = remote_vol.drain_state.lock().await;
        let amt = drain.credit_reservation.amount();
        drain.credit_reservation.give_back(amt);
        remote_vol.state.lock().reader.set_available_metadata_space(0);
    }
    let _hold2 = env.fs.allocator().reserve_with(None, |avail| avail);
    let new_id2 = client.alloc_object_id().await;
    assert_eq!(
        client.write_tx(&client.make_create_file_tx(new_id2, "rec2")),
        Err(FifoError::NoSpace)
    );

    client.write_tx(&client.make_unlink_file_tx(victim_id, "victim")).unwrap();
    client.write_purge(victim_id).unwrap();
    wait_until(|| async {
        client.writer.lock().available_metadata_space() >= TRANSACTION_METADATA_MAX_AMOUNT
    })
    .await;
    client.write_tx(&client.make_create_file_tx(new_id2, "rec2")).unwrap();

    client.proxy.close().await.unwrap().unwrap();
    remote_vol.wait().await;
    drop((_hold2, hold));
    let store_id = env.store.store_object_id();
    drop((env.proxy, env.client, env.remote_vol, env.root_dir, env.store));
    fsck::fsck_volume_with_options(
        &env.fs,
        &fsck::FsckOptions { fail_on_warning: true, ..Default::default() },
        store_id,
        None,
    )
    .await
    .unwrap();
    env.fs.close().await.unwrap();
}

#[fuchsia::test]
async fn test_purge_rejects_invalid_duplicate_and_purging_mutations() {
    let mut env = TestEnv::new().await;
    let live_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(live_id, "live")).unwrap();
    let live_xattr = env.write_xattr(live_id, &[0x24; 512]).await.unwrap();
    env.client
        .write_tx(&wire_tx(vec![
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(live_id, b"user.live".to_vec()),
                ObjectValue::extended_attribute(live_xattr),
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    env.client.graveyard_dir_id,
                    live_id,
                    live_xattr,
                ),
                ObjectValue::None,
            ),
        ]))
        .unwrap();
    env.sync(live_id).await.unwrap();

    // Reserved, live, and non-xattr purges close the FIFO.
    let bad_cmds = [
        ("invalid oid", WireCommand::Purge { object_id: INVALID_OBJECT_ID, attribute_id: None }),
        ("root dir", WireCommand::Purge { object_id: env.client.root_dir_id, attribute_id: None }),
        (
            "graveyard dir",
            WireCommand::Purge { object_id: env.client.graveyard_dir_id, attribute_id: None },
        ),
        (
            "internal dir",
            WireCommand::Purge {
                object_id: env.store.internal_directory_object_id(),
                attribute_id: None,
            },
        ),
        ("live object", WireCommand::Purge { object_id: live_id, attribute_id: None }),
        ("live xattr", WireCommand::Purge { object_id: live_id, attribute_id: Some(live_xattr) }),
        (
            "non-xattr id",
            WireCommand::Purge { object_id: live_id, attribute_id: Some(AttributeId::DATA) },
        ),
    ];
    for (label, cmd) in bad_cmds {
        env.reject_cmd(label, &cmd).await;
    }

    // Duplicate `Purge(oid)` while deferred and FIFO mutations targeting purging objects both
    // close the FIFO without panicking.
    async fn stage_purging_file(env: &TestEnv, idx: usize) -> (u64, zx::Vmo) {
        let name = format!("purging_{idx}");
        let oid = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(oid, &name)).unwrap();
        let pinned = env.get_vmo(oid, fio::VmoFlags::READ).await.unwrap();
        env.client.write_tx(&env.client.make_unlink_file_tx(oid, &name)).unwrap();
        env.client.write_purge(oid).unwrap();
        wait_until(|| async { env.remote_vol.node_cache.is_purging(oid) }).await;
        (oid, pinned)
    }

    let (oid0, pinned0) = stage_purging_file(&env, 0).await;
    env.reject_tx(
        "mutate purging object",
        wire_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::object(oid0),
            ObjectValue::Object {
                kind: ObjectKind::File { refs: 1 },
                attributes: ObjectAttributes::default(),
                legacy_allocated_size: 0,
            },
        )]),
    )
    .await;
    drop(pinned0);

    let (oid1, pinned1) = stage_purging_file(&env, 1).await;
    env.reject_tx(
        "child referencing purging object",
        wire_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::child(env.client.root_dir_id, "resurrect", DirType::Normal),
            ObjectValue::Child(ChildValue {
                object_id: oid1,
                object_descriptor: ObjectDescriptor::File,
            }),
        )]),
    )
    .await;
    drop(pinned1);

    let (oid2, pinned2) = stage_purging_file(&env, 2).await;
    env.reject_tx(
        "graveyard mutation on purging object",
        wire_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::graveyard_entry(env.client.graveyard_dir_id, oid2),
            ObjectValue::None,
        )]),
    )
    .await;
    drop(pinned2);

    let (oid3, _pinned3) = stage_purging_file(&env, 3).await;
    env.reject_cmd(
        "dup purge while deferred",
        &WireCommand::Purge { object_id: oid3, attribute_id: None },
    )
    .await;

    // `oid3` has already been reaped during teardown; duplicate post-reap `Purge` also closes.
    env.wait_object_missing(oid3).await;
    env.reject_cmd(
        "dup purge after reap",
        &WireCommand::Purge { object_id: oid3, attribute_id: None },
    )
    .await;

    // Duplicate `Purge(oid, Some(attr_id))` after asynchronous xattr reap also closes the FIFO.
    let xattr_oid = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(xattr_oid, "xattr_dup_reap")).unwrap();
    let xattr_id =
        env.write_xattr(xattr_oid, &vec![0x5a_u8; MAX_INLINE_XATTR_SIZE + 4096]).await.unwrap();
    env.client.write_purge_attr(xattr_oid, xattr_id).unwrap();
    env.sync(xattr_oid).await.unwrap();
    env.fs.graveyard().flush().await;
    env.reject_cmd(
        "dup xattr purge after reap",
        &WireCommand::Purge { object_id: xattr_oid, attribute_id: Some(xattr_id) },
    )
    .await;

    // `Purge(oid, Some(attr_id))` targeting an object in `PurgeState::Deferred` closes the FIFO.
    let oid4 = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(oid4, "purging_xattr")).unwrap();
    let oid4_xattr =
        env.write_xattr(oid4, &vec![0x5b_u8; MAX_INLINE_XATTR_SIZE + 4096]).await.unwrap();
    let pinned4 = env.get_vmo(oid4, fio::VmoFlags::READ).await.unwrap();
    env.client.write_tx(&env.client.make_unlink_file_tx(oid4, "purging_xattr")).unwrap();
    env.client.write_purge(oid4).unwrap();
    wait_until(|| async { env.remote_vol.node_cache.is_purging(oid4) }).await;
    env.reject_cmd(
        "xattr purge on deferred purging object",
        &WireCommand::Purge { object_id: oid4, attribute_id: Some(oid4_xattr) },
    )
    .await;
    drop(pinned4);
    env.wait_object_missing(oid4).await;

    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_unmount_with_deferred_purging_vmo_completes_cleanly() {
    let env = TestEnv::new().await;
    let fid = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(fid, "unmount_purging")).unwrap();
    let vmo = env.get_vmo(fid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    stream_write(&vmo, 0, &[0xfe; 8192]).await;

    env.client.write_tx(&env.client.make_unlink_file_tx(fid, "unmount_purging")).unwrap();
    env.client.write_purge(fid).unwrap();
    wait_until(|| async { env.remote_vol.node_cache.is_purging(fid) }).await;

    // Unmount and fsck while the client still holds `vmo`; `terminate_storage` must break the
    // watch, discard dirty pages, and flush the graveyard cleanly.
    env.client.proxy.close().await.unwrap().unwrap();
    env.remote_vol.wait().await;
    assert_eq!(env.remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
    assert!(env.store.tree().find(&ObjectKey::object(fid)).await.unwrap().is_none());

    let opts = fsck::FsckOptions { fail_on_warning: true, ..Default::default() };
    fsck::fsck_with_options(env.fs.clone(), &opts).await.expect("fsck failed");
    fsck::fsck_volume_with_options(
        &env.fs,
        &opts,
        env.store.store_object_id(),
        env.crypt.map(|c| c as Arc<dyn Crypt>),
    )
    .await
    .expect("fsck_volume failed");
    env.fs.close().await.unwrap();
    if let Some(mapper) = env.mapper {
        mapper.close().await;
    }
    drop(vmo);
}

#[fuchsia::test(threads = 4)]
async fn test_concurrent_rpc_racing_with_purge() {
    let env = TestEnv::new().await;
    for i in 0..8usize {
        let fid = env.client.alloc_object_id().await;
        let name = format!("race_{i}");
        env.client.write_tx(&env.client.make_create_file_tx(fid, &name)).unwrap();
        env.write_file_bytes_and_sync(fid, &[0x55; 16384]).await;
        let attr_id = env.write_xattr(fid, &[0x66; 512]).await.unwrap();

        let proxy = env.proxy.clone();
        let client = &env.client;
        let unlink_tx = client.make_unlink_file_tx(fid, &name);
        let rpc_fut = async {
            let (trunc, sync, write_attr, read_attr) = futures::join!(
                proxy.truncate(fid, 0),
                proxy.sync(fid, ffxfs::SyncMode::Full),
                proxy.write_attribute(
                    fid,
                    ffxfs::AttributeTarget::NewExtendedAttribute,
                    &[0x77; 300],
                ),
                proxy.read_attribute(fid, attr_id.raw()),
            );
            for res in [
                trunc.unwrap(),
                sync.unwrap(),
                write_attr.unwrap().map(|_| ()),
                read_attr.unwrap().map(|_| ()),
            ] {
                assert!(res == Ok(()) || res == Err(zx::Status::NOT_FOUND.into_raw()));
            }
        };
        let fifo_fut = async {
            client.write_tx(&unlink_tx).unwrap();
            client.write_purge(fid).unwrap();
        };
        futures::future::join(rpc_fut, fifo_fut).await;
        env.wait_object_missing(fid).await;
    }
    env.fs.graveyard().flush().await;
    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 10)]
async fn test_purge_during_enable_verity_commit_and_rollback() {
    let device = DeviceHolder::new(FakeDevice::new(32768, 512));
    let mapper = DeviceMapper::new((*device).clone()).expect("DeviceMapper::new");
    let driver_pager =
        Arc::new(DriverPagerImpl::new(mapper.proxy()).await.expect("DriverPagerImpl::new"));
    let (mut hooks, fs_hooks) = Hooks::new();
    let fs = FxFilesystemBuilder::new()
        .driver_pager(Some(driver_pager))
        .hooks(fs_hooks)
        .format(device)
        .await
        .unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store =
        root_vol.new_volume("test_purge_verity", NewChildStoreOptions::default()).await.unwrap();
    let mut env = TestEnv::from_store_with_config(
        fs,
        store,
        None,
        Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
        true,
    )
    .await;
    env.mapper = Some(mapper);

    let verity_options = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(vec![7, 6, 5, 4]),
        ..Default::default()
    };

    // Helper to create, populate, flush, and obtain the cached `Arc<RemoteVmo>` at open_count 0.
    let prepare_cached_file = |oid: u64, name: &str, data: &[u8]| {
        let env = &env;
        let name = name.to_string();
        let data = data.to_vec();
        async move {
            env.client.write_tx(&env.client.make_create_file_tx(oid, &name)).unwrap();
            let write_vmo =
                env.get_vmo(oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
            stream_write(&write_vmo, 0, &data).await;
            env.sync(oid).await.unwrap();
            let vmo_arc = env
                .remote_vol
                .node_cache
                .open_cached_vmos()
                .into_iter()
                .find(|v| v.object_id() == oid)
                .map(|v| (*v).clone())
                .expect("expected cached RemoteVmo");
            drop(write_vmo);
            wait_until(|| async { vmo_arc.open_count() == 0 }).await;
            vmo_arc
        }
    };

    // Part 1: Purge arrives while `enable_verity` is parked in Transitioning and commits.
    // Tombstoning must wait until both `old` (`pre_commit_ref`) and `replacement` close.
    let commit_oid = env.client.alloc_object_id().await;
    let commit_vmo =
        prepare_cached_file(commit_oid, "verity_purge_commit", b"commit payload").await;
    env.client
        .write_tx(&env.client.make_unlink_file_tx(commit_oid, "verity_purge_commit"))
        .unwrap();
    env.sync(env.client.root_dir_id).await.unwrap();

    {
        let commit_guard = env.fs.lock_commits().await;
        let proxy = env.proxy.clone();
        let opts = verity_options.clone();
        let enable_task = fasync::Task::spawn(async move {
            proxy.enable_verity(commit_oid, &opts).await.unwrap().map_err(zx::Status::err_from_raw)
        });

        wait_until(|| async { commit_vmo.is_verity_transition() }).await;

        let pre_commit_ref =
            commit_vmo.clone().try_keep_open().ok().expect("pre-commit try_keep_open should work");
        let mut get_read_fut = pin!(env.proxy.get_backing_memory(commit_oid, fio::VmoFlags::READ));
        let mut write_attr_fut = pin!(env.proxy.write_attribute(
            commit_oid,
            ffxfs::AttributeTarget::NewExtendedAttribute,
            &[0x42; 32],
        ));
        let mut sync_fut = pin!(env.proxy.sync(commit_oid, ffxfs::SyncMode::Full));
        assert!(futures::poll!(&mut get_read_fut).is_pending());
        assert!(futures::poll!(&mut write_attr_fut).is_pending());
        assert!(futures::poll!(&mut sync_fut).is_pending());
        fasync::Timer::new(Duration::from_millis(20)).await;
        assert!(futures::poll!(&mut get_read_fut).is_pending());
        assert!(futures::poll!(&mut write_attr_fut).is_pending());
        assert!(futures::poll!(&mut sync_fut).is_pending());

        env.client.write_purge(commit_oid).unwrap();
        wait_until(|| async { env.remote_vol.node_cache.is_purging(commit_oid) }).await;

        assert_eq!(
            get_read_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_FOUND)
        );
        assert_eq!(
            write_attr_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_FOUND)
        );
        assert_eq!(
            sync_fut.await.unwrap().map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_FOUND)
        );

        drop(commit_guard);
        enable_task.await.expect("enable_verity commit should succeed");

        // While `pre_commit_ref` is held on the old VMO, purge remains deferred across the
        // replacement verity VMO.
        env.fs.graveyard().flush().await;
        assert!(env.remote_vol.node_cache.is_purging(commit_oid));
        assert!(
            env.store.tree().find_value(&ObjectKey::object(commit_oid)).await.unwrap().is_some()
        );

        drop(pre_commit_ref);
        drop(commit_vmo);
        env.wait_object_missing(commit_oid).await;
    }

    // Part 2: Purge arrives while `enable_verity` is parked and rolls back on pre-commit error.
    // `to_be_purged` must be preserved across rollback and reap once `extra_ref` drops.
    let rollback_oid = env.client.alloc_object_id().await;
    let rollback_vmo =
        prepare_cached_file(rollback_oid, "verity_purge_rollback", b"rollback payload").await;
    env.client
        .write_tx(&env.client.make_unlink_file_tx(rollback_oid, "verity_purge_rollback"))
        .unwrap();
    env.sync(env.client.root_dir_id).await.unwrap();

    {
        let fail_next_commit = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_next_commit.clone();
        hooks.set_pre_commit(move |_| {
            if fail_flag.swap(false, Ordering::Relaxed) {
                return Err(anyhow!(FxfsError::NoSpace));
            }
            Ok(())
        });

        let lock_txn = env
            .store
            .new_transaction(
                lock_keys![LockKey::object(env.store.store_object_id(), rollback_oid)],
                Options::default(),
            )
            .await
            .unwrap();
        let proxy = env.proxy.clone();
        let opts = verity_options.clone();
        let enable_task = fasync::Task::spawn(async move {
            proxy
                .enable_verity(rollback_oid, &opts)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw)
        });

        wait_until(|| async { rollback_vmo.is_verity_transition() }).await;
        let extra_ref = rollback_vmo
            .clone()
            .try_keep_open()
            .ok()
            .expect("pre-commit try_keep_open should work");

        env.client.write_purge(rollback_oid).unwrap();
        wait_until(|| async { env.remote_vol.node_cache.is_purging(rollback_oid) }).await;

        drop(lock_txn);
        assert_eq!(enable_task.await, Err(zx::Status::NO_SPACE));
        assert!(!fail_next_commit.load(Ordering::Relaxed));
        assert!(!rollback_vmo.is_verity_transition());
        assert!(env.remote_vol.node_cache.is_purging(rollback_oid));
        assert_eq!(
            env.proxy
                .enable_verity(rollback_oid, &verity_options)
                .await
                .unwrap()
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::NOT_FOUND)
        );

        drop(extra_ref);
        drop(rollback_vmo);
        env.wait_object_missing(rollback_oid).await;
    }

    // Part 3: Purge arrives after `replace_for_verity` commits while `old` still holds
    // `Replaced(Some(keepalive))` and a client holds a child VMO on `replacement`. Verify
    // tombstoning stays deferred until both drop (covering both drop orders).
    for drop_old_first in [true, false] {
        let post_oid = env.client.alloc_object_id().await;
        let name = if drop_old_first { "verity_post_old_first" } else { "verity_post_repl_first" };
        let old_vmo = prepare_cached_file(post_oid, name, b"post replace payload").await;

        let commit_guard = env.fs.lock_commits().await;
        let proxy = env.proxy.clone();
        let opts = verity_options.clone();
        let enable_task = fasync::Task::spawn(async move {
            proxy.enable_verity(post_oid, &opts).await.unwrap().map_err(zx::Status::err_from_raw)
        });
        wait_until(|| async { old_vmo.is_verity_transition() }).await;
        let old_ref =
            old_vmo.clone().try_keep_open().ok().expect("pre-commit try_keep_open should work");
        drop(commit_guard);
        enable_task.await.expect("enable_verity commit should succeed");

        let repl_child = env.get_vmo(post_oid, fio::VmoFlags::READ).await.unwrap();
        env.client.write_tx(&env.client.make_unlink_file_tx(post_oid, name)).unwrap();
        env.client.write_purge(post_oid).unwrap();
        wait_until(|| async { env.remote_vol.node_cache.is_purging(post_oid) }).await;

        if drop_old_first {
            drop(old_ref);
            drop(old_vmo);
            env.fs.graveyard().flush().await;
            assert!(env.remote_vol.node_cache.is_purging(post_oid));
            assert!(
                env.store.tree().find_value(&ObjectKey::object(post_oid)).await.unwrap().is_some()
            );
            drop(repl_child);
        } else {
            let repl_vmo = env
                .remote_vol
                .node_cache
                .get_cached_vmo_arc_for_test(post_oid)
                .expect("expected replacement RemoteVmo in cache");
            assert!(!Arc::ptr_eq(&old_vmo, &repl_vmo));
            drop(repl_child);
            wait_until(|| async { repl_vmo.open_count() == 1 }).await;
            env.fs.graveyard().flush().await;
            assert!(env.remote_vol.node_cache.is_purging(post_oid));
            assert!(
                env.store.tree().find_value(&ObjectKey::object(post_oid)).await.unwrap().is_some()
            );
            drop(repl_vmo);
            drop(old_ref);
            drop(old_vmo);
        }
        env.wait_object_missing(post_oid).await;
    }

    // Part 4: Regression test for preempted stale `on_open_count_zero(old)` after
    // `replace_for_verity` + `mark_purging` + keepalive consumption (`Replaced(None)` while
    // `replacement` is still open). `on_open_count_zero(old)` must NOT queue `purge_async`
    // while `replacement` remains open.
    {
        let stale_oid = env.client.alloc_object_id().await;
        let old_vmo =
            prepare_cached_file(stale_oid, "verity_stale_zero_race", b"stale race payload").await;
        env.client
            .write_tx(&env.client.make_unlink_file_tx(stale_oid, "verity_stale_zero_race"))
            .unwrap();
        env.sync(env.client.root_dir_id).await.unwrap();

        let commit_guard = env.fs.lock_commits().await;
        let proxy = env.proxy.clone();
        let opts = verity_options.clone();
        let enable_task = fasync::Task::spawn(async move {
            proxy.enable_verity(stale_oid, &opts).await.unwrap().map_err(zx::Status::err_from_raw)
        });
        wait_until(|| async { old_vmo.is_verity_transition() }).await;
        let old_ref =
            old_vmo.clone().try_keep_open().ok().expect("pre-commit try_keep_open should work");

        // Mark purging before `replace_for_verity` commits so both `old_vmo` and `replacement`
        // carry `to_be_purged = true`.
        env.client.write_purge(stale_oid).unwrap();
        wait_until(|| async { env.remote_vol.node_cache.is_purging(stale_oid) }).await;

        drop(commit_guard);
        enable_task.await.expect("enable_verity commit should succeed");

        // Pin `replacement` open via `try_keep_open` while `old_ref` still holds the keepalive,
        // then drop `old_ref` so `old_vmo` transitions to `open_count == 0`,
        // `to_be_purged == true`, and `VerityTransitionState::Replaced(None)` while `replacement`
        // stays open.
        let repl_vmo = env
            .remote_vol
            .node_cache
            .get_cached_vmo_arc_for_test(stale_oid)
            .expect("expected replacement RemoteVmo in cache");
        assert!(!Arc::ptr_eq(&old_vmo, &repl_vmo));
        let repl_ref =
            repl_vmo.clone().try_keep_open().ok().expect("replacement keepalive should keep open");
        drop(old_ref);
        assert_eq!(old_vmo.open_count(), 0);

        // Simulate a preempted earlier `on_open_count_zero(old_vmo)` resuming now: `old_vmo`
        // observes `open_count == 0`, `to_be_purged == true`, and `Replaced(None)`, yet must NOT
        // queue `purge_async` because `is_replaced` is true and `replacement` is still open.
        env.remote_vol.node_cache.on_open_count_zero_for_test(old_vmo.clone());
        env.fs.graveyard().flush().await;
        assert!(env.remote_vol.node_cache.is_purging(stale_oid));
        assert!(env.store.tree().exists(&ObjectKey::object(stale_oid)).await.unwrap());

        drop(repl_ref);
        drop(repl_vmo);
        drop(old_vmo);
        env.wait_object_missing(stale_oid).await;
    }

    // Part 5: Calling `enable_verity` on an already-purging object returns `NOT_FOUND`.
    let purging_oid = env.client.alloc_object_id().await;
    env.client
        .write_tx(&env.client.make_create_file_tx(purging_oid, "verity_already_purging"))
        .unwrap();
    let hold_vmo =
        env.get_vmo(purging_oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    stream_write(&hold_vmo, 0, b"purging payload").await;
    env.sync(purging_oid).await.unwrap();
    env.client
        .write_tx(&env.client.make_unlink_file_tx(purging_oid, "verity_already_purging"))
        .unwrap();
    env.sync(env.client.root_dir_id).await.unwrap();
    env.client.write_purge(purging_oid).unwrap();
    wait_until(|| async { env.remote_vol.node_cache.is_purging(purging_oid) }).await;

    assert_eq!(
        env.proxy
            .enable_verity(purging_oid, &verity_options)
            .await
            .unwrap()
            .map_err(zx::Status::err_from_raw),
        Err(zx::Status::NOT_FOUND)
    );
    drop(hold_vmo);
    env.wait_object_missing(purging_oid).await;

    env.fs.graveyard().flush().await;
    env.close_and_fsck().await;
}

async fn open_snapshot_store(
    snapshot: DeviceHolder,
) -> (OpenFxFilesystem, Arc<ObjectStore>, Directory<ObjectStore>) {
    let reopened = fxfs::filesystem::FxFilesystem::open(snapshot).await.unwrap();
    let opts = fsck::FsckOptions { fail_on_warning: true, ..Default::default() };
    fsck::fsck_with_options(reopened.clone(), &opts).await.expect("fsck failed");
    let root_vol = root_volume(reopened.clone()).await.unwrap();
    let store = root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
    fsck::fsck_volume_with_options(&reopened, &opts, store.store_object_id(), None)
        .await
        .expect("fsck_volume failed");
    let root_dir = Directory::open(&store, store.root_directory_object_id()).await.unwrap();
    (reopened, store, root_dir)
}

async fn read_snapshot_file(store: &Arc<ObjectStore>, oid: u64) -> Vec<u8> {
    let handle = ObjectStore::open_object(store, oid, HandleOptions::default()).await.unwrap();
    handle.contents(1024 * 1024).await.unwrap().to_vec()
}

#[fuchsia::test(threads = 4)]
async fn test_write_behind_close_and_directory_syncfs_power_loss() {
    let env = TestEnv::new().await;
    let subdir_id = env.create_dir("subdir").await;
    let f1 = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(f1, "f1")).unwrap();
    env.write_file_bytes(f1, b"write-behind").await;
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(f1) }).await;

    // Closing the client VMO retains dirty pages in memory rather than flushing synchronously.
    env.fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
    let pre_snapshot = env.fs.device().snapshot().unwrap();
    let (reopened_pre, pre_store, _) = open_snapshot_store(pre_snapshot).await;
    assert!(read_snapshot_file(&pre_store, f1).await.is_empty());
    reopened_pre.close().await.unwrap();

    // Queue a FIFO child under `subdir` (`object_id != root_dir_id`) and verify directory `Sync`
    // (`syncfs`) drains all pending volume FIFO entries and flushes closed dirty files.
    let subfile_id = env.client.alloc_object_id().await;
    env.client
        .write_tx(&wire_tx(vec![
            Mutation::insert_object(
                ObjectKey::object(subfile_id),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes::default(),
                    legacy_allocated_size: 0,
                },
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(subfile_id, AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::Attribute { size: 0, has_overwrite_extents: false },
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::child(subdir_id, "subfile", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: subfile_id,
                    object_descriptor: ObjectDescriptor::File,
                }),
            ),
        ]))
        .unwrap();

    env.sync(env.root_dir.object_id()).await.unwrap();
    let post_snapshot = env.fs.device().snapshot().unwrap();
    let (reopened_post, post_store, _) = open_snapshot_store(post_snapshot).await;
    assert_eq!(read_snapshot_file(&post_store, f1).await, b"write-behind");
    let reopened_subdir = Directory::open(&post_store, subdir_id).await.unwrap();
    assert_eq!(
        reopened_subdir.lookup("subfile").await.unwrap(),
        Some((subfile_id, ObjectDescriptor::File, false))
    );
    reopened_post.close().await.unwrap();

    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_data_only_sync_before_publish_preserves_data_across_power_loss() {
    let env = TestEnv::new().await;

    // 1. Atomic rename over an existing file with `SyncMode::DataOnly`.
    let old_id = env.create_file("a").await;
    env.write_file_bytes_and_sync(old_id, b"old").await;

    let new_id = env.create_file("a.tmp").await;
    env.write_file_bytes(new_id, b"new").await;
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(new_id) }).await;

    env.sync_data_only(new_id).await.unwrap();
    assert!(!env.remote_vol.node_cache.contains_key(new_id));

    env.client
        .write_tx(&wire_tx(vec![
            Mutation::replace_or_insert_object(
                ObjectKey::child(env.client.root_dir_id, "a.tmp", DirType::Normal),
                ObjectValue::None,
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::child(env.client.root_dir_id, "a", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: new_id,
                    object_descriptor: ObjectDescriptor::File,
                }),
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(env.client.graveyard_dir_id, old_id),
                ObjectValue::Some,
            ),
        ]))
        .unwrap();

    // 2. Link an `O_TMPFILE` out of the graveyard after `SyncMode::DataOnly`.
    let tmp_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_tmpfile_tx(tmp_id)).unwrap();
    env.write_file_bytes(tmp_id, b"tmp_payload").await;
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(tmp_id) }).await;

    env.sync_data_only(tmp_id).await.unwrap();
    assert!(!env.remote_vol.node_cache.contains_key(tmp_id));

    env.client
        .write_tx(&wire_tx(vec![
            Mutation::replace_or_insert_object(
                ObjectKey::child(env.client.root_dir_id, "published", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: tmp_id,
                    object_descriptor: ObjectDescriptor::File,
                }),
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(env.client.graveyard_dir_id, tmp_id),
                ObjectValue::None,
            ),
        ]))
        .unwrap();

    // Drain FIFO via `Sync` on a separate clean object queued through the FIFO (so
    // `drain_for_object` drains preceding FIFO entries, unlike `TestEnv::create_file` which
    // commits directly to the store) without syncing `new_id` or `tmp_id` directly, then snapshot
    // after journal-only flush to simulate power loss.
    let marker_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(marker_id, "marker")).unwrap();
    env.sync(marker_id).await.unwrap();
    env.fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();
    let snapshot = env.fs.device().snapshot().unwrap();
    let (reopened, store, root_dir) = open_snapshot_store(snapshot).await;
    assert_eq!(root_dir.lookup("a.tmp").await.unwrap(), None);
    assert_eq!(root_dir.lookup("a").await.unwrap(), Some((new_id, ObjectDescriptor::File, false)));
    assert_eq!(read_snapshot_file(&store, new_id).await, b"new");
    assert_eq!(
        root_dir.lookup("published").await.unwrap(),
        Some((tmp_id, ObjectDescriptor::File, false))
    );
    assert_eq!(read_snapshot_file(&store, tmp_id).await, b"tmp_payload");
    reopened.close().await.unwrap();

    env.client.write_purge(old_id).unwrap();
    env.wait_object_missing(old_id).await;
    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_sync_mode_device_write_and_flush_behavior() {
    let writes = Arc::new(AtomicUsize::new(0));
    let flushes = Arc::new(AtomicUsize::new(0));
    let writes_cb = writes.clone();
    let flushes_cb = flushes.clone();
    let mut fake_device = FakeDevice::new(65536, 512);
    fake_device.set_op_callback(move |op| {
        match op {
            Op::Write => {
                writes_cb.fetch_add(1, Ordering::Relaxed);
            }
            Op::Flush => {
                flushes_cb.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        Ok(())
    });

    let fs = new_test_fs_builder().format(DeviceHolder::new(fake_device)).await.unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("remote_test_vol", Default::default()).await.unwrap();
    let (remote_vol, client) = attach_remote_volume(store, None, None, false).await;

    fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.unwrap();

    // 1. Metadata-only file `DataOnly` skips journal and device sync.
    let f1 = client.alloc_object_id().await;
    client.write_tx(&client.make_create_file_tx(f1, "f1")).unwrap();
    writes.store(0, Ordering::Relaxed);
    flushes.store(0, Ordering::Relaxed);
    client.sync_data_only(f1).await.unwrap();
    fasync::Timer::new(Duration::from_millis(20)).await;
    assert_eq!(writes.load(Ordering::Relaxed), 0);
    assert_eq!(flushes.load(Ordering::Relaxed), 0);

    // 2. Metadata-only directory `DataOnly` skips journal and device sync.
    let f2 = client.alloc_object_id().await;
    client.write_tx(&client.make_create_file_tx(f2, "f2")).unwrap();
    writes.store(0, Ordering::Relaxed);
    flushes.store(0, Ordering::Relaxed);
    client.sync_data_only(client.root_dir_id).await.unwrap();
    fasync::Timer::new(Duration::from_millis(20)).await;
    assert_eq!(writes.load(Ordering::Relaxed), 0);
    assert_eq!(flushes.load(Ordering::Relaxed), 0);

    // 3. File `DataOnly` writes dirty pages without flushing journal or device.
    client.write_file_bytes(f1, &vec![0xab; 4096]).await;
    writes.store(0, Ordering::Relaxed);
    flushes.store(0, Ordering::Relaxed);
    client.sync_data_only(f1).await.unwrap();
    assert!(writes.load(Ordering::Relaxed) > 0);
    assert_eq!(flushes.load(Ordering::Relaxed), 0);
    writes.store(0, Ordering::Relaxed);
    fasync::Timer::new(Duration::from_millis(20)).await;
    assert_eq!(writes.load(Ordering::Relaxed), 0);
    assert_eq!(flushes.load(Ordering::Relaxed), 0);

    // 4. File `Full` syncs the journal via deferred padding without flushing the device.
    writes.store(0, Ordering::Relaxed);
    flushes.store(0, Ordering::Relaxed);
    client.sync(f1).await.unwrap();
    wait_until(|| async { writes.load(Ordering::Relaxed) > 0 }).await;
    assert_eq!(flushes.load(Ordering::Relaxed), 0);

    // 5. Directory `Full` syncs the journal immediately and flushes the device.
    let f3 = client.alloc_object_id().await;
    client.write_tx(&client.make_create_file_tx(f3, "f3")).unwrap();
    writes.store(0, Ordering::Relaxed);
    flushes.store(0, Ordering::Relaxed);
    client.sync(client.root_dir_id).await.unwrap();
    assert!(writes.load(Ordering::Relaxed) > 0);
    assert!(flushes.load(Ordering::Relaxed) > 0);

    let _ = client.proxy.close().await;
    remote_vol.wait().await;
    fs.close().await.unwrap();
}

#[fuchsia::test(threads = 4)]
async fn test_data_only_and_directory_sync_edge_cases_and_read_only() {
    let (snapshot, file_id, subdir_id, root_dir_id) = {
        let env = TestEnv::new().await;
        let file_id = env.create_file("clean_file").await;
        let subdir_id = env.create_dir("ro_sub").await;
        let sym_id = env.create_symlink("sym", b"target").await;
        let root_dir_id = env.root_dir.object_id();

        env.sync_data_only(file_id).await.unwrap();
        env.sync_data_only(subdir_id).await.unwrap();
        env.sync_data_only(sym_id).await.unwrap();
        assert_eq!(env.sync_data_only(INVALID_OBJECT_ID).await, Err(zx::Status::INVALID_ARGS));
        assert_eq!(
            env.sync_data_only(env.client.graveyard_dir_id).await,
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(env.sync_data_only(999_999).await, Err(zx::Status::NOT_FOUND));

        // Purging objects fail `Sync` with `NOT_FOUND` even while an open child VMO keeps it live.
        let purging_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(purging_id, "purging")).unwrap();
        let child_vmo =
            env.get_vmo(purging_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        env.client.write_tx(&env.client.make_unlink_file_tx(purging_id, "purging")).unwrap();
        env.client.write_purge(purging_id).unwrap();
        assert_eq!(env.sync_data_only(purging_id).await, Err(zx::Status::NOT_FOUND));
        drop(child_vmo);
        env.wait_object_missing(purging_id).await;

        // `DataOnly` on a directory flushes all dirty cached files without needing `FULL`.
        env.write_file_bytes(file_id, b"ro_data").await;
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_id) }).await;
        env.sync_data_only(subdir_id).await.unwrap();
        assert!(!env.remote_vol.node_cache.contains_key(file_id));

        let (snapshot, _, _) = env.close_and_take_device().await;
        (snapshot, file_id, subdir_id, root_dir_id)
    };

    snapshot.reopen(true);
    let ro_fs = new_test_fs_builder().read_only(true).open(snapshot).await.unwrap();
    let root_vol = root_volume(ro_fs.clone()).await.unwrap();
    let store = root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
    let (remote_vol, client) = attach_remote_volume(store, None, None, true).await;

    let ro_vmo = client.get_vmo(file_id, fio::VmoFlags::READ).await.unwrap();
    client.sync_data_only(file_id).await.expect("file DataOnly on RO mount must succeed");
    drop(ro_vmo);
    client.sync_data_only(subdir_id).await.expect("dir DataOnly on RO mount must succeed");
    client.sync(root_dir_id).await.expect("root directory Full on RO mount must succeed");
    client.sync(subdir_id).await.expect("subdir Full on RO mount must succeed");
    assert_eq!(client.sync_data_only(999_999).await, Err(zx::Status::NOT_FOUND));

    let _ = client.proxy.close().await;
    remote_vol.wait().await;
    ro_fs.close().await.unwrap();
}

#[fuchsia::test(threads = 4)]
async fn test_directory_sync_waits_for_verity_transition_and_flushes() {
    let (fs, mapper) = format_test_fs_with_driver_pager(32768).await;
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store =
        root_vol.new_volume("test_syncfs_verity", NewChildStoreOptions::default()).await.unwrap();
    let mut env = TestEnv::from_store_with_config(
        fs,
        store,
        None,
        Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
        true,
    )
    .await;
    env.mapper = Some(mapper);

    let verity_options = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(vec![1, 2, 3, 4]),
        ..Default::default()
    };

    // Exercise both outcomes when `EnableVerity` parks in `VerityTransition` before flushing:
    // - `should_abort = true`: aborts with `UNAVAILABLE` (leaving dirty pages in memory), so
    //   directory `Sync` (`syncfs`) must wait and flush those dirty pages before returning.
    // - `should_abort = false`: commits after flushing, so `syncfs` must wait until `EnableVerity`
    //   finishes before returning.
    for (name, payload, should_abort) in [
        ("verity_abort", b"dirty during verity abort".as_slice(), true),
        ("verity_commit", b"dirty during verity commit".as_slice(), false),
    ] {
        let oid = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(oid, name)).unwrap();
        let write_vmo = env.get_vmo(oid, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        stream_write(&write_vmo, 0, payload).await;
        let vmo_arc = env
            .remote_vol
            .node_cache
            .get_cached_vmo_arc_for_test(oid)
            .expect("expected cached RemoteVmo");
        drop(write_vmo);
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(oid) }).await;
        assert_eq!(allocated_size_of(&env.store, oid).await, 0);
        assert!(env.remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed) > 0);

        let trunc_guard = env.fs.truncate_guard(env.store.store_object_id(), oid).await;
        let proxy = env.proxy.clone();
        let opts = verity_options.clone();
        let enable_task = fasync::Task::spawn(async move {
            proxy.enable_verity(oid, &opts).await.unwrap().map_err(zx::Status::err_from_raw)
        });
        wait_until(|| async { vmo_arc.is_verity_transition() }).await;

        let mut syncfs_fut = pin!(env.proxy.sync(env.client.root_dir_id, ffxfs::SyncMode::Full));
        assert!(futures::poll!(&mut syncfs_fut).is_pending());
        fasync::Timer::new(Duration::from_millis(20)).await;
        assert!(futures::poll!(&mut syncfs_fut).is_pending());

        // When aborting, creating a child VMO on the underlying pager VMO forces `enable_verity`
        // to fail with `UNAVAILABLE` after acquiring `truncate_guard`, before flushing dirty pages.
        let child_blocker = should_abort
            .then(|| vmo_arc.vmo().create_child(zx::VmoChildOptions::REFERENCE, 0, 0).unwrap());
        drop(trunc_guard);

        let expected = if should_abort { Err(zx::Status::UNAVAILABLE) } else { Ok(()) };
        assert_eq!(enable_task.await, expected);
        syncfs_fut.await.unwrap().expect("syncfs should succeed after verity transition");
        drop(child_blocker);
        drop(vmo_arc);

        assert_eq!(env.remote_vol.pager_dirty_byte_count.load(Ordering::Relaxed), 0);
        assert!(allocated_size_of(&env.store, oid).await > 0);
        let read_vmo = env.get_vmo(oid, fio::VmoFlags::READ).await.unwrap();
        assert_eq!(stream_read(&read_vmo, 0, payload.len()).await, payload);
        drop(read_vmo);
    }

    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_fifo_max_slot_journal_usage_within_bound() {
    for mode in [TestVolumeMode::Unencrypted, TestVolumeMode::Encrypted] {
        let env = TestEnv::with_config(mode, 65536, None, false).await;
        let file_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(file_id, "bound_file")).unwrap();
        env.remote_vol.drain_all_pending().await.unwrap();
        // Flush an encrypted tx first so `UpdateMutationsKey` is already emitted before measuring
        // worst-case steady-state slot size.
        env.sync(file_id).await.unwrap();

        // Pack a single FIFO slot as tightly as possible with large `u64` IDs (maximizing
        // bincode varint / mutation expansion in the journal), matching the exact
        // `DEFAULT_FIFO_CAPACITY_SLOTS` slot size of `env.client`, and verify it stays within
        // `TRANSACTION_MAX_JOURNAL_USAGE`.
        let probe_vmo_size =
            HEADER_SIZE as u64 + (DEFAULT_FIFO_CAPACITY_SLOTS as u64) * (FIFO_SLOT_SIZE as u64);
        let probe_vmo = zx::Vmo::create(probe_vmo_size).unwrap();
        let mut probe_reader = FifoReader::<WireCommand>::new(
            probe_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            DEFAULT_FIFO_CAPACITY_SLOTS,
        )
        .unwrap();
        let mut probe_writer =
            FifoWriter::<WireCommand>::new(probe_vmo, DEFAULT_FIFO_CAPACITY_SLOTS).unwrap();
        let mut cmd = WireCommand::Transaction(borrowed_tx(Vec::new()));
        let mut oid = 1u64 << 60;
        loop {
            if let WireCommand::Transaction(tx) = &mut cmd {
                tx.mutations.push(Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_entry(env.client.graveyard_dir_id, oid),
                    ObjectValue::Some,
                ));
            }
            match probe_writer.write_transaction(&cmd) {
                Ok(_) => {
                    let batch = probe_reader.drain_batch(1).unwrap().unwrap();
                    probe_reader.commit_batch(batch).unwrap();
                    oid += 1;
                }
                Err(FifoError::InvalidConfiguration) => {
                    if let WireCommand::Transaction(tx) = &mut cmd {
                        tx.mutations.pop();
                    }
                    break;
                }
                Err(e) => panic!("unexpected probe write error: {e:?}"),
            }
        }
        let WireCommand::Transaction(tx) = cmd else {
            unreachable!();
        };
        assert!(!tx.mutations.is_empty());

        let before = env.fs.object_manager().last_end_offset();
        env.client.write_tx(&tx).unwrap();
        env.remote_vol.drain_all_pending().await.unwrap();
        let after = env.fs.object_manager().last_end_offset();
        let slot_journal_bytes = after - before;
        assert!(
            slot_journal_bytes <= TRANSACTION_MAX_JOURNAL_USAGE,
            "mode={mode:?} dense slot wrote {slot_journal_bytes} > {TRANSACTION_MAX_JOURNAL_USAGE}"
        );

        // Also measure tombstoning a 64 KiB out-of-line xattr via `WireCommand::Purge`.
        let xattr_id = env.write_xattr(file_id, &[0xcd; MAX_XATTR_VALUE_SIZE]).await.unwrap();
        env.client
            .write_tx(&wire_tx(vec![
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(file_id, b"user.big".to_vec()),
                    ObjectValue::extended_attribute(xattr_id),
                ),
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_attribute_entry(
                        env.client.graveyard_dir_id,
                        file_id,
                        xattr_id,
                    ),
                    ObjectValue::None,
                ),
            ]))
            .unwrap();
        env.client
            .write_tx(&borrowed_tx(vec![
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(file_id, b"user.big".to_vec()),
                    ObjectValue::None,
                ),
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_attribute_entry(
                        env.client.graveyard_dir_id,
                        file_id,
                        xattr_id,
                    ),
                    ObjectValue::Some,
                ),
            ]))
            .unwrap();
        env.remote_vol.drain_all_pending().await.unwrap();

        let before_purge = env.fs.object_manager().last_end_offset();
        env.client.write_purge_attr(file_id, xattr_id).unwrap();
        env.remote_vol.drain_all_pending().await.unwrap();
        let after_purge = env.fs.object_manager().last_end_offset();
        let purge_journal_bytes = after_purge - before_purge;
        assert!(
            purge_journal_bytes <= TRANSACTION_MAX_JOURNAL_USAGE,
            "mode={mode:?} xattr purge wrote {purge_journal_bytes} > {TRANSACTION_MAX_JOURNAL_USAGE}"
        );

        env.close().await;
    }
}

#[fuchsia::test(threads = 4)]
async fn test_full_disk_fifo_compaction_drain_succeeds_with_reserved_headroom() {
    const RECLAIM_SIZE: u64 = 32_768;
    const SLOTS: u32 = 64;
    const XATTRS_PER_SLOT: usize = 12;
    let device = DeviceHolder::new(FakeDevice::new(65536, 512));
    let fs = new_test_fs_builder()
        .journal_options(JournalOptions { reclaim_size: RECLAIM_SIZE, ..Default::default() })
        .format(device)
        .await
        .unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("full_disk_compact_vol", Default::default()).await.unwrap();
    let env = TestEnv::from_store_with_config(
        fs,
        store,
        None,
        Some((SLOTS, DEFAULT_INITIAL_METADATA_CREDITS)),
        false,
    )
    .await;

    let mut file_ids = Vec::with_capacity(SLOTS as usize);
    for i in 0..SLOTS {
        let oid = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(oid, &format!("f_{i}"))).unwrap();
        env.remote_vol.drain_all_pending().await.unwrap();
        file_ids.push(oid);
    }

    // Pre-create long-named inline xattrs on `file_ids[0]` so the queued `BORROW_METADATA` FIFO
    // slots below delete real xattrs (~3.5 KiB journal bytes per slot) while remaining valid under
    // semantic validation and `fsck`.
    let mut xattr_names: Vec<Vec<Vec<u8>>> = Vec::with_capacity(SLOTS as usize);
    for slot in 0..SLOTS as usize {
        let mut slot_names = Vec::with_capacity(XATTRS_PER_SLOT);
        let mut txn = env
            .store
            .new_transaction(
                lock_keys![LockKey::object(env.store.store_object_id(), file_ids[0])],
                Options::default(),
            )
            .await
            .unwrap();
        for j in 0..XATTRS_PER_SLOT {
            let mut name = format!("user.x_{slot:02}_{j:02}_").into_bytes();
            name.resize(240, b'k');
            txn.add(
                env.store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::extended_attribute(file_ids[0], name.clone()),
                    ObjectValue::inline_extended_attribute(vec![0x33; 16]),
                ),
            );
            slot_names.push(name);
        }
        txn.commit().await.unwrap();
        xattr_names.push(slot_names);
    }
    env.sync(file_ids[0]).await.unwrap();
    // Compact twice so any pre-setup journal chunks are reclaimed before `hold` is acquired.
    env.fs.journal().force_compact().await.unwrap();
    env.fs.journal().force_compact().await.unwrap();

    // Drain `borrow_reservation` and lock 100% of free disk space so all subsequent journal
    // extensions and compaction writes must come strictly from `metadata_reservation`.
    env.fs.journal().pause_compactions().await;
    {
        let drain = env.remote_vol.drain_state.lock().await;
        let amt = drain.borrow_reservation.amount();
        drain.borrow_reservation.give_back(amt);
    }
    let om = env.fs.object_manager().clone();
    let base_reserved = fxfs::object_store::journal::reserved_space(RECLAIM_SIZE);
    let extra_delta = fxfs::object_store::journal::reserved_space_with_extra(
        RECLAIM_SIZE,
        (SLOTS as u64) * TRANSACTION_MAX_JOURNAL_USAGE,
    ) - base_reserved;
    let meta_before_pad = om.metadata_reservation().amount();
    let meta_without_extra = meta_before_pad.saturating_sub(extra_delta);
    let hold = env.fs.allocator().reserve_with(None, |avail| avail);

    // Advance the journal using `ReservationOptions::Borrowed` (overwriting one xattr key so
    // `store`'s mutable layer stays flat) until `metadata_reservation` consumption is one journal
    // chunk below `meta_without_extra` (using a `base_reserved`-relative target independent of
    // `extra_journal_bytes`), then fill half of the newly allocated 128 KiB journal chunk. The
    // padding loop stays below `meta_without_extra`, while the upcoming full `SLOTS` dense
    // `BORROW_METADATA` FIFO drain (~200 KiB) + compaction overflows into a new journal chunk and
    // pushes total `metadata_reservation` consumption strictly past `meta_without_extra` (failing
    // with `NoSpace` if `extra_journal_bytes` were 0).
    let pad_key = b"user.pad".to_vec();
    let write_pad_tx = || async {
        let mut txn = env
            .store
            .new_transaction(
                lock_keys![LockKey::object(env.store.store_object_id(), file_ids[0])],
                Options {
                    skip_journal_checks: true,
                    reservation: ReservationOptions::Borrowed,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        txn.add(
            env.store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(file_ids[0], pad_key.clone()),
                ObjectValue::inline_extended_attribute(vec![0x5a; 2048]),
            ),
        );
        txn.commit().await.unwrap();
    };
    while meta_before_pad.saturating_sub(om.metadata_reservation().amount())
        < base_reserved + 192 * 1024
    {
        write_pad_tx().await;
    }
    let chunk_fill_start = om.last_end_offset();
    while om.last_end_offset() - chunk_fill_start < 64 * 1024 {
        write_pad_tx().await;
    }
    let journal_allocated_size = || async {
        ObjectStore::open_object(
            &env.fs.root_parent_store(),
            env.fs.super_block_header().journal_object_id,
            HandleOptions::default(),
        )
        .await
        .unwrap()
        .get_properties()
        .await
        .unwrap()
        .allocated_size
    };
    let meta_consumed_by_pad = meta_before_pad.saturating_sub(om.metadata_reservation().amount());
    assert!(
        meta_consumed_by_pad < meta_without_extra,
        "expected padding alone ({meta_consumed_by_pad}) to stay within base budget \
         ({meta_without_extra})"
    );
    let journal_before_fifo = om.last_end_offset();
    let journal_allocated_after_pad = journal_allocated_size().await;

    // Queue a full `SLOTS` FIFO of dense `BORROW_METADATA` slots (each unlinking `f_i` and
    // deleting `XATTRS_PER_SLOT` xattrs).
    for (i, &oid) in file_ids.iter().enumerate() {
        let mut mutations = env.client.make_unlink_file_tx(oid, &format!("f_{i}")).mutations;
        for name in &xattr_names[i] {
            mutations.push(Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(file_ids[0], name.clone()),
                ObjectValue::None,
            ));
        }
        env.client.write_tx(&borrowed_tx(mutations)).unwrap();
    }
    assert_eq!(env.remote_vol.state.lock().reader.pending_transactions_count(), SLOTS as usize);

    env.fs.journal().resume_compactions();
    env.fs.journal().force_compact().await.expect("compaction with full FIFO must succeed");
    let fifo_journal_advance = om.last_end_offset() - journal_before_fifo;
    let journal_allocated_after_compact = journal_allocated_size().await;
    let journal_alloc_during_compact =
        journal_allocated_after_compact.saturating_sub(journal_allocated_after_pad);
    // `reconcile_metadata_reservation()` at the end of `force_compact()` can refill
    // `metadata_reservation` from the freed pre-compaction store layer file, so verify the peak
    // consumption reached during `begin_flush` before that layer was freed: `meta_consumed_by_pad`
    // plus the new journal extents allocated while draining the full FIFO exceeds the entire
    // `meta_without_extra` budget (so `extra_journal_bytes == 0` would fail with `NoSpace`).
    assert!(
        journal_alloc_during_compact > 0,
        "expected full-FIFO compaction drain (fifo_journal_advance={fifo_journal_advance}) to \
         allocate at least one journal chunk"
    );
    let peak_meta_consumed = meta_consumed_by_pad + journal_alloc_during_compact;
    assert!(
        peak_meta_consumed > meta_without_extra,
        "expected peak metadata_reservation consumption ({peak_meta_consumed} = \
         pad={meta_consumed_by_pad} + journal_alloc={journal_alloc_during_compact}, \
         fifo_journal_advance={fifo_journal_advance}) to exceed the entire base budget without \
         extra_journal_bytes ({meta_without_extra})"
    );
    assert_eq!(env.remote_vol.state.lock().reader.pending_transactions_count(), 0);
    for &oid in &file_ids {
        assert!(
            env.store
                .tree()
                .find_value(&ObjectKey::graveyard_entry(env.client.graveyard_dir_id, oid))
                .await
                .unwrap()
                .is_some()
        );
    }

    drop(hold);
    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_extra_journal_space_released_on_unmount_and_chunked_drain() {
    const RECLAIM_SIZE: u64 = 32_768;
    const SLOTS: u32 = 16;
    let device = DeviceHolder::new(FakeDevice::new(65536, 512));
    let fs = new_test_fs_builder()
        .journal_options(JournalOptions { reclaim_size: RECLAIM_SIZE, ..Default::default() })
        .format(device)
        .await
        .unwrap();
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.new_volume("headroom_chunked_vol", Default::default()).await.unwrap();
    fs.journal().force_compact().await.unwrap();
    let om = fs.object_manager().clone();
    let borrowed = om.borrowed_metadata_space();
    if borrowed > 0 {
        let res = fs.allocator().reserve(None, borrowed).unwrap();
        om.metadata_reservation().add(res.forget());
    }
    let base_req = om.required_reservation();
    let base_res = om.metadata_reservation().amount();
    assert_eq!(base_res, base_req);

    // Mounting a writable RemoteVolume when extra journal headroom cannot be funded fails with
    // `NoSpace` without leaking `ObjectManager` reservations.
    {
        let hold = fs.allocator().reserve_with(None, |avail| avail);
        let Err(err) = FxRemoteVolume::new_with_fifo(
            store.clone(),
            None,
            SLOTS,
            DEFAULT_INITIAL_METADATA_CREDITS,
        ) else {
            panic!("mount must fail with NoSpace when extra journal space is unfunded");
        };
        assert!(fxfs::errors::FxfsError::NoSpace.matches(&err));
        assert_eq!(om.required_reservation(), base_req);
        assert_eq!(om.metadata_reservation().amount(), base_res);
        drop(hold);
    }

    // Mounting a writable RemoteVolume reserves per-window extra journal headroom (doubled
    // internally by `reserved_space_with_extra`); unmounting lowers `required_reservation()`
    // immediately while deferring `give_back` until journal compaction.
    let (remote_vol, client) = attach_remote_volume(
        store.clone(),
        Some((SLOTS, DEFAULT_INITIAL_METADATA_CREDITS)),
        None,
        false,
    )
    .await;
    let expected_delta = fxfs::object_store::journal::reserved_space_with_extra(
        om.journal_reclaim_size(),
        (SLOTS as u64) * TRANSACTION_MAX_JOURNAL_USAGE,
    ) - fxfs::object_store::journal::reserved_space(om.journal_reclaim_size());
    assert_eq!(om.required_reservation(), base_req + expected_delta);
    assert_eq!(om.metadata_reservation().amount(), base_res + expected_delta);

    client.proxy.close().await.unwrap().unwrap();
    remote_vol.wait().await;
    assert_eq!(om.required_reservation(), base_req);
    assert_eq!(om.metadata_reservation().amount(), base_res + expected_delta);

    // Remounting before compaction reuses the unreclaimed excess without needing free space.
    {
        let hold = fs.allocator().reserve_with(None, |avail| avail);
        let (remote_vol2, client2) = attach_remote_volume(
            store.clone(),
            Some((SLOTS, DEFAULT_INITIAL_METADATA_CREDITS)),
            None,
            false,
        )
        .await;
        assert_eq!(om.required_reservation(), base_req + expected_delta);
        assert_eq!(om.metadata_reservation().amount(), base_res + expected_delta);
        client2.proxy.close().await.unwrap().unwrap();
        remote_vol2.wait().await;
        drop(hold);
    }

    // Compaction reconciles `metadata_reservation` back down to `required_reservation()`.
    fs.journal().force_compact().await.unwrap();
    assert_eq!(om.metadata_reservation().amount(), om.required_reservation());
    assert!(om.metadata_reservation().amount() < base_res + expected_delta);

    let env = TestEnv::from_store_with_config(
        fs,
        store,
        None,
        Some((SLOTS, DEFAULT_INITIAL_METADATA_CREDITS)),
        false,
    )
    .await;

    // Advance journal until `0 < available_journal_space() < TRANSACTION_MAX_JOURNAL_USAGE`,
    // forcing `Barrier` drains to use `chunk_cap == 1` and block in `check_journal_space()` once
    // the remaining window fills.
    env.fs.journal().pause_compactions().await;
    let gen_before = env.fs.journal().super_block_header().generation;
    let seed_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(seed_id, "seed")).unwrap();
    env.remote_vol.drain_all_pending().await.unwrap();
    let mut pad_idx = 0u64;
    while env.fs.journal().available_journal_space() >= TRANSACTION_MAX_JOURNAL_USAGE {
        let mut txn = env
            .store
            .new_transaction(
                lock_keys![LockKey::object(env.store.store_object_id(), seed_id)],
                Options { skip_journal_checks: true, ..Default::default() },
            )
            .await
            .unwrap();
        txn.add(
            env.store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(seed_id, format!("user.pad_{pad_idx}").into_bytes()),
                ObjectValue::inline_extended_attribute(vec![0x11; 1024]),
            ),
        );
        txn.commit().await.unwrap();
        pad_idx += 1;
    }
    let avail_before_queue = env.fs.journal().available_journal_space();
    assert!(
        avail_before_queue > 0 && avail_before_queue < TRANSACTION_MAX_JOURNAL_USAGE,
        "expected 0 < available_journal_space < {TRANSACTION_MAX_JOURNAL_USAGE}, got \
         {avail_before_queue}"
    );

    // Queue 10 large FIFO slots (~2.7 KiB each, ~27 KiB total >> remaining journal window) with
    // `target_id` created in the final slot.
    let target_id = env.client.alloc_object_id().await;
    for i in 0..10 {
        let mut mutations = Vec::new();
        for j in 0..10 {
            mutations.push(Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(seed_id, format!("user.c_{i}_{j}").into_bytes()),
                ObjectValue::inline_extended_attribute(vec![0x22; MAX_INLINE_XATTR_SIZE]),
            ));
        }
        if i == 9 {
            mutations.extend(env.client.make_create_file_tx(target_id, "chunk_tail").mutations);
        }
        env.client.write_tx(&wire_tx(mutations)).unwrap();
    }
    assert_eq!(env.remote_vol.state.lock().reader.pending_transactions_count(), 10);

    // Keep compactions paused while starting `get_vmo(target_id)` so `Barrier` enters
    // `drain_fifo()`, drains single-slot chunks until `available_journal_space()` reaches 0, and
    // blocks in `check_journal_space()` mid-FIFO before background compaction can run.
    let proxy = env.client.proxy.clone();
    let get_vmo_task = fasync::Task::spawn(async move {
        proxy
            .get_backing_memory(target_id, fio::VmoFlags::READ)
            .await
            .expect("get_backing_memory FIDL")
            .map_err(zx::Status::err_from_raw)
    });
    wait_until(|| async { env.fs.journal().available_journal_space() == 0 }).await;
    let mid_pending = env.remote_vol.state.lock().reader.pending_transactions_count();
    assert!(
        mid_pending > 0 && mid_pending < 10,
        "expected Barrier drain to block mid-FIFO after chunked progress, got {mid_pending}"
    );

    // Resuming compactions triggers compaction (`super_block_header().generation` advances),
    // unblocks `check_journal_space()`, and finishes draining through `target_id`.
    env.fs.journal().resume_compactions();
    let vmo = get_vmo_task.await.unwrap();
    drop(vmo);
    assert_eq!(env.remote_vol.state.lock().reader.pending_transactions_count(), 0);
    assert!(
        env.fs.journal().super_block_header().generation > gen_before,
        "expected chunked Barrier drain to trigger compaction and advance superblock generation"
    );

    env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_per_object_fifo_drain_skips_unrelated_and_drains_matching() {
    let env = {
        let (fs, mapper) = format_test_fs_with_driver_pager(32768).await;
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store =
            root_vol.new_volume("remote_test_vol", NewChildStoreOptions::default()).await.unwrap();
        let mut env = TestEnv::from_store_with_config(
            fs,
            store,
            None,
            Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
            false,
        )
        .await;
        env.mapper = Some(mapper);
        env
    };

    let file_a = env.create_file("file_a").await;
    let file_b = env.create_file("file_b").await;
    let verity_a = env.create_file("verity_a").await;
    env.write_file_bytes_and_sync(verity_a, &[0xab; 4096]).await;
    let sub_dir = env.create_dir("sub_dir").await;
    let attr_a = env.write_xattr(file_a, &[0x11; 512]).await.unwrap();
    let (sym_a, _) = env.stage_non_inline_symlink(None).await;

    let pending = || env.remote_vol.state.lock().reader.pending_transactions_count();
    let queue_unrelated = || {
        env.client.write_tx(&env.client.make_update_attributes_tx(file_b)).unwrap();
    };

    // 1. Per-object RPCs on `file_a` / `sym_a` skip unrelated pending transactions for `file_b`.
    queue_unrelated();
    assert_eq!(pending(), 1);
    let _vmo = env.get_vmo(file_a, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    assert_eq!(pending(), 1);
    assert_eq!(env.read_attr(file_a, attr_a).await.unwrap(), vec![0x11; 512]);
    assert_eq!(pending(), 1);
    let extra_attr = env.write_xattr(file_a, &[0x22; 512]).await.unwrap();
    assert_eq!(pending(), 1);
    env.write_symlink_data(sym_a, &[b's'; 300]).await.unwrap();
    assert_eq!(pending(), 1);
    env.proxy.truncate(file_a, 4096).await.unwrap().unwrap();
    assert_eq!(pending(), 1);
    env.proxy.allocate(file_a, 0, 4096, fio::AllocateMode::empty()).await.unwrap().unwrap();
    assert_eq!(pending(), 1);
    env.sync_data_only(file_a).await.unwrap();
    assert_eq!(pending(), 1);
    drop(_vmo);
    env.proxy
        .enable_verity(
            verity_a,
            &fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![1; 8]),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending(), 1);

    // 2. Directory `Sync` (`syncfs`) drains all pending FIFO entries across the volume.
    env.sync_data_only(sub_dir).await.unwrap();
    assert_eq!(pending(), 0);

    // 3. Queued direct object mutation on `file_a` behind an unrelated entry triggers drain.
    queue_unrelated();
    env.client.write_tx(&env.client.make_update_attributes_tx(file_a)).unwrap();
    assert_eq!(pending(), 2);
    env.sync_data_only(file_a).await.unwrap();
    assert_eq!(pending(), 0);

    // 4. Child reference pointing to `file_a` triggers drain (rename `file_a` into `sub_dir`).
    queue_unrelated();
    env.client
        .write_tx(&wire_tx(vec![
            Mutation::replace_or_insert_object(
                ObjectKey::child(env.client.root_dir_id, "file_a", DirType::Normal),
                ObjectValue::None,
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::child(sub_dir, "link_a", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id: file_a,
                    object_descriptor: ObjectDescriptor::File,
                }),
            ),
        ]))
        .unwrap();
    assert_eq!(pending(), 2);
    assert_eq!(env.read_attr(file_a, attr_a).await.unwrap(), vec![0x11; 512]);
    assert_eq!(pending(), 0);

    // 5. Isolated `GraveyardAttributeEntry`, isolated `GraveyardEntry`, and `Purge`
    // referencing `file_a` / `extra_attr` each trigger drain on their own.
    queue_unrelated();
    env.client
        .write_tx(&wire_tx(vec![
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(file_a, b"user.extra".to_vec()),
                ObjectValue::extended_attribute(extra_attr),
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    env.client.graveyard_dir_id,
                    file_a,
                    extra_attr,
                ),
                ObjectValue::None,
            ),
        ]))
        .unwrap();
    assert_eq!(pending(), 2);
    assert_eq!(env.read_attr(file_a, attr_a).await.unwrap(), vec![0x11; 512]);
    assert_eq!(pending(), 0);

    // Queue an isolated `GraveyardAttributeEntry` (no `file_a` key in the mutation) behind an
    // unrelated entry and confirm an RPC on `file_a` drains it.
    queue_unrelated();
    env.client
        .write_tx(&borrowed_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::graveyard_attribute_entry(env.client.graveyard_dir_id, file_a, extra_attr),
            ObjectValue::Some,
        )]))
        .unwrap();
    assert_eq!(pending(), 2);
    assert_eq!(env.read_attr(file_a, attr_a).await.unwrap(), vec![0x11; 512]);
    assert_eq!(pending(), 0);

    // Adopt the xattr back, then mark it back in graveyard and purge it.
    env.client
        .write_tx(&wire_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::graveyard_attribute_entry(env.client.graveyard_dir_id, file_a, extra_attr),
            ObjectValue::None,
        )]))
        .unwrap();
    env.client
        .write_tx(&borrowed_tx(vec![
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(file_a, b"user.extra".to_vec()),
                ObjectValue::None,
            ),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    env.client.graveyard_dir_id,
                    file_a,
                    extra_attr,
                ),
                ObjectValue::Some,
            ),
        ]))
        .unwrap();
    env.sync_data_only(file_a).await.unwrap();

    queue_unrelated();
    env.client.write_purge_attr(file_a, extra_attr).unwrap();
    assert_eq!(pending(), 2);
    assert_eq!(env.read_attr(file_a, attr_a).await.unwrap(), vec![0x11; 512]);
    assert_eq!(pending(), 0);

    // 6. Isolated `GraveyardEntry` (without `Purge` or target key) and subsequent `Purge`
    // targeting a doomed file both trigger drain.
    let doomed_id = env.create_file("doomed_for_object_drain").await;
    queue_unrelated();
    env.client
        .write_tx(&borrowed_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::graveyard_entry(env.client.graveyard_dir_id, doomed_id),
            ObjectValue::Some,
        )]))
        .unwrap();
    assert_eq!(pending(), 2);
    env.sync_data_only(doomed_id).await.unwrap();
    assert_eq!(pending(), 0);
    env.client
        .write_tx(&wire_tx(vec![Mutation::replace_or_insert_object(
            ObjectKey::graveyard_entry(env.client.graveyard_dir_id, doomed_id),
            ObjectValue::None,
        )]))
        .unwrap();
    env.sync_data_only(doomed_id).await.unwrap();

    env.client
        .write_tx(&env.client.make_unlink_file_tx(doomed_id, "doomed_for_object_drain"))
        .unwrap();
    env.sync_data_only(doomed_id).await.unwrap();

    queue_unrelated();
    env.client.write_purge(doomed_id).unwrap();
    assert_eq!(pending(), 2);
    assert_eq!(env.sync_data_only(doomed_id).await, Err(zx::Status::NOT_FOUND));
    assert_eq!(pending(), 0);
    env.wait_object_missing(doomed_id).await;

    // 7. Purge staged `sym_a`, then verify corrupt slot payload closes FIFO even for an
    // unrelated object RPC.
    env.client.write_purge(sym_a).unwrap();
    env.sync(sub_dir).await.unwrap();
    env.wait_object_missing(sym_a).await;
    env.fs.graveyard().flush().await;
    env.sync(env.client.root_dir_id).await.unwrap();

    let (snapshot, _, _) = env.close_and_take_device().await;
    snapshot.reopen(false);
    let fs = new_test_fs_builder().open(snapshot).await.unwrap();
    let corrupt_env = {
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
        TestEnv::from_store_with_config(
            fs,
            store,
            None,
            Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
            false,
        )
        .await
    };
    corrupt_env.client.write_tx(&corrupt_env.client.make_update_attributes_tx(file_b)).unwrap();
    corrupt_env.client.fifo_vmo.write(&0xFFFF_FFFFu32.to_ne_bytes(), HEADER_SIZE as u64).unwrap();
    assert_eq!(corrupt_env.sync_data_only(file_a).await, Err(zx::Status::IO_DATA_INTEGRITY));
    assert!(corrupt_env.remote_vol.is_closed());
    assert_eq!(corrupt_env.sync_data_only(file_a).await, Err(zx::Status::BAD_STATE));
    corrupt_env.close_and_fsck().await;
}

#[fuchsia::test(threads = 4)]
async fn test_get_verity_descriptor() {
    let salt = vec![0x3c; 8];
    let verity_opts = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(salt.clone()),
        ..Default::default()
    };
    let sha512_opts = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha512),
        salt: Some(salt.clone()),
        ..Default::default()
    };

    let (
        snapshot,
        uncached_id,
        verity_id,
        empty_id,
        sha512_id,
        plain_id,
        dir_id,
        sym_id,
        corrupt_id,
        expected_root,
        expected_empty_root,
        expected_sha512_root,
    ) = {
        let env = TestEnv::new_with_driver_pager().await;

        let paged_id = env.create_file("paged_verity").await;
        env.write_file_bytes(paged_id, &vec![0x5a; 8192]).await;
        env.proxy.enable_verity(paged_id, &verity_opts).await.unwrap().unwrap();
        // After `enable_verity` drops its transient opened handle, clean non-empty nodes are
        // evicted immediately; `get_verity_descriptor` still succeeds via uncached fallback.
        let (paged_opts, paged_root) =
            env.proxy.get_verity_descriptor(paged_id).await.unwrap().unwrap();
        assert_eq!(paged_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(paged_opts.salt.as_deref(), Some(salt.as_slice()));
        assert_eq!(paged_root.len(), 32);

        // Shift `paged_id`'s `FSVERITY_MERKLE` to a non-zero offset so `fsverity_driver_info()`
        // returns `Ok(None)` and `RemoteVmo::open_verity` genuinely falls back to
        // `RemoteVmoBacking::Paged` even with a driver pager enabled.
        {
            let block_size = env.store.block_size();
            let handle =
                ObjectStore::open_object(&env.remote_vol, paged_id, HandleOptions::default())
                    .await
                    .unwrap();
            let merkle_bytes =
                handle.read_attr(AttributeId::FSVERITY_MERKLE).await.unwrap().unwrap();
            let mut shifted = vec![0u8; block_size.get() as usize + merkle_bytes.len()];
            shifted[block_size.get() as usize..].copy_from_slice(&merkle_bytes);
            handle.write_attr(AttributeId::FSVERITY_MERKLE, &shifted).await.unwrap();
            drop(handle);
            let mut txn = env
                .store
                .new_transaction(
                    lock_keys![LockKey::object(env.store.store_object_id(), paged_id)],
                    Options::default(),
                )
                .await
                .unwrap();
            txn.add(
                env.store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::attribute(paged_id, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::verified_attribute(
                        8192,
                        FsverityMetadata::F2fs(block_size.get()..shifted.len() as u64),
                    ),
                ),
            );
            txn.commit().await.unwrap();

            let cached_paged_vmo = env.get_vmo(paged_id, fio::VmoFlags::READ).await.unwrap();
            match env.remote_vol.node_cache.get_if_cached(paged_id).unwrap() {
                Some(TryOpenResult::Opened(vmo)) => {
                    assert!(
                        vmo.paged_handle().is_some(),
                        "expected non-zero-offset F2fs verified file to fall back to Paged backing"
                    );
                }
                _ => panic!("expected cached Paged RemoteVmo for paged_id"),
            }
            let (cached_paged_opts, cached_paged_root) =
                env.proxy.get_verity_descriptor(paged_id).await.unwrap().unwrap();
            assert_eq!(cached_paged_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
            assert_eq!(cached_paged_opts.salt.as_deref(), Some(salt.as_slice()));
            assert_eq!(cached_paged_root, paged_root);
            drop(cached_paged_vmo);
        }

        // Create files tested uncached/driver-paged, empty, SHA-512, and corrupt after reopen.
        let uncached_id = env.create_file("uncached_verity").await;
        env.write_file_bytes(uncached_id, &vec![0x5a; 8192]).await;
        env.proxy.enable_verity(uncached_id, &verity_opts).await.unwrap().unwrap();

        let verity_id = env.create_file("cached_verity").await;
        env.write_file_bytes(verity_id, &vec![0x5a; 8192]).await;
        env.proxy.enable_verity(verity_id, &verity_opts).await.unwrap().unwrap();

        let empty_id = env.create_file("empty_verity").await;
        env.proxy.enable_verity(empty_id, &verity_opts).await.unwrap().unwrap();
        let (empty_opts, empty_root) =
            env.proxy.get_verity_descriptor(empty_id).await.unwrap().unwrap();
        assert_eq!(empty_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(empty_root.len(), 32);

        let sha512_id = env.create_file("sha512_verity").await;
        env.write_file_bytes(sha512_id, &vec![0x9d; 8192]).await;
        env.proxy.enable_verity(sha512_id, &sha512_opts).await.unwrap().unwrap();
        let (s512_opts, s512_root) =
            env.proxy.get_verity_descriptor(sha512_id).await.unwrap().unwrap();
        assert_eq!(s512_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha512));
        assert_eq!(s512_root.len(), 64);

        let corrupt_id = env.create_file("corrupt_verity").await;
        env.write_file_bytes(corrupt_id, &vec![0x5a; 8192]).await;
        env.proxy.enable_verity(corrupt_id, &verity_opts).await.unwrap().unwrap();

        let plain_id = env.create_file("plain").await;
        let dir_id = env.create_dir("dir").await;
        let sym_id = env.create_symlink("sym", b"target").await;

        // Edge cases on RW mount.
        assert_eq!(
            env.proxy.get_verity_descriptor(plain_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        // Cached unverified `Paged` handle returns `NOT_SUPPORTED`, and cached 0-byte verified
        // file (`Verity` backing with `NO_MAPPER_KEY`) returns its descriptor.
        let cached_plain_vmo = env.get_vmo(plain_id, fio::VmoFlags::READ).await.unwrap();
        assert!(env.remote_vol.node_cache.contains_key(plain_id));
        assert_eq!(
            env.proxy.get_verity_descriptor(plain_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        drop(cached_plain_vmo);

        let cached_empty_vmo = env.get_vmo(empty_id, fio::VmoFlags::READ).await.unwrap();
        match env.remote_vol.node_cache.get_if_cached(empty_id).unwrap() {
            Some(TryOpenResult::Opened(vmo)) => assert!(vmo.paged_handle().is_none()),
            _ => panic!("expected cached Verity RemoteVmo for empty_id"),
        }
        let (cached_empty_opts, cached_empty_root) =
            env.proxy.get_verity_descriptor(empty_id).await.unwrap().unwrap();
        assert_eq!(cached_empty_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(cached_empty_root, empty_root);
        drop(cached_empty_vmo);

        assert_eq!(
            env.proxy.get_verity_descriptor(dir_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        assert_eq!(
            env.proxy.get_verity_descriptor(env.client.root_dir_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        assert_eq!(
            env.proxy.get_verity_descriptor(sym_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        assert_eq!(
            env.proxy.get_verity_descriptor(999_999).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );
        assert_eq!(
            env.proxy.get_verity_descriptor(INVALID_OBJECT_ID).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            env.proxy.get_verity_descriptor(env.client.graveyard_dir_id).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            env.proxy
                .get_verity_descriptor(env.store.internal_directory_object_id())
                .await
                .unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );

        // Pending FIFO creation referencing `object_id` is drained before descriptor lookup.
        let queued_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(queued_id, "queued_verity")).unwrap();
        assert_eq!(
            env.proxy.get_verity_descriptor(queued_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );

        // Purging object fails with `NOT_FOUND` even while open child VMO keeps it live.
        let purging_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(purging_id, "purging")).unwrap();
        let child_vmo =
            env.get_vmo(purging_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        env.client.write_tx(&env.client.make_unlink_file_tx(purging_id, "purging")).unwrap();
        env.client.write_purge(purging_id).unwrap();
        assert_eq!(
            env.proxy.get_verity_descriptor(purging_id).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );
        drop(child_vmo);
        env.wait_object_missing(purging_id).await;

        let (snapshot, _, _) = env.close_and_take_device().await;
        (
            snapshot,
            uncached_id,
            verity_id,
            empty_id,
            sha512_id,
            plain_id,
            dir_id,
            sym_id,
            corrupt_id,
            paged_root,
            empty_root,
            s512_root,
        )
    };

    // Corrupt `corrupt_id`'s on-disk `FSVERITY_MERKLE` attribute while uncached, and test RW/RO
    // mounts with driver pager enabled.
    {
        let (fs, _mapper) = open_test_fs_with_driver_pager(snapshot, false).await;
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
        let (remote_vol, client) = attach_remote_volume(store, None, None, false).await;

        // Flip a bit in the Merkle attribute while keeping length a multiple of 32 bytes.
        let corrupt_handle =
            ObjectStore::open_object(&remote_vol, corrupt_id, HandleOptions::default())
                .await
                .unwrap();
        let mut merkle =
            corrupt_handle.read_attr(AttributeId::FSVERITY_MERKLE).await.unwrap().unwrap();
        merkle[0] ^= 0xff;
        corrupt_handle.write_attr(AttributeId::FSVERITY_MERKLE, &merkle).await.unwrap();
        drop(corrupt_handle);

        // Uncached verified files (SHA-256, 0-byte, SHA-512) succeed without polluting `node_cache`.
        assert!(!remote_vol.node_cache.contains_key(uncached_id));
        let (got_opts, got_root) =
            client.proxy.get_verity_descriptor(uncached_id).await.unwrap().unwrap();
        assert!(!remote_vol.node_cache.contains_key(uncached_id));
        assert_eq!(got_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(got_opts.salt.as_deref(), Some(salt.as_slice()));
        assert_eq!(got_root, expected_root);

        assert!(!remote_vol.node_cache.contains_key(empty_id));
        let (got_empty_opts, got_empty_root) =
            client.proxy.get_verity_descriptor(empty_id).await.unwrap().unwrap();
        assert!(!remote_vol.node_cache.contains_key(empty_id));
        assert_eq!(got_empty_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(got_empty_root, expected_empty_root);

        assert!(!remote_vol.node_cache.contains_key(sha512_id));
        let (got_s512_opts, got_s512_root) =
            client.proxy.get_verity_descriptor(sha512_id).await.unwrap().unwrap();
        assert!(!remote_vol.node_cache.contains_key(sha512_id));
        assert_eq!(got_s512_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha512));
        assert_eq!(got_s512_root, expected_sha512_root);

        // Cached `Verity` backing also returns the descriptor (and hits the in-memory cache on a
        // repeat call).
        let ro_vmo = client.get_vmo(verity_id, fio::VmoFlags::READ).await.unwrap();
        assert!(remote_vol.node_cache.contains_key(verity_id));
        let (verity_opts_out, verity_root_out) =
            client.proxy.get_verity_descriptor(verity_id).await.unwrap().unwrap();
        assert_eq!(verity_opts_out.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(verity_opts_out.salt.as_deref(), Some(salt.as_slice()));
        assert_eq!(verity_root_out, expected_root);
        let (cached_verity_opts, cached_verity_root) =
            client.proxy.get_verity_descriptor(verity_id).await.unwrap().unwrap();
        assert_eq!(cached_verity_opts, verity_opts_out);
        assert_eq!(cached_verity_root, verity_root_out);
        drop(ro_vmo);

        // Corrupt Merkle attribute returns `IO_DATA_INTEGRITY`.
        assert_eq!(
            client.proxy.get_verity_descriptor(corrupt_id).await.unwrap(),
            Err(zx::Status::IO_DATA_INTEGRITY.into_raw())
        );

        // Closed FIFO fails with `BAD_STATE`.
        remote_vol.close_fifo().await;
        assert_eq!(
            client.proxy.get_verity_descriptor(uncached_id).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        let _ = client.proxy.close().await;
        remote_vol.wait().await;
        let ro_snap = fs.device().snapshot().unwrap();
        fs.close().await.unwrap();

        // Read-only mount serves uncached & cached `GetVerityDescriptor`.
        let (ro_fs, _ro_mapper) = open_test_fs_with_driver_pager(ro_snap, true).await;
        let ro_root_vol = root_volume(ro_fs.clone()).await.unwrap();
        let ro_store =
            ro_root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
        let (ro_remote_vol, ro_client) = attach_remote_volume(ro_store, None, None, true).await;
        assert!(!ro_remote_vol.node_cache.contains_key(uncached_id));
        let (ro_opts, ro_root) =
            ro_client.proxy.get_verity_descriptor(uncached_id).await.unwrap().unwrap();
        assert!(!ro_remote_vol.node_cache.contains_key(uncached_id));
        assert_eq!(ro_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(ro_opts.salt.as_deref(), Some(salt.as_slice()));
        assert_eq!(ro_root, expected_root);

        let ro_cached_vmo = ro_client.get_vmo(verity_id, fio::VmoFlags::READ).await.unwrap();
        assert!(ro_remote_vol.node_cache.contains_key(verity_id));
        let (ro_cached_opts, ro_cached_root) =
            ro_client.proxy.get_verity_descriptor(verity_id).await.unwrap().unwrap();
        assert_eq!(ro_cached_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(ro_cached_root, expected_root);
        drop(ro_cached_vmo);

        assert_eq!(
            ro_client.proxy.get_verity_descriptor(plain_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        assert_eq!(
            ro_client.proxy.get_verity_descriptor(dir_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        assert_eq!(
            ro_client.proxy.get_verity_descriptor(sym_id).await.unwrap(),
            Err(zx::Status::NOT_SUPPORTED.into_raw())
        );
        let _ = ro_client.proxy.close().await;
        ro_remote_vol.wait().await;
        ro_fs.close().await.unwrap();
    }

    // Locked fscrypt file returns `ACCESS_DENIED` while key is locked, then succeeds after unlock.
    {
        const FSCRYPT_WRAPPING_KEY_ID: [u8; 16] = [0x42; 16];
        const FSCRYPT_RAW_KEY: [u8; 32] = [0xab; 32];
        let enc_env = {
            let (fs, mapper) = format_test_fs_with_driver_pager(32768).await;
            let root_vol = root_volume(fs.clone()).await.unwrap();
            let crypt = Arc::new(new_insecure_crypt());
            let store = root_vol
                .new_volume(
                    "remote_test_vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let mut env = TestEnv::from_store_with_config(
                fs,
                store,
                Some(crypt),
                Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
                true,
            )
            .await;
            env.mapper = Some(mapper);
            env
        };
        let crypt = enc_env.crypt.as_ref().unwrap().clone();
        crypt.add_wrapping_key(FSCRYPT_WRAPPING_KEY_ID, FSCRYPT_RAW_KEY).unwrap();

        let fscrypt_file_id = enc_env.client.alloc_object_id().await;
        let (key, _unwrapped) = <_ as Crypt>::create_key_with_id(
            &*crypt,
            fscrypt_file_id,
            FSCRYPT_WRAPPING_KEY_ID,
            ObjectType::File,
            fio::FscryptPolicyFlags::empty(),
            fio::FscryptFilenamesMode::Aes256Cts,
        )
        .await
        .unwrap();
        let mut create_tx = enc_env.client.make_create_file_tx(fscrypt_file_id, "fscrypt_verity");
        create_tx.mutations.insert(
            1,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(fscrypt_file_id),
                ObjectValue::keys(vec![(FSCRYPT_KEY_ID, key)].into()),
            ),
        );
        enc_env.client.write_tx(&create_tx).unwrap();
        enc_env.write_file_bytes(fscrypt_file_id, &vec![0x7e; 4096]).await;
        enc_env.proxy.enable_verity(fscrypt_file_id, &verity_opts).await.unwrap().unwrap();
        enc_env.sync(fscrypt_file_id).await.unwrap();
        let (_, fscrypt_expected_root) =
            enc_env.proxy.get_verity_descriptor(fscrypt_file_id).await.unwrap().unwrap();

        // Evict cached VMO & key, and forget wrapping key so `GetVerityDescriptor` sees a locked
        // fscrypt file. Wait for the replaced pre-verity VMO's async `VMO_ZERO_CHILDREN` to drop
        // its keepalive on the replacement verity VMO.
        enc_env.remote_vol.minimize_memory().await;
        wait_until(|| async { !enc_env.remote_vol.node_cache.contains_key(fscrypt_file_id) }).await;
        let _ = enc_env.store.key_manager().remove(fscrypt_file_id).await;
        crypt.forget_wrapping_key(&FSCRYPT_WRAPPING_KEY_ID).unwrap();

        assert_eq!(
            enc_env.proxy.get_verity_descriptor(fscrypt_file_id).await.unwrap(),
            Err(zx::Status::ACCESS_DENIED.into_raw())
        );

        crypt.add_wrapping_key(FSCRYPT_WRAPPING_KEY_ID, FSCRYPT_RAW_KEY).unwrap();
        let (unlocked_opts, unlocked_root) =
            enc_env.proxy.get_verity_descriptor(fscrypt_file_id).await.unwrap().unwrap();
        assert_eq!(unlocked_opts.hash_algorithm, Some(fio::HashAlgorithm::Sha256));
        assert_eq!(unlocked_opts.salt.as_deref(), Some(salt.as_slice()));
        assert_eq!(unlocked_root, fscrypt_expected_root);

        enc_env.close_and_fsck().await;
    }
}

#[fuchsia::test(threads = 4)]
async fn test_take_modified_tracks_vmo_writes_across_flushes() {
    let salt = vec![0x4d; 8];
    let verity_opts = fio::VerificationOptions {
        hash_algorithm: Some(fio::HashAlgorithm::Sha256),
        salt: Some(salt),
        ..Default::default()
    };

    let (snapshot, uncached_file_id, verity_file_id) = {
        let env = TestEnv::new_with_driver_pager().await;

        let file_id = env.create_file("mmap_file").await;
        let uncached_file_id = env.create_file("uncached_file").await;
        let verity_file_id = env.create_file("verity_file").await;
        env.write_file_bytes(verity_file_id, &vec![0x33; 4096]).await;
        env.proxy.enable_verity(verity_file_id, &verity_opts).await.unwrap().unwrap();
        let dir_id = env.create_dir("dir").await;
        let sym_id = env.create_symlink("sym", b"target").await;

        // Edge cases.
        assert_eq!(
            env.proxy.take_modified(INVALID_OBJECT_ID).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            env.proxy.take_modified(env.client.graveyard_dir_id).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            env.proxy.take_modified(env.store.internal_directory_object_id()).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(
            env.proxy.take_modified(999_999).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );

        // Uncached file, directory, symlink, and verity file return `false`.
        assert_eq!(env.proxy.take_modified(uncached_file_id).await.unwrap(), Ok(false));
        assert!(!env.remote_vol.node_cache.contains_key(uncached_file_id));
        assert_eq!(env.proxy.take_modified(dir_id).await.unwrap(), Ok(false));
        assert_eq!(env.proxy.take_modified(sym_id).await.unwrap(), Ok(false));
        assert_eq!(env.proxy.take_modified(verity_file_id).await.unwrap(), Ok(false));

        // Freshly opened child VMO reports unmodified before any writes or resizes.
        let rw_vmo =
            env.get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));

        // Direct VMO writes set `modified = true`, which resets to `false` on the second query.
        rw_vmo.write(&[0x11; 16], 0).unwrap();
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(true));
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));

        // Flushes (`FlushType::Background` and `Sync`) must NOT consume the kernel modified flag.
        // Dirty a full `FLUSH_BATCH_SIZE` so `FlushType::Background` actually flushes pages.
        let batch_payload = vec![0x22u8; FLUSH_BATCH_SIZE as usize];
        env.proxy.truncate(file_id, FLUSH_BATCH_SIZE).await.unwrap().unwrap();
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));
        rw_vmo.write(&batch_payload, 0).unwrap();
        env.remote_vol.flush_all_files(FlushType::Background).await;
        env.sync(file_id).await.unwrap();
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(true));
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));
        env.proxy.truncate(file_id, 4096).await.unwrap().unwrap();
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));

        // Dropping the child VMO while dirty pages remain retains the cached `RemoteVmo`.
        rw_vmo.write(&[0x33; 16], 0).unwrap();
        drop(rw_vmo);
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_id) }).await;
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(true));
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));
        env.sync(file_id).await.unwrap();
        wait_until(|| async { !env.remote_vol.node_cache.contains_key(file_id) }).await;

        // 1. Clean eviction after `Sync` without calling `TakeModified` first does not retain
        // server-side `modified` state (clients must drain before releasing the last child VMO).
        let sync_evict_id = env.create_file("sync_evict").await;
        env.proxy.truncate(sync_evict_id, 4096).await.unwrap().unwrap();
        let sync_evict_vmo =
            env.get_vmo(sync_evict_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        sync_evict_vmo.write(&[0x55; 16], 0).unwrap();
        env.sync(sync_evict_id).await.unwrap();
        drop(sync_evict_vmo);
        wait_until(|| async { !env.remote_vol.node_cache.contains_key(sync_evict_id) }).await;
        assert_eq!(env.proxy.take_modified(sync_evict_id).await.unwrap(), Ok(false));

        // 2. Write >= `FLUSH_BATCH_SIZE` -> drop child VMO (dirty-retained) -> background flush
        // cleans dirty pages and evicts `RemoteVmo`; once evicted, `TakeModified` returns `false`.
        let bg_evict_id = env.create_file("bg_evict").await;
        env.proxy.truncate(bg_evict_id, FLUSH_BATCH_SIZE).await.unwrap().unwrap();
        let bg_evict_vmo =
            env.get_vmo(bg_evict_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        bg_evict_vmo.write(&batch_payload, 0).unwrap();
        drop(bg_evict_vmo);
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(bg_evict_id) }).await;
        env.remote_vol.flush_all_files(FlushType::Background).await;
        assert!(!env.remote_vol.node_cache.is_dirty_retained(bg_evict_id));
        assert!(!env.remote_vol.node_cache.contains_key(bg_evict_id));
        assert_eq!(env.proxy.take_modified(bg_evict_id).await.unwrap(), Ok(false));

        // Pending FIFO creation referencing an object is drained before `TakeModified` checks
        // existence.
        let queued_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(queued_id, "queued")).unwrap();
        assert_eq!(env.proxy.take_modified(queued_id).await.unwrap(), Ok(false));

        // Enabling fs-verity after VMO writes ignores modification tracking (`Ok(false)`) for
        // driver-paged `Verity` nodes.
        let rw_before_verity =
            env.get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        rw_before_verity.write(&[0x44; 16], 0).unwrap();
        drop(rw_before_verity);
        wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(file_id) }).await;
        env.proxy.enable_verity(file_id, &verity_opts).await.unwrap().unwrap();
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));
        let cached_verity = env.get_vmo(file_id, fio::VmoFlags::READ).await.unwrap();
        match env.remote_vol.node_cache.get_if_cached(file_id).unwrap() {
            Some(TryOpenResult::Opened(vmo)) => {
                assert!(vmo.paged_handle().is_none());
                assert!(vmo.is_verity());
            }
            _ => panic!("expected cached driver-paged Verity RemoteVmo for file_id"),
        }
        assert_eq!(env.proxy.take_modified(file_id).await.unwrap(), Ok(false));
        drop(cached_verity);

        // Purging object fails with `NOT_FOUND` even while an open child VMO keeps it live.
        let purging_id = env.client.alloc_object_id().await;
        env.client.write_tx(&env.client.make_create_file_tx(purging_id, "purging")).unwrap();
        let purging_vmo =
            env.get_vmo(purging_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        env.client.write_tx(&env.client.make_unlink_file_tx(purging_id, "purging")).unwrap();
        env.client.write_purge(purging_id).unwrap();
        assert_eq!(
            env.proxy.take_modified(purging_id).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );
        drop(purging_vmo);
        env.wait_object_missing(purging_id).await;

        let (snapshot, _, _) = env.close_and_take_device().await;
        (snapshot, uncached_file_id, verity_file_id)
    };

    // Reopen with driver pager (RW for cached Verity & closed FIFO, then RO).
    let (fs, _mapper) = open_test_fs_with_driver_pager(snapshot, false).await;
    let root_vol = root_volume(fs.clone()).await.unwrap();
    let store = root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
    let (remote_vol, client) = attach_remote_volume(store, None, None, false).await;

    let cached_verity_vmo = client.get_vmo(verity_file_id, fio::VmoFlags::READ).await.unwrap();
    assert!(remote_vol.node_cache.contains_key(verity_file_id));
    assert_eq!(client.proxy.take_modified(verity_file_id).await.unwrap(), Ok(false));
    drop(cached_verity_vmo);

    // Closed FIFO returns `BAD_STATE`.
    remote_vol.close_fifo().await;
    assert_eq!(
        client.proxy.take_modified(uncached_file_id).await.unwrap(),
        Err(zx::Status::BAD_STATE.into_raw())
    );
    let _ = client.proxy.close().await;
    remote_vol.wait().await;
    let ro_snap = fs.device().snapshot().unwrap();
    fs.close().await.unwrap();

    // Read-only mount returns `Ok(false)` on uncached and cached objects, `NOT_FOUND` on missing.
    let (ro_fs, _ro_mapper) = open_test_fs_with_driver_pager(ro_snap, true).await;
    let ro_root_vol = root_volume(ro_fs.clone()).await.unwrap();
    let ro_store = ro_root_vol.volume("remote_test_vol", StoreOptions::default()).await.unwrap();
    let (ro_remote_vol, ro_client) = attach_remote_volume(ro_store, None, None, true).await;
    assert!(!ro_remote_vol.node_cache.contains_key(uncached_file_id));
    assert_eq!(ro_client.proxy.take_modified(uncached_file_id).await.unwrap(), Ok(false));
    let ro_vmo = ro_client.get_vmo(uncached_file_id, fio::VmoFlags::READ).await.unwrap();
    assert!(ro_remote_vol.node_cache.contains_key(uncached_file_id));
    assert_eq!(ro_client.proxy.take_modified(uncached_file_id).await.unwrap(), Ok(false));
    drop(ro_vmo);
    assert_eq!(
        ro_client.proxy.take_modified(999_999).await.unwrap(),
        Err(zx::Status::NOT_FOUND.into_raw())
    );
    let _ = ro_client.proxy.close().await;
    ro_remote_vol.wait().await;
    ro_fs.close().await.unwrap();

    // Non-empty `Paged`-fallback verity file (`EncryptionKey::FxfsSingleKey` causes
    // `open_verity_with_driver_info` to return `Ok(None)` and `supports_driver_fsverity` to return
    // `Ok(false)`): verify `handle_take_modified` returns `Ok(false)` on a `RemoteVmoBacking::Paged`
    // node with `vmo.is_verity() == true` even when the underlying kernel `modified` bit was set
    // prior to `enable_verity`.
    {
        let enc_env = {
            let (fs, mapper) = format_test_fs_with_driver_pager(32768).await;
            let root_vol = root_volume(fs.clone()).await.unwrap();
            let crypt = Arc::new(new_insecure_crypt());
            let store = root_vol
                .new_volume(
                    "remote_test_vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let mut env = TestEnv::from_store_with_config(
                fs,
                store,
                Some(crypt),
                Some((16, 16 * TRANSACTION_METADATA_MAX_AMOUNT)),
                true,
            )
            .await;
            env.mapper = Some(mapper);
            env
        };
        let crypt = enc_env.crypt.as_ref().unwrap().clone();
        let paged_verity_id = enc_env.create_file("paged_verity_modified").await;
        let (fxfs_key, _unwrapped) =
            crypt.create_key(paged_verity_id, KeyPurpose::Data).await.unwrap();
        let mut key_txn = enc_env
            .store
            .new_transaction(
                lock_keys![LockKey::object(enc_env.store.store_object_id(), paged_verity_id)],
                Options::default(),
            )
            .await
            .unwrap();
        key_txn.add(
            enc_env.store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::keys(paged_verity_id),
                ObjectValue::keys(
                    vec![(VOLUME_DATA_KEY_ID, EncryptionKey::FxfsSingleKey(fxfs_key))].into(),
                ),
            ),
        );
        key_txn.commit().await.unwrap();
        let _ = enc_env.store.key_manager().remove(paged_verity_id).await;
        enc_env.proxy.truncate(paged_verity_id, 4096).await.unwrap().unwrap();

        let pv_vmo = enc_env
            .get_vmo(paged_verity_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE)
            .await
            .unwrap();
        pv_vmo.write(&[0x44; 4096], 0).unwrap();
        let pinned_paged_vmo =
            match enc_env.remote_vol.node_cache.get_if_cached(paged_verity_id).unwrap() {
                Some(TryOpenResult::Opened(vmo)) => vmo,
                _ => panic!("expected cached RemoteVmo for paged_verity_id"),
            };
        drop(pv_vmo);
        wait_until(|| async {
            pinned_paged_vmo.paged_handle().unwrap().vmo().info().unwrap().num_children == 0
                && pinned_paged_vmo.open_count() == 1
        })
        .await;

        enc_env.proxy.enable_verity(paged_verity_id, &verity_opts).await.unwrap().unwrap();
        assert!(
            pinned_paged_vmo.paged_handle().is_some(),
            "expected legacy FxfsSingleKey verity file to stay on RemoteVmoBacking::Paged"
        );
        assert!(pinned_paged_vmo.is_verity());
        assert!(enc_env.remote_vol.node_cache.is_cached(&pinned_paged_vmo));
        // Even while the same `Paged` `RemoteVmo` still carries the pre-verity kernel `modified`
        // bit, `TakeModified` must return `Ok(false)` because `vmo.is_verity()` is true.
        assert_eq!(enc_env.proxy.take_modified(paged_verity_id).await.unwrap(), Ok(false));
        assert!(
            pinned_paged_vmo.paged_handle().unwrap().take_modified().unwrap(),
            "expected underlying kernel modified bit to remain set until checked directly"
        );
        drop(pinned_paged_vmo);
        wait_until(|| async { !enc_env.remote_vol.node_cache.contains_key(paged_verity_id) }).await;

        let cached_paged_verity =
            enc_env.get_vmo(paged_verity_id, fio::VmoFlags::READ).await.unwrap();
        match enc_env.remote_vol.node_cache.get_if_cached(paged_verity_id).unwrap() {
            Some(TryOpenResult::Opened(vmo)) => {
                assert!(
                    vmo.paged_handle().is_some(),
                    "expected reopened FxfsSingleKey verity file to use RemoteVmoBacking::Paged"
                );
                assert!(vmo.is_verity());
            }
            _ => panic!("expected cached Paged RemoteVmo for paged_verity_id"),
        }
        assert_eq!(enc_env.proxy.take_modified(paged_verity_id).await.unwrap(), Ok(false));
        drop(cached_paged_verity);

        enc_env.close_and_fsck().await;
    }
}

#[fuchsia::test(threads = 4)]
async fn test_take_modified_truncate_allocate_and_explicit_mtime_drain() {
    let env = TestEnv::new_with_driver_pager().await;

    // 1. `Truncate` (grow and shrink) resets cached kernel `modified` state on success, while
    // subsequent VMO writes set it again.
    let trunc_id = env.create_file("trunc_file").await;
    let trunc_vmo =
        env.get_vmo(trunc_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    trunc_vmo.write(&[0x11; 16], 0).unwrap();
    env.proxy.truncate(trunc_id, 4096).await.unwrap().unwrap();
    assert_eq!(env.proxy.take_modified(trunc_id).await.unwrap(), Ok(false));
    trunc_vmo.write(&[0x22; 16], 0).unwrap();
    env.proxy.truncate(trunc_id, 2048).await.unwrap().unwrap();
    assert_eq!(env.proxy.take_modified(trunc_id).await.unwrap(), Ok(false));

    // Dirty-retained `modified` is also cleared on `Truncate`.
    trunc_vmo.write(&[0x33; 16], 0).unwrap();
    drop(trunc_vmo);
    wait_until(|| async { env.remote_vol.node_cache.is_dirty_retained(trunc_id) }).await;
    env.proxy.truncate(trunc_id, 8192).await.unwrap().unwrap();
    assert_eq!(env.proxy.take_modified(trunc_id).await.unwrap(), Ok(false));

    // Subsequent writes after `Truncate` still report `true`.
    let trunc_vmo2 =
        env.get_vmo(trunc_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    trunc_vmo2.write(&[0x44; 16], 0).unwrap();
    assert_eq!(env.proxy.take_modified(trunc_id).await.unwrap(), Ok(true));
    drop(trunc_vmo2);

    // 2. Size-extending `Allocate` clears cached `modified`, whereas in-bounds `Allocate` leaves
    // it untouched.
    let alloc_id = env.create_file("alloc_file").await;
    let alloc_vmo =
        env.get_vmo(alloc_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    alloc_vmo.write(&[0x55; 16], 0).unwrap();
    env.proxy.allocate(alloc_id, 0, 8192, fio::AllocateMode::empty()).await.unwrap().unwrap();
    assert_eq!(env.proxy.take_modified(alloc_id).await.unwrap(), Ok(false));

    // In-bounds `Allocate` leaves cached `modified == true` intact.
    alloc_vmo.write(&[0x66; 16], 0).unwrap();
    env.proxy.allocate(alloc_id, 0, 4096, fio::AllocateMode::empty()).await.unwrap().unwrap();
    assert_eq!(env.proxy.take_modified(alloc_id).await.unwrap(), Ok(true));

    // Subsequent extending `Allocate` clears cached `modified`, and later VMO writes set it again.
    alloc_vmo.write(&[0x77; 16], 0).unwrap();
    env.proxy.allocate(alloc_id, 8192, 4096, fio::AllocateMode::empty()).await.unwrap().unwrap();
    assert_eq!(env.proxy.take_modified(alloc_id).await.unwrap(), Ok(false));
    alloc_vmo.write(&[0x88; 16], 8192).unwrap();
    assert_eq!(env.proxy.take_modified(alloc_id).await.unwrap(), Ok(true));
    drop(alloc_vmo);

    // 3. Explicit-mtime (`utimensat`) drain pattern: draining `TakeModified` before committing the
    // transaction updating the timestamps discards prior `zx::Stream` writes without hiding
    // post-`utimensat` writes.
    let stream_id = env.create_file("stream_utimens").await;
    let stream_vmo =
        env.get_vmo(stream_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
    stream_write(&stream_vmo, 0, b"stream write").await;
    assert_eq!(env.proxy.take_modified(stream_id).await.unwrap(), Ok(true));
    assert_eq!(env.proxy.take_modified(stream_id).await.unwrap(), Ok(false));
    stream_write(&stream_vmo, 0, b"after utimensat").await;
    assert_eq!(env.proxy.take_modified(stream_id).await.unwrap(), Ok(true));
    drop(stream_vmo);

    env.close_and_fsck().await;
}

#[fuchsia::test]
async fn test_remote_volume_flush_periodic_records_periodic_stats() {
    let env = TestEnv::new().await;
    let file_id = env.client.alloc_object_id().await;
    env.client.write_tx(&env.client.make_create_file_tx(file_id, "periodic_file")).unwrap();
    let vmo = env.get_vmo(file_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();

    // Initial 8 KiB write flushed via explicit sync.
    stream_write(&vmo, 0, &[0x11; 8192]).await;
    env.sync(file_id).await.unwrap();

    // 4 KiB EOF append flushed via `FxRemoteVolume::flush_periodic`.
    stream_write(&vmo, 8192, &[0x22; 4096]).await;
    BackgroundFlushTarget::flush_periodic(env.remote_vol.as_ref()).await;

    let inspector = Inspector::default();
    env.store.paged_write_stats().record_inspect(inspector.root());
    let hierarchy = read_inspect(&inspector).await.expect("read_inspect");
    let get = |name: &str| match hierarchy.get_property(name) {
        Some(Property::Uint(_, v)) => *v,
        other => panic!("unexpected {name}: {other:?}"),
    };
    assert_eq!(get("initial_small"), 1);
    assert_eq!(get("eof_append_4k"), 1);
    assert_eq!(get("periodic_small_appends"), 1);
    assert_eq!(get("sync_small_appends"), 0);

    drop(vmo);
    env.close_and_fsck().await;
}
