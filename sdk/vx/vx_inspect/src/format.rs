// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fuchsia Inspect VMO Format v2 constants, block headers, sealed typed IDs,
//! and safe byte accessors (`src/lib/diagnostics/inspect/format/rust`).
#![forbid(unsafe_code)]

use core::mem::{align_of, size_of};
use core::num::NonZeroU32;

use vx_core::slice::{read_u64_le, write_u32_le, write_u64_le};
use vx_zx::Status;

/// Fixed 4 KiB compact Inspect VMO size (`MINIMUM_VMO_SIZE_BYTES`).
pub const INSPECT_VMO_SIZE: usize = 4096;

/// Size in bytes of an order-0 Inspect block (`16`).
pub(crate) const MIN_ORDER_SIZE: usize = 16;

/// Shift for order-0 block size (`1 << 4 == 16`).
pub(crate) const MIN_ORDER_SHIFT: usize = 4;

/// Number of Inspect block orders (`0..=7`, from 16 B to 2048 B).
pub(crate) const NUM_ORDERS: usize = 8;

/// Maximum valid block index in a 4 KiB VMO (`4096 / 16 == 256`).
pub(crate) const MAX_BLOCK_INDEX: u32 = (INSPECT_VMO_SIZE / MIN_ORDER_SIZE) as u32;

/// Header size in bytes of every Inspect block (`8`).
pub(crate) const BLOCK_HEADER_BYTES: usize = 8;

/// Size in bytes of the `total_length` prefix in a `STRING_REFERENCE` payload (`4`).
pub(crate) const STRING_REF_LENGTH_BYTES: usize = 4;

/// Magic number for an Inspect VMO header (`"INSP"` little-endian).
pub(crate) const HEADER_MAGIC: u32 = u32::from_le_bytes(*b"INSP");

/// Inspect VMO format version (`2`).
pub(crate) const HEADER_VERSION: u32 = 2;

/// Order of the 32-byte `HEADER` block at index `0` (`1` -> 32 bytes).
pub(crate) const HEADER_ORDER: u8 = 1;

/// Generation counter value indicating a frozen Inspect VMO (`u64::MAX - 1`).
pub(crate) const VMO_FROZEN: u64 = u64::MAX - 1;

/// Byte offset of `generation_count` inside the `HEADER` block (`8`).
pub(crate) const HEADER_GENERATION_OFFSET: usize = 8;

/// Byte offset of `vmo_size` inside the `HEADER` block (`16`).
pub(crate) const HEADER_VMO_SIZE_OFFSET: usize = 16;

/// 4-bit mask extracting a block's order field from bits `[3:0]` of its header.
pub(crate) const BLOCK_ORDER_MASK: u64 = 0x0F;

/// 24-bit mask extracting a block index (`parent`, `name`, `next`, `ref_count`).
pub(crate) const BLOCK_INDEX_MASK: u64 = 0x00FF_FFFF;

/// 28-bit mask extracting the head `EXTENT` index in a `BUFFER_VALUE` payload.
pub(crate) const EXTENT_INDEX_MASK: u64 = 0x0FFF_FFFF;

/// Extract the 8-bit [`BlockType`] tag from bits `[15:8]` of a block header.
#[inline(always)]
pub(crate) const fn block_type_of(hdr: u64) -> u8 {
    ((hdr >> 8) & 0xFF) as u8
}

/// Inspect VMO block types (`inspect_format::BlockType`).
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[allow(dead_code)]
pub(crate) enum BlockType {
    Free = 0,
    Reserved = 1,
    Header = 2,
    NodeValue = 3,
    IntValue = 4,
    UintValue = 5,
    DoubleValue = 6,
    BufferValue = 7,
    Extent = 8,
    Name = 9,
    Tombstone = 10,
    ArrayValue = 11,
    LinkValue = 12,
    BoolValue = 13,
    StringReference = 14,
}

/// Display format flags for `BUFFER_VALUE` blocks (`PropertyFormat`).
#[curry::stable]
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum PropertyFormat {
    String = 0,
    Bytes = 1,
}

/// Sealed typed index of an Inspect `NODE_VALUE` block (`NodeId::ROOT == 0`).
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct NodeId(pub(crate) u32);

impl NodeId {
    /// Implicit root node index (`0`).
    pub const ROOT: Self = Self(0);

    #[inline(always)]
    pub const fn index(self) -> u32 {
        self.0
    }
}

/// Sealed typed non-zero index of an `INT_VALUE` property block.
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct IntPropertyId(pub(crate) NonZeroU32);

impl IntPropertyId {
    #[inline(always)]
    pub const fn index(self) -> u32 {
        self.0.get()
    }
}

/// Sealed typed non-zero index of a `UINT_VALUE` property block.
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct UintPropertyId(pub(crate) NonZeroU32);

impl UintPropertyId {
    #[inline(always)]
    pub const fn index(self) -> u32 {
        self.0.get()
    }
}

/// Sealed typed non-zero index of a `BOOL_VALUE` property block.
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct BoolPropertyId(pub(crate) NonZeroU32);

impl BoolPropertyId {
    #[inline(always)]
    pub const fn index(self) -> u32 {
        self.0.get()
    }
}

/// Sealed typed non-zero index of a `BUFFER_VALUE` (string or byte vector)
/// property block (`Option<BufferPropertyId>` uses `0` as niche -> 4 bytes).
#[curry::stable]
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub struct BufferPropertyId(pub(crate) NonZeroU32);

impl BufferPropertyId {
    #[inline(always)]
    pub const fn index(self) -> u32 {
        self.0.get()
    }
}

const _: () = assert!(size_of::<Option<BufferPropertyId>>() == 4);
const _: () = assert!(align_of::<Option<BufferPropertyId>>() == 4);

/// Compute byte offset for block `index` (`index * 16`).
#[inline(always)]
pub(crate) const fn block_offset(index: u32) -> usize {
    (index as usize) << MIN_ORDER_SHIFT
}

/// Compute total byte size for block `order` (`16 << order`).
#[inline(always)]
pub(crate) const fn order_size(order: u8) -> usize {
    MIN_ORDER_SIZE << (order as usize)
}

/// Compute payload byte capacity for block `order` (`(16 << order) - 8`).
#[inline(always)]
pub(crate) const fn payload_size(order: u8) -> usize {
    order_size(order) - BLOCK_HEADER_BYTES
}

/// Pack the 64-bit header word for the `HEADER` block (`order=1`, `type=Header`,
/// `version=2`, `magic="INSP"`).
#[inline(always)]
pub(crate) const fn pack_inspect_header() -> u64 {
    (HEADER_ORDER as u64)
        | ((BlockType::Header as u64) << 8)
        | ((HEADER_VERSION as u64) << 16)
        | ((HEADER_MAGIC as u64) << 32)
}

/// Pack the 64-bit header word for a `FREE` block.
#[inline(always)]
pub(crate) const fn pack_free_header(order: u8, next_index: u32) -> u64 {
    ((order as u64) & BLOCK_ORDER_MASK) | (((next_index as u64) & BLOCK_INDEX_MASK) << 16)
}

/// Pack the 64-bit header word for a `RESERVED` block.
#[inline(always)]
pub(crate) const fn pack_reserved_header(order: u8) -> u64 {
    ((order as u64) & BLOCK_ORDER_MASK) | ((BlockType::Reserved as u64) << 8)
}

/// Pack the 64-bit header word for any order-0 `*_VALUE` block.
#[inline(always)]
pub(crate) const fn pack_value_header(
    block_type: BlockType,
    parent_index: u32,
    name_index: u32,
) -> u64 {
    ((block_type as u64) << 8)
        | (((parent_index as u64) & BLOCK_INDEX_MASK) << 16)
        | (((name_index as u64) & BLOCK_INDEX_MASK) << 40)
}

/// Pack the 64-bit header word for an `EXTENT` block.
#[inline(always)]
pub(crate) const fn pack_extent_header(order: u8, next_extent: u32) -> u64 {
    ((order as u64) & BLOCK_ORDER_MASK)
        | ((BlockType::Extent as u64) << 8)
        | (((next_extent as u64) & BLOCK_INDEX_MASK) << 16)
}

/// Pack the 64-bit header word for a `STRING_REFERENCE` block.
#[curry::verified]
pub(crate) fn pack_string_ref_header(order: u8, next_extent: u32, ref_count: u32) -> u64 {
    ((order as u64) & BLOCK_ORDER_MASK)
        | ((BlockType::StringReference as u64) << 8)
        | (((next_extent as u64) & BLOCK_INDEX_MASK) << 16)
        | (((ref_count as u64) & BLOCK_INDEX_MASK) << 40)
}

/// Pack the 64-bit payload word for a `BUFFER_VALUE` block.
#[curry::verified]
pub(crate) fn pack_buffer_payload(
    total_len: u32,
    extent_index: u32,
    format: PropertyFormat,
) -> u64 {
    (total_len as u64)
        | (((extent_index as u64) & EXTENT_INDEX_MASK) << 32)
        | (((format as u64) & BLOCK_ORDER_MASK) << 60)
}

/// Read a little-endian `u64` at byte offset `off` in `buf` into `out`
/// (delegating to `vx_core::slice::read_u64_le`).
#[curry::verified]
pub(crate) fn read_u64_into(buf: &[u8], off: usize, out: &mut u64) -> Result<(), Status> {
    let Some(val) = read_u64_le(buf, off) else {
        return Err(Status::OUT_OF_RANGE);
    };
    *out = val;
    Ok(())
}

/// Read a little-endian `u64` at byte offset `off` in `buf`.
#[inline(always)]
pub(crate) fn read_u64_at(buf: &[u8], off: usize) -> Result<u64, Status> {
    let mut val: u64 = 0;
    read_u64_into(buf, off, &mut val)?;
    Ok(val)
}

/// Write a little-endian `u64` at byte offset `off` in `buf`
/// (delegating to `vx_core::slice::write_u64_le`).
#[curry::verified]
pub(crate) fn write_u64_at(buf: &mut [u8], off: usize, val: u64) -> Result<(), Status> {
    if write_u64_le(buf, off, val) { Ok(()) } else { Err(Status::OUT_OF_RANGE) }
}

/// Write a little-endian `u32` at byte offset `off` in `buf`
/// (delegating to `vx_core::slice::write_u32_le`).
#[curry::verified]
pub(crate) fn write_u32_at(buf: &mut [u8], off: usize, val: u32) -> Result<(), Status> {
    if write_u32_le(buf, off, val) { Ok(()) } else { Err(Status::OUT_OF_RANGE) }
}

/// Copy `src` into `buf[off..off + src.len()]` with explicit bounds checks.
#[curry::verified]
pub(crate) fn copy_bytes_at(buf: &mut [u8], off: usize, src: &[u8]) -> Result<(), Status> {
    let end = off.checked_add(src.len()).ok_or(Status::OUT_OF_RANGE)?;
    let dst = buf.get_mut(off..end).ok_or(Status::OUT_OF_RANGE)?;
    dst.copy_from_slice(src);
    Ok(())
}
