// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuzz::fuzz;
use fvm_lib::mapping::MappingExt;
use fvm_lib::metadata::{
    BLOCK_SIZE, DEFAULT_SLICE_SIZE, HeaderRaw, MAGIC, MAJOR_VERSION, MAX_PARTITIONS, MINOR_VERSION,
    Metadata, PartitionEntry, SliceEntry,
};
use sha2::{Digest, Sha256};
use zerocopy::{FromZeros, IntoBytes};

// Control byte layout (`flags`):
// - bit 0: 0 = raw unpatched input, 1 = SHA-256-patched dual-slot input
// - bit 1: in patched mode, patch slot A structural layout fields
// - bit 2: in patched mode, populate and verify slot B alongside slot A
// - bit 3: in patched mode, patch slot B structural layout fields
// - bits 4..=5: allocation table block count preset (1..=4 blocks)
// - bit 6: test truncated `max_data_slices` in `Metadata::build_partition_mappings`
const FLAG_PATCHED_MODE: u8 = 0x01;
const FLAG_PATCH_SLOT_A_LAYOUT: u8 = 0x02;
const FLAG_ENABLE_SLOT_B: u8 = 0x04;
const FLAG_PATCH_SLOT_B_LAYOUT: u8 = 0x08;
const FLAG_ALLOC_BLOCKS_SHIFT: u8 = 4;
const FLAG_ALLOC_BLOCKS_MASK: u8 = 0x03;
const FLAG_TRUNCATE_MAX_SLICES: u8 = 0x40;

const MAX_FUZZ_SLICE_SIZE: u64 = 1024 * 1024;
const MAX_ALLOCATE_COUNT: u64 = 16;
const MAX_FUZZ_PSLICE_RESIZE: u64 = 4095;

const VPART_TABLE_SIZE: u64 = MAX_PARTITIONS * std::mem::size_of::<PartitionEntry>() as u64;

fn build_patched_slot(payload: &[u8], alloc_blocks: u64, patch_layout: bool) -> Vec<u8> {
    let alloc_table_size = alloc_blocks * BLOCK_SIZE;
    let total_len = (BLOCK_SIZE + VPART_TABLE_SIZE + alloc_table_size) as usize;
    let mut slot = vec![0u8; total_len];

    let header_len = std::mem::size_of::<HeaderRaw>();
    let mut header = HeaderRaw::new_zeroed();
    let header_copy_len = payload.len().min(header_len);
    header.as_mut_bytes()[..header_copy_len].copy_from_slice(&payload[..header_copy_len]);

    // Copy remaining payload bytes directly into the partition and allocation tables so libFuzzer
    // can reach both tables without needing an 8 KiB prefix of header padding.
    let table_src = payload.get(header_len..).unwrap_or(&[]);
    let part_entry_size = std::mem::size_of::<PartitionEntry>();
    let slice_entry_size = std::mem::size_of::<SliceEntry>();
    let part_region_start = BLOCK_SIZE as usize + part_entry_size;
    let alloc_region_start = (BLOCK_SIZE + VPART_TABLE_SIZE) as usize + slice_entry_size;

    // Split remaining bytes between partition entries (starting at slot 1) and slice entries
    // (starting at physical slice 1).
    let split = table_src.len() / 2;
    let part_src = &table_src[..split];
    let alloc_src = &table_src[split..];

    let part_avail = (BLOCK_SIZE + VPART_TABLE_SIZE) as usize - part_region_start;
    let part_copy_len = part_src.len().min(part_avail);
    slot[part_region_start..part_region_start + part_copy_len]
        .copy_from_slice(&part_src[..part_copy_len]);

    let alloc_avail = total_len - alloc_region_start;
    let alloc_copy_len = alloc_src.len().min(alloc_avail);
    slot[alloc_region_start..alloc_region_start + alloc_copy_len]
        .copy_from_slice(&alloc_src[..alloc_copy_len]);

    header.magic = MAGIC;
    if patch_layout {
        header.major_version = MAJOR_VERSION;
        header.oldest_minor_version = MINOR_VERSION;
        header.vpartition_table_size = VPART_TABLE_SIZE;
        header.allocation_table_size = alloc_table_size;
        if header.slice_size == 0
            || header.slice_size % BLOCK_SIZE != 0
            || header.slice_size > MAX_FUZZ_SLICE_SIZE
        {
            header.slice_size = DEFAULT_SLICE_SIZE;
        }
        header.pslice_count %= alloc_table_size / slice_entry_size as u64;
        let data_start = (BLOCK_SIZE + VPART_TABLE_SIZE + alloc_table_size) * 2;
        header.fvm_partition_size =
            data_start.saturating_add(header.pslice_count.saturating_mul(header.slice_size));
    }

    header.hash.fill(0);
    slot[..header_len].copy_from_slice(header.as_bytes());

    let used_alloc_size = ((header.pslice_count.saturating_add(1))
        .saturating_mul(slice_entry_size as u64))
    .checked_next_multiple_of(BLOCK_SIZE)
    .unwrap_or(alloc_table_size);
    let hash_len =
        ((BLOCK_SIZE + VPART_TABLE_SIZE).saturating_add(used_alloc_size) as usize).min(slot.len());
    let mut hasher = Sha256::new();
    hasher.update(&slot[..hash_len]);
    header.hash.copy_from_slice(hasher.finalize().as_slice());
    slot[..header_len].copy_from_slice(header.as_bytes());

    slot
}

fn exercise_metadata(mut metadata: Metadata, flags: u8, aux_bytes: &[u8]) {
    for partition in metadata.partitions.values() {
        let _ = partition.name();
        let _ = format!("{partition:?}");
    }

    let max_entries = metadata.max_allocation_table_entries();
    let max_data_slices = if (flags & FLAG_TRUNCATE_MAX_SLICES) != 0 {
        metadata.header.pslice_count / 2
    } else {
        metadata.header.pslice_count.max(max_entries)
    };

    let Ok((mut partition_mappings, _assigned)) =
        metadata.build_partition_mappings(max_data_slices)
    else {
        return;
    };

    // Verify serialize_into -> from_bytes round-trip preserves decoded metadata.
    let mut serialized = vec![0u8; metadata.serialized_len()];
    metadata.serialize_into(&mut serialized).expect("serialize_into on valid metadata must work");
    let (serialized_header, serialized_tables) = serialized.split_at(BLOCK_SIZE as usize);
    let roundtrip = Metadata::from_bytes(serialized_header, serialized_tables)
        .expect("re-parsing serialized metadata must succeed");
    assert_eq!(roundtrip, metadata);

    // Exercise slice allocation and contiguous mapping insertion when a partition exists.
    if let Some(&partition_index) = metadata.partitions.keys().next() {
        let logical_slice = u64::from(aux_bytes.first().copied().unwrap_or(0));
        let alloc_count =
            (u64::from(aux_bytes.get(1).copied().unwrap_or(1)) % MAX_ALLOCATE_COUNT) + 1;

        if let Ok(new_mappings) =
            metadata.allocate_slices(partition_index, logical_slice, alloc_count)
        {
            let mut mappings = partition_mappings.remove(&partition_index).unwrap_or_default();
            mappings.insert_contiguous_mappings(new_mappings);
            for window in mappings.windows(2) {
                assert!(window[0].from.start < window[0].from.end);
                assert!(window[1].from.start < window[1].from.end);
                assert!(window[0].from.end <= window[1].from.start);
            }
        }
    }

    // Exercise pslice resizing across 1023-entry block boundaries and the `> max_entries` error path
    // while capping `allocations.resize` even when `patch_layout == false` permits large tables.
    let raw_pslice_count = u16::from_le_bytes([
        aux_bytes.get(2).copied().unwrap_or(0),
        aux_bytes.get(3).copied().unwrap_or(0),
    ]);
    let pslice_cap = max_entries.min(MAX_FUZZ_PSLICE_RESIZE) + 1;
    let new_pslice_count = u64::from(raw_pslice_count) % (pslice_cap + 1);
    let _ = metadata.set_pslice_count(new_pslice_count);
}

#[fuzz]
fn fvm_rust_fuzzer(input: &[u8]) {
    let Some((&flags, payload)) = input.split_first() else {
        return;
    };

    let parse_slot = |slot: &[u8]| {
        let split = slot.len().min(BLOCK_SIZE as usize);
        let (header_block, tables) = slot.split_at(split);
        Metadata::from_bytes(header_block, tables)
    };

    let chosen = if (flags & FLAG_PATCHED_MODE) == 0 {
        // Raw mode: exercise unpatched header, alignment, bounds, and SHA-256 rejection paths.
        let (slot_a, slot_b) = payload.split_at(payload.len() / 2);
        Metadata::pick(parse_slot(slot_a), parse_slot(slot_b)).map(|(_slot, metadata)| metadata)
    } else {
        let alloc_blocks =
            u64::from((flags >> FLAG_ALLOC_BLOCKS_SHIFT) & FLAG_ALLOC_BLOCKS_MASK) + 1;
        if (flags & FLAG_ENABLE_SLOT_B) != 0 {
            let (slot_a_payload, slot_b_payload) = payload.split_at(payload.len() / 2);
            let slot_a = build_patched_slot(
                slot_a_payload,
                alloc_blocks,
                (flags & FLAG_PATCH_SLOT_A_LAYOUT) != 0,
            );
            let slot_b = build_patched_slot(
                slot_b_payload,
                alloc_blocks,
                (flags & FLAG_PATCH_SLOT_B_LAYOUT) != 0,
            );
            Metadata::pick(parse_slot(&slot_a), parse_slot(&slot_b))
                .map(|(_slot, metadata)| metadata)
        } else {
            let slot_a =
                build_patched_slot(payload, alloc_blocks, (flags & FLAG_PATCH_SLOT_A_LAYOUT) != 0);
            parse_slot(&slot_a).ok()
        }
    };

    if let Some(metadata) = chosen {
        exercise_metadata(metadata, flags, payload);
    }
}
