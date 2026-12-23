// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::*;
use anyhow::Context;
use block_client::RemoteBlockClient;
use f2fs_reader::{BlockAddr, F2fsReader};
use fidl::endpoints::Proxy;
use fidl_fuchsia_fxfs::CryptMarker;
use fidl_fuchsia_hardware_inlineencryption::DeviceMarker;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block::{BlockMarker, BlockProxy};
use fuchsia_async::{LocalExecutor, LocalExecutorBuilder};

use fxfs::filesystem::{FxFilesystem, FxFilesystemBuilder, OpenFxFilesystem};
use fxfs::fsck::{FsckOptions, fsck_volume_with_options};
use fxfs::object_handle::INVALID_OBJECT_ID;
use fxfs::object_store::directory::{ReplacedChild, replace_child};
use fxfs::object_store::journal::super_block::SuperBlockInstance;
use fxfs::object_store::volume::root_volume as fxfs_root_volume;
use fxfs::object_store::{Directory, HandleOptions, ObjectStore};
use fxfs_platform::fuchsia::RemoteCrypt;
use starnix_crypt::CryptService;
use storage_device::block_device::BlockDevice;
use storage_device::fake_device::FakeDevice;
use storage_device::ranged_device::RangedDevice;

use std::io::Read;
use std::sync::Arc;
use storage_device::{Device, DeviceHolder};
use test_vmo_backed_block_server::VmoBackedServer;

fn create_device_with_image_at_offset(path: &str, offset: u64) -> Arc<VmoBackedServer> {
    let path = std::path::PathBuf::from(path);
    let mut reader = zstd::Decoder::new(std::fs::File::open(&path).expect("open image"))
        .expect("decompress image");

    // Start with a VMO size that covers the offset. We'll grow it as needed.
    // We can't easily know the uncompressed size upfront without reading it all,
    // so we'll resize dynamically.
    let mut current_size = std::cmp::max(
        offset + 1024 * 1024, // Start with at least 1MB past offset
        SuperBlockInstance::B.first_extent().end + FXFS_BLOCK_SIZE,
    );
    let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, current_size)
        .expect("failed to create vmo");

    let mut buffer = vec![0u8; 1024 * 1024]; // 1MB buffer
    let mut current_offset = offset;

    loop {
        let n = reader.read(&mut buffer).expect("failed to read image");
        if n == 0 {
            break;
        }
        let chunk = &buffer[..n];

        // If a chunk is all zeros, skip it. Vmo zero pages don't consume any RAM.
        if !chunk.iter().all(|&x| x == 0) {
            // Ensure VMO is large enough.
            if current_offset + n as u64 > current_size {
                current_size = std::cmp::max(current_size * 2, current_offset + n as u64);
                vmo.set_size(current_size).expect("failed to resize vmo");
            }
            vmo.write(chunk, current_offset).expect("failed to write image to vmo");
        }
        current_offset += n as u64;
    }

    // Ensure the VMO is at least the size required for Fxfs superblocks.
    let min_size = SuperBlockInstance::B.first_extent().end + FXFS_BLOCK_SIZE;
    if current_offset < min_size {
        if current_size < min_size {
            vmo.set_size(min_size).expect("failed to resize vmo");
        }
        // If we didn't write up to min_size, the rest is zeros (implicit), which is what we want.
    } else {
        // We might have over-allocated during the loop. Shrink to fit the actual data end
        // if it's larger than min_size, or just leave it.
        // Let's resize to exact fit or min_size.
        let final_size = std::cmp::max(current_offset, min_size);
        if current_size != final_size {
            vmo.set_size(final_size).expect("failed to resize vmo");
        }
    }

    Arc::new(
        VmoBackedServer::from_vmo(F2FS_BLOCK_SIZE as u32, vmo)
            .expect("Failed to create VmoBackedServer"),
    )
}

async fn test_fxfs_migration_at_offset(offset: u64) {
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", offset);
    let (client, server_end) = fidl::endpoints::create_proxy::<BlockMarker>();
    let block_server_clone = block_server.clone();
    std::thread::spawn(move || {
        let mut executor = LocalExecutorBuilder::new().build();
        executor.run_singlethreaded(async move {
            if let Err(e) = block_server_clone.serve(server_end.into_stream()).await {
                log::error!("Server error: {:?}", e);
            }
        });
    });
    let device = Arc::new(
        BlockDevice::new(
            RemoteBlockClient::new(BlockProxy::new(client.into_channel().unwrap()))
                .await
                .expect("Unable to create block client"),
            false,
        )
        .await
        .unwrap(),
    );

    // Open f2fs to get UUID.
    let block_size = device.block_size() as u64;
    let start_block = offset / block_size;
    let num_blocks = device.block_count() - start_block;

    let (original_superblock, original_max_ino) = {
        let ranged_device = Arc::new(
            RangedDevice::new(
                device.clone(),
                start_block * block_size..(start_block + num_blocks) * block_size,
            )
            .expect("create ranged device"),
        );
        let f2fs = F2fsReader::open_device(ranged_device).await.expect("f2fs open ok");
        ((*f2fs.superblock()).clone(), f2fs.max_ino())
    };

    let block_server_clone = block_server.clone();
    let (insecure_inline_crypto_proxy, server) =
        fidl::endpoints::create_sync_proxy::<DeviceMarker>();
    std::thread::spawn(move || {
        LocalExecutor::default().run_singlethreaded(async {
            block_server_clone
                .connect_insecure_inline_encryption_server(server, original_superblock.uuid)
                .await
        })
    });

    let crypt_service =
        Arc::new(CryptService::new(&[0; 32], &[1; 32], Some(insecure_inline_crypto_proxy)));

    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();

    let crypt_service_clone = Arc::clone(&crypt_service);
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service_clone.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();

    let crypt = Arc::new(RemoteCrypt::new(crypt_client_end)) as Arc<dyn Crypt>;
    let device = Arc::try_unwrap(device).map_err(|_| ()).expect("only one ref to device");

    Box::pin(migrate_device(offset, DeviceHolder::new(device), crypt.clone()))
        .await
        .expect("migrate_device");

    let (client, server_end) = fidl::endpoints::create_proxy::<BlockMarker>();
    let block_server_clone = block_server.clone();
    std::thread::spawn(move || {
        let mut executor = LocalExecutorBuilder::new().build();
        executor.run_singlethreaded(async move {
            if let Err(e) = block_server_clone.serve(server_end.into_stream()).await {
                log::error!("Server error: {:?}", e);
            }
        });
    });
    let device = DeviceHolder::new(
        BlockDevice::new(
            RemoteBlockClient::new(BlockProxy::new(client.into_channel().unwrap()))
                .await
                .expect("Unable to create block client"),
            false,
        )
        .await
        .unwrap(),
    );

    let fxfs = FxFilesystemBuilder::new()
        .read_only(true)
        .barriers_enabled(true)
        .open(device)
        .await
        .expect("open failed");

    let root_vol = fxfs_root_volume(fxfs.clone()).await.expect("Opening root volume");
    let vol = root_vol
        .volume("userdata", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
        .await
        .expect("Opening volume");
    fsck_volume_with_options(
        &fxfs,
        &FsckOptions { fail_on_warning: true, ..Default::default() },
        vol.store_object_id(),
        Some(crypt),
    )
    .await
    .expect("fsck volume");
    let root_directory =
        Directory::open(&vol, vol.root_directory_object_id()).await.expect("open failed");
    let ino = original_superblock.root_ino;
    assert_eq!(vol.root_directory_object_id(), ino as u64);
    assert_eq!(vol.graveyard_directory_object_id(), original_max_ino as u64 + 1);
    assert_ne!(vol.graveyard_directory_object_id(), vol.root_directory_object_id());
    assert!(u32::try_from(vol.graveyard_directory_object_id()).is_ok());

    // Note that we can't check file contents in this test as we haven't given fxfs encryption keys.
    let check_file_contents = false;
    Box::pin(verify(offset, fxfs.device(), &fxfs, ino, root_directory, check_file_contents))
        .await
        .expect("verify");

    fxfs.close().await.expect("close ok");
}

// Migrates an f2fs device to fxfs and verifies directory tree matches.
// Note this test can't verify file contents as we haven't given encryption keys.
#[fuchsia::test]
async fn test_fxfs_migration_no_keys() {
    Box::pin(test_fxfs_migration_at_offset(0)).await;
}

#[fuchsia::test]
async fn test_fxfs_migration_with_offset() {
    // Place f2fs image between Fxfs superblocks.
    let offset = SuperBlockInstance::A.first_extent().end + FXFS_BLOCK_SIZE;
    Box::pin(test_fxfs_migration_at_offset(offset)).await;
}

async fn recurse_resolve_f2fs(f2fs: &F2fsReader, ino: u32, path: &str) -> u32 {
    if let Some((head, rest)) = path.split_once("/") {
        for entry in f2fs.readdir(ino).await.expect("readdir") {
            if entry.filename == head {
                return Box::pin(recurse_resolve_f2fs(f2fs, entry.ino, rest)).await;
            }
        }
    } else {
        for entry in f2fs.readdir(ino).await.expect("readdir") {
            if entry.filename == path {
                return entry.ino;
            }
        }
    }
    panic!("Path not found: {path:?}");
}

// Read a single file encrypted with fscrypt's INO_LBLK32 mode.
#[fuchsia::test]
async fn test_fxfs_read_lblk32_ino_file() {
    let offset = 0;
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", offset);
    let (client, server_end) = fidl::endpoints::create_proxy::<BlockMarker>();
    let block_server_clone = block_server.clone();
    std::thread::spawn(move || {
        let mut executor = LocalExecutorBuilder::new().build();
        executor.run_singlethreaded(async move {
            if let Err(e) = block_server_clone.serve(server_end.into_stream()).await {
                log::error!("Server error: {:?}", e);
            }
        });
    });
    let device = Arc::new(
        BlockDevice::new(
            RemoteBlockClient::new(BlockProxy::new(client.into_channel().unwrap()))
                .await
                .expect("Unable to create block client"),
            false,
        )
        .await
        .unwrap(),
    );

    // Read data from F2FS before migration.
    let (superblock, expected_data, ino) = {
        let block_size = device.block_size() as u64;
        let start_block = offset / block_size;
        let num_blocks = device.block_count() - start_block;
        let ranged_device = Arc::new(
            RangedDevice::new(
                device.clone(),
                start_block * block_size..(start_block + num_blocks) * block_size,
            )
            .expect("create ranged device"),
        );
        let mut f2fs = F2fsReader::open_device(ranged_device).await.expect("f2fs open ok");
        f2fs.add_key(&[0; 64]);

        let ino = recurse_resolve_f2fs(&f2fs, f2fs.root_ino(), "fscrypt/a/b/inlined").await;
        let inode = f2fs.read_inode(ino).await.expect("read file");
        let f2fs_data = f2fs.read_data(&inode, 0).await.expect("read data");
        (f2fs.superblock().clone(), f2fs_data, ino)
    };

    let device = Arc::try_unwrap(device).map_err(|_| ()).expect("only one ref to device");

    let block_server_clone = block_server.clone();
    let (insecure_inline_crypto_proxy, server) =
        fidl::endpoints::create_sync_proxy::<DeviceMarker>();
    std::thread::spawn(move || {
        LocalExecutor::default().run_singlethreaded(async {
            block_server_clone
                .connect_insecure_inline_encryption_server(server, superblock.uuid)
                .await
        })
    });

    let crypt_service =
        Arc::new(CryptService::new(&[1; 32], &[2; 32], Some(insecure_inline_crypto_proxy)));
    crypt_service.set_uuid(superblock.uuid);
    crypt_service.add_wrapping_key(&[0; 64], 0).expect("add wrapping key failed");

    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();

    let crypt_service_clone = Arc::clone(&crypt_service);
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service_clone.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();

    let crypt_device =
        Arc::new(connect_block_device(&block_server, false).await) as Arc<dyn Device>;
    let crypt =
        Arc::new(RemoteCrypt::new_with_device(crypt_client_end, crypt_device)) as Arc<dyn Crypt>;

    Box::pin(migrate_device(offset, DeviceHolder::new(device), crypt.clone()))
        .await
        .expect("migrate_device");

    let (client, server_end) = fidl::endpoints::create_proxy::<BlockMarker>();
    let block_server_clone = block_server.clone();
    std::thread::spawn(move || {
        let mut executor = LocalExecutorBuilder::new().build();
        executor.run_singlethreaded(async move {
            if let Err(e) = block_server_clone.serve(server_end.into_stream()).await {
                log::error!("Server error: {:?}", e);
            }
        });
    });
    let device = DeviceHolder::new(
        BlockDevice::new(
            RemoteBlockClient::new(BlockProxy::new(client.into_channel().unwrap()))
                .await
                .expect("Unable to create block client"),
            false,
        )
        .await
        .unwrap(),
    );

    let fxfs = FxFilesystemBuilder::new()
        .read_only(true)
        .barriers_enabled(true)
        .open(device)
        .await
        .expect("open failed");

    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();
    let crypt_service_clone = Arc::clone(&crypt_service);
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service_clone.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();
    let crypt =
        Arc::new(RemoteCrypt::new_with_device(crypt_client_end, fxfs.device())) as Arc<dyn Crypt>;

    let root_vol = fxfs_root_volume(fxfs.clone()).await.expect("Opening root volume");
    let vol = root_vol
        .volume("userdata", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
        .await
        .expect("Opening volume");
    fsck_volume_with_options(
        &fxfs,
        &FsckOptions { fail_on_warning: true, ..Default::default() },
        vol.store_object_id(),
        Some(crypt.clone()),
    )
    .await
    .expect("fsck volume");
    let root_directory =
        Directory::open(&vol, vol.root_directory_object_id()).await.expect("open failed");

    // This is the data originally written into the file via our generation script.
    const EXPECTED_CONTENTS: &[u8] = b"test45678abcdef_12345678";
    // Confirm f2fs returns this data.
    assert_eq!(
        &expected_data.as_ref().unwrap().as_slice()[..EXPECTED_CONTENTS.len()],
        EXPECTED_CONTENTS
    );

    // Confirm fxfs also returns this data.
    let fxfs_object = ObjectStore::open_object(&vol, ino as u64, HandleOptions::default())
        .await
        .expect("open object");
    if let Some(expected_data) = expected_data {
        let mut buf = fxfs_object.allocate_buffer(4096).await;
        assert_eq!(
            fxfs_object.read_aligned(0, buf.as_mut()).await.expect("read"),
            EXPECTED_CONTENTS.len()
        );
        assert_eq!(
            &buf.to_vec()[..EXPECTED_CONTENTS.len()],
            &expected_data[..EXPECTED_CONTENTS.len()]
        );
    }
    Box::pin(verify(
        offset,
        fxfs.device(),
        &fxfs,
        superblock.root_ino,
        root_directory,
        /*check_file_contents=*/ true,
    ))
    .await
    .expect("verify");

    fxfs.close().await.expect("close ok");
}

#[fuchsia::test]
async fn test_fxfs_verify_encrypted_data() {
    let offset = 0;
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", offset);
    let (client, server_end) = fidl::endpoints::create_proxy::<BlockMarker>();
    let block_server_clone = block_server.clone();
    std::thread::spawn(move || {
        let mut executor = LocalExecutorBuilder::new().build();
        executor.run_singlethreaded(async move {
            if let Err(e) = block_server_clone.serve(server_end.into_stream()).await {
                log::error!("Server error: {:?}", e);
            }
        });
    });
    let device = Arc::new(
        BlockDevice::new(
            RemoteBlockClient::new(BlockProxy::new(client.into_channel().unwrap()))
                .await
                .expect("Unable to create block client"),
            false,
        )
        .await
        .unwrap(),
    );

    // Get UUID from F2FS.
    let (uuid, superblock) = {
        let block_size = device.block_size() as u64;
        let start_block = offset / block_size;
        let num_blocks = device.block_count() - start_block;
        let ranged_device = Arc::new(
            RangedDevice::new(
                device.clone(),
                start_block * block_size..(start_block + num_blocks) * block_size,
            )
            .expect("create ranged device"),
        );
        let f2fs = F2fsReader::open_device(ranged_device).await.expect("f2fs open ok");
        (f2fs.superblock().uuid, (*f2fs.superblock()).clone())
    };

    let device = Arc::try_unwrap(device).map_err(|_| ()).expect("only one ref to device");

    let block_server_clone = block_server.clone();
    let (insecure_inline_crypto_proxy, server) =
        fidl::endpoints::create_sync_proxy::<DeviceMarker>();
    std::thread::spawn(move || {
        LocalExecutor::default().run_singlethreaded(async {
            block_server_clone.connect_insecure_inline_encryption_server(server, uuid).await
        })
    });

    let crypt_service =
        Arc::new(CryptService::new(&[1; 32], &[2; 32], Some(insecure_inline_crypto_proxy)));
    crypt_service.set_uuid(uuid);
    crypt_service.add_wrapping_key(&[0; 64], 0).expect("add wrapping key failed");

    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();

    let crypt_service_clone = Arc::clone(&crypt_service);
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service_clone.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();

    let crypt_device =
        Arc::new(connect_block_device(&block_server, false).await) as Arc<dyn Device>;
    let crypt =
        Arc::new(RemoteCrypt::new_with_device(crypt_client_end, crypt_device)) as Arc<dyn Crypt>;

    Box::pin(migrate_device(offset, DeviceHolder::new(device), crypt.clone()))
        .await
        .expect("migrate_device");

    let (client, server_end) = fidl::endpoints::create_proxy::<BlockMarker>();
    let block_server_clone = block_server.clone();
    std::thread::spawn(move || {
        let mut executor = LocalExecutorBuilder::new().build();
        executor.run_singlethreaded(async move {
            if let Err(e) = block_server_clone.serve(server_end.into_stream()).await {
                log::error!("Server error: {:?}", e);
            }
        });
    });
    let device = DeviceHolder::new(
        BlockDevice::new(
            RemoteBlockClient::new(BlockProxy::new(client.into_channel().unwrap()))
                .await
                .expect("Unable to create block client"),
            false,
        )
        .await
        .unwrap(),
    );

    let fxfs = FxFilesystemBuilder::new()
        .read_only(true)
        .barriers_enabled(true)
        .open(device)
        .await
        .expect("open failed");

    assert_eq!(&uuid, fxfs.super_block_header().guid.0.as_bytes());

    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();
    let crypt_service_clone = Arc::clone(&crypt_service);
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service_clone.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();
    let crypt =
        Arc::new(RemoteCrypt::new_with_device(crypt_client_end, fxfs.device())) as Arc<dyn Crypt>;

    let root_vol = fxfs_root_volume(fxfs.clone()).await.expect("Opening root volume");
    let vol = root_vol
        .volume("userdata", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
        .await
        .expect("Opening volume");
    fsck_volume_with_options(
        &fxfs,
        &FsckOptions { fail_on_warning: true, ..Default::default() },
        vol.store_object_id(),
        Some(crypt.clone()),
    )
    .await
    .expect("fsck volume");
    let root_directory =
        Directory::open(&vol, vol.root_directory_object_id()).await.expect("open failed");

    let (mut dir_id, _, _) =
        root_directory.lookup("a").await.expect("lookup").expect("missing dir");
    let mut dir = Directory::open(&vol, dir_id).await.expect("open dir");
    for name in ["b", "c"] {
        (dir_id, _, _) = dir.lookup(name).await.expect("lookup").expect("missing dir");
        dir = Directory::open(&vol, dir_id).await.expect("open dir");
    }
    let (projected_id, _, _) = dir.lookup("projected").await.expect("lookup").expect("projected");
    assert_eq!(
        vol.get_project_for_node(projected_id).await.expect("get_project_for_node"),
        ProjectId::new(123)
    );
    assert_eq!(
        vol.project_info(ProjectId::new(123).unwrap()).await.expect("project_info"),
        (None, Some((FXFS_BLOCK_SIZE.get(), 1)))
    );
    let (projected_dir_id, _, _) =
        dir.lookup("projected_dir").await.expect("lookup").expect("projected_dir");
    assert_eq!(
        vol.get_project_for_node(projected_dir_id).await.expect("get_project_for_node"),
        ProjectId::new(456)
    );
    assert_eq!(
        vol.project_info(ProjectId::new(456).unwrap()).await.expect("project_info"),
        (None, Some((0, 1)))
    );

    Box::pin(verify(
        offset,
        fxfs.device(),
        &fxfs,
        superblock.root_ino,
        root_directory,
        /*check_file_contents=*/ true,
    ))
    .await
    .expect("verify");
    fxfs.close().await.expect("close ok");
}

// Verifies that the directory tree in fxfs matches f2fs.
// If check_file_contents is true, opens f2fs and verifies file contents.
async fn verify(
    offset: u64,
    device: Arc<dyn Device>,
    fxfs: &OpenFxFilesystem,
    ino: u32,
    root_directory: Directory<ObjectStore>,
    check_file_contents: bool,
) -> Result<(), Error> {
    let block_size = device.block_size() as u64;
    let start_block = offset / block_size;
    let num_blocks = device.block_count() - start_block;
    let ranged_device = Arc::new(
        RangedDevice::new(
            device.clone(),
            start_block * block_size..(start_block + num_blocks) * block_size,
        )
        .context("RangedDevice::new")?,
    );
    let mut f2fs =
        F2fsReader::open_device(ranged_device).await.context("Failed to open f2fs image")?;
    if check_file_contents {
        f2fs.add_key(&[0; 64]);
    }

    crate::verify(&f2fs, fxfs, ino, root_directory, check_file_contents).await
}

// F2FS can store a short symlink target in a data block (e.g. when mounted with noinline_data).
// Fxfs keeps such targets inline, so migration must still preserve that block for F2FS.
#[fuchsia::test]
async fn test_migrate_preserves_short_noinline_symlink_block() {
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", 0);
    let device = Arc::new(
        BlockDevice::new(
            RemoteBlockClient::new(block_server.connect::<BlockProxy>())
                .await
                .expect("Unable to create block client"),
            /* read_only: */ true,
        )
        .await
        .expect("Unable to create block device"),
    );
    let f2fs = F2fsReader::open_device(device).await.expect("f2fs open ok");
    let dir_ino = recurse_resolve_f2fs(&f2fs, f2fs.root_ino(), "a/b/c").await;
    let symlink_ino = recurse_resolve_f2fs(&f2fs, dir_ino, "noinline_symlink").await;
    let symlink_inode = f2fs.read_inode(symlink_ino).await.expect("read inode");
    assert!(symlink_inode.inline_data.is_none());
    let BlockAddr::Block(symlink_block) = symlink_inode.data_block_addr(0) else {
        panic!("expected allocated symlink block");
    };

    let crypt_service = Arc::new(CryptService::new(&[0; 32], &[1; 32], None));
    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();
    let crypt = Arc::new(RemoteCrypt::new(crypt_client_end)) as Arc<dyn Crypt>;

    let mut fxfs =
        FxFilesystem::new_empty(DeviceHolder::new(FakeDevice::new(8192, F2FS_BLOCK_SIZE as u32)))
            .await
            .expect("new_empty");
    let vol = fxfs_root_volume(fxfs.clone())
        .await
        .expect("root volume")
        .new_volume(
            "userdata",
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                low_32_bit_object_ids: true,
                root_directory_object_id: NonZero::new(dir_ino as u64),
                graveyard_directory_object_id: NonZero::new(f2fs.max_ino() as u64 + 1),
                ..NewChildStoreOptions::default()
            },
        )
        .await
        .expect("new volume");
    let root_dir =
        Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
    let mut f2fs_metadata_blocks = HashSet::new();
    migrate(
        0,
        &f2fs,
        &mut fxfs,
        dir_ino,
        root_dir,
        &mut HashSet::new(),
        &mut Vec::new(),
        &mut f2fs_metadata_blocks,
        |_| {},
    )
    .await
    .expect("migrate");
    assert!(f2fs_metadata_blocks.contains(&symlink_block));
    fxfs.close().await.expect("close fxfs");
}

#[fuchsia::test]
async fn test_migrate_preserves_and_verifies_symlink_attributes() {
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", 0);
    let device = Arc::new(
        BlockDevice::new(
            RemoteBlockClient::new(block_server.connect::<BlockProxy>())
                .await
                .expect("Unable to create block client"),
            /* read_only: */ true,
        )
        .await
        .expect("Unable to create block device"),
    );
    let f2fs = F2fsReader::open_device(device).await.expect("f2fs open ok");
    let dir_ino = recurse_resolve_f2fs(&f2fs, f2fs.root_ino(), "a/b/c").await;
    let symlink_ino = recurse_resolve_f2fs(&f2fs, dir_ino, "symlink").await;
    let symlink_inode = f2fs.read_inode(symlink_ino).await.expect("read inode");
    let expected_attrs = inode_to_object_attributes(&symlink_inode);
    assert_ne!(expected_attrs.access_time, Timestamp::zero());
    assert_ne!(expected_attrs.change_time, Timestamp::zero());
    assert!(expected_attrs.posix_attributes.is_some());

    // Symlinks carrying an inherited F2FS project ID must not have project_id set in Fxfs.
    let mut symlink_with_project = f2fs.read_inode(symlink_ino).await.expect("read inode");
    symlink_with_project.extra = Some(InodeExtraAttr {
        extra_size: 8,
        inline_xattr_size: 0,
        project_id: 123,
        inode_checksum: 0,
        creation_time: 0,
        creation_time_nanos: 0,
        compressed_blocks: 0,
        compression_algorithm: 0,
        log_cluster_size: 0,
        compression_flags: 0,
    });
    assert_eq!(inode_to_object_attributes(&symlink_with_project).project_id, None);

    let crypt_service = Arc::new(CryptService::new(&[0; 32], &[1; 32], None));
    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();
    let crypt = Arc::new(RemoteCrypt::new(crypt_client_end)) as Arc<dyn Crypt>;

    let mut fxfs =
        FxFilesystem::new_empty(DeviceHolder::new(FakeDevice::new(8192, F2FS_BLOCK_SIZE as u32)))
            .await
            .expect("new_empty");
    let vol = fxfs_root_volume(fxfs.clone())
        .await
        .expect("root volume")
        .new_volume(
            "userdata",
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                low_32_bit_object_ids: true,
                root_directory_object_id: NonZero::new(dir_ino as u64),
                graveyard_directory_object_id: NonZero::new(f2fs.max_ino() as u64 + 1),
                ..NewChildStoreOptions::default()
            },
        )
        .await
        .expect("new volume");
    let root_dir =
        Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
    let mut xattrs_to_copy = Vec::new();
    migrate(
        0,
        &f2fs,
        &mut fxfs,
        dir_ino,
        root_dir,
        &mut HashSet::new(),
        &mut xattrs_to_copy,
        &mut HashSet::new(),
        |_| {},
    )
    .await
    .expect("migrate");
    copy_large_xattrs(&f2fs, &vol, &xattrs_to_copy).await.expect("copy_large_xattrs");

    let verify_dir =
        Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
    Box::pin(crate::verify(
        &f2fs, &fxfs, dir_ino, verify_dir, /* check_file_contents: */ false,
    ))
    .await
    .expect("verify should succeed for migrated symlink attributes");

    // Confirm the inline symlink preserved all attributes, including access_time.
    let value = vol
        .tree()
        .find_value(&ObjectKey::object(symlink_ino as u64))
        .await
        .expect("find symlink")
        .expect("symlink object");
    match value {
        ObjectValue::Object { kind: ObjectKind::Symlink { refs, .. }, attributes, .. } => {
            assert_eq!(refs, symlink_inode.header.links as u64);
            assert_eq!(attributes, expected_attrs);
        }
        other => panic!("unexpected symlink object value: {other:?}"),
    }

    // Corrupting the symlink's access_time must cause verify() to fail.
    let mut transaction = fxfs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), symlink_ino as u64)],
            Options::default(),
        )
        .await
        .expect("new_transaction");
    let mut mutation = vol
        .get_object_mutation(&transaction, symlink_ino as u64)
        .await
        .expect("get_object_mutation");
    let ObjectValue::Object { attributes, .. } = &mut mutation.item.value else {
        panic!("expected object value for symlink");
    };
    attributes.access_time = Timestamp::zero();
    transaction.add(vol.store_object_id(), Mutation::ObjectStore(mutation));
    transaction.commit().await.expect("commit");

    let verify_dir =
        Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
    assert!(
        Box::pin(crate::verify(
            &f2fs, &fxfs, dir_ino, verify_dir, /* check_file_contents: */ false
        ))
        .await
        .is_err(),
        "verify should fail when symlink access_time does not match"
    );

    fxfs.close().await.expect("close fxfs");
}

async fn connect_block_device(
    block_server: &Arc<VmoBackedServer>,
    read_only: bool,
) -> BlockDevice<RemoteBlockClient> {
    BlockDevice::new(
        RemoteBlockClient::new(block_server.connect::<BlockProxy>())
            .await
            .expect("Unable to create block client"),
        read_only,
    )
    .await
    .expect("Unable to create block device")
}

fn connect_crypt(
    crypt_service: &Arc<CryptService>,
    device: Option<Arc<dyn Device>>,
) -> Arc<dyn Crypt> {
    let (crypt_client_end, crypt_proxy) = fidl::endpoints::create_endpoints::<CryptMarker>();
    let crypt_service = Arc::clone(crypt_service);
    fuchsia_async::Task::spawn(async move {
        if let Err(err) = crypt_service.handle_connection(crypt_proxy.into_stream()).await {
            log::error!(err:?; "Crypt service failure");
        }
    })
    .detach();
    match device {
        Some(device) => Arc::new(RemoteCrypt::new_with_device(crypt_client_end, device)),
        None => Arc::new(RemoteCrypt::new(crypt_client_end)),
    }
}

async fn new_empty_test_fxfs(
    crypt: Arc<dyn Crypt>,
    root_directory_object_id: Option<NonZero<u64>>,
    graveyard_directory_object_id: Option<NonZero<u64>>,
) -> (OpenFxFilesystem, Arc<ObjectStore>) {
    let fxfs =
        FxFilesystem::new_empty(DeviceHolder::new(FakeDevice::new(8192, F2FS_BLOCK_SIZE as u32)))
            .await
            .expect("new_empty");
    let vol = fxfs_root_volume(fxfs.clone())
        .await
        .expect("root volume")
        .new_volume(
            "userdata",
            NewChildStoreOptions {
                options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                low_32_bit_object_ids: true,
                root_directory_object_id,
                graveyard_directory_object_id,
                ..NewChildStoreOptions::default()
            },
        )
        .await
        .expect("new volume");
    (fxfs, vol)
}

async fn run_selinux_and_large_xattr_migration(with_fscrypt_keys: bool) {
    let offset = 0;
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", offset);

    // Paths populated with SELinux, sehash, and >256B xattrs by `scripts/mk_test_img.sh`.
    const XATTR_PATHS: &[&str] = &[
        "",
        "a/b/c",
        "a/b/c/regular",
        "a/b/c/inlined",
        "a/b/c/symlink",
        "a/b/c/long_symlink",
        "fscrypt/a",
        "fscrypt/a/b/inlined",
    ];

    let (root_ino, uuid, resolved_cases) = {
        let inspect_device = Arc::new(connect_block_device(&block_server, true).await);
        let mut f2fs = F2fsReader::open_device(inspect_device).await.expect("f2fs open ok");
        f2fs.add_key(&[0; 64]);
        let root_ino = f2fs.root_ino();
        let uuid = f2fs.superblock().uuid;
        let mut resolved = Vec::with_capacity(XATTR_PATHS.len());
        let mut saw_inline_selinux = false;
        let mut saw_large_selinux = false;
        let mut saw_sehash = false;
        let mut saw_large_user = false;
        for &path in XATTR_PATHS {
            let ino = if path.is_empty() {
                root_ino
            } else {
                recurse_resolve_f2fs(&f2fs, root_ino, path).await
            };
            let inode = f2fs.read_inode(ino).await.expect("read inode");
            let mut migrated = Vec::new();
            for entry in &inode.xattr {
                if let ClassifiedXattr::Migrated(name) = classify_xattr(entry).expect("valid xattr")
                {
                    if name == fio::SELINUX_CONTEXT_NAME.as_bytes() {
                        if entry.value.len() <= MAX_INLINE_XATTR_SIZE {
                            saw_inline_selinux = true;
                        } else {
                            saw_large_selinux = true;
                        }
                    } else if name == b"security.sehash" {
                        saw_sehash = true;
                    } else if entry.value.len() > MAX_INLINE_XATTR_SIZE {
                        saw_large_user = true;
                    }
                    migrated.push((name, entry.value.to_vec()));
                }
            }
            assert!(!migrated.is_empty(), "expected migrated xattrs on {path:?}");
            resolved.push((path, ino, migrated));
        }
        assert!(saw_inline_selinux, "expected inline security.selinux in test image");
        assert!(saw_large_selinux, "expected >256B security.selinux in test image");
        assert!(saw_sehash, "expected security.sehash in test image");
        assert!(saw_large_user, "expected >256B user xattr in test image");
        (root_ino, uuid, resolved)
    };

    let crypt_service = if with_fscrypt_keys {
        let block_server_clone = block_server.clone();
        let (insecure_inline_crypto_proxy, server) =
            fidl::endpoints::create_sync_proxy::<DeviceMarker>();
        std::thread::spawn(move || {
            LocalExecutor::default().run_singlethreaded(async {
                block_server_clone.connect_insecure_inline_encryption_server(server, uuid).await
            })
        });
        let cs =
            Arc::new(CryptService::new(&[1; 32], &[2; 32], Some(insecure_inline_crypto_proxy)));
        cs.set_uuid(uuid);
        cs.add_wrapping_key(&[0; 64], 0).expect("add wrapping key failed");
        cs
    } else {
        Arc::new(CryptService::new(&[1; 32], &[2; 32], None))
    };

    // When fscrypt wrapping keys are already loaded, `copy_large_xattrs` unwraps existing
    // `FSCRYPT_KEY_ID` keys on fscrypt objects to add `VOLUME_DATA_KEY_ID`, so `RemoteCrypt`
    // needs a block device to register returned inline encryption key tokens.
    let crypt_device = if with_fscrypt_keys {
        Some(Arc::new(connect_block_device(&block_server, false).await) as Arc<dyn Device>)
    } else {
        None
    };
    let crypt = connect_crypt(&crypt_service, crypt_device);

    let device = connect_block_device(&block_server, false).await;
    Box::pin(migrate_device(offset, DeviceHolder::new(device), crypt))
        .await
        .expect("migrate_device");

    let device = DeviceHolder::new(connect_block_device(&block_server, false).await);
    let fxfs = FxFilesystemBuilder::new()
        .read_only(true)
        .barriers_enabled(true)
        .open(device)
        .await
        .expect("open failed");

    let crypt = connect_crypt(&crypt_service, with_fscrypt_keys.then(|| fxfs.device()));

    let root_vol = fxfs_root_volume(fxfs.clone()).await.expect("Opening root volume");
    let vol = root_vol
        .volume("userdata", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
        .await
        .expect("Opening volume");
    fxfs::fsck::fsck_volume(&fxfs, vol.store_object_id(), Some(crypt.clone()))
        .await
        .expect("fsck volume");

    let root_directory =
        Directory::open(&vol, vol.root_directory_object_id()).await.expect("open failed");
    Box::pin(verify(
        offset,
        fxfs.device(),
        &fxfs,
        root_ino,
        root_directory,
        /*check_file_contents=*/ with_fscrypt_keys,
    ))
    .await
    .expect("verify");

    // Verify Fxfs's inline SELinux context API (`get_inline_selinux_context`) and extended
    // attribute reads match what Starnix expects for both <=256B and >256B xattrs.
    for (path, ino, xattrs) in &resolved_cases {
        let object_id = if path.is_empty() { vol.root_directory_object_id() } else { *ino as u64 };
        let handle =
            StoreObjectHandle::new(vol.clone(), object_id, HandleOptions::default(), false);
        for (full_name, value) in xattrs {
            if full_name == fio::SELINUX_CONTEXT_NAME.as_bytes() {
                let expected_inline = if value.len() <= MAX_INLINE_XATTR_SIZE {
                    Some(fio::SelinuxContext::Data(value.clone()))
                } else {
                    Some(fio::SelinuxContext::UseExtendedAttributes(fio::EmptyStruct {}))
                };
                assert_eq!(
                    handle.get_inline_selinux_context().await.expect("get_inline_selinux_context"),
                    expected_inline,
                    "inline selinux context mismatch for {path:?}"
                );
            }
            assert_eq!(
                handle
                    .get_extended_attribute(full_name.clone())
                    .await
                    .expect("get_extended_attribute"),
                *value,
                "extended attribute value mismatch for {path:?}"
            );
        }
    }

    fxfs.close().await.expect("close ok");
}

#[fuchsia::test]
async fn test_migrate_selinux_and_large_xattrs() {
    Box::pin(run_selinux_and_large_xattr_migration(/* with_fscrypt_keys: */ true)).await;
}

#[fuchsia::test]
async fn test_migrate_selinux_and_large_xattrs_no_keys() {
    Box::pin(run_selinux_and_large_xattr_migration(/* with_fscrypt_keys: */ false)).await;
}

#[fuchsia::test]
async fn test_verify_detects_xattr_errors() {
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", 0);
    let device = Arc::new(connect_block_device(&block_server, true).await);
    let f2fs = F2fsReader::open_device(device).await.expect("f2fs open ok");
    let dir_ino = recurse_resolve_f2fs(&f2fs, f2fs.root_ino(), "a/b/c").await;
    let regular_ino = recurse_resolve_f2fs(&f2fs, dir_ino, "regular").await;
    let chowned_ino = recurse_resolve_f2fs(&f2fs, dir_ino, "chowned").await;

    let find_xattr = |inode: &Inode, index: XattrIndex, name: &[u8]| -> Vec<u8> {
        inode
            .xattr
            .iter()
            .find(|x| x.index == index && x.name.as_ref() == name)
            .expect("expected xattr in test image")
            .value
            .to_vec()
    };
    let dir_inode = f2fs.read_inode(dir_ino).await.expect("read dir inode");
    let regular_inode = f2fs.read_inode(regular_ino).await.expect("read regular inode");
    let chowned_inode = f2fs.read_inode(chowned_ino).await.expect("read chowned inode");
    let dir_selinux = find_xattr(&dir_inode, XattrIndex::Security, b"selinux");
    let regular_selinux = find_xattr(&regular_inode, XattrIndex::Security, b"selinux");
    let regular_large = find_xattr(&regular_inode, XattrIndex::User, b"large");
    assert!(regular_large.len() > MAX_INLINE_XATTR_SIZE);
    assert!(chowned_inode.xattr.is_empty(), "expected chowned to have no xattrs");

    let crypt_service = Arc::new(CryptService::new(&[0; 32], &[1; 32], None));
    let crypt = connect_crypt(&crypt_service, None);
    let (mut fxfs, vol) = new_empty_test_fxfs(
        crypt,
        NonZero::new(dir_ino as u64),
        NonZero::new(f2fs.max_ino() as u64 + 1),
    )
    .await;

    let root_dir =
        Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
    let mut xattrs_to_copy = Vec::new();
    migrate(
        0,
        &f2fs,
        &mut fxfs,
        dir_ino,
        root_dir,
        &mut HashSet::new(),
        &mut xattrs_to_copy,
        &mut HashSet::new(),
        |_| {},
    )
    .await
    .expect("migrate");
    copy_large_xattrs(&f2fs, &vol, &xattrs_to_copy).await.expect("copy_large_xattrs");

    let verify_once = || {
        let verify_dir =
            Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
        Box::pin(crate::verify(
            &f2fs, &fxfs, dir_ino, verify_dir, /* check_file_contents: */ false,
        ))
    };

    verify_once().await.expect("verify should succeed before corruption");

    // 1. Corrupting a file's security.selinux xattr must cause verify() to fail.
    let regular_handle =
        StoreObjectHandle::new(vol.clone(), regular_ino as u64, HandleOptions::default(), false);
    regular_handle
        .set_extended_attribute(
            fio::SELINUX_CONTEXT_NAME.into(),
            b"u:object_r:wrong_label:s0\0".to_vec(),
            SetExtendedAttributeMode::Replace,
        )
        .await
        .expect("corrupt regular selinux xattr");
    let err = verify_once()
        .await
        .expect_err("verify should fail when file security.selinux does not match");
    assert!(
        format!("{err:#}").contains("xattr security.selinux mismatch for regular"),
        "unexpected error: {err:#}"
    );

    // 2. Restore the file xattr and corrupt the root directory's security.selinux xattr.
    regular_handle
        .set_extended_attribute(
            fio::SELINUX_CONTEXT_NAME.into(),
            regular_selinux,
            SetExtendedAttributeMode::Replace,
        )
        .await
        .expect("restore regular selinux xattr");
    let root_handle = StoreObjectHandle::new(
        vol.clone(),
        vol.root_directory_object_id(),
        HandleOptions::default(),
        false,
    );
    root_handle
        .set_extended_attribute(
            fio::SELINUX_CONTEXT_NAME.into(),
            b"u:object_r:wrong_root:s0\0".to_vec(),
            SetExtendedAttributeMode::Replace,
        )
        .await
        .expect("corrupt root selinux xattr");
    let err = verify_once()
        .await
        .expect_err("verify should fail when root directory security.selinux does not match");
    assert!(
        format!("{err:#}").contains("xattr security.selinux mismatch for /"),
        "unexpected error: {err:#}"
    );

    // 3. Restore the root xattr and add an unexpected extra xattr to a file with no F2FS xattrs.
    root_handle
        .set_extended_attribute(
            fio::SELINUX_CONTEXT_NAME.into(),
            dir_selinux,
            SetExtendedAttributeMode::Replace,
        )
        .await
        .expect("restore root selinux xattr");
    let chowned_handle =
        StoreObjectHandle::new(vol.clone(), chowned_ino as u64, HandleOptions::default(), false);
    chowned_handle
        .set_extended_attribute(
            b"user.extra".to_vec(),
            b"unexpected".to_vec(),
            SetExtendedAttributeMode::Create,
        )
        .await
        .expect("add unexpected xattr");
    let err = verify_once()
        .await
        .expect_err("verify should fail when Fxfs has an unexpected extra xattr");
    assert!(
        format!("{err:#}").contains("unexpected xattr set for chowned"),
        "unexpected error: {err:#}"
    );
    chowned_handle
        .remove_extended_attribute(b"user.extra".to_vec())
        .await
        .expect("remove unexpected xattr");

    // 4. Store a >256B xattr inline; verify() must reject the wrong storage representation.
    let mut transaction = fxfs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), regular_ino as u64)],
            Options::default(),
        )
        .await
        .expect("new_transaction");
    transaction.add(
        vol.store_object_id(),
        Mutation::replace_or_insert_object(
            ObjectKey::extended_attribute(regular_ino as u64, b"user.large".to_vec()),
            ObjectValue::inline_extended_attribute(regular_large),
        ),
    );
    transaction.commit().await.expect("commit");
    let err =
        verify_once().await.expect_err("verify should fail when >256B xattr is stored inline");
    assert!(
        format!("{err:#}").contains("expected out-of-line xattr user.large for regular"),
        "unexpected error: {err:#}"
    );

    fxfs.close().await.expect("close fxfs");
}

#[fuchsia::test]
async fn test_migrate_rejects_duplicate_xattrs() {
    let crypt_service = Arc::new(CryptService::new(&[0; 32], &[1; 32], None));
    let crypt = connect_crypt(&crypt_service, None);
    let (fxfs, vol) = new_empty_test_fxfs(crypt, None, None).await;

    let xattrs = vec![
        XattrEntry {
            index: XattrIndex::User,
            name: b"dup".to_vec().into_boxed_slice(),
            value: vec![b'a'; MAX_INLINE_XATTR_SIZE + 16].into_boxed_slice(),
        },
        XattrEntry {
            index: XattrIndex::User,
            name: b"dup".to_vec().into_boxed_slice(),
            value: b"small".to_vec().into_boxed_slice(),
        },
    ];
    let mut transaction = fxfs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), vol.root_directory_object_id())],
            Options::default(),
        )
        .await
        .expect("new_transaction");
    let mut xattrs_to_copy = Vec::new();
    let err = migrate_xattr(
        1,
        &xattrs,
        0,
        vol.root_directory_object_id(),
        &vol,
        &mut transaction,
        &mut xattrs_to_copy,
    )
    .expect_err("migrate_xattr should reject duplicate xattr names");
    assert!(format!("{err:#}").contains("duplicate xattr user.dup"), "unexpected error: {err:#}");
    assert!(xattrs_to_copy.is_empty());

    fxfs.close().await.expect("close fxfs");
}

#[fuchsia::test]
async fn test_fxfs_migration_root_graveyard_and_post_migration_writes() {
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", 0);

    // Collect every F2FS inode in the source image before migration so we can verify
    // non-collision with the graveyard and post-migration allocations.
    let (root_ino, max_ino, uuid, migrated_inodes) = {
        let inspect_device = Arc::new(connect_block_device(&block_server, true).await);
        let f2fs = F2fsReader::open_device(inspect_device).await.expect("f2fs open ok");
        let root_ino = f2fs.root_ino();
        let max_ino = f2fs.max_ino();
        let uuid = f2fs.superblock().uuid;
        let mut inodes = HashSet::from([root_ino]);
        let mut stack = vec![root_ino];
        while let Some(dir_ino) = stack.pop() {
            for entry in f2fs.readdir(dir_ino).await.expect("readdir") {
                if entry.file_type == FileType::Socket {
                    continue;
                }
                if inodes.insert(entry.ino) && entry.file_type == FileType::Directory {
                    stack.push(entry.ino);
                }
            }
        }
        (root_ino, max_ino, uuid, inodes)
    };

    let block_server_clone = block_server.clone();
    let (insecure_inline_crypto_proxy, server) =
        fidl::endpoints::create_sync_proxy::<DeviceMarker>();
    std::thread::spawn(move || {
        LocalExecutor::default().run_singlethreaded(async {
            block_server_clone.connect_insecure_inline_encryption_server(server, uuid).await
        })
    });

    let crypt_service =
        Arc::new(CryptService::new(&[0; 32], &[1; 32], Some(insecure_inline_crypto_proxy)));
    let crypt = connect_crypt(&crypt_service, None);

    let migrate_dev = connect_block_device(&block_server, false).await;
    Box::pin(migrate_device(0, DeviceHolder::new(migrate_dev), crypt.clone()))
        .await
        .expect("migrate_device");

    // Reopen read-write so we can verify root/graveyard IDs and create/unlink post-migration
    // objects in the migrated volume.
    let rw_device = DeviceHolder::new(connect_block_device(&block_server, false).await);
    let fxfs = FxFilesystem::open(rw_device).await.expect("open rw fxfs");
    let root_vol = fxfs_root_volume(fxfs.clone()).await.expect("Opening root volume");
    let vol = root_vol
        .volume("userdata", StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() })
        .await
        .expect("Opening volume");

    assert_eq!(vol.root_directory_object_id(), root_ino as u64);
    let graveyard_id = vol.graveyard_directory_object_id();
    assert_eq!(graveyard_id, max_ino as u64 + 1);
    assert!(u32::try_from(graveyard_id).is_ok());
    assert!(!migrated_inodes.contains(&(graveyard_id as u32)));
    assert!(matches!(
        vol.tree().find_value(&ObjectKey::object(graveyard_id)).await.expect("find graveyard"),
        Some(ObjectValue::Object { kind: ObjectKind::Graveyard, .. })
    ));

    let root_dir = Directory::open(&vol, vol.root_directory_object_id()).await.expect("open root");
    let mut created_ids = HashSet::new();
    let mut first_file_id = INVALID_OBJECT_ID;
    for i in 0..8 {
        let mut transaction = vol
            .new_transaction(
                lock_keys![LockKey::object(vol.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction");
        let handle = root_dir
            .create_child_file(&mut transaction, &format!("post_migration_file_{i}"))
            .await
            .expect("create_child_file");
        transaction.commit().await.expect("commit");
        let oid = handle.object_id();
        assert!(u32::try_from(oid).is_ok(), "post-migration object ID {oid} must fit in 32 bits");
        assert_ne!(oid, graveyard_id);
        assert!(!migrated_inodes.contains(&(oid as u32)));
        assert!(created_ids.insert(oid));
        if i == 0 {
            first_file_id = oid;
        }
    }

    // Create a post-migration directory and unlink one of the new files to exercise the graveyard.
    let new_dir_id = {
        let mut transaction = vol
            .new_transaction(
                lock_keys![LockKey::object(vol.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction");
        let dir = root_dir
            .create_child_dir(&mut transaction, "post_migration_dir")
            .await
            .expect("create_child_dir");
        transaction.commit().await.expect("commit");
        dir.object_id()
    };
    assert!(u32::try_from(new_dir_id).is_ok());
    assert_ne!(new_dir_id, graveyard_id);
    assert!(!migrated_inodes.contains(&(new_dir_id as u32)));
    assert!(created_ids.insert(new_dir_id));

    let unlinked_id = {
        let mut transaction = vol
            .new_transaction(
                lock_keys![
                    LockKey::object(vol.store_object_id(), root_dir.object_id()),
                    LockKey::object(vol.store_object_id(), first_file_id),
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction");
        let replaced = replace_child(&mut transaction, None, (&root_dir, "post_migration_file_0"))
            .await
            .expect("unlink post_migration_file_0");
        transaction.commit().await.expect("commit unlink");
        match replaced {
            ReplacedChild::Object(id) => id,
            other => panic!("expected unlinked file moved to graveyard, got {other:?}"),
        }
    };
    assert_eq!(unlinked_id, first_file_id);
    fxfs.graveyard().queue_tombstone_object(vol.store_object_id(), unlinked_id);
    fxfs.graveyard().flush().await;

    fsck_volume_with_options(
        &fxfs,
        &FsckOptions { fail_on_warning: true, ..Default::default() },
        vol.store_object_id(),
        Some(crypt.clone()),
    )
    .await
    .expect("fsck volume after post-migration writes");

    drop(root_dir);
    drop(vol);
    drop(root_vol);
    fxfs.close().await.expect("close rw fxfs");
}

#[fuchsia::test]
async fn test_migrate_rejects_object_id_collisions() {
    let block_server = create_device_with_image_at_offset("/pkg/testdata/f2fs.img.zst", 0);
    let ro_device = Arc::new(connect_block_device(&block_server, true).await);
    let image_size = ro_device.size();
    let f2fs = F2fsReader::open_device(ro_device).await.expect("f2fs open ok");
    let a_ino = recurse_resolve_f2fs(&f2fs, f2fs.root_ino(), "a").await;
    let c_ino = recurse_resolve_f2fs(&f2fs, f2fs.root_ino(), "a/b/c").await;
    let regular_ino = recurse_resolve_f2fs(&f2fs, c_ino, "regular").await;
    let graveyard_safe = NonZero::new(f2fs.max_ino() as u64 + 1);

    let crypt_service = Arc::new(CryptService::new(&[0; 32], &[1; 32], None));

    let new_image_builder_fxfs =
        |root_directory_object_id: Option<NonZero<u64>>,
         graveyard_directory_object_id: Option<NonZero<u64>>| {
            let crypt = connect_crypt(&crypt_service, None);
            async move {
                let vmo = zx::Vmo::create(image_size).expect("create sparse vmo");
                let server = Arc::new(
                    VmoBackedServer::from_vmo(F2FS_BLOCK_SIZE as u32, vmo)
                        .expect("create VmoBackedServer"),
                );
                let fxfs = FxFilesystemBuilder::new()
                    .trim_config(None)
                    .image_builder_mode(Some(SuperBlockInstance::B))
                    .format(DeviceHolder::new(connect_block_device(&server, false).await))
                    .await
                    .expect("format fxfs");
                let vol = fxfs_root_volume(fxfs.clone())
                    .await
                    .expect("root volume")
                    .new_volume(
                        "userdata",
                        NewChildStoreOptions {
                            options: StoreOptions { crypt: Some(crypt), ..StoreOptions::default() },
                            low_32_bit_object_ids: true,
                            root_directory_object_id,
                            graveyard_directory_object_id,
                            ..NewChildStoreOptions::default()
                        },
                    )
                    .await
                    .expect("new volume");
                (server, fxfs, vol)
            }
        };

    // 1. Graveyard collision: a migrated entry matches the volume's graveyard object ID.
    {
        let (_server, mut fxfs, vol) =
            new_image_builder_fxfs(NonZero::new(c_ino as u64), NonZero::new(regular_ino as u64))
                .await;
        let root_dir =
            Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
        let err = migrate(
            0,
            &f2fs,
            &mut fxfs,
            c_ino,
            root_dir,
            &mut HashSet::new(),
            &mut Vec::new(),
            &mut HashSet::new(),
            |_| {},
        )
        .await
        .expect_err("migrate must reject graveyard object ID collision");
        assert!(
            format!("{err:#}").contains("collides with graveyard object ID"),
            "unexpected error: {err:#}"
        );
        drop(vol);
        fxfs.enable_allocations();
        fxfs.close().await.expect("close fxfs");
    }

    // 2. Nested root collision: caller passes a root directory whose object ID differs from `ino`
    //    and matches a file inside a nested subdirectory (`a/b/c/regular`).
    {
        let (_server, mut fxfs, vol) =
            new_image_builder_fxfs(NonZero::new(regular_ino as u64), graveyard_safe).await;
        let root_dir =
            Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
        let err = migrate(
            0,
            &f2fs,
            &mut fxfs,
            a_ino,
            root_dir,
            &mut HashSet::new(),
            &mut Vec::new(),
            &mut HashSet::new(),
            |_| {},
        )
        .await
        .expect_err("migrate must reject nested root directory object ID collision");
        assert!(
            format!("{err:#}").contains("collides with root directory"),
            "unexpected error: {err:#}"
        );
        drop(vol);
        fxfs.enable_allocations();
        fxfs.close().await.expect("close fxfs");
    }

    // 3. Parent directory collision: a corrupt subdirectory entry points back to its own parent
    //    directory (`large_dir2` -> self), distinct from `root_ino` and `root_dir_object_id`.
    {
        let rw_device: Arc<dyn Device> = Arc::new(connect_block_device(&block_server, false).await);
        let large_dir2_ino = recurse_resolve_f2fs(&f2fs, f2fs.root_ino(), "large_dir2").await;
        let large_dir2_entries = f2fs.readdir(large_dir2_ino).await.expect("readdir large_dir2");
        assert_eq!(large_dir2_entries.len(), 1);
        let child_ino = large_dir2_entries[0].ino;
        let large_dir2_inode = f2fs.read_inode(large_dir2_ino).await.expect("read large_dir2");

        // Patch the single active RawDirEntry in large_dir2's DentryBlock to reference
        // `large_dir2_ino` itself. DentryBlock layout: 27-byte bitmap, 3-byte reserved,
        // 214 x 11-byte RawDirEntry (ino at offset 4..8 within each entry).
        const DENTRY_ARRAY_OFFSET: usize = 30;
        const RAW_DENTRY_SIZE: usize = 11;
        const RAW_DENTRY_INO_OFFSET: usize = 4;
        const NUM_DENTRIES: usize = 214;
        let mut patched = false;
        'outer: for extent in large_dir2_inode.data_blocks() {
            for i in 0..extent.length {
                let block_addr = extent.physical_block_num + i;
                let byte_offset = block_addr as u64 * F2FS_BLOCK_SIZE as u64;
                let mut buf = rw_device.allocate_buffer(F2FS_BLOCK_SIZE).await;
                rw_device.read(byte_offset, buf.as_mut()).await.expect("read dentry block");
                let mut data = buf.to_vec();
                for slot in 0..NUM_DENTRIES {
                    if (data[slot / 8] >> (slot % 8)) & 1 == 0 {
                        continue;
                    }
                    let ino_off =
                        DENTRY_ARRAY_OFFSET + slot * RAW_DENTRY_SIZE + RAW_DENTRY_INO_OFFSET;
                    let ino = u32::from_le_bytes(data[ino_off..ino_off + 4].try_into().unwrap());
                    if ino == child_ino {
                        data[ino_off..ino_off + 4].copy_from_slice(&large_dir2_ino.to_le_bytes());
                        buf.copy_from_slice(&data);
                        rw_device
                            .write(byte_offset, buf.as_ref())
                            .await
                            .expect("write patched dentry block");
                        patched = true;
                        break 'outer;
                    }
                }
            }
        }
        assert!(patched, "failed to locate large_dir2 child dentry");

        let corrupt_f2fs =
            F2fsReader::open_device(rw_device).await.expect("open patched f2fs image");
        let patched_entries =
            corrupt_f2fs.readdir(large_dir2_ino).await.expect("readdir patched large_dir2");
        assert_eq!(patched_entries.len(), 1);
        assert_eq!(patched_entries[0].ino, large_dir2_ino);

        let (_server, mut fxfs, vol) =
            new_image_builder_fxfs(NonZero::new(corrupt_f2fs.root_ino() as u64), graveyard_safe)
                .await;
        let root_dir =
            Directory::open_unchecked(vol.clone(), vol.root_directory_object_id(), DirType::Normal);
        let err = migrate(
            0,
            &corrupt_f2fs,
            &mut fxfs,
            corrupt_f2fs.root_ino(),
            root_dir,
            &mut HashSet::new(),
            &mut Vec::new(),
            &mut HashSet::new(),
            |_| {},
        )
        .await
        .expect_err("migrate must reject self-referential parent directory entry");
        assert!(
            format!("{err:#}").contains("references its parent directory"),
            "unexpected error: {err:#}"
        );
        drop(corrupt_f2fs);
        drop(vol);
        fxfs.enable_allocations();
        fxfs.close().await.expect("close fxfs");
    }
}
