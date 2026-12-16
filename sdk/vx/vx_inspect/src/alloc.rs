// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! 4 KiB Inspect VMO buddy block allocator, generation-counter lock/unlock
//! protocol, and `EXTENT` / `STRING_REFERENCE` block storage.
//!
//! # Allocation Discipline
//!
//! This compact allocator splits larger free buddy blocks on demand and
//! recycles freed blocks into their per-order free lists **without buddy
//! coalescing**. That keeps the allocator tiny, deterministic, and easy to
//! verify for steady-state component trees (fixed nodes, counters, and bounded
//! health/status strings); components that repeatedly allocate and free
//! arbitrarily varying string sizes across orders should prefer updating
//! fixed-size counters or reusing strings of the same order class.
#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};

use vx_zx::Status;

use crate::format::{
    BLOCK_HEADER_BYTES, BLOCK_INDEX_MASK, BLOCK_ORDER_MASK, BlockType, HEADER_GENERATION_OFFSET,
    HEADER_VMO_SIZE_OFFSET, INSPECT_VMO_SIZE, MAX_BLOCK_INDEX, MIN_ORDER_SIZE, NUM_ORDERS,
    STRING_REF_LENGTH_BYTES, block_offset, block_type_of, copy_bytes_at, pack_extent_header,
    pack_free_header, pack_inspect_header, pack_reserved_header, pack_string_ref_header,
    payload_size, read_u64_at, write_u32_at, write_u64_at,
};

/// Free-list empty sentinel (`0` is always the `HEADER` block).
const NO_FREE: u16 = 0;

/// Maximum block order allocated for a single `STRING_REFERENCE` or `EXTENT`
/// (`order 4` = 256 bytes; longer payloads chain across multiple `EXTENT`s).
const MAX_DATA_ORDER: u8 = 4;

/// Compact metadata for a 4 KiB Inspect VMO buddy allocator (`18` bytes,
/// zero heap allocation).
#[curry::opaque(align = 2)]
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq)]
pub struct InspectState {
    /// Head block index of the free list for each order `0..=7` (`0` = empty).
    free_heads: [u16; NUM_ORDERS],
    /// `true` while inside a generation-counter `lock`/`unlock` critical section.
    locked: bool,
}

const _: () = assert!(size_of::<InspectState>() == 18);
const _: () = assert!(align_of::<InspectState>() == 2);
const _: () = assert!(offset_of!(InspectState, free_heads) == 0);
const _: () = assert!(offset_of!(InspectState, locked) == 16);

impl InspectState {
    /// Empty uninitialized sentinel for out-parameter construction.
    pub const EMPTY: Self = Self { free_heads: [NO_FREE; NUM_ORDERS], locked: false };

    /// Construct an empty allocator state without inlining its layout into callers.
    #[curry::verified]
    pub fn empty() -> Self {
        Self::EMPTY
    }

    /// Reset `self` to the empty allocator state in place.
    #[curry::verified]
    pub fn init_empty(&mut self) {
        *self = Self::EMPTY;
    }

    /// Return `true` iff `self` is currently inside a generation-counter lock section.
    #[curry::verified]
    pub fn is_locked(&self) -> bool {
        self.locked
    }
}

/// Choose the smallest block order in `0..=MAX_DATA_ORDER` whose payload holds
/// `needed_bytes` (or `MAX_DATA_ORDER` when chaining across multiple extents).
#[curry::verified]
pub(crate) fn choose_order_for_payload(needed_bytes: usize) -> u8 {
    let mut order: u8 = 0;
    while order < MAX_DATA_ORDER {
        if payload_size(order) >= needed_bytes {
            return order;
        }
        order += 1;
    }
    MAX_DATA_ORDER
}

/// Initialize one initial buddy `FREE` block at `idx = 1 << order`.
#[curry::verified]
fn init_free_order(buf: &mut [u8], state: &mut InspectState, order: usize) -> Result<(), Status> {
    let idx = 1u32 << order;
    write_u64_at(buf, block_offset(idx), pack_free_header(order as u8, 0))?;
    if let Some(head) = state.free_heads.get_mut(order) {
        *head = idx as u16;
    }
    Ok(())
}

/// Populate the 7 initial buddy `FREE` blocks covering indices `2..256`.
#[curry::verified]
fn init_free_lists(buf: &mut [u8], state: &mut InspectState) -> Result<(), Status> {
    let mut order: usize = 1;
    while order < NUM_ORDERS {
        init_free_order(buf, state, order)?;
        order += 1;
    }
    Ok(())
}

/// Initialize a 4 KiB Inspect VMO buffer with a v2 `"INSP"` `HEADER` block
/// (generation `0`, `vmo_size = 4096`) and buddy `FREE` blocks covering
/// indices `2..256`, writing allocator state into `out`.
#[curry::verified]
pub fn init_buffer_into(buf: &mut [u8], out: &mut InspectState) -> Result<(), Status> {
    if buf.len() != INSPECT_VMO_SIZE {
        return Err(Status::INVALID_ARGS);
    }
    buf.fill(0);
    write_u64_at(buf, 0, pack_inspect_header())?;
    write_u64_at(buf, HEADER_GENERATION_OFFSET, 0)?;
    write_u32_at(buf, HEADER_VMO_SIZE_OFFSET, INSPECT_VMO_SIZE as u32)?;
    *out = InspectState::EMPTY;
    init_free_lists(buf, out)
}

/// Initialize a 4 KiB Inspect buffer and return [`InspectState`].
#[curry::verified]
pub fn init_buffer(buf: &mut [u8]) -> Result<InspectState, Status> {
    let mut state = InspectState::EMPTY;
    init_buffer_into(buf, &mut state)?;
    Ok(state)
}

/// Begin an atomic Inspect update: increments `generation_count` (even -> odd).
#[curry::verified]
pub(crate) fn lock_header(state: &mut InspectState, buf: &mut [u8]) -> Result<(), Status> {
    if buf.len() != INSPECT_VMO_SIZE {
        return Err(Status::INVALID_ARGS);
    }
    if state.locked {
        return Err(Status::BAD_STATE);
    }
    let generation = read_u64_at(buf, HEADER_GENERATION_OFFSET)?;
    if (generation & 1) != 0 {
        return Err(Status::BAD_STATE);
    }
    write_u64_at(buf, HEADER_GENERATION_OFFSET, generation.wrapping_add(1))?;
    state.locked = true;
    Ok(())
}

/// Finish an atomic Inspect update: increments `generation_count` (odd -> even).
#[curry::verified]
pub(crate) fn unlock_header(state: &mut InspectState, buf: &mut [u8]) -> Result<(), Status> {
    if buf.len() != INSPECT_VMO_SIZE {
        return Err(Status::INVALID_ARGS);
    }
    if !state.locked {
        return Err(Status::BAD_STATE);
    }
    let generation = read_u64_at(buf, HEADER_GENERATION_OFFSET)?;
    if (generation & 1) == 0 {
        return Err(Status::BAD_STATE);
    }
    write_u64_at(buf, HEADER_GENERATION_OFFSET, generation.wrapping_add(1))?;
    state.locked = false;
    Ok(())
}

/// Pop one block from `state.free_heads[order]`.
#[curry::verified]
fn pop_free(state: &mut InspectState, buf: &[u8], order: u8) -> Result<Option<u32>, Status> {
    let Some(head_slot) = state.free_heads.get_mut(order as usize) else {
        return Err(Status::INVALID_ARGS);
    };
    let idx = *head_slot as u32;
    if idx == 0 {
        return Ok(None);
    }
    let hdr = read_u64_at(buf, block_offset(idx))?;
    let next = ((hdr >> 16) & BLOCK_INDEX_MASK) as u16;
    *head_slot = next;
    Ok(Some(idx))
}

/// Push block `idx` of order `order` onto `state.free_heads[order]`.
#[curry::verified]
fn push_free(state: &mut InspectState, buf: &mut [u8], idx: u32, order: u8) -> Result<(), Status> {
    if idx == 0 || idx >= MAX_BLOCK_INDEX || (order as usize) >= NUM_ORDERS {
        return Err(Status::INVALID_ARGS);
    }
    let Some(head_slot) = state.free_heads.get_mut(order as usize) else {
        return Err(Status::INVALID_ARGS);
    };
    let prev = *head_slot as u32;
    write_u64_at(buf, block_offset(idx), pack_free_header(order, prev))?;
    write_u64_at(buf, block_offset(idx) + BLOCK_HEADER_BYTES, 0)?;
    *head_slot = idx as u16;
    Ok(())
}

/// Find the smallest order `>= min_order` with a non-empty free list.
#[curry::verified]
fn find_nonempty_order(state: &InspectState, min_order: u8) -> Option<u8> {
    let mut k = min_order as usize;
    while k < NUM_ORDERS {
        if let Some(&head) = state.free_heads.get(k)
            && head != NO_FREE
        {
            return Some(k as u8);
        }
        k += 1;
    }
    None
}

/// Find and pop the smallest available free block of order `>= min_order`,
/// storing its actual order in `out_order`.
#[curry::verified]
fn find_free_block(
    state: &mut InspectState,
    buf: &[u8],
    min_order: u8,
    out_order: &mut u8,
) -> Result<u32, Status> {
    let Some(k) = find_nonempty_order(state, min_order) else {
        return Err(Status::NO_MEMORY);
    };
    let Some(idx) = pop_free(state, buf, k)? else {
        return Err(Status::NO_MEMORY);
    };
    *out_order = k;
    Ok(idx)
}

/// Split block `idx` from `from_order` down to `to_order`, pushing each right
/// buddy onto the free list.
#[curry::verified]
fn split_to_order(
    state: &mut InspectState,
    buf: &mut [u8],
    idx: u32,
    from_order: u8,
    to_order: u8,
) -> Result<(), Status> {
    let mut k = from_order;
    while k > to_order {
        k -= 1;
        let buddy = idx + (1u32 << k);
        push_free(state, buf, buddy, k)?;
    }
    Ok(())
}

/// Allocate one buddy-aligned block of `order` (splitting larger free blocks as
/// needed) and mark it `RESERVED`.
#[curry::verified]
pub(crate) fn alloc_block(
    state: &mut InspectState,
    buf: &mut [u8],
    order: u8,
) -> Result<u32, Status> {
    if (order as usize) >= NUM_ORDERS {
        return Err(Status::INVALID_ARGS);
    }
    let mut found_order: u8 = 0;
    let idx = find_free_block(state, buf, order, &mut found_order)?;
    split_to_order(state, buf, idx, found_order, order)?;
    let off = block_offset(idx);
    let size = MIN_ORDER_SIZE << order;
    buf.get_mut(off..off + size).ok_or(Status::INVALID_ARGS)?.fill(0);
    write_u64_at(buf, off, pack_reserved_header(order))?;
    Ok(idx)
}

/// Return block `idx` (reading its order from its header) to the free list.
#[curry::verified]
pub(crate) fn free_block(state: &mut InspectState, buf: &mut [u8], idx: u32) -> Result<(), Status> {
    if idx < 2 || idx >= MAX_BLOCK_INDEX {
        return Err(Status::INVALID_ARGS);
    }
    let hdr = read_u64_at(buf, block_offset(idx))?;
    let ty = block_type_of(hdr);
    if ty == BlockType::Free as u8 || ty == BlockType::Header as u8 {
        return Err(Status::BAD_STATE);
    }
    let order = (hdr & BLOCK_ORDER_MASK) as u8;
    push_free(state, buf, idx, order)
}

/// Free a chain of `EXTENT` blocks starting at `first_extent` (`0` = no-op).
#[curry::verified]
pub(crate) fn free_extent_chain(
    state: &mut InspectState,
    buf: &mut [u8],
    first_extent: u32,
) -> Result<(), Status> {
    let mut cur = first_extent;
    let mut steps: u32 = 0;
    while cur != 0 {
        if steps >= MAX_BLOCK_INDEX || cur < 2 || cur >= MAX_BLOCK_INDEX {
            return Err(Status::BAD_STATE);
        }
        let hdr = read_u64_at(buf, block_offset(cur))?;
        if block_type_of(hdr) != BlockType::Extent as u8 {
            return Err(Status::BAD_STATE);
        }
        let next = ((hdr >> 16) & BLOCK_INDEX_MASK) as u32;
        free_block(state, buf, cur)?;
        cur = next;
        steps += 1;
    }
    Ok(())
}

/// Link `prev` extent block's `next_extent` pointer to `next_idx`.
#[curry::verified]
fn link_extent(buf: &mut [u8], prev: u32, next_idx: u32) -> Result<(), Status> {
    let prev_hdr = read_u64_at(buf, block_offset(prev))?;
    let prev_order = (prev_hdr & BLOCK_ORDER_MASK) as u8;
    write_u64_at(buf, block_offset(prev), pack_extent_header(prev_order, next_idx))
}

/// Allocate and write one `EXTENT` block of `order` containing `chunk`,
/// linking from `prev` when `prev != 0`.
#[curry::verified]
fn append_extent_chunk(
    state: &mut InspectState,
    buf: &mut [u8],
    prev: u32,
    order: u8,
    chunk: &[u8],
) -> Result<u32, Status> {
    let idx = alloc_block(state, buf, order)?;
    write_u64_at(buf, block_offset(idx), pack_extent_header(order, 0))?;
    copy_bytes_at(buf, block_offset(idx) + BLOCK_HEADER_BYTES, chunk)?;
    if prev != 0 {
        link_extent(buf, prev, idx)?;
    }
    Ok(idx)
}

/// Allocate and populate a chain of `EXTENT` blocks containing `bytes`,
/// returning the first extent index (`0` for empty `bytes`).
#[curry::verified]
pub(crate) fn alloc_extent_chain(
    state: &mut InspectState,
    buf: &mut [u8],
    bytes: &[u8],
) -> Result<u32, Status> {
    let mut remaining = bytes;
    let mut head: u32 = 0;
    let mut prev: u32 = 0;
    while !remaining.is_empty() {
        let order = choose_order_for_payload(remaining.len());
        let cap = payload_size(order);
        let chunk_len = if remaining.len() < cap { remaining.len() } else { cap };
        let Some(chunk) = remaining.get(..chunk_len) else {
            let _ = free_extent_chain(state, buf, head);
            return Err(Status::INVALID_ARGS);
        };
        let idx = match append_extent_chunk(state, buf, prev, order, chunk) {
            Ok(i) => i,
            Err(err) => {
                let _ = free_extent_chain(state, buf, head);
                return Err(err);
            }
        };
        if head == 0 {
            head = idx;
        }
        prev = idx;
        remaining = remaining.get(chunk_len..).unwrap_or(&[]);
    }
    Ok(head)
}

/// Populate the header, total length, and inline bytes of a `STRING_REFERENCE`.
#[curry::verified]
fn write_string_ref_block(
    buf: &mut [u8],
    idx: u32,
    order: u8,
    next_ext: u32,
    total_len: u32,
    inline: &[u8],
) -> Result<(), Status> {
    write_u64_at(buf, block_offset(idx), pack_string_ref_header(order, next_ext, 1))?;
    write_u32_at(buf, block_offset(idx) + BLOCK_HEADER_BYTES, total_len)?;
    copy_bytes_at(buf, block_offset(idx) + BLOCK_HEADER_BYTES + STRING_REF_LENGTH_BYTES, inline)
}

/// Allocate and populate a `STRING_REFERENCE` block (plus trailing `EXTENT`
/// chain if needed) with `ref_count = 1`.
#[curry::verified]
pub(crate) fn alloc_string_ref(
    state: &mut InspectState,
    buf: &mut [u8],
    text: &str,
) -> Result<u32, Status> {
    let bytes = text.as_bytes();
    let total_len = u32::try_from(bytes.len()).map_err(|_| Status::OUT_OF_RANGE)?;
    let needed = bytes.len().checked_add(STRING_REF_LENGTH_BYTES).ok_or(Status::OUT_OF_RANGE)?;
    let order = choose_order_for_payload(needed);
    let inline_cap = payload_size(order) - STRING_REF_LENGTH_BYTES;
    let inline_len = if bytes.len() < inline_cap { bytes.len() } else { inline_cap };
    let idx = alloc_block(state, buf, order)?;
    let rest = bytes.get(inline_len..).unwrap_or(&[]);
    let next_ext = match alloc_extent_chain(state, buf, rest) {
        Ok(e) => e,
        Err(err) => {
            let _ = free_block(state, buf, idx);
            return Err(err);
        }
    };
    let inline = bytes.get(..inline_len).unwrap_or(&[]);
    write_string_ref_block(buf, idx, order, next_ext, total_len, inline)?;
    Ok(idx)
}

/// Free a `STRING_REFERENCE` block and any chained `EXTENT` blocks.
#[curry::verified]
pub(crate) fn free_string_ref(
    state: &mut InspectState,
    buf: &mut [u8],
    idx: u32,
) -> Result<(), Status> {
    if idx < 2 || idx >= MAX_BLOCK_INDEX {
        return Err(Status::INVALID_ARGS);
    }
    let hdr = read_u64_at(buf, block_offset(idx))?;
    if block_type_of(hdr) != BlockType::StringReference as u8 {
        return Err(Status::BAD_STATE);
    }
    let next_ext = ((hdr >> 16) & BLOCK_INDEX_MASK) as u32;
    free_extent_chain(state, buf, next_ext)?;
    free_block(state, buf, idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok<T>(r: Result<T, Status>) -> T {
        match r {
            Ok(v) => v,
            Err(st) => panic!("unexpected Status({})", st.into_raw()),
        }
    }

    fn generation_count(buf: &[u8]) -> Result<u64, Status> {
        read_u64_at(buf, HEADER_GENERATION_OFFSET)
    }

    fn validate_vmo_block_partition(buf: &[u8]) {
        assert_eq!(buf.len(), INSPECT_VMO_SIZE);
        assert_eq!(&buf[0..8], &[0x01, 0x02, 0x02, 0x00, 0x49, 0x4e, 0x53, 0x50]);
        assert_eq!(
            u32::from_le_bytes(
                buf[HEADER_VMO_SIZE_OFFSET..HEADER_VMO_SIZE_OFFSET + 4].try_into().unwrap()
            ),
            INSPECT_VMO_SIZE as u32
        );
        assert_eq!(ok(generation_count(buf)) & 1, 0);

        let mut idx = 0usize;
        while idx < 256 {
            let hdr = ok(read_u64_at(buf, idx * 16));
            let order = (hdr & 0xF) as usize;
            assert!(order < NUM_ORDERS, "invalid order {order} at idx {idx}");
            let span = 1usize << order;
            assert_eq!(idx % span, 0, "block {idx} misaligned for order {order}");
            assert!(idx + span <= 256, "block {idx} overflows VMO");
            idx += span;
        }
        assert_eq!(idx, 256);
    }

    #[test]
    fn test_header_block_and_generation_counter_protocol() {
        let mut buf = [0xFFu8; INSPECT_VMO_SIZE];
        let mut state = ok(init_buffer(&mut buf));
        validate_vmo_block_partition(&buf);
        assert!(generation_count(&buf) == Ok(0));

        ok(lock_header(&mut state, &mut buf));
        assert!(generation_count(&buf) == Ok(1));
        assert!(lock_header(&mut state, &mut buf) == Err(Status::BAD_STATE));
        ok(unlock_header(&mut state, &mut buf));
        assert!(generation_count(&buf) == Ok(2));
        assert!(unlock_header(&mut state, &mut buf) == Err(Status::BAD_STATE));
    }

    #[test]
    fn test_buddy_alloc_and_free_round_trip() {
        let mut buf = [0u8; INSPECT_VMO_SIZE];
        let mut state = ok(init_buffer(&mut buf));
        let b0 = ok(alloc_block(&mut state, &mut buf, 0));
        let s1 = ok(alloc_string_ref(&mut state, &mut buf, &"x".repeat(300)));
        validate_vmo_block_partition(&buf);
        ok(free_string_ref(&mut state, &mut buf, s1));
        ok(free_block(&mut state, &mut buf, b0));
        // Double-free and header block free are rejected.
        assert!(free_block(&mut state, &mut buf, b0) == Err(Status::BAD_STATE));
        assert!(free_block(&mut state, &mut buf, 1) == Err(Status::INVALID_ARGS));
        validate_vmo_block_partition(&buf);
    }
}
