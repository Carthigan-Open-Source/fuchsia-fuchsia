// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::harness::{
    BLOCK_SIZE, DISK_SIZE, MapperMode, TestDisk, connect_crypt, persist_journal_flush_barrier,
    read_vmo_unblocked, verify_vmo_mmap_eq,
};
use anyhow::{Context, Error, ensure};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_fs_startup::{CreateOptions, MountOptions, VolumeMarker};
use fidl_fuchsia_fxfs::RemoteVolumeMarker;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block as fblock;
use fuchsia_component::client::connect_to_named_protocol_at_dir_root;
use std::collections::{BTreeSet, HashSet};
use test_case::test_case;

const VERITY_VOLUME_NAME: &str = "verity";
const VERITY_FILE_NAME: &str = "verity_file";

struct VerityFileLayout {
    object_id: u64,
    data_blocks: Vec<u64>,
    merkle_blocks: Vec<u64>,
}

fn make_payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let block = (i / BLOCK_SIZE as usize) as u8;
            let off = (i % BLOCK_SIZE as usize) as u8;
            seed.wrapping_add(block.wrapping_mul(31)).wrapping_add(off)
        })
        .collect()
}

fn unique_ordered_intersection(writes: &[u64], reads: &BTreeSet<u64>) -> Vec<u64> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for &block in writes {
        if reads.contains(&block) && seen.insert(block) {
            result.push(block);
        }
    }
    result
}

async fn mount_options(encrypted: bool) -> Result<MountOptions, Error> {
    Ok(MountOptions {
        crypt: if encrypted { Some(connect_crypt().await?) } else { None },
        ..Default::default()
    })
}

async fn read_file_range_loop(
    file: &fio::FileProxy,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, zx::Status> {
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let remaining = len - out.len();
        let to_read = remaining.min(fio::MAX_BUF as usize) as u64;
        let chunk = file
            .read_at(to_read, offset + out.len() as u64)
            .await
            .map_err(|_| zx::Status::PEER_CLOSED)?
            .map_err(zx::Status::err_from_raw)?;
        if chunk.is_empty() {
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn setup_verity_file(
    disk: &TestDisk,
    encrypted: bool,
    payload: &[u8],
) -> Result<VerityFileLayout, Error> {
    disk.format_fxfs().await?;

    let (object_id, data_writes, verity_writes) = {
        let serving = disk.serve_fxfs(false).await?;
        let volume = serving
            .create_volume(
                VERITY_VOLUME_NAME,
                CreateOptions::default(),
                mount_options(encrypted).await?,
            )
            .await
            .context("Failed to create volume")?;

        volume
            .root()
            .sync()
            .await
            .context("FIDL error on warmup sync")?
            .map_err(zx::Status::err_from_raw)
            .context("Warmup sync failed")?;

        disk.tracker().clear_writes();
        let file = fuchsia_fs::directory::open_file(
            volume.root(),
            VERITY_FILE_NAME,
            fio::Flags::FLAG_MAYBE_CREATE | fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .await
        .context("Failed to create test file")?;
        fuchsia_fs::file::write(&file, payload).await.context("Failed to write test file")?;
        fuchsia_fs::file::close(file).await.context("Failed to close writable test file")?;
        volume
            .root()
            .sync()
            .await
            .context("FIDL error on data sync")?
            .map_err(zx::Status::err_from_raw)
            .context("Data sync failed")?;
        let data_writes = disk.tracker().take_writes();

        let file = fuchsia_fs::directory::open_file(
            volume.root(),
            VERITY_FILE_NAME,
            fio::PERM_READABLE | fio::Flags::PERM_UPDATE_ATTRIBUTES,
        )
        .await
        .context("Failed to reopen test file for enable_verity")?;
        disk.tracker().clear_writes();
        file.enable_verity(&fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![0x5au8; 8]),
            ..Default::default()
        })
        .await
        .context("FIDL error on enable_verity")?
        .map_err(zx::Status::err_from_raw)
        .context("enable_verity failed")?;

        let (_mutable_attrs, immutable_attrs) = file
            .get_attributes(
                fio::NodeAttributesQuery::ID
                    | fio::NodeAttributesQuery::VERITY_ENABLED
                    | fio::NodeAttributesQuery::ROOT_HASH,
            )
            .await
            .context("FIDL error on get_attributes")?
            .map_err(zx::Status::err_from_raw)
            .context("get_attributes failed")?;
        ensure!(immutable_attrs.verity_enabled == Some(true), "Expected verity_enabled == true");
        ensure!(immutable_attrs.root_hash.is_some(), "Expected root_hash to be populated");
        let object_id = immutable_attrs.id.context("Expected object ID attribute")?;

        fuchsia_fs::file::close(file).await.context("Failed to close verity file")?;
        volume
            .root()
            .sync()
            .await
            .context("FIDL error on verity sync")?
            .map_err(zx::Status::err_from_raw)
            .context("Verity sync failed")?;
        let verity_writes = disk.tracker().take_writes();

        persist_journal_flush_barrier(&serving, volume.root()).await?;
        serving.shutdown().await.context("Failed to shutdown Fxfs after setup")?;
        (object_id, data_writes, verity_writes)
    };

    // TODO(https://fxbug.dev/592826543): Use the `MappingProvider` protocol (like the blob
    // tests) to discover physical data and Merkle blocks instead of tracking cold-mount reads.
    // Cold-mount discovery: warm volume directory so only file data & fsverity Merkle reads are
    // observed after `clear_reads()`.
    let file_reads = {
        let serving = disk.serve_fxfs(false).await?;
        let volume = serving
            .open_volume(VERITY_VOLUME_NAME, mount_options(encrypted).await?)
            .await
            .context("Failed to open volume on cold mount")?;
        let _entries = fuchsia_fs::directory::readdir(volume.root())
            .await
            .context("Failed to warm volume directory")?;

        disk.tracker().clear_reads();
        let file =
            fuchsia_fs::directory::open_file(volume.root(), VERITY_FILE_NAME, fio::PERM_READABLE)
                .await
                .context("Failed to open verity file on cold mount")?;

        let read_bytes = read_file_range_loop(&file, 0, payload.len())
            .await
            .map_err(|s| anyhow::anyhow!("File.ReadAt failed on happy path: {s}"))?;
        ensure!(read_bytes == payload, "File.ReadAt happy-path mismatch");

        let vmo = file
            .get_backing_memory(fio::VmoFlags::READ)
            .await
            .context("FIDL error on GetBackingMemory")?
            .map_err(zx::Status::err_from_raw)
            .context("GetBackingMemory failed on happy path")?;
        let vmo_bytes =
            read_vmo_unblocked(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?, 0, payload.len())
                .await
                .map_err(|s| anyhow::anyhow!("VMO read failed on happy path: {s}"))?;
        ensure!(vmo_bytes == payload, "GetBackingMemory VMO happy-path mismatch");
        verify_vmo_mmap_eq(&vmo, payload).await?;

        let file_reads = disk.tracker().take_reads();
        drop(vmo);
        fuchsia_fs::file::close(file).await.context("Failed to close verity file")?;
        serving.shutdown().await.context("Failed to shutdown Fxfs after discovery")?;
        file_reads
    };

    let data_blocks = unique_ordered_intersection(&data_writes, &file_reads);
    let data_write_set: HashSet<u64> = data_writes.iter().copied().collect();
    let verity_only_writes: Vec<u64> =
        verity_writes.into_iter().filter(|b| !data_write_set.contains(b)).collect();
    let merkle_blocks = unique_ordered_intersection(&verity_only_writes, &file_reads);

    ensure!(!data_blocks.is_empty(), "Failed to locate physical data blocks for verity file");
    ensure!(!merkle_blocks.is_empty(), "Failed to locate physical Merkle blocks for verity file");

    Ok(VerityFileLayout { object_id, data_blocks, merkle_blocks })
}

async fn try_read_file_and_vmo(
    disk: &TestDisk,
    encrypted: bool,
    offset: u64,
    len: usize,
) -> Result<(Result<Vec<u8>, zx::Status>, Result<Vec<u8>, zx::Status>), Error> {
    let serving = disk.serve_fxfs(false).await?;
    let volume = serving
        .open_volume(VERITY_VOLUME_NAME, mount_options(encrypted).await?)
        .await
        .context("Failed to open volume")?;

    let (file_res, vmo_res) =
        match fuchsia_fs::directory::open_file(volume.root(), VERITY_FILE_NAME, fio::PERM_READABLE)
            .await
        {
            Ok(file) => {
                let file_res = read_file_range_loop(&file, offset, len).await;
                let vmo_res = match file
                    .get_backing_memory(fio::VmoFlags::READ)
                    .await
                    .context("FIDL error on GetBackingMemory")?
                    .map_err(zx::Status::err_from_raw)
                {
                    Ok(vmo) => read_vmo_unblocked(vmo, offset, len).await,
                    Err(status) => Err(status),
                };
                let _ = fuchsia_fs::file::close(file).await;
                (file_res, vmo_res)
            }
            Err(fuchsia_fs::node::OpenError::OpenError(status)) => (Err(status), Err(status)),
            Err(err) => {
                serving.shutdown().await.context("Failed to shutdown Fxfs after open error")?;
                return Err(err.into());
            }
        };

    serving.shutdown().await.context("Failed to shutdown Fxfs")?;
    Ok((file_res, vmo_res))
}

async fn try_read_remote_volume(
    disk: &TestDisk,
    object_id: u64,
    len: usize,
    verify_mmap_expected: Option<&[u8]>,
) -> Result<Result<Vec<u8>, zx::Status>, Error> {
    let serving = disk.serve_fxfs(false).await?;
    let volume_proxy = connect_to_named_protocol_at_dir_root::<VolumeMarker>(
        serving.exposed_dir(),
        &format!("volumes/{VERITY_VOLUME_NAME}"),
    )
    .context("Failed to connect to startup Volume protocol")?;
    let (remote_proxy, remote_server) = create_proxy::<RemoteVolumeMarker>();
    if let Err(status) = volume_proxy
        .mount_remote(mount_options(true).await?, remote_server)
        .await
        .context("FIDL error on MountRemote")?
        .map_err(zx::Status::err_from_raw)
    {
        serving.shutdown().await.context("Failed to shutdown Fxfs")?;
        return Ok(Err(status));
    }

    let result = match remote_proxy
        .get_backing_memory(object_id, fio::VmoFlags::READ)
        .await
        .context("FIDL error on RemoteVolume.GetBackingMemory")?
        .map_err(zx::Status::err_from_raw)
    {
        Ok(vmo) => {
            match read_vmo_unblocked(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?, 0, len).await {
                Ok(bytes) => {
                    if let Some(expected) = verify_mmap_expected {
                        verify_vmo_mmap_eq(&vmo, expected).await?;
                    }
                    Ok(bytes)
                }
                Err(status) => Err(status),
            }
        }
        Err(status) => Err(status),
    };

    remote_proxy
        .close()
        .await
        .context("FIDL error on RemoteVolume.Close")?
        .map_err(zx::Status::err_from_raw)
        .context("RemoteVolume.Close failed")?;
    serving.shutdown().await.context("Failed to shutdown Fxfs")?;
    Ok(result)
}

async fn verify_file_corruption_and_restore(
    disk: &TestDisk,
    encrypted: bool,
    byte_offset: u64,
    read_offset: u64,
    expected_slice: &[u8],
    label: &str,
) -> Result<(), Error> {
    let orig = disk.flip_byte(byte_offset)?;
    let (file_res, vmo_res) =
        try_read_file_and_vmo(disk, encrypted, read_offset, expected_slice.len()).await?;
    ensure!(
        file_res == Err(zx::Status::IO_DATA_INTEGRITY),
        "{label}: expected File.ReadAt IO_DATA_INTEGRITY, got {file_res:?}"
    );
    ensure!(
        vmo_res == Err(zx::Status::IO_DATA_INTEGRITY),
        "{label}: expected GetBackingMemory VMO IO_DATA_INTEGRITY, got {vmo_res:?}"
    );

    disk.write_byte(byte_offset, orig)?;
    let (restored_file, restored_vmo) =
        try_read_file_and_vmo(disk, encrypted, read_offset, expected_slice.len()).await?;
    ensure!(
        restored_file.as_deref() == Ok(expected_slice),
        "{label}: restored File.ReadAt mismatch: {restored_file:?}"
    );
    ensure!(
        restored_vmo.as_deref() == Ok(expected_slice),
        "{label}: restored GetBackingMemory VMO mismatch: {restored_vmo:?}"
    );
    Ok(())
}

async fn verify_remote_corruption_and_restore(
    disk: &TestDisk,
    object_id: u64,
    byte_offset: u64,
    expected: &[u8],
    label: &str,
) -> Result<(), Error> {
    let orig = disk.flip_byte(byte_offset)?;
    let corrupt_res = try_read_remote_volume(disk, object_id, expected.len(), None).await?;
    ensure!(
        corrupt_res == Err(zx::Status::IO_DATA_INTEGRITY),
        "{label}: expected RemoteVolume IO_DATA_INTEGRITY, got {corrupt_res:?}"
    );

    disk.write_byte(byte_offset, orig)?;
    let restored_res =
        try_read_remote_volume(disk, object_id, expected.len(), Some(expected)).await?;
    ensure!(
        restored_res.as_deref() == Ok(expected),
        "{label}: restored RemoteVolume read mismatch: {restored_res:?}"
    );
    Ok(())
}

#[test_case(false, 0x10; "unencrypted")]
#[test_case(true, 0x20; "encrypted")]
#[fuchsia::test(threads = 4)]
async fn test_fsverity_file_corruption(encrypted: bool, seed: u8) -> Result<(), Error> {
    let disk = TestDisk::new_with_gpt().await?;
    let payload = make_payload(32 * 1024, seed);
    let layout = setup_verity_file(&disk, encrypted, &payload).await?;
    let mode = if encrypted { "encrypted" } else { "unencrypted" };

    verify_file_corruption_and_restore(
        &disk,
        encrypted,
        layout.data_blocks[0] * BLOCK_SIZE,
        0,
        &payload,
        &format!("{mode} data block 0"),
    )
    .await?;

    for (idx, &merkle_block) in layout.merkle_blocks.iter().enumerate() {
        verify_file_corruption_and_restore(
            &disk,
            encrypted,
            merkle_block * BLOCK_SIZE,
            0,
            &payload,
            &format!("{mode} merkle block {idx}"),
        )
        .await?;
    }

    disk.shutdown().await
}

async fn check_corrupted_merkle_range(
    disk: &TestDisk,
    read_offset: u64,
    expected_slice: &[u8],
    label: &str,
) -> Result<bool, Error> {
    let (file_res, vmo_res) =
        try_read_file_and_vmo(disk, true, read_offset, expected_slice.len()).await?;
    ensure!(
        file_res == Err(zx::Status::IO_DATA_INTEGRITY) || file_res.as_deref() == Ok(expected_slice),
        "{label}: unexpected File.ReadAt result {file_res:?}"
    );
    ensure!(
        vmo_res == Err(zx::Status::IO_DATA_INTEGRITY) || vmo_res.as_deref() == Ok(expected_slice),
        "{label}: unexpected GetBackingMemory result {vmo_res:?}"
    );
    ensure!(
        file_res == vmo_res,
        "{label}: File.ReadAt ({file_res:?}) disagreed with GetBackingMemory ({vmo_res:?})"
    );
    Ok(file_res == Err(zx::Status::IO_DATA_INTEGRITY))
}

async fn verify_no_mapper_rejects_corruption(
    disk: &TestDisk,
    object_id: u64,
    byte_offset: u64,
    len: usize,
    label: &str,
) -> Result<(), Error> {
    let orig = disk.flip_byte(byte_offset)?;
    let (file_res, vmo_res) = try_read_file_and_vmo(disk, true, 0, len).await?;
    ensure!(
        matches!(file_res, Err(zx::Status::IO_DATA_INTEGRITY | zx::Status::NOT_SUPPORTED)),
        "no-Mapper File.ReadAt must reject {label}, got {file_res:?}"
    );
    ensure!(
        matches!(vmo_res, Err(zx::Status::IO_DATA_INTEGRITY | zx::Status::NOT_SUPPORTED)),
        "no-Mapper GetBackingMemory must reject {label}, got {vmo_res:?}"
    );
    let remote_res = try_read_remote_volume(disk, object_id, len, None).await?;
    ensure!(
        matches!(remote_res, Err(zx::Status::IO_DATA_INTEGRITY | zx::Status::NOT_SUPPORTED)),
        "no-Mapper RemoteVolume must reject {label}, got {remote_res:?}"
    );
    disk.write_byte(byte_offset, orig)?;
    Ok(())
}

#[fuchsia::test(threads = 4)]
async fn test_fsverity_encrypted_multilevel_merkle_corruption() -> Result<(), Error> {
    let disk = TestDisk::new_with_gpt().await?;
    let payload = make_payload(520 * 1024, 0x30);
    let layout = setup_verity_file(&disk, true, &payload).await?;
    ensure!(
        layout.merkle_blocks.len() >= 3,
        "Expected at least 3 Merkle blocks (leaf0, leaf1, descriptor) for 520 KiB file, got {}",
        layout.merkle_blocks.len()
    );

    // TODO(https://fxbug.dev/592826543): Use the `MappingProvider` protocol (like the blob
    // tests) to discover physical blocks instead of tracking a cold targeted read.
    // Discover a physical block backing offset `512 * 1024` (covered by leaf block 1) via a cold
    // targeted read after warming the directory.
    let high_offset = 512 * 1024u64;
    let high_tail = &payload[high_offset as usize..];
    let high_block = {
        let serving = disk.serve_fxfs(false).await?;
        let volume = serving.open_volume(VERITY_VOLUME_NAME, mount_options(true).await?).await?;
        let _entries = fuchsia_fs::directory::readdir(volume.root()).await?;

        disk.tracker().clear_reads();
        let file =
            fuchsia_fs::directory::open_file(volume.root(), VERITY_FILE_NAME, fio::PERM_READABLE)
                .await?;
        let chunk = read_file_range_loop(&file, high_offset, BLOCK_SIZE as usize)
            .await
            .map_err(|s| anyhow::anyhow!("Targeted high-offset read failed: {s}"))?;
        ensure!(
            chunk == &payload[high_offset as usize..high_offset as usize + BLOCK_SIZE as usize],
            "Targeted high-offset readback mismatch"
        );
        let reads = disk.tracker().take_reads();
        fuchsia_fs::file::close(file).await?;
        serving.shutdown().await?;

        layout
            .data_blocks
            .iter()
            .copied()
            .filter(|b| reads.contains(b))
            .last()
            .context("Failed to identify high-offset physical data block")?
    };

    // Read the entire tail (`high_offset..payload.len()`) so `high_block` is guaranteed to lie
    // within the requested read range regardless of readahead window size.
    verify_file_corruption_and_restore(
        &disk,
        true,
        high_block * BLOCK_SIZE,
        high_offset,
        high_tail,
        "multilevel high-offset data block",
    )
    .await?;

    let low_slice = &payload[..BLOCK_SIZE as usize];
    let mut low_failures = 0usize;
    let mut high_failures = 0usize;
    let mut total_failures = 0usize;
    for (idx, &merkle_block) in layout.merkle_blocks.iter().enumerate() {
        let byte_offset = merkle_block * BLOCK_SIZE;
        let orig = disk.flip_byte(byte_offset)?;
        let low_failed = check_corrupted_merkle_range(
            &disk,
            0,
            low_slice,
            &format!("multilevel merkle block {idx} low"),
        )
        .await?;
        let high_failed = check_corrupted_merkle_range(
            &disk,
            high_offset,
            high_tail,
            &format!("multilevel merkle block {idx} high"),
        )
        .await?;
        disk.write_byte(byte_offset, orig)?;

        let (restored_low_file, restored_low_vmo) =
            try_read_file_and_vmo(&disk, true, 0, low_slice.len()).await?;
        ensure!(restored_low_file.as_deref() == Ok(low_slice), "restored low File.ReadAt mismatch");
        ensure!(restored_low_vmo.as_deref() == Ok(low_slice), "restored low VMO mismatch");
        let (restored_high_file, restored_high_vmo) =
            try_read_file_and_vmo(&disk, true, high_offset, high_tail.len()).await?;
        ensure!(
            restored_high_file.as_deref() == Ok(high_tail),
            "restored high File.ReadAt mismatch"
        );
        ensure!(restored_high_vmo.as_deref() == Ok(high_tail), "restored high VMO mismatch");

        if low_failed {
            low_failures += 1;
        }
        if high_failed {
            high_failures += 1;
        }
        if low_failed || high_failed {
            total_failures += 1;
        }
    }
    ensure!(
        low_failures >= 2 && high_failures >= 2 && total_failures >= 3,
        "Expected >=2 low, >=2 high, and >=3 total Merkle block failures across \
         leaf0/leaf1/descriptor; got low={low_failures}, high={high_failures}, \
         total={total_failures}"
    );

    disk.shutdown().await
}

#[fuchsia::test(threads = 4)]
async fn test_fsverity_remote_volume_corruption() -> Result<(), Error> {
    let disk = TestDisk::new_with_gpt().await?;
    let payload = make_payload(32 * 1024, 0x40);
    let layout = setup_verity_file(&disk, true, &payload).await?;

    let happy = try_read_remote_volume(&disk, layout.object_id, payload.len(), Some(&payload))
        .await?
        .map_err(|s| anyhow::anyhow!("RemoteVolume happy-path read failed: {s}"))?;
    ensure!(happy == payload, "RemoteVolume happy-path mismatch");

    verify_remote_corruption_and_restore(
        &disk,
        layout.object_id,
        layout.data_blocks[0] * BLOCK_SIZE,
        &payload,
        "remote_volume data block 0",
    )
    .await?;

    for (idx, &merkle_block) in layout.merkle_blocks.iter().enumerate() {
        verify_remote_corruption_and_restore(
            &disk,
            layout.object_id,
            merkle_block * BLOCK_SIZE,
            &payload,
            &format!("remote_volume merkle block {idx}"),
        )
        .await?;
    }

    disk.shutdown().await
}

#[fuchsia::test(threads = 4)]
async fn test_fsverity_without_mapper_rejects_corrupted_file() -> Result<(), Error> {
    let payload = make_payload(32 * 1024, 0x50);
    let vmo = zx::Vmo::create(DISK_SIZE).context("Failed to create disk VMO")?;

    let layout = {
        let disk = TestDisk::new_direct(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?,
            MapperMode::Enabled,
        )?;
        let layout = setup_verity_file(&disk, true, &payload).await?;
        disk.shutdown().await?;
        layout
    };

    let disk = TestDisk::new_direct(vmo, MapperMode::Disabled)?;

    let block = disk.connect_block()?;
    let (_mapper_client, mapper_server) = create_proxy::<fblock::MapperMarker>();
    let mapper_res = block
        .connect_mapper(mapper_server)
        .await
        .context("FIDL error on Block.ConnectMapper")?
        .map_err(zx::Status::err_from_raw);
    ensure!(
        mapper_res == Err(zx::Status::NOT_SUPPORTED),
        "Expected Block.ConnectMapper to fail with NOT_SUPPORTED, got {mapper_res:?}"
    );

    // Uncorrupted reads without a Mapper must either fail closed with `NOT_SUPPORTED` or serve
    // intact data if a verified software fallback is used.
    let (file_res, vmo_res) = try_read_file_and_vmo(&disk, true, 0, payload.len()).await?;
    ensure!(
        file_res.as_deref() == Ok(payload.as_slice()) || file_res == Err(zx::Status::NOT_SUPPORTED),
        "Unexpected no-Mapper uncorrupted File.ReadAt result: {file_res:?}"
    );
    ensure!(
        vmo_res.as_deref() == Ok(payload.as_slice()) || vmo_res == Err(zx::Status::NOT_SUPPORTED),
        "Unexpected no-Mapper uncorrupted GetBackingMemory result: {vmo_res:?}"
    );
    let remote_res = try_read_remote_volume(&disk, layout.object_id, payload.len(), None).await?;
    ensure!(
        remote_res.as_deref() == Ok(payload.as_slice())
            || remote_res == Err(zx::Status::NOT_SUPPORTED),
        "Unexpected no-Mapper uncorrupted RemoteVolume result: {remote_res:?}"
    );

    verify_no_mapper_rejects_corruption(
        &disk,
        layout.object_id,
        layout.data_blocks[0] * BLOCK_SIZE,
        payload.len(),
        "corrupted data",
    )
    .await?;
    verify_no_mapper_rejects_corruption(
        &disk,
        layout.object_id,
        layout.merkle_blocks[0] * BLOCK_SIZE,
        payload.len(),
        "corrupted Merkle block",
    )
    .await?;

    disk.shutdown().await
}
