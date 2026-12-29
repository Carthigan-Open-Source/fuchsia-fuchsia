// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::BLOCK_SIZE;
use anyhow::{Error, anyhow, ensure};
use fxfs_serialization::{
    DeserializeError, FxfsSerialization, Reader, SerializeError, SerializedSizeBounds, Writer,
};
use smallvec::SmallVec;
use std::borrow::Borrow;
use std::mem::MaybeUninit;
use std::ops::Range;
use zerocopy::IntoBytes as _;

const TYPE_MASK: u64 = 0xc0000000_00000000;
const REGULAR: u64 = 0x00000000_00000000;
const INLINE_TAIL: u64 = 0x40000000_00000000;
const SPARSE: u64 = 0x80000000_00000000;

// Regular extents are densely bit-packed into a single 64-bit hardware command (LSB 0):
//   Bits 62-63 (2 most significant bits): Type identifier (`REGULAR`)
//   Bits 32-61 (30 bits): Extent length in `BLOCK_SIZE` units (4096 bytes)
//   Bits 0-31  (32 least significant bits): Target device offset block address (in `BLOCK_SIZE`
//               units), relative to `base_device_offset`
// Therefore, the maximum contiguous chunk that can fit into a single regular command is 30 bits.
const MAX_REGULAR_EXTENT_BLOCKS: u64 = 0x3fff_ffff;

// Inline tail extents pack their relative byte offset (up to 16 TiB, matching REGULAR's 32-bit
// block index * 4096 bytes) into the low 44 bits.
const MAX_INLINE_TAIL_OFFSET: u64 = 0xfff_ffff_ffff;

// Sparse extents pack their length into the remaining 62 bits not occupied by the type header.
const MAX_SPARSE_EXTENT_BLOCKS: u64 = !TYPE_MASK;

/// Physical backing for a logical [`Extent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceExtent {
    /// Unbacked (sparse) extent that reads as zeros.
    Sparse,
    /// Block-aligned physical extent starting at the given device byte offset.
    Block(u64),
    /// Single-block inline tail extent starting at a sub-block device byte offset.
    InlineTail(u64),
}

impl From<Option<u64>> for DeviceExtent {
    fn from(offset: Option<u64>) -> Self {
        match offset {
            Some(offset) => Self::Block(offset),
            None => Self::Sparse,
        }
    }
}

/// Represents a logical extent and its physical backing (`DeviceExtent`).
/// `logical_range` boundaries must always be a multiple of `BLOCK_SIZE` (4096 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extent {
    logical_range: Range<u64>,
    device_extent: DeviceExtent,
}

impl Extent {
    /// Returns the logical range of this extent.
    pub fn logical_range(&self) -> Range<u64> {
        self.logical_range.clone()
    }

    /// Returns the [`DeviceExtent`] backing this logical extent.
    pub fn device_extent(&self) -> DeviceExtent {
        self.device_extent
    }

    /// Returns the optional physical device offset of this extent. If None, this extent is sparse.
    pub fn device_offset(&self) -> Option<u64> {
        match self.device_extent {
            DeviceExtent::Sparse => None,
            DeviceExtent::Block(offset) | DeviceExtent::InlineTail(offset) => Some(offset),
        }
    }

    /// Returns true if this extent is sparse (unbacked by physical storage).
    pub fn is_sparse(&self) -> bool {
        matches!(self.device_extent, DeviceExtent::Sparse)
    }

    /// Returns the logical length of this extent in bytes.
    pub fn len(&self) -> u64 {
        self.logical_range.end - self.logical_range.start
    }

    /// Creates a new `Extent`.
    ///
    /// # Panics
    ///
    /// Panics if `logical_range.start` or `logical_range.end` is not a multiple of
    /// `BLOCK_SIZE` (4096 bytes), if `logical_range.start > logical_range.end`, or if an
    /// `InlineTail` extent is not a single block.
    pub fn new(logical_range: Range<u64>, device_extent: impl Into<DeviceExtent>) -> Self {
        Self::try_new(logical_range, device_extent).unwrap()
    }

    /// Creates a new `Extent`, returning an `Error` if the alignment or length is invalid.
    pub fn try_new(
        logical_range: Range<u64>,
        device_extent: impl Into<DeviceExtent>,
    ) -> Result<Self, Error> {
        let device_extent = device_extent.into();
        ensure!(
            logical_range.start % BLOCK_SIZE == 0 && logical_range.end % BLOCK_SIZE == 0,
            "logical_range boundaries must be a multiple of BLOCK_SIZE (4096 bytes), got {:?}",
            logical_range
        );
        ensure!(
            logical_range.start <= logical_range.end,
            "logical_range.start must be <= logical_range.end, got {:?}",
            logical_range
        );
        let len = logical_range.end - logical_range.start;
        match device_extent {
            DeviceExtent::Sparse => {}
            DeviceExtent::Block(dev_offset) => {
                ensure!(
                    dev_offset.checked_add(len).is_some(),
                    "device_offset + extent length overflows u64"
                );
            }
            DeviceExtent::InlineTail(dev_offset) => {
                ensure!(
                    len == BLOCK_SIZE,
                    "Inline tail extent must be exactly 1 block ({BLOCK_SIZE} bytes), got {len}"
                );
                ensure!(
                    dev_offset.checked_add(BLOCK_SIZE).is_some(),
                    "device_offset + BLOCK_SIZE overflows u64"
                );
            }
        }
        Ok(Self { logical_range, device_extent })
    }
}

/// Compact in-memory representation of a single extent boundary (16 bytes).
/// By storing the ending logical offset (`end_logical_offset`), the start of extent `i`
/// is `0` for `i == 0` or `entries[i - 1].end_logical_offset` for `i > 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExtentEntry {
    end_logical_offset: u64,
    device_offset: u64, // u64::MAX sentinel indicates a SPARSE (unbacked) extent.
}

impl ExtentEntry {
    const SPARSE_DEVICE_OFFSET: u64 = u64::MAX;

    fn is_sparse(&self) -> bool {
        self.device_offset == Self::SPARSE_DEVICE_OFFSET
    }
}

// Inline storage avoids heap allocations for the common case of files with at most 4 extents.
const INLINE_EXTENT_CAPACITY: usize = 4;

// Stack chunk size (512 bytes) for bulk streaming extent serialization/deserialization without
// intermediate heap `Vec<u64>` allocations.
const EXTENT_CHUNK_LEN: usize = 64;

fn extent_entries_serialized_size(base_device_offset: u64, len: usize) -> u64 {
    if len == 0 {
        0usize.serialized_size()
    } else {
        len.serialized_size()
            + base_device_offset.serialized_size()
            + (len as u64) * (std::mem::size_of::<u64>() as u64)
    }
}

fn serialize_extent_entries<W: Writer>(
    base_device_offset: u64,
    entries: &[ExtentEntry],
    writer: &mut W,
) -> Result<(), SerializeError> {
    entries.len().serialize_into(writer)?;
    if entries.is_empty() {
        return Ok(());
    }
    base_device_offset.serialize_into(writer)?;
    let mut buf = [0u64; EXTENT_CHUNK_LEN];
    let mut iter = encode_entries(base_device_offset, entries);
    loop {
        let mut count = 0;
        for slot in &mut buf {
            let Some(word) = iter.next() else {
                break;
            };
            *slot = word.to_le();
            count += 1;
        }
        if count == 0 {
            break;
        }
        writer.write_bytes(buf[..count].as_bytes())?;
    }
    Ok(())
}

fn decode_extent_word(
    val: u64,
    base_device_offset: u64,
    current_logical_offset: &mut u64,
    has_sparse: &mut bool,
) -> Result<ExtentEntry, DeserializeError> {
    let kind = val & TYPE_MASK;
    if kind == REGULAR {
        let length_blocks = ((val & !TYPE_MASK) >> 32) as u64;
        let target_block = (val & 0xffff_ffff) as u64;
        let length_bytes =
            length_blocks.checked_mul(BLOCK_SIZE).ok_or(DeserializeError::Overflow)?;
        *current_logical_offset =
            current_logical_offset.checked_add(length_bytes).ok_or(DeserializeError::Overflow)?;
        let rel_bytes = target_block.checked_mul(BLOCK_SIZE).ok_or(DeserializeError::Overflow)?;
        let device_offset =
            base_device_offset.checked_add(rel_bytes).ok_or(DeserializeError::Overflow)?;
        if device_offset == ExtentEntry::SPARSE_DEVICE_OFFSET
            || device_offset.checked_add(length_bytes).is_none()
        {
            return Err(DeserializeError::Overflow);
        }
        Ok(ExtentEntry { end_logical_offset: *current_logical_offset, device_offset })
    } else if kind == INLINE_TAIL {
        let relative_offset = val & !TYPE_MASK;
        if relative_offset % BLOCK_SIZE == 0 || relative_offset > MAX_INLINE_TAIL_OFFSET {
            return Err(DeserializeError::InvalidEnumTag);
        }
        *current_logical_offset =
            current_logical_offset.checked_add(BLOCK_SIZE).ok_or(DeserializeError::Overflow)?;
        let device_offset =
            base_device_offset.checked_add(relative_offset).ok_or(DeserializeError::Overflow)?;
        if device_offset == ExtentEntry::SPARSE_DEVICE_OFFSET
            || device_offset.checked_add(BLOCK_SIZE).is_none()
        {
            return Err(DeserializeError::Overflow);
        }
        Ok(ExtentEntry { end_logical_offset: *current_logical_offset, device_offset })
    } else if kind == SPARSE {
        let length_blocks = val & !TYPE_MASK;
        let length_bytes =
            length_blocks.checked_mul(BLOCK_SIZE).ok_or(DeserializeError::Overflow)?;
        *has_sparse = true;
        *current_logical_offset =
            current_logical_offset.checked_add(length_bytes).ok_or(DeserializeError::Overflow)?;
        Ok(ExtentEntry {
            end_logical_offset: *current_logical_offset,
            device_offset: ExtentEntry::SPARSE_DEVICE_OFFSET,
        })
    } else {
        Err(DeserializeError::InvalidEnumTag)
    }
}

fn deserialize_extents<R: Reader>(reader: &mut R) -> Result<Extents, DeserializeError> {
    let count = usize::deserialize_from(reader)?;
    if count == 0 {
        return Ok(Extents::default());
    }
    let byte_len =
        count.checked_mul(std::mem::size_of::<u64>()).ok_or(DeserializeError::UnexpectedEof)?;
    let base_device_offset = u64::deserialize_from(reader)?;
    if byte_len > reader.remaining() {
        return Err(DeserializeError::UnexpectedEof);
    }
    let mut entries = Vec::with_capacity(count);
    let mut current_logical_offset = 0u64;
    let mut has_sparse = false;
    let mut buf = [MaybeUninit::<u8>::uninit(); EXTENT_CHUNK_LEN * std::mem::size_of::<u64>()];
    let mut remaining = count;
    while remaining > 0 {
        let chunk_len = remaining.min(EXTENT_CHUNK_LEN);
        let chunk_bytes = chunk_len * std::mem::size_of::<u64>();
        reader.read_bytes_uninit(&mut buf[..chunk_bytes])?;
        // SAFETY: `Reader::read_bytes_uninit` guarantees all `chunk_bytes` bytes of
        // `buf[..chunk_bytes]` are initialized on `Ok(())`.
        let init_bytes =
            unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), chunk_bytes) };
        for word_bytes in init_bytes.chunks_exact(std::mem::size_of::<u64>()) {
            let val = u64::from_le_bytes(word_bytes.try_into().unwrap());
            entries.push(decode_extent_word(
                val,
                base_device_offset,
                &mut current_logical_offset,
                &mut has_sparse,
            )?);
        }
        remaining -= chunk_len;
    }
    Ok(Extents { base_device_offset, entries: entries.into_boxed_slice(), has_sparse })
}

/// Borrowed view over validated, coalesced extent entries for zero-copy serialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtentsRef<'a> {
    base_device_offset: u64,
    entries: &'a [ExtentEntry],
}

impl<'a> ExtentsRef<'a> {
    /// Empty extent view covering 0 bytes.
    pub const EMPTY: Self = Self { base_device_offset: 0, entries: &[] };
}

impl FxfsSerialization for ExtentsRef<'_> {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        serialize_extent_entries(self.base_device_offset, self.entries, writer)
    }

    fn deserialize_from<R: Reader>(_reader: &mut R) -> Result<Self, DeserializeError> {
        // `ExtentsRef` is a serialize-only borrowed view; deserialize into `Extents`.
        Err(DeserializeError::SkippedVariant)
    }

    fn serialized_size(&self) -> u64 {
        extent_entries_serialized_size(self.base_device_offset, self.entries.len())
    }

    fn fingerprint() -> String {
        Extents::fingerprint()
    }
}

fn encode_entries<'a>(
    base_device_offset: u64,
    entries: &'a [ExtentEntry],
) -> impl Iterator<Item = u64> + 'a {
    let mut prev_logical = 0u64;
    entries.iter().map(move |entry| {
        let length_blocks = (entry.end_logical_offset - prev_logical) / BLOCK_SIZE;
        prev_logical = entry.end_logical_offset;
        if entry.is_sparse() {
            encode_sparse(length_blocks)
        } else {
            let relative_offset = entry.device_offset - base_device_offset;
            if relative_offset % BLOCK_SIZE != 0 {
                encode_inline_tail(relative_offset)
            } else {
                let target_block = (relative_offset / BLOCK_SIZE) as u32;
                encode_regular(length_blocks as u32, target_block)
            }
        }
    })
}

fn entry_at(base_device_offset: u64, entries: &[ExtentEntry], idx: usize) -> Extent {
    let entry = &entries[idx];
    let start_logical = if idx == 0 { 0 } else { entries[idx - 1].end_logical_offset };
    let end_logical = entry.end_logical_offset;
    let device_extent = if entry.is_sparse() {
        DeviceExtent::Sparse
    } else if (entry.device_offset - base_device_offset) % BLOCK_SIZE != 0 {
        DeviceExtent::InlineTail(entry.device_offset)
    } else {
        DeviceExtent::Block(entry.device_offset)
    };
    Extent { logical_range: start_logical..end_logical, device_extent }
}

/// Incremental builder for validated, coalesced [`Extents`] that keeps up to 4 entries inline
/// before spilling to the heap and can encode descriptors directly without allocating an
/// intermediate [`Extents`] container.
#[derive(Debug, Clone)]
pub struct ExtentsBuilder {
    base_device_offset: u64,
    entries: SmallVec<[ExtentEntry; INLINE_EXTENT_CAPACITY]>,
    has_sparse: bool,
}

impl ExtentsBuilder {
    /// Creates an empty `ExtentsBuilder` relative to `base_device_offset`.
    pub fn new(base_device_offset: u64) -> Self {
        Self { base_device_offset, entries: SmallVec::new(), has_sparse: false }
    }

    /// Creates an empty `ExtentsBuilder` pre-sized for `capacity` entries.
    pub fn with_capacity(base_device_offset: u64, capacity: usize) -> Self {
        Self { base_device_offset, entries: SmallVec::with_capacity(capacity), has_sparse: false }
    }

    /// Returns the number of encoded extent entries accumulated so far.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no extent entries have been pushed yet.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the total logical length in bytes covered so far.
    pub fn logical_len(&self) -> u64 {
        self.entries.last().map_or(0, |e| e.end_logical_offset)
    }

    /// Validates and appends `extent`, coalescing physically contiguous `Block` extents (up to
    /// `MAX_REGULAR_EXTENT_BLOCKS`) and adjacent `Sparse` extents (up to
    /// `MAX_SPARSE_EXTENT_BLOCKS`). Leaves `self` unchanged if validation fails.
    pub fn push(&mut self, extent: &Extent) -> Result<(), Error> {
        let mut current_logical_offset = self.logical_len();
        ensure!(
            extent.logical_range.start == current_logical_offset,
            "Extents must be contiguous and start at 0: expected start {}, got {}",
            current_logical_offset,
            extent.logical_range.start
        );
        ensure!(
            extent.logical_range.start < extent.logical_range.end,
            "Extent logical range must be non-empty, got {:?}",
            extent.logical_range
        );
        ensure!(
            extent.logical_range.start % BLOCK_SIZE == 0
                && extent.logical_range.end % BLOCK_SIZE == 0,
            "logical_range boundaries must be a multiple of BLOCK_SIZE ({BLOCK_SIZE} bytes), \
             got {:?}",
            extent.logical_range
        );
        let slice = self.entries.as_slice();
        let prev_start_logical =
            if slice.len() >= 2 { slice[slice.len() - 2].end_logical_offset } else { 0 };
        let prev_len = current_logical_offset - prev_start_logical;
        let prev_blocks = prev_len / BLOCK_SIZE;
        let length_blocks = extent.len() / BLOCK_SIZE;

        match extent.device_extent {
            DeviceExtent::InlineTail(dev_offset) => {
                ensure!(
                    dev_offset >= self.base_device_offset,
                    "device_offset ({dev_offset}) must be >= base_device_offset ({})",
                    self.base_device_offset
                );
                ensure!(
                    length_blocks == 1,
                    "Inline tail extent must be exactly 1 block ({BLOCK_SIZE} bytes)"
                );
                let relative_offset = dev_offset - self.base_device_offset;
                ensure!(
                    relative_offset <= MAX_INLINE_TAIL_OFFSET,
                    "Relative device byte offset exceeds 44-bit maximum"
                );
                current_logical_offset += BLOCK_SIZE;
                self.entries.push(ExtentEntry {
                    end_logical_offset: current_logical_offset,
                    device_offset: dev_offset,
                });
            }
            DeviceExtent::Block(dev_offset) => {
                ensure!(
                    dev_offset >= self.base_device_offset,
                    "device_offset ({dev_offset}) must be >= base_device_offset ({})",
                    self.base_device_offset
                );
                let relative_offset = dev_offset - self.base_device_offset;
                ensure!(
                    relative_offset % BLOCK_SIZE == 0,
                    "Relative device offset ({dev_offset} - {} = \
                     {relative_offset}) must be a multiple of BLOCK_SIZE ({BLOCK_SIZE} bytes)",
                    self.base_device_offset
                );
                dev_offset
                    .checked_add(extent.len())
                    .ok_or_else(|| anyhow!("device_offset + extent length overflows u64"))?;

                let merge_blocks = if prev_blocks < MAX_REGULAR_EXTENT_BLOCKS
                    && let Some(last) = slice.last()
                    && !last.is_sparse()
                    && (last.device_offset - self.base_device_offset) % BLOCK_SIZE == 0
                    && last.device_offset.checked_add(prev_len) == Some(dev_offset)
                {
                    std::cmp::min(length_blocks, MAX_REGULAR_EXTENT_BLOCKS - prev_blocks)
                } else {
                    0
                };

                // Validate the last emitted chunk's `target_block` before mutating `self` so a
                // failing `push` leaves the builder unmodified.
                let after_merge_blocks = length_blocks - merge_blocks;
                if after_merge_blocks > 0 {
                    let start_block = relative_offset / BLOCK_SIZE;
                    let trailing_chunks = (after_merge_blocks - 1) / MAX_REGULAR_EXTENT_BLOCKS;
                    let last_target_block =
                        start_block + merge_blocks + trailing_chunks * MAX_REGULAR_EXTENT_BLOCKS;
                    ensure!(
                        last_target_block <= u32::MAX as u64,
                        "Relative device offset block index exceeds u32::MAX"
                    );
                }

                let mut remaining_blocks = length_blocks;
                let mut current_dev_offset = dev_offset;
                if merge_blocks > 0 {
                    let merge_bytes = merge_blocks * BLOCK_SIZE;
                    current_logical_offset += merge_bytes;
                    current_dev_offset += merge_bytes;
                    self.entries
                        .last_mut()
                        .expect("merge_blocks > 0 implies non-empty entries")
                        .end_logical_offset = current_logical_offset;
                    remaining_blocks -= merge_blocks;
                }
                while remaining_blocks > 0 {
                    let entry_blocks = std::cmp::min(remaining_blocks, MAX_REGULAR_EXTENT_BLOCKS);
                    let entry_bytes = entry_blocks * BLOCK_SIZE;
                    current_logical_offset += entry_bytes;
                    self.entries.push(ExtentEntry {
                        end_logical_offset: current_logical_offset,
                        device_offset: current_dev_offset,
                    });
                    current_dev_offset += entry_bytes;
                    remaining_blocks -= entry_blocks;
                }
            }
            DeviceExtent::Sparse => {
                self.has_sparse = true;
                let mut remaining_blocks = length_blocks;
                if prev_blocks < MAX_SPARSE_EXTENT_BLOCKS
                    && let Some(last) = self.entries.last_mut()
                    && last.is_sparse()
                {
                    let merge_blocks =
                        std::cmp::min(remaining_blocks, MAX_SPARSE_EXTENT_BLOCKS - prev_blocks);
                    let merge_bytes = merge_blocks * BLOCK_SIZE;
                    current_logical_offset += merge_bytes;
                    last.end_logical_offset = current_logical_offset;
                    remaining_blocks -= merge_blocks;
                }
                while remaining_blocks > 0 {
                    let entry_blocks = std::cmp::min(remaining_blocks, MAX_SPARSE_EXTENT_BLOCKS);
                    let entry_bytes = entry_blocks * BLOCK_SIZE;
                    current_logical_offset += entry_bytes;
                    self.entries.push(ExtentEntry {
                        end_logical_offset: current_logical_offset,
                        device_offset: ExtentEntry::SPARSE_DEVICE_OFFSET,
                    });
                    remaining_blocks -= entry_blocks;
                }
            }
        }
        Ok(())
    }

    /// Returns a borrowed view of the accumulated extents for zero-copy serialization.
    pub fn as_ref(&self) -> ExtentsRef<'_> {
        ExtentsRef {
            base_device_offset: if self.entries.is_empty() { 0 } else { self.base_device_offset },
            entries: self.entries.as_slice(),
        }
    }

    /// Encodes the accumulated extents into 64-bit mapping descriptors relative to
    /// `base_device_offset`.
    pub fn encode(&self) -> impl Iterator<Item = u64> + '_ {
        encode_entries(self.base_device_offset, self.entries.as_slice())
    }

    /// Iterates over all accumulated extents in logical order.
    pub fn iter(&self) -> impl Iterator<Item = Extent> + '_ {
        let base_device_offset = self.base_device_offset;
        let entries = self.entries.as_slice();
        (0..entries.len()).map(move |i| entry_at(base_device_offset, entries, i))
    }

    /// Finalizes this builder into an immutable [`Extents`] container.
    pub fn build(self) -> Extents {
        let base_device_offset = if self.entries.is_empty() { 0 } else { self.base_device_offset };
        Extents {
            base_device_offset,
            entries: self.entries.into_boxed_slice(),
            has_sparse: self.has_sparse,
        }
    }
}

fn encode_regular(length_blocks: u32, target_block: u32) -> u64 {
    REGULAR | ((length_blocks as u64 & MAX_REGULAR_EXTENT_BLOCKS) << 32) | (target_block as u64)
}

fn encode_inline_tail(relative_offset: u64) -> u64 {
    INLINE_TAIL | (relative_offset & MAX_INLINE_TAIL_OFFSET)
}

fn encode_sparse(length_blocks: u64) -> u64 {
    SPARSE | (length_blocks & !TYPE_MASK)
}

/// An iterator over a subset of `Extent`s in an `Extents` container.
#[derive(Debug, Clone)]
pub struct ExtentsIterator<'a> {
    extents: &'a Extents,
    index: usize,
}

impl<'a> Iterator for ExtentsIterator<'a> {
    type Item = Extent;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index < self.extents.entries.len() {
            let res = self.extents.entry_to_result(self.index);
            self.index += 1;
            Some(res)
        } else {
            None
        }
    }
}

/// Container for active mappings associated with a session.
/// Extents are stored in compact form (`ExtentEntry`, 16 bytes) in a boxed slice
/// sorted by ascending `end_logical_offset` to support clean O(log N) binary search lookups.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Extents {
    base_device_offset: u64,
    entries: Box<[ExtentEntry]>,
    has_sparse: bool,
}

impl Extents {
    /// Returns the base device offset of this container.
    pub fn base_device_offset(&self) -> u64 {
        self.base_device_offset
    }

    /// Returns whether this container includes at least one sparse (unbacked) extent.
    pub fn has_sparse(&self) -> bool {
        self.has_sparse
    }

    /// Returns the number of encoded extent entries in this container.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true if this container has no extent entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the total logical length in bytes covered by this container (`O(1)`).
    pub fn logical_len(&self) -> u64 {
        self.entries.last().map_or(0, |e| e.end_logical_offset)
    }

    /// Creates an `Extents` container from an iterator of `Extent`s, returning an `Error`
    /// if validation fails.
    ///
    /// Adjacent `Block` extents that are physically contiguous on the device (up to
    /// `MAX_REGULAR_EXTENT_BLOCKS`) and adjacent `Sparse` extents (up to
    /// `MAX_SPARSE_EXTENT_BLOCKS`) are merged into single entries.
    pub fn try_new(
        extents: impl IntoIterator<Item = impl Borrow<Extent>>,
        base_device_offset: u64,
    ) -> Result<Self, Error> {
        let iter = extents.into_iter();
        let (lower_bound, _) = iter.size_hint();
        let mut builder = ExtentsBuilder::with_capacity(base_device_offset, lower_bound);
        for extent in iter {
            builder.push(extent.borrow())?;
        }
        Ok(builder.build())
    }

    /// Returns a borrowed view of these extents for zero-copy serialization.
    pub fn as_ref(&self) -> ExtentsRef<'_> {
        ExtentsRef { base_device_offset: self.base_device_offset, entries: &self.entries }
    }

    /// Encodes this `Extents` container into 64-bit mapping descriptors relative to its base
    /// device offset.
    pub fn encode(&self) -> impl Iterator<Item = u64> + '_ {
        encode_entries(self.base_device_offset, &self.entries)
    }

    /// Encodes an `Extents` container into 64-bit mapping descriptors.
    pub fn encode_extents(extents: &Extents) -> impl Iterator<Item = u64> + '_ {
        extents.encode()
    }

    /// Encodes an `Extents` container into 64-bit mapping descriptors relative to its base
    /// device offset.
    pub fn encode_extents_with_base_offset(extents: &Extents) -> impl Iterator<Item = u64> + '_ {
        extents.encode()
    }

    /// Decodes a sequence of 64-bit mapping descriptors into a compact `Extents` container,
    /// offsetting regular extents by `base_device_offset`.
    /// Returns `None` if an unknown mapping descriptor type is encountered or if an arithmetic
    /// overflow occurs while decoding.
    pub fn from_encoded(
        encoded: impl IntoIterator<Item = u64>,
        base_device_offset: u64,
    ) -> Option<Self> {
        let iter = encoded.into_iter();
        let (lower_bound, _) = iter.size_hint();
        let mut entries = Vec::with_capacity(lower_bound);
        let mut current_logical_offset = 0u64;
        let mut has_sparse = false;

        for val in iter {
            entries.push(
                decode_extent_word(
                    val,
                    base_device_offset,
                    &mut current_logical_offset,
                    &mut has_sparse,
                )
                .ok()?,
            );
        }

        let base_device_offset = if entries.is_empty() { 0 } else { base_device_offset };
        Some(Self { base_device_offset, entries: entries.into_boxed_slice(), has_sparse })
    }

    /// Returns an iterator over all extents whose logical range ends after `start_offset`,
    /// jumping directly to the first overlapping extent in O(log N) time via binary search.
    pub fn iter_extents(&self, start_offset: u64) -> ExtentsIterator<'_> {
        let index = self.entries.partition_point(|e| e.end_logical_offset <= start_offset);
        ExtentsIterator { extents: self, index }
    }

    /// Maps a logical byte offset to the corresponding `Extent` in O(log N) time
    /// using binary search, translating logical and physical ranges to start at `offset`.
    ///
    /// # Panics
    ///
    /// Panics if `offset` is not a multiple of `BLOCK_SIZE` (4096 bytes).
    pub fn map(&self, offset: u64) -> Option<Extent> {
        assert!(
            offset % BLOCK_SIZE == 0,
            "offset must be a multiple of BLOCK_SIZE (4096 bytes), got {offset}"
        );
        let idx = self.entries.partition_point(|e| e.end_logical_offset <= offset);
        if idx >= self.entries.len() {
            return None;
        }

        let entry = &self.entries[idx];
        let start_logical = self.entry_start_offset(idx);
        let end_logical = entry.end_logical_offset;

        let offset_within = offset.checked_sub(start_logical)?;
        let device_extent = if entry.is_sparse() {
            DeviceExtent::Sparse
        } else {
            let dev_offset = entry.device_offset.checked_add(offset_within)?;
            if (dev_offset - self.base_device_offset) % BLOCK_SIZE != 0 {
                DeviceExtent::InlineTail(dev_offset)
            } else {
                DeviceExtent::Block(dev_offset)
            }
        };

        Some(Extent { logical_range: offset..end_logical, device_extent })
    }

    /// Returns all mappings as full `Extent` structs.
    pub fn mappings(&self) -> Vec<Extent> {
        (0..self.entries.len()).map(|i| self.entry_to_result(i)).collect()
    }

    fn entry_start_offset(&self, idx: usize) -> u64 {
        if idx == 0 { 0 } else { self.entries[idx - 1].end_logical_offset }
    }

    fn entry_to_result(&self, idx: usize) -> Extent {
        entry_at(self.base_device_offset, &self.entries, idx)
    }
}

impl FxfsSerialization for Extents {
    const SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds =
        SerializedSizeBounds::unbounded(usize::SERIALIZED_SIZE_BOUNDS.min());

    fn serialize_into<W: Writer>(&self, writer: &mut W) -> Result<(), SerializeError> {
        serialize_extent_entries(self.base_device_offset, &self.entries, writer)
    }

    fn deserialize_from<R: Reader>(reader: &mut R) -> Result<Self, DeserializeError> {
        deserialize_extents(reader)
    }

    fn serialized_size(&self) -> u64 {
        extent_entries_serialized_size(self.base_device_offset, self.entries.len())
    }

    fn fingerprint() -> String {
        "Extents".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_decode_regular() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(4 * BLOCK_SIZE), Some(10 * BLOCK_SIZE)),
                Extent::new((4 * BLOCK_SIZE)..(6 * BLOCK_SIZE), Some(100 * BLOCK_SIZE)),
            ],
            0,
        )
        .unwrap();
        let encoded = Extents::encode_extents(&extents);
        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");

        let decoded = extents_container.mappings();
        assert_eq!(decoded.len(), 2);

        assert_eq!(decoded[0].logical_range, 0..(4 * BLOCK_SIZE));
        assert_eq!(decoded[0].device_offset(), Some(10 * BLOCK_SIZE));

        assert_eq!(decoded[1].logical_range, (4 * BLOCK_SIZE)..(6 * BLOCK_SIZE));
        assert_eq!(decoded[1].device_offset(), Some(100 * BLOCK_SIZE));
    }

    #[test]
    fn test_encode_decode_sparse() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(2 * BLOCK_SIZE), Some(50 * BLOCK_SIZE)),
                Extent::new((2 * BLOCK_SIZE)..(5 * BLOCK_SIZE), None),
                Extent::new((5 * BLOCK_SIZE)..(6 * BLOCK_SIZE), Some(200 * BLOCK_SIZE)),
            ],
            0,
        )
        .unwrap();
        let encoded = Extents::encode_extents(&extents);
        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");

        let decoded = extents_container.mappings();
        assert_eq!(decoded.len(), 3);

        assert_eq!(decoded[0].logical_range, 0..(2 * BLOCK_SIZE));
        assert_eq!(decoded[0].device_offset(), Some(50 * BLOCK_SIZE));

        assert_eq!(decoded[1].logical_range, (2 * BLOCK_SIZE)..(5 * BLOCK_SIZE));
        assert_eq!(decoded[1].device_offset(), None);

        assert_eq!(decoded[2].logical_range, (5 * BLOCK_SIZE)..(6 * BLOCK_SIZE));
        assert_eq!(decoded[2].device_offset(), Some(200 * BLOCK_SIZE));
    }

    #[test]
    fn test_encode_decode_non_aligned_start() {
        let base_device_offset = 17408u64; // e.g. LBA 34 on 512-byte sector disk
        let extents = Extents::try_new(
            [
                Extent::new(0..(4 * BLOCK_SIZE), Some(base_device_offset)),
                Extent::new(
                    (4 * BLOCK_SIZE)..(6 * BLOCK_SIZE),
                    Some(base_device_offset + 100 * BLOCK_SIZE),
                ),
            ],
            base_device_offset,
        )
        .unwrap();
        let encoded = Extents::encode_extents_with_base_offset(&extents);
        let extents_container =
            Extents::from_encoded(encoded, base_device_offset).expect("from_encoded failed");

        let decoded = extents_container.mappings();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].logical_range, 0..(4 * BLOCK_SIZE));
        assert_eq!(decoded[0].device_offset(), Some(base_device_offset));
        assert_eq!(decoded[1].logical_range, (4 * BLOCK_SIZE)..(6 * BLOCK_SIZE));
        assert_eq!(decoded[1].device_offset(), Some(base_device_offset + 100 * BLOCK_SIZE));

        let mapped = extents_container.map(0).expect("should map at 0");
        assert_eq!(mapped.device_offset(), Some(base_device_offset));

        let mapped_next = extents_container.map(4 * BLOCK_SIZE).expect("should map next");
        assert_eq!(mapped_next.device_offset(), Some(base_device_offset + 100 * BLOCK_SIZE));
    }

    #[test]
    fn test_extents_validation_relative_offset_unaligned_fails() {
        let base_device_offset = 17408u64;
        // 17408 + 500 is not aligned to BLOCK_SIZE relative to base_device_offset
        let result = Extents::try_new(
            [Extent::new(0..BLOCK_SIZE, Some(base_device_offset + 500))],
            base_device_offset,
        );
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("Relative device offset"),
            "Error should mention relative device offset"
        );
    }

    #[test]
    fn test_extents_validation_device_offset_smaller_than_base_fails() {
        let base_device_offset = 17408u64;
        let result = Extents::try_new([Extent::new(0..BLOCK_SIZE, Some(0))], base_device_offset);
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("must be >= base_device_offset"),
            "Error should mention dev_offset >= base_device_offset"
        );
    }

    #[test]
    fn test_extents_validation_non_contiguous_logical_fails() {
        let result = Extents::try_new(
            [
                Extent::new(0..BLOCK_SIZE, Some(0)),
                Extent::new((2 * BLOCK_SIZE)..(3 * BLOCK_SIZE), Some(BLOCK_SIZE)),
            ],
            0,
        );
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("must be contiguous and start at 0"),
            "Error should mention non-contiguous start"
        );
    }

    #[test]
    fn test_binary_search_map_logical_offset() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(10 * BLOCK_SIZE), Some(100 * BLOCK_SIZE)),
                Extent::new((10 * BLOCK_SIZE)..(20 * BLOCK_SIZE), Some(200 * BLOCK_SIZE)),
                Extent::new((20 * BLOCK_SIZE)..(30 * BLOCK_SIZE), Some(300 * BLOCK_SIZE)),
            ],
            0,
        )
        .unwrap();
        let encoded = Extents::encode_extents(&extents);
        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");

        let mapped = extents_container.map(0).expect("should map at offset 0");
        assert_eq!(mapped.logical_range, 0..(10 * BLOCK_SIZE));
        assert_eq!(mapped.device_offset(), Some(100 * BLOCK_SIZE));

        let mapped_mid = extents_container
            .map(12 * BLOCK_SIZE)
            .expect("should map inside second extent via binary search");
        assert_eq!(mapped_mid.logical_range, (12 * BLOCK_SIZE)..(20 * BLOCK_SIZE));
        assert_eq!(mapped_mid.device_offset(), Some(202 * BLOCK_SIZE));
    }

    #[test]
    fn test_map_out_of_bounds() {
        let extents =
            Extents::try_new([Extent::new(0..(2 * BLOCK_SIZE), Some(10 * BLOCK_SIZE))], 0).unwrap();
        let encoded = Extents::encode_extents(&extents);
        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");

        assert!(extents_container.map(2 * BLOCK_SIZE).is_none());
        assert!(extents_container.map(100 * BLOCK_SIZE).is_none());
    }

    #[test]
    fn test_binary_search_iter_extents() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(2 * BLOCK_SIZE), Some(10 * BLOCK_SIZE)),
                Extent::new((2 * BLOCK_SIZE)..(4 * BLOCK_SIZE), Some(20 * BLOCK_SIZE)),
                Extent::new((4 * BLOCK_SIZE)..(6 * BLOCK_SIZE), Some(30 * BLOCK_SIZE)),
            ],
            0,
        )
        .unwrap();
        let encoded = Extents::encode_extents(&extents);
        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");

        let results: Vec<_> = extents_container.iter_extents(3 * BLOCK_SIZE).collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].logical_range, (2 * BLOCK_SIZE)..(4 * BLOCK_SIZE));
        assert_eq!(results[1].logical_range, (4 * BLOCK_SIZE)..(6 * BLOCK_SIZE));
    }

    #[test]
    fn test_exact_boundary_queries() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(10 * BLOCK_SIZE), Some(100 * BLOCK_SIZE)),
                Extent::new((10 * BLOCK_SIZE)..(20 * BLOCK_SIZE), Some(200 * BLOCK_SIZE)),
            ],
            0,
        )
        .unwrap();
        let encoded = Extents::encode_extents(&extents);
        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");

        let mapped = extents_container.map(10 * BLOCK_SIZE).expect("should map at exact boundary");
        assert_eq!(mapped.logical_range, (10 * BLOCK_SIZE)..(20 * BLOCK_SIZE));
        assert_eq!(mapped.device_offset(), Some(200 * BLOCK_SIZE));

        let results: Vec<_> = extents_container.iter_extents(10 * BLOCK_SIZE).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].logical_range, (10 * BLOCK_SIZE)..(20 * BLOCK_SIZE));
    }

    #[test]
    #[should_panic(expected = "multiple of BLOCK_SIZE")]
    fn test_extent_new_unaligned_logical_start_panics() {
        Extent::new(1..(2 * BLOCK_SIZE), Some(10 * BLOCK_SIZE));
    }

    #[test]
    #[should_panic(expected = "multiple of BLOCK_SIZE")]
    fn test_extent_new_unaligned_logical_end_panics() {
        Extent::new(0..(2 * BLOCK_SIZE + 1), Some(10 * BLOCK_SIZE));
    }

    #[test]
    #[should_panic(expected = "multiple of BLOCK_SIZE")]
    fn test_map_unaligned_offset_panics() {
        Extents::default().map(500);
    }

    #[test]
    fn test_iter_extents_unaligned_start_offset() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(10 * BLOCK_SIZE), Some(100 * BLOCK_SIZE)),
                Extent::new((10 * BLOCK_SIZE)..(20 * BLOCK_SIZE), Some(200 * BLOCK_SIZE)),
            ],
            0,
        )
        .unwrap();
        let encoded = Extents::encode_extents(&extents);
        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");
        let results: Vec<_> = extents_container.iter_extents(500).collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].logical_range, 0..(10 * BLOCK_SIZE));
    }

    #[test]
    fn test_encode_decode_large_regular_extent() {
        let entry_bytes = MAX_REGULAR_EXTENT_BLOCKS * BLOCK_SIZE;
        let large_len = 2 * entry_bytes + 5 * BLOCK_SIZE;
        let start_dev = 10 * BLOCK_SIZE;
        let next_len = 3 * BLOCK_SIZE;
        let next_dev = 50 * BLOCK_SIZE;

        let extents = Extents::try_new(
            [
                Extent::new(0..large_len, Some(start_dev)),
                Extent::new(large_len..(large_len + next_len), Some(next_dev)),
            ],
            0,
        )
        .expect("Extents::try_new should split large regular extent");

        let encoded: Vec<u64> = Extents::encode_extents(&extents).collect();
        assert_eq!(encoded.len(), 4);

        let extents_container = Extents::from_encoded(encoded, 0).expect("from_encoded failed");
        assert_eq!(extents_container, extents);

        let decoded = extents_container.mappings();
        assert_eq!(
            decoded,
            vec![
                Extent::new(0..entry_bytes, Some(start_dev)),
                Extent::new(entry_bytes..(2 * entry_bytes), Some(start_dev + entry_bytes)),
                Extent::new((2 * entry_bytes)..large_len, Some(start_dev + 2 * entry_bytes)),
                Extent::new(large_len..(large_len + next_len), Some(next_dev)),
            ]
        );

        let mapped_second_entry =
            extents_container.map(entry_bytes + BLOCK_SIZE).expect("should map in second entry");
        assert_eq!(
            mapped_second_entry.logical_range,
            (entry_bytes + BLOCK_SIZE)..(2 * entry_bytes)
        );
        assert_eq!(mapped_second_entry.device_offset(), Some(start_dev + entry_bytes + BLOCK_SIZE));
    }

    #[test]
    fn test_large_regular_extent_target_block_overflow_errors() {
        let large_len = (MAX_REGULAR_EXTENT_BLOCKS + 1) * BLOCK_SIZE;
        let start_dev = (u32::MAX as u64 - 10) * BLOCK_SIZE;
        let extent = Extent::try_new(0..large_len, Some(start_dev))
            .expect("Extent::try_new should allow large length");
        let result = Extents::try_new([extent], 0);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Relative device offset block index exceeds u32::MAX"),
            "Second split entry exceeding u32::MAX target_block should fail"
        );
    }

    #[test]
    fn test_from_encoded_unknown_kind_returns_none() {
        let unknown_descriptor = 0x40000000_00000000;
        assert!(Extents::from_encoded([unknown_descriptor], 0).is_none());
        let unknown_descriptor_2 = 0xc0000000_00000000;
        assert!(Extents::from_encoded([unknown_descriptor_2], 0).is_none());
    }

    #[test]
    fn test_encode_decode_inline_tail() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(2 * BLOCK_SIZE), DeviceExtent::Block(10 * BLOCK_SIZE)),
                Extent::new(
                    (2 * BLOCK_SIZE)..(3 * BLOCK_SIZE),
                    DeviceExtent::InlineTail(3 * BLOCK_SIZE + 64),
                ),
            ],
            0,
        )
        .unwrap();
        let encoded: Vec<u64> = Extents::encode_extents(&extents).collect();
        assert_eq!(encoded.len(), 2);
        let decoded = Extents::from_encoded(encoded, 0).expect("from_encoded failed");
        assert_eq!(decoded, extents);
        let mapped = decoded.map(2 * BLOCK_SIZE).expect("should map inline tail");
        assert_eq!(mapped.logical_range, (2 * BLOCK_SIZE)..(3 * BLOCK_SIZE));
        assert_eq!(mapped.device_extent(), DeviceExtent::InlineTail(3 * BLOCK_SIZE + 64));
        assert_eq!(mapped.device_offset(), Some(3 * BLOCK_SIZE + 64));
    }

    #[test]
    fn test_merge_contiguous_regular_extents() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(3 * BLOCK_SIZE), Some(10 * BLOCK_SIZE)),
                Extent::new((3 * BLOCK_SIZE)..(7 * BLOCK_SIZE), Some(13 * BLOCK_SIZE)),
                Extent::new((7 * BLOCK_SIZE)..(8 * BLOCK_SIZE), Some(17 * BLOCK_SIZE)),
                Extent::new((8 * BLOCK_SIZE)..(10 * BLOCK_SIZE), Some(50 * BLOCK_SIZE)),
                Extent::new((10 * BLOCK_SIZE)..(13 * BLOCK_SIZE), Some(52 * BLOCK_SIZE)),
            ],
            0,
        )
        .unwrap();

        assert_eq!(extents.len(), 2);
        assert_eq!(
            extents.mappings(),
            vec![
                Extent::new(0..(8 * BLOCK_SIZE), Some(10 * BLOCK_SIZE)),
                Extent::new((8 * BLOCK_SIZE)..(13 * BLOCK_SIZE), Some(50 * BLOCK_SIZE)),
            ]
        );

        let encoded: Vec<u64> = Extents::encode_extents(&extents).collect();
        assert_eq!(encoded.len(), 2);
        let decoded = Extents::from_encoded(encoded, 0).expect("from_encoded failed");
        assert_eq!(decoded, extents);

        let mapped_mid = decoded.map(3 * BLOCK_SIZE).expect("should map merged interior");
        assert_eq!(mapped_mid.logical_range, (3 * BLOCK_SIZE)..(8 * BLOCK_SIZE));
        assert_eq!(mapped_mid.device_offset(), Some(13 * BLOCK_SIZE));

        let mapped_second = decoded.map(11 * BLOCK_SIZE).expect("should map second merged extent");
        assert_eq!(mapped_second.logical_range, (11 * BLOCK_SIZE)..(13 * BLOCK_SIZE));
        assert_eq!(mapped_second.device_offset(), Some(53 * BLOCK_SIZE));
    }

    #[test]
    fn test_merge_contiguous_regular_extents_with_base_offset() {
        let base_device_offset = 17408u64;
        let extents = Extents::try_new(
            [
                Extent::new(0..(2 * BLOCK_SIZE), Some(base_device_offset + 4 * BLOCK_SIZE)),
                Extent::new(
                    (2 * BLOCK_SIZE)..(5 * BLOCK_SIZE),
                    Some(base_device_offset + 6 * BLOCK_SIZE),
                ),
            ],
            base_device_offset,
        )
        .unwrap();

        assert_eq!(extents.len(), 1);
        let encoded: Vec<u64> = Extents::encode_extents_with_base_offset(&extents).collect();
        assert_eq!(encoded.len(), 1);
        let decoded =
            Extents::from_encoded(encoded, base_device_offset).expect("from_encoded failed");
        assert_eq!(
            decoded.mappings(),
            vec![Extent::new(0..(5 * BLOCK_SIZE), Some(base_device_offset + 4 * BLOCK_SIZE))]
        );
    }

    #[test]
    fn test_merge_contiguous_sparse_extents() {
        let extents = Extents::try_new(
            [
                Extent::new(0..(2 * BLOCK_SIZE), None),
                Extent::new((2 * BLOCK_SIZE)..(5 * BLOCK_SIZE), None),
                Extent::new((5 * BLOCK_SIZE)..(6 * BLOCK_SIZE), Some(10 * BLOCK_SIZE)),
                Extent::new((6 * BLOCK_SIZE)..(8 * BLOCK_SIZE), None),
                Extent::new((8 * BLOCK_SIZE)..(9 * BLOCK_SIZE), None),
            ],
            0,
        )
        .unwrap();

        assert_eq!(extents.len(), 3);
        assert_eq!(
            extents.mappings(),
            vec![
                Extent::new(0..(5 * BLOCK_SIZE), None),
                Extent::new((5 * BLOCK_SIZE)..(6 * BLOCK_SIZE), Some(10 * BLOCK_SIZE)),
                Extent::new((6 * BLOCK_SIZE)..(9 * BLOCK_SIZE), None),
            ]
        );
    }

    #[test]
    fn test_inline_tail_not_merged() {
        let extents = Extents::try_new(
            [
                Extent::new(0..BLOCK_SIZE, DeviceExtent::Block(10 * BLOCK_SIZE)),
                Extent::new(
                    BLOCK_SIZE..(2 * BLOCK_SIZE),
                    DeviceExtent::InlineTail(11 * BLOCK_SIZE + 64),
                ),
                Extent::new(
                    (2 * BLOCK_SIZE)..(3 * BLOCK_SIZE),
                    DeviceExtent::Block(12 * BLOCK_SIZE),
                ),
            ],
            0,
        )
        .unwrap();

        assert_eq!(extents.len(), 3);
    }

    #[test]
    fn test_merge_contiguous_regular_extents_splits_at_max_blocks() {
        let entry_bytes = MAX_REGULAR_EXTENT_BLOCKS * BLOCK_SIZE;
        let first_len = entry_bytes - 2 * BLOCK_SIZE;
        let second_len = 5 * BLOCK_SIZE;
        let total_len = first_len + second_len;
        let start_dev = 10 * BLOCK_SIZE;

        let merged = Extents::try_new(
            [
                Extent::new(0..first_len, Some(start_dev)),
                Extent::new(first_len..total_len, Some(start_dev + first_len)),
            ],
            0,
        )
        .unwrap();
        let single = Extents::try_new([Extent::new(0..total_len, Some(start_dev))], 0).unwrap();

        assert_eq!(merged.len(), 2);
        assert_eq!(merged, single);

        // If the overflow chunk's target_block exceeds u32::MAX, merging must still reject it.
        let high_start_dev = (u32::MAX as u64 - 10) * BLOCK_SIZE;
        let result = Extents::try_new(
            [
                Extent::new(0..first_len, Some(high_start_dev)),
                Extent::new(first_len..total_len, Some(high_start_dev + first_len)),
            ],
            0,
        );
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Relative device offset block index exceeds u32::MAX")
        );
    }

    #[test]
    fn test_extents_builder_inline_spill_and_failed_push_preserves_state() {
        let mut builder = ExtentsBuilder::new(0);
        assert!(builder.is_empty());
        assert_eq!(builder.len(), 0);
        assert_eq!(builder.logical_len(), 0);

        // Push 4 discontiguous extents (stays inline).
        let mut all_extents = Vec::new();
        for i in 0..INLINE_EXTENT_CAPACITY as u64 {
            let ext = Extent::new(
                (i * BLOCK_SIZE)..((i + 1) * BLOCK_SIZE),
                Some(((i * 3) + 1) * BLOCK_SIZE),
            );
            builder.push(&ext).expect("inline push failed");
            all_extents.push(ext);
        }
        assert!(!builder.is_empty());
        assert!(!builder.entries.spilled());
        assert_eq!(builder.len(), INLINE_EXTENT_CAPACITY);
        let expected_inline = Extents::try_new(&all_extents, 0).expect("inline Extents::try_new");
        assert_eq!(
            builder.encode().collect::<Vec<_>>(),
            expected_inline.encode().collect::<Vec<_>>()
        );

        // A failing push (gap in logical offset) must leave builder state intact.
        let bad_gap = Extent::new(
            ((INLINE_EXTENT_CAPACITY as u64 + 1) * BLOCK_SIZE)
                ..((INLINE_EXTENT_CAPACITY as u64 + 2) * BLOCK_SIZE),
            Some(100 * BLOCK_SIZE),
        );
        let gap_err = builder.push(&bad_gap).expect_err("gap push should fail");
        assert!(
            gap_err.to_string().contains("Extents must be contiguous"),
            "unexpected gap error: {gap_err}"
        );
        assert_eq!(builder.len(), INLINE_EXTENT_CAPACITY);
        assert_eq!(builder.logical_len(), INLINE_EXTENT_CAPACITY as u64 * BLOCK_SIZE);

        // Push a 5th discontiguous extent to trigger spilling to the heap, then verify
        // `encode()` and `iter()` match `Extents::try_new`.
        let ext5 = Extent::new(
            (INLINE_EXTENT_CAPACITY as u64 * BLOCK_SIZE)
                ..((INLINE_EXTENT_CAPACITY as u64 + 1) * BLOCK_SIZE),
            Some(50 * BLOCK_SIZE),
        );
        builder.push(&ext5).expect("spill push failed");
        all_extents.push(ext5);
        assert!(builder.entries.spilled());
        assert_eq!(builder.len(), INLINE_EXTENT_CAPACITY + 1);

        let expected = Extents::try_new(&all_extents, 0).expect("Extents::try_new failed");
        assert_eq!(builder.encode().collect::<Vec<_>>(), expected.encode().collect::<Vec<_>>());
        assert_eq!(builder.iter().collect::<Vec<_>>(), expected.mappings());
        assert_eq!(builder.build(), expected);

        // Exact-multiple length `MAX_REGULAR_EXTENT_BLOCKS` starting at `target_block == u32::MAX`
        // fits in a single regular descriptor and must be accepted.
        let mut exact_boundary = ExtentsBuilder::new(0);
        let exact_ext = Extent::new(
            0..(MAX_REGULAR_EXTENT_BLOCKS * BLOCK_SIZE),
            Some((u32::MAX as u64) * BLOCK_SIZE),
        );
        exact_boundary.push(&exact_ext).expect("exact u32::MAX boundary extent should succeed");
        assert_eq!(exact_boundary.len(), 1);

        // A failing merge where `second` starts at `u32::MAX - 1` (`<= u32::MAX`) and overflows
        // `u32::MAX` only after adding `merge_blocks = 2` must reject atomically without mutating
        // `first`.
        let first_blocks = MAX_REGULAR_EXTENT_BLOCKS - 2;
        let first_len = first_blocks * BLOCK_SIZE;
        let first_dev_block = (u32::MAX as u64 - 1) - first_blocks;
        let second_start_block = u32::MAX as u64 - 1;
        let second_len = 5 * BLOCK_SIZE;
        let mut atomic_builder = ExtentsBuilder::new(0);
        let first = Extent::new(0..first_len, Some(first_dev_block * BLOCK_SIZE));
        atomic_builder.push(&first).expect("first push failed");
        let second =
            Extent::new(first_len..(first_len + second_len), Some(second_start_block * BLOCK_SIZE));
        let merge_err = atomic_builder.push(&second).expect_err("overflow merge should fail");
        assert!(
            merge_err.to_string().contains("Relative device offset block index exceeds u32::MAX"),
            "unexpected merge error: {merge_err}"
        );
        assert_eq!(atomic_builder.len(), 1);
        assert_eq!(atomic_builder.logical_len(), first_len);
        assert_eq!(atomic_builder.iter().collect::<Vec<_>>(), vec![first]);

        // A multi-chunk split where chunk 0 fits (`<= u32::MAX`) and chunk 1 overflows must roll
        // back atomically without pushing chunk 0.
        let mut split_builder = ExtentsBuilder::new(0);
        let base_ext = Extent::new(0..BLOCK_SIZE, Some(10 * BLOCK_SIZE));
        split_builder.push(&base_ext).expect("base push failed");
        let split_overflow = Extent::new(
            BLOCK_SIZE..(BLOCK_SIZE + (MAX_REGULAR_EXTENT_BLOCKS + 1) * BLOCK_SIZE),
            Some((u32::MAX as u64 - 5) * BLOCK_SIZE),
        );
        let split_err =
            split_builder.push(&split_overflow).expect_err("multi-chunk overflow should fail");
        assert!(
            split_err.to_string().contains("Relative device offset block index exceeds u32::MAX"),
            "unexpected split error: {split_err}"
        );
        assert_eq!(split_builder.len(), 1);
        assert_eq!(split_builder.logical_len(), BLOCK_SIZE);
        assert_eq!(split_builder.iter().collect::<Vec<_>>(), vec![base_ext]);

        // Verify `encode()` and `iter()` with a non-zero, non-block-aligned `base_device_offset`
        // across regular, sparse, and inline-tail extents, decoding independently via
        // `Extents::from_encoded`.
        let base_offset = 17408u64; // 4 * 4096 + 1024 (non-block-aligned)
        let block_ext = Extent::new(0..(2 * BLOCK_SIZE), Some(base_offset + 3 * BLOCK_SIZE));
        let sparse_ext = Extent::new((2 * BLOCK_SIZE)..(3 * BLOCK_SIZE), None);
        let inline_ext = Extent::new(
            (3 * BLOCK_SIZE)..(4 * BLOCK_SIZE),
            DeviceExtent::InlineTail(base_offset + 5 * BLOCK_SIZE + 128),
        );
        let mut offset_builder = ExtentsBuilder::new(base_offset);
        offset_builder.push(&block_ext).expect("push block_ext failed");
        offset_builder.push(&sparse_ext).expect("push sparse_ext failed");
        offset_builder.push(&inline_ext).expect("push inline_ext failed");
        assert_eq!(
            offset_builder.iter().collect::<Vec<_>>(),
            vec![block_ext.clone(), sparse_ext.clone(), inline_ext.clone()]
        );
        let decoded = Extents::from_encoded(offset_builder.encode(), base_offset)
            .expect("from_encoded failed");
        assert_eq!(decoded.mappings(), vec![block_ext, sparse_ext, inline_ext]);
    }

    #[test]
    fn test_extents_wire_deserialization_and_base_offset_errors() {
        use fxfs_serialization::{deserialize_from, serialize_into};

        // Empty extents encode as a single `count = 0` byte without a `base_device_offset`.
        let mut empty_buf = Vec::new();
        serialize_into(&ExtentsRef::EMPTY, &mut empty_buf).expect("serialize empty failed");
        assert_eq!(empty_buf, vec![0]);
        assert_eq!(empty_buf.len() as u64, ExtentsRef::EMPTY.serialized_size());
        assert_eq!(deserialize_from::<Extents, _>(empty_buf.as_slice()), Ok(Extents::default()));

        // Non-empty extents with a non-zero, non-block-aligned `base_device_offset` round-trip
        // with exact serialized size and preserved entries.
        let base_offset = 17408u64;
        let round_trip_extents = Extents::try_new(
            [
                Extent::new(0..(2 * BLOCK_SIZE), Some(base_offset + 3 * BLOCK_SIZE)),
                Extent::new((2 * BLOCK_SIZE)..(3 * BLOCK_SIZE), None),
                Extent::new(
                    (3 * BLOCK_SIZE)..(4 * BLOCK_SIZE),
                    DeviceExtent::InlineTail(base_offset + 5 * BLOCK_SIZE + 128),
                ),
            ],
            base_offset,
        )
        .expect("try_new failed");
        let mut wire_buf = Vec::new();
        serialize_into(&round_trip_extents.as_ref(), &mut wire_buf)
            .expect("serialize extents failed");
        assert_eq!(wire_buf.len() as u64, round_trip_extents.serialized_size());
        assert_eq!(wire_buf.len() as u64, round_trip_extents.as_ref().serialized_size());
        assert_eq!(deserialize_from::<Extents, _>(wire_buf.as_slice()), Ok(round_trip_extents));

        // `ExtentsRef::deserialize_from` always fails with `SkippedVariant`.
        assert_eq!(
            deserialize_from::<ExtentsRef<'_>, _>([0u8].as_slice()),
            Err(DeserializeError::SkippedVariant)
        );

        // `deserialize_extents` rejects `count * size_of::<u64>()` overflow with `UnexpectedEof`.
        let mut overflow_count = Vec::new();
        serialize_into(&usize::MAX, &mut overflow_count).expect("serialize count failed");
        assert_eq!(
            deserialize_from::<Extents, _>(overflow_count.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );

        // `deserialize_extents` rejects missing `base_device_offset` on non-empty count.
        let mut missing_base = Vec::new();
        serialize_into(&1usize, &mut missing_base).expect("serialize count failed");
        assert_eq!(
            deserialize_from::<Extents, _>(missing_base.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );

        // `deserialize_extents` rejects truncated extent word streams with `UnexpectedEof`.
        let mut truncated = Vec::new();
        serialize_into(&2usize, &mut truncated).expect("serialize count failed");
        serialize_into(&0u64, &mut truncated).expect("serialize base failed");
        truncated.extend_from_slice(&encode_regular(1, 0).to_le_bytes());
        assert_eq!(
            deserialize_from::<Extents, _>(truncated.as_slice()),
            Err(DeserializeError::UnexpectedEof)
        );

        // `deserialize_extents` rejects cumulative logical offset overflow in `decode_extent_word`.
        let huge_sparse = SPARSE | (!TYPE_MASK);
        let mut logical_overflow = Vec::new();
        serialize_into(&2usize, &mut logical_overflow).expect("serialize count failed");
        serialize_into(&0u64, &mut logical_overflow).expect("serialize base failed");
        logical_overflow.extend_from_slice(&huge_sparse.to_le_bytes());
        logical_overflow.extend_from_slice(&huge_sparse.to_le_bytes());
        assert_eq!(
            deserialize_from::<Extents, _>(logical_overflow.as_slice()),
            Err(DeserializeError::Overflow)
        );

        // `deserialize_extents` rejects `base_device_offset` overflows, `device_offset + extent_len`
        // overflows, and `SPARSE_DEVICE_OFFSET` (`u64::MAX`) collisions.
        for (bad_base, word) in [
            (u64::MAX, encode_regular(1, 1)),
            (u64::MAX - BLOCK_SIZE + 1, encode_regular(1, 0)),
            (u64::MAX, encode_regular(0, 0)),
            (u64::MAX - BLOCK_SIZE, encode_inline_tail(1)),
        ] {
            let mut bad_buf = Vec::new();
            serialize_into(&1usize, &mut bad_buf).expect("serialize count failed");
            serialize_into(&bad_base, &mut bad_buf).expect("serialize base failed");
            bad_buf.extend_from_slice(&word.to_le_bytes());
            assert_eq!(
                deserialize_from::<Extents, _>(bad_buf.as_slice()),
                Err(DeserializeError::Overflow)
            );
        }

        // Exact `u64::MAX` end boundary succeeds.
        let max_valid_base = u64::MAX - 2 * BLOCK_SIZE;
        let mut valid_max = Vec::new();
        serialize_into(&1usize, &mut valid_max).expect("serialize count failed");
        serialize_into(&max_valid_base, &mut valid_max).expect("serialize base failed");
        valid_max.extend_from_slice(&encode_regular(1, 1).to_le_bytes());
        let decoded_max =
            deserialize_from::<Extents, _>(valid_max.as_slice()).expect("exact max end failed");
        assert_eq!(decoded_max.base_device_offset(), max_valid_base);

        // `from_encoded` enforces the same physical offset and sentinel checks.
        assert!(Extents::from_encoded([encode_regular(1, 0)], u64::MAX - BLOCK_SIZE + 1).is_none());
        assert!(Extents::from_encoded([encode_regular(0, 0)], u64::MAX).is_none());
        assert!(Extents::from_encoded([encode_inline_tail(1)], u64::MAX - BLOCK_SIZE).is_none());
    }
}
