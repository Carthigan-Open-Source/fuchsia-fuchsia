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

impl SuperBlock {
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
        Self::parse_bytes(&buf)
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

        let cp_payload = superblock.cp_payload as usize;
        let sit_ver_bitmap_bytesize = (((superblock.segment_count_sit as u64 / 2)
            << superblock.log_blocks_per_seg)
            / 8) as usize;
        let nat_ver_bitmap_bytesize = (((superblock.segment_count_nat as u64 / 2)
            << superblock.log_blocks_per_seg)
            / 8) as usize;
        // Standard layout places NAT in block 0 (<= MAX_BITMAP_BYTES) and SIT in cp_payload;
        // CP_LARGE_NAT_BITMAP_FLAG packs NAT+SIT contiguously across block 0 + cp_payload.
        // CheckpointPack::parse_checkpoint enforces the layout-specific bounds.
        let total_capacity = cp_payload
            .checked_mul(BLOCK_SIZE)
            .and_then(|v| v.checked_add(MAX_BITMAP_BYTES))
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

    fn make_superblock_device(feature: u32) -> FakeDevice {
        let mut superblock = SuperBlock::new_zeroed();
        superblock.magic = F2FS_MAGIC;
        superblock.log_blocksize = 12;
        superblock.log_blocks_per_seg = 9;
        superblock.feature = feature;
        superblock.segment_count_sit = 2;
        superblock.segment_count_nat = 2;
        if feature & FEATURE_SB_CHKSUM != 0 {
            let offset = std::mem::offset_of!(SuperBlock, crc);
            superblock.checksum_offset = offset as u32;
            superblock.crc = f2fs_crc32(F2FS_MAGIC, &superblock.as_bytes()[..offset]);
        }
        let mut image = vec![0u8; BLOCK_SIZE * 2];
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

    fn make_valid_superblock() -> SuperBlock {
        let mut sb = SuperBlock::new_zeroed();
        sb.magic = F2FS_MAGIC;
        sb.log_blocksize = 12;
        sb.log_blocks_per_seg = 9;
        sb.segment0_blkaddr = 0x200;
        sb.segment_count_sit = 2;
        sb.segment_count_nat = 2;
        sb.feature = FEATURE_SB_CHKSUM;
        sb.checksum_offset =
            (std::mem::size_of::<SuperBlock>() - std::mem::size_of::<u32>()) as u32;
        let offset = sb.checksum_offset as usize;
        sb.crc = f2fs_crc32(F2FS_MAGIC, &sb.as_bytes()[..offset]);
        sb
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
        let offset = sb.checksum_offset as usize;
        sb.crc = f2fs_crc32(F2FS_MAGIC, &sb.as_bytes()[..offset]);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_ok());

        // Exceeding MAX_BITMAP_BYTES + cp_payload * BLOCK_SIZE must be rejected.
        sb.segment_count_nat = 260; // 8320 B > 7996 B
        sb.crc = f2fs_crc32(F2FS_MAGIC, &sb.as_bytes()[..offset]);
        assert!(SuperBlock::parse_bytes(sb.as_bytes()).is_err());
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
