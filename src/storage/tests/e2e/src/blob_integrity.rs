// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::harness::{
    BLOCK_SIZE, GPT_PARTITION_START_BLOCK, TestDisk, persist_journal_flush_barrier,
    read_vmo_unblocked, verify_vmo_mmap_eq,
};
use anyhow::{Context, Error, anyhow, bail, ensure};
use blob_pager_and_verifier::BlobPagerAndVerifier;
use blob_writer::BlobWriter;
use delivery_blob::{CompressionMode, Type1Blob, Type3Blob};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_fs_startup::{CreateOptions, MountOptions};
use fidl_fuchsia_fxfs::BlobCreatorMarker;
use fidl_fuchsia_storage_mapping::{MappingProviderMarker, MappingProviderProxy};
use fuchsia_component::client::connect_to_protocol_at_dir_svc;
use fuchsia_merkle::{Hash, MerkleRootBuilder};

fn decode_extent_blocks(
    encoded: impl IntoIterator<Item = u64>,
    device_offset: u64,
    label: &str,
) -> Result<Vec<u64>, Error> {
    let extents = mapping::Extents::from_encoded(encoded, device_offset)
        .ok_or_else(|| anyhow!("Failed to decode {label} extents"))?;
    let mut blocks = Vec::new();
    for extent in extents.iter_extents(0) {
        let off =
            extent.device_offset().ok_or_else(|| anyhow!("Expected non-sparse {label} extent"))?;
        let start_block = GPT_PARTITION_START_BLOCK + off / BLOCK_SIZE;
        let block_count = extent.len().div_ceil(BLOCK_SIZE);
        blocks.extend(start_block..start_block + block_count);
    }
    Ok(blocks)
}

/// Queries the physical disk block indices for `hash`'s data and `BLOB_METADATA` extents via the
/// public `MappingProvider` protocol.
async fn get_blob_physical_extents(
    mapping_provider: &MappingProviderProxy,
    hash: &Hash,
) -> Result<(Vec<u64>, Vec<u64>), Error> {
    let (session_proxy, session_server) = create_proxy();
    let mapping_vmo = mapping_provider
        .open_session(session_server)
        .await
        .context("FIDL error on MappingProvider.OpenSession")?
        .map_err(zx::Status::err_from_raw)
        .context("MappingProvider.OpenSession failed")?;
    let mut receiver = vmo_fifo::Receiver::<mapping::RawMappingCommand>::new(
        mapping_vmo,
        mapping::PENDING_COMMANDS_CAPACITY,
    )
    .context("Failed to create mapping receiver")?;

    let key = 1u64;
    session_proxy
        .open(key, hash.as_bytes())
        .await
        .context("FIDL error on MappingSession.Open")?
        .map_err(zx::Status::err_from_raw)
        .context("MappingSession.Open failed")?;

    let msg = receiver.peek().context("Failed to peek Mappings command")?;
    let cmd = mapping::MappingCommand::try_from(*msg).context("Invalid MappingCommand")?;
    let (offset, extent_count, metadata_count, device_offset) = match cmd {
        mapping::MappingCommand::Mappings {
            offset,
            extent_count,
            metadata_count,
            device_offset,
            ..
        } => (offset, extent_count, metadata_count, device_offset),
        other => bail!("Expected Mappings command, got {other:?}"),
    };
    ensure!(extent_count > 0, "Expected at least one data extent");

    let extent_bytes_len = (extent_count as usize) * size_of::<u64>();
    let metadata_bytes_len = (metadata_count as usize) * size_of::<u64>();
    let payload = msg.payload_slice(offset, (extent_bytes_len + metadata_bytes_len) as u32);

    let data_blocks = decode_extent_blocks(
        payload.subslice(0..extent_bytes_len).iter_as::<u64>(),
        device_offset,
        "data",
    )?;
    let metadata_blocks = if metadata_count > 0 {
        decode_extent_blocks(
            payload
                .subslice(extent_bytes_len..extent_bytes_len + metadata_bytes_len)
                .iter_as::<u64>(),
            device_offset,
            "metadata",
        )?
    } else {
        Vec::new()
    };

    msg.pop().context("Failed to pop Mappings command")?;
    session_proxy
        .close(key)
        .await
        .context("FIDL error on MappingSession.Close")?
        .map_err(zx::Status::err_from_raw)
        .context("MappingSession.Close failed")?;

    Ok((data_blocks, metadata_blocks))
}

async fn read_blob_via_mapper(
    disk: &TestDisk,
    hash: &Hash,
    expected_len: usize,
    verify_mmap_expected: Option<&[u8]>,
) -> Result<Result<Vec<u8>, zx::Status>, Error> {
    let serving = disk.serve_fxfs(true).await?;
    let volume = serving
        .open_volume(
            "blob",
            MountOptions {
                as_blob: Some(true),
                use_driver_blob_paging: Some(true),
                ..Default::default()
            },
        )
        .await
        .context("Failed to open blob volume")?;

    let mapping_provider =
        connect_to_protocol_at_dir_svc::<MappingProviderMarker>(volume.exposed_dir())
            .context("Failed to connect to MappingProvider")?;
    let mapper = disk.connect_mapper().context("Failed to connect to Mapper")?;
    let blob_pager = BlobPagerAndVerifier::new(&mapping_provider, &mapper)
        .await
        .context("Failed to create BlobPagerAndVerifier")?;

    let result = match blob_pager.create_vmo(hash).await {
        Ok(vmo) => match read_vmo_unblocked(
            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?,
            0,
            expected_len,
        )
        .await
        {
            Ok(bytes) => {
                if let Some(expected) = verify_mmap_expected {
                    verify_vmo_mmap_eq(&vmo, expected).await?;
                }
                Ok(bytes)
            }
            Err(status) => Err(status),
        },
        Err(err) => {
            let status =
                err.root_cause().downcast_ref::<zx::Status>().copied().ok_or_else(|| {
                    err.context("Expected zx::Status failure from BlobPagerAndVerifier::create_vmo")
                })?;
            Err(status)
        }
    };

    drop(blob_pager);
    serving.shutdown().await.context("Failed to shutdown Fxfs")?;
    Ok(result)
}

async fn verify_blob_corruption_and_restore(
    disk: &TestDisk,
    hash: &Hash,
    expected_data: &[u8],
    byte_offset: u64,
    label: &str,
) -> Result<(), Error> {
    let orig = disk.flip_byte(byte_offset)?;
    let corrupt_read = read_blob_via_mapper(disk, hash, expected_data.len(), None).await?;
    ensure!(
        corrupt_read == Err(zx::Status::IO_DATA_INTEGRITY),
        "{label}: expected IO_DATA_INTEGRITY, got {corrupt_read:?}"
    );
    disk.write_byte(byte_offset, orig)?;

    let restored_read = read_blob_via_mapper(disk, hash, expected_data.len(), Some(expected_data))
        .await?
        .map_err(|s| anyhow!("{label}: restored blob read failed: {s}"))?;
    ensure!(restored_read == expected_data, "{label}: restored blob readback mismatch");
    Ok(())
}

async fn write_and_verify_blob_corruption(
    delivery_data: Vec<u8>,
    expected_data: Vec<u8>,
    hash: Hash,
    expect_metadata: bool,
) -> Result<(), Error> {
    let disk = TestDisk::new_with_gpt().await?;
    disk.format_fxfs().await?;

    let (data_blocks, metadata_blocks) = {
        let serving = disk.serve_fxfs(true).await?;
        let volume = serving
            .create_volume(
                "blob",
                CreateOptions::default(),
                MountOptions {
                    as_blob: Some(true),
                    use_driver_blob_paging: Some(true),
                    ..Default::default()
                },
            )
            .await
            .context("Failed to create blob volume")?;

        let blob_creator =
            connect_to_protocol_at_dir_svc::<BlobCreatorMarker>(volume.exposed_dir())
                .context("Failed to connect to BlobCreator")?;
        let writer_client = blob_creator
            .create(&hash.into(), false)
            .await
            .context("FIDL error on BlobCreator.Create")?
            .map_err(|e| anyhow!("BlobCreator.Create failed: {e:?}"))?;
        let mut writer = BlobWriter::create(writer_client.into_proxy(), delivery_data.len() as u64)
            .await
            .context("Failed to create BlobWriter")?;
        writer.write(&delivery_data).await.context("Failed to write delivery blob")?;

        let mapping_provider =
            connect_to_protocol_at_dir_svc::<MappingProviderMarker>(volume.exposed_dir())
                .context("Failed to connect to MappingProvider")?;
        let extents = get_blob_physical_extents(&mapping_provider, &hash).await?;
        persist_journal_flush_barrier(&serving, volume.root()).await?;
        serving.shutdown().await.context("Failed to shutdown Fxfs after write")?;
        extents
    };

    ensure!(!data_blocks.is_empty(), "Expected non-empty data blocks");
    if expect_metadata {
        ensure!(!metadata_blocks.is_empty(), "Expected non-empty metadata blocks");
    } else {
        ensure!(metadata_blocks.is_empty(), "Expected no metadata blocks for small blob");
    }

    // Happy path on cold mount.
    let read_back = read_blob_via_mapper(&disk, &hash, expected_data.len(), Some(&expected_data))
        .await?
        .map_err(|s| anyhow!("Happy-path blob read failed: {s}"))?;
    ensure!(read_back == expected_data, "Happy-path blob readback mismatch");

    verify_blob_corruption_and_restore(
        &disk,
        &hash,
        &expected_data,
        data_blocks[0] * BLOCK_SIZE,
        "blob data block 0",
    )
    .await?;

    // Corrupt leaf hash 0 inside `BLOB_METADATA` and verify IO_DATA_INTEGRITY, then restore.
    if expect_metadata {
        let (_root, leaves) = MerkleRootBuilder::new(Vec::new()).complete(&expected_data);
        ensure!(!leaves.is_empty(), "Expected Merkle leaves for multi-block blob");
        let target_leaf = leaves[0].as_bytes();
        let mut found_offset = None;
        for &meta_block in &metadata_blocks {
            let block_bytes = disk.read_block(meta_block)?;
            if let Some(pos) = block_bytes.windows(target_leaf.len()).position(|w| w == target_leaf)
            {
                found_offset = Some(meta_block * BLOCK_SIZE + pos as u64);
                break;
            }
        }
        let meta_corrupt_offset =
            found_offset.context("Failed to locate Merkle leaf hash 0 in BLOB_METADATA")?;

        verify_blob_corruption_and_restore(
            &disk,
            &hash,
            &expected_data,
            meta_corrupt_offset,
            "blob Merkle metadata",
        )
        .await?;
    }

    disk.shutdown().await?;
    Ok(())
}

fn make_blob_payload(len: usize, seed: u8) -> Vec<u8> {
    // Mix deterministic non-periodic data with repetitive runs so compressed delivery blobs both
    // compress and contain distinct per-block digests.
    let mut data = vec![0u8; len];
    for (idx, chunk) in data.chunks_mut(4096).enumerate() {
        for (off, byte) in chunk.iter_mut().enumerate() {
            *byte = if off < 128 {
                seed.wrapping_add(idx as u8).wrapping_mul(31).wrapping_add(off as u8)
            } else {
                seed.wrapping_add(idx as u8)
            };
        }
    }
    data
}

#[fuchsia::test(threads = 4)]
async fn test_blob_small_uncompressed_corruption() -> Result<(), Error> {
    let data = make_blob_payload(4096, 0x11);
    let hash = fuchsia_merkle::root_from_slice(&data);
    let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);
    write_and_verify_blob_corruption(delivery_data, data, hash, false).await
}

#[fuchsia::test(threads = 4)]
async fn test_blob_uncompressed_data_and_merkle_corruption() -> Result<(), Error> {
    let data = make_blob_payload(64 * 1024, 0x23);
    let hash = fuchsia_merkle::root_from_slice(&data);
    let delivery_data = Type1Blob::generate(&data, CompressionMode::Never);
    write_and_verify_blob_corruption(delivery_data, data, hash, true).await
}

#[fuchsia::test(threads = 4)]
async fn test_blob_type1_compressed_data_and_merkle_corruption() -> Result<(), Error> {
    let data = make_blob_payload(128 * 1024, 0x45);
    let hash = fuchsia_merkle::root_from_slice(&data);
    let delivery_data = Type1Blob::generate(&data, CompressionMode::Always);
    write_and_verify_blob_corruption(delivery_data, data, hash, true).await
}

#[fuchsia::test(threads = 4)]
async fn test_blob_type3_compressed_data_and_merkle_corruption() -> Result<(), Error> {
    let data = make_blob_payload(128 * 1024, 0x67);
    let hash = fuchsia_merkle::root_from_slice(&data);
    let delivery_data = Type3Blob::generate(&data, CompressionMode::Always);
    write_and_verify_blob_corruption(delivery_data, data, hash, true).await
}
