// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::node_cache::CacheSlot;
use super::*;
use crate::fuchsia::driver_pager::TestVmoDriverPager;
use crate::fuchsia::pager::{PageInRange, PagerBacked as _};
use crate::fuchsia::volume::READ_AHEAD_SIZE;
use fidl::endpoints::create_proxy;
use fxfs::filesystem::{FxFilesystemBuilder, OpenFxFilesystem};
use fxfs::fsck;
use fxfs::lsm_tree::persistent_layer::SyncPersistentLayer;
use fxfs::lsm_tree::types::{Layer, LayerIterator};
use fxfs::object_handle::{LayerObject, ObjectHandle, ReadObjectHandle as _, WriteObjectHandle};
use fxfs::object_store::object_record::EncryptionKey;
use fxfs::object_store::transaction::{LockKeys, Mutation, Options};
use fxfs::object_store::volume::root_volume;
use fxfs::object_store::{
    DirType, Directory, HandleOptions, MAX_INLINE_XATTR_SIZE, NewChildStoreOptions,
    ObjectDescriptor, StoreOptions, Timestamp,
};
use fxfs_crypt_common::CryptBase;
use fxfs_crypto::{Crypt, ObjectType, key_to_cipher};
use fxfs_insecure_crypto::new_insecure_crypt;
use rustc_hash::FxHashMap;
use std::ops::Bound;
use storage_device::DeviceHolder;
use storage_device::fake_device::{FakeDevice, Op};
use vmo_layer::VmoLayerObject;

fn new_test_fs_builder() -> FxFilesystemBuilder {
    FxFilesystemBuilder::new().driver_pager(Some(TestVmoDriverPager::new()))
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
    let layer_set = remote_vol.get_layer_set().expect("get_layer_set failed");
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

    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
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
            vmo.handle.truncate(4096).await.unwrap();
            vmo.handle.flush(FlushType::Sync).await.unwrap();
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

    let device = DeviceHolder::new(FakeDevice::new(16384, 512));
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
            vmo.handle.truncate(4096).await.unwrap();
            vmo.handle.flush(FlushType::Sync).await.unwrap();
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
    let mut fake_device = FakeDevice::new(16384, 512);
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
        vmo.handle.truncate(4096).await.unwrap();
        vmo.handle.flush(FlushType::Sync).await.unwrap();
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
        NodeGetResult::Vmo(_) => panic!("expected placeholder"),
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
        NodeGetResult::Vmo(_) => panic!("expected replacement placeholder after drop"),
    };
    assert!(futures::poll!(waiter_b.as_mut()).is_pending());

    let handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let vmo = RemoteVmo::new(handle);
    p2.commit(&vmo);

    // Committing `p2` wakes `waiter_b` with a handle to the committed `RemoteVmo`.
    let vmo_b = match waiter_b.await.unwrap() {
        NodeGetResult::Vmo(opened) => opened,
        NodeGetResult::Placeholder(_) => panic!("expected committed VMO"),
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
        NodeGetResult::Vmo(_) => panic!("expected placeholder"),
    };
    let handle0 =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let vmo0 = RemoteVmo::new(handle0);
    p0.commit(&vmo0);
    let _ = vmo0.handle.uncached_handle().get_key(None).await.unwrap();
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
        NodeGetResult::Vmo(_) => panic!("expected placeholder over dead weak entry"),
    };
    let stale_handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let stale_vmo = RemoteVmo::new(stale_handle);
    let live_handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let live_vmo = RemoteVmo::new(live_handle);
    p1.commit(&live_vmo);
    let _ = live_vmo.handle.uncached_handle().get_key(None).await.unwrap();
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
        NodeGetResult::Vmo(_) => panic!("expected placeholder"),
    };
    let after_lock_handle =
        ObjectStore::open_object(&remote_vol, file_id, HandleOptions::default()).await.unwrap();
    let after_lock_vmo = RemoteVmo::new(after_lock_handle);
    p2.commit(&after_lock_vmo);
    let _ = after_lock_vmo.handle.uncached_handle().get_key(None).await.unwrap();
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
    let env = StatelessTestEnv::new_encrypted().await;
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

async fn wait_until<F, Fut>(mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    while !predicate().await {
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

struct StatelessTestEnv {
    fs: OpenFxFilesystem,
    store: Arc<ObjectStore>,
    root_dir: Directory<ObjectStore>,
    remote_vol: Arc<FxRemoteVolume>,
    proxy: ffxfs::RemoteVolumeProxy,
    crypt: Option<Arc<CryptBase>>,
}

impl StatelessTestEnv {
    async fn new() -> Self {
        Self::create(None).await
    }

    async fn new_encrypted() -> Self {
        Self::create(Some(Arc::new(new_insecure_crypt()))).await
    }

    async fn create(crypt: Option<Arc<CryptBase>>) -> Self {
        let device = DeviceHolder::new(FakeDevice::new(32768, 512));
        let fs = new_test_fs_builder().format(device).await.unwrap();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store_opts = match &crypt {
            Some(crypt) => NewChildStoreOptions {
                options: StoreOptions {
                    crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                    ..Default::default()
                },
                ..Default::default()
            },
            None => NewChildStoreOptions::default(),
        };
        let store = root_vol.new_volume("remote_test_vol", store_opts).await.unwrap();
        Self::from_store(fs, store, crypt).await
    }

    async fn from_store(
        fs: OpenFxFilesystem,
        store: Arc<ObjectStore>,
        crypt: Option<Arc<CryptBase>>,
    ) -> Self {
        let root_dir = Directory::open(&store, store.root_directory_object_id()).await.unwrap();
        let remote_vol = FxRemoteVolume::new(store.clone(), None).unwrap();
        let (proxy, server_end) = create_proxy::<ffxfs::RemoteVolumeMarker>();
        remote_vol.serve(server_end.into_stream());
        Self { fs, store, root_dir, remote_vol, proxy, crypt }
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
            )
            .await
            .unwrap();
            let cipher = key_to_cipher(&key, &unwrapped).unwrap();
            txn.add(
                store_id,
                Mutation::insert_object(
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

    async fn sync(&self, object_id: u64) -> Result<(), zx::Status> {
        self.proxy.sync(object_id).await.expect("sync FIDL").map_err(zx::Status::err_from_raw)
    }

    async fn write_file_bytes(&self, object_id: u64, data: &[u8]) {
        let vmo =
            self.get_vmo(object_id, fio::VmoFlags::READ | fio::VmoFlags::WRITE).await.unwrap();
        stream_write(&vmo, 0, data).await;
    }

    async fn close(self) {
        let _ = self.proxy.close().await;
        self.remote_vol.wait().await;
        let _ = self.fs.close().await;
    }

    async fn close_and_fsck(self) {
        let _ = self.proxy.close().await;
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
    }

    async fn close_and_take_device(self) -> (DeviceHolder, u64, Option<Arc<dyn Crypt>>) {
        let store_id = self.store.store_object_id();
        self.proxy.close().await.unwrap().unwrap();
        self.remote_vol.wait().await;
        let Self { fs, store, root_dir, remote_vol, proxy, crypt } = self;
        drop((proxy, remote_vol, root_dir, store));
        fs.close().await.unwrap();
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
        let err = remote_vol.get_layer_set().expect_err("expected NotSupported error");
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
    let layer_set = remote_vol.get_layer_set().expect("get_layer_set failed");
    assert_eq!(layer_set.layers.len(), 1);
    let layer_file = layer_set.layers.into_iter().next().unwrap();

    let rights = layer_file.vmo.basic_info().unwrap().rights;
    assert!(!rights.contains(zx::Rights::WRITE));
    assert!(!rights.contains(zx::Rights::SIGNAL));
    assert!(rights.contains(zx::Rights::WAIT));

    let vmo_obj = Arc::new(
        // SAFETY: `get_layer_set` returns read-only handles to immutable persistent layer
        // files whose contents are never mutated while mapped.
        unsafe { VmoLayerObject::new(layer_file.vmo, layer_file.object_id, fs.block_size()) }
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
    let err = remote_vol.get_layer_set().expect_err("expected Inconsistent error");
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
        let env = StatelessTestEnv::new().await;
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
        let env = StatelessTestEnv::new_encrypted().await;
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
        let env = StatelessTestEnv::new().await;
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
    let ro_env = StatelessTestEnv::from_store(ro_fs, ro_store, None).await;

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
    let env = StatelessTestEnv::new().await;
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
    let env = StatelessTestEnv::new().await;
    let (slow_id, fast_id) =
        (env.create_file("slow_file").await, env.create_file("fast_file").await);

    let placeholder = match env.remote_vol.node_cache.get_or_reserve(slow_id).await.unwrap() {
        NodeGetResult::Placeholder(p) => p,
        NodeGetResult::Vmo(_) => panic!("expected placeholder for slow_id"),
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
        let env = StatelessTestEnv::new().await;
        let file_id = env.create_file("close_drain").await;
        let placeholder = match env.remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected placeholder"),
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
        let env = StatelessTestEnv::new().await;
        let file_id = env.create_file("terminate_drain").await;
        let placeholder = match env.remote_vol.node_cache.get_or_reserve(file_id).await.unwrap() {
            NodeGetResult::Placeholder(p) => p,
            NodeGetResult::Vmo(_) => panic!("expected placeholder"),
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
    let mut fake_device = FakeDevice::new(32768, 512);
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
    let env = StatelessTestEnv::from_store(fs, store, None).await;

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

    env.proxy.close().await.unwrap().unwrap();
    env.remote_vol.wait().await;
    // `force_clean` removes cache entries so dropping a still-open handle cannot re-pin a
    // dirty strong reference cycle in `node_cache`.
    assert!(!env.remote_vol.node_cache.contains_key(closed_oid));
    assert!(!env.remote_vol.node_cache.contains_key(open_oid));
    drop(open_vmo);
    assert!(!env.remote_vol.node_cache.contains_key(open_oid));
    let StatelessTestEnv { fs, store, root_dir, remote_vol, proxy, .. } = env;
    drop((proxy, remote_vol, root_dir, store));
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
    ) -> Result<(EncryptionKey, fxfs_crypto::UnwrappedKey), zx::Status> {
        self.delegate.create_key_with_id(owner, wrapping_key_id, object_type, flags).await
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
    let device = DeviceHolder::new(FakeDevice::new(32768, 512));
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
    let env = StatelessTestEnv::from_store(fs, store, Some(base_crypt)).await;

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

    let env = StatelessTestEnv::new().await;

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
    let cached_remote_vmo =
        remote_volume.node_cache.get_if_cached(object_id).expect("expected cached RemoteVmo");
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
    proxy.sync(object_id).await.unwrap().map_err(zx::Status::err_from_raw).expect("sync failed");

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
    let env = StatelessTestEnv::new().await;
    assert_eq!(
        env.proxy.allocate_object_ids(0).await.unwrap(),
        Err(zx::Status::INVALID_ARGS.into_raw())
    );
    assert_eq!(
        env.proxy.allocate_object_ids(ffxfs::MAX_ALLOCATE_OBJECT_IDS + 1).await.unwrap(),
        Err(zx::Status::INVALID_ARGS.into_raw())
    );

    let base_id = env.store.last_object_id();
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
    let StatelessTestEnv { fs, store, root_dir, remote_vol, proxy, .. } = env;
    drop((proxy, remote_vol, root_dir, store));
    fs.close().await.unwrap();
    let device = fs.take_device().await;

    // 2. Read-only mount rejects AllocateObjectIds with ACCESS_DENIED.
    device.reopen(true);
    let ro_fs = new_test_fs_builder().read_only(true).open(device).await.unwrap();
    let ro_store = {
        let ro_root = root_volume(ro_fs.clone()).await.unwrap();
        ro_root.volume("remote_test_vol", StoreOptions::default()).await.unwrap()
    };
    let ro_env = StatelessTestEnv::from_store(ro_fs, ro_store, None).await;
    assert_eq!(
        ro_env.proxy.allocate_object_ids(1).await.unwrap(),
        Err(zx::Status::ACCESS_DENIED.into_raw())
    );
    ro_env.close().await;

    // 3. Encrypted store allocates distinct valid IDs.
    let enc_env = StatelessTestEnv::new_encrypted().await;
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
    let low32_env = StatelessTestEnv::from_store(low32_fs, low32_store, None).await;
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
