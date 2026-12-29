// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::golden_common::{
    BLOB_LIST_PATH, DEFAULT_VOLUME, DELETED_FILE_PATH, EXPECTED_FILE_CONTENT,
    FSCRYPT_NON_INLINE_SYMLINK_PATH, FSCRYPT_NON_UTF8_FILE_NAME, IMAGE_BLOCK_SIZE,
    LARGE_ATTR_COUNT, LARGE_ATTR_PREFIX, MAX_INLINE_XATTR_SIZE, NON_INLINE_SYMLINK_PATH,
    NON_INLINE_SYMLINK_TARGET, NON_UTF8_CASEFOLD_DIRECTORY_PATH, NON_UTF8_CASEFOLD_FILE_NAME,
    NON_UTF8_DIRECTORY_PATH, NON_UTF8_FILE_NAME, OVERWRITE_PARTIAL_FILE_PATH,
    REGULAR_DIRECTORY_PATH, REGULAR_FILE_PATH, REGULAR_GID, REGULAR_UID, UNENCRYPTED_VOLUME,
    VERITY_FILE_PATH, WRAPPING_KEY_ID, latest_image_filename,
};
use crate::ops;
use anyhow::{Context, Error, bail};
use chrono::Local;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{FxFilesystem, OpenFxFilesystem, SyncOptions};
use fxfs::object_handle::{ObjectHandle as _, WriteObjectHandle as _};
use fxfs::object_store::transaction::{LockKey, Mutation, Options, lock_keys};
use fxfs::object_store::{AttributeId, Directory, ObjectKey, ObjectStore, ObjectValue, ProjectId};
use fxfs_crypto::Crypt;
use fxfs_insecure_crypto::new_insecure_crypt;
use fxfs_make_blob_image::{CompressionAlgorithm, FxBlobBuilder};
use rand::rngs::SmallRng;
use rand::{RngExt as _, SeedableRng as _};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use storage_device::DeviceHolder;
use storage_device::fake_device::FakeDevice;

const FSCRYPT_UNICODE_FILE_PATH: &str = "fscrypt/Straße.txt";
const FXFS_GOLDEN_IMAGE_DIR: &str = "src/storage/fxfs/testdata";
const IMAGE_BLOCKS: u64 = 8192;
const PROJECT_ID: ProjectId = ProjectId::new(4).unwrap();
const DELETED_UID: u32 = 2000;
const DELETED_GID: u32 = 2001;

/// Uses FUCHSIA_DIR environment variable to generate a path to the expected location of golden
/// images. Note that we do this largely for ergonomics because this binary is typically invoked
/// by running `fx fxfs create_golden` from an arbitrary directory.
fn golden_image_dir() -> Result<PathBuf, Error> {
    let fuchsia_dir = std::env::vars().find(|(k, _)| k == "FUCHSIA_DIR");
    if fuchsia_dir.is_none() {
        bail!("FUCHSIA_DIR environment variable is not set.");
    }
    let (_, fuchsia_dir) = fuchsia_dir.unwrap();
    Ok(PathBuf::from(fuchsia_dir).join(FXFS_GOLDEN_IMAGE_DIR))
}

/// Compresses contents of a device into a zstd compressed local image.
async fn save_device(device: DeviceHolder, path: &Path) -> Result<(), Error> {
    device.reopen(true);
    let mut writer = zstd::Encoder::new(std::fs::File::create(path)?, 6)?;
    let mut buf = device.allocate_buffer(device.block_size() as usize).await;
    let mut offset: u64 = 0;
    while offset < IMAGE_BLOCKS * IMAGE_BLOCK_SIZE as u64 {
        device.read(offset, buf.as_mut()).await?;
        let data = buf.to_vec();
        writer.write_all(&data)?;
        offset += device.block_size() as u64;
    }
    writer.finish()?;
    Ok(())
}

/// Takes a path, removing the file at the end.
fn drop_file_from_path(original: &str) -> PathBuf {
    Path::new(original).parent().map(Path::to_path_buf).unwrap_or_else(PathBuf::new)
}

/// Creates a file with a raw byte `name` in `dir` and writes `EXPECTED_FILE_CONTENT` to it.
async fn create_non_utf8_file(
    fs: &OpenFxFilesystem,
    vol: &Arc<ObjectStore>,
    dir: &Directory<ObjectStore>,
    name: &[u8],
) -> Result<(), Error> {
    let mut transaction = fs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), dir.object_id())],
            Options::default(),
        )
        .await?;
    let handle = dir.create_child_file(&mut transaction, name).await?;
    transaction.commit().await?;
    let mut buf = handle.allocate_buffer(EXPECTED_FILE_CONTENT.len()).await;
    buf.copy_from_slice(EXPECTED_FILE_CONTENT);
    handle.write_or_append(Some(0), buf.as_ref()).await?;
    Ok(())
}

async fn activity_in_volume(fs: &OpenFxFilesystem, vol: &Arc<ObjectStore>) -> Result<(), Error> {
    let regular_dir_path = Path::new(REGULAR_DIRECTORY_PATH);
    ops::mkdir(fs, vol, regular_dir_path).await?;
    // Apply limit to project id and apply that both to the "some" directory to have it get applied
    // everywhere else.
    ops::set_project_limit(vol, PROJECT_ID, 102400, 1024).await?;
    ops::set_project_for_node(vol, PROJECT_ID, regular_dir_path).await?;
    ops::set_posix_owner_for_node(vol, REGULAR_UID, REGULAR_GID, regular_dir_path).await?;

    ops::put(fs, vol, &Path::new(REGULAR_FILE_PATH), EXPECTED_FILE_CONTENT.to_vec()).await?;
    ops::set_posix_owner_for_node(vol, REGULAR_UID, REGULAR_GID, &Path::new(REGULAR_FILE_PATH))
        .await?;
    ops::put(fs, vol, &Path::new(DELETED_FILE_PATH), EXPECTED_FILE_CONTENT.to_vec()).await?;
    ops::set_posix_owner_for_node(vol, DELETED_UID, DELETED_GID, &Path::new(DELETED_FILE_PATH))
        .await?;
    // Compact here and below so that there are some persistent files added.
    fs.journal().force_compact().await?;
    ops::unlink(fs, vol, &Path::new(DELETED_FILE_PATH)).await?;
    ops::put(fs, vol, &Path::new(VERITY_FILE_PATH), EXPECTED_FILE_CONTENT.to_vec()).await?;
    ops::enable_verity(vol, &Path::new(VERITY_FILE_PATH)).await?;
    ops::symlink(fs, vol, &Path::new(NON_INLINE_SYMLINK_PATH), NON_INLINE_SYMLINK_TARGET).await?;

    // Exercise OverwritePartial extents with a non-byte-aligned 10-block bitmap where blocks 0 and
    // 8 are written and the remaining blocks stay logically zero.
    {
        let overwrite_path = Path::new(OVERWRITE_PARTIAL_FILE_PATH);
        let dir = ops::walk_dir(vol, overwrite_path.parent().unwrap()).await?;
        let filename = overwrite_path.file_name().unwrap().to_str().unwrap();
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(vol.store_object_id(), dir.object_id())],
                Options::default(),
            )
            .await?;
        let handle = dir.create_child_file(&mut transaction, filename).await?;
        transaction.commit().await?;
        let block_size = vol.block_size().get();
        handle.allocate(0..block_size * 10).await?;
        let mut buf = handle.allocate_buffer((block_size * 2) as usize).await;
        buf.subslice_mut(..block_size as usize).fill(0xaa);
        buf.subslice_mut(block_size as usize..).fill(0xbb);
        let mut transaction = handle.new_transaction().await?;
        handle
            .multi_overwrite(
                &mut transaction,
                AttributeId::DATA,
                &[0..block_size, block_size * 8..block_size * 9],
                buf.as_mut(),
            )
            .await?;
        transaction.commit().await?;
    }

    // Exercise non-UTF-8 Child and CasefoldChild directory entries (V71+).
    {
        let non_utf8_dir_path = Path::new(NON_UTF8_DIRECTORY_PATH);
        ops::mkdir(fs, vol, non_utf8_dir_path).await?;
        let non_utf8_dir = ops::walk_dir(vol, non_utf8_dir_path).await?;
        create_non_utf8_file(fs, vol, &non_utf8_dir, NON_UTF8_FILE_NAME).await?;

        let non_utf8_cf_dir_path = Path::new(NON_UTF8_CASEFOLD_DIRECTORY_PATH);
        ops::mkdir(fs, vol, non_utf8_cf_dir_path).await?;
        ops::enable_casefold(vol, non_utf8_cf_dir_path).await?;
        let non_utf8_cf_dir = ops::walk_dir(vol, non_utf8_cf_dir_path).await?;
        create_non_utf8_file(fs, vol, &non_utf8_cf_dir, NON_UTF8_CASEFOLD_FILE_NAME).await?;
    }

    fs.journal().force_compact().await?;

    ops::set_extended_attribute_for_node(vol, regular_dir_path, b"security.selinux", b"test value")
        .await?;
    ops::set_extended_attribute_for_node(
        vol,
        &Path::new(REGULAR_FILE_PATH),
        b"user.hash",
        b"different value",
    )
    .await?;

    // Create a large transaction with many extended attributes.
    {
        let reg_file_path = Path::new(REGULAR_FILE_PATH);
        let dir = ops::walk_dir(vol, reg_file_path.parent().unwrap()).await?;
        let filename = reg_file_path.file_name().unwrap().to_str().unwrap();
        let (node_id, _, _) = dir.lookup(filename).await?.ok_or(FxfsError::NotFound)?;
        let mut transaction = vol
            .new_transaction(
                lock_keys![LockKey::object(vol.store_object_id(), node_id)],
                Options::default(),
            )
            .await?;
        for i in 0..LARGE_ATTR_COUNT {
            let name = format!("{LARGE_ATTR_PREFIX}{i}").into_bytes();
            let mutation = Mutation::replace_or_insert_object(
                ObjectKey::extended_attribute(node_id, name),
                ObjectValue::inline_extended_attribute(vec![0u8; MAX_INLINE_XATTR_SIZE]),
            );
            transaction.add(vol.store_object_id(), mutation);
        }
        transaction.commit().await?;
    }

    // Exercise fscrypt and casefold with unicode filenames.
    if vol.crypt().is_some() {
        let fscrypt_dir_path = drop_file_from_path(FSCRYPT_UNICODE_FILE_PATH);
        ops::mkdir(fs, vol, fscrypt_dir_path.as_path()).await?;
        ops::enable_fscrypt(fs, vol, fscrypt_dir_path.as_path(), WRAPPING_KEY_ID).await?;
        ops::enable_casefold(vol, fscrypt_dir_path.as_path()).await?;
        ops::put(fs, vol, &Path::new(FSCRYPT_UNICODE_FILE_PATH), EXPECTED_FILE_CONTENT.to_vec())
            .await?;
        ops::symlink(
            fs,
            vol,
            &Path::new(FSCRYPT_NON_INLINE_SYMLINK_PATH),
            NON_INLINE_SYMLINK_TARGET,
        )
        .await?;
        let fscrypt_dir = ops::walk_dir(vol, fscrypt_dir_path.as_path()).await?;
        create_non_utf8_file(fs, vol, &fscrypt_dir, FSCRYPT_NON_UTF8_FILE_NAME).await?;
    }

    Ok(())
}

pub async fn install_blobs(builder: &FxBlobBuilder) -> Result<Vec<[u8; 32]>, Error> {
    let mut blob_names = Vec::new();

    // A large and easily compressed blob, since compression is enabled. Aim to exceed a single
    // compression chunk.
    {
        let blob_info = builder
            .generate_blob(vec![42; 200000], Some(CompressionAlgorithm::Zstd))
            .context("Generate compressible blob")?;
        builder.install_blob(&blob_info).await.context("Install compressible blob")?;
        blob_names.push(blob_info.hash().as_array::<32>().unwrap().clone());
    }

    // A random blob, big enough to have a merkle tree.
    {
        let mut rng = SmallRng::seed_from_u64(42);
        let mut data = Vec::new();
        data.resize_with(32000, || rng.random());
        let blob_info = builder
            .generate_blob(data, Some(CompressionAlgorithm::Zstd))
            .context("Generate random blob")?;
        builder.install_blob(&blob_info).await.context("Install random blob")?;
        blob_names.push(blob_info.hash().as_array::<32>().unwrap().clone());
    }

    // A smaller blob, small enough to not have a merkle tree.
    {
        let blob_info = builder
            .generate_blob(vec![42; 100], Some(CompressionAlgorithm::Zstd))
            .context("Generate small blob")?;
        builder.install_blob(&blob_info).await.context("Install small blob")?;
        blob_names.push(blob_info.hash().as_array::<32>().unwrap().clone());
    }

    // An LZ4 blob where only the first chunk compresses, so the other chunks are stored raw.
    {
        let mut rng = SmallRng::seed_from_u64(43);
        let mut data = vec![42; 32768];
        data.extend((0..32768 + 5000).map(|_| rng.random::<u8>()));
        let blob_info = builder
            .generate_blob(data, Some(CompressionAlgorithm::Lz4))
            .context("Generate LZ4 blob")?;
        builder.install_blob(&blob_info).await.context("Install LZ4 blob")?;
        blob_names.push(blob_info.hash().as_array::<32>().unwrap().clone());
    }

    Ok(blob_names)
}

/// Create a new golden image (at the current version).
pub async fn create_image() -> Result<(), Error> {
    let path = golden_image_dir()?.join(latest_image_filename());

    let (device, blob_names) = {
        let blob_image_builder =
            FxBlobBuilder::new(DeviceHolder::new(FakeDevice::new(IMAGE_BLOCKS, IMAGE_BLOCK_SIZE)))
                .await
                .context("Creating blob image builder")?;
        let blob_names = install_blobs(&blob_image_builder).await?;
        (blob_image_builder.finalize().await.context("Finalize blob image")?.0, blob_names)
    };
    device.ensure_unique();
    device.reopen(false);
    let fs = FxFilesystem::open(device).await?;

    let insecure_crypt = new_insecure_crypt();
    insecure_crypt.add_wrapping_key(WRAPPING_KEY_ID, [1; 32].into()).expect("Failed to add key");
    let crypt: Arc<dyn Crypt> = Arc::new(insecure_crypt);
    let default_vol = ops::create_volume(&fs, DEFAULT_VOLUME, Some(crypt.clone())).await?;

    let unencrypted_vol = ops::create_volume(&fs, UNENCRYPTED_VOLUME, None).await?;

    // Write the blob names that need to be verified into the unencrypted volume.
    ops::put(
        &fs,
        &unencrypted_vol,
        &Path::new(BLOB_LIST_PATH),
        blob_names.iter().flatten().cloned().collect(),
    )
    .await
    .context("Writing blob list")?;

    for (vol, msg) in [(&default_vol, "default volume"), (&unencrypted_vol, "unencrypted volume")] {
        activity_in_volume(&fs, vol).await.context(msg)?;
    }

    // Write enough stuff to the journal (journal::BLOCK_SIZE per sync) to ensure we would fill
    // the disk without reclaim of both journal and file data.
    let num_iters = 2000;
    let before_generation = fs.super_block_header().generation;
    for _i in 0..num_iters {
        ops::put(&fs, &default_vol, &Path::new("some/repeat.txt"), EXPECTED_FILE_CONTENT.to_vec())
            .await?;
        fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await?;
        ops::unlink(&fs, &default_vol, &Path::new("some/repeat.txt")).await?;
        fs.sync(SyncOptions { flush_device: true, ..Default::default() }).await?;
    }

    // Ensure that we have reclaimed the journal at least once.
    assert_ne!(before_generation, fs.super_block_header().generation);
    fs.close().await?;
    let device = fs.take_device().await;
    save_device(device, &path).await?;

    let mut paths = std::fs::read_dir(golden_image_dir()?)?.collect::<Result<Vec<_>, _>>()?;
    paths.sort_unstable_by_key(|path| path.path().to_str().unwrap().to_string());
    let image_names: Vec<String> = paths
        .iter()
        .map(|e| e.file_name().to_str().unwrap().to_string())
        .filter(|x| x.ends_with(".zstd"))
        .collect();
    let header = format!(
        "# Copyright {} The Fuchsia Authors. All rights reserved.\n\
         #\n\
         # Use of this source code is governed by a BSD-style license that can be\n\
         # found in the LICENSE file.\n\
         #\n\
         # Auto-generated by `fx fxfs create_golden`\n\
         # on {}\n",
        Local::now().format("%Y"),
        Local::now()
    );

    // GN and Bazel each need the list of images; keep both files in sync.
    let mut file = std::fs::File::create(golden_image_dir()?.join("images.gni").as_path())?;
    file.write_all(header.as_bytes())?;
    file.write_all(b"fxfs_golden_images = [\n")?;
    for name in &image_names {
        file.write_all(format!("  \"{}\",\n", name).as_bytes())?;
    }
    file.write_all(b"]\n")?;

    let mut file = std::fs::File::create(golden_image_dir()?.join("images.bzl").as_path())?;
    file.write_all(
        format!(
            "# Copyright {} The Fuchsia Authors. All rights reserved.\n\
             # Use of this source code is governed by a BSD-style license that can be\n\
             # found in the LICENSE file.\n\
             #\n\
             # Auto-generated by `fx fxfs create_golden`\n\
             # on {}\n\
             \n\
             \"\"\"List of Fxfs golden images.\"\"\"\n\
             \n\
             visibility(\"private\")\n\
             \n\
             FXFS_GOLDEN_IMAGES = [\n",
            Local::now().format("%Y"),
            Local::now()
        )
        .as_bytes(),
    )?;
    for name in &image_names {
        file.write_all(format!("    \"{}\",\n", name).as_bytes())?;
    }
    file.write_all(b"]\n")?;
    Ok(())
}
