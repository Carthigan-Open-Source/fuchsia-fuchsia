// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! EROFS compressed inode zmap decoding, parent-run planning, and window decompression.
//!
//! This crate is shared across:
//! - `//src/storage/erofs` (filesystem parsing and synchronous reads),
//! - `//src/storage/lib/mapping` & `//src/storage/lib/block_server` (driver-side zmap resolution,
//!   parent run planning, and direct-mode decompression), and
//! - `//src/storage/lib/blob_pager_and_verifier` (`pkg-cache` post-Merkle-verification
//!   decompression).

pub use smallvec::SmallVec;
use static_assertions::assert_eq_size;
use std::ops::Range;
use std::sync::Arc;
use thiserror::Error;
use zerocopy::byteorder::little_endian::U16 as LEU16;
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes, KnownLayout, Unaligned};

pub mod wire;
pub use wire::{
    COMPRESSED_WINDOW_FLAG_ZERO_PADDING, CompressedWindowHeader, DecompressScratch,
    EXTENT_KIND_COMPRESSED_LZ4, EXTENT_KIND_PLAIN, EXTENT_KIND_SPARSE, EncodedWindowMetadata,
    RawParentRun, RawWindowExtent, decode_window_metadata, decompress_window,
    encode_window_metadata, prepare_window_metadata, serialized_metadata_len,
};

/// Inline capacity of [`ResolvedExtents`] and [`PlannedWindowExtents`].
///
/// 34 inline extents cover a full 128 KiB read-ahead window at 4 KiB EROFS blocks (32 blocks plus
/// up to 2 partial boundary extents) without heap allocation, spilling to the heap only for larger
/// or denser windows.
pub const INLINE_RESOLVED_EXTENTS: usize = 34;

/// Inline capacity of [`PlannedParentRuns`].
///
/// 8 inline runs (128 B on stack) cover typical coalesced parent reads without heap allocation.
pub const INLINE_PARENT_RUNS: usize = 8;

/// Stack-backed extent list returned by [`ErofsZmapSpec::resolve_window`].
pub type ResolvedExtents = SmallVec<[ResolvedExtent; INLINE_RESOLVED_EXTENTS]>;

/// Stack-backed parent run list produced by [`plan_parent_runs`].
pub type PlannedParentRuns = SmallVec<[RawParentRun; INLINE_PARENT_RUNS]>;

/// Stack-backed wire extent list produced by [`plan_parent_runs`].
pub type PlannedWindowExtents = SmallVec<[RawWindowExtent; INLINE_RESOLVED_EXTENTS]>;

/// Stack-backed sub-window list returned by [`ErofsZmapSpec::plan_compressed_windows`].
///
/// Non-split windows (the common case) emit a single [`PlannedSubWindow`] inline with zero heap
/// allocations.
pub type PlannedSubWindows = SmallVec<[PlannedSubWindow; 1]>;

/// The bit width of the low value field in compact cluster index entries (`clusterofs` / `delta0`).
/// This is fixed at 12 bits for all supported EROFS block sizes (`512..=4096`).
pub const COMPACT_ENTRY_LOBITS: u32 = 12;

/// Minimum supported EROFS block size in bytes (`1 << 9`).
pub const MIN_BLOCK_SIZE: u32 = 512;

/// Maximum supported EROFS block size in bytes (`1 << 12`).
pub const MAX_BLOCK_SIZE: u32 = 4096;

/// Size in bytes of the trailing metadata page placed in `delivery_vmo` for `ChildCompressedData`.
pub const METADATA_PAGE_SIZE: usize = 4096;

/// Maximum combined parent run bytes planned for a single compressed child sub-window (bounds the
/// `delivery_vmo` reservation and worker verification buffer).
pub const MAX_COMPRESSED_WINDOW_PARENT_BYTES: usize = 512 * 1024;

/// Upper bound on the uncompressed byte length of a single LZ4-compressed physical cluster.
///
/// LZ4's theoretical maximum expansion ratio is ~255:1, so a 4 KiB physical cluster can expand to
/// at most ~1.04 MiB. Capping at 2 MiB rejects corrupted zmaps that would otherwise trigger
/// unbounded forward scans or OOM allocations.
pub const MAX_COMPRESSED_EXTENT_LOGICAL_LEN: u32 = 2 * 1024 * 1024;

const ZMAP_PREFETCH_BUF_SIZE: usize = 2048;
const ZMAP_BACKWARD_MARGIN: u64 = 128;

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
    #[error("Extent start offset {extent_start_offset} >= block size {block_size}")]
    InvalidExtentStartOffset { extent_start_offset: u16, block_size: u32 },
    #[error("Compressed EROFS extents are not strictly monotonic")]
    NonMonotonicExtents,
    #[error("Compressed EROFS extent exceeds parent bounds or size limits")]
    ExtentOutOfBounds,
    #[error("Invalid compressed window wire format: {0}")]
    InvalidWireFormat(&'static str),
    #[error("Integer overflow during zmap calculation")]
    Overflow,
    #[error("Decompression failed: {0}")]
    DecompressionFailed(#[from] lz4::Error),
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

    /// Converts an EROFS image-relative physical block address into a parent-file byte offset.
    fn block_parent_offset(&self, block_addr: u32) -> Result<u64, ZmapError> {
        let image_byte_offset = u64::from(block_addr)
            .checked_mul(u64::from(self.block_size))
            .ok_or(ZmapError::Overflow)?;
        self.image_offset.checked_add(image_byte_offset).ok_or(ZmapError::Overflow)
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
                let mut data = [0u8; 32];
                let pack_size = pos.pack_size() as usize;
                reader.read(pack_abs_offset, &mut data[..pack_size]).map_err(ResolveError::Read)?;
                decode_compact_entry_from_bytes(pos.layout, &data[..pack_size], pos.entry_index)
                    .map_err(ResolveError::Zmap)
            }
        }
    }

    /// Resolves all EROFS extents covering `logical_window` in a single forward pass using a 2 KiB
    /// stack-buffered zmap reader, validating every parent byte range against `parent_len`.
    pub fn resolve_window<R: ZmapReader>(
        &self,
        reader: R,
        logical_window: Range<u64>,
        parent_len: u64,
    ) -> Result<ResolvedExtents, ResolveError<R::Error>> {
        self.validate(parent_len)?;
        let mut buffered = BufferedZmapReader::new(&reader, self)?;
        buffered.resolve_window(logical_window, parent_len)
    }

    /// Resolves the single unclipped EROFS extent containing `logical_offset`.
    ///
    /// Primarily intended for legacy single-extent lookups and unit tests; paging callers should
    /// use [`Self::plan_compressed_windows`] or [`Self::resolve_window`].
    pub fn extent_at<R: ZmapReader>(
        &self,
        reader: R,
        logical_offset: u64,
        parent_len: u64,
    ) -> Result<ResolvedExtent, ResolveError<R::Error>> {
        self.validate(parent_len)?;
        if logical_offset >= self.file_size {
            return Err(ZmapError::ExtentOutOfBounds.into());
        }
        let mut buffered = BufferedZmapReader::new(&reader, self)?;
        buffered.resolve_extent_at(logical_offset, parent_len)
    }

    /// Plans one or more page-aligned [`PlannedSubWindow`]s covering `logical_window`.
    ///
    /// Normally produces a single sub-window covering all of `logical_window`. If a multi-page
    /// window with many scattered deduplicated pclusters or small (`512 B`) blocks would exceed
    /// `config.max_parent_bytes` or `config.max_metadata_bytes` (typically [`METADATA_PAGE_SIZE`]),
    /// halves the sub-window down to `config.page_size`.
    ///
    /// `config.max_metadata_bytes` is a hard limit: if even a single `config.page_size` window
    /// exceeds it, returns [`ZmapError::InvalidWireFormat`]. `config.max_parent_bytes` is a soft
    /// budget for multi-page windows: a single `config.page_size` window that cannot be split
    /// further is still emitted even if alignment amplification causes its runs to exceed
    /// `config.max_parent_bytes`.
    pub fn plan_compressed_windows<R: ZmapReader>(
        &self,
        reader: R,
        logical_window: Range<u64>,
        config: &WindowPlanConfig,
    ) -> Result<PlannedSubWindows, ResolveError<R::Error>> {
        self.validate(config.parent_len)?;
        if config.page_size == 0 || !config.page_size.is_power_of_two() {
            return Err(ZmapError::InvalidSpec("page_size must be a power of two").into());
        }
        if config.parent_align == 0 {
            return Err(ZmapError::InvalidSpec("parent_align must be non-zero").into());
        }
        let page_shift = config.page_size.trailing_zeros();
        let page_mask = config.page_size - 1;
        if (logical_window.start & page_mask) != 0 || (logical_window.end & page_mask) != 0 {
            return Err(ZmapError::InvalidSpec("logical_window must be page-aligned").into());
        }
        if logical_window.is_empty() {
            return Ok(PlannedSubWindows::new());
        }

        let mut buffered = BufferedZmapReader::new(&reader, self)?;
        let mut sub_windows = PlannedSubWindows::new();
        let mut cur_start = logical_window.start;

        // Each outer iteration first attempts to plan the entire remaining `logical_window` in one
        // shot, so in the common case (no budget split) `plan_parent_runs` coalesces all parent
        // ranges across the whole window together and produces a single `PlannedSubWindow`.
        //
        // Multiple sub-windows are emitted only when the already-coalesced runs for the full
        // window still exceed `max_parent_bytes` or `max_metadata_bytes`. Because each resulting
        // `PlannedSubWindow` becomes an independent bounded delivery (with its own payload
        // reservation and metadata page), adjacent split sub-windows cannot be coalesced back
        // together even if they reference overlapping or deduplicated parent blocks.
        while cur_start < logical_window.end {
            let mut cur_len = logical_window.end - cur_start;
            loop {
                let sub_range = cur_start..cur_start + cur_len;
                let resolved = buffered.resolve_window(sub_range.clone(), config.parent_len)?;
                let (runs, extents, total_runs_bytes) = plan_parent_runs(
                    &resolved,
                    config.parent_len,
                    config.parent_align,
                    config.page_size,
                )?;

                if runs.is_empty() {
                    sub_windows.push(PlannedSubWindow {
                        logical_range: sub_range,
                        runs,
                        extents: PlannedWindowExtents::new(),
                        first_extent_logical_start: 0,
                        total_runs_bytes: 0,
                    });
                    break;
                }

                let meta_len = serialized_metadata_len(runs.len(), extents.len())
                    .ok_or(ZmapError::Overflow)?;
                let fits_meta = meta_len <= config.max_metadata_bytes
                    && runs.len() <= usize::from(u16::MAX)
                    && extents.len() <= usize::from(u16::MAX);
                let fits_parent = total_runs_bytes <= config.max_parent_bytes;

                // A single page's parent runs can exceed `max_parent_bytes` when small EROFS
                // blocks straddle large alignment boundaries; allow it through so the page can
                // still be serviced rather than deadlocking.
                if fits_meta && (fits_parent || cur_len <= config.page_size) {
                    sub_windows.push(PlannedSubWindow {
                        logical_range: sub_range,
                        runs,
                        extents,
                        first_extent_logical_start: resolved[0].logical_start,
                        total_runs_bytes,
                    });
                    break;
                }
                if cur_len <= config.page_size {
                    return Err(ZmapError::InvalidWireFormat(
                        "single page window exceeds metadata page capacity",
                    )
                    .into());
                }

                let half_pages = (cur_len >> page_shift) >> 1;
                cur_len = half_pages.max(1) << page_shift;
            }
            cur_start += cur_len;
        }

        Ok(sub_windows)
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

/// Precomputed section boundaries for a compact zmap table so per-lcluster lookups avoid repeated
/// alignment/offset recomputation in inner scan loops.
///
/// An EROFS compact zmap table consists of up to three contiguous sections:
/// 1. **Initial 4B preamble** (`0..initial_4b_count`): 0, 2, 4, or 6 lclusters packed into 8-byte
///    `Pack4B` packs (2 lclusters/pack) to align `table_offset` up to a 32-byte boundary.
/// 2. **Middle 2B section** (`initial_4b_count..middle_2b_end`): whole 32-byte `Pack2B` packs
///    (16 lclusters/pack) when `is_compact_2b` is true; empty otherwise.
/// 3. **Trailing 4B tail** (`middle_2b_end..total_lclusters`): 8-byte `Pack4B` packs (2
///    lclusters/pack) for any remaining lclusters after the 2B section (or after the preamble when
///    `!is_compact_2b`).
#[derive(Clone, Copy)]
struct CompactTableGeometry {
    base_offset: u64,
    initial_4b_count: u64,
    middle_2b_end: u64,
    base_2b_offset: u64,
    base_trailing_offset: u64,
}

impl CompactTableGeometry {
    /// Computes section offsets starting from `base_offset` (`table_offset` when relative to the
    /// EROFS image, or `zmap_offset` when absolute in the parent file), using `table_offset % 32`
    /// to determine the initial 4B alignment preamble.
    fn new(
        table_offset: u64,
        base_offset: u64,
        is_compact_2b: bool,
        total_lclusters: u64,
    ) -> Result<Self, ZmapError> {
        if table_offset % 8 != 0 {
            return Err(ZmapError::InvalidSpec("zmap table offset must be 8-byte aligned"));
        }
        // Number of 4B entries (0, 2, 4, or 6) needed to align `table_offset` to a 32-byte
        // boundary before any 32-byte 2B packs begin.
        let initial_4b_count = ((32 - (table_offset % 32)) / 4) & 7;
        // 2B packs always cover full groups of 16 lclusters (32 bytes each); mask with `!15` to
        // round the remaining lcluster count down to a multiple of 16.
        let middle_2b_count = if is_compact_2b && initial_4b_count < total_lclusters {
            (total_lclusters - initial_4b_count) & !15
        } else {
            0
        };
        let middle_2b_end = initial_4b_count + middle_2b_count;
        let base_2b_offset = if total_lclusters > initial_4b_count {
            base_offset.checked_add(initial_4b_count * 4).ok_or(ZmapError::Overflow)?
        } else {
            0
        };
        let base_trailing_offset = if total_lclusters > middle_2b_end {
            base_2b_offset
                .checked_add(middle_2b_count.checked_mul(2).ok_or(ZmapError::Overflow)?)
                .ok_or(ZmapError::Overflow)?
        } else {
            0
        };
        Ok(Self {
            base_offset,
            initial_4b_count,
            middle_2b_end,
            base_2b_offset,
            base_trailing_offset,
        })
    }

    /// Maps `cluster_index` to its containing compact pack offset, pack layout, and entry index
    /// within that pack.
    #[inline]
    fn entry_pos(&self, cluster_index: u64) -> Result<CompactEntry, ZmapError> {
        let (pack_pos, layout, entry_index) = if cluster_index < self.initial_4b_count {
            // Initial 4B alignment preamble: 2 lclusters per 8-byte `Pack4B` pack.
            let pack_idx = cluster_index >> 1;
            let offset = self
                .base_offset
                .checked_add(pack_idx.checked_mul(8).ok_or(ZmapError::Overflow)?)
                .ok_or(ZmapError::Overflow)?;
            (offset, CompactPackLayout::Pack4B, (cluster_index & 1) as usize)
        } else if cluster_index < self.middle_2b_end {
            // Middle 2B section: 16 lclusters per 32-byte `Pack2B` pack.
            let rel_lcn = cluster_index - self.initial_4b_count;
            let pack_idx = rel_lcn >> 4;
            let offset = self
                .base_2b_offset
                .checked_add(pack_idx.checked_mul(32).ok_or(ZmapError::Overflow)?)
                .ok_or(ZmapError::Overflow)?;
            (offset, CompactPackLayout::Pack2B, (rel_lcn & 15) as usize)
        } else {
            // Trailing 4B tail (remaining < 16 lclusters after the 2B section, or all remaining
            // lclusters when `!is_compact_2b`): 2 lclusters per 8-byte `Pack4B` pack.
            let rel_lcn = cluster_index - self.middle_2b_end;
            let pack_idx = rel_lcn >> 1;
            let offset = self
                .base_trailing_offset
                .checked_add(pack_idx.checked_mul(8).ok_or(ZmapError::Overflow)?)
                .ok_or(ZmapError::Overflow)?;
            (offset, CompactPackLayout::Pack4B, (rel_lcn & 1) as usize)
        };
        pack_pos.checked_add(layout.pack_size()).ok_or(ZmapError::Overflow)?;
        Ok(CompactEntry { pack_offset_bytes: pack_pos, layout, entry_index })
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
    CompactTableGeometry::new(table_offset, table_offset, is_compact_2b, total_lclusters)?
        .entry_pos(cluster_index)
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
        compact_pack_base_pblk(self.layout, &self.data[..self.layout.pack_size() as usize])
    }

    pub fn entry(&self, entry_index: usize) -> Result<CompactPackEntry, ZmapError> {
        compact_pack_entry(self.layout, &self.data[..self.layout.pack_size() as usize], entry_index)
    }
}

#[inline]
fn compact_pack_base_pblk(layout: CompactPackLayout, data: &[u8]) -> Result<u32, ZmapError> {
    let size = layout.pack_size() as usize;
    let bytes: [u8; 4] = data
        .get(size - 4..size)
        .ok_or(ZmapError::CompactPackOutOfBounds { byte_offset: size - 4, pack_size: data.len() })?
        .try_into()
        .map_err(|_| ZmapError::CompactPackOutOfBounds {
            byte_offset: size - 4,
            pack_size: data.len(),
        })?;
    Ok(u32::from_le_bytes(bytes))
}

#[inline]
fn compact_pack_entry(
    layout: CompactPackLayout,
    data: &[u8],
    entry_index: usize,
) -> Result<CompactPackEntry, ZmapError> {
    let pack_size = layout.pack_size() as usize;
    if entry_index >= layout.entry_count() {
        return Err(ZmapError::CompactPackOutOfBounds { byte_offset: pack_size, pack_size });
    }
    let bit_offset = layout.encode_bits() * entry_index;
    let byte_offset = bit_offset >> 3;
    let bit_shift = bit_offset & 7;
    let bytes: [u8; 4] = data
        .get(byte_offset..byte_offset + 4)
        .ok_or(ZmapError::CompactPackOutOfBounds { byte_offset, pack_size: data.len() })?
        .try_into()
        .map_err(|_| ZmapError::CompactPackOutOfBounds { byte_offset, pack_size: data.len() })?;
    let v = u32::from_le_bytes(bytes) >> bit_shift;
    let mask = (1u32 << COMPACT_ENTRY_LOBITS) - 1;
    let entry_data = (v & mask) as u16;
    let type_raw = ((v >> COMPACT_ENTRY_LOBITS) & 3) as u16;
    let cluster_type = LClusterType::try_from(type_raw)?;
    Ok(CompactPackEntry { data: entry_data, cluster_type })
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

/// Resolves the physical `block_addr` and [`LClusterHead`] for a non-`NonHead` entry in a compact
/// pack slice (`pack_bytes.len() == layout.pack_size()`).
fn decode_compact_head_from_bytes(
    layout: CompactPackLayout,
    pack_bytes: &[u8],
    entry_index: usize,
    entry: CompactPackEntry,
) -> Result<LClusterHead, ZmapError> {
    let base_pblk = compact_pack_base_pblk(layout, pack_bytes)?;

    let mut entry_i = entry_index;
    let mut nblk = 1u32;

    while entry_i > 0 {
        entry_i -= 1;
        let prev_entry = compact_pack_entry(layout, pack_bytes, entry_i)?;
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
    Ok(LClusterHead { cluster_type: entry.cluster_type(), block_addr, extent_start_offset })
}

/// Decodes an [`LClusterEntry`] directly from a compact pack byte slice without copying the pack.
fn decode_compact_entry_from_bytes(
    layout: CompactPackLayout,
    pack_bytes: &[u8],
    entry_index: usize,
) -> Result<LClusterEntry, ZmapError> {
    let entry = compact_pack_entry(layout, pack_bytes, entry_index)?;

    if entry.cluster_type() == LClusterType::NonHead {
        let delta0 = if entry_index + 1 != layout.entry_count() {
            entry.delta0()
        } else {
            if entry_index == 0 {
                return Err(ZmapError::CorruptedCompactClusterPack(
                    "missing preceding entry for delta0 inference",
                ));
            }
            let prev_entry = compact_pack_entry(layout, pack_bytes, entry_index - 1)?;
            if prev_entry.cluster_type() != LClusterType::NonHead {
                1
            } else {
                prev_entry.delta0().checked_add(1).ok_or(ZmapError::Overflow)?
            }
        };

        Ok(LClusterEntry::NonHead { delta0 })
    } else {
        Ok(LClusterEntry::Head(decode_compact_head_from_bytes(
            layout,
            pack_bytes,
            entry_index,
            entry,
        )?))
    }
}

/// A validated head lcluster together with its logical cluster number (`lcn`) and unclipped
/// logical start byte offset in the file.
#[derive(Clone, Copy)]
struct HeadCluster {
    lcn: u64,
    entry: LClusterHead,
    logical_start: u64,
}

impl HeadCluster {
    /// Validates `entry.extent_start_offset < block_size` and computes its unclipped byte offset.
    fn new(lcn: u64, entry: LClusterHead, block_size: u32) -> Result<Self, ZmapError> {
        if u32::from(entry.extent_start_offset) >= block_size {
            return Err(ZmapError::InvalidExtentStartOffset {
                extent_start_offset: entry.extent_start_offset,
                block_size,
            });
        }
        let logical_start =
            entry.logical_start(lcn, u64::from(block_size)).ok_or(ZmapError::Overflow)?;
        Ok(Self { lcn, entry, logical_start })
    }

    /// Physical block address `0` denotes a sparse (zero-filled) extent regardless of cluster type.
    fn is_sparse(self) -> bool {
        self.entry.block_addr == 0
    }

    /// Returns `true` when this head backs an LZ4-compressed physical cluster.
    fn is_compressed(self) -> bool {
        self.entry.block_addr != 0 && !self.entry.is_plain()
    }
}

/// Controls how forward lcluster scanning and `Plain`/`Sparse` extent clipping behave.
#[derive(Clone, Copy)]
enum ExtentScope {
    /// Single-offset lookup ([`ErofsZmapSpec::extent_at`]): return the full unclipped extent and
    /// verify that it covers `offset` (i.e. `logical_end > offset`).
    UnclippedCovering(u64),
    /// Window lookup ([`ErofsZmapSpec::resolve_window`]): verify that the extent reaches past
    /// `start`, stop scanning `Plain`/`Sparse` extents once past `end`, and clip `Plain`/`Sparse`
    /// extents to `start..end`. Invariant: `start < end <= spec.file_size`.
    ClippedWindow { start: u64, end: u64 },
}

impl ExtentScope {
    /// Minimum logical byte offset that the resolved extent must reach past (`logical_end > min`).
    fn min_covered_offset(self) -> u64 {
        match self {
            Self::UnclippedCovering(offset) => offset,
            Self::ClippedWindow { start, .. } => start,
        }
    }
}

/// Maximum number of `NonHead` `delta0` hops allowed when walking backward to an owning `Head`
/// cluster. With `mkfs.erofs` capping `delta0` at `2047` (`Z_EROFS_LI_D0_CBLKCNT - 1`), 4096 hops
/// covers plain/sparse extents up to roughly 32 GiB at 4 KiB blocks (4 GiB at 512 B blocks) while
/// bounding work on corrupt zmaps.
const MAX_DELTA0_HOPS: usize = 4096;

/// Stack-buffered [`ZmapReader`] that prefetches up to 2 KiB of the inode's zmap table per read,
/// avoiding per-lcluster syscalls (`zx_vmo_read`) during extent resolution.
struct BufferedZmapReader<'a, R: ZmapReader + ?Sized> {
    reader: &'a R,
    spec: &'a ErofsZmapSpec,
    /// Parent-file byte range of the inode's zmap table (`zmap_offset .. zmap_offset + zmap_length`).
    zmap_range: Range<u64>,
    /// Precomputed `spec.total_lclusters()` to avoid repeated division in inner scan loops.
    total_lclusters: u64,
    /// `log2(spec.block_size)` (`9..=12`) so cluster index math uses bit shifts instead of `u64`
    /// division.
    block_shift: u32,
    /// Precomputed compact-table layout geometry for `Compact4B`/`Compact2B` specs (`None` for
    /// `Full`).
    compact_geometry: Option<CompactTableGeometry>,
    /// Stack-allocated prefetch buffer holding the bytes for `buf_range`.
    buf: [u8; ZMAP_PREFETCH_BUF_SIZE],
    /// Parent-file byte range currently cached at the front of `buf` (`0..0` before first refill).
    buf_range: Range<u64>,
}

impl<'a, R: ZmapReader + ?Sized> BufferedZmapReader<'a, R> {
    /// Creates a buffered reader for `spec`. Callers must validate `spec` via
    /// [`ErofsZmapSpec::validate`] first.
    fn new(reader: &'a R, spec: &'a ErofsZmapSpec) -> Result<Self, ZmapError> {
        debug_assert!(is_valid_block_size(spec.block_size));
        let zmap_end =
            spec.zmap_offset.checked_add(u64::from(spec.zmap_length)).ok_or(ZmapError::Overflow)?;
        let total_lclusters = spec.total_lclusters();
        let compact_geometry = match spec.layout {
            ZmapLayout::Full => None,
            ZmapLayout::Compact4B | ZmapLayout::Compact2B => Some(CompactTableGeometry::new(
                spec.table_offset_in_image()?,
                spec.zmap_offset,
                spec.layout == ZmapLayout::Compact2B,
                total_lclusters,
            )?),
        };
        Ok(Self {
            reader,
            spec,
            zmap_range: spec.zmap_offset..zmap_end,
            total_lclusters,
            block_shift: spec.block_size.trailing_zeros(),
            compact_geometry,
            buf: [0u8; ZMAP_PREFETCH_BUF_SIZE],
            buf_range: 0..0,
        })
    }

    /// Borrows `len` zmap bytes at parent-file `offset` directly from `self.buf`, refilling the
    /// stack buffer on miss (`len` must be `<= ZMAP_PREFETCH_BUF_SIZE`).
    #[inline]
    fn read_slice_ref(&mut self, offset: u64, len: usize) -> Result<&[u8], ResolveError<R::Error>> {
        debug_assert!(len <= ZMAP_PREFETCH_BUF_SIZE);
        let end = offset.checked_add(len as u64).ok_or(ZmapError::Overflow)?;
        if offset < self.zmap_range.start || end > self.zmap_range.end {
            return Err(ZmapError::ExtentOutOfBounds.into());
        }
        if self.buf_range.is_empty() || offset < self.buf_range.start || end > self.buf_range.end {
            self.refill(offset, len)?;
        }
        let rel = (offset - self.buf_range.start) as usize;
        Ok(&self.buf[rel..rel + len])
    }

    /// Refills `self.buf` to cover `offset .. offset + len` (`len <= ZMAP_PREFETCH_BUF_SIZE`).
    ///
    /// Small zmaps (<= 2 KiB) are prefetched in full on the first read. Larger zmaps keep up to
    /// `ZMAP_BACKWARD_MARGIN` bytes behind `offset` so backward `NonHead::delta0` jumps and
    /// 1-lcluster step-backs typically hit the cache without a second read.
    fn refill(&mut self, offset: u64, len: usize) -> Result<(), ResolveError<R::Error>> {
        let total_zmap = self.zmap_range.end - self.zmap_range.start;
        let fetch_start = if total_zmap <= ZMAP_PREFETCH_BUF_SIZE as u64 {
            self.zmap_range.start
        } else {
            // Clamp the backward margin so `offset + len` is guaranteed to fit inside `self.buf`.
            let margin = ZMAP_BACKWARD_MARGIN.min((ZMAP_PREFETCH_BUF_SIZE - len) as u64);
            offset.saturating_sub(margin).max(self.zmap_range.start)
        };
        let fetch_len = (self.zmap_range.end - fetch_start).min(ZMAP_PREFETCH_BUF_SIZE as u64);
        self.reader
            .read(fetch_start, &mut self.buf[..fetch_len as usize])
            .map_err(ResolveError::Read)?;
        self.buf_range = fetch_start..fetch_start + fetch_len;
        Ok(())
    }

    /// Reads and decodes a `ZmapLayout::Full` entry at `cluster_index` from the stack buffer.
    #[inline]
    fn read_full_lcluster_entry(
        &mut self,
        cluster_index: u64,
    ) -> Result<LClusterEntry, ResolveError<R::Error>> {
        let entry_offset = self
            .spec
            .zmap_offset
            .checked_add(cluster_index.checked_mul(8).ok_or(ZmapError::Overflow)?)
            .ok_or(ZmapError::Overflow)?;
        let raw_bytes = self.read_slice_ref(entry_offset, 8)?;
        let raw =
            LClusterIndex::ref_from_bytes(raw_bytes).map_err(|_| ZmapError::ExtentOutOfBounds)?;
        LClusterEntry::parse_full_entry(raw).map_err(ResolveError::Zmap)
    }

    /// Reads and decodes the [`LClusterEntry`] at `cluster_index` directly from the stack buffer.
    fn read_lcluster_entry(
        &mut self,
        cluster_index: u64,
    ) -> Result<LClusterEntry, ResolveError<R::Error>> {
        if cluster_index >= self.total_lclusters {
            return Err(ZmapError::LClusterOutOfBounds {
                cluster_index,
                total_lclusters: self.total_lclusters,
            }
            .into());
        }
        match self.compact_geometry {
            None => self.read_full_lcluster_entry(cluster_index),
            Some(geometry) => {
                let pos = geometry.entry_pos(cluster_index)?;
                let pack_bytes =
                    self.read_slice_ref(pos.pack_offset_bytes, pos.pack_size() as usize)?;
                decode_compact_entry_from_bytes(pos.layout, pack_bytes, pos.entry_index)
                    .map_err(ResolveError::Zmap)
            }
        }
    }

    /// Resolves the [`HeadCluster`] that owns `cluster_index`.
    ///
    /// Follows `NonHead` `delta0` links backward until reaching the owning `Head` entry: long
    /// `Plain` or `Sparse` extents spanning `>= 2048` lclusters chain multiple `delta0` hops
    /// because `mkfs.erofs` caps `delta0` at `2047` and compact entries are 12-bit. Rejects
    /// `delta0 == 0`, out-of-bounds jumps, and chains exceeding [`MAX_DELTA0_HOPS`]; since every
    /// valid hop strictly decreases `lcn`, the walk cannot cycle.
    fn resolve_head_lcluster(
        &mut self,
        cluster_index: u64,
    ) -> Result<HeadCluster, ResolveError<R::Error>> {
        let mut lcn = cluster_index;
        for hop in 0..=MAX_DELTA0_HOPS {
            match self.read_lcluster_entry(lcn)? {
                LClusterEntry::Head(head) => {
                    return HeadCluster::new(lcn, head, self.spec.block_size)
                        .map_err(ResolveError::Zmap);
                }
                LClusterEntry::NonHead { delta0 } => {
                    if hop == MAX_DELTA0_HOPS {
                        return Err(ZmapError::ExpectedHeadLCluster(lcn).into());
                    }
                    if delta0 == 0 {
                        return Err(
                            ZmapError::InvalidLClusterDelta { cluster_index: lcn, delta0 }.into()
                        );
                    }
                    lcn = lcn
                        .checked_sub(u64::from(delta0))
                        .ok_or(ZmapError::InvalidLClusterDelta { cluster_index: lcn, delta0 })?;
                }
            }
        }
        unreachable!()
    }

    /// Finds the [`HeadCluster`] whose extent contains `logical_offset`.
    ///
    /// An extent may begin partway through its head lcluster (`extent_start_offset > 0`), so
    /// offsets before `head.logical_start` within that lcluster belong to the preceding extent
    /// and require stepping back one lcluster (`head.lcn - 1`).
    fn find_head_cluster(
        &mut self,
        logical_offset: u64,
    ) -> Result<HeadCluster, ResolveError<R::Error>> {
        let cluster_index = logical_offset >> self.block_shift;
        let head = self.resolve_head_lcluster(cluster_index)?;
        if logical_offset >= head.logical_start {
            return Ok(head);
        }

        let prev_lcn = head.lcn.checked_sub(1).ok_or(ZmapError::InvalidClusterOffset {
            offset: logical_offset,
            cluster_start: head.logical_start,
        })?;
        let prev_head = self.resolve_head_lcluster(prev_lcn)?;
        if logical_offset < prev_head.logical_start {
            return Err(ZmapError::InvalidClusterOffset {
                offset: logical_offset,
                cluster_start: prev_head.logical_start,
            }
            .into());
        }
        Ok(prev_head)
    }

    /// Returns the exclusive lcluster index at which forward scanning for the next head can stop.
    ///
    /// - For `CompressedLz4` extents, we must find the true unclipped `logical_end` so the LZ4
    ///   decoder knows the exact uncompressed size, bounded by `MAX_COMPRESSED_EXTENT_LOGICAL_LEN`.
    /// - For `Plain` and `Sparse` extents in a clipped window query, anything past `window.end`
    ///   would be clipped away anyway, so we stop at the last lcluster overlapping `window.end` to
    ///   avoid scanning across multi-megabyte plain/sparse runs.
    /// - For unclipped `Plain` and `Sparse` lookups (`extent_at`), scan up to `total_lclusters`.
    fn scan_limit_lcn(&self, head: HeadCluster, scope: ExtentScope) -> u64 {
        if head.is_compressed() {
            let block_mask = u64::from(self.spec.block_size - 1);
            let max_end =
                head.logical_start.saturating_add(u64::from(MAX_COMPRESSED_EXTENT_LOGICAL_LEN));
            let ceil_lcn = (max_end >> self.block_shift) + u64::from((max_end & block_mask) != 0);
            self.total_lclusters.min(ceil_lcn.saturating_add(1))
        } else if let ExtentScope::ClippedWindow { end, .. } = scope {
            let last_overlapping_lcn = (end - 1) >> self.block_shift;
            self.total_lclusters.min(last_overlapping_lcn + 1)
        } else {
            self.total_lclusters
        }
    }

    /// Scans `(head.lcn + 1) .. scan_limit_lcn` for the next [`HeadCluster`], verifying that its
    /// logical start strictly advances past `head.logical_start` and stays within `file_size`.
    ///
    /// Note: `logical_start == self.spec.file_size` is valid: `mkfs.erofs` legitimately emits a
    /// trailing EOF sentinel `Head` in the final lcluster (`extent_start_offset == file_size %
    /// block_size`) to mark the exact end of the preceding extent on non-block-aligned files.
    fn find_next_head(
        &mut self,
        head: HeadCluster,
        scan_limit_lcn: u64,
    ) -> Result<Option<HeadCluster>, ResolveError<R::Error>> {
        for next_lcn in (head.lcn + 1)..scan_limit_lcn {
            if let LClusterEntry::Head(next_entry) = self.read_lcluster_entry(next_lcn)? {
                let next_head = HeadCluster::new(next_lcn, next_entry, self.spec.block_size)?;
                if next_head.logical_start <= head.logical_start
                    || next_head.logical_start > self.spec.file_size
                {
                    return Err(ZmapError::NonMonotonicExtents.into());
                }
                return Ok(Some(next_head));
            }
        }
        Ok(None)
    }

    /// Validates and constructs the [`ResolvedExtent`] for `head` ending at `logical_end`.
    fn build_resolved_extent(
        &self,
        head: HeadCluster,
        logical_end: u64,
        scope: ExtentScope,
        parent_len: u64,
    ) -> Result<ResolvedExtent, ZmapError> {
        if head.is_compressed() {
            let logical_len_u64 = logical_end
                .checked_sub(head.logical_start)
                .ok_or(ZmapError::NonMonotonicExtents)?;
            let logical_len =
                u32::try_from(logical_len_u64).map_err(|_| ZmapError::ExtentOutOfBounds)?;
            if logical_len == 0 || logical_len > MAX_COMPRESSED_EXTENT_LOGICAL_LEN {
                return Err(ZmapError::ExtentOutOfBounds);
            }
            let parent_offset = self.spec.block_parent_offset(head.entry.block_addr)?;
            let parent_end = parent_offset
                .checked_add(u64::from(self.spec.block_size))
                .ok_or(ZmapError::Overflow)?;
            if parent_end > parent_len {
                return Err(ZmapError::ExtentOutOfBounds);
            }
            return Ok(ResolvedExtent {
                logical_start: head.logical_start,
                logical_len,
                kind: ResolvedExtentKind::CompressedLz4 {
                    parent_offset,
                    stored_len: self.spec.block_size,
                },
            });
        }

        // Clip Plain and Sparse extents to the requested window when resolving a window; keep
        // them unclipped for single-offset lookups (`extent_at`).
        let (emit_start, emit_end) = match scope {
            ExtentScope::ClippedWindow { start, end } => {
                (head.logical_start.max(start), logical_end.min(end))
            }
            ExtentScope::UnclippedCovering(_) => (head.logical_start, logical_end),
        };
        if emit_end <= emit_start {
            return Err(ZmapError::NonMonotonicExtents);
        }
        let emit_len_u64 = emit_end - emit_start;
        let emit_len = u32::try_from(emit_len_u64).map_err(|_| ZmapError::ExtentOutOfBounds)?;

        let kind = if head.is_sparse() {
            ResolvedExtentKind::Sparse
        } else {
            let base_parent_offset = self.spec.block_parent_offset(head.entry.block_addr)?;
            let parent_offset = base_parent_offset
                .checked_add(emit_start - head.logical_start)
                .ok_or(ZmapError::Overflow)?;
            let parent_end = parent_offset.checked_add(emit_len_u64).ok_or(ZmapError::Overflow)?;
            if parent_end > parent_len {
                return Err(ZmapError::ExtentOutOfBounds);
            }
            ResolvedExtentKind::Plain { parent_offset }
        };

        Ok(ResolvedExtent { logical_start: emit_start, logical_len: emit_len, kind })
    }

    /// Resolves the extent starting at `head` under `scope`, returning both the resolved extent
    /// and the next [`HeadCluster`] encountered during the forward scan (if any).
    fn resolve_extent_from_head(
        &mut self,
        head: HeadCluster,
        scope: ExtentScope,
        parent_len: u64,
    ) -> Result<(ResolvedExtent, Option<HeadCluster>), ResolveError<R::Error>> {
        let scan_limit_lcn = self.scan_limit_lcn(head, scope);
        let next_head = self.find_next_head(head, scan_limit_lcn)?;

        // If a compressed scan hit its lcluster budget before EOF without finding the next head,
        // this compressed extent exceeds `MAX_COMPRESSED_EXTENT_LOGICAL_LEN`.
        if head.is_compressed() && next_head.is_none() && scan_limit_lcn < self.total_lclusters {
            return Err(ZmapError::ExtentOutOfBounds.into());
        }

        let logical_end = next_head.map_or(self.spec.file_size, |next| next.logical_start);
        // Reject a corrupt backward `delta0` whose resolved head extent ends before the requested
        // offset/window (which would otherwise leave a logical gap before subsequent extents).
        if logical_end <= scope.min_covered_offset() {
            return Err(ZmapError::NonMonotonicExtents.into());
        }

        let extent = self.build_resolved_extent(head, logical_end, scope, parent_len)?;
        Ok((extent, next_head))
    }

    /// Resolves the single unclipped extent covering `logical_offset` without heap allocation.
    fn resolve_extent_at(
        &mut self,
        logical_offset: u64,
        parent_len: u64,
    ) -> Result<ResolvedExtent, ResolveError<R::Error>> {
        let head = self.find_head_cluster(logical_offset)?;
        let (extent, _next_head) = self.resolve_extent_from_head(
            head,
            ExtentScope::UnclippedCovering(logical_offset),
            parent_len,
        )?;
        Ok(extent)
    }

    /// Resolves all extents overlapping `logical_window` in a single forward pass.
    fn resolve_window(
        &mut self,
        logical_window: Range<u64>,
        parent_len: u64,
    ) -> Result<ResolvedExtents, ResolveError<R::Error>> {
        let clamped_end = logical_window.end.min(self.spec.file_size);
        if logical_window.start >= clamped_end {
            return Ok(ResolvedExtents::new());
        }

        let scope = ExtentScope::ClippedWindow { start: logical_window.start, end: clamped_end };
        let mut head = self.find_head_cluster(logical_window.start)?;
        let mut extents = ResolvedExtents::new();
        loop {
            let (extent, next_head) = self.resolve_extent_from_head(head, scope, parent_len)?;
            extents.push(extent);
            match next_head {
                Some(next) if next.logical_start < clamped_end => head = next,
                _ => break,
            }
        }
        Ok(extents)
    }
}

/// Physical backing for a resolved compressed-inode extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedExtentKind {
    Sparse,
    Plain { parent_offset: u64 },
    CompressedLz4 { parent_offset: u64, stored_len: u32 },
}

/// A resolved logical extent of a compressed EROFS file.
///
/// [`ErofsZmapSpec::resolve_window`] clips `Plain` and `Sparse` extents to the requested window,
/// whereas [`ErofsZmapSpec::extent_at`] returns the full unclipped extent. `CompressedLz4` extents
/// always retain their full unclipped logical range `[logical_start .. logical_start + logical_len)`
/// so the LZ4 decoder receives the exact uncompressed cluster size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedExtent {
    pub logical_start: u64,
    pub logical_len: u32,
    pub kind: ResolvedExtentKind,
}

/// Alignment, bounds, and budget parameters for [`ErofsZmapSpec::plan_compressed_windows`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPlanConfig {
    pub parent_len: u64,
    pub parent_align: u64,
    pub page_size: u64,
    pub max_parent_bytes: usize,
    pub max_metadata_bytes: usize,
}

/// Planned parent runs and wire extents for one page-aligned compressed child sub-window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSubWindow {
    /// Page-aligned logical range in the child VMO covered by this sub-window.
    pub logical_range: Range<u64>,
    /// Coalesced `parent_align`-aligned parent runs to read. Empty iff the entire sub-window is
    /// sparse (or past `file_size`), in which case the caller can supply zeroes without block I/O.
    pub runs: PlannedParentRuns,
    /// Wire extent descriptors referencing offsets within the concatenated `runs` buffer.
    pub extents: PlannedWindowExtents,
    /// Logical byte offset of the start of `extents[0]` (`0` when `runs` is empty).
    pub first_extent_logical_start: u64,
    /// Sum of `run.length()` across `runs`.
    pub total_runs_bytes: usize,
}

impl PlannedSubWindow {
    /// Returns the [`CompressedWindowHeader`] for this sub-window.
    pub fn header(&self, zero_padding: bool) -> Result<CompressedWindowHeader, ZmapError> {
        let run_count = u16::try_from(self.runs.len())
            .map_err(|_| ZmapError::InvalidWireFormat("too many runs"))?;
        let extent_count = u16::try_from(self.extents.len())
            .map_err(|_| ZmapError::InvalidWireFormat("too many extents"))?;
        Ok(CompressedWindowHeader::new(
            run_count,
            extent_count,
            zero_padding,
            self.first_extent_logical_start,
        ))
    }

    /// Returns `true` if this sub-window requires no parent reads (all sparse or past EOF).
    pub fn is_sparse(&self) -> bool {
        self.runs.is_empty()
    }
}

/// Compact O(n log n) heapsort by `Range::start` used when out-of-order parent intervals need
/// sorting, avoiding `core::slice::sort::unstable`'s ~3.5 KiB monomorphization across every
/// bootfs block driver.
fn sort_intervals_by_start(intervals: &mut [Range<u64>]) {
    let n = intervals.len();
    if n <= 1 {
        return;
    }
    fn sift_down(s: &mut [Range<u64>], mut root: usize, end: usize) {
        loop {
            let left = 2 * root + 1;
            if left >= end {
                break;
            }
            let mut max = root;
            if s[left].start > s[max].start {
                max = left;
            }
            let right = left + 1;
            if right < end && s[right].start > s[max].start {
                max = right;
            }
            if max == root {
                break;
            }
            s.swap(root, max);
            root = max;
        }
    }
    for start in (0..n / 2).rev() {
        sift_down(intervals, start, n);
    }
    for end in (1..n).rev() {
        intervals.swap(0, end);
        sift_down(intervals, 0, end);
    }
}

/// Coalesces the parent byte ranges referenced by `extents` into sorted, disjoint,
/// `parent_align`-aligned [`RawParentRun`]s (clamped to `page_size`-aligned `parent_len`) and maps
/// each extent to its exact byte `data_offset` within the concatenated runs buffer.
///
/// Uses stack-backed [`SmallVec`] buffers for intermediate intervals, merged runs, and output
/// descriptors so typical page-fault windows incur zero heap allocations.
#[inline(never)]
pub fn plan_parent_runs(
    extents: &[ResolvedExtent],
    parent_len: u64,
    parent_align: u64,
    page_size: u64,
) -> Result<(PlannedParentRuns, PlannedWindowExtents, usize), ZmapError> {
    if parent_align == 0 || page_size == 0 || !page_size.is_power_of_two() {
        return Err(ZmapError::InvalidSpec("invalid alignment or page size"));
    }
    let page_aligned_parent_len =
        parent_len.checked_next_multiple_of(page_size).ok_or(ZmapError::Overflow)?;
    let align_pow2 = parent_align.is_power_of_two();
    let align_mask = parent_align - 1;

    let mut intervals: SmallVec<[Range<u64>; INLINE_RESOLVED_EXTENTS]> = SmallVec::new();
    let mut is_sorted = true;
    for ext in extents {
        if ext.logical_len == 0 {
            return Err(ZmapError::InvalidSpec("extent logical_len must be non-zero"));
        }
        let (parent_start, parent_extent_len) = match ext.kind {
            ResolvedExtentKind::Sparse => continue,
            ResolvedExtentKind::Plain { parent_offset } => {
                (parent_offset, u64::from(ext.logical_len))
            }
            ResolvedExtentKind::CompressedLz4 { parent_offset, stored_len } => {
                if stored_len == 0 {
                    return Err(ZmapError::InvalidSpec(
                        "compressed extent stored_len must be non-zero",
                    ));
                }
                (parent_offset, u64::from(stored_len))
            }
        };
        let parent_end = parent_start.checked_add(parent_extent_len).ok_or(ZmapError::Overflow)?;
        if parent_end > parent_len {
            return Err(ZmapError::ExtentOutOfBounds);
        }
        let (aligned_start, aligned_end_unclamped) = if align_pow2 {
            (
                parent_start & !align_mask,
                parent_end.checked_add(align_mask).ok_or(ZmapError::Overflow)? & !align_mask,
            )
        } else {
            (
                (parent_start / parent_align) * parent_align,
                parent_end.checked_next_multiple_of(parent_align).ok_or(ZmapError::Overflow)?,
            )
        };
        let aligned_end = aligned_end_unclamped.min(page_aligned_parent_len);
        if let Some(prev) = intervals.last()
            && aligned_start < prev.start
        {
            is_sorted = false;
        }
        intervals.push(aligned_start..aligned_end);
    }

    if intervals.is_empty() {
        return Ok((PlannedParentRuns::new(), PlannedWindowExtents::new(), 0));
    }

    if !is_sorted {
        sort_intervals_by_start(&mut intervals);
    }

    // Coalesce overlapping or adjacent parent intervals in-place to avoid a second buffer.
    let mut merged_len = 0usize;
    for i in 0..intervals.len() {
        let interval = intervals[i].clone();
        if merged_len > 0 && interval.start <= intervals[merged_len - 1].end {
            if interval.end > intervals[merged_len - 1].end {
                intervals[merged_len - 1].end = interval.end;
            }
        } else {
            intervals[merged_len] = interval;
            merged_len += 1;
        }
    }
    intervals.truncate(merged_len);

    let mut runs = PlannedParentRuns::new();
    let mut run_buf_offsets: SmallVec<[usize; INLINE_PARENT_RUNS]> = SmallVec::new();
    let mut total_runs_bytes = 0usize;
    for run in &intervals {
        let len_u64 = run.end.checked_sub(run.start).ok_or(ZmapError::Overflow)?;
        let len_u32 = u32::try_from(len_u64).map_err(|_| ZmapError::Overflow)?;
        run_buf_offsets.push(total_runs_bytes);
        total_runs_bytes =
            total_runs_bytes.checked_add(len_u32 as usize).ok_or(ZmapError::Overflow)?;
        runs.push(RawParentRun::new(run.start, len_u32));
    }

    let mut wire_extents = PlannedWindowExtents::new();
    for ext in extents {
        match ext.kind {
            ResolvedExtentKind::Sparse => {
                wire_extents.push(RawWindowExtent::sparse(ext.logical_len));
            }
            ResolvedExtentKind::Plain { parent_offset } => {
                let data_offset = locate_in_runs(
                    &runs,
                    &run_buf_offsets,
                    parent_offset,
                    u64::from(ext.logical_len),
                )?;
                wire_extents.push(RawWindowExtent::plain(ext.logical_len, data_offset));
            }
            ResolvedExtentKind::CompressedLz4 { parent_offset, stored_len } => {
                let data_offset =
                    locate_in_runs(&runs, &run_buf_offsets, parent_offset, u64::from(stored_len))?;
                wire_extents.push(RawWindowExtent::compressed_lz4(
                    ext.logical_len,
                    data_offset,
                    stored_len,
                ));
            }
        }
    }

    Ok((runs, wire_extents, total_runs_bytes))
}

/// Translates a parent-file byte range `[parent_offset .. parent_offset + len)` into its starting
/// byte offset within the concatenated parent-runs payload buffer.
///
/// `runs` must be sorted by `parent_offset` and mutually disjoint, with `run_buf_offsets[i]`
/// holding the starting byte offset of `runs[i]` inside the concatenated runs buffer. Binary
/// searches for the unique run enclosing `parent_offset`, validates that the entire `len`-byte
/// span lies inside that run, and returns `run_buf_offsets[run_idx] + (parent_offset - run_start)`.
fn locate_in_runs(
    runs: &[RawParentRun],
    run_buf_offsets: &[usize],
    parent_offset: u64,
    len: u64,
) -> Result<u32, ZmapError> {
    let run_idx = if runs.len() == 1 {
        0
    } else {
        let idx = runs.partition_point(|r| r.parent_offset() <= parent_offset);
        if idx == 0 {
            return Err(ZmapError::ExtentOutOfBounds);
        }
        idx - 1
    };
    let run = &runs[run_idx];
    let run_start = run.parent_offset();
    let run_end = run_start.checked_add(u64::from(run.length())).ok_or(ZmapError::Overflow)?;
    let parent_end = parent_offset.checked_add(len).ok_or(ZmapError::Overflow)?;
    if parent_offset < run_start || parent_end > run_end {
        return Err(ZmapError::ExtentOutOfBounds);
    }
    let in_run = (parent_offset - run_start) as usize;
    let data_offset = run_buf_offsets[run_idx].checked_add(in_run).ok_or(ZmapError::Overflow)?;
    u32::try_from(data_offset).map_err(|_| ZmapError::Overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_case::test_case;

    struct CountingSliceReader<'a> {
        data: &'a [u8],
        reads: AtomicUsize,
    }

    impl<'a> CountingSliceReader<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self { data, reads: AtomicUsize::new(0) }
        }

        fn read_count(&self) -> usize {
            self.reads.load(Ordering::Relaxed)
        }
    }

    impl ZmapReader for CountingSliceReader<'_> {
        type Error = ZmapError;

        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.data.read(offset, buf)
        }
    }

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

    #[test]
    fn test_huge_plain_extent_stops_zmap_scan_at_window_end() {
        // A 16 MiB Plain extent (4096 lclusters) inside a compressed inode: faulting [0..8 KiB)
        // must only touch the first 2 lclusters (1 buffered read), NOT scan all 4096 lclusters!
        let bs = 4096usize;
        let total_lclusters = 4096u64;
        let file_size = total_lclusters * bs as u64;
        let zmap_offset = 4096u64;
        let zmap_len = (total_lclusters * 8) as usize;
        let data_blk = 20u32;
        let mut parent = vec![0u8; (data_blk as usize + 4) * bs];

        let mut entries = vec![LClusterIndex::new_zeroed(); total_lclusters as usize];
        entries[0] = LClusterIndex {
            advisory_flags: LEU16::new(0), // Plain
            extent_start_offset: LEU16::new(0),
            data_union: data_blk.to_le_bytes(),
        };
        for lcn in 1..total_lclusters as usize {
            let mut du = [0u8; 4];
            du[0..2].copy_from_slice(&(lcn as u16).to_le_bytes());
            entries[lcn] = LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead
                extent_start_offset: LEU16::new(0),
                data_union: du,
            };
        }
        parent[zmap_offset as usize..zmap_offset as usize + zmap_len]
            .copy_from_slice(entries.as_bytes());
        parent[data_blk as usize * bs..(data_blk as usize + 2) * bs].fill(0x7E);

        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset,
            zmap_length: zmap_len as u32,
            file_size,
            block_size: 4096,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };

        let counting = CountingSliceReader::new(&parent);
        let resolved = spec.resolve_window(&counting, 0..8192, parent.len() as u64).unwrap();
        assert_eq!(counting.read_count(), 1);
        assert!(!resolved.spilled());
        assert_eq!(
            resolved.as_slice(),
            &[ResolvedExtent {
                logical_start: 0,
                logical_len: 8192,
                kind: ResolvedExtentKind::Plain { parent_offset: data_blk as u64 * bs as u64 },
            }]
        );
    }

    #[test]
    fn test_corrupt_backward_delta_ending_before_window_rejected() {
        // lcn 0: compressed head at 0..4096
        // lcn 1: plain head at 4096..12288
        // lcn 2: NonHead with corrupt delta0 = 2 (jumps back to lcn 0 instead of lcn 1)
        // lcn 3: compressed head at 12288..16384
        let block_size = 4096usize;
        let mut parent = vec![0u8; 8 * block_size];
        let zmap_offset = 4096usize;
        let entries = [
            LClusterIndex {
                advisory_flags: LEU16::new(1), // Head1 (compressed)
                extent_start_offset: LEU16::new(0),
                data_union: 2u32.to_le_bytes(),
            },
            LClusterIndex {
                advisory_flags: LEU16::new(0), // Plain
                extent_start_offset: LEU16::new(0),
                data_union: 3u32.to_le_bytes(),
            },
            LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead
                extent_start_offset: LEU16::new(0),
                data_union: [2, 0, 0, 0], // corrupt delta0 = 2
            },
            LClusterIndex {
                advisory_flags: LEU16::new(1), // Head1 (compressed)
                extent_start_offset: LEU16::new(0),
                data_union: 4u32.to_le_bytes(),
            },
        ];
        for (index, entry) in entries.iter().enumerate() {
            let start = zmap_offset + index * 8;
            parent[start..start + 8].copy_from_slice(entry.as_bytes());
        }
        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: zmap_offset as u64,
            zmap_length: (entries.len() * 8) as u32,
            file_size: (entries.len() * block_size) as u64,
            block_size: block_size as u32,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };
        assert_eq!(
            spec.resolve_window(parent.as_slice(), 8192..16384, parent.len() as u64),
            Err(ResolveError::Zmap(ZmapError::NonMonotonicExtents))
        );
        assert_eq!(
            spec.extent_at(parent.as_slice(), 8192, parent.len() as u64),
            Err(ResolveError::Zmap(ZmapError::NonMonotonicExtents))
        );
    }

    #[test]
    fn test_large_zmap_buffered_refills() {
        // Large zmap (> 2 KiB stack buffer) exercising forward and backward buffer refills.
        let small_block_size = 512usize;
        let num_lclusters = 400usize;
        let zmap_length = num_lclusters * 8;
        let large_zmap_offset = 4096usize;
        let data_start_block = 20usize;
        let mut large_parent = vec![0u8; (data_start_block + num_lclusters + 8) * small_block_size];
        let head0 = LClusterIndex {
            advisory_flags: LEU16::new(0), // Plain
            extent_start_offset: LEU16::new(0),
            data_union: (data_start_block as u32).to_le_bytes(),
        };
        large_parent[large_zmap_offset..large_zmap_offset + 8].copy_from_slice(head0.as_bytes());
        for lcn in 1..=300usize {
            let delta_bytes = (lcn as u16).to_le_bytes();
            let non_head = LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead
                extent_start_offset: LEU16::new(0),
                data_union: [delta_bytes[0], delta_bytes[1], 0, 0],
            };
            let entry_offset = large_zmap_offset + lcn * 8;
            large_parent[entry_offset..entry_offset + 8].copy_from_slice(non_head.as_bytes());
        }
        for lcn in 301..num_lclusters {
            let head = LClusterIndex {
                advisory_flags: LEU16::new(0), // Plain
                extent_start_offset: LEU16::new(0),
                data_union: ((data_start_block + lcn) as u32).to_le_bytes(),
            };
            let entry_offset = large_zmap_offset + lcn * 8;
            large_parent[entry_offset..entry_offset + 8].copy_from_slice(head.as_bytes());
        }
        let large_spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: large_zmap_offset as u64,
            zmap_length: zmap_length as u32,
            file_size: (num_lclusters * small_block_size) as u64,
            block_size: small_block_size as u32,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };
        let counting = CountingSliceReader::new(&large_parent);
        let window_start = (300 * small_block_size) as u64;
        let window_end = (num_lclusters * small_block_size) as u64;
        let resolved = large_spec
            .resolve_window(&counting, window_start..window_end, large_parent.len() as u64)
            .unwrap();
        assert_eq!(resolved.len(), 100);
        assert_eq!(resolved[0].logical_start, window_start);
        assert_eq!(resolved[0].logical_len, small_block_size as u32);
        // 100 lclusters (800 B) plus 1 backward jump to lcn 0 should need only a few 2 KiB buffer
        // refills (far fewer than 100 unbuffered reads).
        assert!(
            (2..=4).contains(&counting.read_count()),
            "expected 2..=4 buffered reads, got {}",
            counting.read_count()
        );
    }

    #[test]
    fn test_extent_at_unclipped_vs_resolve_window_clipped_and_eof() {
        let block_size = 4096usize;
        let zmap_offset = 4096usize;
        let data_block = 4u32;
        let mut parent = vec![0u8; 16 * block_size];
        // One 3-cluster (12 KiB) plain extent spanning lclusters 0..3.
        let entries = [
            LClusterIndex {
                advisory_flags: LEU16::new(0), // Plain
                extent_start_offset: LEU16::new(0),
                data_union: data_block.to_le_bytes(),
            },
            LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead
                extent_start_offset: LEU16::new(0),
                data_union: [1, 0, 0, 0],
            },
            LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead
                extent_start_offset: LEU16::new(0),
                data_union: [2, 0, 0, 0],
            },
        ];
        for (index, entry) in entries.iter().enumerate() {
            let start = zmap_offset + index * 8;
            parent[start..start + 8].copy_from_slice(entry.as_bytes());
        }
        let file_size = (entries.len() * block_size) as u64;
        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: zmap_offset as u64,
            zmap_length: (entries.len() * 8) as u32,
            file_size,
            block_size: block_size as u32,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };

        // Single-extent lookup in the middle of the plain extent returns the full unclipped span.
        let single = spec.extent_at(parent.as_slice(), 5000, parent.len() as u64).unwrap();
        assert_eq!(
            single,
            ResolvedExtent {
                logical_start: 0,
                logical_len: file_size as u32,
                kind: ResolvedExtentKind::Plain { parent_offset: u64::from(data_block) * 4096 },
            }
        );

        // Window lookup over the middle page clips the plain extent and advances parent_offset.
        let windowed =
            spec.resolve_window(parent.as_slice(), 4096..8192, parent.len() as u64).unwrap();
        assert!(!windowed.spilled());
        assert_eq!(
            windowed.as_slice(),
            &[ResolvedExtent {
                logical_start: 4096,
                logical_len: 4096,
                kind: ResolvedExtentKind::Plain {
                    parent_offset: u64::from(data_block) * 4096 + 4096,
                },
            }]
        );

        // Past-EOF behavior: extent_at rejects with ExtentOutOfBounds; resolve_window returns empty.
        assert_eq!(
            spec.extent_at(parent.as_slice(), file_size, parent.len() as u64),
            Err(ResolveError::Zmap(ZmapError::ExtentOutOfBounds))
        );
        assert!(
            spec.resolve_window(
                parent.as_slice(),
                file_size..file_size + 4096,
                parent.len() as u64
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn test_extent_at_caps_oversized_compressed_extent_scan() {
        let block_size = 4096usize;
        let zmap_offset = 4096usize;
        // Build a zmap with 1 compressed head followed by 2048 non-head lclusters (8 MiB > 2 MiB
        // MAX_COMPRESSED_EXTENT_LOGICAL_LEN). Both extent_at and resolve_window must cap the scan
        // early rather than reading all 16 KiB of zmap entries.
        let num_lclusters = 2048usize;
        let zmap_length = num_lclusters * 8;
        let data_block = 32u32;
        let mut parent = vec![0u8; (data_block as usize + 4) * block_size];
        let head = LClusterIndex {
            advisory_flags: LEU16::new(1), // Head1 (compressed)
            extent_start_offset: LEU16::new(0),
            data_union: data_block.to_le_bytes(),
        };
        parent[zmap_offset..zmap_offset + 8].copy_from_slice(head.as_bytes());
        for lcn in 1..num_lclusters {
            let delta = (lcn as u16).to_le_bytes();
            let non_head = LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead
                extent_start_offset: LEU16::new(0),
                data_union: [delta[0], delta[1], 0, 0],
            };
            let start = zmap_offset + lcn * 8;
            parent[start..start + 8].copy_from_slice(non_head.as_bytes());
        }
        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: zmap_offset as u64,
            zmap_length: zmap_length as u32,
            file_size: (num_lclusters * block_size) as u64,
            block_size: block_size as u32,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };

        let counting = CountingSliceReader::new(&parent);
        assert_eq!(
            spec.extent_at(&counting, 0, parent.len() as u64),
            Err(ResolveError::Zmap(ZmapError::ExtentOutOfBounds))
        );
        // 2 MiB / 4 KiB = 512 lclusters = 4 KiB of zmap => <= 3 2 KiB buffer refills (well below
        // the 8+ reads required to scan all 16 KiB).
        assert!(counting.read_count() <= 4, "unexpectedly scanned {} reads", counting.read_count());

        let counting_window = CountingSliceReader::new(&parent);
        assert_eq!(
            spec.resolve_window(&counting_window, 0..4096, parent.len() as u64),
            Err(ResolveError::Zmap(ZmapError::ExtentOutOfBounds))
        );
        assert!(
            counting_window.read_count() <= 4,
            "resolve_window unexpectedly scanned {} reads",
            counting_window.read_count()
        );
    }

    #[test]
    fn test_find_next_head_eof_sentinel_and_past_eof_rejection() {
        let block_size = 4096usize;
        let zmap_offset = 4096usize;
        let file_size = 5000u64; // non-block-aligned: lcn 1 covers 4096..5000
        let mut parent = vec![0u8; 8 * block_size];
        // lcn 0: CompressedLz4 head at 0; lcn 1: valid EOF sentinel Head at 4096 + 904 == file_size
        // (matching real `mkfs.erofs` output on non-block-aligned compressed files).
        let eof_sentinel_entries = [
            LClusterIndex {
                advisory_flags: LEU16::new(1), // Head1 (compressed)
                extent_start_offset: LEU16::new(0),
                data_union: 2u32.to_le_bytes(),
            },
            LClusterIndex {
                advisory_flags: LEU16::new(1), // Head1 (EOF sentinel)
                extent_start_offset: LEU16::new(904),
                data_union: 3u32.to_le_bytes(),
            },
        ];
        parent[zmap_offset..zmap_offset + 16].copy_from_slice(eof_sentinel_entries.as_bytes());
        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: zmap_offset as u64,
            zmap_length: 16,
            file_size,
            block_size: block_size as u32,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };
        let expected = ResolvedExtent {
            logical_start: 0,
            logical_len: file_size as u32,
            kind: ResolvedExtentKind::CompressedLz4 {
                parent_offset: 2 * block_size as u64,
                stored_len: block_size as u32,
            },
        };
        assert_eq!(
            spec.resolve_window(parent.as_slice(), 0..file_size, parent.len() as u64)
                .unwrap()
                .as_slice(),
            &[expected]
        );
        // Querying in the final lcluster steps back past the EOF sentinel to lcn 0.
        assert_eq!(spec.extent_at(parent.as_slice(), 4500, parent.len() as u64).unwrap(), expected);

        // A Head strictly past `file_size` (4096 + 905 == 5001 > 5000) must be rejected.
        let past_eof_entry = LClusterIndex {
            advisory_flags: LEU16::new(1),
            extent_start_offset: LEU16::new(905),
            data_union: 3u32.to_le_bytes(),
        };
        parent[zmap_offset + 8..zmap_offset + 16].copy_from_slice(past_eof_entry.as_bytes());
        assert_eq!(
            spec.resolve_window(parent.as_slice(), 0..file_size, parent.len() as u64),
            Err(ResolveError::Zmap(ZmapError::NonMonotonicExtents))
        );
        assert_eq!(
            spec.extent_at(parent.as_slice(), 0, parent.len() as u64),
            Err(ResolveError::Zmap(ZmapError::NonMonotonicExtents))
        );
    }

    #[test]
    fn test_resolve_head_chained_delta0_and_limits() {
        let block_size = 4096usize;
        let zmap_offset = 4096usize;
        // 4500 lclusters with mkfs.erofs-style delta0 capped at 2047 (3 hops from lcn 4499 ->
        // 2452 -> 405 -> 0).
        let num_lclusters = 4500usize;
        let zmap_length = num_lclusters * 8;
        let data_block = 16u32;
        let mut parent = vec![0u8; zmap_offset + zmap_length];
        let parent_len = ((data_block as usize + num_lclusters) * block_size) as u64;
        let head = LClusterIndex {
            advisory_flags: LEU16::new(0), // Plain
            extent_start_offset: LEU16::new(0),
            data_union: data_block.to_le_bytes(),
        };
        parent[zmap_offset..zmap_offset + 8].copy_from_slice(head.as_bytes());
        for lcn in 1..num_lclusters {
            let delta = (lcn.min(2047) as u16).to_le_bytes();
            let non_head = LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead
                extent_start_offset: LEU16::new(0),
                data_union: [delta[0], delta[1], 0, 0],
            };
            let start = zmap_offset + lcn * 8;
            parent[start..start + 8].copy_from_slice(non_head.as_bytes());
        }
        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: zmap_offset as u64,
            zmap_length: zmap_length as u32,
            file_size: (num_lclusters * block_size) as u64,
            block_size: block_size as u32,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };
        let last_lcn_offset = ((num_lclusters - 1) * block_size) as u64;
        let resolved = spec
            .resolve_window(
                parent.as_slice(),
                last_lcn_offset..last_lcn_offset + block_size as u64,
                parent_len,
            )
            .unwrap();
        assert_eq!(
            resolved.as_slice(),
            &[ResolvedExtent {
                logical_start: last_lcn_offset,
                logical_len: block_size as u32,
                kind: ResolvedExtentKind::Plain {
                    parent_offset: u64::from(data_block) * block_size as u64 + last_lcn_offset,
                },
            }]
        );
        let full = spec.extent_at(parent.as_slice(), last_lcn_offset, parent_len).unwrap();
        assert_eq!(full.logical_start, 0);
        assert_eq!(full.logical_len, (num_lclusters * block_size) as u32);

        // Corrupt delta0 == 0 must be rejected immediately with InvalidLClusterDelta.
        let bad_non_head = LClusterIndex {
            advisory_flags: LEU16::new(2),
            extent_start_offset: LEU16::new(0),
            data_union: [0, 0, 0, 0],
        };
        let bad_start = zmap_offset + 10 * 8;
        parent[bad_start..bad_start + 8].copy_from_slice(bad_non_head.as_bytes());
        assert_eq!(
            spec.extent_at(parent.as_slice(), 10 * block_size as u64, parent_len),
            Err(ResolveError::Zmap(ZmapError::InvalidLClusterDelta {
                cluster_index: 10,
                delta0: 0,
            }))
        );

        // A chain of MAX_DELTA0_HOPS + 1 NonHead entries with delta0 = 1 must stop at
        // MAX_DELTA0_HOPS and return ExpectedHeadLCluster.
        for lcn in 1..num_lclusters {
            let non_head = LClusterIndex {
                advisory_flags: LEU16::new(2),
                extent_start_offset: LEU16::new(0),
                data_union: [1, 0, 0, 0],
            };
            let start = zmap_offset + lcn * 8;
            parent[start..start + 8].copy_from_slice(non_head.as_bytes());
        }
        let target_lcn = (MAX_DELTA0_HOPS + 1) as u64;
        assert_eq!(
            spec.extent_at(parent.as_slice(), target_lcn * block_size as u64, parent_len),
            Err(ResolveError::Zmap(ZmapError::ExpectedHeadLCluster(1)))
        );
    }

    #[test]
    fn test_resolve_window_compact_compressed_sparse_and_step_back() {
        let block_size = 4096u64;
        let image_offset = 4096u64;
        let table_offset = 24u64;

        // Compact2B spanning all 3 table sections (2 initial 4B + 16 middle 2B + 1 trailing 4B):
        // - lcn 0..2 (+500 B of lcn 2): CompressedLz4 (block_addr = 4), logical 0..8692
        // - lcn 2 (+500 B)..4: CompressedLz4 (block_addr = 5), logical 8692..16384
        // - lcn 4..18: Plain (block_addr = 6), logical 16384..73728
        // - lcn 18: Sparse (base_pblk = u32::MAX => block_addr = 0), logical 73728..77824
        let p0 = pack_4b((LClusterType::Head1, 0), (LClusterType::NonHead, 0), 3);
        let mut mid = [(LClusterType::NonHead, 1u16); 16];
        mid[0] = (LClusterType::Head1, 500);
        mid[1] = (LClusterType::NonHead, 1);
        mid[2] = (LClusterType::Plain, 0);
        for i in 3..16 {
            mid[i] = (LClusterType::NonHead, (i - 2) as u16);
        }
        let p1 = pack_2b(&mid, 4);
        let p2 = pack_4b((LClusterType::Plain, 0), (LClusterType::Plain, 0), u32::MAX);
        let zmap = [p0.as_slice(), p1.as_slice(), p2.as_slice()].concat();
        let mut parent = vec![0u8; image_offset as usize + 32 * block_size as usize];
        let zmap_start = (image_offset + table_offset) as usize;
        parent[zmap_start..zmap_start + zmap.len()].copy_from_slice(&zmap);

        let spec_2b = ErofsZmapSpec {
            image_offset,
            zmap_offset: image_offset + table_offset,
            zmap_length: zmap.len() as u32,
            file_size: 19 * block_size,
            block_size: block_size as u32,
            layout: ZmapLayout::Compact2B,
            zero_padding: true,
        };
        spec_2b.validate(parent.len() as u64).unwrap();

        // Querying 8192..12288 starts before lcn 2's head (8692), exercising find_head_cluster
        // step-back into lcn 1 -> lcn 0, and returns both CompressedLz4 extents unclipped.
        let compressed =
            spec_2b.resolve_window(parent.as_slice(), 8192..12288, parent.len() as u64).unwrap();
        assert_eq!(
            compressed.as_slice(),
            &[
                ResolvedExtent {
                    logical_start: 0,
                    logical_len: 8692,
                    kind: ResolvedExtentKind::CompressedLz4 {
                        parent_offset: image_offset + 4 * block_size,
                        stored_len: block_size as u32,
                    },
                },
                ResolvedExtent {
                    logical_start: 8692,
                    logical_len: 16384 - 8692,
                    kind: ResolvedExtentKind::CompressedLz4 {
                        parent_offset: image_offset + 5 * block_size,
                        stored_len: block_size as u32,
                    },
                },
            ]
        );

        // Querying 20480..77824 clips the Plain extent at the window start and includes the
        // trailing Sparse extent from the trailing 4B pack.
        let plain_and_sparse =
            spec_2b.resolve_window(parent.as_slice(), 20480..77824, parent.len() as u64).unwrap();
        assert_eq!(
            plain_and_sparse.as_slice(),
            &[
                ResolvedExtent {
                    logical_start: 20480,
                    logical_len: 73728 - 20480,
                    kind: ResolvedExtentKind::Plain {
                        parent_offset: image_offset + 7 * block_size,
                    },
                },
                ResolvedExtent {
                    logical_start: 73728,
                    logical_len: 4096,
                    kind: ResolvedExtentKind::Sparse,
                },
            ]
        );

        // Compact4B: 4-cluster Sparse extent (0..16484) followed by 2-cluster CompressedLz4
        // (16484..24576). Window 4096..20480 clips Sparse and leaves CompressedLz4 unclipped.
        let c4_packs = [
            pack_4b((LClusterType::Plain, 0), (LClusterType::NonHead, 0), u32::MAX),
            pack_4b((LClusterType::NonHead, 2), (LClusterType::NonHead, 0), u32::MAX),
            pack_4b((LClusterType::Head1, 100), (LClusterType::NonHead, 0), 9),
        ]
        .concat();
        let mut parent_4b = vec![0u8; image_offset as usize + 16 * block_size as usize];
        parent_4b[zmap_start..zmap_start + c4_packs.len()].copy_from_slice(&c4_packs);
        let spec_4b = ErofsZmapSpec {
            image_offset,
            zmap_offset: image_offset + table_offset,
            zmap_length: c4_packs.len() as u32,
            file_size: 6 * block_size,
            block_size: block_size as u32,
            layout: ZmapLayout::Compact4B,
            zero_padding: true,
        };
        spec_4b.validate(parent_4b.len() as u64).unwrap();
        let sparse_and_compressed = spec_4b
            .resolve_window(parent_4b.as_slice(), 4096..20480, parent_4b.len() as u64)
            .unwrap();
        assert_eq!(
            sparse_and_compressed.as_slice(),
            &[
                ResolvedExtent {
                    logical_start: 4096,
                    logical_len: 16484 - 4096,
                    kind: ResolvedExtentKind::Sparse,
                },
                ResolvedExtent {
                    logical_start: 16484,
                    logical_len: 24576 - 16484,
                    kind: ResolvedExtentKind::CompressedLz4 {
                        parent_offset: image_offset + 10 * block_size,
                        stored_len: block_size as u32,
                    },
                },
            ]
        );
    }

    #[test]
    fn test_wire_validation_and_corrupt_lz4_rejected() {
        // Corrupt LZ4 payload rejected.
        let header = CompressedWindowHeader::new(1, 1, true, 0);
        let extents = [RawWindowExtent::compressed_lz4(4096, 0, 16)];
        let corrupt = [0xffu8; 16];
        let mut dest = [0u8; 4096];
        let mut scratch = Vec::new();
        assert_eq!(
            decompress_window(&header, &extents, &corrupt, 0..4096, 4096, &mut dest, &mut scratch),
            Err(ZmapError::DecompressionFailed(lz4::Error::DecompressionFailed))
        );

        // Corrupt wire metadata (out-of-bounds data_offset) rejected.
        let mut meta = [0u8; METADATA_PAGE_SIZE];
        let runs = [RawParentRun::new(0, 4096)];
        let oob_ext = [RawWindowExtent::compressed_lz4(4096, 4000, 200)];
        encode_window_metadata(&header, &runs, &oob_ext, &mut meta).unwrap();
        assert_eq!(decode_window_metadata(&meta), Err(ZmapError::ExtentOutOfBounds));
    }

    #[test]
    fn test_without_zero_padding() {
        // Without ZERO_PADDING, the LZ4 stream starts at byte 0 of the pcluster and may be
        // followed by trailing bytes up to `block_size`.
        let data = vec![0x42u8; 4096];
        let compressed = lz4::compress(&data);
        let mut pcluster = vec![0xEEu8; 4096];
        pcluster[..compressed.len()].copy_from_slice(&compressed);

        let header = CompressedWindowHeader::new(1, 1, false, 0);
        let extents = [RawWindowExtent::compressed_lz4(4096, 0, pcluster.len() as u32)];
        let mut dest = [0u8; 4096];
        let mut scratch = Vec::new();
        decompress_window(&header, &extents, &pcluster, 0..4096, 4096, &mut dest, &mut scratch)
            .unwrap();
        assert_eq!(dest.as_slice(), data.as_slice());
    }

    fn write_lz4_pcluster(
        image: &mut [u8],
        block_addr: u32,
        block_size: usize,
        uncompressed: &[u8],
        zero_padding: bool,
    ) {
        let compressed = lz4::compress(uncompressed);
        assert!(
            compressed.len() <= block_size,
            "test data did not compress into one {block_size}B pcluster (got {}B)",
            compressed.len()
        );
        let blk_start = block_addr as usize * block_size;
        let dst = &mut image[blk_start..blk_start + block_size];
        dst.fill(0);
        if zero_padding {
            let start = block_size - compressed.len();
            dst[start..].copy_from_slice(&compressed);
        } else {
            dst[..compressed.len()].copy_from_slice(&compressed);
        }
    }

    fn execute_planned_window(
        parent: &[u8],
        spec: &ErofsZmapSpec,
        window: Range<u64>,
        parent_align: u64,
        page_size: u64,
        max_parent_bytes: usize,
        max_metadata_bytes: usize,
    ) -> (Vec<u8>, PlannedSubWindows) {
        let config = WindowPlanConfig {
            parent_len: parent.len() as u64,
            parent_align,
            page_size,
            max_parent_bytes,
            max_metadata_bytes,
        };
        let sub_windows = spec
            .plan_compressed_windows(parent, window.clone(), &config)
            .expect("plan_compressed_windows failed");

        let mut output = vec![0xCCu8; (window.end - window.start) as usize];
        let mut scratch = Vec::new();
        let mut meta_page = [0u8; METADATA_PAGE_SIZE];

        for sub in &sub_windows {
            let dest_start = (sub.logical_range.start - window.start) as usize;
            let dest_end = (sub.logical_range.end - window.start) as usize;
            let dest_slice = &mut output[dest_start..dest_end];

            if sub.is_sparse() {
                dest_slice.fill(0);
                continue;
            }

            let header = sub.header(spec.zero_padding).expect("header");
            encode_window_metadata(&header, &sub.runs, &sub.extents, &mut meta_page)
                .expect("encode_window_metadata");

            let (dec_header, dec_runs, dec_extents) =
                decode_window_metadata(&meta_page).expect("decode_window_metadata");
            assert_eq!(dec_header, header);
            assert_eq!(dec_runs, sub.runs.as_slice());
            assert_eq!(dec_extents, sub.extents.as_slice());

            let mut runs_bytes = Vec::with_capacity(sub.total_runs_bytes);
            for run in dec_runs {
                let start = run.parent_offset() as usize;
                let len = run.length() as usize;
                let valid_end = std::cmp::min(start + len, parent.len());
                runs_bytes.extend_from_slice(&parent[start..valid_end]);
                if valid_end < start + len {
                    runs_bytes.resize(runs_bytes.len() + (start + len - valid_end), 0);
                }
            }

            decompress_window(
                &dec_header,
                dec_extents,
                &runs_bytes,
                sub.logical_range.clone(),
                spec.file_size,
                dest_slice,
                &mut scratch,
            )
            .expect("decompress_window failed");
        }

        (output, sub_windows)
    }

    #[test_case(512 ; "512B blocks")]
    #[test_case(1024 ; "1KiB blocks")]
    #[test_case(2048 ; "2KiB blocks")]
    #[test_case(4096 ; "4KiB blocks")]
    fn test_full_layout_all_block_sizes_mixed_extents(block_size: u32) {
        let bs = block_size as usize;
        let ext0_len = bs * 2 + 123;
        let ext1_len = bs;
        let ext2_len = bs * 2;
        let ext3_len = bs * 2 + 14;
        let file_size = (ext0_len + ext1_len + ext2_len + ext3_len) as u64;

        let mut expected = Vec::with_capacity(file_size as usize);
        let mut ext0_data = vec![0u8; ext0_len];
        for (i, b) in ext0_data.iter_mut().enumerate() {
            *b = ((i / 64) as u8).wrapping_mul(7).wrapping_add((i % 16) as u8);
        }
        expected.extend_from_slice(&ext0_data);
        let mut ext1_data = vec![0u8; ext1_len];
        for (i, b) in ext1_data.iter_mut().enumerate() {
            *b = (i.wrapping_mul(31) ^ (i >> 3)) as u8;
        }
        expected.extend_from_slice(&ext1_data);
        expected.resize(expected.len() + ext2_len, 0);
        let mut ext3_data = vec![0u8; ext3_len];
        for (i, b) in ext3_data.iter_mut().enumerate() {
            *b = 0xA0u8.wrapping_add(((i / 128) % 16) as u8);
        }
        expected.extend_from_slice(&ext3_data);

        let total_lclusters = file_size.div_ceil(u64::from(block_size));
        let image_offset = 4096u64;
        let zmap_rel_offset = 64u64;
        let zmap_len = (total_lclusters * 8) as u32;

        let num_image_blocks = 20usize;
        let mut parent = vec![0u8; image_offset as usize + num_image_blocks * bs];
        let image = &mut parent[image_offset as usize..];

        write_lz4_pcluster(image, 10, bs, &ext0_data, true);
        image[11 * bs..11 * bs + ext1_len].copy_from_slice(&ext1_data);
        write_lz4_pcluster(image, 13, bs, &ext3_data, true);

        let extents_meta = [
            (0usize, LClusterType::Head1, 10u32),
            (ext0_len, LClusterType::Plain, 11u32),
            (ext0_len + ext1_len, LClusterType::Plain, 0u32),
            (ext0_len + ext1_len + ext2_len, LClusterType::Head1, 13u32),
        ];

        let mut entries = vec![LClusterIndex::new_zeroed(); total_lclusters as usize];
        let mut head_by_lcn = vec![None; total_lclusters as usize];
        for &(start, ty, blk) in &extents_meta {
            let lcn = start / bs;
            let ofs = (start % bs) as u16;
            assert!(head_by_lcn[lcn].is_none(), "two heads in same lcn");
            head_by_lcn[lcn] = Some((ty, ofs, blk));
        }

        let mut last_head_lcn = 0usize;
        for lcn in 0..total_lclusters as usize {
            if let Some((ty, ofs, blk)) = head_by_lcn[lcn] {
                let ty_u16: u16 = match ty {
                    LClusterType::Plain => 0,
                    LClusterType::Head1 => 1,
                    LClusterType::NonHead => 2,
                    LClusterType::Head2 => 3,
                };
                entries[lcn] = LClusterIndex {
                    advisory_flags: LEU16::new(ty_u16),
                    extent_start_offset: LEU16::new(ofs),
                    data_union: blk.to_le_bytes(),
                };
                last_head_lcn = lcn;
            } else {
                let delta0 = (lcn - last_head_lcn) as u16;
                let mut du = [0u8; 4];
                du[0..2].copy_from_slice(&delta0.to_le_bytes());
                entries[lcn] = LClusterIndex {
                    advisory_flags: LEU16::new(2),
                    extent_start_offset: LEU16::new(0),
                    data_union: du,
                };
            }
        }

        image[zmap_rel_offset as usize..zmap_rel_offset as usize + zmap_len as usize]
            .copy_from_slice(entries.as_bytes());

        let spec = ErofsZmapSpec {
            image_offset,
            zmap_offset: image_offset + zmap_rel_offset,
            zmap_length: zmap_len,
            file_size,
            block_size,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };
        spec.validate(parent.len() as u64).expect("spec should validate");

        let page_size = 4096u64;
        let aligned_end = file_size.next_multiple_of(page_size);

        for parent_align in [4096u64, 32768u64] {
            let (full_out, _) = execute_planned_window(
                &parent,
                &spec,
                0..aligned_end,
                parent_align,
                page_size,
                MAX_COMPRESSED_WINDOW_PARENT_BYTES,
                METADATA_PAGE_SIZE,
            );
            assert_eq!(&full_out[..file_size as usize], expected.as_slice());
            assert!(full_out[file_size as usize..].iter().all(|&b| b == 0));

            for page_start in (0..aligned_end).step_by(page_size as usize) {
                let (page_out, _) = execute_planned_window(
                    &parent,
                    &spec,
                    page_start..page_start + page_size,
                    parent_align,
                    page_size,
                    MAX_COMPRESSED_WINDOW_PARENT_BYTES,
                    METADATA_PAGE_SIZE,
                );
                let valid = std::cmp::min(file_size.saturating_sub(page_start), page_size) as usize;
                assert_eq!(
                    &page_out[..valid],
                    &expected[page_start as usize..page_start as usize + valid],
                    "mismatch at page {page_start} block_size={block_size} align={parent_align}"
                );
                assert!(page_out[valid..].iter().all(|&b| b == 0));
            }
        }
    }

    #[test]
    fn test_compact_2b_and_compact_4b_planned_windows() {
        let bs = 4096usize;
        let total_lclusters = 19u64;
        let file_size = total_lclusters * bs as u64 - 500;
        let image_offset = 8192u64;
        let table_offset = 24u64;

        let mut parent = vec![0u8; image_offset as usize + 32 * bs];
        let image = &mut parent[image_offset as usize..];

        let p0 = pack_4b((LClusterType::Head1, 0), (LClusterType::NonHead, 0), 3);
        let mut mid_entries = [(LClusterType::NonHead, 1u16); 16];
        for i in 0..8 {
            mid_entries[i * 2] = (LClusterType::Head1, 0);
            mid_entries[i * 2 + 1] = (LClusterType::NonHead, 1);
        }
        let p1 = pack_2b(&mid_entries, 4);
        let p2 = pack_4b((LClusterType::Head1, 0), (LClusterType::Plain, 0), 12);

        let zmap_bytes: Vec<u8> = [p0.as_slice(), p1.as_slice(), p2.as_slice()].concat();
        image[table_offset as usize..table_offset as usize + zmap_bytes.len()]
            .copy_from_slice(&zmap_bytes);

        let mut expected = Vec::with_capacity(file_size as usize);
        for ext_idx in 0..9usize {
            let mut chunk = vec![0u8; 2 * bs];
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = (ext_idx as u8).wrapping_mul(17).wrapping_add((i / 256) as u8);
            }
            write_lz4_pcluster(image, 4 + ext_idx as u32, bs, &chunk, true);
            expected.extend_from_slice(&chunk);
        }
        let tail_len = file_size as usize - 18 * bs;
        let tail_chunk: Vec<u8> =
            (0..tail_len).map(|i| 0x50u8.wrapping_add((i / 64) as u8)).collect();
        write_lz4_pcluster(image, 13, bs, &tail_chunk, true);
        expected.extend_from_slice(&tail_chunk);

        let spec = ErofsZmapSpec {
            image_offset,
            zmap_offset: image_offset + table_offset,
            zmap_length: zmap_bytes.len() as u32,
            file_size,
            block_size: 4096,
            layout: ZmapLayout::Compact2B,
            zero_padding: true,
        };
        let counting_reader = CountingSliceReader::new(&parent);
        let resolved =
            spec.resolve_window(&counting_reader, 0..19 * 4096, parent.len() as u64).unwrap();
        assert_eq!(resolved.len(), 10);
        assert_eq!(counting_reader.read_count(), 1);

        let (out, sub_windows) = execute_planned_window(
            &parent,
            &spec,
            0..19 * 4096,
            32768,
            4096,
            MAX_COMPRESSED_WINDOW_PARENT_BYTES,
            METADATA_PAGE_SIZE,
        );
        assert_eq!(sub_windows.len(), 1);
        assert_eq!(sub_windows[0].runs.len(), 1);
        assert_eq!(&out[..file_size as usize], expected.as_slice());
        assert!(out[file_size as usize..].iter().all(|&b| b == 0));

        // Compact4B layout (2 entries per 8-byte pack, base_pblk in last 4 bytes).
        let mut parent_4b = vec![0u8; 16 * bs];
        let zmap_offset_4b = 4096usize;
        let mut expected_4b = vec![0u8; 4 * bs];
        for cluster in 0..4usize {
            let fill = 0x30u8 + cluster as u8;
            expected_4b[cluster * bs..(cluster + 1) * bs].fill(fill);
            write_lz4_pcluster(
                &mut parent_4b,
                2 + cluster as u32,
                bs,
                &expected_4b[cluster * bs..(cluster + 1) * bs],
                true,
            );
        }
        for pack_index in 0..2usize {
            let p = pack_4b(
                (LClusterType::Head1, 0),
                (LClusterType::Head1, 0),
                1 + (pack_index as u32) * 2,
            );
            parent_4b[zmap_offset_4b + pack_index * 8..zmap_offset_4b + (pack_index + 1) * 8]
                .copy_from_slice(&p);
        }
        let spec_4b = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: zmap_offset_4b as u64,
            zmap_length: 16,
            file_size: (4 * bs) as u64,
            block_size: bs as u32,
            layout: ZmapLayout::Compact4B,
            zero_padding: true,
        };
        let (out_4b, subs_4b) = execute_planned_window(
            &parent_4b,
            &spec_4b,
            0..4 * bs as u64,
            4096,
            4096,
            MAX_COMPRESSED_WINDOW_PARENT_BYTES,
            METADATA_PAGE_SIZE,
        );
        assert_eq!(subs_4b.len(), 1);
        assert_eq!(out_4b, expected_4b);
    }

    #[test]
    fn test_scattered_dedupe_multi_run_and_subwindow_splitting() {
        let bs = 4096usize;
        // 6 clusters with:
        //   - deduplicated physical block 40 (referenced at lcn 0 and lcn 2),
        //   - same-bucket physical blocks 8 and 10 (both in the 32 KiB bucket [8..16)),
        //   - out-of-order scattered buckets at 72 and 24.
        // At `parent_align = 32768`, all 6 extents must coalesce into 4 sorted runs.
        let pblks = [40u32, 8u32, 40u32, 10u32, 72u32, 24u32];
        let file_size = (pblks.len() * bs) as u64;
        let mut parent = vec![0u8; 80 * bs];
        let mut expected = Vec::new();

        let mut entries = Vec::new();
        for &blk in &pblks {
            let data: Vec<u8> =
                (0..bs).map(|j| (blk as u8).wrapping_add((j / 256) as u8)).collect();
            write_lz4_pcluster(&mut parent, blk, bs, &data, true);
            expected.extend_from_slice(&data);
            entries.push(LClusterIndex {
                advisory_flags: LEU16::new(1),
                extent_start_offset: LEU16::new(0),
                data_union: blk.to_le_bytes(),
            });
        }
        let zmap_offset = 4096u64;
        let zmap_len = entries.len() * 8;
        parent[zmap_offset as usize..zmap_offset as usize + zmap_len]
            .copy_from_slice(entries.as_bytes());

        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset,
            zmap_length: zmap_len as u32,
            file_size,
            block_size: 4096,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };

        let (out1, subs1) = execute_planned_window(
            &parent,
            &spec,
            0..file_size,
            32768,
            4096,
            MAX_COMPRESSED_WINDOW_PARENT_BYTES,
            METADATA_PAGE_SIZE,
        );
        assert_eq!(subs1.len(), 1);
        assert_eq!(subs1[0].extents.len(), 6);
        // 6 logical clusters (including duplicate block 40 and same-bucket blocks 8 & 10)
        // coalesce into 4 sorted 32 KiB runs.
        assert_eq!(subs1[0].runs.len(), 4);
        assert_eq!(
            subs1[0].runs.iter().map(|r| r.parent_offset()).collect::<Vec<_>>(),
            vec![8 * 4096, 24 * 4096, 40 * 4096, 72 * 4096]
        );
        assert_eq!(subs1[0].total_runs_bytes, 4 * 32768);
        assert_eq!(out1, expected);

        // `max_parent_bytes = 64 KiB` forces splitting:
        //   - 0..12288 (pblks [40, 8, 40]) coalesces into 2 runs (64 KiB) and fits,
        //   - 12288..16384 (pblk [10]) -> 1 run (32 KiB),
        //   - 16384..24576 (pblks [72, 24]) -> 2 runs (64 KiB).
        let (out2, subs2) = execute_planned_window(
            &parent,
            &spec,
            0..file_size,
            32768,
            4096,
            64 * 1024,
            METADATA_PAGE_SIZE,
        );
        assert_eq!(subs2.len(), 3);
        assert_eq!(subs2[0].logical_range, 0..12288);
        assert_eq!(subs2[0].runs.len(), 2);
        assert_eq!(subs2[1].logical_range, 12288..16384);
        assert_eq!(subs2[2].logical_range, 16384..24576);
        assert_eq!(out2, expected);

        // Single-page soft-budget fallback: when `max_parent_bytes` (16 KiB) is smaller than one
        // 32 KiB aligned run, a single-page window must still be emitted rather than failing.
        let (out3, subs3) = execute_planned_window(
            &parent,
            &spec,
            0..4096,
            32768,
            4096,
            16 * 1024,
            METADATA_PAGE_SIZE,
        );
        assert_eq!(subs3.len(), 1);
        assert_eq!(subs3[0].logical_range, 0..4096);
        assert_eq!(subs3[0].total_runs_bytes, 32768);
        assert_eq!(out3, expected[..4096]);

        // Empty windows must still reject `parent_align == 0`.
        let zero_align_config = WindowPlanConfig {
            parent_len: parent.len() as u64,
            parent_align: 0,
            page_size: 4096,
            max_parent_bytes: MAX_COMPRESSED_WINDOW_PARENT_BYTES,
            max_metadata_bytes: METADATA_PAGE_SIZE,
        };
        assert_eq!(
            spec.plan_compressed_windows(parent.as_slice(), 0..0, &zero_align_config),
            Err(ResolveError::Zmap(ZmapError::InvalidSpec("parent_align must be non-zero")))
        );
    }

    #[test]
    fn test_all_sparse_window_and_zero_length_extent_rejection() {
        let bs = 4096usize;
        let mut parent = vec![0u8; 4 * bs];
        let entry = LClusterIndex {
            advisory_flags: LEU16::new(0),
            extent_start_offset: LEU16::new(0),
            data_union: 0u32.to_le_bytes(),
        };
        parent[4096..4104].copy_from_slice(entry.as_bytes());
        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: 4096,
            zmap_length: 8,
            file_size: 4096,
            block_size: 4096,
            layout: ZmapLayout::Full,
            zero_padding: false,
        };

        let config = WindowPlanConfig {
            parent_len: parent.len() as u64,
            parent_align: 32768,
            page_size: 4096,
            max_parent_bytes: MAX_COMPRESSED_WINDOW_PARENT_BYTES,
            max_metadata_bytes: METADATA_PAGE_SIZE,
        };
        let subs = spec.plan_compressed_windows(parent.as_slice(), 0..4096, &config).unwrap();
        assert_eq!(subs.len(), 1);
        assert!(!subs.spilled());
        assert!(subs[0].is_sparse());

        let zero_logical = [ResolvedExtent {
            logical_start: 0,
            logical_len: 0,
            kind: ResolvedExtentKind::Plain { parent_offset: 0 },
        }];
        assert_eq!(
            plan_parent_runs(&zero_logical, 8192, 4096, 4096),
            Err(ZmapError::InvalidSpec("extent logical_len must be non-zero"))
        );
        let zero_stored = [ResolvedExtent {
            logical_start: 0,
            logical_len: 4096,
            kind: ResolvedExtentKind::CompressedLz4 { parent_offset: 0, stored_len: 0 },
        }];
        assert_eq!(
            plan_parent_runs(&zero_stored, 8192, 4096, 4096),
            Err(ZmapError::InvalidSpec("compressed extent stored_len must be non-zero"))
        );
    }

    #[test]
    fn test_metadata_budget_splitting_and_single_page_rejection() {
        let block_size = 4096usize;
        let mut parent = vec![0u8; 16 * block_size];
        let zmap_offset = 4096usize;
        for index in 0..4usize {
            let pblk = 2 + index;
            let entry = LClusterIndex {
                advisory_flags: LEU16::new(1),
                extent_start_offset: LEU16::new(0),
                data_union: (pblk as u32).to_le_bytes(),
            };
            parent[zmap_offset + index * 8..zmap_offset + (index + 1) * 8]
                .copy_from_slice(entry.as_bytes());
        }
        let spec = ErofsZmapSpec {
            image_offset: 0,
            zmap_offset: zmap_offset as u64,
            zmap_length: 32,
            file_size: (4 * block_size) as u64,
            block_size: block_size as u32,
            layout: ZmapLayout::Full,
            zero_padding: true,
        };

        let split_config = WindowPlanConfig {
            parent_len: parent.len() as u64,
            parent_align: 4096,
            page_size: 4096,
            max_parent_bytes: MAX_COMPRESSED_WINDOW_PARENT_BYTES,
            max_metadata_bytes: 80,
        };
        let subs = spec
            .plan_compressed_windows(parent.as_slice(), 0..4 * 4096, &split_config)
            .expect("metadata budget split should succeed");
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].logical_range, 0..8192);
        assert_eq!(subs[1].logical_range, 8192..16384);
        assert!(!subs[0].runs.spilled());
        assert!(!subs[0].extents.spilled());

        let tiny_meta_config = WindowPlanConfig { max_metadata_bytes: 40, ..split_config };
        assert_eq!(
            spec.plan_compressed_windows(parent.as_slice(), 0..4096, &tiny_meta_config),
            Err(ResolveError::Zmap(ZmapError::InvalidWireFormat(
                "single page window exceeds metadata page capacity"
            )))
        );
    }
}
