// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Tests fxfs compatibility with inline encryption using a software-based crypto implementation.

#[cfg(test)]
mod tests {
    use crate::component::new_block_client;
    use crate::file::FxFile;
    use crate::fuchsia::RemoteCrypt;
    use crate::fuchsia::volume::{FxVolume, MemoryPressureConfig};
    use fidl_fuchsia_fxfs::{CryptMarker, KeyPurpose};
    use fidl_fuchsia_hardware_inlineencryption::DeviceMarker;
    use fidl_fuchsia_io as fio;
    use fuchsia_async::{Scope, Task};
    use fxfs::errors::FxfsError;
    use fxfs::filesystem::{FxFilesystemBuilder, OpenFxFilesystem};
    use fxfs::fsck::errors::{FsckError, FsckIssue};
    use fxfs::fsck::{FsckOptions, fsck_volume_with_options, fsck_with_options};
    use fxfs::lock_keys;
    use fxfs::object_handle::{ObjectHandle, WriteObjectHandle};
    use fxfs::object_store::directory::{Directory, replace_child};
    use fxfs::object_store::transaction::{LockKey, Mutation, Options};
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{
        EncryptionKeys, FSCRYPT_KEY_ID, HandleOptions, NewChildStoreOptions, ObjectKey,
        ObjectStore, ObjectValue, StoreOptions,
    };
    use fxfs_crypto::{Crypt, EncryptionKey};
    use refaults_vmo::PageFaultCounter;
    use std::sync::{Arc, Mutex, Weak};
    use storage_device::DeviceHolder;
    use storage_device::block_device::BlockDevice;
    use test_vmo_backed_block_server::VmoBackedServer;
    use vfs::node::Node;

    const TEST_UUID: [u8; 16] =
        [73, 142, 230, 48, 132, 165, 68, 97, 141, 247, 22, 242, 153, 171, 153, 38];

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;

    struct TestFixture {
        block_server: Arc<VmoBackedServer>,
        filesystem: OpenFxFilesystem,
    }

    impl TestFixture {
        async fn new(inline_crypto_enabled: bool, barriers_enabled: bool) -> Self {
            let block_server = Arc::new(
                VmoBackedServer::new(393216, TEST_DEVICE_BLOCK_SIZE, &[])
                    .expect("Failed to create VmoBackedServer"),
            );

            let filesystem = FxFilesystemBuilder::new()
                .inline_crypto_enabled(inline_crypto_enabled)
                .barriers_enabled(barriers_enabled)
                .format(DeviceHolder::new(
                    BlockDevice::new(
                        new_block_client(block_server.connect())
                            .await
                            .expect("failed to create new block client"),
                        false,
                    )
                    .await
                    .expect("failed to create block device"),
                ))
                .await
                .expect("failed to format filesystem");

            Self { block_server, filesystem }
        }

        // Default is to have inline encryption and barriers enabled
        async fn new_default() -> Self {
            Self::new(true, true).await
        }

        async fn create_vol_with_starnix_crypt(
            &mut self,
            name: &str,
        ) -> (Arc<ObjectStore>, Arc<starnix_crypt::CryptService>) {
            let block_server_clone = self.block_server.clone();
            let (insecure_inline_crypto_proxy, server) =
                fidl::endpoints::create_sync_proxy::<DeviceMarker>();
            Task::spawn(async move {
                block_server_clone
                    .connect_insecure_inline_encryption_server(
                        server.into_channel().into(),
                        TEST_UUID,
                    )
                    .await;
            })
            .detach();

            let raw_data_key = vec![0u8; 32];
            let raw_metadata_key = vec![0u8; 32];
            let crypt_service = Arc::new(starnix_crypt::CryptService::new(
                &raw_metadata_key,
                &raw_data_key,
                Some(insecure_inline_crypto_proxy),
            ));
            crypt_service.set_uuid(TEST_UUID);
            let crypt_service_clone = crypt_service.clone();
            let (crypt_client, crypt_server) = fidl::endpoints::create_endpoints::<CryptMarker>();
            Task::spawn(async move {
                crypt_service_clone
                    .handle_connection(crypt_server.into_stream())
                    .await
                    .expect("CryptService failed");
            })
            .detach();

            let crypt =
                Arc::new(RemoteCrypt::new_with_device(crypt_client, self.filesystem.device()));
            let root_volume =
                root_volume(self.filesystem.clone()).await.expect("root_volume failed");
            let vol = root_volume
                .new_volume(
                    name,
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                            ..StoreOptions::default()
                        },
                        ..NewChildStoreOptions::default()
                    },
                )
                .await
                .expect("new_volume failed");

            (vol, crypt_service)
        }

        async fn create_vol_with_fxfs_crypt(&self, name: &str) -> Arc<ObjectStore> {
            let crypt_service = Arc::new(fxfs_crypt::CryptService::new());
            crypt_service
                .add_wrapping_key(0, fxfs_insecure_crypto::DATA_KEY.to_vec())
                .expect("add_wrapping_key failed");
            crypt_service
                .add_wrapping_key(1, fxfs_insecure_crypto::METADATA_KEY.to_vec())
                .expect("add_wrapping_key failed");
            crypt_service.set_active_key(KeyPurpose::Data, 0).expect("set_active_key failed");
            crypt_service.set_active_key(KeyPurpose::Metadata, 1).expect("set_active_key failed");

            let (crypt_client, crypt_server) = fidl::endpoints::create_endpoints::<CryptMarker>();
            Task::spawn(async move {
                crypt_service
                    .handle_request(fxfs_crypt::Services::Crypt(crypt_server.into_stream()))
                    .await
                    .expect("CryptService failed");
            })
            .detach();

            let crypt =
                Arc::new(RemoteCrypt::new_with_device(crypt_client, self.filesystem.device()));
            let root_volume =
                root_volume(self.filesystem.clone()).await.expect("root_volume failed");
            root_volume
                .new_volume(
                    name,
                    NewChildStoreOptions {
                        options: StoreOptions {
                            crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                            ..StoreOptions::default()
                        },
                        ..NewChildStoreOptions::default()
                    },
                )
                .await
                .expect("new_volume failed")
        }

        fn take_filesystem(self) -> OpenFxFilesystem {
            self.filesystem
        }

        async fn close(self) {
            self.filesystem.close().await.expect("close failed");
        }
    }

    #[fuchsia::test]
    async fn test_write_and_read_inline_encrypted_files() {
        let mut fixture = TestFixture::new_default().await;

        // Use Starnix CryptService which supports creating and storing keys in the format expected
        // for inline encryption.
        let (starnix_vol, crypt_service) = fixture.create_vol_with_starnix_crypt("starnix").await;

        let starnix_vol_root_dir =
            Directory::open(&starnix_vol, starnix_vol.root_directory_object_id())
                .await
                .expect("open failed");

        // Create a directory that has a wrapping key identifier.
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    starnix_vol.store_object_id(),
                    starnix_vol.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir = starnix_vol_root_dir
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("transaction commit failed");
        // `crypt_service` uses the (sync) crypt proxy to add wrapping keys. Wrap this with
        // `fuchsia_async::unblock` so that the test thread will not block on this operation.
        let key_identifier = fuchsia_async::unblock(move || {
            crypt_service.add_wrapping_key(&[0xab; 32], 0).expect("add_wrapping_key failed")
        })
        .await;
        let transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new transaction failed");
        dir.update_attributes(
            transaction,
            Some(&fio::MutableNodeAttributes {
                encryption_policy: Some(fio::FscryptPolicy {
                    key_identifier: Some(key_identifier),
                    flags: Some(
                        fio::FscryptPolicyFlags::PAD_16 | fio::FscryptPolicyFlags::IV_INO_LBLK_32,
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            0,
            None,
        )
        .await
        .expect("update attributes failed");

        // Files created within this directory will have wrapped key of type `FscryptInoLblk32File`.
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = dir
            .create_child_file(&mut transaction, "file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Write and read using inline encryption
        let block_size = handle.block_size().get() as usize;
        let mut buf = handle.allocate_buffer(block_size).await;
        buf.fill(0xaa);
        handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        let mut buf = handle.allocate_buffer(block_size).await;
        handle.read_aligned(0, buf.as_mut()).await.expect("read failed");
        assert_eq!(buf.to_vec(), vec![0xaa; block_size]);

        // If the keyslots are removed, reading from and writing to the file should now fail.
        // Cheat: Only one keyslot was programmed in this test, and VmoBackedServer programs keys to
        // the next available keyslot. The keyslot that we want to evict is 0.
        fixture.block_server.evict_key_slot(0).expect("evict_key_slot failed");

        let mut buf = handle.allocate_buffer(block_size).await;
        handle.read_aligned(0, buf.as_mut()).await.expect_err("read passed unexpectedly");

        // Write with an aligned buffer to avoid reading from vmo when creating a new aligned
        // buffer. We already know that reading from vmo will fail, we want to check that writing
        // fails as well.
        let mut buf = handle.allocate_buffer(block_size).await;
        buf.fill(0xcc);
        handle.write_or_append(Some(0), buf.as_ref()).await.expect_err("write passed unexpectedly");

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_multiple_volume_different_crypt_services() {
        let mut fixture = TestFixture::new_default().await;

        let (starnix_vol, starnix_crypt_service) =
            fixture.create_vol_with_starnix_crypt("starnix").await;
        // Note that fxfs crypt service does not support creating key of type `FscryptInoLblk32File`
        let vol_with_fxfs_crypt = fixture.create_vol_with_fxfs_crypt("vol").await;

        // (1) Test write and read from file in volume with Starnix crypt service
        let starnix_vol_root_dir =
            Directory::open(&starnix_vol, starnix_vol.root_directory_object_id())
                .await
                .expect("open failed");
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    starnix_vol.store_object_id(),
                    starnix_vol.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir = starnix_vol_root_dir
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("transaction commit failed");
        let key_identifier = fuchsia_async::unblock(move || {
            starnix_crypt_service.add_wrapping_key(&[0xab; 32], 0).expect("add_wrapping_key failed")
        })
        .await;
        let transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new transaction failed");
        dir.update_attributes(
            transaction,
            Some(&fio::MutableNodeAttributes {
                encryption_policy: Some(fio::FscryptPolicy {
                    key_identifier: Some(key_identifier),
                    flags: Some(
                        fio::FscryptPolicyFlags::PAD_16 | fio::FscryptPolicyFlags::IV_INO_LBLK_32,
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            0,
            None,
        )
        .await
        .expect("update attributes failed");
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = dir
            .create_child_file(&mut transaction, "file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Write and read using inline encryption
        let block_size = handle.block_size().get() as usize;
        let mut buf = handle.allocate_buffer(block_size).await;
        buf.fill(0xaa);
        handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        let mut buf = handle.allocate_buffer(block_size).await;
        handle.read_aligned(0, buf.as_mut()).await.expect("read failed");
        assert_eq!(buf.to_vec(), vec![0xaa; block_size]);

        // (2) Test write and read from file in volume with fxfs crypt service
        let vol_with_fxfs_crypt_root_dir =
            Directory::open(&vol_with_fxfs_crypt, vol_with_fxfs_crypt.root_directory_object_id())
                .await
                .expect("open failed");
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    vol_with_fxfs_crypt.store_object_id(),
                    vol_with_fxfs_crypt.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir = vol_with_fxfs_crypt_root_dir
            .create_child_dir(&mut transaction, "dir1")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("transaction commit failed");
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(vol_with_fxfs_crypt.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = dir
            .create_child_file(&mut transaction, "file1")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        // Write and read non-inline encrypted files
        let block_size = handle.block_size().get() as usize;
        let mut buf = handle.allocate_buffer(block_size).await;
        buf.fill(0xbb);
        handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        let mut buf = handle.allocate_buffer(block_size).await;
        handle.read_aligned(0, buf.as_mut()).await.expect("read failed");
        assert_eq!(buf.to_vec(), vec![0xbb; block_size]);

        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_get_attribute_of_inline_encrypted_files() {
        let mut fixture = TestFixture::new_default().await;
        {
            // Use Starnix CryptService which supports creating and storing keys in the format
            // expected for inline encryption.
            let (starnix_vol, crypt_service) =
                fixture.create_vol_with_starnix_crypt("starnix").await;

            let starnix_vol_root_dir =
                Directory::open(&starnix_vol, starnix_vol.root_directory_object_id())
                    .await
                    .expect("open failed");

            // Create a directory that has a wrapping key identifier.
            let mut transaction = fixture
                .filesystem
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(
                        starnix_vol.store_object_id(),
                        starnix_vol.root_directory_object_id()
                    )],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let dir = starnix_vol_root_dir
                .create_child_dir(&mut transaction, "dir")
                .await
                .expect("create_child_dir failed");
            transaction.commit().await.expect("transaction commit failed");
            // `crypt_service` uses the (sync) crypt proxy to add wrapping keys. Wrap this with
            // `fuchsia_async::unblock` so that the test thread will not block on this operation.
            let key_identifier = fuchsia_async::unblock(move || {
                crypt_service.add_wrapping_key(&[0xab; 32], 0).expect("add_wrapping_key failed")
            })
            .await;
            let transaction = fixture
                .filesystem
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new transaction failed");
            dir.update_attributes(
                transaction,
                Some(&fio::MutableNodeAttributes {
                    encryption_policy: Some(fio::FscryptPolicy {
                        key_identifier: Some(key_identifier),
                        flags: Some(
                            fio::FscryptPolicyFlags::PAD_16
                                | fio::FscryptPolicyFlags::IV_INO_LBLK_32,
                        ),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                0,
                None,
            )
            .await
            .expect("update attributes failed");

            let mut transaction = fixture
                .filesystem
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let file_object = dir
                .create_child_file(&mut transaction, "file")
                .await
                .expect("create_child_file failed");
            transaction.commit().await.expect("commit failed");

            let vol = Arc::new(
                FxVolume::new(
                    Weak::new(),
                    starnix_vol.clone(),
                    starnix_vol.store_object_id(),
                    "starnix-vol".to_owned(),
                    Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                    MemoryPressureConfig::default(),
                )
                .expect("FxVolume::new failed"),
            );
            let file = FxFile::new(
                ObjectStore::open_object(&vol, file_object.object_id(), HandleOptions::default())
                    .await
                    .expect("open_object failed"),
            );
            let attributes = file
                .get_attributes(fio::NodeAttributesQuery::ENCRYPTION_POLICY)
                .await
                .expect("get_attributes failed");
            assert_eq!(
                attributes.mutable_attributes.encryption_policy.and_then(|p| p.key_identifier),
                Some(key_identifier)
            );
        }
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_write_to_inline_encrypted_file_fails_without_barriers() {
        // Create inline encrypted file and write to it when barriers are enabled.
        let mut fixture = TestFixture::new_default().await;

        let (starnix_vol, crypt_service) = fixture.create_vol_with_starnix_crypt("starnix").await;

        let starnix_vol_root_dir =
            Directory::open(&starnix_vol, starnix_vol.root_directory_object_id())
                .await
                .expect("open failed");
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(
                    starnix_vol.store_object_id(),
                    starnix_vol.root_directory_object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let dir = starnix_vol_root_dir
            .create_child_dir(&mut transaction, "dir")
            .await
            .expect("create_child_dir failed");
        transaction.commit().await.expect("transaction commit failed");
        let crypt_service_clone = crypt_service.clone();
        let key_identifier = fuchsia_async::unblock(move || {
            crypt_service_clone.add_wrapping_key(&[0xab; 32], 0).expect("add_wrapping_key failed")
        })
        .await;
        let transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new transaction failed");
        dir.update_attributes(
            transaction,
            Some(&fio::MutableNodeAttributes {
                encryption_policy: Some(fio::FscryptPolicy {
                    key_identifier: Some(key_identifier),
                    flags: Some(
                        fio::FscryptPolicyFlags::PAD_16 | fio::FscryptPolicyFlags::IV_INO_LBLK_32,
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            0,
            None,
        )
        .await
        .expect("update attributes failed");

        // Create an inline encrypted file.
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(starnix_vol.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let handle = dir
            .create_child_file(&mut transaction, "file")
            .await
            .expect("create_child_file failed");
        transaction.commit().await.expect("commit failed");

        let block_size = handle.block_size().get() as usize;
        let mut buf = handle.allocate_buffer(block_size).await;
        buf.fill(0xaa);
        handle.write_or_append(Some(0), buf.as_ref()).await.expect("write failed");

        let mut buf = handle.allocate_buffer(block_size).await;
        handle.read_aligned(0, buf.as_mut()).await.expect("read failed");
        assert_eq!(buf.to_vec(), vec![0xaa; block_size]);

        // Reopen filesystem and unlock existing inline encrypted volume.
        let block_server = fixture.block_server.clone();
        let fs = fixture.take_filesystem();
        fs.close().await.expect("close failed");
        // Opening filesystem with `inline_crypto_enabled` but barriers not enabled should fail.
        let device = DeviceHolder::new(
            BlockDevice::new(
                new_block_client(block_server.clone().connect())
                    .await
                    .expect("failed to create new block client"),
                false,
            )
            .await
            .expect("failed to create block device"),
        );
        assert!(
            FxFilesystemBuilder::new()
                .inline_crypto_enabled(true)
                .barriers_enabled(false)
                .open(device)
                .await
                .is_err(),
            "Barriers must be enabled if intending to using inline crypto"
        );
        // Even though this is not recommended, users could set `inline_crypto_enabled` to false
        // with barriers disabled, and attempt to read/write to the inline encrypted file. We expect
        // this to fail.
        let device = DeviceHolder::new(
            BlockDevice::new(
                new_block_client(block_server.connect())
                    .await
                    .expect("failed to create new block client"),
                false,
            )
            .await
            .expect("failed to create block device"),
        );
        let fs = FxFilesystemBuilder::new()
            .inline_crypto_enabled(false)
            .barriers_enabled(false)
            .open(device)
            .await
            .expect("open failed");
        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let (crypt_client, crypt_server) = fidl::endpoints::create_endpoints::<CryptMarker>();
        Task::spawn(async move {
            crypt_service
                .handle_connection(crypt_server.into_stream())
                .await
                .expect("CryptService failed");
        })
        .detach();
        let crypt = Arc::new(RemoteCrypt::new_with_device(crypt_client, fs.device()));
        let store = root_volume
            .volume(
                "starnix",
                StoreOptions {
                    crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                    ..StoreOptions::default()
                },
            )
            .await
            .expect("opening volume failed");

        let vol = Arc::new(
            FxVolume::new(
                Weak::new(),
                store.clone(),
                store.store_object_id(),
                "starnix-vol".to_owned(),
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .expect("FxVolume::new failed"),
        );
        let root_dir = Directory::open(&store, store.root_directory_object_id())
            .await
            .expect("open root dir failed");
        let (dir_id, _, _) =
            root_dir.lookup("dir").await.expect("lookup dir failed").expect("dir not found");
        let dir = Directory::open(&store, dir_id).await.expect("open dir failed");
        let (file_id, _, _) =
            dir.lookup("file").await.expect("lookup file failed").expect("file not found");
        let file = ObjectStore::open_object(&vol, file_id, HandleOptions::default())
            .await
            .expect("open_object failed");

        let block_size = file.block_size().get() as usize;
        let mut buf = file.allocate_buffer(block_size).await;
        buf.fill(0xbb);
        file.write_or_append(Some(0), buf.as_ref())
            .await
            .expect_err("write passed unexpectedly without barriers");

        let mut buf = file.allocate_buffer(block_size).await;
        file.read_aligned(0, buf.as_mut())
            .await
            .expect_err("read passed unexpectedly without barriers");

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_hctr2_ino_lblk64_directory_end_to_end() {
        let mut fixture = TestFixture::new_default().await;
        let (starnix_vol, crypt_service) = fixture.create_vol_with_starnix_crypt("starnix").await;
        let store_id = starnix_vol.store_object_id();
        let root_id = starnix_vol.root_directory_object_id();
        let root_dir = Directory::open(&starnix_vol, root_id).await.expect("open root failed");

        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(lock_keys![LockKey::object(store_id, root_id)], Options::default())
            .await
            .expect("new_transaction failed");
        let hctr2_dir =
            root_dir.create_child_dir(&mut transaction, "hctr2").await.expect("create hctr2 dir");
        let cts_dir =
            root_dir.create_child_dir(&mut transaction, "cts").await.expect("create cts dir");
        transaction.commit().await.expect("commit failed");

        let raw_key = [0xcd; 32];
        let crypt_for_add = crypt_service.clone();
        let key_id = fuchsia_async::unblock(move || {
            crypt_for_add.add_wrapping_key(&raw_key, 0).expect("add_wrapping_key failed")
        })
        .await;

        let lblk64_flags =
            fio::FscryptPolicyFlags::PAD_16 | fio::FscryptPolicyFlags::IV_INO_LBLK_64;
        let hctr2_policy = fio::FscryptPolicy {
            key_identifier: Some(key_id),
            flags: Some(lblk64_flags),
            filenames_mode: Some(fio::FscryptFilenamesMode::Aes256Hctr2),
            ..Default::default()
        };
        let cts_policy = fio::FscryptPolicy {
            key_identifier: Some(key_id),
            flags: Some(lblk64_flags),
            filenames_mode: Some(fio::FscryptFilenamesMode::Aes256Cts),
            ..Default::default()
        };
        for (dir, policy) in [(&hctr2_dir, &hctr2_policy), (&cts_dir, &cts_policy)] {
            let transaction = fixture
                .filesystem
                .root_store()
                .new_transaction(
                    lock_keys![LockKey::object(store_id, dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            dir.update_attributes(
                transaction,
                Some(&fio::MutableNodeAttributes {
                    encryption_policy: Some(policy.clone()),
                    ..Default::default()
                }),
                0,
                None,
            )
            .await
            .expect("update_attributes failed");
        }

        // Create child directory, regular file, and symlink inside the HCTR2 directory.
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(store_id, hctr2_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let subdir = hctr2_dir
            .create_child_dir(&mut transaction, "subdir")
            .await
            .expect("create subdir failed");
        let file_handle = hctr2_dir
            .create_child_file(&mut transaction, "file.txt")
            .await
            .expect("create file failed");
        let symlink_id = hctr2_dir
            .create_symlink(&mut transaction, b"some/target/path", "link")
            .await
            .expect("create symlink failed");
        transaction.commit().await.expect("commit failed");

        let block_size = file_handle.block_size().get() as usize;
        let mut write_buf = file_handle.allocate_buffer(block_size).await;
        write_buf.fill(0x5c);
        file_handle.write_or_append(Some(0), write_buf.as_ref()).await.expect("write failed");

        // Regular files inside an HCTR2 directory report Aes256Hctr2 when inline-encrypted.
        let vol = Arc::new(
            FxVolume::new(
                Weak::new(),
                starnix_vol.clone(),
                store_id,
                "starnix-vol".to_owned(),
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .expect("FxVolume::new failed"),
        );
        let fx_file = FxFile::new(
            ObjectStore::open_object(&vol, file_handle.object_id(), HandleOptions::default())
                .await
                .expect("open_object failed"),
        );
        let file_attrs = fx_file
            .get_attributes(fio::NodeAttributesQuery::ENCRYPTION_POLICY)
            .await
            .expect("get_attributes failed");
        assert_eq!(file_attrs.mutable_attributes.encryption_policy, Some(hctr2_policy.clone()));

        // Cross-mode rename between HCTR2 and CTS directories sharing a key is rejected.
        let mut transaction = fixture
            .filesystem
            .root_store()
            .new_transaction(
                lock_keys![
                    LockKey::object(store_id, hctr2_dir.object_id()),
                    LockKey::object(store_id, cts_dir.object_id()),
                    LockKey::object(store_id, file_handle.object_id()),
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        assert_eq!(
            replace_child(
                &mut transaction,
                Some((&hctr2_dir, b"file.txt")),
                (&cts_dir, b"file.txt"),
            )
            .await
            .expect_err("cross-mode rename must fail")
            .downcast::<FxfsError>()
            .expect("expected FxfsError"),
            FxfsError::InconsistentEncryptionPolicy
        );
        drop(transaction);

        // Reopen with a fresh RemoteCrypt connection to force key unwrap from disk.
        let hctr2_dir_id = hctr2_dir.object_id();
        let subdir_id = subdir.object_id();
        let file_id = file_handle.object_id();
        let block_server = fixture.block_server.clone();
        drop(write_buf);
        drop((fx_file, vol, file_handle, subdir, hctr2_dir, cts_dir, root_dir, starnix_vol));
        fixture.take_filesystem().close().await.expect("close failed");

        let device = DeviceHolder::new(
            BlockDevice::new(
                new_block_client(block_server.connect()).await.expect("new_block_client failed"),
                false,
            )
            .await
            .expect("BlockDevice::new failed"),
        );
        let fs = FxFilesystemBuilder::new()
            .inline_crypto_enabled(true)
            .barriers_enabled(true)
            .open(device)
            .await
            .expect("reopen failed");
        let scope = Scope::new();
        let (crypt_client, crypt_server) = fidl::endpoints::create_endpoints::<CryptMarker>();
        let crypt_for_serve = crypt_service.clone();
        scope.spawn(async move {
            let _ = crypt_for_serve.handle_connection(crypt_server.into_stream()).await;
        });
        let crypt = Arc::new(RemoteCrypt::new_with_device(crypt_client, fs.device()));
        let store = root_volume(fs.clone())
            .await
            .expect("root_volume failed")
            .volume(
                "starnix",
                StoreOptions {
                    crypt: Some(crypt.clone() as Arc<dyn Crypt>),
                    ..StoreOptions::default()
                },
            )
            .await
            .expect("open volume failed");

        let reopened_dir = Directory::open(&store, hctr2_dir_id).await.expect("open hctr2 dir");
        assert_eq!(reopened_dir.dir_type().fscrypt_policy(), Some(hctr2_policy.clone()));
        let reopened_subdir = Directory::open(&store, subdir_id).await.expect("open subdir");
        assert_eq!(reopened_subdir.dir_type().fscrypt_policy(), Some(hctr2_policy.clone()));

        assert_eq!(
            reopened_dir.lookup("subdir").await.expect("lookup subdir").map(|(id, _, _)| id),
            Some(subdir_id)
        );
        assert_eq!(
            reopened_dir.lookup("file.txt").await.expect("lookup file").map(|(id, _, _)| id),
            Some(file_id)
        );
        assert_eq!(
            reopened_dir.lookup("link").await.expect("lookup link").map(|(id, _, _)| id),
            Some(symlink_id)
        );
        assert_eq!(
            store.read_symlink(symlink_id).await.expect("read_symlink"),
            b"some/target/path"
        );

        let vol = Arc::new(
            FxVolume::new(
                Weak::new(),
                store.clone(),
                store_id,
                "starnix-vol".to_owned(),
                Arc::new(PageFaultCounter::new().expect("PageFaultCounter::new failed")),
                MemoryPressureConfig::default(),
            )
            .expect("FxVolume::new failed"),
        );
        let reopened_file = ObjectStore::open_object(&vol, file_id, HandleOptions::default())
            .await
            .expect("open_object failed");
        let mut read_buf = reopened_file.allocate_buffer(block_size).await;
        reopened_file.read_aligned(0, read_buf.as_mut()).await.expect("read failed");
        assert_eq!(read_buf.to_vec(), vec![0x5c; block_size]);

        // fsck accepts the valid HCTR2 directory/file/symlink layout.
        let fsck_opts = FsckOptions { fail_on_warning: true, ..Default::default() };
        fsck_with_options(fs.clone(), &fsck_opts).await.expect("fsck failed");
        fsck_volume_with_options(&fs, &fsck_opts, store_id, Some(crypt.clone() as Arc<dyn Crypt>))
            .await
            .expect("fsck_volume failed");

        // fsck rejects FscryptInoLblk64Hctr2Dir attached to a regular file.
        let mut bad_keys = EncryptionKeys::default();
        bad_keys.insert(
            FSCRYPT_KEY_ID,
            EncryptionKey::FscryptInoLblk64Hctr2Dir { key_identifier: key_id, nonce: [0x99; 16] },
        );
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![LockKey::object(store_id, file_id)], Options::default())
            .await
            .expect("new_transaction failed");
        transaction.add(
            store_id,
            Mutation::replace_or_insert_object(
                ObjectKey::keys(file_id),
                ObjectValue::Keys(bad_keys),
            ),
        );
        transaction.commit().await.expect("commit failed");

        let issues = Arc::new(Mutex::new(Vec::new()));
        let issues_cb = issues.clone();
        let err_opts = FsckOptions {
            on_error: Box::new(move |issue| issues_cb.lock().unwrap().push(issue.clone())),
            ..Default::default()
        };
        let _ =
            fsck_volume_with_options(&fs, &err_opts, store_id, Some(crypt as Arc<dyn Crypt>)).await;
        assert!(
            issues.lock().unwrap().iter().any(|issue| matches!(
                issue,
                FsckIssue::Error(FsckError::InvalidInoLblk32KeyUsage(sid, oid))
                    if *sid == store_id && *oid == file_id
            )),
            "expected InvalidInoLblk32KeyUsage, got {:?}",
            issues.lock().unwrap()
        );

        drop(read_buf);
        drop((reopened_file, vol, reopened_subdir, reopened_dir, store));
        fs.close().await.expect("close failed");
        scope.cancel().await;
    }
}
