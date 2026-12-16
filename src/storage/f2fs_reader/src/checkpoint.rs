// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::superblock::{BLOCK_SIZE, BLOCKS_PER_SEGMENT, F2FS_MAGIC, SEGMENT_SIZE, f2fs_crc32};
use anyhow::{Error, anyhow, ensure};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

const MAX_ACTIVE_NODE_LOGS: usize = 8;
const MAX_ACTIVE_DATA_LOGS: usize = 8;
const MAX_ACTIVE_LOGS: usize = 16;
pub const CP_ORPHAN_PRESENT_FLAG: u32 = 0x2;
pub const CKPT_FLAG_COMPACT_SUMMARY: u32 = 0x4;
/// Indicates the active checkpoint's CRC32 is embedded in the upper 32 bits of
/// `node_footer.cp_ver` for roll-forward recovery of fsync'd dnodes.
pub const CP_CRC_RECOVERY_FLAG: u32 = 0x40;
pub const CP_LARGE_NAT_BITMAP_FLAG: u32 = 0x400;
pub const ORPHANS_PER_BLOCK: usize = 1020;

#[derive(Clone, Copy, Debug, Eq, PartialEq, FromBytes, Immutable, IntoBytes, KnownLayout)]
#[repr(C, packed)]
pub struct OrphanBlock {
    pub ino: [u32; ORPHANS_PER_BLOCK],
    pub reserved: u32,
    pub blk_addr: u16,
    pub blk_count: u16,
    pub entry_count: u32,
    pub check_sum: u32,
}

#[derive(Debug, Eq, PartialEq, FromBytes, Immutable, IntoBytes, KnownLayout)]
#[repr(C, packed)]
pub struct CheckpointHeader {
    pub checkpoint_ver: u64,
    pub user_block_count: u64,
    pub valid_block_count: u64,
    pub rsvd_segment_count: u32,
    pub overprov_segment_count: u32,
    pub free_segment_count: u32,
    pub cur_node_segno: [u32; MAX_ACTIVE_NODE_LOGS],
    pub cur_node_blkoff: [u16; MAX_ACTIVE_NODE_LOGS],
    pub cur_data_segno: [u32; MAX_ACTIVE_DATA_LOGS],
    pub cur_data_blkoff: [u16; MAX_ACTIVE_DATA_LOGS],
    pub ckpt_flags: u32,
    pub cp_pack_total_block_count: u32,
    pub cp_pack_start_sum: u32,
    pub valid_node_count: u32,
    pub valid_inode_count: u32,
    pub next_free_nid: u32,
    pub sit_ver_bitmap_bytesize: u32,
    pub nat_ver_bitmap_bytesize: u32,
    pub checksum_offset: u32,
    pub elapsed_time: u64,
    pub alloc_type: [u8; MAX_ACTIVE_LOGS],
    // SIT bitmap follows.
    // NAT bitmap follows.
}

#[derive(Debug)]
pub struct CheckpointPack {
    pub header: CheckpointHeader,
    pub nat_bitmap: Vec<u8>,
}

pub const MAX_BITMAP_BYTES: usize =
    BLOCK_SIZE - std::mem::size_of::<u32>() - std::mem::size_of::<CheckpointHeader>(); // 3900

/// Computes the F2FS checkpoint block CRC32 matching Linux `f2fs_checkpoint_chksum`.
///
/// For standard checkpoints (`checksum_offset == BLOCK_SIZE - 4`), this hashes `[..4092)`.
/// For `CP_LARGE_NAT_BITMAP_FLAG` (`checksum_offset == 192`), it chains `[..192)` with
/// `[196..4096)` so the NAT/SIT bitmap bytes in block 0 are covered by the checksum.
#[cfg(not(fuzz))]
fn checkpoint_crc32(block: &[u8], checksum_offset: usize) -> u32 {
    let crc = f2fs_crc32(F2FS_MAGIC, &block[..checksum_offset]);
    let after_crc = checksum_offset + std::mem::size_of::<u32>();
    if after_crc < BLOCK_SIZE { f2fs_crc32(crc, &block[after_crc..BLOCK_SIZE]) } else { crc }
}

#[cfg(not(fuzz))]
fn verify_checkpoint_crc(block: &[u8], checksum_offset: usize, label: &str) -> Result<(), Error> {
    let mut checksum = 0u32;
    checksum
        .as_mut_bytes()
        .copy_from_slice(&block[checksum_offset..checksum_offset + std::mem::size_of::<u32>()]);
    let crc32 = checkpoint_crc32(block, checksum_offset);
    ensure!(crc32 == checksum, "Bad {label} checksum ({crc32:08x} != {checksum:08x})");
    Ok(())
}

impl CheckpointPack {
    pub async fn read_from_device(
        device: &dyn storage_device::Device,
        offset: u64,
        cp_payload: u32,
    ) -> Result<Self, Error> {
        let mut segment = device.allocate_buffer(SEGMENT_SIZE).await;
        device.read(offset, segment.as_mut()).await?;
        let data = segment.to_vec();
        Self::parse_checkpoint(&data, cp_payload)
    }

    pub fn parse_checkpoint(segment: &[u8], cp_payload: u32) -> Result<Self, Error> {
        ensure!(
            (cp_payload as usize) <= BLOCKS_PER_SEGMENT - 3,
            "cp_payload exceeds segment capacity"
        );
        let header_size = std::mem::size_of::<CheckpointHeader>();
        ensure!(segment.len() >= header_size, "Segment too short for checkpoint");
        let header = CheckpointHeader::read_from_bytes(&segment[..header_size])
            .map_err(|_| anyhow!("Invalid checkpoint header"))?;
        ensure!(
            header.cp_pack_total_block_count > 0
                && (header.cp_pack_total_block_count as usize) <= BLOCKS_PER_SEGMENT,
            "Invalid cp_pack_total_block_count"
        );
        ensure!(
            segment.len() >= header.cp_pack_total_block_count as usize * BLOCK_SIZE,
            "Segment too short for checkpoint pack"
        );
        let large_nat_bitmap = (header.ckpt_flags & CP_LARGE_NAT_BITMAP_FLAG) != 0;
        let checksum_offset = header.checksum_offset as usize;
        if large_nat_bitmap {
            ensure!(
                checksum_offset == header_size,
                "Bad CP_LARGE_NAT_BITMAP checkpoint checksum offset {checksum_offset} \
                 (expected {header_size})"
            );
        } else {
            ensure!(
                checksum_offset == BLOCK_SIZE - std::mem::size_of::<u32>(),
                "Bad checkpoint offset"
            );
        }
        #[cfg(not(fuzz))]
        verify_checkpoint_crc(&segment[..BLOCK_SIZE], checksum_offset, "Checkpoint")?;

        ensure!(header.cp_pack_start_sum > cp_payload, "cp_pack_start_sum too small");
        ensure!(
            header.cp_pack_start_sum < header.cp_pack_total_block_count,
            "cp_pack_start_sum exceeds total blocks in checkpoint pack"
        );

        let sit_ver_bitmap_bytesize = header.sit_ver_bitmap_bytesize as usize;
        let nat_ver_bitmap_bytesize = header.nat_ver_bitmap_bytesize as usize;
        ensure!(sit_ver_bitmap_bytesize > 0, "Invalid sit_bitmap size");
        ensure!(nat_ver_bitmap_bytesize > 0, "Invalid nat_bitmap size");

        let nat_bitmap_start = if large_nat_bitmap {
            // Per Linux `fs/f2fs/f2fs.h:__bitmap_ptr`: when `CP_LARGE_NAT_BITMAP_FLAG` is set,
            // the 4-byte CRC immediately follows `CheckpointHeader` (`header_size..header_size+4`),
            // followed contiguously by `nat_bitmap` and then `sit_bitmap` across
            // `1 + cp_payload` blocks.
            let bitmap_start = header_size + std::mem::size_of::<u32>();
            let bitmap_limit = (1 + cp_payload as usize) * BLOCK_SIZE;
            let bitmap_end = bitmap_start
                .checked_add(nat_ver_bitmap_bytesize)
                .and_then(|v| v.checked_add(sit_ver_bitmap_bytesize))
                .ok_or_else(|| anyhow!("Large NAT+SIT bitmap sizes overflow"))?;
            ensure!(
                bitmap_end <= bitmap_limit,
                "Large NAT+SIT bitmaps exceed checkpoint payload capacity"
            );
            bitmap_start
        } else if cp_payload == 0 {
            let total_bitmap_bytes = sit_ver_bitmap_bytesize
                .checked_add(nat_ver_bitmap_bytesize)
                .ok_or_else(|| anyhow!("SIT and NAT bitmap sizes overflow"))?;
            ensure!(
                total_bitmap_bytes <= MAX_BITMAP_BYTES,
                "SIT and NAT bitmaps exceed checkpoint capacity"
            );
            header_size + sit_ver_bitmap_bytesize
        } else {
            ensure!(
                nat_ver_bitmap_bytesize <= MAX_BITMAP_BYTES,
                "NAT bitmap exceeds checkpoint capacity"
            );
            ensure!(
                sit_ver_bitmap_bytesize <= cp_payload as usize * BLOCK_SIZE,
                "SIT bitmap exceeds cp_payload capacity"
            );
            header_size
        };
        let nat_bitmap =
            segment[nat_bitmap_start..nat_bitmap_start + nat_ver_bitmap_bytesize].to_vec();

        let backup_header_offset = (header.cp_pack_total_block_count as usize - 1) * BLOCK_SIZE;
        let backup_block = &segment[backup_header_offset..backup_header_offset + BLOCK_SIZE];
        let backup_header = CheckpointHeader::read_from_bytes(&backup_block[..header_size])
            .map_err(|_| anyhow!("Invalid backup header"))?;
        // If the backup copy is bad, fail this checkpoint (same as f2fs Fuchsia).
        ensure!(backup_header == header, "CheckpointHeader and backup differ");
        #[cfg(not(fuzz))]
        verify_checkpoint_crc(backup_block, checksum_offset, "backup Checkpoint")?;
        Ok(Self { header, nat_bitmap })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zerocopy::FromZeros;

    // Some basic robustness coverage.
    #[test]
    fn test_checkpoint_parsing() {
        assert!(CheckpointPack::parse_checkpoint(&[], 0).is_err());

        let mut segment = Vec::new();
        segment.resize(SEGMENT_SIZE, 0);
        let mut header =
            CheckpointHeader::read_from_bytes(&segment[..std::mem::size_of::<CheckpointHeader>()])
                .unwrap();
        header.checksum_offset = (BLOCK_SIZE - 4) as u32;
        header.cp_pack_start_sum = 1;
        header.cp_pack_total_block_count = 100;

        // helper to copy header into segment and set the checksum to a valid value.
        let set_header = |segment: &mut [u8], header: &CheckpointHeader| {
            segment[..std::mem::size_of::<CheckpointHeader>()].copy_from_slice(header.as_bytes());
            let crc32 = f2fs_crc32(F2FS_MAGIC, &segment[..header.checksum_offset as usize]);
            segment[header.checksum_offset as usize..header.checksum_offset as usize + 4]
                .copy_from_slice(crc32.as_bytes());
        };

        // Bad checksum offset.
        {
            header.checksum_offset = SEGMENT_SIZE as u32 - 3;
            segment[..std::mem::size_of::<CheckpointHeader>()].copy_from_slice(header.as_bytes());
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Bad SIT size.
        {
            header.checksum_offset = (BLOCK_SIZE - 4) as u32;
            header.sit_ver_bitmap_bytesize = SEGMENT_SIZE as u32;
            set_header(&mut segment, &header);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Bad NAT size.
        {
            header.sit_ver_bitmap_bytesize = 64;
            header.nat_ver_bitmap_bytesize = SEGMENT_SIZE as u32;
            set_header(&mut segment, &header);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Bad SIT+NAT size when cp_payload == 0 (e.g. 2000 + 2000 > 3900).
        {
            header.sit_ver_bitmap_bytesize = 2000;
            header.nat_ver_bitmap_bytesize = 2000;
            set_header(&mut segment, &header);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Bad cp_pack_total_block_count (more than one segment).
        {
            header.sit_ver_bitmap_bytesize = 64;
            header.nat_ver_bitmap_bytesize = 256;
            header.cp_pack_total_block_count = 2048;
            set_header(&mut segment, &header);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Bad checksum offset in block 0 (e.g. pointing into block 1 or 2).
        {
            header.checksum_offset = 8192 - 4;
            header.cp_pack_total_block_count = 100;
            set_header(&mut segment, &header);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Bad cp_pack_start_sum (<= cp_payload).
        {
            header.checksum_offset = (BLOCK_SIZE - 4) as u32;
            header.cp_pack_start_sum = 0;
            set_header(&mut segment, &header);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Bad cp_pack_start_sum (>= cp_pack_total_block_count).
        {
            header.cp_pack_start_sum = 100;
            header.cp_pack_total_block_count = 100;
            set_header(&mut segment, &header);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
        }
        // Success when cp_payload == 0.
        {
            header.checksum_offset = (BLOCK_SIZE - 4) as u32;
            header.sit_ver_bitmap_bytesize = 64;
            header.nat_ver_bitmap_bytesize = 256;
            header.cp_pack_start_sum = 1;
            header.cp_pack_total_block_count = 100;
            set_header(&mut segment, &header);
            // Torn backup block (only header copied, missing trailing CRC32) must be rejected.
            segment.copy_within(..std::mem::size_of::<CheckpointHeader>(), BLOCK_SIZE * 99);
            assert!(CheckpointPack::parse_checkpoint(&segment, 0).is_err());
            segment.copy_within(..BLOCK_SIZE, BLOCK_SIZE * 99);
            let result = CheckpointPack::parse_checkpoint(&segment, 0);
            assert!(result.is_ok(), "{:?}", result);
        }
        // Bad cp_payload (> BLOCKS_PER_SEGMENT - 3).
        {
            assert!(CheckpointPack::parse_checkpoint(&segment, 1000).is_err());
        }
        // Success when cp_payload > 0 (NAT bitmap read from start of bitmap area).
        {
            header.sit_ver_bitmap_bytesize = 4096;
            header.nat_ver_bitmap_bytesize = 256;
            header.cp_pack_start_sum = 2;
            header.cp_pack_total_block_count = 100;
            // Write a test pattern to NAT bitmap location (offset 192).
            let nat_start = std::mem::size_of::<CheckpointHeader>();
            segment[nat_start..nat_start + 256].fill(0x5A);
            set_header(&mut segment, &header);
            segment.copy_within(..BLOCK_SIZE, BLOCK_SIZE * 99);
            let result = CheckpointPack::parse_checkpoint(&segment, 1);
            assert!(result.is_ok(), "{:?}", result);
            assert_eq!(result.unwrap().nat_bitmap, vec![0x5A; 256]);
        }
        // Truncated slice smaller than BLOCK_SIZE does not panic.
        {
            assert!(CheckpointPack::parse_checkpoint(&segment[..512], 0).is_err());
        }
        // Truncated slice smaller than cp_pack_total_block_count * BLOCK_SIZE.
        {
            assert!(CheckpointPack::parse_checkpoint(&segment[..BLOCK_SIZE * 50], 0).is_err());
        }
    }

    #[fuchsia::test]
    fn test_large_nat_bitmap_checkpoint_parsing() {
        let header_size = std::mem::size_of::<CheckpointHeader>();
        let bitmap_start = header_size + std::mem::size_of::<u32>();

        let build_large_cp = |nat_size: u32, sit_size: u32, checksum_offset: u32| -> Vec<u8> {
            let mut segment = vec![0u8; SEGMENT_SIZE];
            let mut header = CheckpointHeader::new_zeroed();
            header.checkpoint_ver = 42;
            header.ckpt_flags = CP_LARGE_NAT_BITMAP_FLAG;
            header.checksum_offset = checksum_offset;
            header.nat_ver_bitmap_bytesize = nat_size;
            header.sit_ver_bitmap_bytesize = sit_size;
            header.cp_pack_start_sum = 2;
            header.cp_pack_total_block_count = 4;

            segment[..header_size].copy_from_slice(header.as_bytes());
            // Write bitmap bytes BEFORE computing the CRC32 so [196..4096) is covered.
            segment[bitmap_start] = 0xAA;
            segment[bitmap_start + 3899] = 0xBB; // Last byte of block 0.
            if nat_size >= 5000 {
                segment[bitmap_start + 4999] = 0x55;
            }
            // Compute CRC32 independently of `checkpoint_crc32` over block 0 excluding the 4-byte
            // checksum field itself.
            let offset = checksum_offset as usize;
            let mut crc_input = Vec::with_capacity(BLOCK_SIZE - 4);
            crc_input.extend_from_slice(&segment[..offset]);
            if offset + 4 < BLOCK_SIZE {
                crc_input.extend_from_slice(&segment[offset + 4..BLOCK_SIZE]);
            }
            let crc32 = f2fs_crc32(F2FS_MAGIC, &crc_input);
            segment[offset..offset + 4].copy_from_slice(crc32.as_bytes());
            // Mirror full block 0 (including CRC32) to trailing pack block (block 3).
            segment.copy_within(..BLOCK_SIZE, BLOCK_SIZE * 3);
            segment
        };

        let mut segment = build_large_cp(5000, 128, header_size as u32);
        let cp = CheckpointPack::parse_checkpoint(&segment, 1).expect("valid large-nat-bitmap cp");
        assert_eq!(cp.nat_bitmap.len(), 5000);
        assert_eq!(cp.nat_bitmap[0], 0xAA);
        assert_eq!(cp.nat_bitmap[3899], 0xBB);
        assert_eq!(cp.nat_bitmap[4999], 0x55);

        // Flipping a bitmap byte inside block 0 ([196..4096)) must fail CRC verification.
        segment[bitmap_start + 10] ^= 0x01;
        assert!(CheckpointPack::parse_checkpoint(&segment, 1).is_err());
        segment[bitmap_start + 10] ^= 0x01;

        // Corrupt trailing backup CRC32 must be rejected.
        segment[BLOCK_SIZE * 3 + header_size] ^= 0xFF;
        assert!(CheckpointPack::parse_checkpoint(&segment, 1).is_err());
        segment.copy_within(..BLOCK_SIZE, BLOCK_SIZE * 3);

        // Wrong checksum_offset with CP_LARGE_NAT_BITMAP_FLAG must be rejected.
        let wrong_offset = build_large_cp(5000, 128, (BLOCK_SIZE - 4) as u32);
        assert!(CheckpointPack::parse_checkpoint(&wrong_offset, 1).is_err());

        // Exact capacity boundary: (1 + cp_payload) * BLOCK_SIZE - 196 = 7996 bytes.
        let at_cap = build_large_cp(7868, 128, header_size as u32); // 7996 == 7996
        assert!(CheckpointPack::parse_checkpoint(&at_cap, 1).is_ok());
        // Over-capacity bitmaps exceeding 7996 bytes must be rejected even when still within
        // segment.len() (catches spilling into summary blocks).
        let over_cap = build_large_cp(7869, 128, header_size as u32); // 7997 > 7996
        assert!(CheckpointPack::parse_checkpoint(&over_cap, 1).is_err());
    }
}
