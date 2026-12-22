// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::checkpoint::MAX_BITMAP_BYTES;
use anyhow::{Error, anyhow, ensure};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

pub const F2FS_MAGIC: u32 = 0xf2f52010;
// The primary superblock is at byte offset 1024 in block 0, and the backup superblock
// is at byte offset 1024 in block 1.
pub const SUPERBLOCK_OFFSET: u64 = 1024;
pub const SUPERBLOCK_BACKUP_OFFSET: u64 = BLOCK_SIZE as u64 + SUPERBLOCK_OFFSET;
// We only support 4kB blocks.
pub const BLOCK_SIZE: usize = 4096;
// We only support 2MB segments.
pub const BLOCKS_PER_SEGMENT: usize = 512;
pub const SEGMENT_SIZE: usize = BLOCK_SIZE * BLOCKS_PER_SEGMENT;

// Simple CRC used to validate data structures.
pub fn f2fs_crc32(mut seed: u32, buf: &[u8]) -> u32 {
    const CRC_POLY: u32 = 0xedb88320;
    for ch in buf {
        seed ^= *ch as u32;
        for _ in 0..8 {
            seed = (seed >> 1) ^ (if (seed & 1) == 1 { CRC_POLY } else { 0 });
        }
    }
    seed
}

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, PartialEq, FromBytes, Immutable, IntoBytes, KnownLayout)]
pub struct SuperBlock {
    pub magic: u32,                 // F2FS_MAGIC
    pub major_ver: u16,             // Major Version
    pub minor_ver: u16,             // Minor Version
    pub log_sectorsize: u32,        // log2 sector size in bytes
    pub log_sectors_per_block: u32, // log2 # of sectors per block
    pub log_blocksize: u32,         // log2 block size in bytes
    pub log_blocks_per_seg: u32,    // log2 # of blocks per segment
    pub segs_per_sec: u32,          // # of segments per section
    pub secs_per_zone: u32,         // # of sections per zone
    pub checksum_offset: u32,       // checksum offset in super block
    pub block_count: u64,           // total # of user blocks
    pub section_count: u32,         // total # of sections
    pub segment_count: u32,         // total # of segments
    pub segment_count_ckpt: u32,    // # of segments for checkpoint
    pub segment_count_sit: u32,     // # of segments for SIT
    pub segment_count_nat: u32,     // # of segments for NAT
    pub segment_count_ssa: u32,     // # of segments for SSA
    pub segment_count_main: u32,    // # of segments for main area
    pub segment0_blkaddr: u32,      // start block address of segment 0
    pub cp_blkaddr: u32,            // start block address of checkpoint
    pub sit_blkaddr: u32,           // start block address of SIT
    pub nat_blkaddr: u32,           // start block address of NAT
    pub ssa_blkaddr: u32,           // start block address of SSA
    pub main_blkaddr: u32,          // start block address of main area
    pub root_ino: u32,              // root inode number
    pub node_ino: u32,              // node inode number
    pub meta_ino: u32,              // meta inode number
    pub uuid: [u8; 16],             // 128-bit uuid for volume
    pub volume_name: [u16; 512],    // volume name
    pub extension_count: u32,       // # of extensions
    pub extension_list: [[u8; 8]; 64],
    pub cp_payload: u32, // # of checkpoint trailing blocks for SIT bitmap

    // The following fields are not in the Fuchsia fork.
    pub kernel_version: [u8; 256],
    pub init_kernel_version: [u8; 256],
    pub feature: u32,
    pub encryption_level: u8,
    pub encryption_salt: [u8; 16],
    pub devices: [Device; 8],
    pub quota_file_ino: [u32; 3],
    pub hot_extension_count: u8,
    pub charset_encoding: u16,
    pub charset_encoding_flags: u16,
    pub stop_checkpoint_reason: [u8; 32],
    pub errors: [u8; 16],
    _reserved: [u8; 258],
    pub crc: u32,
}

pub const FEATURE_ENCRYPT: u32 = 0x00000001;
pub const FEATURE_EXTRA_ATTR: u32 = 0x00000008;
pub const FEATURE_PROJECT_QUOTA: u32 = 0x00000010;
pub const FEATURE_INODE_CHKSUM: u32 = 0x00000020;
pub const FEATURE_FLEXIBLE_INLINE_XATTR: u32 = 0x00000040;
pub const FEATURE_QUOTA_INO: u32 = 0x00000080;
pub const FEATURE_INODE_CRTIME: u32 = 0x00000100;
pub const FEATURE_LOST_FOUND: u32 = 0x00000200;
pub const FEATURE_VERITY: u32 = 0x00000400;
pub const FEATURE_SB_CHKSUM: u32 = 0x00000800;
pub const FEATURE_CASEFOLD: u32 = 0x00001000;
pub const FEATURE_COMPRESSION: u32 = 0x00002000;

pub const SUPPORTED_FEATURES: u32 = FEATURE_ENCRYPT
    | FEATURE_EXTRA_ATTR
    | FEATURE_PROJECT_QUOTA
    | FEATURE_INODE_CHKSUM
    | FEATURE_FLEXIBLE_INLINE_XATTR
    | FEATURE_QUOTA_INO
    | FEATURE_INODE_CRTIME
    | FEATURE_LOST_FOUND
    | FEATURE_VERITY
    | FEATURE_SB_CHKSUM
    | FEATURE_CASEFOLD;

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, PartialEq, FromBytes, Immutable, IntoBytes, KnownLayout)]
pub struct Device {
    pub path: [u8; 64],
    pub total_segments: u32,
}

fn region_end(start: u32, segments: u32) -> Result<u32, Error> {
    let blocks = segments
        .checked_mul(BLOCKS_PER_SEGMENT as u32)
        .ok_or_else(|| anyhow!("Segment block count overflow"))?;
    start.checked_add(blocks).ok_or_else(|| anyhow!("Region block address overflow"))
}

impl SuperBlock {
    /// Returns the exclusive end block address of the main area.
    pub(crate) fn main_end_blkaddr(&self) -> Result<u32, Error> {
        region_end(self.main_blkaddr, self.segment_count_main)
    }

    /// Returns the exclusive end block address covered by `segment_count`.
    pub(crate) fn seg_end_blkaddr(&self) -> Result<u32, Error> {
        region_end(self.segment0_blkaddr, self.segment_count)
    }

    /// Reads the superblock from a device/image at byte `offset`.
    pub async fn read_from_device(
        device: &dyn storage_device::Device,
        offset: u64,
    ) -> Result<Self, Error> {
        // Reads must be block aligned. Primary superblock is in block 0 and backup is in block 1.
        let offset_in_block = (offset % BLOCK_SIZE as u64) as usize;
        let block_offset = offset - offset_in_block as u64;
        ensure!(
            offset_in_block + std::mem::size_of::<SuperBlock>() <= BLOCK_SIZE,
            "Superblock offset {offset} crosses block boundary"
        );
        let mut block = device.allocate_buffer(BLOCK_SIZE).await;
        device.read(block_offset, block.as_mut()).await?;
        let mut buf = [0u8; std::mem::size_of::<SuperBlock>()];
        block
            .subslice(offset_in_block..offset_in_block + std::mem::size_of::<SuperBlock>())
            .copy_to_slice(&mut buf);
        let superblock = Self::parse_bytes(&buf)?;
        let device_blocks = device.size() / BLOCK_SIZE as u64;
        let seg_end = superblock.seg_end_blkaddr()?;
        ensure!(
            u64::from(seg_end) <= device_blocks,
            "Superblock layout ({seg_end} blocks) exceeds device block count ({device_blocks})"
        );
        Ok(superblock)
    }

    pub(crate) fn parse_bytes(buffer: &[u8]) -> Result<Self, Error> {
        let superblock =
            Self::read_from_bytes(buffer).map_err(|e| anyhow!("Failed to read superblock {e}"))?;
        ensure!(superblock.magic == F2FS_MAGIC, "Invalid F2fs magic number");

        // We only support 4kB block size so we can make some simplifying assumptions.
        ensure!(superblock.log_blocksize == 12, "Unsupported block size");
        // So many of the data structures assume 2MB segment size so just require that.
        ensure!(superblock.log_blocks_per_seg == 9, "Unsupported segment size");

        let feature = superblock.feature;
        ensure!(feature & !SUPPORTED_FEATURES == 0, "Unsupported feature set {feature:08x}");
        ensure!(
            (feature & FEATURE_FLEXIBLE_INLINE_XATTR) == 0 || (feature & FEATURE_EXTRA_ATTR) != 0,
            "FEATURE_FLEXIBLE_INLINE_XATTR requires FEATURE_EXTRA_ATTR"
        );
        if superblock.feature & FEATURE_ENCRYPT != 0 {
            // We don't support encryption_level > 0 or salts.
            ensure!(
                superblock.encryption_level == 0 && superblock.encryption_salt == [0u8; 16],
                "Unsupported encryption features"
            );
        }

        #[cfg(not(fuzz))]
        if superblock.feature & FEATURE_SB_CHKSUM != 0 {
            let offset = superblock.checksum_offset as usize;
            ensure!(
                offset == std::mem::size_of::<SuperBlock>() - std::mem::size_of::<u32>(),
                "Invalid checksum_offset"
            );
            let actual_checksum = f2fs_crc32(F2FS_MAGIC, &superblock.as_bytes()[..offset]);
            ensure!(superblock.crc == actual_checksum, "Bad superblock checksum");
        }
        if superblock.feature & FEATURE_CASEFOLD != 0 {
            // 1 here means 'UTF8 12.1.0' which is the version we support in Fxfs.
            ensure!(superblock.charset_encoding == 1, "Unsupported unicode charset");
            // We expect NO_COMPAT_FALLBACK to always be set.
            // Without this flag, missing hashes will be handled by exhaustive search of directories.
            const NO_COMPAT_FALLBACK: u16 = 2;
            let charset_encoding_flags = superblock.charset_encoding_flags;
            if charset_encoding_flags != NO_COMPAT_FALLBACK {
                log::warn!("Unsupported charset_encoding_flags {charset_encoding_flags:04x}");
            }
        }

        let segment_count_ckpt = superblock.segment_count_ckpt;
        let segment_count_sit = superblock.segment_count_sit;
        let segment_count_nat = superblock.segment_count_nat;
        let segment_count_ssa = superblock.segment_count_ssa;
        let segment_count_main = superblock.segment_count_main;
        let segment0_blkaddr = superblock.segment0_blkaddr;
        let cp_blkaddr = superblock.cp_blkaddr;
        let sit_blkaddr = superblock.sit_blkaddr;
        let nat_blkaddr = superblock.nat_blkaddr;
        let ssa_blkaddr = superblock.ssa_blkaddr;
        let main_blkaddr = superblock.main_blkaddr;
        let block_count = superblock.block_count;

        ensure!(segment_count_ckpt == 2, "Invalid segment_count_ckpt: {segment_count_ckpt}");
        ensure!(
            segment_count_sit >= 2 && segment_count_sit % 2 == 0,
            "Invalid segment_count_sit: {segment_count_sit}"
        );
        ensure!(
            segment_count_nat >= 2 && segment_count_nat % 2 == 0,
            "Invalid segment_count_nat: {segment_count_nat}"
        );
        ensure!(segment_count_ssa >= 1, "Invalid segment_count_ssa: {segment_count_ssa}");
        ensure!(segment_count_main >= 1, "Invalid segment_count_main: {segment_count_main}");

        // Blocks 0 and 1 hold the primary and backup superblocks.
        ensure!(segment0_blkaddr >= 2, "Invalid segment0_blkaddr: {segment0_blkaddr}");
        ensure!(
            cp_blkaddr == segment0_blkaddr,
            "Mismatch between segment0_blkaddr ({segment0_blkaddr}) and cp_blkaddr ({cp_blkaddr})"
        );
        ensure!(
            region_end(cp_blkaddr, segment_count_ckpt)? == sit_blkaddr,
            "Invalid checkpoint/SIT boundary"
        );
        ensure!(
            region_end(sit_blkaddr, segment_count_sit)? == nat_blkaddr,
            "Invalid SIT/NAT boundary"
        );
        ensure!(
            region_end(nat_blkaddr, segment_count_nat)? == ssa_blkaddr,
            "Invalid NAT/SSA boundary"
        );
        ensure!(
            region_end(ssa_blkaddr, segment_count_ssa)? == main_blkaddr,
            "Invalid SSA/main boundary"
        );
        let main_end = superblock.main_end_blkaddr()?;
        let seg_end = superblock.seg_end_blkaddr()?;
        ensure!(main_end <= seg_end, "Main area exceeds segment_count");
        ensure!(
            u64::from(seg_end) <= block_count,
            "Superblock segments exceed block_count ({seg_end} > {block_count})"
        );

        let cp_payload = superblock.cp_payload;
        ensure!(
            cp_payload as usize <= BLOCKS_PER_SEGMENT - 3,
            "cp_payload exceeds segment capacity"
        );
        let sit_ver_bitmap_bytesize =
            ((segment_count_sit as u64 / 2) << superblock.log_blocks_per_seg) / 8;
        let nat_ver_bitmap_bytesize =
            ((segment_count_nat as u64 / 2) << superblock.log_blocks_per_seg) / 8;
        // Standard layout places NAT in block 0 (<= MAX_BITMAP_BYTES) and SIT in cp_payload;
        // CP_LARGE_NAT_BITMAP_FLAG packs NAT+SIT contiguously across block 0 + cp_payload.
        // CheckpointPack::parse_checkpoint enforces the layout-specific bounds.
        let total_capacity = (cp_payload as u64)
            .checked_mul(BLOCK_SIZE as u64)
            .and_then(|v| v.checked_add(MAX_BITMAP_BYTES as u64))
            .ok_or_else(|| anyhow!("Checkpoint capacity overflow"))?;
        let total_bitmap_bytes = sit_ver_bitmap_bytesize
            .checked_add(nat_ver_bitmap_bytesize)
            .ok_or_else(|| anyhow!("SIT and NAT bitmap sizes overflow"))?;
        ensure!(
            total_bitmap_bytes <= total_capacity,
            "SIT and NAT bitmaps exceed checkpoint capacity"
        );

        Ok(superblock)
    }

    /// Gets the volume name as a string.
    pub fn get_volume_name(&self) -> Result<String, Error> {
        let volume_name = self.volume_name;
        let end = volume_name.iter().position(|&x| x == 0).unwrap_or(volume_name.len());
        String::from_utf16(&volume_name[..end]).map_err(|_| anyhow!("Bad UTF16 in volume name"))
    }

    /// Gets the total size of the filesystem in bytes.
    pub fn get_total_size(&self) -> u64 {
        (self.block_count as u64) * BLOCK_SIZE as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage_device::fake_device::FakeDevice;
    use zerocopy::FromZeros;

    fn update_layout_and_crc(sb: &mut SuperBlock) {
        let blocks_per_seg = BLOCKS_PER_SEGMENT as u32;
        sb.cp_blkaddr = sb.segment0_blkaddr;
        sb.sit_blkaddr = sb.cp_blkaddr + sb.segment_count_ckpt * blocks_per_seg;
        sb.nat_blkaddr = sb.sit_blkaddr + sb.segment_count_sit * blocks_per_seg;
        sb.ssa_blkaddr = sb.nat_blkaddr + sb.segment_count_nat * blocks_per_seg;
        sb.main_blkaddr = sb.ssa_blkaddr + sb.segment_count_ssa * blocks_per_seg;
        sb.segment_count = sb.segment_count_ckpt
            + sb.segment_count_sit
            + sb.segment_count_nat
            + sb.segment_count_ssa
            + sb.segment_count_main;
        sb.block_count = u64::from(sb.segment0_blkaddr + sb.segment_count * blocks_per_seg);
        if sb.feature & FEATURE_SB_CHKSUM != 0 {
            let offset = std::mem::offset_of!(SuperBlock, crc);
            sb.checksum_offset = offset as u32;
            sb.crc = f2fs_crc32(F2FS_MAGIC, &sb.as_bytes()[..offset]);
        }
    }

    fn make_valid_superblock() -> SuperBlock {
        let mut sb = SuperBlock::new_zeroed();
        sb.magic = F2FS_MAGIC;
        sb.log_blocksize = 12;
        sb.log_blocks_per_seg = 9;
        sb.segment0_blkaddr = BLOCKS_PER_SEGMENT as u32;
        sb.segment_count_ckpt = 2;
        sb.segment_count_sit = 2;
        sb.segment_count_nat = 2;
        sb.segment_count_ssa = 1;
        sb.segment_count_main = 1;
        sb.feature = FEATURE_SB_CHKSUM;
        update_layout_and_crc(&mut sb);
        sb
    }

    fn make_superblock_device(feature: u32) -> FakeDevice {
        let mut superblock = make_valid_superblock();
        superblock.feature = feature;
        update_layout_and_crc(&mut superblock);
        let total_blocks = superblock.block_count as usize;
        let mut image = vec![0u8; total_blocks * BLOCK_SIZE];
        let start = SUPERBLOCK_OFFSET as usize;
        image[start..start + std::mem::size_of::<SuperBlock>()]
            .copy_from_slice(superblock.as_bytes());
        FakeDevice::from_vec(image, BLOCK_SIZE as u32)
    }

    #[fuchsia::test]
    async fn test_standard_extra_attr_features_accepted() {
        let features = FEATURE_ENCRYPT
            | FEATURE_EXTRA_ATTR
            | FEATURE_PROJECT_QUOTA
            | FEATURE_INODE_CHKSUM
            | FEATURE_FLEXIBLE_INLINE_XATTR
            | FEATURE_QUOTA_INO
            | FEATURE_INODE_CRTIME
            | FEATURE_LOST_FOUND
            | FEATURE_VERITY
            | FEATURE_SB_CHKSUM;
        let device = make_superblock_device(features);
        let superblock = SuperBlock::read_from_device(&device, SUPERBLOCK_OFFSET)
            .await
            .expect("standard extra-attr features should be accepted");
        assert_eq!({ superblock.feature }, features);
    }

    #[fuchsia::test]
    async fn test_flexible_inline_xattr_requires_extra_attr() {
        let device = make_superblock_device(FEATURE_FLEXIBLE_INLINE_XATTR);
        assert!(SuperBlock::read_from_device(&device, SUPERBLOCK_OFFSET).await.is_err());
    }

    #[fuchsia::test]
    fn test_checksum_offset_must_match_crc_field() {
        let sb_size = std::mem::size_of::<SuperBlock>();
        let expected_offset = sb_size - std::mem::size_of::<u32>();
        for bad_offset in [0, expected_offset - 1, expected_offset + 1, sb_size] {
            let mut sb = make_valid_superblock();
            sb.checksum_offset = bad_offset as u32;
            sb.crc = f2fs_crc32(F2FS_MAGIC, &sb.as_bytes()[..bad_offset]);
            let err = SuperBlock::parse_bytes(sb.as_bytes())
                .expect_err("non-canonical checksum_offset must fail");
            assert!(
                err.to_string().contains("Invalid checksum_offset"),
                "offset {bad_offset}: unexpected error {err}"
            );
        }
    }

    #[fuchsia::test]
    fn test_large_nat_bitmap_superblock_capacity() {
        let mut sb = make_valid_superblock();
        sb.cp_payload = 1;
        // 160 NAT segments -> (160/2 * 512) / 8 = 5120 B (> MAX_BITMAP_BYTES = 3900 B),
        // 4 SIT segments -> (4/2 * 512) / 8 = 128 B; total 5248 <= 3900 + 4096 = 7996 B.
        sb.segment_count_nat = 160;
        sb.segment_count_sit = 4;
        update_layout_and_crc(&mut sb);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_ok());

        // Exceeding MAX_BITMAP_BYTES + cp_payload * BLOCK_SIZE must be rejected.
        sb.segment_count_nat = 260; // 8320 B > 7996 B
        update_layout_and_crc(&mut sb);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());
    }

    #[fuchsia::test]
    fn test_layout_validation_rejects_invalid_addresses_and_counts() {
        let resign = |sb: &mut SuperBlock| {
            let offset = sb.checksum_offset as usize;
            sb.crc = f2fs_crc32(F2FS_MAGIC, &sb.as_bytes()[..offset]);
        };

        // Contiguous regions reaching addition overflow in region_end on NAT.
        let mut sb = make_valid_superblock();
        let blocks_per_seg = BLOCKS_PER_SEGMENT as u32;
        sb.segment_count_ckpt = 2;
        sb.segment_count_sit = 2;
        sb.segment_count_nat = 2;
        sb.segment0_blkaddr = u32::MAX - 2 * blocks_per_seg * 2 - (blocks_per_seg / 2);
        sb.cp_blkaddr = sb.segment0_blkaddr;
        sb.sit_blkaddr = sb.cp_blkaddr + sb.segment_count_ckpt * blocks_per_seg;
        sb.nat_blkaddr = sb.sit_blkaddr + sb.segment_count_sit * blocks_per_seg;
        resign(&mut sb);
        let err = SuperBlock::parse_bytes(sb.as_bytes())
            .expect_err("region block address overflow must fail");
        assert!(
            err.to_string().contains("Region block address overflow"),
            "unexpected error: {err}"
        );

        // Oversized segment count causing multiplication overflow in region_end.
        let mut sb = make_valid_superblock();
        sb.segment_count_sit = (u32::MAX / blocks_per_seg) + 1;
        resign(&mut sb);
        let err = SuperBlock::parse_bytes(sb.as_bytes())
            .expect_err("segment block count overflow must fail");
        assert!(
            err.to_string().contains("Segment block count overflow"),
            "unexpected error: {err}"
        );

        // Mismatched SIT/NAT boundary.
        let mut sb = make_valid_superblock();
        sb.nat_blkaddr = 0xFFFF_FF00;
        resign(&mut sb);
        let err = SuperBlock::parse_bytes(sb.as_bytes()).expect_err("SIT/NAT mismatch must fail");
        assert!(err.to_string().contains("Invalid SIT/NAT boundary"), "unexpected error: {err}");

        // Understated main_blkaddr (0) leaving metadata unreserved.
        let mut sb = make_valid_superblock();
        sb.main_blkaddr = 0;
        resign(&mut sb);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());

        // segment0_blkaddr overlapping superblocks (blocks 0 and 1).
        let mut sb = make_valid_superblock();
        sb.segment0_blkaddr = 1;
        update_layout_and_crc(&mut sb);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());

        // Mismatched cp_blkaddr.
        let mut sb = make_valid_superblock();
        sb.cp_blkaddr = sb.segment0_blkaddr + 1;
        resign(&mut sb);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());

        // Invalid segment counts: ckpt != 2, odd/small sit/nat, zero ssa/main.
        for mutate in [
            (|sb: &mut SuperBlock| sb.segment_count_ckpt = 1) as fn(&mut SuperBlock),
            |sb| sb.segment_count_ckpt = 4,
            |sb| sb.segment_count_sit = 1,
            |sb| sb.segment_count_sit = 3,
            |sb| sb.segment_count_nat = 0,
            |sb| sb.segment_count_nat = 3,
            |sb| sb.segment_count_ssa = 0,
            |sb| sb.segment_count_main = 0,
        ] {
            let mut sb = make_valid_superblock();
            mutate(&mut sb);
            update_layout_and_crc(&mut sb);
            assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());
        }

        // Unbounded cp_payload (> BLOCKS_PER_SEGMENT - 3).
        for bad_payload in [(BLOCKS_PER_SEGMENT - 2) as u32, u32::MAX] {
            let mut sb = make_valid_superblock();
            sb.cp_payload = bad_payload;
            resign(&mut sb);
            assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());
        }

        // Main area exceeding segment_count and segments exceeding block_count.
        let mut sb = make_valid_superblock();
        sb.segment_count = sb.segment_count - 1;
        resign(&mut sb);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());

        let mut sb = make_valid_superblock();
        sb.block_count = sb.block_count - 1;
        resign(&mut sb);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());
    }

    #[fuchsia::test]
    async fn test_read_from_device_rejects_layout_exceeding_device() {
        let superblock = make_valid_superblock();
        // Device only has 2 blocks, far smaller than superblock.seg_end_blkaddr().
        let mut image = vec![0u8; BLOCK_SIZE * 2];
        let start = SUPERBLOCK_OFFSET as usize;
        image[start..start + std::mem::size_of::<SuperBlock>()]
            .copy_from_slice(superblock.as_bytes());
        let device = FakeDevice::from_vec(image, BLOCK_SIZE as u32);
        let err = SuperBlock::read_from_device(&device, SUPERBLOCK_OFFSET)
            .await
            .expect_err("superblock layout exceeding device size must fail");
        assert!(err.to_string().contains("exceeds device block count"), "unexpected error: {err}");
    }

    #[fuchsia::test]
    async fn test_read_from_device_rejects_cross_block_offset() {
        let device = FakeDevice::new(4, BLOCK_SIZE as u32);
        let err = SuperBlock::read_from_device(&device, 2048)
            .await
            .expect_err("cross-block superblock offset must fail");
        assert!(err.to_string().contains("crosses block boundary"), "unexpected error: {err}");
    }
}
