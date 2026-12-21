// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use futures::executor::block_on;
use fuzz::fuzz;
use sha2::Digest;
use std::sync::{Arc, LazyLock};
use storage_device::Device;
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_device::fake_device::FakeDevice;
use storage_units::BlockSize;
use super_parser::SuperParser;
use super_parser::format::{
    METADATA_GEOMETRY_MAGIC, METADATA_GEOMETRY_RESERVED_SIZE, METADATA_HEADER_MAGIC,
    METADATA_HEADER_V1_SIZE, METADATA_MAJOR_VERSION, METADATA_MINOR_VERSION_MAX,
    METADATA_VERSION_FOR_EXPANDED_HEADER_MIN, MetadataGeometry, MetadataHeader,
    PARTITION_RESERVED_BYTES, RESERVED_AND_GEOMETRIES_SIZE,
};
use super_parser::metadata::{Metadata, SuperMetadata};
use zerocopy::{FromBytes, IntoBytes};

const PAGE_SIZE: usize = 4096;
const BLOCK_SIZE_512: u32 = 512;
const BLOCK_SIZE_4K: u32 = 4096;
const TRANSFER_HEAP_SIZE: usize = 2 * 1024 * 1024;
const MAX_VIRTUAL_DEVICE_SIZE: u64 = 16 * 1024 * 1024;
const MAX_SLOTS_TO_PATCH: u32 = 4;
const MAX_METADATA_SIZE_TO_PATCH: usize = 64 * 1024;
const MAX_PARTITIONS_TO_READ: usize = 8;

const FLAG_PATCHED_MODE: u8 = 0x01;
const FLAG_BLOCK_SIZE_4K: u8 = 0x02;
const FLAG_NORMALIZE_GEOMETRY: u8 = 0x04;
const FLAG_PATCH_TABLES_SIZE: u8 = 0x08;
const FLAG_SKIP_PRIMARY_GEOMETRY: u8 = 0x10;
const FLAG_SKIP_PRIMARY_METADATA: u8 = 0x20;

static BUFFER_ALLOCATOR: LazyLock<Arc<BufferAllocator>> = LazyLock::new(|| {
    Arc::new(BufferAllocator::new(
        BlockSize::new(512).unwrap(),
        BufferSource::new(TRANSFER_HEAP_SIZE),
    ))
});

fn make_fake_device(size: u64, block_size: u32) -> FakeDevice {
    let clamped_size = size
        .max(block_size as u64)
        .next_multiple_of(block_size as u64)
        .min(MAX_VIRTUAL_DEVICE_SIZE);
    FakeDevice::with_allocator(
        clamped_size / block_size as u64,
        block_size,
        BUFFER_ALLOCATOR.clone(),
    )
}

async fn exercise_parser(device: Arc<dyn Device>) {
    let Ok(parser) = SuperParser::new(device).await else {
        return;
    };
    let _ = parser.metadata_used_regions_in_bytes();
    let _ = parser.partition_used_regions_in_bytes();

    let slots = parser.super_metadata().metadata_slots.len();
    let mut read_count = 0;
    for slot in 0..slots {
        let mut names: Vec<String> =
            parser.super_metadata().metadata_slots[slot].partitions().keys().cloned().collect();
        names.sort();
        names.truncate(MAX_PARTITIONS_TO_READ);
        for name in names {
            if read_count >= MAX_PARTITIONS_TO_READ {
                return;
            }
            read_count += 1;
            if let Ok(sub) = parser.get_sub_partition(&name, slot) {
                let bs = sub.block_size() as usize;
                let size = sub.size();
                if size >= bs as u64 && bs <= PAGE_SIZE {
                    let mut buf = sub.allocate_buffer(bs).await;
                    let _ = sub.read(0, buf.as_mut()).await;
                    let last = size - bs as u64;
                    if last > 0 {
                        let _ = sub.read(last, buf.as_mut()).await;
                    }
                }
            }
        }
    }
}

/// Builds a checksum-valid `MetadataGeometry` + `MetadataHeader` + tables image from `data` so
/// libFuzzer can penetrate past SHA-256 verification into table, overlap, and extent arithmetic.
fn build_checksum_patched_device(
    data: &[u8],
    flags: u8,
) -> (MetadataGeometry, Vec<u8>, FakeDevice) {
    let block_size = if (flags & FLAG_BLOCK_SIZE_4K) != 0 { BLOCK_SIZE_4K } else { BLOCK_SIZE_512 };
    let geom_size = std::mem::size_of::<MetadataGeometry>();
    let hdr_size = std::mem::size_of::<MetadataHeader>();

    let mut geom_bytes = [0u8; std::mem::size_of::<MetadataGeometry>()];
    let geom_copy = data.len().min(geom_size);
    geom_bytes[..geom_copy].copy_from_slice(&data[..geom_copy]);
    let mut geometry = MetadataGeometry::read_from_bytes(&geom_bytes).unwrap();
    geometry.magic = METADATA_GEOMETRY_MAGIC;
    geometry.struct_size = geom_size as u32;
    if (flags & FLAG_NORMALIZE_GEOMETRY) != 0 {
        // Keep slot count and max size small enough to place valid slots inside the virtual disk.
        let raw_slots = geometry.metadata_slot_count;
        geometry.metadata_slot_count = (raw_slots % MAX_SLOTS_TO_PATCH).max(1);
        let max_sz = (geometry.metadata_max_size as usize)
            .clamp(4096, MAX_METADATA_SIZE_TO_PATCH)
            .next_multiple_of(512);
        geometry.metadata_max_size = max_sz as u32;
        if geometry.logical_block_size == 0 || geometry.logical_block_size % 512 != 0 {
            geometry.logical_block_size = block_size;
        }
    }
    geometry.checksum = geometry.compute_checksum();

    let rest = if data.len() > geom_size { &data[geom_size..] } else { &[] };
    let mut hdr_bytes = [0u8; std::mem::size_of::<MetadataHeader>()];
    let hdr_copy = rest.len().min(hdr_size);
    hdr_bytes[..hdr_copy].copy_from_slice(&rest[..hdr_copy]);
    let mut header = MetadataHeader::read_from_bytes(&hdr_bytes).unwrap();
    let tables_bytes = if rest.len() > hdr_size { &rest[hdr_size..] } else { &[] };
    let tables_len = tables_bytes.len().min(MAX_METADATA_SIZE_TO_PATCH.saturating_sub(hdr_size));
    let tables_slice = &tables_bytes[..tables_len];

    header.magic = METADATA_HEADER_MAGIC;
    header.major_version = METADATA_MAJOR_VERSION;
    header.minor_version %= METADATA_MINOR_VERSION_MAX + 1;
    let effective_hdr_size = if header.minor_version < METADATA_VERSION_FOR_EXPANDED_HEADER_MIN {
        METADATA_HEADER_V1_SIZE
    } else {
        hdr_size
    };
    header.header_size = effective_hdr_size as u32;
    if (flags & FLAG_PATCH_TABLES_SIZE) != 0 {
        header.tables_size = tables_len as u32;
    }
    header.tables_checksum = sha2::Sha256::digest(tables_slice).into();
    header.header_checksum = header.compute_checksum();

    let mut slot_blob = Vec::with_capacity(effective_hdr_size + tables_len);
    slot_blob.extend_from_slice(&header.as_bytes()[..effective_hdr_size]);
    slot_blob.extend_from_slice(tables_slice);

    let total_size = geometry
        .get_total_metadata_size()
        .ok()
        .and_then(|m| m.checked_add(1024 * 1024))
        .unwrap_or(RESERVED_AND_GEOMETRIES_SIZE + 1024 * 1024)
        .min(MAX_VIRTUAL_DEVICE_SIZE);
    let device = make_fake_device(total_size, block_size);

    let primary_geom_off = PARTITION_RESERVED_BYTES as u64;
    let backup_geom_off = primary_geom_off + METADATA_GEOMETRY_RESERVED_SIZE as u64;
    if (flags & FLAG_SKIP_PRIMARY_GEOMETRY) == 0 {
        device.write_bytes(primary_geom_off, geometry.as_bytes());
    }
    device.write_bytes(backup_geom_off, geometry.as_bytes());

    let slot_count = geometry.metadata_slot_count.min(MAX_SLOTS_TO_PATCH);
    for slot in 0..slot_count {
        if (flags & FLAG_SKIP_PRIMARY_METADATA) == 0 {
            if let Ok(off) = geometry.get_primary_metadata_offset(slot) {
                device.write_bytes(off, &slot_blob);
            }
        }
        if let Ok(off) = geometry.get_backup_metadata_offset(slot) {
            device.write_bytes(off, &slot_blob);
        }
    }
    device.reopen(true);

    (geometry, slot_blob, device)
}

#[fuzz]
fn super_parser_fuzzer(input: &[u8]) {
    let Some((&flags, payload)) = input.split_first() else {
        return;
    };

    if (flags & FLAG_PATCHED_MODE) == 0 {
        // Raw mode: exercise unpatched magic, alignment, and checksum rejection paths.
        let _ = SuperMetadata::load_geometry_from_bytes(payload);
        let _ = Metadata::parse_header_from_bytes(payload);
        let block_size =
            if (flags & FLAG_BLOCK_SIZE_4K) != 0 { BLOCK_SIZE_4K } else { BLOCK_SIZE_512 };
        let device = make_fake_device(payload.len() as u64, block_size);
        device.write_bytes(0, payload);
        device.reopen(true);
        let device: Arc<dyn Device> = Arc::new(device);
        block_on(exercise_parser(device));
    } else {
        // Checksum-patched mode: exercise deep metadata table, slot suffix, overlap, and extent
        // validation past SHA-256 checks.
        let (geometry, slot_blob, device) = build_checksum_patched_device(payload, flags);
        let _ = SuperMetadata::load_geometry_from_bytes(geometry.as_bytes());
        let _ = Metadata::from_bytes(&slot_blob, &geometry);
        let device: Arc<dyn Device> = Arc::new(device);
        block_on(exercise_parser(device));
    }
}
