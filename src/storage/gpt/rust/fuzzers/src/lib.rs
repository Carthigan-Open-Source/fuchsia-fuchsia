// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuzz::fuzz;
use gpt::format::{
    GPT_HEADER_SIZE, GPT_REVISION, GPT_SIGNATURE, Header, PartitionTableEntry,
    serialize_partition_table,
};
use gpt::{PartitionInfo, parse_header, parse_partition_table};
use zerocopy::{FromBytes, FromZeros, IntoBytes};

const MAX_PARTS: usize = 128;

// Control byte layout (`flags`):
// - bit 0: 0 = raw unpatched input, 1 = CRC32-patched input
// - bit 1: 0 = 512-byte blocks, 1 = 4096-byte blocks
// - bits 2..=3: virtual disk block-count preset
// - bit 4: in patched mode, clamp `part_size` / `num_parts` to valid bounds
// - bit 5: in patched mode, populate a consistent primary or backup header geometry
// - bit 6: with bit 5, use backup header geometry instead of primary
const FLAG_PATCHED_MODE: u8 = 0x01;
const FLAG_LARGE_BLOCK_SIZE: u8 = 0x02;
const FLAG_BLOCK_COUNT_SHIFT: u8 = 2;
const FLAG_BLOCK_COUNT_MASK: u8 = 0x03;
const FLAG_CLAMP_TABLE_SHAPE: u8 = 0x10;
const FLAG_CONSISTENT_GEOMETRY: u8 = 0x20;
const FLAG_BACKUP_GEOMETRY: u8 = 0x40;

const BLOCK_SIZE_SMALL: u64 = 512;
const BLOCK_SIZE_LARGE: u64 = 4096;
const BLOCK_COUNT_TINY: u64 = 64;
const BLOCK_COUNT_SMALL: u64 = 1024;
const BLOCK_COUNT_LARGE: u64 = 1 << 20;
const MIN_CONSISTENT_GEOMETRY_BLOCKS: u64 = 16;

#[fuzz]
fn gpt_rust_fuzzer(input: &[u8]) {
    let Some((&flags, payload)) = input.split_first() else {
        return;
    };
    let block_size: u64 =
        if (flags & FLAG_LARGE_BLOCK_SIZE) != 0 { BLOCK_SIZE_LARGE } else { BLOCK_SIZE_SMALL };
    let block_count: u64 = match (flags >> FLAG_BLOCK_COUNT_SHIFT) & FLAG_BLOCK_COUNT_MASK {
        0 => BLOCK_COUNT_TINY,
        1 => BLOCK_COUNT_SMALL,
        2 => BLOCK_COUNT_LARGE,
        _ => u64::MAX / block_size,
    };

    if (flags & FLAG_PATCHED_MODE) == 0 {
        // Raw mode: exercise unpatched signature, revision, size, and CRC32 rejection paths.
        if let Ok(header) = parse_header(payload, block_count, block_size) {
            let table = payload.get(block_size as usize..).unwrap_or(&[]);
            let _ = parse_partition_table(&header, table);
        }
        if let Ok((entry, _)) = PartitionTableEntry::read_from_prefix(payload) {
            let _ = entry.ensure_integrity(2, block_count.saturating_sub(2));
            if let Ok(info) = PartitionInfo::from_entry(&entry) {
                let _ = info.as_entry();
            }
        }
        return;
    }

    // CRC32-patched mode: fix up header magic/version/checksums so libFuzzer penetrates past
    // checksum validation into LBA bounds, overlap, UTF-16 label, and round-trip logic.
    let mut header = Header::new_zeroed();
    let header_copy_len = payload.len().min(GPT_HEADER_SIZE);
    header.as_mut_bytes()[..header_copy_len].copy_from_slice(&payload[..header_copy_len]);
    let table_src = payload.get(GPT_HEADER_SIZE..).unwrap_or(&[]);

    header.signature = GPT_SIGNATURE;
    header.revision = GPT_REVISION;
    header.header_size = GPT_HEADER_SIZE as u32;

    let entry_size = std::mem::size_of::<PartitionTableEntry>();
    if (flags & FLAG_CLAMP_TABLE_SHAPE) != 0 {
        header.part_size = entry_size as u32;
        header.num_parts = (header.num_parts as usize % (MAX_PARTS + 1)) as u32;
    }

    let table_len = (header.num_parts as usize)
        .saturating_mul(header.part_size as usize)
        .min(MAX_PARTS * entry_size);
    let mut table_buf = vec![0u8; table_len];
    let copy_len = table_src.len().min(table_len);
    table_buf[..copy_len].copy_from_slice(&table_src[..copy_len]);

    if (flags & FLAG_CONSISTENT_GEOMETRY) != 0 && block_count >= MIN_CONSISTENT_GEOMETRY_BLOCKS {
        // Construct a structurally consistent header geometry so fuzzed partition entries reach
        // `parse_partition_table`, `PartitionInfo::from_entry`, and `serialize_partition_table`.
        let table_blocks = (table_len as u64).div_ceil(block_size);
        if 1 + 2 * (1 + table_blocks) < block_count {
            let use_backup = (flags & FLAG_BACKUP_GEOMETRY) != 0;
            header.first_usable = 2 + table_blocks;
            header.last_usable = block_count - (2 + table_blocks);
            if use_backup {
                header.current_lba = block_count - 1;
                header.backup_lba = 1;
                header.part_start = header.last_usable + 1;
            } else {
                header.current_lba = 1;
                header.backup_lba = block_count - 1;
                header.part_start = 2;
            }
        }
    }

    header.crc32_parts = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(&table_buf);
    header.crc32 = header.compute_checksum();

    let Ok(parsed_header) = parse_header(header.as_bytes(), block_count, block_size) else {
        return;
    };
    let Ok(partitions) = parse_partition_table(&parsed_header, &table_buf) else {
        return;
    };
    if parsed_header.current_lba != 1
        || parsed_header.backup_lba != block_count - 1
        || partitions.is_empty()
    {
        return;
    }

    let entries: Vec<PartitionTableEntry> =
        partitions.values().map(PartitionInfo::as_entry).collect();
    let mut reserialized_header = parsed_header;
    let Ok(raw_table) = serialize_partition_table(
        &mut reserialized_header,
        block_size as usize,
        block_count,
        &entries,
    ) else {
        return;
    };
    let roundtrip_header = parse_header(reserialized_header.as_bytes(), block_count, block_size)
        .expect("reserialized GPT header must validate");
    let roundtrip_parts = parse_partition_table(&roundtrip_header, &raw_table)
        .expect("reserialized GPT table must parse");
    assert_eq!(roundtrip_parts.len(), entries.len());
}
