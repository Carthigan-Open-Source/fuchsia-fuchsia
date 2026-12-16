// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! High-level Inspect node and property operations (`NODE_VALUE`, `INT_VALUE`,
//! `UINT_VALUE`, `BOOL_VALUE`, `BUFFER_VALUE`) over a 4 KiB buffer.
#![forbid(unsafe_code)]

use core::num::NonZeroU32;

use vx_zx::Status;

use crate::alloc::{
    InspectState, alloc_block, alloc_extent_chain, alloc_string_ref, free_block, free_extent_chain,
    free_string_ref, lock_header, unlock_header,
};
use crate::format::{
    BLOCK_HEADER_BYTES, BLOCK_INDEX_MASK, BlockType, BoolPropertyId, BufferPropertyId,
    EXTENT_INDEX_MASK, IntPropertyId, MAX_BLOCK_INDEX, NodeId, PropertyFormat, UintPropertyId,
    block_offset, block_type_of, pack_buffer_payload, pack_value_header, read_u64_at, write_u64_at,
};

#[inline(always)]
fn check_block_type(buf: &[u8], idx: u32, expected: BlockType) -> Result<u64, Status> {
    if idx < 2 || idx >= MAX_BLOCK_INDEX {
        return Err(Status::INVALID_ARGS);
    }
    let hdr = read_u64_at(buf, block_offset(idx))?;
    if block_type_of(hdr) != expected as u8 {
        return Err(Status::BAD_STATE);
    }
    Ok(hdr)
}

/// Adjust `parent`'s `NODE_VALUE` `child_count` by `delta` (`+1` or `-1`;
/// no-op for `NodeId::ROOT`).
#[curry::verified]
fn bump_parent_children(buf: &mut [u8], parent: NodeId, inc: bool) -> Result<(), Status> {
    if parent == NodeId::ROOT {
        return Ok(());
    }
    let off = block_offset(parent.index()) + BLOCK_HEADER_BYTES;
    let cur = read_u64_at(buf, off)?;
    let next = if inc { cur.saturating_add(1) } else { cur.saturating_sub(1) };
    write_u64_at(buf, off, next)
}

/// Allocate a generic order-0 `*_VALUE` block under `parent` with a fresh
/// `STRING_REFERENCE` name block and initial `payload` word.
#[curry::verified]
fn create_value_block(
    state: &mut InspectState,
    buf: &mut [u8],
    block_type: BlockType,
    parent: NodeId,
    name: &str,
    payload: u64,
) -> Result<u32, Status> {
    lock_header(state, buf)?;
    let res = create_value_block_unlocked(state, buf, block_type, parent, name, payload);
    let _ = unlock_header(state, buf);
    res
}

#[curry::verified]
fn alloc_named_order0_block(
    state: &mut InspectState,
    buf: &mut [u8],
    name: &str,
    out_name_idx: &mut u32,
) -> Result<u32, Status> {
    let name_idx = alloc_string_ref(state, buf, name)?;
    match alloc_block(state, buf, 0) {
        Ok(idx) => {
            *out_name_idx = name_idx;
            Ok(idx)
        }
        Err(err) => {
            let _ = free_string_ref(state, buf, name_idx);
            Err(err)
        }
    }
}

#[curry::verified]
fn create_value_block_unlocked(
    state: &mut InspectState,
    buf: &mut [u8],
    block_type: BlockType,
    parent: NodeId,
    name: &str,
    payload: u64,
) -> Result<u32, Status> {
    if parent != NodeId::ROOT {
        let _ = check_block_type(buf, parent.index(), BlockType::NodeValue)?;
    }
    let mut name_idx = 0;
    let idx = alloc_named_order0_block(state, buf, name, &mut name_idx)?;
    write_u64_at(buf, block_offset(idx), pack_value_header(block_type, parent.index(), name_idx))?;
    write_u64_at(buf, block_offset(idx) + BLOCK_HEADER_BYTES, payload)?;
    bump_parent_children(buf, parent, true)?;
    Ok(idx)
}

/// Create a child `NODE_VALUE` under `parent`.
#[curry::verified]
pub fn create_node(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
) -> Result<NodeId, Status> {
    let idx = create_value_block(state, buf, BlockType::NodeValue, parent, name, 0)?;
    Ok(NodeId(idx))
}

/// Create an `INT_VALUE` property under `parent`.
#[curry::verified]
pub fn create_int(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
    value: i64,
) -> Result<IntPropertyId, Status> {
    let idx = create_value_block(state, buf, BlockType::IntValue, parent, name, value as u64)?;
    NonZeroU32::new(idx).map(IntPropertyId).ok_or(Status::BAD_STATE)
}

/// Update an existing `INT_VALUE` property atomically under the generation lock.
#[curry::verified]
pub fn set_int(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: IntPropertyId,
    value: i64,
) -> Result<(), Status> {
    lock_header(state, buf)?;
    let res = check_block_type(buf, prop.index(), BlockType::IntValue).and_then(|_| {
        write_u64_at(buf, block_offset(prop.index()) + BLOCK_HEADER_BYTES, value as u64)
    });
    let _ = unlock_header(state, buf);
    res
}

/// Create a `UINT_VALUE` property under `parent`.
#[curry::verified]
pub fn create_uint(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
    value: u64,
) -> Result<UintPropertyId, Status> {
    let idx = create_value_block(state, buf, BlockType::UintValue, parent, name, value)?;
    NonZeroU32::new(idx).map(UintPropertyId).ok_or(Status::BAD_STATE)
}

/// Update an existing `UINT_VALUE` property atomically under the generation lock.
#[curry::verified]
pub fn set_uint(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: UintPropertyId,
    value: u64,
) -> Result<(), Status> {
    lock_header(state, buf)?;
    let res = check_block_type(buf, prop.index(), BlockType::UintValue)
        .and_then(|_| write_u64_at(buf, block_offset(prop.index()) + BLOCK_HEADER_BYTES, value));
    let _ = unlock_header(state, buf);
    res
}

/// Create a `BOOL_VALUE` property under `parent`.
#[curry::verified]
pub fn create_bool(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
    value: bool,
) -> Result<BoolPropertyId, Status> {
    let idx = create_value_block(state, buf, BlockType::BoolValue, parent, name, value as u64)?;
    NonZeroU32::new(idx).map(BoolPropertyId).ok_or(Status::BAD_STATE)
}

/// Update an existing `BOOL_VALUE` property atomically under the generation lock.
#[curry::verified]
pub fn set_bool(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: BoolPropertyId,
    value: bool,
) -> Result<(), Status> {
    lock_header(state, buf)?;
    let res = check_block_type(buf, prop.index(), BlockType::BoolValue).and_then(|_| {
        write_u64_at(buf, block_offset(prop.index()) + BLOCK_HEADER_BYTES, value as u64)
    });
    let _ = unlock_header(state, buf);
    res
}

/// Create a `BUFFER_VALUE` property (string or bytes) backed by an `EXTENT`
/// chain under `parent`.
#[curry::verified]
pub fn create_buffer_property(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
    data: &[u8],
    format: PropertyFormat,
) -> Result<BufferPropertyId, Status> {
    lock_header(state, buf)?;
    let res = create_buffer_property_unlocked(state, buf, parent, name, data, format);
    let _ = unlock_header(state, buf);
    res
}

#[curry::verified]
fn create_buffer_property_unlocked(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
    data: &[u8],
    format: PropertyFormat,
) -> Result<BufferPropertyId, Status> {
    let total_len = u32::try_from(data.len()).map_err(|_| Status::OUT_OF_RANGE)?;
    let ext = alloc_extent_chain(state, buf, data)?;
    let payload = pack_buffer_payload(total_len, ext, format);
    let idx = match create_value_block_unlocked(
        state,
        buf,
        BlockType::BufferValue,
        parent,
        name,
        payload,
    ) {
        Ok(i) => i,
        Err(err) => {
            let _ = free_extent_chain(state, buf, ext);
            return Err(err);
        }
    };
    NonZeroU32::new(idx).map(BufferPropertyId).ok_or(Status::BAD_STATE)
}

/// Create a UTF-8 string `BUFFER_VALUE` property under `parent`.
#[inline(always)]
pub fn create_string(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
    value: &str,
) -> Result<BufferPropertyId, Status> {
    create_buffer_property(state, buf, parent, name, value.as_bytes(), PropertyFormat::String)
}

/// Create a binary byte-vector `BUFFER_VALUE` property under `parent`.
#[inline(always)]
pub fn create_bytes(
    state: &mut InspectState,
    buf: &mut [u8],
    parent: NodeId,
    name: &str,
    value: &[u8],
) -> Result<BufferPropertyId, Status> {
    create_buffer_property(state, buf, parent, name, value, PropertyFormat::Bytes)
}

/// Replace the contents of an existing `BUFFER_VALUE` property atomically,
/// freeing the previous `EXTENT` chain only after the new chain succeeds.
#[curry::verified]
pub fn set_buffer_property(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: BufferPropertyId,
    data: &[u8],
    format: PropertyFormat,
) -> Result<(), Status> {
    lock_header(state, buf)?;
    let res = set_buffer_property_unlocked(state, buf, prop, data, format);
    let _ = unlock_header(state, buf);
    res
}

#[curry::verified]
fn set_buffer_property_unlocked(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: BufferPropertyId,
    data: &[u8],
    format: PropertyFormat,
) -> Result<(), Status> {
    let total_len = u32::try_from(data.len()).map_err(|_| Status::OUT_OF_RANGE)?;
    let _ = check_block_type(buf, prop.index(), BlockType::BufferValue)?;
    let payload_off = block_offset(prop.index()) + BLOCK_HEADER_BYTES;
    let old_payload = read_u64_at(buf, payload_off)?;
    let old_ext = ((old_payload >> 32) & EXTENT_INDEX_MASK) as u32;
    let new_ext = alloc_extent_chain(state, buf, data)?;
    write_u64_at(buf, payload_off, pack_buffer_payload(total_len, new_ext, format))?;
    free_extent_chain(state, buf, old_ext)
}

/// Replace the contents of an existing UTF-8 string `BUFFER_VALUE` property.
#[inline(always)]
pub fn set_string(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: BufferPropertyId,
    value: &str,
) -> Result<(), Status> {
    set_buffer_property(state, buf, prop, value.as_bytes(), PropertyFormat::String)
}

/// Remove a `BUFFER_VALUE` property, decrementing its parent's child count and
/// reclaiming its `EXTENT` chain, `STRING_REFERENCE` name, and property block.
#[curry::verified]
pub fn remove_buffer_property(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: BufferPropertyId,
) -> Result<(), Status> {
    lock_header(state, buf)?;
    let res = remove_buffer_property_unlocked(state, buf, prop);
    let _ = unlock_header(state, buf);
    res
}

#[curry::verified]
fn remove_buffer_property_unlocked(
    state: &mut InspectState,
    buf: &mut [u8],
    prop: BufferPropertyId,
) -> Result<(), Status> {
    let hdr = check_block_type(buf, prop.index(), BlockType::BufferValue)?;
    let parent = NodeId(((hdr >> 16) & BLOCK_INDEX_MASK) as u32);
    let name_idx = ((hdr >> 40) & BLOCK_INDEX_MASK) as u32;
    let payload = read_u64_at(buf, block_offset(prop.index()) + BLOCK_HEADER_BYTES)?;
    let ext = ((payload >> 32) & EXTENT_INDEX_MASK) as u32;
    free_extent_chain(state, buf, ext)?;
    free_string_ref(state, buf, name_idx)?;
    free_block(state, buf, prop.index())?;
    bump_parent_children(buf, parent, false)
}
