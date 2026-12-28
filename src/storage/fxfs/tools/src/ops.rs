// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use aes_gcm_siv::aead::Aead;
use aes_gcm_siv::{Aes128GcmSiv, KeyInit};
use anyhow::{Context, Error, anyhow, bail, ensure};
use chrono::{TimeZone, Utc};
use fidl_fuchsia_io_common as fio;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{FxFilesystem, OpenFxFilesystem};
use fxfs::fsck;
use fxfs::object_handle::{ObjectHandle, WriteObjectHandle};
use fxfs::object_store::directory::{ReplacedChild, replace_child};
use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
use fxfs::object_store::volume::root_volume;
use fxfs::object_store::{
    Directory, HandleOptions, NewChildStoreOptions, ObjectDescriptor, ObjectStore, ProjectId,
    SetExtendedAttributeMode, StoreObjectHandle, StoreOptions,
};
use fxfs_crypt_common::CryptBase;
use fxfs_crypto::{Crypt, KeyPurpose, WrappingKeyId};
use serde::Deserialize;
use serde::de::IgnoredAny;
use sparse::reader::SparseReader;
use sparse::{Chunk, build_sparse_files, unsparse};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use storage_device::DeviceHolder;
use storage_device::file_backed_device::FileBackedDevice;

pub async fn print_ls(dir: &Directory<ObjectStore>) -> Result<(), Error> {
    const DATE_FMT: &str = "%b %d %Y %T+00";
    let layer_set = dir.store().tree().layer_set();
    let mut merger = layer_set.merger();
    let mut iter = dir.iter(&mut merger).await?;
    while let Some((name, object_id, descriptor)) = iter.get() {
        match descriptor {
            ObjectDescriptor::File => {
                let handle =
                    ObjectStore::open_object(dir.owner(), object_id, HandleOptions::default())
                        .await?;
                let properties = handle.get_properties().await?;
                let size = properties.data_attribute_size;
                let mtime = Utc
                    .timestamp_opt(
                        properties.modification_time.as_secs() as i64,
                        properties.modification_time.subsec_nanos(),
                    )
                    .unwrap();
                println!(
                    "-rwx------    1 nobody   nogroup    {:>8} {:>12} {}",
                    size,
                    mtime.format(DATE_FMT),
                    String::from_utf8_lossy(name)
                );
            }
            ObjectDescriptor::Directory => {
                let mtime = Utc.timestamp_opt(0, 0).unwrap();
                println!(
                    "d---------    1 nobody   nogroup           0 {:>12} {}",
                    mtime.format(DATE_FMT),
                    String::from_utf8_lossy(name)
                );
            }
            ObjectDescriptor::Volume => unimplemented!(),
            ObjectDescriptor::Symlink => {
                let link = dir.store().read_symlink(object_id).await?;
                let mtime = Utc::now();
                println!(
                    "l---------    1 nobody   nogroup           0 {:>12} {} -> {}",
                    mtime.format(DATE_FMT),
                    String::from_utf8_lossy(name),
                    String::from_utf8_lossy(&link),
                );
            }
        }
        iter.advance().await?;
    }
    Ok(())
}

/// Make a volume
pub async fn create_volume(
    fs: &OpenFxFilesystem,
    name: &str,
    crypt: Option<Arc<dyn Crypt>>,
) -> Result<Arc<ObjectStore>, Error> {
    let root_volume = root_volume(fs.deref().clone()).await?;
    root_volume
        .new_volume(
            name,
            NewChildStoreOptions {
                options: StoreOptions { crypt, ..StoreOptions::default() },
                ..Default::default()
            },
        )
        .await
}

/// Opens a volume on a device and returns a Directory to it's root.
pub async fn open_volume(
    fs: &OpenFxFilesystem,
    name: &str,
    crypt: Option<Arc<dyn Crypt>>,
) -> Result<Arc<ObjectStore>, Error> {
    let root_volume = root_volume(fs.deref().clone()).await?;
    root_volume.volume(name, StoreOptions { crypt }).await.map(|v| v.into())
}

/// Walks a directory path from a given root.
pub async fn walk_dir(
    vol: &Arc<ObjectStore>,
    path: &Path,
) -> Result<Directory<ObjectStore>, Error> {
    let mut dir: Directory<ObjectStore> =
        Directory::open(vol, vol.root_directory_object_id()).await?;
    for path in path.to_str().unwrap().split('/') {
        if path.len() == 0 {
            continue;
        }
        if let Some((object_id, descriptor, _)) = dir.lookup(&path).await? {
            if descriptor != ObjectDescriptor::Directory {
                bail!("Not a directory: {}", path);
            }
            dir = Directory::open(&dir.owner(), object_id).await?;
        } else {
            bail!("Not found: {}", path);
        }
    }
    Ok(dir)
}

pub async fn unlink(
    fs: &OpenFxFilesystem,
    vol: &Arc<ObjectStore>,
    path: &Path,
) -> Result<(), Error> {
    let dir = walk_dir(vol, path.parent().unwrap()).await?;
    // Not worried about the race between lookup and lock, this is a single-threaded mode.
    let replace_context = dir
        .acquire_context_for_replace(None, path.file_name().unwrap().to_str().unwrap(), true, &[])
        .await?;
    let mut transaction = replace_context.transaction;
    if replace_context.dst_id_and_descriptor.is_none() {
        bail!("Object not found.");
    }
    let replaced_child =
        replace_child(&mut transaction, None, (&dir, path.file_name().unwrap().to_str().unwrap()))
            .await?;
    transaction.commit().await?;
    // In FxFile, when a handle goes out of scope we'd deref and potentially tombstone
    // it (delete it from graveyard). We don't refcount so we just manually queue tombstone here.
    if let ReplacedChild::Object(object_id) = replaced_child {
        fs.tombstone_object(
            dir.store().store_object_id(),
            object_id,
            replace_context.truncate_guard.as_ref(),
        )
        .await?;
    }
    Ok(())
}

// Used to fsck after mutating operations.
pub async fn fsck(fs: &OpenFxFilesystem, verbose: bool) -> Result<fsck::FsckResult, Error> {
    // Re-open the filesystem to ensure it's locked.
    fsck::fsck_with_options(
        fs.deref().clone(),
        &fsck::FsckOptions {
            on_error: Box::new(|err| eprintln!("{:?}", err.to_string())),
            verbose,
            ..Default::default()
        },
    )
    .await
}

/// Read a file's contents into a Vec and return it.
pub async fn get(vol: &Arc<ObjectStore>, src: &Path) -> Result<Vec<u8>, Error> {
    let dir = walk_dir(vol, src.parent().unwrap()).await?;
    if let Some((object_id, descriptor, _)) =
        dir.lookup(&src.file_name().unwrap().to_str().unwrap()).await?
    {
        if descriptor != ObjectDescriptor::File {
            bail!("Expected File. Found {:?}", descriptor);
        }
        let handle =
            ObjectStore::open_object(dir.owner(), object_id, HandleOptions::default()).await?;
        Ok(handle.contents(usize::MAX).await?.into_vec())
    } else {
        bail!("File not found: {}", src.display());
    }
}

/// Write the contents of a Vec to a file in the image.
pub async fn put(
    fs: &OpenFxFilesystem,
    vol: &Arc<ObjectStore>,
    dst: &Path,
    data: Vec<u8>,
) -> Result<(), Error> {
    let dir = walk_dir(vol, dst.parent().unwrap()).await?;
    let filename = dst.file_name().unwrap().to_str().unwrap();
    let mut transaction = fs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), dir.object_id())],
            Options::default(),
        )
        .await?;
    if let Some(_) = dir.lookup(filename).await? {
        bail!("{} already exists", filename);
    }
    let handle = dir.create_child_file(&mut transaction, &filename).await?;
    transaction.commit().await?;
    let mut buf = handle.allocate_buffer(data.len()).await;
    buf.copy_from_slice(&data);
    handle.write_or_append(Some(0), buf.as_ref()).await?;
    handle.flush().await
}

/// Replaces `dst` in `fs` with the `dst` volume from `src_image_path` (raw or Android sparse Fxfs
/// image) using `RootVolume::install_volume`, preserving all other volumes in `fs`.
pub async fn install_volume(
    fs: &OpenFxFilesystem,
    src_image_path: &Path,
    dst: &str,
) -> Result<(), Error> {
    const STAGING_VOLUME: &str = "blob-image";
    const STAGING_FILE: &str = "blob.img";
    const CHUNK_SIZE: usize = 1024 * 1024;

    ensure!(
        dst != STAGING_VOLUME,
        "Destination volume name cannot be the reserved staging volume `{STAGING_VOLUME}`"
    );

    // Open and validate the source image before mutating `fs`.
    let mut src_file = File::open(src_image_path)?;
    let is_sparse = match SparseReader::is_sparse_file(&mut src_file) {
        Ok(res) => res,
        Err(_) => {
            src_file.seek(SeekFrom::Start(0))?;
            false
        }
    };
    let (mut reader, max_bytes): (Box<dyn Read + Send>, Option<u64>) = if is_sparse {
        src_file.seek(SeekFrom::Start(0))?;
        let sparse_reader = SparseReader::new(src_file)?;

        // Stop at the end of the last `Raw` or `Fill` chunk so trailing sparse padding (such as
        // `make-blob-image` `target_size` padding) does not allocate Fxfs staging extents.
        let data_end = sparse_reader
            .chunks()
            .iter()
            .rev()
            .find_map(|(chunk, _)| match chunk {
                Chunk::Raw { start, size } | Chunk::Fill { start, size, .. } => Some(start + size),
                Chunk::DontCare { .. } | Chunk::Crc32 { .. } => None,
            })
            .unwrap_or(0);
        (Box::new(sparse_reader), Some(data_end))
    } else {
        src_file.seek(SeekFrom::Start(0))?;
        (Box::new(src_file), None)
    };

    let root = root_volume(fs.deref().clone()).await?;
    if root.volume_directory().lookup(STAGING_VOLUME).await?.is_some() {
        let (_, transaction) = root
            .acquire_transaction_for_remove_volume(STAGING_VOLUME, [], false, Options::default())
            .await?;
        root.delete_volume(STAGING_VOLUME, transaction, || {}).await?;
    }

    let result: Result<(), Error> = async {
        let src_vol = root.new_volume(STAGING_VOLUME, NewChildStoreOptions::default()).await?;
        let src_dir = Directory::open(&src_vol, src_vol.root_directory_object_id()).await?;
        let mut transaction = fs
            .root_store()
            .new_transaction(
                lock_keys![LockKey::object(src_vol.store_object_id(), src_dir.object_id())],
                Options::default(),
            )
            .await?;
        let handle = src_dir.create_child_file(&mut transaction, STAGING_FILE).await?;
        transaction.commit().await?;

        let block_size = handle.block_size().get() as usize;
        let mut host_buf = vec![0u8; CHUNK_SIZE];
        let mut io_buf = handle.allocate_buffer(CHUNK_SIZE).await;
        let mut offset = 0u64;
        let mut remaining = max_bytes;

        loop {
            let to_read =
                remaining.map(|r| r.min(CHUNK_SIZE as u64) as usize).unwrap_or(CHUNK_SIZE);
            if to_read == 0 {
                break;
            }
            let mut filled = 0;
            while filled < to_read {
                let n = reader.read(&mut host_buf[filled..to_read])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            ensure!(
                filled % block_size == 0,
                "Source image length is not a multiple of Fxfs block size ({block_size})"
            );
            io_buf.subslice_mut(0..filled).copy_from_slice(&host_buf[..filled]);
            handle.write_or_append(Some(offset), io_buf.subslice(0..filled)).await?;
            offset += filled as u64;
            if let Some(r) = &mut remaining {
                *r -= filled as u64;
            }
        }
        handle.flush().await?;
        drop(io_buf);
        drop(handle);
        drop(src_dir);
        drop(src_vol);

        root.install_volume(STAGING_VOLUME, STAGING_FILE, dst).await
    }
    .await;

    if result.is_err() && root.volume_directory().lookup(STAGING_VOLUME).await?.is_some() {
        if let Ok((_, transaction)) = root
            .acquire_transaction_for_remove_volume(STAGING_VOLUME, [], false, Options::default())
            .await
        {
            let _ = root.delete_volume(STAGING_VOLUME, transaction, || {}).await;
        }
    }
    result
}

/// Loads `/keys/fxfs-data` from the `unencrypted` volume and unwraps slots 0 and 1 using the
/// `NullKeySource` Fxfs wrapping key (`"zxcrypt\0..."`).
pub async fn load_null_keybag_crypt(fs: &Arc<FxFilesystem>) -> Result<Arc<dyn Crypt>, Error> {
    #[derive(Deserialize)]
    struct RawKeyBag {
        version: u16,
        keys: HashMap<u16, RawWrappedKey>,
    }

    #[derive(Deserialize)]
    enum RawWrappedKey {
        Aes128GcmSivWrapped(String, String),
        Aes256GcmSivWrapped(IgnoredAny),
    }

    let root = root_volume(fs.clone()).await?;
    let unencrypted = root.volume("unencrypted", StoreOptions::default()).await?;
    let raw = get(&unencrypted, Path::new("/keys/fxfs-data"))
        .await
        .context("reading /keys/fxfs-data from unencrypted volume")?;
    let bag: RawKeyBag = serde_json::from_slice(&raw).context("parsing /keys/fxfs-data")?;
    ensure!(bag.version == 1, "Unsupported keybag version {}", bag.version);

    let mut null_key = [0u8; 16];
    null_key[..7].copy_from_slice(b"zxcrypt");
    let cipher = Aes128GcmSiv::new(&null_key.into());

    let unwrap_slot = |slot: u16| -> Result<[u8; 32], Error> {
        let entry = bag.keys.get(&slot).ok_or_else(|| anyhow!("Missing key slot {slot}"))?;
        let (nonce_hex, ct_hex) = match entry {
            RawWrappedKey::Aes128GcmSivWrapped(n, c) => (n, c),
            RawWrappedKey::Aes256GcmSivWrapped(_) => {
                bail!("Unexpected Aes256GcmSivWrapped entry in null-policy keybag")
            }
        };
        let nonce = hex::decode(nonce_hex).context("decoding keybag nonce")?;
        let ct = hex::decode(ct_hex).context("decoding keybag ciphertext")?;
        let nonce_arr: [u8; 12] = nonce.try_into().map_err(|_| anyhow!("Invalid nonce length"))?;
        let pt = cipher
            .decrypt(&nonce_arr.into(), ct.as_slice())
            .map_err(|_| anyhow!("Failed to unwrap slot {slot} with NullKeySource"))?;
        let key: [u8; 32] = pt.try_into().map_err(|_| anyhow!("Invalid unwrapped key length"))?;
        Ok(key)
    };

    let data_key = unwrap_slot(0)?;
    let metadata_key = unwrap_slot(1)?;

    let crypt = CryptBase::new();
    crypt
        .add_wrapping_key(u128::to_le_bytes(0), data_key)
        .map_err(|e| anyhow!("add data key: {e:?}"))?;
    crypt
        .add_wrapping_key(u128::to_le_bytes(1), metadata_key)
        .map_err(|e| anyhow!("add metadata key: {e:?}"))?;
    crypt
        .set_active_key(KeyPurpose::Data, u128::to_le_bytes(0))
        .map_err(|e| anyhow!("set active data key: {e:?}"))?;
    crypt
        .set_active_key(KeyPurpose::Metadata, u128::to_le_bytes(1))
        .map_err(|e| anyhow!("set active metadata key: {e:?}"))?;
    Ok(Arc::new(crypt))
}

/// Enable verity on an existing file. Upon enabling verity, the file will be readonly.
pub async fn enable_verity(vol: &Arc<ObjectStore>, dst: &Path) -> Result<(), Error> {
    let dir = walk_dir(vol, dst.parent().unwrap()).await?;
    let filename = dst.file_name().unwrap().to_str().unwrap();
    let handle = if let Some((oid, _, _)) = dir.lookup(filename).await? {
        ObjectStore::open_object(vol, oid, HandleOptions::default()).await?
    } else {
        bail!("{} does not exist", filename);
    };

    handle
        .enable_verity(fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![0xFF; 8]),
            ..Default::default()
        })
        .await
}

pub async fn enable_casefold(vol: &Arc<ObjectStore>, dst: &Path) -> Result<(), Error> {
    walk_dir(vol, dst).await?.set_casefold(true).await
}

pub async fn enable_fscrypt(
    fs: &OpenFxFilesystem,
    vol: &Arc<ObjectStore>,
    dst: &Path,
    wrapping_key_id: WrappingKeyId,
) -> Result<(), Error> {
    let dir = walk_dir(vol, dst).await?;
    let mut transaction = fs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(dir.store().store_object_id(), dir.object_id())],
            Options::default(),
        )
        .await?;
    dir.set_wrapping_key(&mut transaction, wrapping_key_id).await?;
    transaction.commit().await?;
    Ok(())
}

/// Create a directory.
pub async fn mkdir(
    fs: &OpenFxFilesystem,
    vol: &Arc<ObjectStore>,
    path: &Path,
) -> Result<(), Error> {
    let dir = walk_dir(vol, path.parent().unwrap()).await?;
    let filename = path.file_name().unwrap().to_str().unwrap();
    let mut transaction = fs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), dir.object_id())],
            Options::default(),
        )
        .await?;
    if let Some(_) = dir.lookup(filename).await? {
        bail!("{} already exists", filename);
    }
    dir.create_child_dir(&mut transaction, &filename).await?;
    transaction.commit().await?;
    Ok(())
}

/// Create a symlink.
pub async fn symlink(
    fs: &OpenFxFilesystem,
    vol: &Arc<ObjectStore>,
    path: &Path,
    target: &[u8],
) -> Result<(), Error> {
    let dir = walk_dir(vol, path.parent().unwrap()).await?;
    let filename = path.file_name().unwrap().to_str().unwrap();
    let mut transaction = fs
        .root_store()
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), dir.object_id())],
            Options::default(),
        )
        .await?;
    if dir.lookup(filename).await?.is_some() {
        bail!("{} already exists", filename);
    }
    dir.create_symlink(&mut transaction, target, filename).await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn set_project_limit(
    vol: &Arc<ObjectStore>,
    project_id: ProjectId,
    byte_limit: u64,
    node_limit: u64,
) -> Result<(), Error> {
    vol.set_project_limit(project_id, byte_limit, node_limit).await
}

pub async fn set_project_for_node(
    vol: &Arc<ObjectStore>,
    project_id: ProjectId,
    path: &Path,
) -> Result<(), Error> {
    let dir = walk_dir(vol, path.parent().unwrap()).await?;
    let filename = path.file_name().unwrap().to_str().unwrap();
    let (node_id, _, _) = dir.lookup(filename).await?.ok_or(FxfsError::NotFound)?;
    vol.set_project_for_node(node_id, project_id).await
}

pub async fn set_posix_owner_for_node(
    vol: &Arc<ObjectStore>,
    uid: u32,
    gid: u32,
    path: &Path,
) -> Result<(), Error> {
    let dir = walk_dir(vol, path.parent().unwrap()).await?;
    let filename = path.file_name().unwrap().to_str().unwrap();
    let (node_id, _, _) = dir.lookup(filename).await?.ok_or(FxfsError::NotFound)?;
    let mut transaction = vol
        .new_transaction(
            lock_keys![LockKey::object(vol.store_object_id(), node_id)],
            Options::default(),
        )
        .await?;
    vol.update_attributes(
        &mut transaction,
        node_id,
        Some(&fio::MutableNodeAttributes { uid: Some(uid), gid: Some(gid), ..Default::default() }),
        None,
    )
    .await?;
    transaction.commit().await?;
    Ok(())
}

pub async fn set_extended_attribute_for_node(
    vol: &Arc<ObjectStore>,
    path: &Path,
    name: &[u8],
    value: &[u8],
) -> Result<(), Error> {
    let dir = walk_dir(vol, path.parent().unwrap()).await?;
    let filename = path.file_name().unwrap().to_str().unwrap();
    let (node_id, _, _) = dir.lookup(filename).await?.ok_or(FxfsError::NotFound)?;
    let handle = StoreObjectHandle::new(vol.clone(), node_id, HandleOptions::default(), false);
    handle
        .set_extended_attribute(name.to_vec(), value.to_vec(), SetExtendedAttributeMode::Set)
        .await
}

pub async fn open_device(
    file_path: &str,
    read_only: bool,
) -> Result<(DeviceHolder, Option<tempfile::TempPath>), Error> {
    let mut file = std::fs::OpenOptions::new().read(true).write(!read_only).open(file_path)?;

    let is_sparse = match SparseReader::is_sparse_file(&mut file) {
        Ok(res) => res,
        Err(_) => {
            file.seek(std::io::SeekFrom::Start(0))?;
            false
        }
    };

    if is_sparse {
        file.seek(std::io::SeekFrom::Start(0))?;
        let (mut temp_file, temp_path) = tempfile::NamedTempFile::new()?.into_parts();
        unsparse(&mut file, &mut temp_file)?;
        let device_file =
            std::fs::OpenOptions::new().read(true).write(!read_only).open(&*temp_path)?;
        let device = DeviceHolder::new(FileBackedDevice::new(device_file, 512));
        return Ok((device, Some(temp_path)));
    }

    file.seek(std::io::SeekFrom::Start(0))?;
    let device = DeviceHolder::new(FileBackedDevice::new(file, 512));
    Ok((device, None))
}

pub fn sparsify_and_save(temp_file_path: &std::path::Path, dst_path: &str) -> Result<(), Error> {
    let parent =
        std::path::Path::new(dst_path).parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut sparse_files =
        build_sparse_files("fxfs", temp_file_path.to_str().unwrap(), parent, u64::MAX)?;
    anyhow::ensure!(sparse_files.len() == 1, "Expected exactly one sparse file");
    let temp_path = sparse_files.pop().unwrap();
    temp_path.persist(dst_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fxfs::filesystem::{FxFilesystem, mkfs_with_volume};
    use fxfs_insecure_crypto::new_insecure_crypt;
    use sparse::builder::{DataSource, SparseImageBuilder};
    use tempfile::NamedTempFile;

    #[test]
    fn test_open_device_sparse() {
        let mut temp_file = NamedTempFile::new().unwrap();
        SparseImageBuilder::new().add_source(DataSource::Skip(4096)).build(&mut temp_file).unwrap();

        let (_, temp_path) = temp_file.into_parts();
        futures::executor::block_on(async {
            let (_device, open_path) =
                open_device(temp_path.to_str().unwrap(), true).await.unwrap();
            assert!(open_path.is_some());
        });
    }

    #[test]
    fn test_open_device_regular() {
        let mut temp_file = NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut temp_file, &[1, 2, 3, 4]).unwrap();

        futures::executor::block_on(async {
            let (_device, temp_path) =
                open_device(temp_file.path().to_str().unwrap(), true).await.unwrap();
            assert!(temp_path.is_none());
        });
    }

    #[test]
    fn test_sparsify_and_save() {
        let mut temp_file = NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut temp_file, &[0; 8192]).unwrap();

        let dst_file = NamedTempFile::new().unwrap();
        sparsify_and_save(temp_file.path(), dst_file.path().to_str().unwrap()).unwrap();

        let mut check_file = std::fs::File::open(dst_file.path()).unwrap();
        assert!(SparseReader::is_sparse_file(&mut check_file).unwrap());
    }

    #[fuchsia::test]
    async fn test_install_volume_preserves_other_volumes() {
        let target_file = NamedTempFile::new().unwrap();
        target_file.as_file().set_len(16 * 1024 * 1024).unwrap();
        let src_raw = NamedTempFile::new().unwrap();
        src_raw.as_file().set_len(4 * 1024 * 1024).unwrap();
        let src_raw_v2 = NamedTempFile::new().unwrap();
        src_raw_v2.as_file().set_len(4 * 1024 * 1024).unwrap();
        let mut src_sparse_padded = NamedTempFile::new().unwrap();

        let crypt: Arc<dyn Crypt> = Arc::new(new_insecure_crypt());

        // Populate target Fxfs with an unencrypted `blob` volume and an encrypted `data`
        // volume.
        {
            let (device, _) =
                open_device(target_file.path().to_str().unwrap(), false).await.unwrap();
            mkfs_with_volume(device, "blob", None).await.unwrap();
            let (device, _) =
                open_device(target_file.path().to_str().unwrap(), false).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let blob_vol = open_volume(&fs, "blob", None).await.unwrap();
            put(&fs, &blob_vol, Path::new("/old_x64_blob"), b"x64-bytes".to_vec()).await.unwrap();
            let data_vol = create_volume(&fs, "data", Some(crypt.clone())).await.unwrap();
            put(&fs, &data_vol, Path::new("/history.dat"), b"aged-stress-history".to_vec())
                .await
                .unwrap();
            fs.close().await.unwrap();
        }

        // Build a sparse replacement `blob` Fxfs image with 32 MiB of trailing `DontCare`
        // padding (larger than the 16 MiB target image) to verify trailing padding is skipped.
        {
            let (device, _) = open_device(src_raw.path().to_str().unwrap(), false).await.unwrap();
            mkfs_with_volume(device, "blob", None).await.unwrap();
            let (device, _) = open_device(src_raw.path().to_str().unwrap(), false).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let blob_vol = open_volume(&fs, "blob", None).await.unwrap();
            put(&fs, &blob_vol, Path::new("/new_arm64_blob"), b"arm64-bytes".to_vec())
                .await
                .unwrap();
            fs.close().await.unwrap();

            let raw_bytes = std::fs::read(src_raw.path()).unwrap().into_boxed_slice();
            SparseImageBuilder::new()
                .add_source(DataSource::Buffer(raw_bytes))
                .add_source(DataSource::Skip(32 * 1024 * 1024))
                .build(&mut src_sparse_padded)
                .unwrap();
        }

        // Build a second raw (non-sparse) replacement `blob` Fxfs image.
        {
            let (device, _) =
                open_device(src_raw_v2.path().to_str().unwrap(), false).await.unwrap();
            mkfs_with_volume(device, "blob", None).await.unwrap();
            let (device, _) =
                open_device(src_raw_v2.path().to_str().unwrap(), false).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let blob_vol = open_volume(&fs, "blob", None).await.unwrap();
            put(&fs, &blob_vol, Path::new("/raw_v2_blob"), b"raw-v2-bytes".to_vec()).await.unwrap();
            fs.close().await.unwrap();
        }

        // Verify reserved staging volume rejection, cleanup on failure, and sparse install.
        {
            let (device, _) =
                open_device(target_file.path().to_str().unwrap(), false).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let _ = fsck(&fs, false).await.unwrap();

            assert!(install_volume(&fs, src_sparse_padded.path(), "blob-image").await.is_err());
            assert!(install_volume(&fs, src_sparse_padded.path(), "nonexistent").await.is_err());
            let root = root_volume(fs.deref().clone()).await.unwrap();
            assert!(root.volume_directory().lookup("blob-image").await.unwrap().is_none());

            install_volume(&fs, src_sparse_padded.path(), "blob").await.unwrap();
            fs.close().await.unwrap();
            let _ = fsck(&fs, false).await.unwrap();
        }

        // Reopen read-only and verify `data` history is intact, `blob` was swapped, and both
        // volumes pass `fsck_volume`.
        {
            let (device, _) =
                open_device(target_file.path().to_str().unwrap(), true).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let data_vol = open_volume(&fs, "data", Some(crypt.clone())).await.unwrap();
            fsck::fsck_volume(fs.deref(), data_vol.store_object_id(), Some(crypt.clone()))
                .await
                .unwrap();
            assert_eq!(
                get(&data_vol, Path::new("/history.dat")).await.unwrap(),
                b"aged-stress-history"
            );
            let blob_vol = open_volume(&fs, "blob", None).await.unwrap();
            fsck::fsck_volume(fs.deref(), blob_vol.store_object_id(), None).await.unwrap();
            assert!(get(&blob_vol, Path::new("/old_x64_blob")).await.is_err());
            assert_eq!(get(&blob_vol, Path::new("/new_arm64_blob")).await.unwrap(), b"arm64-bytes");
            fs.close().await.unwrap();
        }

        // Replace `blob` again using a raw (non-sparse) source image and verify `fsck_volume`.
        {
            let (device, _) =
                open_device(target_file.path().to_str().unwrap(), false).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            install_volume(&fs, src_raw_v2.path(), "blob").await.unwrap();
            fs.close().await.unwrap();
            let _ = fsck(&fs, false).await.unwrap();
        }
        {
            let (device, _) =
                open_device(target_file.path().to_str().unwrap(), true).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let blob_vol = open_volume(&fs, "blob", None).await.unwrap();
            fsck::fsck_volume(fs.deref(), blob_vol.store_object_id(), None).await.unwrap();
            assert!(get(&blob_vol, Path::new("/new_arm64_blob")).await.is_err());
            assert_eq!(get(&blob_vol, Path::new("/raw_v2_blob")).await.unwrap(), b"raw-v2-bytes");
            fs.close().await.unwrap();
        }
    }

    #[fuchsia::test]
    async fn test_load_null_keybag_crypt() {
        let img = NamedTempFile::new().unwrap();
        img.as_file().set_len(8 * 1024 * 1024).unwrap();

        let (device, _) = open_device(img.path().to_str().unwrap(), false).await.unwrap();
        mkfs_with_volume(device, "unencrypted", None).await.unwrap();

        // Missing `/keys/fxfs-data` returns an error.
        {
            let (device, _) = open_device(img.path().to_str().unwrap(), true).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            assert!(load_null_keybag_crypt(&fs).await.is_err());
            fs.close().await.unwrap();
        }

        let mut null_key = [0u8; 16];
        null_key[..7].copy_from_slice(b"zxcrypt");
        let cipher = Aes128GcmSiv::new(&null_key.into());
        let wrap = |nonce: [u8; 12], raw_key: [u8; 32]| -> serde_json::Value {
            let ct = cipher.encrypt(&nonce.into(), raw_key.as_slice()).unwrap();
            serde_json::json!({
                "Aes128GcmSivWrapped": [hex::encode(nonce), hex::encode(ct)]
            })
        };

        let write_keybag = |json_bytes: Vec<u8>| {
            let path = img.path().to_str().unwrap().to_string();
            async move {
                let (device, _) = open_device(&path, false).await.unwrap();
                let fs = FxFilesystem::open(device).await.unwrap();
                let unencrypted = open_volume(&fs, "unencrypted", None).await.unwrap();
                let _ = mkdir(&fs, &unencrypted, Path::new("/keys")).await;
                let _ = unlink(&fs, &unencrypted, Path::new("/keys/fxfs-data")).await;
                put(&fs, &unencrypted, Path::new("/keys/fxfs-data"), json_bytes).await.unwrap();
                fs.close().await.unwrap();
            }
        };

        // Invalid keybag variants must all return errors.
        for bad_json in [
            serde_json::json!({"version": 2, "keys": {}}),
            serde_json::json!({
                "version": 1,
                "keys": {
                    "0": {"Aes256GcmSivWrapped": ["00", "00"]},
                    "1": wrap([1u8; 12], [2u8; 32]),
                }
            }),
            serde_json::json!({
                "version": 1,
                "keys": {
                    "0": {"Aes128GcmSivWrapped": ["zz", "00"]},
                    "1": wrap([1u8; 12], [2u8; 32]),
                }
            }),
            serde_json::json!({
                "version": 1,
                "keys": {
                    "0": {"Aes128GcmSivWrapped": ["0000", "00"]},
                    "1": wrap([1u8; 12], [2u8; 32]),
                }
            }),
        ] {
            write_keybag(serde_json::to_vec(&bad_json).unwrap()).await;
            let (device, _) = open_device(img.path().to_str().unwrap(), true).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            assert!(load_null_keybag_crypt(&fs).await.is_err());
            fs.close().await.unwrap();
        }

        // Valid NullKeySource keybag unwraps slots 0 and 1 and works with an encrypted volume.
        let valid_json = serde_json::json!({
            "version": 1,
            "keys": {
                "0": wrap([1u8; 12], [0x11u8; 32]),
                "1": wrap([2u8; 12], [0x22u8; 32]),
            }
        });
        write_keybag(serde_json::to_vec(&valid_json).unwrap()).await;

        {
            let (device, _) = open_device(img.path().to_str().unwrap(), false).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let crypt = load_null_keybag_crypt(&fs).await.unwrap();
            let data_vol = create_volume(&fs, "data", Some(crypt)).await.unwrap();
            put(&fs, &data_vol, Path::new("/secret.txt"), b"hello".to_vec()).await.unwrap();
            fs.close().await.unwrap();
        }
        {
            let (device, _) = open_device(img.path().to_str().unwrap(), true).await.unwrap();
            let fs = FxFilesystem::open(device).await.unwrap();
            let crypt = load_null_keybag_crypt(&fs).await.unwrap();
            let data_vol = open_volume(&fs, "data", Some(crypt.clone())).await.unwrap();
            fsck::fsck_volume(fs.deref(), data_vol.store_object_id(), Some(crypt)).await.unwrap();
            assert_eq!(get(&data_vol, Path::new("/secret.txt")).await.unwrap(), b"hello");
            fs.close().await.unwrap();
        }
    }
}
