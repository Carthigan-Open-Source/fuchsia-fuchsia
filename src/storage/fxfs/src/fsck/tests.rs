// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::filesystem::{FxFilesystem, FxFilesystemBuilder, OpenFxFilesystem, SyncOptions};
use crate::fsck::errors::{FsckError, FsckFatal, FsckIssue, FsckWarning};
use crate::fsck::{
    FRAGMENTATION_COUNT_HISTOGRAM_PARAMS, FRAGMENTATION_SIZE_HISTOGRAM_PARAMS, FragmentationStats,
    FsckOptions, FsckResult, NUM_FRAGMENTATION_HISTOGRAM_SLOTS, fsck_volume_with_options,
    fsck_with_options, record_fsck_inspect, repair_warnings,
};
use crate::lsm_tree::Query;
use crate::lsm_tree::persistent_layer::{BloomFilterOptions, PersistentLayerWriter};
use crate::lsm_tree::types::{
    CoalescingIterator, Item, ItemRef, Key, LayerIterator, LayerWriter, Value,
};
use crate::object_handle::{INVALID_OBJECT_ID, ObjectHandle, ReadObjectHandle, WriteObjectHandle};
use crate::object_store::allocator::{AllocatorKey, AllocatorValue};
use crate::object_store::data_object_handle::OverwriteOptions;
use crate::object_store::directory::{
    self, Directory, MutableAttributesInternal, encrypt_filename,
};
use crate::object_store::extent::MIN_BLOCK_SIZE;
use crate::object_store::journal::super_block::SuperBlockInstance;
use crate::object_store::transaction::{
    self, LockKey, ObjectStoreMutation, Options, ReservationOptions, lock_keys,
};
use crate::object_store::volume::root_volume;
use crate::object_store::{
    AttributeId, AttributeKey, BytesAndNodes, ChildValue, DirType, DirectWriter, EncryptionKeys,
    ExtentMode, ExtentValue, FsverityMetadata, HandleOptions, Mutation, NewChildStoreOptions,
    ObjectAttributes, ObjectDescriptor, ObjectKey, ObjectKeyData, ObjectKind, ObjectStore,
    ObjectValue, PosixAttributes, PosixOwner, ProjectId, RootDigest, SetExtendedAttributeMode,
    StoreInfo, StoreOptions, Timestamp, VOLUME_DATA_KEY_ID,
};
use crate::serialized_types::{OLD_KEY_SERIALIZATION_VERSION, VersionedLatest};
use crate::testing::writer::Writer;
use anyhow::{Context, Error};
use assert_matches::assert_matches;
use async_trait::async_trait;
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_inspect::reader::{ArrayContent, DiagnosticsHierarchy, Property, read as read_inspect};
use fuchsia_inspect::{HistogramProperty as _, Inspector};
use fuchsia_sync::Mutex;
use futures::channel::oneshot;
use futures::join;
use fxfs_crypt_common::CryptBase;
use fxfs_crypto::{
    Cipher, Crypt, EncryptionKey, FxfsCipher, FxfsKey, KeyPurpose, ObjectType, UnwrappedKey,
    WrappedKey, WrappingKeyId,
};
use fxfs_insecure_crypto::new_insecure_crypt;
use mundane::hash::{Digest, Hasher, Sha256};
use rustc_hash::FxHashMap;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use storage_device::DeviceHolder;
use storage_device::fake_device::{FakeDevice, Op};
use storage_units::BlockSize;
use test_case::test_case;
use zx_status as zx;

const TEST_DEVICE_BLOCK_SIZE: BlockSize = BlockSize::SIZE_512B;
const TEST_DEVICE_BLOCK_COUNT: u64 = 8192;
const WRAPPING_KEY_ID: WrappingKeyId = u128::to_le_bytes(2);

struct FsckTest {
    filesystem: Option<OpenFxFilesystem>,
    errors: Mutex<Vec<FsckIssue>>,
    crypt: Option<Arc<CryptBase>>,
}

#[derive(Default)]
struct TestOptions {
    halt_on_error: bool,
    skip_system_fsck: bool,
    volume_store_id: Option<u64>,
}

impl FsckTest {
    async fn new() -> Self {
        let filesystem = FxFilesystem::new_empty(DeviceHolder::new(FakeDevice::new(
            TEST_DEVICE_BLOCK_COUNT,
            TEST_DEVICE_BLOCK_SIZE.get() as u32,
        )))
        .await
        .expect("new_empty failed");

        Self { filesystem: Some(filesystem), errors: Mutex::new(vec![]), crypt: None }
    }
    async fn remount(&mut self) -> Result<(), Error> {
        let fs = self.filesystem.take().unwrap();
        fs.close().await.expect("Failed to close FS");
        let device = fs.take_device().await;
        device.reopen(true);
        self.filesystem = Some(
            FxFilesystemBuilder::new()
                .read_only(true)
                .open(device)
                .await
                .context("Failed to open FS")?,
        );
        Ok(())
    }
    async fn remount_rw(&mut self) -> Result<(), Error> {
        let fs = self.filesystem.take().unwrap();
        fs.close().await.expect("Failed to close FS");
        let device = fs.take_device().await;
        device.reopen(false);
        self.filesystem = Some(
            FxFilesystemBuilder::new()
                .read_only(false)
                .open(device)
                .await
                .context("Failed to open FS")?,
        );
        Ok(())
    }
    async fn run(&self, test_options: TestOptions) -> Result<(), Error> {
        let options = FsckOptions {
            fail_on_warning: true,
            halt_on_error: test_options.halt_on_error,
            on_error: Box::new(|err| {
                if err.is_error() {
                    eprintln!("Fsck error: {:?}", &err);
                } else {
                    println!("Fsck warning: {:?}", &err);
                }
                self.errors.lock().push(err.clone());
            }),
            ..Default::default()
        };
        if !test_options.skip_system_fsck {
            fsck_with_options(self.filesystem(), &options).await?;
        }
        if let Some(store_id) = test_options.volume_store_id {
            fsck_volume_with_options(
                self.filesystem().as_ref(),
                &options,
                store_id,
                self.crypt.clone().map(|x| x as Arc<dyn Crypt>),
            )
            .await?;
        }
        Ok(())
    }
    fn filesystem(&self) -> Arc<FxFilesystem> {
        self.filesystem.as_ref().unwrap().deref().clone()
    }
    fn errors(&self) -> Vec<FsckIssue> {
        self.errors.lock().clone()
    }
    fn get_crypt(&mut self) -> Arc<CryptBase> {
        self.crypt.get_or_insert_with(|| Arc::new(new_insecure_crypt())).clone()
    }
}

// Creates a new layer file containing |items| and writes them in order into |store|, skipping all
// normal validation.  This allows bad records to be inserted into the object store (although they
// will still be subject to merging).
// Doing this in the root store might cause a variety of unrelated failures.
async fn install_items_in_store<K: Key, V: Value>(
    filesystem: &Arc<FxFilesystem>,
    store: &ObjectStore,
    items: impl AsRef<[Item<K, V>]>,
) {
    let device = filesystem.device();
    let parent_store = store.parent_store().unwrap();
    let mut transaction = filesystem
        .root_store()
        .new_transaction(lock_keys![], Options::default())
        .await
        .expect("new_transaction failed");
    let (layer_handle, cipher) = if let Some(crypt) = store.crypt().as_deref() {
        let object_id = store.get_next_object_id(&transaction).await.unwrap();
        let (key, unwrapped_key) =
            crypt.create_key(object_id.get(), KeyPurpose::Data).await.unwrap();
        let handle = ObjectStore::create_object_with_key(
            parent_store,
            &mut transaction,
            object_id,
            HandleOptions::default(),
            EncryptionKey::Fxfs(key),
        )
        .expect("create_object failed");
        (handle, Some(FxfsCipher::new(&unwrapped_key)))
    } else {
        let handle = ObjectStore::create_object(
            parent_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        (handle, None)
    };
    transaction.commit().await.expect("commit failed");

    {
        let mut writer = PersistentLayerWriter::<_, K, V>::new(
            DirectWriter::new_with_cipher(
                &layer_handle,
                Options::default(),
                cipher.as_ref().map(|c| c as &dyn Cipher),
            )
            .await,
            Some(BloomFilterOptions { num_items: items.as_ref().len() }),
            filesystem.block_size(),
        )
        .await
        .expect("writer new");
        for item in items.as_ref() {
            writer.write(item.as_item_ref()).await.expect("write failed");
        }
        writer.complete().await.expect("flush failed");
    }

    // store.store_info() holds the current state of the store including unflushed mods.
    // The on-disk version should represent the state of the store at the time the layer files
    // were written (i.e. excluding any entries pending in the journal) so we read it and modify
    // it's layer files.
    let store_info_handle = ObjectStore::open_object(
        parent_store,
        store.store_info_handle_object_id().unwrap(),
        HandleOptions::default(),
    )
    .await
    .expect("open store info handle failed");

    let mut store_info = if store_info_handle.get_size() == 0 {
        StoreInfo::default()
    } else {
        let mut cursor = std::io::Cursor::new(
            store_info_handle.contents(1000).await.expect("error reading content"),
        );
        StoreInfo::deserialize_with_version(&mut cursor).expect("deserialize_error").0
    };
    store_info.layers.push(layer_handle.object_id());
    let mut store_info_vec = vec![];
    store_info.serialize_with_version(&mut store_info_vec).expect("serialize failed");
    let mut buf = device.allocate_buffer(store_info_vec.len()).await;
    buf.copy_from_slice(&store_info_vec[..]);

    let mut transaction =
        store_info_handle.new_transaction().await.expect("new_transaction failed");
    store_info_handle.txn_write(&mut transaction, 0, buf.as_ref()).await.expect("txn_write failed");
    transaction.commit().await.expect("commit failed");
}

/* TODO(https://fxbug.dev/293949139): Fix this test
#[fuchsia::test]
async fn test_missing_graveyard() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let mut transaction = fs.root_store().new_transaction(
                lock_keys![],
                transaction::Options {
                    skip_journal_checks: true,
                    reservation: ReservationOptions::Borrowed,
                },
            )
            .await
            .expect("New transaction failed");
        transaction.add(root_store.store_object_id, Mutation::graveyard_directory(u64::MAX - 1));
        transaction.commit().await.expect("Commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::ExtraAllocations(_)),
            FsckIssue::Error(FsckError::AllocatedBytesMismatch(..))
        ]
    );
}
*/

#[fuchsia::test]
async fn test_bad_graveyard_value() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let root_store = fs.root_store();
        let graveyard_id = root_store.graveyard_directory_object_id();
        transaction.add(
            root_store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(graveyard_id, 1000),
                ObjectValue::Attribute { size: 500, has_overwrite_extents: false },
            ),
        );
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::BadGraveyardValue(_, object_id))] if object_id == 1000
    );
}

#[fuchsia::test]
async fn test_graveyard_entry_on_non_graveyard_object() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();
        let non_graveyard_id = root_store.root_directory_object_id();
        assert_ne!(non_graveyard_id, root_store.graveyard_directory_object_id());

        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(non_graveyard_id, 1000),
                ObjectValue::Some,
            ),
        );
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(non_graveyard_id, 1000, AttributeId::TEST_ID),
                ObjectValue::Some,
            ),
        );
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_trim_entry(non_graveyard_id, 1000),
                ObjectValue::Some,
            ),
        );
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(non_graveyard_id, 1001),
                ObjectValue::Attribute { size: 500, has_overwrite_extents: false },
            ),
        );
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(non_graveyard_id, 1002),
                ObjectValue::None,
            ),
        );
        transaction.commit().await.expect("commit failed");
        store_id
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::UnexpectedRecordInObjectStore(s0, _, _)),
            FsckIssue::Error(FsckError::UnexpectedRecordInObjectStore(s1, _, _)),
            FsckIssue::Error(FsckError::UnexpectedRecordInObjectStore(s2, _, _)),
            FsckIssue::Error(FsckError::UnexpectedRecordInObjectStore(s3, _, _)),
            FsckIssue::Error(FsckError::UnexpectedRecordInObjectStore(s4, _, _)),
        ] if [s0, s1, s2, s3, s4] == [store_id; 5]
    );
}

#[fuchsia::test]
async fn test_extra_allocation() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        // We need a discontiguous allocation, and some blocks will have been used up by other
        // things, so allocate the very last block.  Note that changing our allocation strategy
        // might break this test.
        let end = fs.block_size().align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
        fs.allocator()
            .mark_allocated(&mut transaction, 4, end - fs.block_size()..end)
            .expect("mark_allocated failed");
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::ExtraAllocations(_)), ..]);
}

#[fuchsia::test]
async fn test_fsck_before_open() {
    let mut test = FsckTest::new().await;

    let fs = test.filesystem.take().unwrap();
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;
    device.reopen(false);
    let fs = FxFilesystemBuilder::new()
        .fsck_before_open(true)
        .open(device)
        .await
        .expect("open should succeed when fsck passes");

    // Stage enough unqueued graveyard entries so that reaping them on a writable open fills a
    // journal block (4 KiB) and triggers background device writes without calling sync/close.
    let root_store = fs.root_store();
    for _ in 0..16 {
        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        for _ in 0..16 {
            let handle = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            root_store.add_to_graveyard(&mut transaction, handle.object_id());
        }
        transaction.commit().await.expect("commit failed");
    }

    {
        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let end = fs.block_size().align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
        fs.allocator()
            .mark_allocated(&mut transaction, 4, end - fs.block_size()..end)
            .expect("mark_allocated failed");
        transaction.commit().await.expect("commit failed");
    }
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;
    device.reopen(false);
    let image = read_device(&device).await;

    // Writable opens flush and reap the graveyard (writing to the device), but neither writes nor
    // flushes should happen if fsck fails.
    for read_only in [false, true] {
        let mut snapshot = FakeDevice::from_image(
            &mut std::io::Cursor::new(&image),
            TEST_DEVICE_BLOCK_SIZE.get() as u32,
        )
        .expect("from_image failed");
        snapshot.set_op_callback(|op| {
            assert!(!matches!(op, Op::Write | Op::Flush), "Unexpected device mutation");
            Ok(())
        });
        let holder = DeviceHolder::new(snapshot);
        let taken = holder.take_when_dropped();
        let err = FxFilesystemBuilder::new()
            .read_only(read_only)
            .fsck_before_open(true)
            .open(holder)
            .await
            .map(|_| ())
            .expect_err("open should fail when fsck fails");
        assert!(
            err.to_string().contains("Fsck failed")
                && format!("{err:#}").contains("Fsck encountered 1 errors"),
            "unexpected error: {err:#}"
        );
        assert_eq!(read_device(&taken.await).await, image);
    }

    // Control: opening the same image without `fsck_before_open` flushes and writes via the
    // background graveyard reaper.
    let flushes = Arc::new(AtomicUsize::new(0));
    let flushes_clone = flushes.clone();
    let (wrote_tx, wrote_rx) = oneshot::channel();
    let wrote_tx = Mutex::new(Some(wrote_tx));
    let mut control = FakeDevice::from_image(
        &mut std::io::Cursor::new(&image),
        TEST_DEVICE_BLOCK_SIZE.get() as u32,
    )
    .expect("from_image failed");
    control.set_op_callback(move |op| {
        match op {
            Op::Flush => {
                flushes_clone.fetch_add(1, Ordering::Relaxed);
            }
            Op::Write => {
                if let Some(tx) = wrote_tx.lock().take() {
                    let _ = tx.send(());
                }
            }
            Op::Read => {}
        }
        Ok(())
    });
    let fs = FxFilesystemBuilder::new()
        .open(DeviceHolder::new(control))
        .await
        .expect("open without fsck should succeed");
    assert!(flushes.load(Ordering::Relaxed) > 0, "expected flush on writable open");
    fs.graveyard().flush().await;
    wrote_rx.await.expect("expected graveyard reap to write to device");
    fs.close().await.expect("close failed");
}

async fn read_device(device: &DeviceHolder) -> Vec<u8> {
    let mut buf = device.allocate_buffer(device.size() as usize).await;
    device.read(0, buf.as_mut()).await.expect("read failed");
    buf.as_ref().to_vec()
}

#[fuchsia::test]
async fn test_misaligned_allocation() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        // We need a discontiguous allocation, and some blocks will have been used up by other
        // things, so allocate the very last block.  Note that changing our allocation strategy
        // might break this test.
        let end = fs.block_size().align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
        fs.allocator()
            .mark_allocated(&mut transaction, 99, end - fs.block_size() + 1..end)
            .expect("mark_allocated failed");
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { halt_on_error: true, ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::MisalignedAllocation(..))]);
}

async fn inject_allocator_item(
    test: &mut FsckTest,
    device_range: std::ops::Range<u64>,
    count: u64,
) {
    let fs = test.filesystem();
    let root_store = fs.root_store();
    let device = fs.device();
    // Manually insert the record into the allocator's LSM tree directly, since the allocator
    // code checks range validity.
    let mut transaction = fs
        .root_store()
        .new_transaction(lock_keys![], Options::default())
        .await
        .expect("new_transaction failed");
    let layer_handle =
        ObjectStore::create_object(&root_store, &mut transaction, HandleOptions::default(), None)
            .await
            .expect("create_object failed");
    transaction.commit().await.expect("commit failed");

    {
        let mut writer =
            PersistentLayerWriter::<_, AllocatorKey, AllocatorValue>::new_with_version(
                Writer::new(&layer_handle).await,
                None,
                fs.block_size(),
                OLD_KEY_SERIALIZATION_VERSION,
            )
            .await
            .expect("writer new");
        let item = Item::new(
            AllocatorKey { device_range: device_range.into() },
            AllocatorValue::Abs { count, owner_object_id: 9 },
        );
        writer.write(item.as_item_ref()).await.expect("write failed");
        writer.complete().await.expect("flush failed");
    }
    let mut allocator_info = fs.allocator().info();
    allocator_info.layers.push(layer_handle.object_id());
    let mut allocator_info_vec = vec![];
    allocator_info.serialize_with_version(&mut allocator_info_vec).expect("serialize failed");
    let mut buf = device.allocate_buffer(allocator_info_vec.len()).await;
    buf.copy_from_slice(&allocator_info_vec[..]);

    let handle =
        ObjectStore::open_object(&root_store, fs.allocator().object_id(), HandleOptions::default())
            .await
            .expect("open allocator handle failed");
    let mut transaction = handle.new_transaction().await.expect("new_transaction failed");
    handle.txn_write(&mut transaction, 0, buf.as_ref()).await.expect("txn_write failed");
    transaction.commit().await.expect("commit failed");
}

#[fuchsia::test]
async fn test_malformed_allocation() {
    let mut test = FsckTest::new().await;
    let end =
        test.filesystem().block_size().align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
    inject_allocator_item(&mut test, end..end, 2).await;

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { halt_on_error: true, ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::MalformedAllocation(..))]);
}

#[fuchsia::test]
async fn test_allocation_exceeds_device_size() {
    let mut test = FsckTest::new().await;
    let bs = test.filesystem().block_size();
    let end = bs.align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
    // Block-aligned with start < end; the only defect is end > device_size.
    inject_allocator_item(&mut test, end..end + bs, 1).await;

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { halt_on_error: true, ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::MalformedAllocation(..))]);
}

#[fuchsia::test]
async fn test_inverted_and_oob_allocation_without_halt_on_error() {
    let make_ranges: [fn(u64, BlockSize) -> std::ops::Range<u64>; 3] = [
        |end, bs| end..end - bs.get(),
        // Aligned to MIN_BLOCK_SIZE so Extent deserialization succeeds, but misaligned to the
        // filesystem block size so both MisalignedAllocation and MalformedAllocation fire.
        |end, bs| end + MIN_BLOCK_SIZE.get()..end - bs.get() + MIN_BLOCK_SIZE.get(),
        |end, bs| end + bs.get()..end + 2 * bs.get(),
    ];
    for make_range in make_ranges {
        let mut test = FsckTest::new().await;
        let bs = test.filesystem().block_size();
        let end = bs.align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
        let range = make_range(end, bs);
        let misaligned = !bs.is_aligned(&range);
        inject_allocator_item(&mut test, range, 1).await;

        test.remount().await.expect("Remount failed");
        test.run(TestOptions { halt_on_error: false, ..Default::default() })
            .await
            .expect_err("Fsck should fail");
        assert!(
            test.errors()
                .iter()
                .any(|e| matches!(e, FsckIssue::Error(FsckError::MalformedAllocation(..)))),
            "expected MalformedAllocation, got {:?}",
            test.errors()
        );
        if misaligned {
            assert!(
                test.errors()
                    .iter()
                    .any(|e| matches!(e, FsckIssue::Error(FsckError::MisalignedAllocation(..)))),
                "expected MisalignedAllocation, got {:?}",
                test.errors()
            );
        }
    }
}

#[fuchsia::test]
async fn test_misaligned_extent_in_child_store() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::extent(
                    555,
                    AttributeId::TEST_ID,
                    MIN_BLOCK_SIZE.get()..fs.block_size().get(),
                ),
                ObjectValue::Extent(ExtentValue::new_raw(1, VOLUME_DATA_KEY_ID)),
            ),
        );
        transaction.commit().await.expect("commit failed");
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions {
        halt_on_error: true,
        volume_store_id: Some(store_id),
        ..Default::default()
    })
    .await
    .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::MisalignedExtent(..))]);
}

#[fuchsia::test]
async fn test_malformed_extent_in_child_store() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::extent(555, AttributeId::TEST_ID, fs.block_size().get()..0),
                ObjectValue::Extent(ExtentValue::new_raw(1, VOLUME_DATA_KEY_ID)),
            ),
        );
        transaction.commit().await.expect("commit failed");
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions {
        halt_on_error: true,
        volume_store_id: Some(store_id),
        ..Default::default()
    })
    .await
    .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::MalformedExtent(..))]);
}

#[fuchsia::test]
async fn test_extent_exceeds_device_size_in_child_store() {
    for overflow in [false, true] {
        let mut test = FsckTest::new().await;

        let store_id = {
            let fs = test.filesystem();
            let bs = fs.block_size();
            let root_volume = root_volume(fs.clone()).await.unwrap();
            let store = root_volume
                .new_volume(
                    "vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(test.get_crypt()),
                            ..StoreOptions::default()
                        },
                        ..NewChildStoreOptions::default()
                    },
                )
                .await
                .unwrap();

            let root_dir = Directory::open(&store, store.root_directory_object_id())
                .await
                .expect("open root dir");
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_dir
                .create_child_file(&mut transaction, "file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            let mut buf = handle.allocate_buffer(bs.get() as usize).await;
            buf.fill(0xab);
            handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

            let device_offset = if overflow {
                bs.align_down(u64::MAX)
            } else {
                bs.align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT)
            };
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::extent(handle.object_id(), AttributeId::DATA, 0..bs.get()),
                    ObjectValue::Extent(ExtentValue::new_raw(device_offset, VOLUME_DATA_KEY_ID)),
                ),
            );
            transaction.commit().await.expect("commit failed");
            store.store_object_id()
        };

        test.remount().await.expect("Remount failed");
        test.run(TestOptions {
            halt_on_error: true,
            volume_store_id: Some(store_id),
            ..Default::default()
        })
        .await
        .expect_err("Fsck should fail");
        assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::MalformedExtent(..))]);
    }
}

#[fuchsia::test]
async fn test_allocation_mismatch() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let allocator = fs.allocator();
        let range = {
            let layer_set = allocator.tree().layer_set();
            let mut merger = layer_set.merger();
            let iter = allocator
                .filter(merger.query(Query::FullScan).await.expect("seek failed"), false)
                .await
                .expect("iter failed");
            let ItemRef { key: AllocatorKey { device_range }, .. } =
                iter.get().expect("missing item");
            device_range.clone()
        };
        // Replace owner_object_id with a different owner and bump count to something impossible.
        allocator.tree().replace_or_insert(Item::new(
            AllocatorKey { device_range: range.clone() },
            AllocatorValue::Abs { count: 2, owner_object_id: 10 },
        ));
        allocator.flush().await.expect("flush failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::AllocationForNonexistentOwner(..)),
            FsckIssue::Error(FsckError::MissingAllocation(..)),
            FsckIssue::Error(FsckError::AllocatedBytesMismatch(..)),
        ]
    );
}

#[fuchsia::test]
async fn test_volume_allocation_mismatch() {
    let mut test = FsckTest::new().await;
    let store_id = {
        let fs = test.filesystem();
        let store_id = {
            let root_volume = root_volume(fs.clone()).await.unwrap();
            let volume = root_volume
                .new_volume(
                    "vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(test.get_crypt()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let root_directory = Directory::open(&volume, volume.root_directory_object_id())
                .await
                .expect("open failed");

            let mut transaction = volume
                .new_transaction(
                    lock_keys![LockKey::object(
                        volume.store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_directory
                .create_child_file(&mut transaction, "child_file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            let mut transaction = volume
                .new_transaction(
                    lock_keys![LockKey::object(volume.store_object_id(), handle.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let buf = handle.allocate_buffer(1).await;
            handle
                .txn_write(&mut transaction, 1_048_576, buf.as_ref())
                .await
                .expect("write failed");
            transaction.commit().await.expect("commit failed");
            volume.flush().await.expect("Flush store failed");
            volume.store_object_id()
        };

        // Find and break first allocation record for the child store.
        let allocator = fs.allocator();
        let range = {
            let layer_set = allocator.tree().layer_set();
            let mut merger = layer_set.merger();
            let mut iter = allocator
                .filter(merger.query(Query::FullScan).await.expect("seek failed"), false)
                .await
                .expect("iter failed");
            loop {
                if let ItemRef {
                    key: AllocatorKey { device_range },
                    value: AllocatorValue::Abs { owner_object_id, .. },
                    ..
                } = iter.get().expect("no allocations found")
                {
                    if *owner_object_id == store_id {
                        break device_range.clone();
                    }
                }
                iter.advance().await.expect("advance failed");
            }
        };
        allocator.tree().replace_or_insert(Item::new(
            AllocatorKey { device_range: range },
            AllocatorValue::Abs { count: 2, owner_object_id: 42 },
        ));
        allocator.flush().await.expect("flush failed");
        store_id
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions {
        skip_system_fsck: true,
        volume_store_id: Some(store_id),
        ..Default::default()
    })
    .await
    .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::AllocationForNonexistentOwner(..)),
            FsckIssue::Error(FsckError::MissingAllocation(..)),
            FsckIssue::Error(FsckError::AllocatedBytesMismatch(..)),
        ]
    );
}

#[fuchsia::test]
async fn test_missing_allocation() {
    let test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let allocator = fs.allocator();
        let key = {
            let layer_set = allocator.tree().layer_set();
            let mut merger = layer_set.merger();
            let iter = allocator
                .filter(merger.query(Query::FullScan).await.expect("seek failed"), false)
                .await
                .expect("iter failed");
            let iter = CoalescingIterator::new(iter).await.expect("filter failed");
            let ItemRef { key, .. } = iter.get().expect("missing item");
            // 'key' points at the first allocation record, which will be for the super blocks.
            key.clone()
        };
        let lower_bound = key.lower_bound_for_merge_into();
        allocator.tree().merge_into(Item::new(key, AllocatorValue::None), &lower_bound);
    }
    // We intentionally don't remount here, since the above tree mutation wouldn't persist
    // otherwise.
    // Structuring this test to actually persist a bad allocation layer file is possible but tricky
    // since flushing or committing transactions might itself perform allocations, and it isn't that
    // important.
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::MissingAllocation(..)),
            FsckIssue::Error(FsckError::AllocatedBytesMismatch(..)),
        ]
    );
}

#[fuchsia::test]
async fn test_too_many_object_refs() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();

        let root_store = fs.root_store();
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    root_store.store_object_id(),
                    root_directory.object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let child_file = root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");
        let child_dir = root_directory
            .create_child_dir(&mut transaction, "child_dir")
            .await
            .expect("create_child_directory failed");

        // Add an extra reference to the child file.
        child_dir
            .insert_child(&mut transaction, "test", child_file.object_id(), ObjectDescriptor::File)
            .await
            .expect("insert_child failed");
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::RefCountMismatch(..)),]);
}

#[fuchsia::test]
async fn test_too_few_object_refs() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let root_store = fs.root_store();

        // Create an object but no directory entry referencing that object, so it will end up with a
        // reference count of one, but zero references.
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        ObjectStore::create_object(&root_store, &mut transaction, HandleOptions::default(), None)
            .await
            .expect("create_object failed");
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Warning(FsckWarning::OrphanedObject(..))]);
}

#[fuchsia::test]
async fn test_missing_object_tree_layer_file() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let volume = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let mut transaction = volume
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        ObjectStore::create_object(&volume, &mut transaction, HandleOptions::default(), None)
            .await
            .expect("create_object failed");
        transaction.commit().await.expect("commit failed");
        volume.flush().await.expect("Flush store failed");
        let id = {
            let layers = volume.tree().immutable_layer_set();
            assert!(!layers.layers.is_empty());
            layers.layers[0].handle().unwrap().object_id()
        };
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        fs.root_store().add_to_graveyard(&mut transaction, id);
        transaction.commit().await.expect("commit failed");
        fs.root_store()
            .tombstone_object(id, transaction::Options::default(), None)
            .await
            .expect("tombstone failed");
    }

    test.remount().await.expect_err("Remount succeeded");
}

#[fuchsia::test]
async fn test_missing_object_store_handle() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store_id = {
            let volume = root_volume
                .new_volume(
                    "vol",
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(test.get_crypt()),
                            ..StoreOptions::default()
                        },
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            volume.store_object_id()
        };
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        fs.root_store().add_to_graveyard(&mut transaction, store_id);
        transaction.commit().await.unwrap();

        fs.root_store()
            .tombstone_object(store_id, transaction::Options::default(), None)
            .await
            .expect("tombstone failed");
    }

    test.remount().await.expect_err("Remount succeeded");
}

#[fuchsia::test]
async fn test_misordered_layer_file() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![
                Item::new(
                    ObjectKey::extent(
                        5,
                        AttributeId::TEST_ID,
                        MIN_BLOCK_SIZE.get()..2 * MIN_BLOCK_SIZE,
                    ),
                    ObjectValue::deleted_extent(),
                ),
                Item::new(
                    ObjectKey::extent(5, AttributeId::TEST_ID, 0..MIN_BLOCK_SIZE.get()),
                    ObjectValue::deleted_extent(),
                ),
            ],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Fatal(FsckFatal::MisOrderedLayerFile(..))]);
}

#[fuchsia::test]
async fn test_overlapping_keys_in_layer_file() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![
                Item::new(
                    ObjectKey::extent(1, AttributeId::TEST_ID, 0..2 * MIN_BLOCK_SIZE),
                    ObjectValue::deleted_extent(),
                ),
                Item::new(
                    ObjectKey::extent(
                        1,
                        AttributeId::TEST_ID,
                        MIN_BLOCK_SIZE.get()..3 * MIN_BLOCK_SIZE,
                    ),
                    ObjectValue::deleted_extent(),
                ),
                Item::new(
                    ObjectKey::extent(
                        1,
                        AttributeId::TEST_ID,
                        2 * MIN_BLOCK_SIZE..4 * MIN_BLOCK_SIZE,
                    ),
                    ObjectValue::deleted_extent(),
                ),
            ],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Fatal(FsckFatal::OverlappingKeysInLayerFile(..))]
    );
}

#[fuchsia::test]
async fn test_overlapping_keys_in_root_store_layer_file() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        install_items_in_store(
            &fs,
            &fs.root_store(),
            vec![
                Item::new(
                    ObjectKey::extent(1, AttributeId::TEST_ID, 0..2 * MIN_BLOCK_SIZE),
                    ObjectValue::deleted_extent(),
                ),
                Item::new(
                    ObjectKey::extent(
                        1,
                        AttributeId::TEST_ID,
                        MIN_BLOCK_SIZE.get()..3 * MIN_BLOCK_SIZE,
                    ),
                    ObjectValue::deleted_extent(),
                ),
                Item::new(
                    ObjectKey::extent(
                        1,
                        AttributeId::TEST_ID,
                        2 * MIN_BLOCK_SIZE..4 * MIN_BLOCK_SIZE,
                    ),
                    ObjectValue::deleted_extent(),
                ),
            ],
        )
        .await;
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Fatal(FsckFatal::OverlappingKeysInLayerFile(..))]
    );
}

impl Value for u32 {
    const DELETED_MARKER: Self = 0;
}

#[fuchsia::test]
async fn test_unexpected_record_in_layer_file() {
    let mut test = FsckTest::new().await;
    // This test relies on the value below being something that doesn't deserialize to a valid
    // ObjectValue.
    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(ObjectKey::object(0), 0xffffffffu32)],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Fatal(FsckFatal::MalformedLayerFile(..))]);
}

#[fuchsia::test]
async fn test_mismatched_key_and_value() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(
                ObjectKey::object(10),
                ObjectValue::Attribute { size: 100, has_overwrite_extents: false },
            )],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::MalformedObjectRecord(..)), ..]
    );
}

#[fuchsia::test]
async fn test_link_to_root_directory() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory
            .insert_child(
                &mut transaction,
                "a",
                store.root_directory_object_id(),
                ObjectDescriptor::Directory,
            )
            .await
            .expect("insert_child failed");
        transaction.commit().await.expect("commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::RootObjectHasParent(..)), ..]);
}

#[fuchsia::test]
async fn test_multiple_links_to_directory() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let child_dir = root_directory
            .create_child_dir(&mut transaction, "a")
            .await
            .expect("create_child_dir failed");
        root_directory
            .insert_child(&mut transaction, "b", child_dir.object_id(), ObjectDescriptor::Directory)
            .await
            .expect("insert_child failed");
        transaction.commit().await.expect("commit transaction failed");
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::MultipleLinksToDirectory(..)), ..]
    );
}

#[fuchsia::test]
async fn test_conflicting_link_types() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let child_dir = root_directory
            .create_child_dir(&mut transaction, "a")
            .await
            .expect("create_child_dir failed");
        root_directory
            .insert_child(&mut transaction, "b", child_dir.object_id(), ObjectDescriptor::File)
            .await
            .expect("insert_child failed");
        transaction.commit().await.expect("commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::ConflictingTypeForLink(..)), ..]
    );
}

#[fuchsia::test]
async fn test_volume_in_child_store() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory
            .insert_child(&mut transaction, "a", 10, ObjectDescriptor::Volume)
            .await
            .expect("Create child failed");
        transaction.commit().await.expect("commit transaction failed");
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::VolumeInChildStore(..)), ..]);
}

#[fuchsia::test]
async fn test_children_on_file() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object_id = root_directory
            .create_child_file(&mut transaction, "a'")
            .await
            .expect("Create child failed")
            .object_id();
        transaction.commit().await.expect("commit transaction failed");

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(
                ObjectKey::child(object_id, "foo", DirType::Normal),
                ObjectValue::Child(ChildValue {
                    object_id,
                    object_descriptor: ObjectDescriptor::File,
                }),
            )],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::ObjectHasChildren(..)), ..]);
}

#[fuchsia::test]
async fn test_non_file_marked_as_verified() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![
                Item::new(
                    ObjectKey::object(10),
                    ObjectValue::Object {
                        kind: ObjectKind::Directory { sub_dirs: 0, dir_type: DirType::Normal },
                        attributes: ObjectAttributes { ..Default::default() },
                        legacy_allocated_size: 0,
                    },
                ),
                Item::new(
                    ObjectKey::attribute(10, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::verified_attribute(
                        0,
                        FsverityMetadata::Internal(RootDigest::Sha256([0; 32]), vec![]),
                    ),
                ),
            ],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::NonFileMarkedAsVerified(..)), ..]
    );
}

#[fuchsia::test]
async fn test_verified_file_merkle_attribute_missing() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![
                Item::new(
                    ObjectKey::object(10),
                    ObjectValue::Object {
                        kind: ObjectKind::File { refs: 1 },
                        attributes: ObjectAttributes { ..Default::default() },
                        legacy_allocated_size: 0,
                    },
                ),
                Item::new(
                    ObjectKey::attribute(10, AttributeId::DATA, AttributeKey::Attribute),
                    ObjectValue::verified_attribute(
                        0,
                        FsverityMetadata::Internal(RootDigest::Sha256([0; 32]), vec![]),
                    ),
                ),
            ],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::VerifiedFileDoesNotHaveAMerkleAttribute(..)), ..]
    );
}

#[fuchsia::test]
async fn test_orphaned_extended_attribute_record() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(
                ObjectKey::extended_attribute(10, b"foo".to_vec()),
                ObjectValue::inline_extended_attribute(b"value".to_vec()),
            )],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Warning(FsckWarning::OrphanedExtendedAttributeRecord(..)), ..]
    );
}

#[fuchsia::test]
async fn test_orphaned_large_extended_attribute_record() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(
                ObjectKey::extended_attribute(10, b"foo".to_vec()),
                ObjectValue::extended_attribute(AttributeId::XATTR_RANGE_START),
            )],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Warning(FsckWarning::OrphanedExtendedAttributeRecord(..)), ..]
    );
}

#[fuchsia::test]
async fn test_large_extended_attribute_nonexistent_attribute() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(
                ObjectKey::extended_attribute(store.root_directory_object_id(), b"foo".to_vec()),
                ObjectValue::extended_attribute(AttributeId::XATTR_RANGE_START),
            )],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [.., FsckIssue::Error(FsckError::MissingAttributeForExtendedAttribute(..))]
    );
}

#[fuchsia::test]
async fn test_invalid_extended_attribute_id() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        let invalid_attr_id = AttributeId(1000);
        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![
                Item::new(
                    ObjectKey::attribute(
                        store.root_directory_object_id(),
                        invalid_attr_id,
                        AttributeKey::Attribute,
                    ),
                    ObjectValue::attribute(0, false),
                ),
                Item::new(
                    ObjectKey::extended_attribute(
                        store.root_directory_object_id(),
                        b"foo".to_vec(),
                    ),
                    ObjectValue::extended_attribute(invalid_attr_id),
                ),
            ],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [.., FsckIssue::Error(FsckError::InvalidExtendedAttributeId(..))]
    );
}

#[fuchsia::test]
async fn test_orphaned_extended_attribute() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(
                ObjectKey::attribute(
                    store.root_directory_object_id(),
                    AttributeId::XATTR_RANGE_START,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(100, false),
            )],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Warning(FsckWarning::OrphanedExtendedAttribute(..)), ..]
    );
}

#[fuchsia::test]
async fn test_graveyarded_extended_attribute_is_not_orphaned() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        let mut items = vec![
            Item::new(
                ObjectKey::attribute(
                    store.root_directory_object_id(),
                    AttributeId::XATTR_RANGE_START,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(100, false),
            ),
            Item::new(
                ObjectKey::graveyard_attribute_entry(
                    store.graveyard_directory_object_id(),
                    store.root_directory_object_id(),
                    AttributeId::XATTR_RANGE_START,
                ),
                ObjectValue::Some,
            ),
        ];
        items.sort_by(|a, b| a.key.cmp(&b.key));
        install_items_in_store(&fs, store.as_ref(), items).await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions {
        volume_store_id: Some(store_id),
        halt_on_error: true,
        ..Default::default()
    })
    .await
    .expect("Fsck should succeed for a graveyarded xattr attribute");
    assert!(test.errors().is_empty(), "unexpected fsck issues: {:?}", test.errors());
}

#[fuchsia::test]
async fn test_orphaned_attribute() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(
                ObjectKey::attribute(10, AttributeId::TEST_ID, AttributeKey::Attribute),
                ObjectValue::attribute(100, false),
            )],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Warning(FsckWarning::OrphanedAttribute(..)), ..]
    );
}

#[test_case(
    Item::new(
        ObjectKey::attribute(10, AttributeId::TEST_ID, AttributeKey::Attribute),
        ObjectValue::attribute(100, false),
    );
    "attribute"
)]
#[test_case(
    Item::new(ObjectKey::keys(10), ObjectValue::Keys(EncryptionKeys::default()));
    "keys"
)]
#[test_case(
    Item::new(
        ObjectKey::extended_attribute(10, b"foo".to_vec()),
        ObjectValue::inline_extended_attribute(b"value".to_vec()),
    );
    "inline_extended_attribute"
)]
#[test_case(
    Item::new(
        ObjectKey::extended_attribute(10, b"foo".to_vec()),
        ObjectValue::extended_attribute(AttributeId::XATTR_RANGE_START),
    );
    "large_extended_attribute"
)]
#[fuchsia::test]
async fn test_records_for_tombstoned_object(extra_record: Item<ObjectKey, ObjectValue>) {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(ObjectKey::object(10), ObjectValue::None), extra_record],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::TombstonedObjectHasRecords(sid, 10)), ..] if *sid == store_id
    );
}

#[fuchsia::test]
async fn test_invalid_value_graveyard_attribute_entry() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![
                Item::new(
                    ObjectKey::object(10),
                    ObjectValue::Object {
                        kind: ObjectKind::File { refs: 1 },
                        attributes: ObjectAttributes { ..Default::default() },
                        legacy_allocated_size: 0,
                    },
                ),
                Item::new(
                    ObjectKey::attribute(10, AttributeId::TEST_ID, AttributeKey::Attribute),
                    ObjectValue::attribute(100, false),
                ),
                Item::new(
                    ObjectKey::graveyard_attribute_entry(
                        store.graveyard_directory_object_id(),
                        10,
                        AttributeId::TEST_ID,
                    ),
                    ObjectValue::Trim,
                ),
            ],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::MissingEncryptionKeys(..)),
            FsckIssue::Error(FsckError::TrimValueForGraveyardAttributeEntry(
                ..,
                10,
                AttributeId::TEST_ID,
            )),
            ..
        ]
    );
}

#[fuchsia::test]
async fn test_tombstoned_attribute_does_not_exist() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![
                Item::new(
                    ObjectKey::object(10),
                    ObjectValue::Object {
                        kind: ObjectKind::Directory { sub_dirs: 0, dir_type: DirType::Normal },
                        attributes: ObjectAttributes { ..Default::default() },
                        legacy_allocated_size: 0,
                    },
                ),
                Item::new(
                    ObjectKey::graveyard_attribute_entry(
                        store.graveyard_directory_object_id(),
                        10,
                        AttributeId::TEST_ID,
                    ),
                    ObjectValue::Some,
                ),
            ],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::TombstonedAttributeDoesNotExist(
                ..,
                10,
                AttributeId::TEST_ID
            )),
            ..
        ]
    );
}

#[fuchsia::test]
async fn test_invalid_object_in_store() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        install_items_in_store(
            &fs,
            store.as_ref(),
            vec![Item::new(ObjectKey::object(INVALID_OBJECT_ID), ObjectValue::Some)],
        )
        .await;
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Warning(FsckWarning::InvalidObjectIdInStore(..)), ..]
    );
}

#[fuchsia::test]
async fn test_invalid_child_in_store() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory
            .insert_child(&mut transaction, "a", INVALID_OBJECT_ID, ObjectDescriptor::File)
            .await
            .expect("Insert child failed");
        transaction.commit().await.expect("commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Warning(FsckWarning::InvalidObjectIdInStore(..)), ..]
    );
}

#[fuchsia::test]
async fn test_link_cycle() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let parent = root_directory
            .create_child_dir(&mut transaction, "a")
            .await
            .expect("Create child failed");
        let child =
            parent.create_child_dir(&mut transaction, "b").await.expect("Create child failed");
        child
            .insert_child(&mut transaction, "c", parent.object_id(), ObjectDescriptor::Directory)
            .await
            .expect("Insert child failed");
        transaction.commit().await.expect("commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::MultipleLinksToDirectory(..)),
            FsckIssue::Error(FsckError::LinkCycle(..)),
            ..
        ]
    );
}

#[fuchsia::test]
async fn test_orphaned_link_cycle() {
    // This checks we catch a cycle where two directories refer to each other as children.
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let dir1 = Directory::create(&mut transaction, &store, None).await.expect("create failed");
        let dir2 = Directory::create(&mut transaction, &store, None).await.expect("create failed");

        dir1.insert_child(&mut transaction, "dir2", dir2.object_id(), ObjectDescriptor::Directory)
            .await
            .expect("insert_child failed");
        dir2.insert_child(&mut transaction, "dir1", dir1.object_id(), ObjectDescriptor::Directory)
            .await
            .expect("insert_child failed");

        transaction.commit().await.expect("commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::LinkCycle(..)), ..]);
}

#[fuchsia::test]
async fn test_incorrect_merkle_tree_size_empty_file() {
    let mut test = FsckTest::new().await;
    let proper_size;
    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object = root_directory
            .create_child_file(&mut transaction, "verified file")
            .await
            .expect("Create child failed");
        transaction = transaction
            .commit()
            .await
            .expect("commit transaction failed")
            .continue_transaction()
            .await
            .expect("continue_transaction failed");

        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");
        proper_size = if let ObjectValue::Attribute { size, .. } = store
            .tree()
            .find(&ObjectKey::attribute(
                object.object_id(),
                AttributeId::FSVERITY_MERKLE,
                AttributeKey::Attribute,
            ))
            .await
            .expect("Finding verity attribute")
            .expect("Verity attribute doesn't exist")
            .value
        {
            size
        } else {
            panic!("Invalid type");
        };
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    object.object_id(),
                    AttributeId::FSVERITY_MERKLE,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(0, false),
            ),
        );
        transaction.commit().await.expect("commit transaction failed");
        store.store_object_id()
    };
    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should have failed");
    assert_matches!(
        &test.errors()[..],
        [.., FsckIssue::Error(FsckError::IncorrectMerkleTreeSize(.., expected_size, actual_size))]
            if *actual_size == 0 && expected_size == &proper_size
    );
}

#[fuchsia::test]
async fn test_incorrect_merkle_tree_size_one_data_block() {
    let mut test = FsckTest::new().await;
    let proper_size;
    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object = root_directory
            .create_child_file(&mut transaction, "verified file")
            .await
            .expect("Create child failed");
        transaction = transaction
            .commit()
            .await
            .expect("commit transaction failed")
            .continue_transaction()
            .await
            .expect("continue_transaction failed");

        let mut buf = object.allocate_buffer(fs.block_size().get() as usize).await;
        buf.fill(1);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");
        proper_size = if let ObjectValue::Attribute { size, .. } = store
            .tree()
            .find(&ObjectKey::attribute(
                object.object_id(),
                AttributeId::FSVERITY_MERKLE,
                AttributeKey::Attribute,
            ))
            .await
            .expect("Finding verity attribute")
            .expect("Verity attribute doesn't exist")
            .value
        {
            size
        } else {
            panic!("Invalid type");
        };
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    object.object_id(),
                    AttributeId::FSVERITY_MERKLE,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(2 * <Sha256 as Hasher>::Digest::DIGEST_LEN as u64, false),
            ),
        );
        transaction.commit().await.expect("commit transaction failed");
        store.store_object_id()
    };
    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should have failed");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::IncorrectMerkleTreeSize(.., expected_size, actual_size)), ..]
            if *actual_size == 2 * <Sha256 as Hasher>::Digest::DIGEST_LEN as u64 && expected_size == &proper_size
    );
}

#[fuchsia::test]
async fn test_incorrect_merkle_tree_size_data_unaligned() {
    let mut test = FsckTest::new().await;
    let block_size;
    let proper_size;
    let store_id = {
        let fs = test.filesystem();
        block_size = fs.block_size();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object = root_directory
            .create_child_file(&mut transaction, "verified file")
            .await
            .expect("Create child failed");
        transaction = transaction
            .commit()
            .await
            .expect("commit transaction failed")
            .continue_transaction()
            .await
            .expect("continue_transaction failed");

        let mut buf = object.allocate_buffer((1 + 5 * fs.block_size()) as usize).await;
        buf.fill(1);
        object.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");
        object
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![]),
                ..Default::default()
            })
            .await
            .expect("set verified file metadata failed");
        proper_size = if let ObjectValue::Attribute { size, .. } = store
            .tree()
            .find(&ObjectKey::attribute(
                object.object_id(),
                AttributeId::FSVERITY_MERKLE,
                AttributeKey::Attribute,
            ))
            .await
            .expect("Finding verity attribute")
            .expect("Verity attribute doesn't exist")
            .value
        {
            size
        } else {
            panic!("Invalid type");
        };
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    object.object_id(),
                    AttributeId::FSVERITY_MERKLE,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(block_size + 1, false),
            ),
        );
        transaction.commit().await.expect("commit transaction failed");
        store.store_object_id()
    };
    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should have failed");
    assert_matches!(
        &test.errors()[..],
        [
            FsckIssue::Error(FsckError::IncorrectMerkleTreeSize(
                ..,
                expected_size,
                actual_size,
            )),
            ..
        ] if *actual_size == block_size + 1 && expected_size == &proper_size
    );
}

#[fuchsia::test]
async fn test_file_length_mismatch() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let device = fs.device();
        let store = fs.root_store();

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let handle =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create object failed");
        transaction.commit().await.expect("commit transaction failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let buf = device.allocate_buffer(1).await;
        handle.txn_write(&mut transaction, 1_048_576, buf.as_ref()).await.expect("write failed");
        transaction.commit().await.expect("commit transaction failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    handle.object_id(),
                    handle.attribute_id(),
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(123, false),
            ),
        );
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::object(handle.object_id()),
                ObjectValue::Object {
                    kind: ObjectKind::File { refs: 1 },
                    attributes: ObjectAttributes {
                        creation_time: Timestamp::now(),
                        modification_time: Timestamp::now(),
                        ..Default::default()
                    },
                    legacy_allocated_size: 0,
                },
            ),
        );
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::allocated_size(handle.object_id()),
                ObjectValue::AllocatedSize(123),
            ),
        );
        transaction.commit().await.expect("commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::ExtentExceedsLength(..)),
            FsckIssue::Error(FsckError::AllocatedSizeMismatch(..)),
            ..
        ]
    );
}

#[fuchsia::test]
async fn test_spurious_extents() {
    let mut test = FsckTest::new().await;
    const SPURIOUS_OFFSET: u64 = 100 << 20;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::extent(555, AttributeId::TEST_ID, 0..4096),
                ObjectValue::Extent(ExtentValue::new_raw(SPURIOUS_OFFSET, VOLUME_DATA_KEY_ID)),
            ),
        );
        transaction.add(
            store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::extent(store.root_directory_object_id(), AttributeId::TEST_ID, 0..4096),
                ObjectValue::Extent(ExtentValue::new_raw(SPURIOUS_OFFSET, VOLUME_DATA_KEY_ID)),
            ),
        );
        transaction.commit().await.expect("commit failed");
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    let mut found = 0;
    for e in test.errors() {
        match e {
            FsckIssue::Warning(FsckWarning::ExtentForMissingAttribute(..)) => found |= 1,
            FsckIssue::Warning(FsckWarning::ExtentForNonexistentObject(..)) => found |= 2,
            _ => {}
        }
    }
    assert_eq!(found, 3, "Missing expected errors: {:?}", test.errors());
}

#[fuchsia::test]
async fn test_missing_encryption_key() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");
        let buf = handle.allocate_buffer(1).await;
        handle.txn_write(&mut transaction, 1_048_576, buf.as_ref()).await.expect("write failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| {
                matches!(
                    m.mutation,
                    Mutation::ObjectStore(ObjectStoreMutation {
                        item: Item {
                            key: ObjectKey {
                                data: ObjectKeyData::Attribute(_, AttributeKey::Extent(_)),
                                ..
                            },
                            ..
                        },
                        ..
                    })
                )
            })
            .expect("find failed");

        let mut mutation = txn_mutation.mutation.clone();

        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());

        if let Mutation::ObjectStore(ObjectStoreMutation {
            item: Item { value: ObjectValue::Extent(ExtentValue::Some { key_id, .. }), .. },
            ..
        }) = &mut mutation
        {
            *key_id += 1;
        } else {
            unreachable!();
        }

        transaction.add(store_id, mutation);

        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(&test.errors()[..], [ FsckIssue::Error(FsckError::MissingKey(sid, oid, 1)) ] if *sid == store_id && *oid == object_id);
}

#[fuchsia::test]
async fn test_orphaned_keys() {
    let mut test = FsckTest::new().await;

    let store_id;
    {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        store_id = root_store.store_object_id();

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![LockKey::object(store_id, 1000)], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::insert_object(
                ObjectKey::keys(1000),
                ObjectValue::Keys(EncryptionKeys::default()),
            ),
        );
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(
        &test.errors()[..],
        [
            FsckIssue::Warning(FsckWarning::OrphanedKeys(sid, 1000)),
            FsckIssue::Error(FsckError::BadLastObjectId(_, _))
        ] if *sid == store_id
    );
}

#[fuchsia::test]
async fn test_missing_encryption_keys() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| {
                matches!(
                    m.mutation,
                    Mutation::ObjectStore(ObjectStoreMutation {
                        item: Item { key: ObjectKey { data: ObjectKeyData::Keys, .. }, .. },
                        ..
                    })
                )
            })
            .expect("find failed");

        let mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation);

        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(&test.errors()[..], [ FsckIssue::Error(FsckError::MissingEncryptionKeys(sid, oid)) ] if *sid == store_id && *oid == object_id);
}

#[fuchsia::test]
async fn test_encrypted_symlink_has_missing_keys() {
    let mut test = FsckTest::new().await;

    let (store_id, symlink_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).expect("add_wrapping_key failed");
        handle
            .update_attributes(
                transaction,
                Some(&fio::MutableNodeAttributes {
                    encryption_policy: Some(fio::FscryptPolicy {
                        key_identifier: Some(WRAPPING_KEY_ID),
                        flags: Some(crate::object_store::LEGACY_FSCRYPT_FLAGS),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                0,
                None,
            )
            .await
            .expect("update attributes failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let symlink_id = handle
            .create_symlink(&mut transaction, b"target", "child_symlink")
            .await
            .expect("create_symlink failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| match m.mutation {
                Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        Item { key: ObjectKey { object_id, data: ObjectKeyData::Keys { .. } }, .. },
                    ..
                }) if object_id == symlink_id => true,
                _ => false,
            })
            .expect("find failed");

        let mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());
        transaction.commit().await.expect("commit failed");

        (store_id, symlink_id)
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(&test.errors()[..], [ FsckIssue::Error(FsckError::MissingKey(sid, oid, 1)) ]
        if *sid == store_id && *oid == symlink_id);
}

#[fuchsia::test]
async fn test_encrypted_directory_has_unencrypted_child() {
    let mut test = FsckTest::new().await;

    let (store_id, parent_oid, child_oid) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).expect("add_wrapping_key failed");
        handle
            .update_attributes(
                transaction,
                Some(&fio::MutableNodeAttributes {
                    encryption_policy: Some(fio::FscryptPolicy {
                        key_identifier: Some(WRAPPING_KEY_ID),
                        flags: Some(crate::object_store::LEGACY_FSCRYPT_FLAGS),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                0,
                None,
            )
            .await
            .expect("update attributes failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let subdir = handle
            .create_child_dir(&mut transaction, "subdir")
            .await
            .expect("create_child_file failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| {
                match m.mutation {
                    Mutation::ObjectStore(ObjectStoreMutation {
                        item: Item {
                            key: ObjectKey {
                                object_id,
                                data: ObjectKeyData::EncryptedChild { .. },
                            },
                            ..
                        },
                        ..
                    }) if object_id == handle.object_id() => true,
                    _ => false
                }
            })
            .expect("find failed");

        let mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());

        if let Mutation::ObjectStore(ObjectStoreMutation {
            item: Item { value, key: ObjectKey { object_id, .. }, .. },
            ..
        }) = &mutation
        {
            let mutation = Mutation::replace_or_insert_object(
                ObjectKey::child(*object_id, "subdir", DirType::Normal),
                value.clone(),
            );
            transaction.add(store_id, mutation);
            transaction.commit().await.expect("commit failed");
        } else {
            unreachable!();
        }

        (store_id, handle.object_id(), subdir.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    let expected = [FsckIssue::Error(FsckError::EncryptedDirectoryHasUnencryptedChild(
        store_id, parent_oid, child_oid,
    ))];
    assert_eq!(&test.errors()[..], &expected);
}

#[fuchsia::test]
async fn test_encrypted_directory_has_legacy_casefold_child() {
    let mut test = FsckTest::new().await;
    assert!(test.filesystem.is_some());

    let (store_id, parent_oid, child_oid) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        // Set up the wrapping key up front.
        crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).expect("add_wrapping_key failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Make the directory encrypted.
        let transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle
            .update_attributes(
                transaction,
                Some(&fio::MutableNodeAttributes {
                    encryption_policy: Some(fio::FscryptPolicy {
                        key_identifier: Some(WRAPPING_KEY_ID),
                        flags: Some(crate::object_store::LEGACY_FSCRYPT_FLAGS),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                0,
                None,
            )
            .await
            .expect("update attributes failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let subdir = Directory::create_with_options(&mut transaction, &store, DirType::Normal)
            .await
            .expect("create_directory");

        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::child(handle.object_id(), "subdir", DirType::LegacyCasefold),
                ObjectValue::child(subdir.object_id(), ObjectDescriptor::Directory),
            ),
        );
        transaction.commit().await.expect("commit failed");

        (store.store_object_id(), handle.object_id(), subdir.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    // Check that the expected error is present. We use `any` to ignore other incidental
    // errors (like `SubDirCountMismatch`) triggered by manual corruption.
    // The `if` clause is a match guard. `sid`, `pid`, and `cid` are bound as references
    // because `e` is a reference, so we dereference them to compare with values.
    assert!(test.errors().iter().any(|e| matches!(
        e,
        FsckIssue::Error(FsckError::EncryptedDirectoryHasUnencryptedChild(
            sid, pid, cid
        )) if *sid == store_id && *pid == parent_oid && *cid == child_oid
    )));
}

#[fuchsia::test]
async fn test_unencrypted_directory_has_encrypted_child() {
    let mut test = FsckTest::new().await;

    let (store_id, parent_oid, child_oid) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let subdir = handle
            .create_child_dir(&mut transaction, "subdir")
            .await
            .expect("create_child_file failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| match m.mutation {
                Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        Item {
                            key: ObjectKey { object_id, data: ObjectKeyData::Child { .. } },
                            value: ObjectValue::Child(..),
                            ..
                        },
                    ..
                }) if object_id == handle.object_id() => true,
                _ => false,
            })
            .expect("find failed");

        let mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());

        if let Mutation::ObjectStore(ObjectStoreMutation {
            item: Item { value, key: ObjectKey { object_id, .. }, .. },
            ..
        }) = &mutation
        {
            let mutation = Mutation::replace_or_insert_object(
                ObjectKey::encrypted_child(*object_id, [1, 2, 3].to_vec(), Some(0)),
                value.clone(),
            );
            transaction.add(store_id, mutation);
            transaction.commit().await.expect("commit failed");
        } else {
            unreachable!();
        }

        (store_id, handle.object_id(), subdir.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(
        &test.errors()[..],
        [
            FsckIssue::Error(FsckError::UnencryptedDirectoryHasEncryptedChild(
                sid1,
                oid1,
                oid_child1
            )),
            ..
        ] if *sid1 == store_id && *oid1 == parent_oid && *oid_child1 == child_oid
    );
}

#[fuchsia::test]
async fn test_parent_and_child_encrypted_with_different_wrapping_keys() {
    const CHILD_WRAPPING_KEY_ID: WrappingKeyId = u128::to_le_bytes(3);
    let mut test = FsckTest::new().await;

    let (store_id, parent_oid, child_oid) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).expect("add_wrapping_key failed");
        handle
            .update_attributes(
                transaction,
                Some(&fio::MutableNodeAttributes {
                    encryption_policy: Some(fio::FscryptPolicy {
                        key_identifier: Some(WRAPPING_KEY_ID),
                        flags: Some(crate::object_store::LEGACY_FSCRYPT_FLAGS),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                0,
                None,
            )
            .await
            .expect("update attributes failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let subdir = handle
            .create_child_dir(&mut transaction, "subdir")
            .await
            .expect("create_child_file failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| match m.mutation {
                Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        Item {
                            key: ObjectKey { object_id, data: ObjectKeyData::Object },
                            value:
                                ObjectValue::Object {
                                    kind: ObjectKind::Directory { dir_type, .. }, ..
                                },
                            ..
                        },
                    ..
                }) if object_id == subdir.object_id() && dir_type.is_encrypted() => true,
                _ => false,
            })
            .expect("find failed");

        let mut mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());

        if let Mutation::ObjectStore(ObjectStoreMutation {
            item:
                Item {
                    value: ObjectValue::Object { kind: ObjectKind::Directory { dir_type, .. }, .. },
                    ..
                },
            ..
        }) = &mut mutation
        {
            *dir_type = DirType::Encrypted(CHILD_WRAPPING_KEY_ID.into());
        } else {
            unreachable!();
        }
        transaction.add(store_id, mutation);

        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id(), subdir.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::ChildEncryptedWithDifferentWrappingKeyThanParent(
            sid, oid, oid_child, parent_id, child_id
        ))]
        if *sid == store_id
            && *oid == parent_oid
            && *oid_child == child_oid
            && *parent_id == WRAPPING_KEY_ID
            && *child_id == CHILD_WRAPPING_KEY_ID
    );
}

#[fuchsia::test]
async fn test_encrypted_directory_no_wrapping_key() {
    let mut test = FsckTest::new().await;

    let (store_id, child_oid) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).expect("add_wrapping_key failed");
        handle
            .update_attributes(
                transaction,
                Some(&fio::MutableNodeAttributes {
                    encryption_policy: Some(fio::FscryptPolicy {
                        key_identifier: Some(WRAPPING_KEY_ID),
                        flags: Some(crate::object_store::LEGACY_FSCRYPT_FLAGS),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                0,
                None,
            )
            .await
            .expect("update attributes failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let subdir = handle
            .create_child_dir(&mut transaction, "subdir")
            .await
            .expect("create_child_file failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| match m.mutation {
                Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        Item {
                            key: ObjectKey { object_id, data: ObjectKeyData::Object },
                            value:
                                ObjectValue::Object {
                                    kind: ObjectKind::Directory { dir_type, .. }, ..
                                },
                            ..
                        },
                    ..
                }) if object_id == subdir.object_id() && dir_type.is_encrypted() => true,
                _ => false,
            })
            .expect("find failed");

        let mut mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());

        if let Mutation::ObjectStore(ObjectStoreMutation {
            item:
                Item {
                    value: ObjectValue::Object { kind: ObjectKind::Directory { dir_type, .. }, .. },
                    ..
                },
            ..
        }) = &mut mutation
        {
            *dir_type = DirType::Normal;
        } else {
            unreachable!();
        }
        transaction.add(store_id, mutation);

        transaction.commit().await.expect("commit failed");

        (store_id, subdir.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(&test.errors()[..], [FsckIssue::Error(FsckError::EncryptedChildDirectoryNoWrappingKey(sid, oid)) ]
    if *sid == store_id && *oid == child_oid);
}

#[fuchsia::test]
async fn test_directory_missing_encryption_key_for_large_extended_attribute() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    handle.object_id(),
                    AttributeId::XATTR_RANGE_START,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(300, false),
            ),
        );
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(handle.object_id(), b"foo".to_vec()),
                ObjectValue::extended_attribute(AttributeId::XATTR_RANGE_START),
            ),
        );
        transaction.commit().await.expect("commit failed");
        (store.store_object_id(), handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(&test.errors()[..], [ FsckIssue::Error(FsckError::MissingKey(sid, oid, 0)) ] if *sid == store_id && *oid == object_id);
}

#[fuchsia::test]
async fn test_directory_missing_encryption_key_for_fscrypt() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = test.get_crypt();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).expect("add_wrapping_key failed");
        handle
            .set_wrapping_key(&mut transaction, WRAPPING_KEY_ID)
            .await
            .expect("failed to set wrapping key");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| match &m.mutation {
                Mutation::ObjectStore(ObjectStoreMutation {
                    item:
                        Item {
                            key: ObjectKey { data: ObjectKeyData::Keys, .. },
                            value: ObjectValue::Keys(keys),
                            ..
                        },
                    ..
                }) => {
                    assert!(keys.get(1).is_some());
                    true
                }
                _ => false,
            })
            .expect("find failed");

        let mut mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());

        if let Mutation::ObjectStore(ObjectStoreMutation {
            item: Item { value: ObjectValue::Keys(keys), .. },
            ..
        }) = &mut mutation
        {
            // Move the key from index 1 (FSCRYPT_KEY_ID) to index 0 (VOLUME_DATA_KEY_ID).
            let key = keys.remove(1).unwrap();
            keys.insert(0, key);
        } else {
            unreachable!();
        }

        transaction.add(store_id, mutation);

        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(&test.errors()[..], [ FsckIssue::Error(FsckError::MissingKey(sid, oid, 1)) ] if *sid == store_id && *oid == object_id);
}

#[fuchsia::test]
async fn test_duplicate_key() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id, key_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");

        let txn_mutation = transaction
            .mutations()
            .iter()
            .find(|m| {
                matches!(
                    m.mutation,
                    Mutation::ObjectStore(ObjectStoreMutation {
                        item: Item { key: ObjectKey { data: ObjectKeyData::Keys, .. }, .. },
                        ..
                    })
                )
            })
            .expect("find failed");

        let mut mutation = txn_mutation.mutation.clone();
        let store_id = store.store_object_id();
        transaction.remove(store_id, mutation.clone());

        let key_id;
        if let Mutation::ObjectStore(ObjectStoreMutation {
            item: Item { value: ObjectValue::Keys(keys), .. },
            ..
        }) = &mut mutation
        {
            let (id, key) = keys.first().unwrap().clone();
            key_id = id;
            keys.insert(id, key);
        } else {
            unreachable!();
        }

        transaction.add(store_id, mutation);

        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id(), key_id)
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert_matches!(&test.errors()[..], [ FsckIssue::Error(FsckError::DuplicateKey(sid, oid, kid)) ] if *sid == store_id && *oid == object_id && *kid == key_id);
}

#[fuchsia::test]
async fn test_project_accounting() {
    let mut test = FsckTest::new().await;

    let store_id;
    {
        let fs = test.filesystem();
        let store = fs.root_store();
        store_id = store.store_object_id();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        // Project 3 in use on file, no info on it.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let object_id = root_directory
            .create_child_file(&mut transaction, "a")
            .await
            .expect("Create child failed")
            .object_id();
        let mut mutation = transaction
            .get_object_mutation(store_id, ObjectKey::object(object_id))
            .unwrap()
            .clone();
        if let ObjectValue::Object { attributes: ObjectAttributes { project_id, .. }, .. } =
            &mut mutation.item.value
        {
            *project_id = ProjectId::new(3);
        } else {
            panic!("Unexpected object type");
        }
        transaction.add(store_id, Mutation::ObjectStore(mutation));
        transaction.commit().await.expect("commit failed");

        // Project 4 with mismatched actual and usage.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(store_id, root_directory.object_id()),
                    LockKey::ProjectId {
                        store_object_id: store_id,
                        project_id: ProjectId::new(4).unwrap()
                    },
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_directory.object_id(), ProjectId::new(4).unwrap()),
            BytesAndNodes { bytes: 0, nodes: 2 },
        );
        transaction.add(
            store_id,
            Mutation::insert_object(
                ObjectKey::project_limit(root_directory.object_id(), ProjectId::new(4).unwrap()),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 0, nodes: 0 }),
            ),
        );
        let object_id = root_directory
            .create_child_file(&mut transaction, "b")
            .await
            .expect("Create child failed")
            .object_id();
        let mut mutation = transaction
            .get_object_mutation(store_id, ObjectKey::object(object_id))
            .unwrap()
            .clone();
        if let ObjectValue::Object { attributes: ObjectAttributes { project_id, .. }, .. } =
            &mut mutation.item.value
        {
            *project_id = ProjectId::new(4);
        } else {
            panic!("Unexpected object type");
        }
        transaction.add(store_id, Mutation::ObjectStore(mutation));
        transaction.commit().await.expect("commit failed");

        // Project 5 just fine.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(store_id, root_directory.object_id()),
                    LockKey::ProjectId {
                        store_object_id: store_id,
                        project_id: ProjectId::new(5).unwrap()
                    },
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_directory.object_id(), ProjectId::new(5).unwrap()),
            BytesAndNodes { bytes: 0, nodes: 1 },
        );
        transaction.add(
            store_id,
            Mutation::insert_object(
                ObjectKey::project_limit(root_directory.object_id(), ProjectId::new(5).unwrap()),
                ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 0, nodes: 0 }),
            ),
        );
        let object_id = root_directory
            .create_child_file(&mut transaction, "c")
            .await
            .expect("Create child failed")
            .object_id();
        let mut mutation = transaction
            .get_object_mutation(store_id, ObjectKey::object(object_id))
            .unwrap()
            .clone();
        if let ObjectValue::Object { attributes: ObjectAttributes { project_id, .. }, .. } =
            &mut mutation.item.value
        {
            *project_id = ProjectId::new(5);
        } else {
            panic!("Unexpected object type");
        }
        transaction.add(store_id, Mutation::ObjectStore(mutation));
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert!(test.errors().contains(&FsckIssue::Warning(FsckWarning::ProjectUsageInconsistent(
        store_id,
        ProjectId::new(3).unwrap(),
        (0, 0),
        (0, 1)
    ))));
    assert!(test.errors().contains(&FsckIssue::Warning(FsckWarning::ProjectUsageInconsistent(
        store_id,
        ProjectId::new(4).unwrap(),
        (0, 2),
        (0, 1)
    ))));
    assert_eq!(test.errors().len(), 2);
}

#[fuchsia::test]
async fn test_project_directory_with_large_extended_attribute() {
    let mut test = FsckTest::new().await;
    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        // Case 1: set project ID, then set a large extended attribute.
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir1 = root_directory
            .create_child_dir(&mut transaction, "dir1")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");

        let project_id1 = ProjectId::new(10).unwrap();
        store
            .set_project_for_node(dir1.object_id(), project_id1)
            .await
            .expect("set_project_for_node failed");

        dir1.set_extended_attribute(
            b"user.large_xattr1".to_vec(),
            vec![0xab; 500],
            SetExtendedAttributeMode::Set,
        )
        .await
        .expect("set_extended_attribute failed");

        // Case 2: set a large extended attribute, then set project ID.
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir2 = root_directory
            .create_child_dir(&mut transaction, "dir2")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");

        dir2.set_extended_attribute(
            b"user.large_xattr2".to_vec(),
            vec![0xcd; 500],
            SetExtendedAttributeMode::Set,
        )
        .await
        .expect("set_extended_attribute failed");

        let project_id2 = ProjectId::new(20).unwrap();
        store
            .set_project_for_node(dir2.object_id(), project_id2)
            .await
            .expect("set_project_for_node failed");

        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect("Fsck should succeed with zero warnings");
    assert!(test.errors().is_empty());
}

#[fuchsia::test]
async fn test_project_negative_usage_with_no_nodes() {
    let mut test = FsckTest::new().await;
    let (store_id, project_id) = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let project_id = ProjectId::new(42).unwrap();

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(store_id, root_directory.object_id()),
                    LockKey::ProjectId { store_object_id: store_id, project_id },
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_directory.object_id(), project_id),
            BytesAndNodes { bytes: -100, nodes: -1 },
        );
        transaction.commit().await.expect("commit failed");
        (store_id, project_id)
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail on negative usage warning");

    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Warning(FsckWarning::ProjectUsageInconsistent(
            sid,
            pid,
            (-100, -1),
            (0, 0)
        ))] if *sid == store_id && *pid == project_id
    );
}

#[fuchsia::test]
async fn test_project_non_root_usage_metadata() {
    let mut test = FsckTest::new().await;
    let (store_id, project_id, non_root_object_id) = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let project_id = ProjectId::new(7).unwrap();

        // Create a valid child file with project_id and valid root project usage.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(store_id, root_directory.object_id()),
                    LockKey::ProjectId { store_object_id: store_id, project_id },
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let file = root_directory
            .create_child_file(&mut transaction, "file")
            .await
            .expect("create_child_file failed");
        let mut mutation = transaction
            .get_object_mutation(store_id, ObjectKey::object(file.object_id()))
            .unwrap()
            .clone();
        if let ObjectValue::Object {
            attributes: ObjectAttributes { project_id: child_pid, .. },
            ..
        } = &mut mutation.item.value
        {
            *child_pid = Some(project_id);
        } else {
            panic!("Unexpected object type");
        }
        transaction.add(store_id, Mutation::ObjectStore(mutation));
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_directory.object_id(), project_id),
            BytesAndNodes { bytes: 0, nodes: 1 },
        );

        // Also add a rogue non-root ProjectProperty::Usage record under file.object_id().
        let non_root_object_id = file.object_id();
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(non_root_object_id, project_id),
            BytesAndNodes { bytes: 9999, nodes: 99 },
        );
        transaction.commit().await.expect("commit failed");
        (store_id, project_id, non_root_object_id)
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail on NonRootProjectIdMetadata error");

    // Only NonRootProjectIdMetadata should be emitted; root's project_usage must not be clobbered
    // (that would have produced a bogus ProjectUsageInconsistent warning).
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::NonRootProjectIdMetadata(sid, oid, pid))]
            if *sid == store_id && *oid == non_root_object_id && *pid == project_id
    );
}

#[fuchsia::test]
async fn test_project_usage_overflow() {
    let mut test = FsckTest::new().await;
    let large_size = (i64::MAX as u64) - 10;
    let tipping_size = 100;
    let (store_id, project_id, large_object_id, tipping_object_id) = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let project_id = ProjectId::new(8).unwrap();

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(store_id, root_directory.object_id()),
                    LockKey::ProjectId { store_object_id: store_id, project_id },
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let mut object_ids = Vec::new();
        for (name, size) in [("small", 0), ("large", large_size), ("tipping", tipping_size)] {
            let file = root_directory
                .create_child_file(&mut transaction, name)
                .await
                .expect("create_child_file failed");
            let mut mutation = transaction
                .get_object_mutation(store_id, ObjectKey::object(file.object_id()))
                .unwrap()
                .clone();
            if let ObjectValue::Object {
                attributes: ObjectAttributes { project_id: child_pid, .. },
                ..
            } = &mut mutation.item.value
            {
                *child_pid = Some(project_id);
            } else {
                panic!("Unexpected object type");
            }
            transaction.add(store_id, Mutation::ObjectStore(mutation));
            if size > 0 {
                transaction.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::allocated_size(file.object_id()),
                        ObjectValue::AllocatedSize(size),
                    ),
                );
            }
            object_ids.push(file.object_id());
        }

        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_directory.object_id(), project_id),
            BytesAndNodes { bytes: 0, nodes: 3 },
        );
        transaction.commit().await.expect("commit failed");
        (store_id, project_id, object_ids[1], object_ids[2])
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail on project usage overflow");

    // ProjectUsageOverflow identifies `large_object_id` as the largest object, and
    // ProjectUsageInconsistent is suppressed for the overflowed project.
    assert!(test.errors().contains(&FsckIssue::Warning(FsckWarning::ProjectUsageOverflow(
        store_id,
        project_id,
        large_object_id,
        large_size,
    ))));
    assert!(test.errors().contains(&FsckIssue::Error(FsckError::AllocatedSizeMismatch(
        store_id,
        large_object_id,
        0,
        large_size,
    ))));
    assert!(test.errors().contains(&FsckIssue::Error(FsckError::AllocatedSizeMismatch(
        store_id,
        tipping_object_id,
        0,
        tipping_size,
    ))));
    assert_eq!(test.errors().len(), 3);
}

#[fuchsia::test]
async fn test_zombie_file() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id, root_object_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        store.add_to_graveyard(&mut transaction, handle.object_id());
        transaction.commit().await.expect("commit failed");
        (store.store_object_id(), handle.object_id(), root_directory.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [
            FsckIssue::Error(FsckError::RefCountMismatch(object_id_1, 2, 1)),
            FsckIssue::Error(FsckError::ZombieFile(_, object_id_2, root_oids)),
        ] if object_id == *object_id_1 && object_id == *object_id_2 && root_oids == &[root_object_id]
    );
}

#[fuchsia::test]
async fn test_zombie_dir() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id, root_object_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let handle;
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        handle = root_directory
            .create_child_dir(&mut transaction, "child_dir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        store.add_to_graveyard(&mut transaction, handle.object_id());
        transaction.commit().await.expect("commit failed");
        (store.store_object_id(), handle.object_id(), root_directory.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [
            FsckIssue::Error(FsckError::ZombieDir(_, object_id_1, root_oid)),
        ] if object_id == object_id_1 && root_oid == root_object_id
    );
}

#[fuchsia::test]
async fn test_zombie_symlink() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id, root_object_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let symlink_object_id = root_directory
            .create_symlink(&mut transaction, b"target", "child_symlink")
            .await
            .expect("create_symlink failed");
        transaction.commit().await.expect("commit failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        store.add_to_graveyard(&mut transaction, symlink_object_id);
        transaction.commit().await.expect("commit failed");
        (store.store_object_id(), symlink_object_id, root_directory.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [
            FsckIssue::Error(FsckError::ZombieSymlink(_, object_id_1, root_oid)),
        ] if object_id == *object_id_1 && root_oid == &[root_object_id]
    );
}

#[fuchsia::test]
async fn test_empty_volume() {
    let mut test = FsckTest::new().await;
    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let object_id = {
            let file;
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        store.store_object_id(),
                        root_directory.object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            file = root_directory
                .create_child_file(&mut transaction, "child_file")
                .await
                .expect("create_child_file failed");
            let buffer = file.allocate_buffer(1).await;
            file.txn_write(&mut transaction, 0, buffer.as_ref()).await.expect("write failed");
            transaction.commit().await.expect("commit failed");
            file.object_id()
        };
        let mut transaction = root_directory
            .acquire_context_for_replace(None, "child_file", true, &[])
            .await
            .expect("acquire_context_for_replace failed")
            .transaction;

        directory::replace_child(&mut transaction, None, (&root_directory, "child_file"))
            .await
            .expect("failed to unlink");
        transaction.commit().await.expect("commit failed");
        fs.graveyard().queue_tombstone_object(store.store_object_id(), object_id);
        // Make sure the graveyard processes the message so the bytes are deallocated.
        fs.graveyard().flush().await;
        fs.sync(SyncOptions { flush_device: true, ..Default::default() })
            .await
            .expect("sync failed");
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect("Fsck should succeed");
}

#[test_case(true; "read_only")]
#[test_case(false; "read_write")]
#[fuchsia::test]
async fn test_full_disk(read_only: bool) {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let device = fs.device();

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let layer_handle = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        transaction.commit().await.expect("commit failed");

        // Now write out our 'fill the disk' allocation.
        {
            let mut writer = PersistentLayerWriter::<_, AllocatorKey, AllocatorValue>::new(
                Writer::new(&layer_handle).await,
                None,
                fs.block_size(),
            )
            .await
            .expect("writer new");
            let end = fs.block_size().align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
            let item = Item::new(
                AllocatorKey { device_range: (0..end).into() },
                AllocatorValue::Abs { count: 2, owner_object_id: 9 },
            );
            writer.write(item.as_item_ref()).await.expect("write failed");
            writer.complete().await.expect("flush failed");
        }
        // Discard the mutable layer which contains mutations associated with the write itself.
        fs.allocator()
            .tree()
            .set_mutable_layer(crate::lsm_tree::skip_list_layer::SkipListLayer::new());

        fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await.expect("sync");

        let layer_handle_object_id = layer_handle.object_id();
        let allocator_info = fs.allocator().info();
        let mut allocator_info_vec = vec![];
        allocator_info.serialize_with_version(&mut allocator_info_vec).expect("serialize failed");
        allocator_info_vec.resize(4096, 0);
        let mut buf = device.allocate_buffer(allocator_info_vec.len()).await;
        buf.copy_from_slice(&allocator_info_vec[..]);

        let handle = ObjectStore::open_object(
            &root_store,
            fs.allocator().object_id(),
            HandleOptions::default(),
        )
        .await
        .expect("open allocator handle failed");
        handle
            .overwrite(
                0,
                buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");

        // Add "layer_handle" to the layer stack for the allocator but be careful not to
        // allocate anything in the process.
        let mut allocator_info = fs.allocator().info();
        allocator_info.layers.push(layer_handle_object_id);
        let mut allocator_info_vec = vec![];
        allocator_info.serialize_with_version(&mut allocator_info_vec).expect("serialize failed");
        allocator_info_vec.resize(4096 * 4, 0);
        let mut buf = device.allocate_buffer(allocator_info_vec.len()).await;
        buf.copy_from_slice(&allocator_info_vec[..]);

        let handle = ObjectStore::open_object(
            &root_store,
            fs.allocator().object_id(),
            HandleOptions::default(),
        )
        .await
        .expect("open allocator handle failed");
        handle
            .overwrite(
                0,
                buf.as_mut(),
                OverwriteOptions { allow_allocations: true, ..Default::default() },
            )
            .await
            .expect("overwrite failed");
    }
    if read_only {
        test.remount().await.expect("Remount failed");
    } else {
        test.remount_rw().await.expect_err("Remount succeeded");
    }
}

#[fuchsia::test]
async fn test_delete_volume() {
    let mut test = FsckTest::new().await;
    let store_id;
    {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();
        store_id = store.store_object_id();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        let fs_clone = fs.clone();
        // Compact in one task while mutating the new store in another task.  This will ensure that
        // we write out a superblock which referencs the newly created volume in
        // journal_file_offsets.
        join!(
            async move {
                fs_clone.journal().force_compact().await.expect("compact failed");
            },
            async move {
                for i in 0..50 {
                    let mut transaction = fs
                        .root_store()
                        .new_transaction(
                            lock_keys![LockKey::object(store_id, root_directory.object_id())],
                            Options::default(),
                        )
                        .await
                        .expect("new_transaction failed");
                    root_directory
                        .create_child_file(&mut transaction, &format!("child_file_{i}"))
                        .await
                        .expect("create_child_file failed");
                    transaction.commit().await.expect("commit failed");
                }
            },
        );
    }
    {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(
                        root_volume.volume_directory().store().store_object_id(),
                        root_volume.volume_directory().object_id(),
                    ),
                    LockKey::flush(store_id)
                ],
                Options { reservation: ReservationOptions::Borrowed, ..Default::default() },
            )
            .await
            .expect("new_transaction failed");
        root_volume.delete_volume("vol", transaction, || {}).await.expect("delete_volume failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect("Fsck should succeed");
}

#[fuchsia::test]
async fn test_casefold() {
    let mut test = FsckTest::new().await;

    for dir_is_casefold in [false, true] {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let dirname = if dir_is_casefold { "casefolded" } else { "regular" };

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let child_dir = root_directory
            .create_child_dir(&mut transaction, dirname)
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit transaction failed");

        child_dir.set_casefold(dir_is_casefold).await.expect("enable casefold");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), child_dir.object_id()),],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        // Manually add a child entry so we can add the wrong ObjectKeyData child type.
        let handle = Directory::create_with_options(&mut transaction, &store, DirType::Casefold)
            .await
            .expect("create_directory");
        transaction.add(
            child_dir.store().store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::child(
                    child_dir.object_id(),
                    "b",
                    if !dir_is_casefold { DirType::Casefold } else { DirType::Normal },
                ),
                ObjectValue::child(handle.object_id(), ObjectDescriptor::Directory),
            ),
        );
        let now = Timestamp::now();
        child_dir
            .update_dir_attributes_internal(
                &mut transaction,
                child_dir.object_id(),
                MutableAttributesInternal::new(1, Some(now), Some(now.as_nanos()), None),
            )
            .await
            .expect("update attributes");
        transaction.commit().await.expect("commit transaction failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::CasefoldInconsistency(..)), ..]
    );
}

#[fuchsia::test]
async fn test_legacy_casefold_inconsistency() {
    let mut test = FsckTest::new().await;

    let (store_id, parent_oid, child_oid) = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let child_dir = root_directory
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit transaction failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), child_dir.object_id()),],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        // Manually add a child entry so we can add the wrong ObjectKeyData child type.
        let handle = Directory::create_with_options(&mut transaction, &store, DirType::Normal)
            .await
            .expect("create_directory");
        transaction.add(
            child_dir.store().store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::child(
                    child_dir.object_id(),
                    "b",
                    DirType::LegacyCasefold, // Wrong type!
                ),
                ObjectValue::child(handle.object_id(), ObjectDescriptor::Directory),
            ),
        );

        transaction.commit().await.expect("commit transaction failed");

        (store.store_object_id(), child_dir.object_id(), handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    // Verify that the first reported error is a CasefoldInconsistency for the expected IDs.
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::CasefoldInconsistency(s, p, c)), ..]
        if s == store_id && p == parent_oid && c == child_oid
    );
}

#[fuchsia::test]
async fn test_missing_overwrite_extents() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let file = root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), file.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    file.object_id(),
                    AttributeId::TEST_ID,
                    AttributeKey::Attribute,
                ),
                ObjectValue::attribute(0, true),
            ),
        );
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::MissingOverwriteExtents(..)), ..]
    );
}

#[fuchsia::test]
async fn test_overwrite_extent_flag_not_set() {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let file = root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        file.allocate(0..fs.block_size().get()).await.expect("allocate failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), file.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(file.object_id(), AttributeId::DATA, AttributeKey::Attribute),
                ObjectValue::attribute(fs.block_size().get(), false),
            ),
        );
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("Remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        test.errors()[..],
        [FsckIssue::Error(FsckError::OverwriteExtentFlagUnset(..)), ..]
    );
}

#[fuchsia::test]
async fn test_invalid_bloom_filter_for_volume() {
    let mut test = FsckTest::new().await;

    // The following is similar to `install_items_in_store` function above, but we need to interact
    // with the persistent layer directly to corrupt the bloom filter.
    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();
        let root_store = fs.root_store();
        let device = fs.device();

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let layer_handle = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        transaction.commit().await.expect("commit failed");

        {
            // Fill persistent layers with enough items to start using bloom filter. The following
            // value was chosen from trial and error. The minimum number of items to add is
            // complicated to calculate. It depends on the serialized size of the item,
            // `MINIMUM_DATA_BLOCKS_FOR_BLOOM_FILTER`, and `fs.block_size()`. See the
            // `PersistentLayerWriter`'s implementation of`LayerWriter::write(..)` for details of
            // of how the items are written to the persistent layer.
            let item_count = 1000;
            let mut items: Vec<Item<ObjectKey, ObjectValue>> = vec![];
            for i in 0..item_count as u64 {
                // The range per item needs to be disjoint to avoid them being merged.
                items.push(Item::new(
                    ObjectKey::extent(
                        100000,
                        AttributeId::TEST_ID,
                        (2 * i * 512)..(2 * i + 1) * 512,
                    ),
                    ObjectValue::deleted_extent(),
                ));
            }

            let mut writer = PersistentLayerWriter::<_, ObjectKey, ObjectValue>::new(
                Writer::new(&layer_handle).await,
                Some(BloomFilterOptions { num_items: items.len() }),
                fs.block_size(),
            )
            .await
            .expect("Writer::new failed");

            // Write the items into the layer - requires a minimum amount of items before the bloom
            // filter is used.
            for item in AsRef::<Vec<Item<ObjectKey, ObjectValue>>>::as_ref(&items) {
                writer.write(item.as_item_ref()).await.expect("write failed");
            }

            // Corrupt the bloom filter by clearing it. This will cause the filter to report that
            // no items exist.
            writer.bloom_filter().unwrap().clear();

            writer.complete().await.expect("flush failed");
        }
        let store_info_handle = ObjectStore::open_object(
            &root_store,
            store.store_info_handle_object_id().unwrap(),
            HandleOptions::default(),
        )
        .await
        .expect("open store info handle failed");

        let mut store_info = if store_info_handle.get_size() == 0 {
            StoreInfo::default()
        } else {
            let mut cursor = std::io::Cursor::new(
                store_info_handle.contents(1000).await.expect("error reading content"),
            );
            StoreInfo::deserialize_with_version(&mut cursor).expect("deserialize_error").0
        };
        store_info.layers.push(layer_handle.object_id());
        let mut store_info_vec = vec![];
        store_info.serialize_with_version(&mut store_info_vec).expect("serialize failed");
        let mut buf = device.allocate_buffer(store_info_vec.len()).await;
        buf.copy_from_slice(&store_info_vec[..]);

        let mut transaction =
            store_info_handle.new_transaction().await.expect("new_transaction failed");
        store_info_handle
            .txn_write(&mut transaction, 0, buf.as_ref())
            .await
            .expect("txn_write failed");
        transaction.commit().await.expect("commit failed");
        store.store_object_id()
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Fatal(FsckFatal::InvalidBloomFilter(..))]);
}

#[fuchsia::test]
async fn test_bad_casefold_hash() {
    let mut test = FsckTest::new().await;
    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");

        let dir = root_directory
            .create_child_dir(&mut transaction, "casefold_dir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");

        // Verify object exists in tree
        assert!(
            store.tree().exists(&ObjectKey::object(dir.object_id())).await.expect("find failed")
        );
        let dir = Directory::open(&store, dir.object_id()).await.expect("open dir failed");

        dir.set_casefold(true).await.expect("set_casefold failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).unwrap();
        dir.set_wrapping_key(&mut transaction, WRAPPING_KEY_ID)
            .await
            .expect("set_wrapping_key failed");
        transaction.commit().await.expect("commit failed");

        // Create a child file "foo" so we have a valid child and key set up.
        // But we want to insert a BAD child "bar" with wrong hash.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let _file =
            dir.create_child_file(&mut transaction, "foo").await.expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Create another file manually with wrong hash.
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let bad_file = ObjectStore::create_object(
            &store,
            &mut transaction,
            HandleOptions::default(),
            Some(WRAPPING_KEY_ID.into()),
        )
        .await
        .expect("create_object failed");

        let cipher = dir.get_fscrypt_key().await.expect("get_key").into_cipher().expect("cipher");
        let name = b"bar";
        let encrypted_name = encrypt_filename(cipher.as_ref(), dir.object_id(), name).unwrap();
        let correct_hash = cipher.hash_code_casefold(name);
        let bad_hash = correct_hash.wrapping_add(1);

        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::encrypted_child(dir.object_id(), encrypted_name, Some(bad_hash)),
                ObjectValue::child(bad_file.object_id(), ObjectDescriptor::File),
            ),
        );
        dir.update_dir_attributes_internal(
            &mut transaction,
            dir.object_id(),
            MutableAttributesInternal::new(
                0,
                Some(Timestamp::now()),
                Some(Timestamp::now().as_nanos()),
                None,
            ),
        )
        .await
        .expect("update attr failed");

        transaction.commit().await.expect("commit failed");
        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(test.errors()[..], [FsckIssue::Error(FsckError::BadCasefoldHash(..)), ..]);
}

async fn create_root_casefold_dir(test: &FsckTest, name: &str) -> Directory<ObjectStore> {
    let fs = test.filesystem();
    let store = fs.root_store();
    let root_directory =
        Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
    let mut transaction = store
        .new_transaction(
            lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
            Options::default(),
        )
        .await
        .expect("new_transaction failed");
    let dir = root_directory
        .create_child_dir(&mut transaction, name)
        .await
        .expect("create_child_dir failed");
    transaction.commit().await.expect("commit failed");
    dir.set_casefold(true).await.expect("set_casefold failed");
    dir
}

#[fuchsia::test]
async fn test_non_utf8_casefold_hash_fsck() {
    // Part 1: A valid non-UTF-8 child in an unencrypted casefold directory passes fsck.
    {
        let mut test = FsckTest::new().await;
        {
            let dir = create_root_casefold_dir(&test, "casefold_non_utf8").await;
            let store = test.filesystem().root_store();
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            dir.create_child_file(&mut transaction, b"Valid_\xff.txt")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }
        test.remount().await.expect("Remount failed");
        test.run(TestOptions::default())
            .await
            .expect("valid non-UTF-8 casefold entry must pass fsck");
    }

    // Part 2: A non-UTF-8 CasefoldChild with a corrupted hash fails fsck with BadCasefoldHash.
    {
        let mut test = FsckTest::new().await;
        let (store_id, dir_id, bad_file_id, expected_hash, bad_hash) = {
            let dir = create_root_casefold_dir(&test, "casefold_non_utf8").await;
            let store = test.filesystem().root_store();
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let bad_file = ObjectStore::create_object(
                &store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            let bad_name = b"Bad_\xfe.txt";
            let expected_hash = fscrypt::direntry::casefold_tea_hash_filename_bytes(bad_name);
            let bad_hash = expected_hash.wrapping_add(1);
            transaction.add(
                store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey {
                        object_id: dir.object_id(),
                        data: ObjectKeyData::CasefoldChild {
                            hash_code: bad_hash,
                            name: bad_name.to_vec(),
                        },
                    },
                    ObjectValue::child(bad_file.object_id(), ObjectDescriptor::File),
                ),
            );
            transaction.commit().await.expect("commit failed");
            (
                store.store_object_id(),
                dir.object_id(),
                bad_file.object_id(),
                expected_hash,
                bad_hash,
            )
        };

        test.remount().await.expect("Remount failed");
        test.run(TestOptions::default())
            .await
            .expect_err("corrupted non-UTF-8 hash must fail fsck");
        assert_eq!(
            test.errors(),
            &[FsckIssue::Error(FsckError::BadCasefoldHash(
                store_id,
                dir_id,
                bad_file_id,
                expected_hash,
                bad_hash,
            ))]
        );
    }
}

#[fuchsia::test]
async fn test_non_utf8_encrypted_casefold_hash_fsck() {
    // Part 1: A valid non-UTF-8 child in an encrypted casefold directory passes fsck.
    {
        let mut test = FsckTest::new().await;
        let store_id = {
            let (store, root_dir) = create_encrypted_volume(&mut test).await;
            let fs = test.filesystem();
            test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).unwrap();
            let dir = create_sorted_encrypted_casefold_dirs(
                fs.as_ref(),
                &store,
                &root_dir,
                &[WRAPPING_KEY_ID],
                1,
            )
            .await
            .pop()
            .unwrap();

            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            dir.create_child_file(&mut transaction, b"EncValid_\xff.txt")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
            store.store_object_id()
        };

        test.remount().await.expect("Remount failed");
        test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
            .await
            .expect("valid non-UTF-8 encrypted casefold entry must pass fsck");
    }

    // Part 2: A non-UTF-8 EncryptedCasefoldChild with a corrupted hash fails fsck.
    {
        let mut test = FsckTest::new().await;
        let (store_id, dir_id, bad_file_id, expected_hash, bad_hash) = {
            let (store, root_dir) = create_encrypted_volume(&mut test).await;
            let fs = test.filesystem();
            test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).unwrap();
            let dir = create_sorted_encrypted_casefold_dirs(
                fs.as_ref(),
                &store,
                &root_dir,
                &[WRAPPING_KEY_ID],
                1,
            )
            .await
            .pop()
            .unwrap();
            let (bad_file_id, expected_hash, bad_hash) = insert_bad_casefold_child(
                fs.as_ref(),
                &store,
                &dir,
                WRAPPING_KEY_ID,
                b"EncBad_\xfe.txt",
            )
            .await;
            (store.store_object_id(), dir.object_id(), bad_file_id, expected_hash, bad_hash)
        };

        test.remount().await.expect("Remount failed");
        test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
            .await
            .expect_err("corrupted non-UTF-8 encrypted hash must fail fsck");
        assert_eq!(
            test.errors(),
            &[FsckIssue::Error(FsckError::BadCasefoldHash(
                store_id,
                dir_id,
                bad_file_id,
                expected_hash,
                bad_hash,
            ))]
        );
    }
}

/// A `Crypt` wrapper which counts `unwrap_key` calls made per owner object ID, and can optionally
/// return a fixed error status for one owner object ID.
struct UnwrapCountingCrypt {
    inner: Arc<CryptBase>,
    counts: Mutex<FxHashMap<u64, usize>>,
    error: Option<(u64, zx::Status)>,
}

impl UnwrapCountingCrypt {
    fn new(inner: Arc<CryptBase>) -> Arc<Self> {
        Arc::new(Self { inner, counts: Mutex::new(FxHashMap::default()), error: None })
    }

    fn with_error(inner: Arc<CryptBase>, owner: u64, status: zx::Status) -> Arc<Self> {
        Arc::new(Self {
            inner,
            counts: Mutex::new(FxHashMap::default()),
            error: Some((owner, status)),
        })
    }

    fn count(&self, owner: u64) -> usize {
        self.counts.lock().get(&owner).copied().unwrap_or(0)
    }

    fn reset_counts(&self) {
        self.counts.lock().clear();
    }
}

#[async_trait]
impl Crypt for UnwrapCountingCrypt {
    async fn create_key(
        &self,
        owner: u64,
        purpose: KeyPurpose,
    ) -> Result<(FxfsKey, UnwrappedKey), zx::Status> {
        Crypt::create_key(self.inner.as_ref(), owner, purpose).await
    }

    async fn create_key_with_id(
        &self,
        owner: u64,
        wrapping_key_id: WrappingKeyId,
        object_type: ObjectType,
        flags: fio::FscryptPolicyFlags,
        filenames_mode: fio::FscryptFilenamesMode,
    ) -> Result<(EncryptionKey, UnwrappedKey), zx::Status> {
        Crypt::create_key_with_id(
            self.inner.as_ref(),
            owner,
            wrapping_key_id,
            object_type,
            flags,
            filenames_mode,
        )
        .await
    }

    async fn unwrap_key(
        &self,
        wrapped_key: &WrappedKey,
        owner: u64,
    ) -> Result<UnwrappedKey, zx::Status> {
        *self.counts.lock().entry(owner).or_insert(0) += 1;
        if let Some((err_owner, status)) = self.error
            && err_owner == owner
        {
            return Err(status);
        }
        Crypt::unwrap_key(self.inner.as_ref(), wrapped_key, owner).await
    }
}

async fn create_encrypted_volume(
    test: &mut FsckTest,
) -> (Arc<ObjectStore>, Directory<ObjectStore>) {
    let fs = test.filesystem();
    let root_volume = root_volume(fs).await.unwrap();
    let store = root_volume
        .new_volume(
            "vol",
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(test.get_crypt()), ..StoreOptions::default() },
                ..NewChildStoreOptions::default()
            },
        )
        .await
        .unwrap();
    let root_dir =
        Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
    (store, root_dir)
}

/// Creates encrypted casefold directories sorted by ascending `object_id` (matching full-scan
/// visit order), configured with `wrapping_key_ids` and populated with `num_children` files each.
async fn create_sorted_encrypted_casefold_dirs(
    fs: &FxFilesystem,
    store: &Arc<ObjectStore>,
    root_dir: &Directory<ObjectStore>,
    wrapping_key_ids: &[WrappingKeyId],
    num_children: usize,
) -> Vec<Directory<ObjectStore>> {
    let mut dir_ids = Vec::with_capacity(wrapping_key_ids.len());
    for i in 0..wrapping_key_ids.len() {
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir = root_dir
            .create_child_dir(&mut transaction, &format!("casefold_dir{i}"))
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");
        dir_ids.push(dir.object_id());
    }
    dir_ids.sort_unstable();

    let mut dirs = Vec::with_capacity(wrapping_key_ids.len());
    for (dir_id, &wrapping_key_id) in dir_ids.into_iter().zip(wrapping_key_ids) {
        let dir = Directory::open(store, dir_id).await.expect("open dir failed");
        dir.set_casefold(true).await.expect("set_casefold failed");

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        dir.set_wrapping_key(&mut transaction, wrapping_key_id)
            .await
            .expect("set_wrapping_key failed");
        transaction.commit().await.expect("commit failed");
        // Reopen the directory so that it picks up the encrypted casefold type.
        let dir = Directory::open(store, dir.object_id()).await.expect("open dir failed");

        for i in 0..num_children {
            let mut transaction = fs
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            dir.create_child_file(&mut transaction, &format!("file{i}"))
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");
        }
        dirs.push(dir);
    }
    dirs
}

/// Inserts a child with a corrupted casefold hash (`>= u32::MAX - 1` and `!= correct_hash`) and
/// returns `(bad_file_id, correct_hash, bad_hash)`.
async fn insert_bad_casefold_child(
    fs: &FxFilesystem,
    store: &Arc<ObjectStore>,
    dir: &Directory<ObjectStore>,
    wrapping_key_id: WrappingKeyId,
    bad_name: impl AsRef<[u8]>,
) -> (u64, u32, u32) {
    let bad_name = bad_name.as_ref();
    let cipher = dir.get_fscrypt_key().await.expect("get_key").into_cipher().expect("cipher");
    let mut transaction = fs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
            Options::default(),
        )
        .await
        .expect("new_transaction failed");
    let bad_file = ObjectStore::create_object(
        store,
        &mut transaction,
        HandleOptions::default(),
        Some(wrapping_key_id.into()),
    )
    .await
    .expect("create_object failed");
    let encrypted_name = encrypt_filename(cipher.as_ref(), dir.object_id(), bad_name).unwrap();
    let correct_hash = cipher.hash_code_casefold(bad_name);
    let bad_hash = if correct_hash == u32::MAX { u32::MAX - 1 } else { u32::MAX };

    transaction.add(
        store.store_object_id(),
        Mutation::replace_or_insert_object(
            ObjectKey::encrypted_child(dir.object_id(), encrypted_name, Some(bad_hash)),
            ObjectValue::child(bad_file.object_id(), ObjectDescriptor::File),
        ),
    );
    dir.update_dir_attributes_internal(
        &mut transaction,
        dir.object_id(),
        MutableAttributesInternal::new(
            0,
            Some(Timestamp::now()),
            Some(Timestamp::now().as_nanos()),
            None,
        ),
    )
    .await
    .expect("update attr failed");
    transaction.commit().await.expect("commit failed");
    (bad_file.object_id(), correct_hash, bad_hash)
}

async fn run_volume_fsck(
    fs: &FxFilesystem,
    store_id: u64,
    crypt: Arc<dyn Crypt>,
) -> (Result<FsckResult, Error>, Vec<FsckIssue>) {
    let issues = Mutex::new(Vec::new());
    let res = fsck_volume_with_options(
        fs,
        &FsckOptions {
            fail_on_warning: true,
            on_error: Box::new(|err| issues.lock().push(err.clone())),
            ..Default::default()
        },
        store_id,
        Some(crypt),
    )
    .await;
    (res, issues.into_inner())
}

#[fuchsia::test]
async fn test_casefold_dir_key_unwrapped_once() {
    const NUM_CHILDREN: usize = 10;
    const WRAPPING_KEY_ID_2: WrappingKeyId = u128::to_le_bytes(3);
    let mut test = FsckTest::new().await;
    let (store_id, dir1_id, dir2_id) = {
        let (store, root_dir) = create_encrypted_volume(&mut test).await;
        test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).unwrap();
        test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID_2, [1; 32]).unwrap();
        let dirs = create_sorted_encrypted_casefold_dirs(
            test.filesystem().as_ref(),
            &store,
            &root_dir,
            &[WRAPPING_KEY_ID, WRAPPING_KEY_ID_2],
            NUM_CHILDREN,
        )
        .await;
        (store.store_object_id(), dirs[0].object_id(), dirs[1].object_id())
    };

    test.remount().await.expect("Remount failed");
    let crypt = UnwrapCountingCrypt::new(test.get_crypt());

    // 1. Both directories unlocked: each directory's fscrypt key is unwrapped once across
    // `NUM_CHILDREN` children, and the cache switches cleanly across distinct `parent_id`s.
    let (res, issues) = run_volume_fsck(test.filesystem().as_ref(), store_id, crypt.clone()).await;
    res.expect("fsck_volume failed");
    assert_eq!(issues, vec![]);
    assert_eq!(crypt.count(dir1_id), 1);
    assert_eq!(crypt.count(dir2_id), 1);

    // 2. Both fscrypt wrapping keys unloaded (simulating boot-time volume fsck before user keys
    // are added): `unwrap_key` failure (`None`) is cached per directory, avoiding `NUM_CHILDREN`
    // failed unwrap calls while volume fsck still succeeds.
    test.get_crypt().forget_wrapping_key(&WRAPPING_KEY_ID).expect("forget_wrapping_key failed");
    test.get_crypt().forget_wrapping_key(&WRAPPING_KEY_ID_2).expect("forget_wrapping_key failed");
    crypt.reset_counts();
    let (res, issues) = run_volume_fsck(test.filesystem().as_ref(), store_id, crypt.clone()).await;
    res.expect("fsck_volume with locked fscrypt keys failed");
    assert_eq!(issues, vec![]);
    assert_eq!(crypt.count(dir1_id), 1);
    assert_eq!(crypt.count(dir2_id), 1);

    // 3. First-scanned directory locked (`Some((dir1_id, None))`) transitioning to second-scanned
    // directory unlocked (`Some((dir2_id, Some(cipher)))`): cached `None` does not suppress
    // unwrapping or validation of subsequent directories.
    test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID_2, [1; 32]).expect("add_wrapping_key failed");
    crypt.reset_counts();
    let (res, issues) = run_volume_fsck(test.filesystem().as_ref(), store_id, crypt.clone()).await;
    res.expect("fsck_volume with mixed locked and unlocked directories failed");
    assert_eq!(issues, vec![]);
    assert_eq!(crypt.count(dir1_id), 1);
    assert_eq!(crypt.count(dir2_id), 1);
}

#[fuchsia::test]
async fn test_casefold_cached_cipher_detects_bad_hash() {
    let mut test = FsckTest::new().await;
    let (store_id, dir_id, bad_file_id, correct_hash, bad_hash) = {
        let (store, root_dir) = create_encrypted_volume(&mut test).await;
        let fs = test.filesystem();
        test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).unwrap();
        let dir = create_sorted_encrypted_casefold_dirs(
            fs.as_ref(),
            &store,
            &root_dir,
            &[WRAPPING_KEY_ID],
            0,
        )
        .await
        .pop()
        .unwrap();
        let cipher = dir.get_fscrypt_key().await.expect("get_key").into_cipher().expect("cipher");

        // Pick a valid child whose `hash_code < u32::MAX - 1` so it is guaranteed to sort first in
        // `(hash_code, name)` `ObjectKey` order and populate `Some((dir_id, Some(cipher)))`.
        let valid_name = (0..)
            .map(|i| format!("valid_file_{i}"))
            .find(|name| cipher.hash_code_casefold(name.as_bytes()) < u32::MAX - 1)
            .unwrap();
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        dir.create_child_file(&mut transaction, &valid_name)
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Insert a second child with `bad_hash >= u32::MAX - 1` (`!= correct_hash`), guaranteeing
        // it sorts strictly after `valid_name` and hits the cached `Some(cipher)`.
        let (bad_file_id, correct_hash, bad_hash) =
            insert_bad_casefold_child(fs.as_ref(), &store, &dir, WRAPPING_KEY_ID, "bad_file").await;
        (store.store_object_id(), dir.object_id(), bad_file_id, correct_hash, bad_hash)
    };

    test.remount().await.expect("Remount failed");
    let crypt = UnwrapCountingCrypt::new(test.get_crypt());
    let (res, issues) = run_volume_fsck(test.filesystem().as_ref(), store_id, crypt.clone()).await;
    res.expect_err("fsck_volume should fail on bad casefold hash");

    assert_eq!(crypt.count(dir_id), 1);
    assert_eq!(
        issues,
        vec![FsckIssue::Error(FsckError::BadCasefoldHash(
            store_id,
            dir_id,
            bad_file_id,
            correct_hash,
            bad_hash,
        ))]
    );
}

#[fuchsia::test]
async fn test_casefold_unavailable_wrapping_key_cached_across_dirs() {
    const WRAPPING_KEY_ID_2: WrappingKeyId = u128::to_le_bytes(3);
    let mut test = FsckTest::new().await;
    let (store_id, dir_a_id, dir_b_id, dir_c_id, bad_file_id, correct_hash, bad_hash) = {
        let (store, root_dir) = create_encrypted_volume(&mut test).await;
        let fs = test.filesystem();
        test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).unwrap();
        test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID_2, [1; 32]).unwrap();

        // Visit order is deterministically `[dir_a (K1), dir_b (K2), dir_c (K1)]`.
        let dirs = create_sorted_encrypted_casefold_dirs(
            fs.as_ref(),
            &store,
            &root_dir,
            &[WRAPPING_KEY_ID, WRAPPING_KEY_ID_2, WRAPPING_KEY_ID],
            3,
        )
        .await;
        let (bad_file_id, correct_hash, bad_hash) =
            insert_bad_casefold_child(fs.as_ref(), &store, &dirs[1], WRAPPING_KEY_ID_2, "bad_file")
                .await;
        (
            store.store_object_id(),
            dirs[0].object_id(),
            dirs[1].object_id(),
            dirs[2].object_id(),
            bad_file_id,
            correct_hash,
            bad_hash,
        )
    };

    test.remount().await.expect("Remount failed");
    let expected_issues = vec![FsckIssue::Error(FsckError::BadCasefoldHash(
        store_id,
        dir_b_id,
        bad_file_id,
        correct_hash,
        bad_hash,
    ))];

    // Unload `WRAPPING_KEY_ID` while keeping `WRAPPING_KEY_ID_2` available: `dir_a` unwraps once
    // and records `WRAPPING_KEY_ID` as unavailable, `dir_b` still unwraps and detects its bad
    // hash, and `dir_c` skips `unwrap_key` completely despite `dir_b` replacing
    // `casefold_dir_cipher`.
    test.get_crypt().forget_wrapping_key(&WRAPPING_KEY_ID).expect("forget_wrapping_key failed");
    let crypt = UnwrapCountingCrypt::new(test.get_crypt());
    let (res, issues) = run_volume_fsck(test.filesystem().as_ref(), store_id, crypt.clone()).await;
    res.expect_err("fsck_volume should fail on bad casefold hash in unlocked dir");
    assert_eq!(crypt.count(dir_a_id), 1);
    assert_eq!(crypt.count(dir_b_id), 1);
    assert_eq!(crypt.count(dir_c_id), 0);
    assert_eq!(issues, expected_issues);

    // Reloading `WRAPPING_KEY_ID` for a fresh scan unwraps all three directories once each.
    test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).expect("add_wrapping_key failed");
    crypt.reset_counts();
    let (res, issues) = run_volume_fsck(test.filesystem().as_ref(), store_id, crypt.clone()).await;
    res.expect_err("fsck_volume should fail on bad casefold hash");
    assert_eq!(crypt.count(dir_a_id), 1);
    assert_eq!(crypt.count(dir_b_id), 1);
    assert_eq!(crypt.count(dir_c_id), 1);
    assert_eq!(issues, expected_issues);
}

#[fuchsia::test]
async fn test_casefold_non_unavailable_error_not_negative_cached() {
    let mut test = FsckTest::new().await;
    let (store_id, first_dir_id, second_dir_id, bad_file_id, correct_hash, bad_hash) = {
        let (store, root_dir) = create_encrypted_volume(&mut test).await;
        let fs = test.filesystem();
        test.get_crypt().add_wrapping_key(WRAPPING_KEY_ID, [0; 32]).unwrap();
        let dirs = create_sorted_encrypted_casefold_dirs(
            fs.as_ref(),
            &store,
            &root_dir,
            &[WRAPPING_KEY_ID, WRAPPING_KEY_ID],
            3,
        )
        .await;
        let (bad_file_id, correct_hash, bad_hash) =
            insert_bad_casefold_child(fs.as_ref(), &store, &dirs[1], WRAPPING_KEY_ID, "bad_file")
                .await;
        (
            store.store_object_id(),
            dirs[0].object_id(),
            dirs[1].object_id(),
            bad_file_id,
            correct_hash,
            bad_hash,
        )
    };

    test.remount().await.expect("Remount failed");

    // Inject a non-`UNAVAILABLE` error on the first directory: it caches failure for that
    // directory's remaining children, but does not poison `WRAPPING_KEY_ID` for `second_dir`.
    let crypt =
        UnwrapCountingCrypt::with_error(test.get_crypt(), first_dir_id, zx::Status::INTERNAL);
    let (res, issues) = run_volume_fsck(test.filesystem().as_ref(), store_id, crypt.clone()).await;
    res.expect_err("fsck_volume should still detect bad hash in second directory");

    assert_eq!(crypt.count(first_dir_id), 1);
    assert_eq!(crypt.count(second_dir_id), 1);
    assert_eq!(
        issues,
        vec![FsckIssue::Error(FsckError::BadCasefoldHash(
            store_id,
            second_dir_id,
            bad_file_id,
            correct_hash,
            bad_hash,
        ))]
    );
}

#[test_case(true, 1; "encrypted")]
#[test_case(false, 1; "unencrypted")]
#[test_case(true, 0; "encrypted_zero")]
#[test_case(false, 0; "unencrypted_zero")]
#[fuchsia::test]
async fn test_bad_last_object_id(encrypted: bool, bad_last_object_id: u64) {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let crypt = encrypted.then(|| test.get_crypt() as Arc<dyn Crypt>);
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt, ..StoreOptions::default() },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        for i in 0..10 {
            root_directory
                .create_child_file(&mut transaction, &format!("child_file {i}"))
                .await
                .expect("create_child_file failed");
        }
        transaction.commit().await.expect("commit failed");

        store.test_set_last_object_id(bad_last_object_id);

        // This ensures the last object ID gets written to StoreInfo.
        fs.journal().force_compact().await.unwrap();

        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..TestOptions::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [
            FsckIssue::Error(FsckError::NextObjectIdInUse(sid, _)),
            FsckIssue::Error(FsckError::BadLastObjectId(_, last_id)),
        ] if *sid == store_id && *last_id == bad_last_object_id
    );
}

#[test_case(0; "zero")]
#[test_case(1; "nonzero")]
#[test_case(u32::MAX as u64; "at_roll_boundary")]
#[fuchsia::test]
async fn test_bad_last_object_id_encrypted_hi_rollback(bad_last_object_id: u64) {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    reserve_32bit_object_ids: true,
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_directory
            .create_child_file(&mut transaction, "child_file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        store.test_set_last_object_id(bad_last_object_id);

        // This ensures the last object ID gets written to StoreInfo.
        fs.journal().force_compact().await.unwrap();

        store.store_object_id()
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..TestOptions::default() })
        .await
        .expect_err("Fsck should fail");
    assert_eq!(
        test.errors(),
        vec![FsckIssue::Error(FsckError::BadLastObjectId(0x1_0000_0000, bad_last_object_id))]
    );
}

#[fuchsia::test]
async fn test_ino_lblk32_key_used_for_non_data_attribute() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();

        let handle;
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_store.root_directory_object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");
        handle = root_directory
            .create_child_file(&mut transaction, "foo")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let mut keys = EncryptionKeys::default();
        keys.insert(2, EncryptionKey::FscryptInoLblk32File { key_identifier: [0u8; 16] });

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(handle.object_id()),
                ObjectValue::Keys(keys),
            ),
        );
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::extent(handle.object_id(), AttributeId::XATTR_RANGE_START, 0..4096),
                ObjectValue::Extent(ExtentValue::Some {
                    device_offset: 0,
                    mode: ExtentMode::Raw,
                    key_id: 2,
                }),
            ),
        );
        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert!(
        test.errors().iter().any(|e| matches!(
            e,
            FsckIssue::Error(FsckError::InvalidInoLblk32KeyUsage(sid, oid))
                if *sid == store_id && *oid == object_id
        )),
        "errors: {:?}",
        test.errors()
    );
}

#[fuchsia::test]
async fn test_ino_lblk32_dir_key_used_for_file() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();

        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_store.root_directory_object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = root_directory
            .create_child_file(&mut transaction, "foo")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let mut keys = EncryptionKeys::default();
        keys.insert(
            0,
            EncryptionKey::FscryptInoLblk32Dir { key_identifier: [0u8; 16], nonce: [0u8; 16] },
        );

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(handle.object_id()),
                ObjectValue::Keys(keys),
            ),
        );
        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert!(
        test.errors().iter().any(|e| matches!(
            e,
            FsckIssue::Error(FsckError::InvalidInoLblk32KeyUsage(sid, oid))
                if *sid == store_id && *oid == object_id
        )),
        "errors: {:?}",
        test.errors()
    );
}

#[fuchsia::test]
async fn test_ino_lblk32_file_key_used_for_directory() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();

        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_store.root_directory_object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = root_directory
            .create_child_dir(&mut transaction, "bardir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("commit failed");

        let mut keys = EncryptionKeys::default();
        keys.insert(0, EncryptionKey::FscryptInoLblk32File { key_identifier: [0u8; 16] });

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(handle.object_id()),
                ObjectValue::Keys(keys),
            ),
        );
        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id())
    };

    test.remount().await.expect("Remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");

    assert!(
        test.errors().iter().any(|e| matches!(
            e,
            FsckIssue::Error(FsckError::InvalidInoLblk32KeyUsage(sid, oid))
                if *sid == store_id && *oid == object_id
        )),
        "errors: {:?}",
        test.errors()
    );
}

#[fuchsia::test]
async fn test_concurrent_fsck_volume_and_flush() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        store.store_object_id()
    };

    test.remount_rw().await.expect("Remount failed");

    let fs = test.filesystem();
    let crypt = test.get_crypt();

    // Acquire a write lock on `LockKey::flush(store_id)` to simulate an ongoing flush / journal
    // compaction on the store.
    let flush_lock_keys = lock_keys![LockKey::flush(store_id)];
    let flush_guard = fs.lock_manager().write_lock(flush_lock_keys).await;

    // Spawn `fsck_volume_with_options` in a concurrent task.
    // `fsck_volume_with_options` will block waiting for `LockKey::flush(store_id)` BEFORE
    // acquiring the commit_mutex.
    let fs_clone = fs.clone();
    let crypt_clone = crypt.clone();
    let fsck_task = fasync::Task::spawn(async move {
        let options = FsckOptions::default();
        fsck_volume_with_options(
            fs_clone.as_ref(),
            &options,
            store_id,
            Some(crypt_clone as Arc<dyn Crypt>),
        )
        .await
    });

    // Give fsck_task a short interval to run until it blocks on LockKey::flush(store_id).
    fasync::Timer::new(std::time::Duration::from_millis(50)).await;

    // Now simulate the flush / journal compaction acquiring commit_mutex (`lock_commits()`).
    // Since `fsck_task` does not hold the commit_mutex whilst waiting for `LockKey::flush`, this
    // acquisition should succeed immediately.
    let commit_guard = fs.lock_commits().await;
    drop(commit_guard);
    drop(flush_guard);

    fsck_task.await.expect("fsck_volume_with_options failed");
}

#[fuchsia::test]
async fn test_illegal_key_in_root_store() {
    let mut test = FsckTest::new().await;

    let (store_id, object_id) = {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();

        let root_directory = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open failed");
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_store.root_directory_object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = root_directory
            .create_child_file(&mut transaction, "foo")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let mut keys = EncryptionKeys::default();
        keys.insert(0, EncryptionKey::FscryptInoLblk32File { key_identifier: [0u8; 16] });

        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, handle.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(handle.object_id()),
                ObjectValue::Keys(keys),
            ),
        );
        transaction.commit().await.expect("commit failed");

        (store_id, handle.object_id())
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("fsck should fail");

    assert!(
        test.errors().iter().any(|e| matches!(
            e,
            FsckIssue::Error(FsckError::IllegalKeyInRootStore(err_store_id, err_object_id))
                if *err_store_id == store_id && *err_object_id == object_id
        )),
        "errors: {:?}",
        test.errors()
    );
}

#[fuchsia::test]
async fn test_spilled_symlink_missing_data_attribute() {
    let mut test = FsckTest::new().await;

    let (store_id, symlink_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let symlink_id = root_directory
            .create_symlink(&mut transaction, &vec![b'a'; 300], "spilled_symlink")
            .await
            .expect("create_symlink failed");

        // Remove the AttributeId::DATA attribute record to simulate corruption.
        let attr_mutation = transaction
            .mutations()
            .iter()
            .find(|m| {
                matches!(
                    m.mutation,
                    Mutation::ObjectStore(ObjectStoreMutation {
                        item: Item {
                            key: ObjectKey {
                                object_id,
                                data: ObjectKeyData::Attribute(
                                    AttributeId::DATA,
                                    AttributeKey::Attribute,
                                ),
                            },
                            ..
                        },
                        ..
                    }) if object_id == symlink_id
                )
            })
            .expect("find attr_mutation failed")
            .mutation
            .clone();
        transaction.remove(store.store_object_id(), attr_mutation);
        transaction.commit().await.expect("commit failed");
        (store.store_object_id(), symlink_id)
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("fsck should fail");
    assert!(
        test.errors().iter().any(|e| matches!(
            e,
            FsckIssue::Error(FsckError::MissingDataAttribute(err_store_id, err_object_id))
                if *err_store_id == store_id && *err_object_id == symlink_id
        )),
        "errors: {:?}",
        test.errors()
    );
}

#[fuchsia::test]
async fn test_oversized_inline_symlink_warning() {
    let mut test = FsckTest::new().await;

    let (store_id, symlink_id) = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume
            .new_volume(
                "vol",
                NewChildStoreOptions {
                    options: StoreOptions {
                        crypt: Some(test.get_crypt()),
                        ..StoreOptions::default()
                    },
                    ..NewChildStoreOptions::default()
                },
            )
            .await
            .unwrap();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let symlink_id = root_directory
            .create_symlink(&mut transaction, b"short", "inline_symlink")
            .await
            .expect("create_symlink failed");

        // Replace the inline symlink record with one whose target exceeds MAX_INLINE_SYMLINK_SIZE.
        transaction.add(
            store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::object(symlink_id),
                ObjectValue::symlink(
                    vec![b'a'; crate::object_store::MAX_INLINE_SYMLINK_SIZE + 1],
                    Timestamp::now(),
                    Timestamp::now(),
                    None,
                ),
            ),
        );
        transaction.commit().await.expect("commit failed");
        (store.store_object_id(), symlink_id)
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions {
        volume_store_id: Some(store_id),
        halt_on_error: false,
        ..Default::default()
    })
    .await
    .expect_err("fsck should fail on warning");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Warning(FsckWarning::OversizedInlineSymlink(warn_store_id, warn_object_id))]
            if *warn_store_id == store_id && *warn_object_id == symlink_id
    );
}

#[fuchsia::test]
async fn test_non_root_posix_owner_metadata() {
    let mut test = FsckTest::new().await;

    let (store_id, child_id) = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let child_id = root_directory
            .create_child_file(&mut transaction, "child")
            .await
            .expect("create_child_file failed")
            .object_id();
        store
            .update_attributes(
                &mut transaction,
                child_id,
                Some(&fio::MutableNodeAttributes {
                    uid: Some(1000),
                    gid: Some(2000),
                    ..Default::default()
                }),
                None,
            )
            .await
            .expect("update_attributes failed");
        // Attach a rogue non-root PosixOwner record; it must emit NonRootPosixOwnerMetadata
        // without clobbering the valid root usage tracked for User(1000).
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::posix_owner_usage(child_id, PosixOwner::User(1000)),
            BytesAndNodes { bytes: 9999, nodes: 99 },
        );
        transaction.commit().await.expect("commit failed");
        (store_id, child_id)
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::NonRootPosixOwnerMetadata(
            err_store_id,
            err_object_id,
            PosixOwner::User(1000),
        ))] if *err_store_id == store_id && *err_object_id == child_id
    );
}

#[test_case(SuperBlockInstance::A; "super_block_a")]
#[test_case(SuperBlockInstance::B; "super_block_b")]
#[fuchsia::test]
async fn test_super_block_first_extent_wrong_offset(instance: SuperBlockInstance) {
    let mut test = FsckTest::new().await;
    let expected = instance.first_extent();
    let expected_len = expected.end - expected.start;

    let wrong_device_range = {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();
        let object_id = instance.object_id();

        let mut transaction = root_store
            .new_transaction(lock_keys![LockKey::object(store_id, object_id)], Options::default())
            .await
            .expect("new_transaction failed");
        let new_device_range = fs
            .allocator()
            .allocate(&mut transaction, store_id, expected_len)
            .await
            .expect("allocate failed");
        assert_eq!(new_device_range.end - new_device_range.start, expected_len);
        assert_ne!(new_device_range.start, expected.start);
        fs.allocator()
            .deallocate(&mut transaction, store_id, expected)
            .await
            .expect("deallocate failed");
        transaction.add(
            store_id,
            Mutation::merge_object(
                ObjectKey::extent(object_id, AttributeId::DATA, 0..expected_len),
                ObjectValue::Extent(ExtentValue::new_raw(
                    new_device_range.start,
                    VOLUME_DATA_KEY_ID,
                )),
            ),
        );
        transaction.commit().await.expect("commit failed");
        new_device_range
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::InvalidSuperBlockFirstExtent(
            err_instance,
            Some(observed),
        ))] if *err_instance == instance && observed == &wrong_device_range
    );
}

#[test_case(SuperBlockInstance::A; "super_block_a")]
#[test_case(SuperBlockInstance::B; "super_block_b")]
#[fuchsia::test]
async fn test_super_block_first_extent_missing(instance: SuperBlockInstance) {
    let mut test = FsckTest::new().await;
    let expected = instance.first_extent();
    let expected_len = expected.end - expected.start;

    {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let handle =
            ObjectStore::open_object(&root_store, instance.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");
        let mut transaction = handle.new_transaction().await.expect("new_transaction failed");
        handle.zero(&mut transaction, 0..expected_len).await.expect("zero failed");
        transaction.commit().await.expect("commit failed");
    }

    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::InvalidSuperBlockFirstExtent(err_instance, None))]
            if *err_instance == instance
    );
}

#[test_case(SuperBlockInstance::A; "super_block_a")]
#[test_case(SuperBlockInstance::B; "super_block_b")]
#[fuchsia::test]
async fn test_super_block_no_extents(instance: SuperBlockInstance) {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        let handle =
            ObjectStore::open_object(&root_store, instance.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed");
        handle.truncate(0).await.expect("truncate failed");
    }

    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::InvalidSuperBlockFirstExtent(err_instance, None))]
            if *err_instance == instance
    );
}

#[test_case(SuperBlockInstance::A; "super_block_a")]
#[test_case(SuperBlockInstance::B; "super_block_b")]
#[fuchsia::test]
async fn test_super_block_tombstoned(instance: SuperBlockInstance) {
    let mut test = FsckTest::new().await;

    {
        let fs = test.filesystem();
        let root_store = fs.root_store();
        root_store.flush().await.expect("flush failed");
        assert!(!root_store.tree().immutable_layer_set().layers.is_empty());

        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        root_store.add_to_graveyard(&mut transaction, instance.object_id());
        transaction.commit().await.expect("commit failed");

        root_store
            .tombstone_object(instance.object_id(), Options::default(), None)
            .await
            .expect("tombstone failed");
    }

    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::InvalidSuperBlockFirstExtent(err_instance, None))]
            if *err_instance == instance
    );
}

#[fuchsia::test]
async fn test_repair_warnings_clamps_overflow_and_skips_other_warnings() {
    let test = FsckTest::new().await;
    let store_id;
    let root_dir_id;
    let project_to_repair = ProjectId::new(10).unwrap();
    let overflow_project = ProjectId::new(11).unwrap();
    {
        let fs = test.filesystem();
        let store = fs.root_store();
        store_id = store.store_object_id();
        root_dir_id = store.root_directory_object_id();

        let mut transaction =
            store.new_transaction(lock_keys![], Options::default()).await.expect("new_txn");
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_dir_id, project_to_repair),
            BytesAndNodes { bytes: 512, nodes: 1 },
        );
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_dir_id, overflow_project),
            BytesAndNodes { bytes: i64::MIN, nodes: 1 },
        );
        transaction.commit().await.expect("commit failed");

        let warnings = vec![
            FsckWarning::OrphanedObject(store_id, 999),
            FsckWarning::ProjectUsageInconsistent(
                store_id + 1,
                project_to_repair,
                (100, 1),
                (0, 0),
            ),
            FsckWarning::ProjectUsageInconsistent(
                store_id,
                overflow_project,
                (i64::MIN, 1),
                (100, 1),
            ),
            FsckWarning::ProjectUsageInconsistent(store_id, project_to_repair, (512, 1), (0, 0)),
        ];
        repair_warnings(&store, None, &warnings).await;

        assert_eq!(
            store
                .tree()
                .find(&ObjectKey::project_usage(root_dir_id, project_to_repair))
                .await
                .unwrap(),
            None
        );
        // First pass clamps the delta to i64::MAX (i64::MIN + i64::MAX = -1).
        assert_eq!(
            store
                .tree()
                .find(&ObjectKey::project_usage(root_dir_id, overflow_project))
                .await
                .unwrap()
                .map(|i| i.value),
            Some(ObjectValue::BytesAndNodes(BytesAndNodes { bytes: -1, nodes: 1 }))
        );

        // Second pass completes the remaining delta to reach (100, 1).
        let follow_up = vec![FsckWarning::ProjectUsageInconsistent(
            store_id,
            overflow_project,
            (-1, 1),
            (100, 1),
        )];
        repair_warnings(&store, None, &follow_up).await;
        assert_eq!(
            store
                .tree()
                .find(&ObjectKey::project_usage(root_dir_id, overflow_project))
                .await
                .unwrap()
                .map(|i| i.value),
            Some(ObjectValue::BytesAndNodes(BytesAndNodes { bytes: 100, nodes: 1 }))
        );
    }
}

#[fuchsia::test]
async fn test_repair_warnings_repairs_many_warnings() {
    let device = DeviceHolder::new(FakeDevice::new(8192, 512));
    let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
    let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
    let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.expect("vol");
    let store_id = store.store_object_id();
    let root_dir_id = store.root_directory_object_id();

    let count = 200usize;
    let mut transaction =
        store.new_transaction(lock_keys![], Options::default()).await.expect("new_txn");
    for i in 1..=count {
        let project_id = ProjectId::new(i as u64).unwrap();
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(root_dir_id, project_id),
            BytesAndNodes { bytes: 4096, nodes: 1 },
        );
    }
    transaction.commit().await.expect("commit failed");

    let fail_on_warning_options = FsckOptions { fail_on_warning: true, ..Default::default() };
    fsck_volume_with_options(fs.as_ref(), &fail_on_warning_options, store_id, None)
        .await
        .expect_err("expected fsck warning before repair");

    let result = fsck_volume_with_options(fs.as_ref(), &FsckOptions::default(), store_id, None)
        .await
        .expect("fsck_volume failed");
    repair_warnings(&store, None, &result.warnings).await;

    fsck_volume_with_options(fs.as_ref(), &fail_on_warning_options, store_id, None)
        .await
        .expect("expected fsck to pass after repair");

    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_repair_warnings_locked_encrypted_and_read_only() {
    let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
    let device = DeviceHolder::new(FakeDevice::new(8192, 512));
    let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
    let store_id = {
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "enc_vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()) },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let mut transaction =
            store.new_transaction(lock_keys![], Options::default()).await.expect("new_txn");
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::project_usage(store.root_directory_object_id(), ProjectId::new(7).unwrap()),
            BytesAndNodes { bytes: 1024, nodes: 1 },
        );
        transaction.commit().await.expect("commit failed");
        store_id
    };
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;

    // Read-only mount: repair_warnings must be a no-op.
    device.reopen(true);
    let read_only_fs =
        FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open read_only_fs");
    let read_only_store = read_only_fs.object_manager().store(store_id).unwrap();
    let result = fsck_volume_with_options(
        read_only_fs.as_ref(),
        &FsckOptions::default(),
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("read-only fsck failed");
    repair_warnings(&read_only_store, Some(crypt.clone()), &result.warnings).await;
    let fail_on_warning_options = FsckOptions { fail_on_warning: true, ..Default::default() };
    fsck_volume_with_options(
        read_only_fs.as_ref(),
        &fail_on_warning_options,
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect_err("read-only repair_warnings should not have repaired");
    drop(read_only_store);
    read_only_fs.close().await.expect("close read_only_fs failed");
    let device = read_only_fs.take_device().await;

    // Writable mount with locked encrypted store: repair_warnings unlocks, repairs, and re-locks.
    device.reopen(false);
    let writable_fs = FxFilesystem::open(device).await.expect("open writable_fs");
    let writable_store = writable_fs.object_manager().store(store_id).unwrap();
    assert!(writable_store.is_locked());
    let result = fsck_volume_with_options(
        writable_fs.as_ref(),
        &FsckOptions::default(),
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("writable fsck failed");
    // Writable mount with store unlocked read-only: repair_warnings must be a no-op.
    writable_store.unlock_read_only(crypt.clone()).await.expect("unlock_read_only failed");
    repair_warnings(&writable_store, Some(crypt.clone()), &result.warnings).await;
    fsck_volume_with_options(
        writable_fs.as_ref(),
        &fail_on_warning_options,
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect_err("unlocked read-only repair_warnings should not have repaired");
    writable_store.lock_read_only();

    repair_warnings(&writable_store, Some(crypt.clone()), &result.warnings).await;
    assert!(writable_store.is_locked());
    fsck_volume_with_options(
        writable_fs.as_ref(),
        &fail_on_warning_options,
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("expected fsck to pass after locked encrypted repair");

    // Also verify repair when the store is already unlocked.
    writable_store.unlock(crypt.clone()).await.expect("unlock failed");
    let mut transaction =
        writable_store.new_transaction(lock_keys![], Options::default()).await.expect("new_txn");
    transaction.merge_bytes_and_nodes(
        store_id,
        ObjectKey::project_usage(
            writable_store.root_directory_object_id(),
            ProjectId::new(8).unwrap(),
        ),
        BytesAndNodes { bytes: 2048, nodes: 1 },
    );
    transaction.commit().await.expect("commit failed");
    let result = fsck_volume_with_options(
        writable_fs.as_ref(),
        &FsckOptions::default(),
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("unlocked fsck failed");
    repair_warnings(&writable_store, Some(crypt.clone()), &result.warnings).await;
    assert!(writable_store.is_unlocked());
    fsck_volume_with_options(
        writable_fs.as_ref(),
        &fail_on_warning_options,
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("expected fsck to pass after unlocked repair");

    drop(writable_store);
    writable_fs.close().await.expect("close writable_fs failed");
    let device = writable_fs.take_device().await;
    device.reopen(true);
    let replay_fs =
        FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open replay_fs");
    fsck_volume_with_options(replay_fs.as_ref(), &fail_on_warning_options, store_id, Some(crypt))
        .await
        .expect("expected fsck to pass after journal replay of repairs");
    replay_fs.close().await.expect("close replay_fs failed");
}

#[fuchsia::test]
async fn test_blob_metadata_attribute_valid() {
    let mut test = FsckTest::new().await;
    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = root_directory
            .create_child_file(&mut transaction, "blob")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");
        handle
            .write_new_blob_metadata_attr(b"metadata", 16384)
            .await
            .expect("write_new_blob_metadata_attr failed");
    }
    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect("fsck should succeed");
}

#[fuchsia::test]
async fn test_blob_metadata_attribute_malformed() {
    let mut test = FsckTest::new().await;
    {
        let fs = test.filesystem();
        let store = fs.root_store();
        let root_directory =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store.store_object_id(), root_directory.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = root_directory
            .create_child_file(&mut transaction, "bad_blob")
            .await
            .expect("create_child_file failed");
        transaction.add(
            store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::attribute(
                    handle.object_id(),
                    AttributeId::TEST_ID,
                    AttributeKey::Attribute,
                ),
                ObjectValue::blob_metadata_attribute(0, 16384),
            ),
        );
        transaction.commit().await.expect("commit failed");
    }
    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect_err("fsck should fail");
    assert_matches!(&test.errors()[..], [FsckIssue::Error(FsckError::MalformedObjectRecord(..))]);
}

#[fuchsia::test]
async fn test_repair_orphaned_keys_locked_encrypted_volume() {
    let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
    let device = DeviceHolder::new(FakeDevice::new(8192, 512));
    let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
    let (store_id, orphaned_oid, live_oid) = {
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "enc_vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()) },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_dir = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("open root_dir failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let orphaned_oid = store
            .get_next_object_id(&transaction)
            .await
            .expect("get_next_object_id failed")
            .release()
            .get();
        let live_file =
            root_dir.create_child_file(&mut transaction, "live").await.expect("create live failed");
        let live_oid = live_file.object_id();
        transaction.commit().await.expect("commit failed");

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, orphaned_oid)],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::insert_object(
                ObjectKey::keys(orphaned_oid),
                ObjectValue::Keys(EncryptionKeys::default()),
            ),
        );
        transaction.commit().await.expect("commit orphaned keys failed");
        store.flush().await.expect("flush failed");

        (store_id, orphaned_oid, live_oid)
    };
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;

    device.reopen(false);
    let writable_fs = FxFilesystem::open(device).await.expect("open writable_fs");
    let store = writable_fs.object_manager().store(store_id).unwrap();
    assert!(store.is_locked());

    let fail_on_warning = FsckOptions { fail_on_warning: true, ..Default::default() };
    fsck_volume_with_options(writable_fs.as_ref(), &fail_on_warning, store_id, Some(crypt.clone()))
        .await
        .expect_err("expected OrphanedKeys warning before repair");

    let result = fsck_volume_with_options(
        writable_fs.as_ref(),
        &FsckOptions::default(),
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("fsck_volume failed");
    assert_eq!(result.warnings, vec![FsckWarning::OrphanedKeys(store_id, orphaned_oid)]);

    // Also include spurious warnings for `live_oid` (matching and non-matching store IDs) to
    // verify repair skips live objects and warnings for other stores.
    let mut warnings = result.warnings;
    warnings.push(FsckWarning::OrphanedKeys(store_id, live_oid));
    warnings.push(FsckWarning::OrphanedKeys(store_id + 1, live_oid));
    repair_warnings(&store, Some(crypt.clone()), &warnings).await;
    assert!(store.is_locked());

    drop(store);
    writable_fs.close().await.expect("close writable_fs failed");
    let device = writable_fs.take_device().await;

    // Reopen read-only and verify strict fsck passes and `live_oid`'s keys are preserved.
    device.reopen(true);
    let replay_fs =
        FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open replay_fs");
    fsck_volume_with_options(replay_fs.as_ref(), &fail_on_warning, store_id, Some(crypt.clone()))
        .await
        .expect("expected fsck to pass after OrphanedKeys repair");

    let replay_store = replay_fs.object_manager().store(store_id).unwrap();
    replay_store.unlock_read_only(crypt.clone()).await.expect("unlock_read_only failed");
    assert!(
        replay_store.tree().find(&ObjectKey::keys(live_oid)).await.unwrap().is_some(),
        "live object keys must not be removed"
    );
    drop(replay_store);
    replay_fs.close().await.expect("close replay_fs failed");
}

#[fuchsia::test]
async fn test_repair_orphaned_keys_in_root_store_on_open() {
    let device = DeviceHolder::new(FakeDevice::new(8192, 512));
    let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
    {
        let root_store = fs.root_store();
        let store_id = root_store.store_object_id();

        // Inject two orphaned Keys records so boot-time repair commits multiple transactions.
        for _ in 0..2 {
            let transaction = root_store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let orphaned_oid = root_store
                .get_next_object_id(&transaction)
                .await
                .expect("get_next_object_id failed")
                .release()
                .get();
            drop(transaction);

            let mut transaction = root_store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, orphaned_oid)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            transaction.add(
                store_id,
                Mutation::insert_object(
                    ObjectKey::keys(orphaned_oid),
                    ObjectValue::Keys(EncryptionKeys::default()),
                ),
            );
            transaction.commit().await.expect("commit orphaned keys failed");
        }
        root_store.flush().await.expect("flush failed");
    }
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;

    // First verify read-only fsck fails with OrphanedKeys before boot-time repair.
    device.reopen(true);
    {
        let check_fs =
            FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open check_fs");
        let fail_on_warning = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(check_fs.clone(), &fail_on_warning)
            .await
            .expect_err("expected OrphanedKeys warnings in root_store before repair");
        check_fs.close().await.expect("close check_fs failed");
        let device = check_fs.take_device().await;

        // Opening with both `fsck_before_open` and `fsck_after_every_transaction` should repair
        // all root_store warnings without triggering `fsck_after_every_transaction` mid-repair.
        device.reopen(false);
        let repaired_fs = FxFilesystemBuilder::new()
            .fsck_before_open(true)
            .fsck_after_every_transaction(true)
            .open(device)
            .await
            .expect("open with fsck_before_open failed");
        repaired_fs.close().await.expect("close repaired_fs failed");
        let device = repaired_fs.take_device().await;

        // Reopen read-only and verify strict fsck passes after boot-time repair.
        device.reopen(true);
        let replay_fs =
            FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open replay_fs");
        fsck_with_options(replay_fs.clone(), &fail_on_warning)
            .await
            .expect("expected root_store fsck to pass after boot-time repair");
        replay_fs.close().await.expect("close replay_fs failed");
    }
}

#[fuchsia::test]
async fn test_orphan_allocated_size_warns() {
    let mut test = FsckTest::new().await;
    let orphan_oid = 1000u64;
    let store_id = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let mut transaction = store
            .new_transaction(lock_keys![LockKey::object(store_id, orphan_oid)], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::allocated_size(orphan_oid),
                ObjectValue::AllocatedSize(4096),
            ),
        );
        transaction.commit().await.expect("commit failed");
        store_id
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail on orphan AllocatedSize");

    assert_matches!(
        &test.errors()[..],
        [
            FsckIssue::Warning(FsckWarning::OrphanedAllocatedSize(sid, oid)),
            FsckIssue::Error(FsckError::BadLastObjectId(_, _))
        ] if *sid == store_id && *oid == orphan_oid
    );
}

#[fuchsia::test]
async fn test_allocated_size_overrides_legacy_allocated_size_in_fsck() {
    let mut test = FsckTest::new().await;
    let store_id = {
        let fs = test.filesystem();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol
            .new_volume("vol", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_dir = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("open root_dir failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = root_dir
            .create_child_file(&mut transaction, "override_test")
            .await
            .expect("create_child_file failed");
        let oid = handle.object_id();
        // Give the Object record a non-zero `legacy_allocated_size` and override it with `0`.
        let mut mutation = transaction
            .get_object_mutation(store_id, ObjectKey::object(oid))
            .expect("missing object mutation")
            .clone();
        if let ObjectValue::Object { legacy_allocated_size, .. } = &mut mutation.item.value {
            *legacy_allocated_size = 8192;
        } else {
            panic!("Unexpected object value");
        }
        transaction.add(store_id, Mutation::ObjectStore(mutation));
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::allocated_size(oid),
                ObjectValue::AllocatedSize(0),
            ),
        );
        transaction.commit().await.expect("commit failed");
        store_id
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() }).await.expect(
        "Fsck should succeed when AllocatedSize(0) overrides non-zero legacy_allocated_size",
    );
    assert!(test.errors().is_empty(), "unexpected fsck issues: {:?}", test.errors());

    // Now set AllocatedSize(4096) on the 0-extent file and verify fsck catches the mismatch.
    test.remount_rw().await.expect("remount_rw failed");
    {
        let fs = test.filesystem();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.volume("vol", StoreOptions::default()).await.expect("volume failed");
        let root_dir = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("open root_dir failed");
        let (oid, _, _) = root_dir.lookup("override_test").await.unwrap().unwrap();
        let mut transaction = store
            .new_transaction(lock_keys![LockKey::object(store_id, oid)], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::allocated_size(oid),
                ObjectValue::AllocatedSize(4096),
            ),
        );
        transaction.commit().await.expect("commit failed");
    }
    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail on AllocatedSizeMismatch");
    assert_matches!(
        &test.errors()[..],
        [FsckIssue::Error(FsckError::AllocatedSizeMismatch(sid, _, 0, 4096))]
            if *sid == store_id
    );
}

#[fuchsia::test]
async fn test_graveyard_trim_entry_fsck() {
    let mut test = FsckTest::new().await;
    let store_id = {
        let fs = test.filesystem();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol
            .new_volume("vol", NewChildStoreOptions::default())
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_dir = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("open root_dir failed");
        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle1 = root_dir
            .create_child_file(&mut transaction, "live_trimmed")
            .await
            .expect("create_child_file failed");
        let oid1 = handle1.object_id();
        let handle2 =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        let oid2 = handle2.object_id();
        let graveyard_id = store.graveyard_directory_object_id();
        // Standalone trim entry (live file with pending trim).
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_trim_entry(graveyard_id, oid1),
                ObjectValue::Some,
            ),
        );
        // Coexisting graveyard entry and trim entry (unlinked file with pending trim).
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(graveyard_id, oid2),
                ObjectValue::Some,
            ),
        );
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_trim_entry(graveyard_id, oid2),
                ObjectValue::Some,
            ),
        );
        transaction.commit().await.expect("commit failed");
        store_id
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect("Fsck should succeed");
    assert!(test.errors().is_empty());

    // An invalid `ObjectValue::Trim` on a `GraveyardTrimEntry` key should fail fsck.
    let bad_oid = 9999u64;
    test.remount_rw().await.expect("remount_rw failed");
    {
        let fs = test.filesystem();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store = root_vol.volume("vol", StoreOptions::default()).await.expect("volume failed");
        let mut transaction = store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_trim_entry(store.graveyard_directory_object_id(), bad_oid),
                ObjectValue::Trim,
            ),
        );
        transaction.commit().await.expect("commit failed");
    }
    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect_err("Fsck should fail");
    assert!(test.errors().iter().any(|issue| matches!(
        issue,
        FsckIssue::Error(FsckError::BadGraveyardValue(sid, oid))
            if *sid == store_id && *oid == bad_oid
    )));
}

#[fuchsia::test]
async fn test_fragmentation_stats_max_and_graveyard() {
    let mut test = FsckTest::new().await;
    let store_id = {
        let fs = test.filesystem();
        let bs = fs.block_size().get();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store =
            root_vol.new_volume("vol", NewChildStoreOptions::default()).await.expect("new_volume");
        let store_id = store.store_object_id();
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open root");
        let mut txn = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_txn");
        // Create a larger graveyard object before `live` and a smaller one after so the test
        // exercises both in-loop and post-loop flush paths, max retention, and graveyard summing.
        let doomed_first =
            ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
                .await
                .expect("create doomed_first");
        let live = root_dir.create_child_file(&mut txn, "live").await.expect("create live");
        let doomed_last =
            ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
                .await
                .expect("create doomed_last");
        let doomed_empty =
            ObjectStore::create_object(&store, &mut txn, HandleOptions::default(), None)
                .await
                .expect("create doomed_empty");
        store.add_to_graveyard(&mut txn, doomed_first.object_id());
        store.add_to_graveyard(&mut txn, doomed_last.object_id());
        store.add_to_graveyard(&mut txn, doomed_empty.object_id());
        txn.commit().await.expect("commit");

        // Write sparse non-adjacent extents (separated by holes) so they do not coalesce:
        // 5 for `doomed_first`, 3 for `live`, 4 for `doomed_last`, 0 for `doomed_empty`.
        for (handle, count) in [(&doomed_first, 5u64), (&live, 3u64), (&doomed_last, 4u64)] {
            for i in 0..count {
                let mut buf = handle.allocate_buffer(bs as usize).await;
                buf.fill((i as u8) + 1);
                handle.write_or_append(Some(i * 2 * bs), buf.as_ref()).await.expect("write");
            }
        }
        store_id
    };

    test.remount().await.expect("remount");
    let fs = test.filesystem();
    let res = fsck_volume_with_options(
        &fs,
        &FsckOptions { quiet: true, ..Default::default() },
        store_id,
        None,
    )
    .await
    .expect("fsck_volume");
    assert_eq!(res.fragmentation.max_extra_extents, 4);
    assert_eq!(res.fragmentation.graveyard_objects, 2);
    assert_eq!(res.fragmentation.graveyard_extents, 9);
}

#[fuchsia::test]
async fn test_fsck_fragmentation_excludes_single_extent_files() {
    let device = DeviceHolder::new(FakeDevice::new(4096, 4096));
    let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
    let store_id = {
        let bs = fs.block_size().get();
        let root_vol = root_volume(fs.clone()).await.unwrap();
        let store =
            root_vol.new_volume("vol", NewChildStoreOptions::default()).await.expect("new_volume");
        let store_id = store.store_object_id();
        let root_dir =
            Directory::open(&store, store.root_directory_object_id()).await.expect("open root");
        let mut txn = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_txn");
        let tiny_4k_a =
            root_dir.create_child_file(&mut txn, "tiny_4k_a").await.expect("create tiny_4k_a");
        let tiny_4k_b =
            root_dir.create_child_file(&mut txn, "tiny_4k_b").await.expect("create tiny_4k_b");
        let single_with_xattr = root_dir
            .create_child_file(&mut txn, "single_with_xattr")
            .await
            .expect("create single_with_xattr");
        let large_with_tail = root_dir
            .create_child_file(&mut txn, "large_with_tail")
            .await
            .expect("create large_with_tail");
        let mixed_large_and_small = root_dir
            .create_child_file(&mut txn, "mixed_large_and_small")
            .await
            .expect("create mixed_large_and_small");
        let frag_small =
            root_dir.create_child_file(&mut txn, "frag_small").await.expect("create frag_small");
        txn.commit().await.expect("commit");

        // 1. Two unfragmented single-extent 4 KiB files: excluded from `extent_size` and
        //    `extra_extents`.
        for f in [&tiny_4k_a, &tiny_4k_b] {
            let mut buf = f.allocate_buffer(bs as usize).await;
            buf.fill(0x11);
            f.write_or_append(Some(0), buf.as_ref()).await.expect("write tiny");
        }

        // 2. Single-extent 4 KiB data file with a single-extent out-of-line xattr: neither
        //    attribute has > 1 extent, so both are excluded.
        {
            let mut buf = single_with_xattr.allocate_buffer(bs as usize).await;
            buf.fill(0x22);
            single_with_xattr.write_or_append(Some(0), buf.as_ref()).await.expect("write xattr");
            single_with_xattr
                .set_extended_attribute(
                    b"user.large".to_vec(),
                    vec![0x33; crate::object_store::MAX_INLINE_XATTR_SIZE + 64],
                    SetExtendedAttributeMode::Set,
                )
                .await
                .expect("set_extended_attribute");
        }

        // 3. Multi-extent file with 2 x 512 KiB extents + 1 x 4 KiB tail (separated by holes):
        //    extents appear in `extent_size`, but `extra = 1 - ceil(4K / 512K) = 0`.
        let ideal = crate::fsck::IDEAL_EXTENT_SIZE_BYTES;
        for i in 0..2u64 {
            let mut buf = large_with_tail.allocate_buffer(ideal as usize).await;
            buf.fill(0x44);
            large_with_tail
                .write_or_append(Some(i * 2 * ideal), buf.as_ref())
                .await
                .expect("write large_with_tail 512k");
        }
        {
            let mut buf = large_with_tail.allocate_buffer(bs as usize).await;
            buf.fill(0x45);
            large_with_tail
                .write_or_append(Some(4 * ideal), buf.as_ref())
                .await
                .expect("write large_with_tail 4k");
        }

        // 4. Multi-extent file with 1 x 1 MiB extent + 4 x 4 KiB extents (separated by holes):
        //    the 1 MiB extent must not mask the small extents, so
        //    `extra = 4 - ceil(16K / 512K) = 3` (bucket 1: 2..3).
        let one_mib = 2 * ideal;
        {
            let mut buf = mixed_large_and_small.allocate_buffer(one_mib as usize).await;
            buf.fill(0x50);
            mixed_large_and_small
                .write_or_append(Some(0), buf.as_ref())
                .await
                .expect("write mixed 1m");
        }
        for i in 0..4u64 {
            let mut buf = mixed_large_and_small.allocate_buffer(bs as usize).await;
            buf.fill(0x51);
            mixed_large_and_small
                .write_or_append(Some(one_mib + (i * 2 + 1) * bs), buf.as_ref())
                .await
                .expect("write mixed 4k");
        }

        // 5. Multi-extent file with 5 x 4 KiB extents (separated by holes):
        //    `extra = 5 - ceil(20K / 512K) = 4` (bucket 2: 4..7), `max_extra_extents == 4`.
        for i in 0..5u64 {
            let mut buf = frag_small.allocate_buffer(bs as usize).await;
            buf.fill(0x66);
            frag_small
                .write_or_append(Some(i * 2 * bs), buf.as_ref())
                .await
                .expect("write frag_small 4k");
        }

        store_id
    };

    fs.close().await.expect("close failed");
    let device = fs.take_device().await;
    device.reopen(false);
    let fs = FxFilesystem::open(device).await.expect("open failed");
    let res = fsck_volume_with_options(
        &fs,
        &FsckOptions { quiet: true, ..Default::default() },
        store_id,
        None,
    )
    .await
    .expect("fsck_volume");

    let frag = &res.fragmentation;
    // 4 KiB extents from multi-extent attributes ONLY:
    // 1 (large_with_tail) + 4 (mixed_large_and_small) + 5 (frag_small) = 10
    // (excludes tiny_4k_a, tiny_4k_b, single_with_xattr data & xattr).
    assert_eq!(frag.extent_size[0], 10);
    // 512 KiB extents (bucket 7): 2 from `large_with_tail`.
    assert_eq!(frag.extent_size[7], 2);
    // 1 MiB extents (bucket 8): 1 from `mixed_large_and_small`.
    assert_eq!(frag.extent_size[8], 1);
    // `extra_extents`: only `mixed_large_and_small` (3 -> bucket 1) and `frag_small` (4 -> bucket 2).
    assert_eq!(frag.extra_extents.iter().sum::<u64>(), 2);
    assert_eq!(frag.extra_extents[1], 1);
    assert_eq!(frag.extra_extents[2], 1);
    assert_eq!(frag.max_extra_extents, 4);
    fs.close().await.expect("close failed");
}

#[fuchsia::test]
async fn test_posix_owner_lifecycle() {
    let mut test = FsckTest::new().await;

    let store_id = {
        let fs = test.filesystem();
        let root_volume = root_volume(fs.clone()).await.unwrap();
        let store = root_volume.new_volume("vol", NewChildStoreOptions::default()).await.unwrap();
        let store_id = store.store_object_id();
        let block_size = store.block_size().get() as i64;
        let root_dir_id = store.root_directory_object_id();
        let root_directory = Directory::open(&store, root_dir_id).await.expect("open failed");

        let (file, dir, symlink_id, temp_file) = {
            let mut transaction = store
                .new_transaction(
                    lock_keys![LockKey::object(store_id, root_dir_id)],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let file = root_directory.create_child_file(&mut transaction, "file").await.unwrap();
            let dir = root_directory.create_child_dir(&mut transaction, "dir").await.unwrap();
            let symlink_id = root_directory
                .create_symlink(&mut transaction, b"target", "symlink")
                .await
                .unwrap();
            let temp_file =
                root_directory.create_child_file(&mut transaction, "temp").await.unwrap();
            transaction.commit().await.unwrap();
            (file, dir, symlink_id, temp_file)
        };

        let set_owner = |object_id, uid, gid| {
            let store = &store;
            async move {
                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, object_id)],
                        Options::default(),
                    )
                    .await
                    .unwrap();
                store
                    .update_attributes(
                        &mut transaction,
                        object_id,
                        Some(&fio::MutableNodeAttributes { uid, gid, ..Default::default() }),
                        None,
                    )
                    .await
                    .unwrap();
                transaction.commit().await.unwrap();
            }
        };

        let mut buffer = file.allocate_buffer(block_size as usize).await;
        buffer.fill(0xab);

        // Exercise setting owner after initial allocation, growing allocated bytes while owned, and
        // chowning uid (leaving User(1000) with zero usage).
        file.write_or_append(Some(0), buffer.as_ref()).await.unwrap();
        file.flush().await.unwrap();
        set_owner(file.object_id(), Some(1000), Some(2000)).await;
        file.write_or_append(Some(block_size as u64), buffer.as_ref()).await.unwrap();
        file.flush().await.unwrap();
        set_owner(file.object_id(), Some(1001), None).await;

        // Assign owners to a directory and a symlink.
        set_owner(dir.object_id(), Some(1001), Some(2001)).await;
        set_owner(symlink_id, Some(1002), Some(2000)).await;

        // Populate and delete a file with distinct owners so its usage compacts back to None.
        set_owner(temp_file.object_id(), Some(3000), Some(3001)).await;
        temp_file.write_or_append(Some(0), buffer.as_ref()).await.unwrap();
        temp_file.flush().await.unwrap();
        let temp_file_id = temp_file.object_id();
        drop(temp_file);

        let mut transaction = root_directory
            .acquire_context_for_replace(None, "temp", true, &[])
            .await
            .unwrap()
            .transaction;
        directory::replace_child(&mut transaction, None, (&root_directory, "temp")).await.unwrap();
        transaction.commit().await.unwrap();
        fs.graveyard().queue_tombstone_object(store_id, temp_file_id);
        fs.graveyard().flush().await;
        fs.journal().force_compact().await.unwrap();

        for (owner, expected) in [
            (PosixOwner::User(1000), None),
            (PosixOwner::User(1001), Some(BytesAndNodes { bytes: 2 * block_size, nodes: 2 })),
            (PosixOwner::User(1002), Some(BytesAndNodes { bytes: 0, nodes: 1 })),
            (PosixOwner::Group(2000), Some(BytesAndNodes { bytes: 2 * block_size, nodes: 2 })),
            (PosixOwner::Group(2001), Some(BytesAndNodes { bytes: 0, nodes: 1 })),
            (PosixOwner::User(3000), None),
            (PosixOwner::Group(3001), None),
        ] {
            let found = store
                .tree()
                .find(&ObjectKey::posix_owner_usage(root_dir_id, owner))
                .await
                .unwrap()
                .map(|item| item.value);
            assert_eq!(found, expected.map(ObjectValue::BytesAndNodes), "owner {owner:?}");
        }

        store_id
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions { volume_store_id: Some(store_id), ..Default::default() })
        .await
        .expect("Fsck should succeed");
}

#[fuchsia::test]
async fn test_posix_owner_accounting() {
    let mut test = FsckTest::new().await;
    let oversized = (i64::MAX as u64) + 1;

    let (store_id, oversized_id) = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();
        let root_directory = Directory::open(&store, root_dir_id).await.expect("open failed");

        let mut transaction = store
            .new_transaction(lock_keys![LockKey::object(store_id, root_dir_id)], Options::default())
            .await
            .expect("new_transaction failed");

        let set_raw_owner = |transaction: &mut transaction::Transaction<'_>,
                             object_id,
                             uid,
                             gid,
                             allocated_size| {
            let mut mutation = transaction
                .get_object_mutation(store_id, ObjectKey::object(object_id))
                .unwrap()
                .clone();
            let ObjectValue::Object { attributes, .. } = &mut mutation.item.value else {
                panic!("Unexpected object type");
            };
            attributes.posix_attributes = Some(PosixAttributes { uid, gid, ..Default::default() });
            transaction.add(store_id, Mutation::ObjectStore(mutation));
            if allocated_size > 0 {
                transaction.add(
                    store_id,
                    Mutation::replace_or_insert_object(
                        ObjectKey::allocated_size(object_id),
                        ObjectValue::AllocatedSize(allocated_size),
                    ),
                );
            }
        };

        // Node with user and group owners but no usage tracking records on the root directory.
        let untracked_id = root_directory
            .create_child_file(&mut transaction, "untracked")
            .await
            .unwrap()
            .object_id();
        set_raw_owner(&mut transaction, untracked_id, 100, 200, 0);

        // Node with mismatched stored user/group usage, plus stale negative usage on an unused
        // group.
        let mismatched_id = root_directory
            .create_child_file(&mut transaction, "mismatched")
            .await
            .unwrap()
            .object_id();
        set_raw_owner(&mut transaction, mismatched_id, 101, 201, 0);

        // Node whose allocated_size overflows i64 usage accumulation (which suppresses the
        // inconsistency warning for those owners).
        let oversized_id = root_directory
            .create_child_file(&mut transaction, "oversized")
            .await
            .unwrap()
            .object_id();
        set_raw_owner(&mut transaction, oversized_id, 102, 203, oversized);

        for (owner, bytes, nodes) in [
            (PosixOwner::User(101), 4096, 3),
            (PosixOwner::User(102), 0, 1),
            (PosixOwner::Group(201), 0, 2),
            (PosixOwner::Group(202), -512, -1),
            (PosixOwner::Group(203), 0, 1),
        ] {
            transaction.merge_bytes_and_nodes(
                store_id,
                ObjectKey::posix_owner_usage(root_dir_id, owner),
                BytesAndNodes { bytes, nodes },
            );
        }
        transaction.commit().await.expect("commit failed");
        (store_id, oversized_id)
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_eq!(
        test.errors(),
        vec![
            FsckIssue::Warning(FsckWarning::PosixOwnerUsageInconsistent(
                store_id,
                PosixOwner::User(100),
                (0, 0),
                (0, 1),
            )),
            FsckIssue::Warning(FsckWarning::PosixOwnerUsageOverflow(
                store_id,
                PosixOwner::User(102),
                oversized_id,
                oversized,
            )),
            FsckIssue::Warning(FsckWarning::PosixOwnerUsageInconsistent(
                store_id,
                PosixOwner::Group(200),
                (0, 0),
                (0, 1),
            )),
            FsckIssue::Warning(FsckWarning::PosixOwnerUsageOverflow(
                store_id,
                PosixOwner::Group(203),
                oversized_id,
                oversized,
            )),
            FsckIssue::Warning(FsckWarning::PosixOwnerUsageInconsistent(
                store_id,
                PosixOwner::User(101),
                (4096, 3),
                (0, 1),
            )),
            FsckIssue::Warning(FsckWarning::PosixOwnerUsageInconsistent(
                store_id,
                PosixOwner::Group(201),
                (0, 2),
                (0, 1),
            )),
            FsckIssue::Warning(FsckWarning::PosixOwnerUsageInconsistent(
                store_id,
                PosixOwner::Group(202),
                (-512, -1),
                (0, 0),
            )),
            // Faking allocated_size without extents also reports AllocatedSizeMismatch.
            FsckIssue::Error(FsckError::AllocatedSizeMismatch(
                store_id,
                oversized_id,
                0,
                oversized,
            )),
        ]
    );
}

#[fuchsia::test]
async fn test_posix_owner_on_graveyard() {
    let mut test = FsckTest::new().await;

    let (store_id, graveyard_id) = {
        let fs = test.filesystem();
        let store = fs.root_store();
        let store_id = store.store_object_id();
        let graveyard_id = store.graveyard_directory_object_id();

        let mut transaction = store
            .new_transaction(
                lock_keys![LockKey::object(store_id, graveyard_id)],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::object(graveyard_id),
                ObjectValue::Object {
                    kind: ObjectKind::Graveyard,
                    attributes: ObjectAttributes {
                        posix_attributes: Some(PosixAttributes {
                            uid: 1000,
                            gid: 2000,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    legacy_allocated_size: 0,
                },
            ),
        );
        transaction.commit().await.expect("commit failed");
        (store_id, graveyard_id)
    };

    test.remount().await.expect("remount failed");
    test.run(TestOptions::default()).await.expect_err("Fsck should fail");
    assert_eq!(
        test.errors(),
        vec![
            FsckIssue::Error(FsckError::PosixOwnerOnGraveyard(
                store_id,
                PosixOwner::User(1000),
                graveyard_id,
            )),
            FsckIssue::Error(FsckError::PosixOwnerOnGraveyard(
                store_id,
                PosixOwner::Group(2000),
                graveyard_id,
            )),
        ]
    );
}

#[fuchsia::test]
async fn test_repair_warnings_posix_owner_usage() {
    let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());
    let device = DeviceHolder::new(FakeDevice::new(8192, 512));
    let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
    let (store_id, root_dir_id) = {
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_volume
            .new_volume(
                "starnix_vol",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()) },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");
        let store_id = store.store_object_id();
        let root_dir_id = store.root_directory_object_id();
        let root_dir = Directory::open(&store, root_dir_id).await.expect("open root failed");

        // Create and populate a file so it has real allocated bytes before stamping
        // `posix_attributes` directly onto its object record (bypassing `update_quota_usage`).
        let mut transaction = store
            .new_transaction(lock_keys![LockKey::object(store_id, root_dir_id)], Options::default())
            .await
            .expect("new_txn");
        let handle = root_dir.create_child_file(&mut transaction, "owned").await.unwrap();
        let file_id = handle.object_id();
        transaction.commit().await.expect("commit failed");

        let mut buf = handle.allocate_buffer(4096).await;
        buf.fill(0xab);
        handle.write_or_append(Some(0), buf.as_ref()).await.unwrap();
        drop(buf);
        drop(handle);

        // Simulate a pre-migration volume: an owned 4 KiB file with no PosixOwner usage records,
        // plus a stale negative PosixOwner::Group record from a post-upgrade deletion of an
        // untracked node.
        let mut transaction = store
            .new_transaction(lock_keys![LockKey::object(store_id, file_id)], Options::default())
            .await
            .expect("new_txn");
        let mut item = store.tree().find(&ObjectKey::object(file_id)).await.unwrap().unwrap();
        let ObjectValue::Object { attributes, .. } = &mut item.value else {
            panic!("Unexpected object value");
        };
        attributes.posix_attributes =
            Some(PosixAttributes { uid: 1000, gid: 2000, ..Default::default() });
        transaction.add(store_id, Mutation::replace_or_insert_object(item.key, item.value));
        transaction.merge_bytes_and_nodes(
            store_id,
            ObjectKey::posix_owner_usage(root_dir_id, PosixOwner::Group(9999)),
            BytesAndNodes { bytes: -4096, nodes: -1 },
        );
        transaction.commit().await.expect("commit failed");
        (store_id, root_dir_id)
    };
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;

    device.reopen(false);
    let writable_fs = FxFilesystem::open(device).await.expect("open writable_fs failed");
    let fail_on_warning_options = FsckOptions { fail_on_warning: true, ..Default::default() };
    fsck_volume_with_options(
        writable_fs.as_ref(),
        &fail_on_warning_options,
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect_err("expected fsck warnings before migration repair");

    let store = writable_fs.object_manager().store(store_id).unwrap();
    assert!(store.is_locked());
    let result = fsck_volume_with_options(
        writable_fs.as_ref(),
        &FsckOptions::default(),
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("fsck_volume failed");
    repair_warnings(&store, Some(crypt.clone()), &result.warnings).await;
    assert!(store.is_locked());

    // Subsequent fsck with fail_on_warning must pass cleanly.
    fsck_volume_with_options(
        writable_fs.as_ref(),
        &fail_on_warning_options,
        store_id,
        Some(crypt.clone()),
    )
    .await
    .expect("expected fsck to pass after PosixOwner repair");

    // Unlock so we can inspect the repaired usage records in the tree.
    store.unlock(crypt).await.expect("unlock failed");
    for (owner, expected) in [
        (PosixOwner::User(1000), Some(BytesAndNodes { bytes: 4096, nodes: 1 })),
        (PosixOwner::Group(2000), Some(BytesAndNodes { bytes: 4096, nodes: 1 })),
        (PosixOwner::Group(9999), None),
    ] {
        assert_eq!(
            store
                .tree()
                .find(&ObjectKey::posix_owner_usage(root_dir_id, owner))
                .await
                .unwrap()
                .map(|i| i.value),
            expected.map(ObjectValue::BytesAndNodes),
            "owner {owner:?}"
        );
    }

    drop(store);
    writable_fs.close().await.expect("close writable_fs failed");
}

#[fuchsia::test]
async fn test_fsck_result_record_inspect() {
    fn get_uint(node: &DiagnosticsHierarchy, name: &str) -> u64 {
        match node.get_property(name) {
            Some(Property::Uint(_, val)) => *val,
            other => panic!("Unexpected property {name}: {other:?}"),
        }
    }

    fn assert_exp_histogram(
        node: &DiagnosticsHierarchy,
        name: &str,
        expected_floor: u64,
        expected_initial_step: u64,
        expected_step_multiplier: u64,
        expected_slots: &[u64; NUM_FRAGMENTATION_HISTOGRAM_SLOTS],
    ) {
        let Some(Property::UintArray(_, content)) = node.get_property(name) else {
            panic!("Missing or wrong-type UintArray property {name}");
        };
        let ArrayContent::ExponentialHistogram(hist) = content else {
            panic!("Expected ExponentialHistogram for {name}, got {content:?}");
        };
        assert_eq!(hist.floor, expected_floor, "{name} floor");
        assert_eq!(hist.initial_step, expected_initial_step, "{name} initial_step");
        assert_eq!(hist.step_multiplier, expected_step_multiplier, "{name} step_multiplier");
        // 1 underflow + 11 regular buckets + 1 overflow = 13 buckets.
        assert_eq!(hist.size, NUM_FRAGMENTATION_HISTOGRAM_SLOTS + 1, "{name} size");
        let raw = content.raw_values();
        assert_eq!(raw[0], 0, "{name} underflow bucket must be 0");
        assert_eq!(&raw[1..], expected_slots, "{name} bucket counts");
    }

    let extent_size = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let extra_extents = [12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1];
    let free_space = [0, 3, 0, 5, 0, 7, 0, 9, 0, 11, 0, 13];
    let result = FsckResult {
        fragmentation: FragmentationStats {
            extent_size,
            extra_extents,
            free_space,
            max_extra_extents: 42,
            graveyard_objects: 3,
            graveyard_extents: 9,
        },
        warnings: vec![
            FsckWarning::LimitForNonExistentStore(100, 4096),
            FsckWarning::LimitForNonExistentStore(101, 8192),
        ],
    };

    let inspector = Inspector::default();
    record_fsck_inspect(inspector.root(), result.warnings.len() as u64, &result.fragmentation);
    let hierarchy = read_inspect(&inspector).await.expect("read_inspect failed");
    assert_eq!(get_uint(&hierarchy, "warnings"), 2);

    let frag = hierarchy.get_child("fragmentation").expect("missing fragmentation child");
    assert_exp_histogram(
        frag,
        "extent_size",
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.floor,
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.initial_step,
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.step_multiplier,
        &extent_size,
    );
    assert_exp_histogram(
        frag,
        "extra_extents",
        FRAGMENTATION_COUNT_HISTOGRAM_PARAMS.floor,
        FRAGMENTATION_COUNT_HISTOGRAM_PARAMS.initial_step,
        FRAGMENTATION_COUNT_HISTOGRAM_PARAMS.step_multiplier,
        &extra_extents,
    );
    assert_exp_histogram(
        frag,
        "free_space",
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.floor,
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.initial_step,
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.step_multiplier,
        &free_space,
    );
    assert_eq!(get_uint(frag, "max_extra_extents"), 42);
    assert_eq!(get_uint(frag, "graveyard_objects"), 3);
    assert_eq!(get_uint(frag, "graveyard_extents"), 9);

    // Cross-check boundary values between `FragmentationStats` bucket helpers and direct Inspect
    // exponential histogram insertion so bucket definitions cannot drift.
    let mut size_expected = [0u64; NUM_FRAGMENTATION_HISTOGRAM_SLOTS];
    let mut count_expected = [0u64; NUM_FRAGMENTATION_HISTOGRAM_SLOTS];
    let boundary_inspector = Inspector::default();
    let size_hist = boundary_inspector
        .root()
        .create_uint_exponential_histogram("size", FRAGMENTATION_SIZE_HISTOGRAM_PARAMS);
    let count_hist = boundary_inspector
        .root()
        .create_uint_exponential_histogram("count", FRAGMENTATION_COUNT_HISTOGRAM_PARAMS);
    for size in [0u64, 4096, 8191, 8192, 16383, 16384, 4 * 1024 * 1024, 8 * 1024 * 1024, 1 << 25] {
        size_expected[FragmentationStats::get_histogram_bucket_for_size(size)] += 1;
        size_hist.insert(size);
    }
    for count in [0u64, 1, 2, 3, 4, 7, 8, 1024, 2047, 2048, 10000] {
        count_expected[FragmentationStats::get_histogram_bucket_for_count(count)] += 1;
        count_hist.insert(count);
    }
    boundary_inspector.root().record(size_hist);
    boundary_inspector.root().record(count_hist);
    let boundary_hierarchy = read_inspect(&boundary_inspector).await.expect("read_inspect failed");
    assert_exp_histogram(
        &boundary_hierarchy,
        "size",
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.floor,
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.initial_step,
        FRAGMENTATION_SIZE_HISTOGRAM_PARAMS.step_multiplier,
        &size_expected,
    );
    assert_exp_histogram(
        &boundary_hierarchy,
        "count",
        FRAGMENTATION_COUNT_HISTOGRAM_PARAMS.floor,
        FRAGMENTATION_COUNT_HISTOGRAM_PARAMS.initial_step,
        FRAGMENTATION_COUNT_HISTOGRAM_PARAMS.step_multiplier,
        &count_expected,
    );
}

#[fuchsia::test]
async fn test_fsck_before_open_with_callbacks() {
    let mut test = FsckTest::new().await;
    let fs = test.filesystem.take().unwrap();
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;
    device.reopen(false);

    // Healthy filesystem invokes `on_result` with populated fragmentation stats and 0 warnings.
    let captured = Arc::new(Mutex::new(None::<(FragmentationStats, usize)>));
    let captured_clone = captured.clone();
    let fs = FxFilesystemBuilder::new()
        .fsck_before_open_with_callbacks(FsckIssue::log, move |result| {
            *captured_clone.lock() = Some((result.fragmentation.clone(), result.warnings.len()));
        })
        .open(device)
        .await
        .expect("open should succeed on healthy fs");
    let (frag, warnings) = captured.lock().take().expect("on_result should have been called");
    assert_eq!(warnings, 0);
    assert!(frag.free_space.iter().sum::<u64>() > 0);

    // Corrupt the filesystem and verify `on_error` fires while `on_result` does not.
    {
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let end = fs.block_size().align_down(TEST_DEVICE_BLOCK_SIZE * TEST_DEVICE_BLOCK_COUNT);
        fs.allocator()
            .mark_allocated(&mut transaction, 4, end - fs.block_size()..end)
            .expect("mark_allocated failed");
        transaction.commit().await.expect("commit failed");
    }
    fs.close().await.expect("close failed");
    let device = fs.take_device().await;
    device.reopen(false);

    let error_count = Arc::new(AtomicUsize::new(0));
    let error_count_clone = error_count.clone();
    let result_called = Arc::new(AtomicUsize::new(0));
    let result_called_clone = result_called.clone();
    let _ = FxFilesystemBuilder::new()
        .fsck_before_open_with_callbacks(
            move |issue| {
                if issue.is_error() {
                    error_count_clone.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |_| {
                result_called_clone.fetch_add(1, Ordering::Relaxed);
            },
        )
        .open(device)
        .await
        .map(|_| ())
        .expect_err("open should fail on corrupt fs");
    assert_eq!(error_count.load(Ordering::Relaxed), 1);
    assert_eq!(result_called.load(Ordering::Relaxed), 0);
}
