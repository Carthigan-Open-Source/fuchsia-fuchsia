// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! EROFS compressed inode zmap format definitions and entry decoding.
//!
//! This crate is shared across:
//! - `//src/storage/erofs` (filesystem parsing and synchronous reads),
//! - `//src/storage/lib/mapping` & `//src/storage/lib/block_server` (driver-side zmap resolution,
//!   parent run planning, and direct-mode decompression), and
//! - `//src/storage/lib/blob_pager_and_verifier` (`pkg-cache` post-Merkle-verification
//!   decompression).

use static_assertions::assert_eq_size;
use std::sync::Arc;
use thiserror::Error;
use zerocopy::byteorder::little_endian::U16 as LEU16;
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes, KnownLayout, Unaligned};

/// The bit width of the low value field in compact cluster index entries (`clusterofs` / `delta0`).
/// This is fixed at 12 bits for all supported EROFS block sizes (`512..=4096`).
pub const COMPACT_ENTRY_LOBITS: u32 = 12;

/// Minimum supported EROFS block size in bytes (`1 << 9`).
pub const MIN_BLOCK_SIZE: u32 = 512;

/// Maximum supported EROFS block size in bytes (`1 << 12`).
pub const MAX_BLOCK_SIZE: u32 = 4096;

/// Logical cluster index entry for the legacy `CompressedFull` data layout.
#[derive(Debug, Clone, Copy, KnownLayout, FromBytes, IntoBytes, Immutable, Unaligned)]
#[repr(C)]
pub struct LClusterIndex {
    /// Advisory bits (including cluster type in bits 0..2).
    pub advisory_flags: LEU16,
    /// For HEAD/PLAIN clusters, byte offset within the logical cluster where the extent starts.
    pub extent_start_offset: LEU16,
    /// For HEAD/PLAIN clusters: 4-byte little-endian physical block address.
    /// For NONHEAD clusters: `[delta0: u16, delta1: u16]` in little-endian.
    pub data_union: [u8; 4],
}
assert_eq_size!(LClusterIndex, [u8; 8]);

/// Errors encountered while validating specs or parsing EROFS zmaps.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum ZmapError {
    #[error("Invalid EROFS block size: {0} (must be a power of two in 512..=4096)")]
    InvalidBlockSize(u32),
    #[error("Invalid zmap layout value: {0}")]
    InvalidZmapLayout(u8),
    #[error("Invalid zmap specification: {0}")]
    InvalidSpec(&'static str),
    #[error("Invalid logical cluster type {0}")]
    InvalidLClusterType(u16),
    #[error("Expected HEAD logical cluster at lcn {0}")]
    ExpectedHeadLCluster(u64),
    #[error(
        "Logical cluster number {cluster_index} out of bounds (total clusters: {total_lclusters})"
    )]
    LClusterOutOfBounds { cluster_index: u64, total_lclusters: u64 },
    #[error("Invalid NonHead delta0 {delta0} at cluster index {cluster_index}")]
    InvalidLClusterDelta { cluster_index: u64, delta0: u16 },
    #[error("Corrupted compact cluster index pack: {0}")]
    CorruptedCompactClusterPack(&'static str),
    #[error(
        "Compact cluster pack offset {byte_offset}..{} out of bounds (pack size: {pack_size})",
        byte_offset + 4
    )]
    CompactPackOutOfBounds { byte_offset: usize, pack_size: usize },
    #[error("Logical offset {offset} is before start of initial cluster {cluster_start}")]
    InvalidClusterOffset { offset: u64, cluster_start: u64 },
    #[error("Compressed EROFS extent exceeds parent bounds or size limits")]
    ExtentOutOfBounds,
    #[error("Integer overflow during zmap calculation")]
    Overflow,
}

/// Error returned when resolving a zmap entry against a [`ZmapReader`].
#[derive(Debug, Error, Clone, PartialEq)]
pub enum ResolveError<E> {
    #[error(transparent)]
    Zmap(#[from] ZmapError),
    #[error("Failed to read zmap bytes: {0}")]
    Read(E),
}

/// Minimal byte-range reader abstraction for reading EROFS zmap tables (e.g. from a `zx::Vmo`,
/// an `erofs::readers::Reader`, or an in-memory byte slice).
pub trait ZmapReader {
    type Error;

    /// Reads exactly `buf.len()` bytes starting at `offset`.
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error>;
}

impl ZmapReader for [u8] {
    type Error = ZmapError;

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        let start = usize::try_from(offset).map_err(|_| ZmapError::ExtentOutOfBounds)?;
        let end = start.checked_add(buf.len()).ok_or(ZmapError::Overflow)?;
        let slice = self.get(start..end).ok_or(ZmapError::ExtentOutOfBounds)?;
        buf.copy_from_slice(slice);
        Ok(())
    }
}

impl<T: ZmapReader + ?Sized> ZmapReader for &T {
    type Error = T::Error;

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        (**self).read(offset, buf)
    }
}

impl<T: ZmapReader + ?Sized> ZmapReader for Arc<T> {
    type Error = T::Error;

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        (**self).read(offset, buf)
    }
}

/// Encoding layout of an EROFS compressed inode's zmap index table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ZmapLayout {
    Full = 1,
    Compact4B = 2,
    Compact2B = 3,
}

impl TryFrom<u8> for ZmapLayout {
    type Error = ZmapError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Full),
            2 => Ok(Self::Compact4B),
            3 => Ok(Self::Compact2B),
            other => Err(ZmapError::InvalidZmapLayout(other)),
        }
    }
}

/// Complete specification needed to locate, validate, and decode a compressed EROFS inode's zmap
/// directly from its backing parent file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErofsZmapSpec {
    /// Byte offset in the backing parent file where the EROFS image begins (`fsoffset`).
    pub image_offset: u64,
    /// Byte offset in the backing parent file where the inode's zmap table starts
    /// (`image_offset + index_table_offset`).
    pub zmap_offset: u64,
    /// Exact byte length of the zmap table (`index_end_offset - index_table_offset`).
    pub zmap_length: u32,
    /// Logical uncompressed file size in bytes.
    pub file_size: u64,
    /// EROFS block size in bytes (power of two in `512..=4096`).
    pub block_size: u32,
    pub layout: ZmapLayout,
    /// True if `EROFS_FEATURE_INCOMPAT_ZERO_PADDING` is set in the EROFS superblock.
    pub zero_padding: bool,
}

impl ErofsZmapSpec {
    /// Total number of logical clusters covering `self.file_size`.
    ///
    /// # Panics
    ///
    /// Panics if `self.block_size` is zero.
    pub fn total_lclusters(&self) -> u64 {
        self.file_size.div_ceil(u64::from(self.block_size))
    }

    /// Byte offset of the zmap table relative to the start of the EROFS image.
    pub fn table_offset_in_image(&self) -> Result<u64, ZmapError> {
        self.zmap_offset
            .checked_sub(self.image_offset)
            .ok_or(ZmapError::InvalidSpec("zmap_offset is before image_offset"))
    }

    /// Computes the exact expected byte length of the zmap table for this spec.
    pub fn expected_zmap_length(&self) -> Result<u64, ZmapError> {
        if !is_valid_block_size(self.block_size) {
            return Err(ZmapError::InvalidBlockSize(self.block_size));
        }
        if self.file_size == 0 {
            return Err(ZmapError::InvalidSpec("file_size must be non-zero"));
        }
        let table_offset = self.table_offset_in_image()?;
        if table_offset % 8 != 0 {
            return Err(ZmapError::InvalidSpec("zmap table offset must be 8-byte aligned"));
        }
        let total_lclusters = self.total_lclusters();
        match self.layout {
            ZmapLayout::Full => total_lclusters.checked_mul(8).ok_or(ZmapError::Overflow),
            ZmapLayout::Compact4B | ZmapLayout::Compact2B => {
                let pos = compact_entry_pos(
                    table_offset,
                    self.layout == ZmapLayout::Compact2B,
                    total_lclusters,
                    total_lclusters - 1,
                )?;
                let end = pos
                    .pack_offset_bytes
                    .checked_add(pos.pack_size())
                    .ok_or(ZmapError::Overflow)?;
                end.checked_sub(table_offset).ok_or(ZmapError::Overflow)
            }
        }
    }

    /// Validates this spec against a backing parent file of `parent_len` bytes.
    pub fn validate(&self, parent_len: u64) -> Result<(), ZmapError> {
        let expected_len = self.expected_zmap_length()?;
        if expected_len != u64::from(self.zmap_length) {
            return Err(ZmapError::InvalidSpec(
                "zmap_length does not match expected table size for file_size and layout",
            ));
        }
        let zmap_end =
            self.zmap_offset.checked_add(u64::from(self.zmap_length)).ok_or(ZmapError::Overflow)?;
        if zmap_end > parent_len {
            return Err(ZmapError::InvalidSpec("zmap extends past end of parent file"));
        }
        Ok(())
    }

    /// Reads and decodes the [`LClusterEntry`] at `cluster_index` from `reader`.
    pub fn read_lcluster_entry<R: ZmapReader>(
        &self,
        reader: R,
        cluster_index: u64,
    ) -> Result<LClusterEntry, ResolveError<R::Error>> {
        if !is_valid_block_size(self.block_size) {
            return Err(ZmapError::InvalidBlockSize(self.block_size).into());
        }
        let table_offset = self.table_offset_in_image()?;
        if !table_offset.is_multiple_of(8) {
            return Err(ZmapError::InvalidSpec("zmap table offset must be 8-byte aligned").into());
        }
        let zmap_end =
            self.zmap_offset.checked_add(u64::from(self.zmap_length)).ok_or(ZmapError::Overflow)?;
        let total_lclusters = self.total_lclusters();
        if cluster_index >= total_lclusters {
            return Err(ZmapError::LClusterOutOfBounds { cluster_index, total_lclusters }.into());
        }
        match self.layout {
            ZmapLayout::Full => {
                let entry_offset = self
                    .zmap_offset
                    .checked_add(cluster_index.checked_mul(8).ok_or(ZmapError::Overflow)?)
                    .ok_or(ZmapError::Overflow)?;
                let entry_end = entry_offset.checked_add(8).ok_or(ZmapError::Overflow)?;
                if entry_end > zmap_end {
                    return Err(ZmapError::ExtentOutOfBounds.into());
                }
                LClusterEntry::read_full_entry(reader, entry_offset)
            }
            ZmapLayout::Compact4B | ZmapLayout::Compact2B => {
                let pos = compact_entry_pos(
                    table_offset,
                    self.layout == ZmapLayout::Compact2B,
                    total_lclusters,
                    cluster_index,
                )?;
                let pack_abs_offset = self
                    .image_offset
                    .checked_add(pos.pack_offset_bytes)
                    .ok_or(ZmapError::Overflow)?;
                let pack_end =
                    pack_abs_offset.checked_add(pos.pack_size()).ok_or(ZmapError::Overflow)?;
                if pack_end > zmap_end {
                    return Err(ZmapError::ExtentOutOfBounds.into());
                }
                let pack = CompactPack::read_at(reader, pack_abs_offset, pos.layout)?;
                decode_compact_entry(&pack, &pos).map_err(ResolveError::Zmap)
            }
        }
    }
}

/// Returns `true` if `block_size` is a valid EROFS block size (power of two in `512..=4096`).
pub const fn is_valid_block_size(block_size: u32) -> bool {
    block_size.is_power_of_two() && block_size >= MIN_BLOCK_SIZE && block_size <= MAX_BLOCK_SIZE
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LClusterType {
    Plain,
    Head1,
    NonHead,
    Head2,
}

impl LClusterType {
    pub fn is_head(&self) -> bool {
        matches!(self, Self::Head1 | Self::Head2 | Self::Plain)
    }
}

impl TryFrom<u16> for LClusterType {
    type Error = ZmapError;

    fn try_from(advise: u16) -> Result<Self, Self::Error> {
        match advise & 3 {
            0 => Ok(Self::Plain),
            1 => Ok(Self::Head1),
            2 => Ok(Self::NonHead),
            3 => Ok(Self::Head2),
            other => Err(ZmapError::InvalidLClusterType(other)),
        }
    }
}

/// A head lcluster where a compressed or plain extent begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LClusterHead {
    /// `Head1`, `Head2`, or `Plain`.
    pub cluster_type: LClusterType,
    /// Physical block address (in EROFS block units, relative to `image_offset`). `0` = sparse.
    pub block_addr: u32,
    /// Byte offset within this logical cluster where the extent begins.
    pub extent_start_offset: u16,
}

impl LClusterHead {
    pub fn is_plain(&self) -> bool {
        self.cluster_type == LClusterType::Plain
    }

    pub fn logical_start(&self, cluster_index: u64, lcluster_size: u64) -> Option<u64> {
        cluster_index.checked_mul(lcluster_size)?.checked_add(u64::from(self.extent_start_offset))
    }
}

/// An entry describing a single logical cluster in a compressed EROFS inode's zmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LClusterEntry {
    Head(LClusterHead),
    NonHead { delta0: u16 },
}

impl LClusterEntry {
    /// Parses a single `CompressedFull` [`LClusterIndex`] entry.
    pub fn parse_full_entry(raw: &LClusterIndex) -> Result<Self, ZmapError> {
        let advise = raw.advisory_flags.get();
        let cluster_type = LClusterType::try_from(advise)?;
        let extent_start_offset = raw.extent_start_offset.get();

        if cluster_type.is_head() {
            let block_addr = u32::from_le_bytes(raw.data_union);
            Ok(Self::Head(LClusterHead { cluster_type, block_addr, extent_start_offset }))
        } else {
            let delta0 = u16::from_le_bytes([raw.data_union[0], raw.data_union[1]]);
            Ok(Self::NonHead { delta0 })
        }
    }

    /// Reads and parses a single `CompressedFull` entry from `reader` at `offset`.
    pub fn read_full_entry<R: ZmapReader>(
        reader: R,
        offset: u64,
    ) -> Result<Self, ResolveError<R::Error>> {
        let mut raw = LClusterIndex::new_zeroed();
        reader.read(offset, raw.as_mut_bytes()).map_err(ResolveError::Read)?;
        Self::parse_full_entry(&raw).map_err(ResolveError::Zmap)
    }
}

/// Layout and geometry of a compact logical cluster index pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactPackLayout {
    /// 8-byte pack: 2 entries (16 bits each) followed by 4-byte `base_pblk`.
    Pack4B,
    /// 32-byte pack: 16 entries (14 bits each) followed by 4-byte `base_pblk`.
    Pack2B,
}

impl CompactPackLayout {
    pub const fn pack_size(&self) -> u64 {
        match self {
            Self::Pack4B => 8,
            Self::Pack2B => 32,
        }
    }

    pub const fn entry_count(&self) -> usize {
        match self {
            Self::Pack4B => 2,
            Self::Pack2B => 16,
        }
    }

    pub const fn encode_bits(&self) -> usize {
        match self {
            Self::Pack4B => 16,
            Self::Pack2B => 14,
        }
    }
}

/// Position and layout of a compact logical cluster index entry relative to the EROFS image start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactEntry {
    /// Start offset of the pack containing this entry (relative to the start of the EROFS image).
    pub pack_offset_bytes: u64,
    pub layout: CompactPackLayout,
    pub entry_index: usize,
}

impl CompactEntry {
    pub fn pack_size(&self) -> u64 {
        self.layout.pack_size()
    }

    pub fn entry_count(&self) -> usize {
        self.layout.entry_count()
    }

    pub fn encode_bits(&self) -> usize {
        self.layout.encode_bits()
    }
}

/// Computes the pack offset (relative to the EROFS image start), pack layout, and entry index for
/// `cluster_index` in a `CompressedCompact` zmap table starting at `table_offset`.
pub fn compact_entry_pos(
    table_offset: u64,
    is_compact_2b: bool,
    total_lclusters: u64,
    cluster_index: u64,
) -> Result<CompactEntry, ZmapError> {
    if cluster_index >= total_lclusters {
        return Err(ZmapError::LClusterOutOfBounds { cluster_index, total_lclusters });
    }
    if table_offset % 8 != 0 {
        return Err(ZmapError::InvalidSpec("zmap table offset must be 8-byte aligned"));
    }

    // Number of 4B entries needed to align to a 32-byte boundary for 2B packs.
    let initial_4b_count = ((32 - (table_offset % 32)) / 4) & 7;
    let middle_2b_count = if is_compact_2b && initial_4b_count < total_lclusters {
        (total_lclusters - initial_4b_count) & !15
    } else {
        0
    };

    let (pack_pos, layout, entry_index) = if cluster_index < initial_4b_count {
        let pack_idx = cluster_index / 2;
        let offset = table_offset
            .checked_add(pack_idx.checked_mul(8).ok_or(ZmapError::Overflow)?)
            .ok_or(ZmapError::Overflow)?;
        (offset, CompactPackLayout::Pack4B, (cluster_index % 2) as usize)
    } else if cluster_index < initial_4b_count + middle_2b_count {
        let rel_lcn = cluster_index - initial_4b_count;
        let base_2b_offset =
            table_offset.checked_add(initial_4b_count * 4).ok_or(ZmapError::Overflow)?;
        let pack_idx = rel_lcn / 16;
        let offset = base_2b_offset
            .checked_add(pack_idx.checked_mul(32).ok_or(ZmapError::Overflow)?)
            .ok_or(ZmapError::Overflow)?;
        (offset, CompactPackLayout::Pack2B, (rel_lcn % 16) as usize)
    } else {
        let rel_lcn = cluster_index - initial_4b_count - middle_2b_count;
        let base_trailing_offset = table_offset
            .checked_add(initial_4b_count * 4)
            .ok_or(ZmapError::Overflow)?
            .checked_add(middle_2b_count.checked_mul(2).ok_or(ZmapError::Overflow)?)
            .ok_or(ZmapError::Overflow)?;
        let pack_idx = rel_lcn / 2;
        let offset = base_trailing_offset
            .checked_add(pack_idx.checked_mul(8).ok_or(ZmapError::Overflow)?)
            .ok_or(ZmapError::Overflow)?;
        (offset, CompactPackLayout::Pack4B, (rel_lcn % 2) as usize)
    };

    pack_pos.checked_add(layout.pack_size()).ok_or(ZmapError::Overflow)?;
    Ok(CompactEntry { pack_offset_bytes: pack_pos, layout, entry_index })
}

/// An on-disk compact logical cluster index pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactPack {
    layout: CompactPackLayout,
    data: [u8; 32],
}

impl CompactPack {
    /// Reads a compact pack from `reader` at `offset`.
    pub fn read_at<R: ZmapReader>(
        reader: R,
        offset: u64,
        layout: CompactPackLayout,
    ) -> Result<Self, ResolveError<R::Error>> {
        let mut data = [0u8; 32];
        let pack_size = layout.pack_size() as usize;
        reader.read(offset, &mut data[..pack_size]).map_err(ResolveError::Read)?;
        Ok(Self { layout, data })
    }

    pub fn from_bytes(layout: CompactPackLayout, buf: &[u8]) -> Result<Self, ZmapError> {
        let min_size = layout.pack_size() as usize;
        if buf.len() < min_size {
            return Err(ZmapError::CompactPackOutOfBounds { byte_offset: 0, pack_size: buf.len() });
        }
        let mut data = [0u8; 32];
        data[..min_size].copy_from_slice(&buf[..min_size]);
        Ok(Self { layout, data })
    }

    pub fn base_pblk(&self) -> Result<u32, ZmapError> {
        let size = self.layout.pack_size() as usize;
        let bytes: [u8; 4] = self
            .data
            .get(size - 4..size)
            .ok_or(ZmapError::CompactPackOutOfBounds { byte_offset: size - 4, pack_size: size })?
            .try_into()
            .map_err(|_| ZmapError::CompactPackOutOfBounds {
                byte_offset: size - 4,
                pack_size: size,
            })?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn entry(&self, entry_index: usize) -> Result<CompactPackEntry, ZmapError> {
        let pack_size = self.layout.pack_size() as usize;
        if entry_index >= self.layout.entry_count() {
            return Err(ZmapError::CompactPackOutOfBounds { byte_offset: pack_size, pack_size });
        }
        let bit_offset = self.layout.encode_bits() * entry_index;
        let byte_offset = bit_offset / 8;
        let bit_shift = bit_offset & 7;
        let bytes: [u8; 4] = self
            .data
            .get(byte_offset..byte_offset + 4)
            .ok_or(ZmapError::CompactPackOutOfBounds { byte_offset, pack_size })?
            .try_into()
            .map_err(|_| ZmapError::CompactPackOutOfBounds { byte_offset, pack_size })?;
        let v = u32::from_le_bytes(bytes) >> bit_shift;
        let mask = (1u32 << COMPACT_ENTRY_LOBITS) - 1;
        let data = (v & mask) as u16;
        let type_raw = ((v >> COMPACT_ENTRY_LOBITS) & 3) as u16;
        let cluster_type = LClusterType::try_from(type_raw)?;
        Ok(CompactPackEntry { data, cluster_type })
    }
}

/// An individual entry decoded from a compact logical cluster index pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactPackEntry {
    data: u16,
    cluster_type: LClusterType,
}

impl CompactPackEntry {
    pub fn cluster_type(&self) -> LClusterType {
        self.cluster_type
    }

    pub fn extent_start_offset(&self) -> u16 {
        self.data
    }

    pub fn delta0(&self) -> u16 {
        self.data
    }
}

fn decode_compact_entry(
    pack: &CompactPack,
    pos: &CompactEntry,
) -> Result<LClusterEntry, ZmapError> {
    let entry = pack.entry(pos.entry_index)?;

    if entry.cluster_type() == LClusterType::NonHead {
        let delta0 = if pos.entry_index + 1 != pos.entry_count() {
            entry.delta0()
        } else {
            if pos.entry_index == 0 {
                return Err(ZmapError::CorruptedCompactClusterPack(
                    "missing preceding entry for delta0 inference",
                ));
            }
            let prev_entry = pack.entry(pos.entry_index - 1)?;
            if prev_entry.cluster_type() != LClusterType::NonHead {
                1
            } else {
                prev_entry.delta0().checked_add(1).ok_or(ZmapError::Overflow)?
            }
        };

        Ok(LClusterEntry::NonHead { delta0 })
    } else {
        let base_pblk = pack.base_pblk()?;

        let mut entry_i = pos.entry_index;
        let mut nblk = 1u32;

        while entry_i > 0 {
            entry_i -= 1;
            let prev_entry = pack.entry(entry_i)?;
            if prev_entry.cluster_type() == LClusterType::NonHead {
                let step = prev_entry.delta0() as usize;
                if entry_i >= step {
                    entry_i -= step;
                    nblk += 1;
                } else {
                    break;
                }
            } else {
                nblk += 1;
            }
        }

        let extent_start_offset = entry.extent_start_offset();
        let block_addr = if base_pblk == u32::MAX {
            0
        } else {
            base_pblk.checked_add(nblk).ok_or(ZmapError::Overflow)?
        };
        Ok(LClusterEntry::Head(LClusterHead {
            cluster_type: entry.cluster_type(),
            block_addr,
            extent_start_offset,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_4b(e0: (LClusterType, u16), e1: (LClusterType, u16), base_pblk: u32) -> [u8; 8] {
        let encode = |(ty, val): (LClusterType, u16)| -> u16 {
            let ty_bits: u16 = match ty {
                LClusterType::Plain => 0,
                LClusterType::Head1 => 1,
                LClusterType::NonHead => 2,
                LClusterType::Head2 => 3,
            };
            (ty_bits << COMPACT_ENTRY_LOBITS) | (val & ((1 << COMPACT_ENTRY_LOBITS) - 1))
        };
        let mut out = [0u8; 8];
        out[0..2].copy_from_slice(&encode(e0).to_le_bytes());
        out[2..4].copy_from_slice(&encode(e1).to_le_bytes());
        out[4..8].copy_from_slice(&base_pblk.to_le_bytes());
        out
    }

    fn pack_2b(entries: &[(LClusterType, u16); 16], base_pblk: u32) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, &(ty, val)) in entries.iter().enumerate() {
            let ty_bits: u32 = match ty {
                LClusterType::Plain => 0,
                LClusterType::Head1 => 1,
                LClusterType::NonHead => 2,
                LClusterType::Head2 => 3,
            };
            let v: u32 = (ty_bits << COMPACT_ENTRY_LOBITS) | u32::from(val & 0xfff);
            let bit_off = i * 14;
            let byte_off = bit_off / 8;
            let shift = bit_off & 7;
            let shifted = v << shift;
            for b in 0..4 {
                if byte_off + b < 28 {
                    out[byte_off + b] |= ((shifted >> (b * 8)) & 0xff) as u8;
                }
            }
        }
        out[28..32].copy_from_slice(&base_pblk.to_le_bytes());
        out
    }

    #[test]
    fn test_spec_validation_and_compact_pack_bounds() {
        let bad_bs = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: 4096,
            zmap_length: 8,
            file_size: 4096,
            block_size: 3000,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };
        assert_eq!(bad_bs.validate(65536), Err(ZmapError::InvalidBlockSize(3000)));

        let zero_bs = ErofsZmapSpec { block_size: 0, ..bad_bs };
        let empty = [0u8; 64];
        assert_eq!(
            zero_bs.read_lcluster_entry(&empty[..], 0),
            Err(ResolveError::Zmap(ZmapError::InvalidBlockSize(0)))
        );

        let bad_len = ErofsZmapSpec { block_size: 4096, zmap_length: 16, ..bad_bs };
        assert_eq!(
            bad_len.validate(65536),
            Err(ZmapError::InvalidSpec(
                "zmap_length does not match expected table size for file_size and layout"
            ))
        );

        let valid = ErofsZmapSpec { block_size: 4096, ..bad_bs };
        assert_eq!(valid.validate(4104), Ok(()));
        assert_eq!(
            valid.validate(4103),
            Err(ZmapError::InvalidSpec("zmap extends past end of parent file"))
        );

        let pack_4b = CompactPack::from_bytes(CompactPackLayout::Pack4B, &[0u8; 8]).unwrap();
        assert_eq!(
            pack_4b.entry(2),
            Err(ZmapError::CompactPackOutOfBounds { byte_offset: 8, pack_size: 8 })
        );
        assert_eq!(
            pack_4b.entry(usize::MAX),
            Err(ZmapError::CompactPackOutOfBounds { byte_offset: 8, pack_size: 8 })
        );
        let pack_2b = CompactPack::from_bytes(CompactPackLayout::Pack2B, &[0u8; 32]).unwrap();
        assert_eq!(
            pack_2b.entry(16),
            Err(ZmapError::CompactPackOutOfBounds { byte_offset: 32, pack_size: 32 })
        );
    }

    #[test]
    fn test_read_lcluster_entry_full_compact_4b_and_compact_2b() {
        // Full layout entry
        let mut full_parent = vec![0u8; 64];
        let full_entries = [
            LClusterIndex {
                advisory_flags: LEU16::new(1),
                extent_start_offset: LEU16::new(12),
                data_union: 7u32.to_le_bytes(),
            },
            LClusterIndex {
                advisory_flags: LEU16::new(2),
                extent_start_offset: LEU16::new(0),
                data_union: [1, 0, 0, 0],
            },
        ];
        full_parent[16..32].copy_from_slice(full_entries.as_bytes());
        let full_spec = ErofsZmapSpec {
            image_offset: 8,
            zmap_offset: 16,
            zmap_length: 16,
            file_size: 8192,
            block_size: 4096,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };
        full_spec.validate(full_parent.len() as u64).unwrap();
        assert_eq!(
            full_spec.read_lcluster_entry(full_parent.as_slice(), 0).unwrap(),
            LClusterEntry::Head(LClusterHead {
                cluster_type: LClusterType::Head1,
                block_addr: 7,
                extent_start_offset: 12,
            })
        );
        assert_eq!(
            full_spec.read_lcluster_entry(full_parent.as_slice(), 1).unwrap(),
            LClusterEntry::NonHead { delta0: 1 }
        );

        // Compact2B with table_offset % 32 == 24 (2 initial 4B + 16 middle 2B + 1 trailing 4B)
        let image_offset = 4096u64;
        let table_offset = 24u64;
        let p0 = pack_4b((LClusterType::Head1, 0), (LClusterType::NonHead, 0), 3);
        let mut mid = [(LClusterType::NonHead, 1u16); 16];
        for i in 0..8 {
            mid[i * 2] = (LClusterType::Head1, 0);
            mid[i * 2 + 1] = (LClusterType::NonHead, 1);
        }
        let p1 = pack_2b(&mid, 4);
        let p2 = pack_4b((LClusterType::Head1, 5), (LClusterType::Plain, 0), 12);
        let zmap = [p0.as_slice(), p1.as_slice(), p2.as_slice()].concat();
        let mut compact_parent = vec![0u8; image_offset as usize + 128];
        compact_parent[image_offset as usize + table_offset as usize
            ..image_offset as usize + table_offset as usize + zmap.len()]
            .copy_from_slice(&zmap);

        let compact_spec = ErofsZmapSpec {
            image_offset,
            zmap_offset: image_offset + table_offset,
            zmap_length: zmap.len() as u32,
            file_size: 19 * 4096,
            block_size: 4096,
            layout: ZmapLayout::Compact2B,
            zero_padding: true,
        };
        compact_spec.validate(compact_parent.len() as u64).unwrap();
        assert_eq!(
            compact_spec.read_lcluster_entry(compact_parent.as_slice(), 0).unwrap(),
            LClusterEntry::Head(LClusterHead {
                cluster_type: LClusterType::Head1,
                block_addr: 4,
                extent_start_offset: 0,
            })
        );
        assert_eq!(
            compact_spec.read_lcluster_entry(compact_parent.as_slice(), 1).unwrap(),
            LClusterEntry::NonHead { delta0: 1 }
        );
        assert_eq!(
            compact_spec.read_lcluster_entry(compact_parent.as_slice(), 2).unwrap(),
            LClusterEntry::Head(LClusterHead {
                cluster_type: LClusterType::Head1,
                block_addr: 5,
                extent_start_offset: 0,
            })
        );
        assert_eq!(
            compact_spec.read_lcluster_entry(compact_parent.as_slice(), 18).unwrap(),
            LClusterEntry::Head(LClusterHead {
                cluster_type: LClusterType::Head1,
                block_addr: 13,
                extent_start_offset: 5,
            })
        );

        // Compact4B with >= 16 clusters (19 clusters -> 10 4B packs, middle_2b_count == 0).
        let mut packs_4b = Vec::with_capacity(10 * 8);
        for pack_idx in 0..10u32 {
            let e0 = (LClusterType::Head1, (pack_idx as u16) * 3);
            let e1 =
                if pack_idx == 9 { (LClusterType::Plain, 0) } else { (LClusterType::NonHead, 0) };
            packs_4b.extend_from_slice(&pack_4b(e0, e1, 20 + pack_idx));
        }
        let mut compact4b_parent = vec![0u8; image_offset as usize + 128];
        compact4b_parent[image_offset as usize + table_offset as usize
            ..image_offset as usize + table_offset as usize + packs_4b.len()]
            .copy_from_slice(&packs_4b);
        let compact4b_spec = ErofsZmapSpec {
            image_offset,
            zmap_offset: image_offset + table_offset,
            zmap_length: packs_4b.len() as u32,
            file_size: 19 * 4096,
            block_size: 4096,
            layout: ZmapLayout::Compact4B,
            zero_padding: true,
        };
        assert_eq!(compact4b_spec.expected_zmap_length().unwrap(), 80);
        compact4b_spec.validate(compact4b_parent.len() as u64).unwrap();
        assert_eq!(
            compact4b_spec.read_lcluster_entry(compact4b_parent.as_slice(), 0).unwrap(),
            LClusterEntry::Head(LClusterHead {
                cluster_type: LClusterType::Head1,
                block_addr: 21,
                extent_start_offset: 0,
            })
        );
        assert_eq!(
            compact4b_spec.read_lcluster_entry(compact4b_parent.as_slice(), 1).unwrap(),
            LClusterEntry::NonHead { delta0: 1 }
        );
        assert_eq!(
            compact4b_spec.read_lcluster_entry(compact4b_parent.as_slice(), 18).unwrap(),
            LClusterEntry::Head(LClusterHead {
                cluster_type: LClusterType::Head1,
                block_addr: 30,
                extent_start_offset: 27,
            })
        );

        // Unaligned table_offset must be rejected directly by compact_entry_pos.
        assert!(matches!(compact_entry_pos(4, true, 19, 0), Err(ZmapError::InvalidSpec(_))));

        // Wrapping pack end offset must be rejected by compact_entry_pos (both Pack4B and Pack2B).
        assert_eq!(compact_entry_pos(u64::MAX - 7, false, 2, 0), Err(ZmapError::Overflow));
        assert_eq!(compact_entry_pos(u64::MAX - 31, true, 16, 0), Err(ZmapError::Overflow));

        // read_lcluster_entry must reject unvalidated specs with bad alignment, zmap_offset before
        // image_offset, wrapping zmap_offset + zmap_length, or reads past zmap_length.
        assert!(matches!(
            ErofsZmapSpec { zmap_offset: 4, image_offset: 8, ..full_spec }
                .read_lcluster_entry(full_parent.as_slice(), 0),
            Err(ResolveError::Zmap(ZmapError::InvalidSpec(_)))
        ));
        assert!(matches!(
            ErofsZmapSpec { zmap_offset: 12, image_offset: 8, ..full_spec }
                .read_lcluster_entry(full_parent.as_slice(), 0),
            Err(ResolveError::Zmap(ZmapError::InvalidSpec(_)))
        ));
        assert_eq!(
            ErofsZmapSpec {
                zmap_offset: u64::MAX - 7,
                image_offset: u64::MAX - 7,
                zmap_length: 8,
                ..full_spec
            }
            .read_lcluster_entry(full_parent.as_slice(), 0),
            Err(ResolveError::Zmap(ZmapError::Overflow))
        );
        assert_eq!(
            ErofsZmapSpec { zmap_length: 8, ..full_spec }
                .read_lcluster_entry(full_parent.as_slice(), 1),
            Err(ResolveError::Zmap(ZmapError::ExtentOutOfBounds))
        );
        assert_eq!(
            ErofsZmapSpec { zmap_length: 8, ..compact_spec }
                .read_lcluster_entry(compact_parent.as_slice(), 2),
            Err(ResolveError::Zmap(ZmapError::ExtentOutOfBounds))
        );
    }
}
