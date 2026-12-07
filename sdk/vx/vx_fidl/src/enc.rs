// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Safe, bounds-checked FIDL v2 wire-encoding primitives
//! (`#![forbid(unsafe_code)]`).
//!
//! Replaces the per-crate duplicated wire-write and vector-write helpers from
//! `//tools/vx/fidlgen_curry/EmitCodecRuntime.lean` with a single set of small,
//! heap-free, panic-free, verified (`<= 60` AArch64 instructions) SDK functions.

#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};

use vx_fidl_wire::{
    FIDL_ALLOC_ABSENT, FIDL_ALLOC_PRESENT, FIDL_ENVELOPE_FLAGS_INLINING, FIDL_HANDLE_ABSENT,
    FIDL_HANDLE_PRESENT, FIDL_HEADER_SIZE, FIDL_MAX_VECTOR_COUNT, FIDL_VECTOR_HEADER_SIZE,
};
use vx_types::ZX_CHANNEL_MAX_MSG_BYTES;
use vx_zx::{HandleDisposition, NullableHandle, ObjectType, Rights, Status};

use crate::view::WireScalar;

pub use crate::align::pad8;

// ============================================================================
// Alignment, Zeroing & Padding Primitives
// ============================================================================

/// Zero `buf[off..off + len]` without panicking, returning `false` on overflow
/// or out-of-bounds.
#[curry::verified]
pub fn zero_range(buf: &mut [u8], off: usize, len: usize) -> bool {
    let Some(end) = off.checked_add(len) else {
        return false;
    };
    let Some(dst) = buf.get_mut(off..end) else {
        return false;
    };
    let mut i: usize = 0;
    while i < dst.len() {
        let Some(slot) = dst.get_mut(i) else {
            return false;
        };
        *slot = 0;
        i += 1;
    }
    true
}

/// Zero the trailing 8-byte alignment padding bytes after a `len`-byte payload
/// starting at `off` in `buf`, returning `Some(padded_len)` on success or
/// `None` on overflow / out-of-bounds.
#[curry::verified]
pub fn pad8_zero(buf: &mut [u8], off: usize, len: usize) -> Option<usize> {
    let padded = pad8(len)?;
    let end = off.checked_add(padded)?;
    if end > buf.len() {
        return None;
    }
    let pad_start = off + len;
    if !zero_range(buf, pad_start, padded - len) {
        return None;
    }
    Some(padded)
}

// ============================================================================
// Transactional Header & Primitive Little-Endian Writers
// ============================================================================

/// Write a canonical 16-byte FIDL v2 transactional header (`txid`, `ordinal`,
/// strict or flexible dynamic flags) into 8-byte-aligned `buf`.
#[curry::verified]
pub fn write_header(buf: &mut [u8], txid: u32, ordinal: u64, flexible: bool) -> Result<(), Status> {
    if buf.len() < FIDL_HEADER_SIZE {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if !vx_fidl_wire::write_header(buf, txid, ordinal, flexible) {
        return Err(Status::INVALID_ARGS);
    }
    Ok(())
}

/// Write a single byte at `off` in `buf`, returning `false` if out of bounds.
#[curry::verified]
pub fn write_u8(buf: &mut [u8], off: usize, val: u8) -> bool {
    let Some(slot) = buf.get_mut(off) else {
        return false;
    };
    *slot = val;
    true
}

/// Write a little-endian `u16` at `off` in `buf`, returning `false` if out of bounds.
#[curry::verified]
pub fn write_u16(buf: &mut [u8], off: usize, val: u16) -> bool {
    let Some(end) = off.checked_add(2) else {
        return false;
    };
    let Some(dst) = buf.get_mut(off..end) else {
        return false;
    };
    let [b0, b1] = val.to_le_bytes();
    let [d0, d1] = dst else {
        return false;
    };
    *d0 = b0;
    *d1 = b1;
    true
}

/// Write a little-endian `u32` at `off` in `buf`, returning `false` if out of bounds.
#[curry::verified]
pub fn write_u32(buf: &mut [u8], off: usize, val: u32) -> bool {
    let Some(end) = off.checked_add(4) else {
        return false;
    };
    let Some(dst) = buf.get_mut(off..end) else {
        return false;
    };
    let [b0, b1, b2, b3] = val.to_le_bytes();
    let [d0, d1, d2, d3] = dst else {
        return false;
    };
    *d0 = b0;
    *d1 = b1;
    *d2 = b2;
    *d3 = b3;
    true
}

/// Write a little-endian `u64` at `off` in `buf`, returning `false` if out of bounds.
#[curry::verified]
pub fn write_u64(buf: &mut [u8], off: usize, val: u64) -> bool {
    let Some(end) = off.checked_add(8) else {
        return false;
    };
    let Some(dst) = buf.get_mut(off..end) else {
        return false;
    };
    let [b0, b1, b2, b3, b4, b5, b6, b7] = val.to_le_bytes();
    let [d0, d1, d2, d3, d4, d5, d6, d7] = dst else {
        return false;
    };
    *d0 = b0;
    *d1 = b1;
    *d2 = b2;
    *d3 = b3;
    *d4 = b4;
    *d5 = b5;
    *d6 = b6;
    *d7 = b7;
    true
}

/// Write a canonical FIDL v2 `bool` (`0x00` or `0x01`) at `off`.
#[inline(always)]
pub fn write_bool(buf: &mut [u8], off: usize, val: bool) -> bool {
    write_u8(buf, off, if val { 1 } else { 0 })
}

/// Write a signed `i8` at `off`.
#[inline(always)]
pub fn write_i8(buf: &mut [u8], off: usize, val: i8) -> bool {
    write_u8(buf, off, val as u8)
}

/// Write a little-endian `i16` at `off`.
#[inline(always)]
pub fn write_i16(buf: &mut [u8], off: usize, val: i16) -> bool {
    write_u16(buf, off, val as u16)
}

/// Write a little-endian `i32` at `off`.
#[inline(always)]
pub fn write_i32(buf: &mut [u8], off: usize, val: i32) -> bool {
    write_u32(buf, off, val as u32)
}

/// Write a little-endian `i64` at `off`.
#[inline(always)]
pub fn write_i64(buf: &mut [u8], off: usize, val: i64) -> bool {
    write_u64(buf, off, val as u64)
}

/// Write a little-endian IEEE-754 `f32` at `off`.
#[inline(always)]
pub fn write_f32(buf: &mut [u8], off: usize, val: f32) -> bool {
    write_u32(buf, off, val.to_bits())
}

/// Write a little-endian IEEE-754 `f64` at `off`.
#[inline(always)]
pub fn write_f64(buf: &mut [u8], off: usize, val: f64) -> bool {
    write_u64(buf, off, val.to_bits())
}

// ============================================================================
// Vector, Envelope, Union & Handle Header Writers
// ============================================================================

/// Write a canonical 16-byte FIDL vector/string header `(count, presence)` at
/// `off`, rejecting `(!present && count != 0)` or `count > u32::MAX`.
#[curry::verified]
pub fn write_vec_header(buf: &mut [u8], off: usize, count: usize, present: bool) -> bool {
    if (!present && count != 0) || count > FIDL_MAX_VECTOR_COUNT {
        return false;
    }
    let Some(off8) = off.checked_add(8) else {
        return false;
    };
    let presence = if present { FIDL_ALLOC_PRESENT } else { FIDL_ALLOC_ABSENT };
    write_u64(buf, off, count as u64) && write_u64(buf, off8, presence)
}

/// Write a zero (absent) 8-byte FIDL v2 envelope at `off`.
#[curry::verified]
pub fn write_envelope_zero(buf: &mut [u8], off: usize) -> bool {
    write_u64(buf, off, 0)
}

/// Write a canonical 8-byte inline FIDL v2 envelope at `off` (`num_handles <= 1`).
#[curry::verified]
pub fn write_envelope_inline(buf: &mut [u8], off: usize, value: u32, num_handles: u16) -> bool {
    if num_handles > 1 {
        return false;
    }
    let word = (value as u64)
        | ((num_handles as u64) << 32)
        | ((FIDL_ENVELOPE_FLAGS_INLINING as u64) << 48);
    write_u64(buf, off, word)
}

/// Write a canonical 8-byte out-of-line FIDL v2 envelope at `off`
/// (`num_bytes >= 8`, 8-byte aligned, `(num_handles * 4) <= num_bytes`).
#[curry::verified]
pub fn write_envelope_ool(buf: &mut [u8], off: usize, num_bytes: u32, num_handles: u16) -> bool {
    if num_bytes < 8 || (num_bytes & 7) != 0 || ((num_handles as u32) << 2) > num_bytes {
        return false;
    }
    let word = (num_bytes as u64) | ((num_handles as u64) << 32);
    write_u64(buf, off, word)
}

/// Write an absent 16-byte optional union header (`ordinal = 0`, zero envelope) at `off`.
#[curry::verified]
pub fn write_union_absent(buf: &mut [u8], off: usize) -> bool {
    let Some(off8) = off.checked_add(8) else {
        return false;
    };
    write_u64(buf, off, 0) && write_envelope_zero(buf, off8)
}

/// Write a present 16-byte inline union header (`ordinal != 0`) at `off`.
#[curry::verified]
pub fn write_union_inline(
    buf: &mut [u8],
    off: usize,
    ordinal: u64,
    value: u32,
    num_handles: u16,
) -> bool {
    if ordinal == 0 {
        return false;
    }
    let Some(off8) = off.checked_add(8) else {
        return false;
    };
    write_envelope_inline(buf, off8, value, num_handles) && write_u64(buf, off, ordinal)
}

/// Write a present 16-byte out-of-line union header (`ordinal != 0`) at `off`.
#[curry::verified]
pub fn write_union_ool(
    buf: &mut [u8],
    off: usize,
    ordinal: u64,
    num_bytes: u32,
    num_handles: u16,
) -> bool {
    if ordinal == 0 {
        return false;
    }
    let Some(off8) = off.checked_add(8) else {
        return false;
    };
    write_envelope_ool(buf, off8, num_bytes, num_handles) && write_u64(buf, off, ordinal)
}

/// Write a 4-byte handle presence indicator at `off` and, if `handle` is valid,
/// store it in `handles[*hcount]` and increment `*hcount`.
///
/// On error, `handle` is dropped cleanly (RAII-closed) and `*hcount` is unchanged.
#[curry::verified]
pub fn write_handle(
    buf: &mut [u8],
    off: usize,
    handles: &mut [NullableHandle],
    hcount: &mut usize,
    handle: NullableHandle,
) -> Result<(), Status> {
    if handle.is_invalid() {
        return if write_u32(buf, off, FIDL_HANDLE_ABSENT) {
            Ok(())
        } else {
            Err(Status::BUFFER_TOO_SMALL)
        };
    }
    let idx = *hcount;
    let Some(slot) = handles.get_mut(idx) else {
        return Err(Status::OUT_OF_RANGE);
    };
    if !write_u32(buf, off, FIDL_HANDLE_PRESENT) {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    *slot = handle;
    *hcount = idx + 1;
    Ok(())
}

/// Write a 4-byte handle presence indicator at `off` and, if `handle` is valid,
/// store a `ZX_HANDLE_OP_MOVE` [`HandleDisposition`] carrying RFC-0028 target
/// `(object_type, rights)` in `handles[*hcount]` and increment `*hcount`.
///
/// On error, `handle` is dropped cleanly (RAII-closed) and `*hcount` is unchanged.
#[curry::verified]
pub fn write_handle_disposition(
    buf: &mut [u8],
    off: usize,
    handles: &mut [HandleDisposition<'static>],
    hcount: &mut usize,
    handle: NullableHandle,
    object_type: ObjectType,
    rights: Rights,
) -> Result<(), Status> {
    if handle.is_invalid() {
        return if write_u32(buf, off, FIDL_HANDLE_ABSENT) {
            Ok(())
        } else {
            Err(Status::BUFFER_TOO_SMALL)
        };
    }
    let idx = *hcount;
    let Some(slot) = handles.get_mut(idx) else {
        return Err(Status::OUT_OF_RANGE);
    };
    if !write_u32(buf, off, FIDL_HANDLE_PRESENT) {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    *slot = HandleDisposition::move_handle(handle, object_type, rights);
    *hcount = idx + 1;
    Ok(())
}

// ============================================================================
// Byte, String & Vector Out-of-Line Encoders
// ============================================================================

/// Copy `src` into `buf[off..off + src.len()]` and zero trailing 8-byte
/// alignment padding, returning `Some(padded_len)` on success or `None` on
/// overflow / out-of-bounds.
#[curry::verified]
pub fn write_bytes(buf: &mut [u8], off: usize, src: &[u8]) -> Option<usize> {
    let padded = pad8_zero(buf, off, src.len())?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&b) = src.get(i) else {
            return None;
        };
        let Some(dst) = buf.get_mut(off + i) else {
            return None;
        };
        *dst = b;
        i += 1;
    }
    Some(padded)
}

/// Validate `elem_size > 0`, `count <= max_len`, and `count * elem_size <= ZX_CHANNEL_MAX_MSG_BYTES`,
/// writing the unpadded body byte length into `out_bytes` (`Result<(), Status>` avoids `SRET(x8)`).
#[curry::verified]
fn checked_vec_body_bytes(
    count: usize,
    elem_size: usize,
    max_len: usize,
    out_bytes: &mut usize,
) -> Result<(), Status> {
    if elem_size == 0 {
        return Err(Status::INVALID_ARGS);
    }
    if count > max_len {
        return Err(Status::OUT_OF_RANGE);
    }
    let Some(body_bytes) = count.checked_mul(elem_size) else {
        return Err(Status::OUT_OF_RANGE);
    };
    if body_bytes > (ZX_CHANNEL_MAX_MSG_BYTES as usize) {
        return Err(Status::OUT_OF_RANGE);
    }
    *out_bytes = body_bytes;
    Ok(())
}

/// Verified non-SRET core for [`alloc_vec_ool`]: allocates an 8-byte-aligned
/// out-of-line vector region and stores its start offset in `out_start`.
#[curry::verified]
pub(crate) fn alloc_vec_ool_into(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    count: usize,
    elem_size: usize,
    max_len: usize,
    out_start: &mut usize,
) -> Result<(), Status> {
    let mut body_bytes: usize = 0;
    checked_vec_body_bytes(count, elem_size, max_len, &mut body_bytes)?;
    let start = *ool;
    if (start & 7) != 0 || hdr_off > start || start - hdr_off < FIDL_VECTOR_HEADER_SIZE {
        return Err(Status::INVALID_ARGS);
    }
    let Some(padded) = pad8_zero(buf, start, body_bytes) else {
        return Err(Status::BUFFER_TOO_SMALL);
    };
    if !write_vec_header(buf, hdr_off, count, true) {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    *ool = start + padded;
    *out_start = start;
    Ok(())
}

/// Allocate an 8-byte-aligned out-of-line vector region for `count` elements of
/// inline size `elem_size`, validate `count <= max_len` and channel message
/// bounds, write the 16-byte vector header at `hdr_off`, zero trailing padding,
/// advance `*ool`, and return `Ok(start_offset)`.
///
/// Requires `hdr_off + 16 <= *ool` and `(*ool & 7) == 0` so out-of-line writes
/// can never clobber the vector's own header. Leaves `*ool` untouched on error.
#[inline(always)]
pub fn alloc_vec_ool(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    count: usize,
    elem_size: usize,
    max_len: usize,
) -> Result<usize, Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, count, elem_size, max_len, &mut start)?;
    Ok(start)
}

/// Encode a FIDL `vector<uint8>` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_u8_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[u8],
    max_len: usize,
) -> Result<(), Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, src.len(), 1, max_len, &mut start)?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&b) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        let Some(dst) = buf.get_mut(start + i) else {
            return Err(Status::BUFFER_TOO_SMALL);
        };
        *dst = b;
        i += 1;
    }
    Ok(())
}

/// Encode a FIDL `string` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_str(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    s: &str,
    max_len: usize,
) -> Result<(), Status> {
    write_u8_vec(buf, hdr_off, ool, s.as_bytes(), max_len)
}

/// Encode a FIDL `vector<bool>` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_bool_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[bool],
    max_len: usize,
) -> Result<(), Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, src.len(), 1, max_len, &mut start)?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&b) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        if !write_u8(buf, start + i, if b { 1 } else { 0 }) {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        i += 1;
    }
    Ok(())
}

/// Encode a FIDL `vector<uint16>` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_u16_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[u16],
    max_len: usize,
) -> Result<(), Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, src.len(), 2, max_len, &mut start)?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&v) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        if !write_u16(buf, start + i * 2, v) {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        i += 1;
    }
    Ok(())
}

/// Encode a FIDL `vector<uint32>` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_u32_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[u32],
    max_len: usize,
) -> Result<(), Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, src.len(), 4, max_len, &mut start)?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&v) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        if !write_u32(buf, start + i * 4, v) {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        i += 1;
    }
    Ok(())
}

/// Encode a FIDL `vector<uint64>` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_u64_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[u64],
    max_len: usize,
) -> Result<(), Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, src.len(), 8, max_len, &mut start)?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&v) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        if !write_u64(buf, start + i * 8, v) {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        i += 1;
    }
    Ok(())
}

/// Allocate and zero-initialize an out-of-line vector region for `count`
/// elements of `elem_size` bytes, storing its start offset in `out_start`.
#[curry::verified]
pub(crate) fn alloc_zeroed_vec_ool_into(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    count: usize,
    elem_size: usize,
    max_len: usize,
    out_start: &mut usize,
) -> Result<(), Status> {
    let mut start: usize = 0;
    alloc_vec_ool_into(buf, hdr_off, ool, count, elem_size, max_len, &mut start)?;
    let Some(total_bytes) = count.checked_mul(elem_size) else {
        return Err(Status::OUT_OF_RANGE);
    };
    if !zero_range(buf, start, total_bytes) {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    *out_start = start;
    Ok(())
}

/// Encode a FIDL `vector<string>` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_str_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[&str],
    elem_max: usize,
    max_len: usize,
) -> Result<(), Status> {
    let mut hdrs_start: usize = 0;
    alloc_zeroed_vec_ool_into(
        buf,
        hdr_off,
        ool,
        src.len(),
        FIDL_VECTOR_HEADER_SIZE,
        max_len,
        &mut hdrs_start,
    )?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&s) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        write_str(buf, hdrs_start + i * FIDL_VECTOR_HEADER_SIZE, ool, s, elem_max)?;
        i += 1;
    }
    Ok(())
}

/// Encode a FIDL `vector<string?>` at `(buf, hdr_off)` with out-of-line cursor `ool`.
#[curry::verified]
pub fn write_opt_str_vec(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[Option<&str>],
    elem_max: usize,
    max_len: usize,
) -> Result<(), Status> {
    let mut hdrs_start: usize = 0;
    alloc_zeroed_vec_ool_into(
        buf,
        hdr_off,
        ool,
        src.len(),
        FIDL_VECTOR_HEADER_SIZE,
        max_len,
        &mut hdrs_start,
    )?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&opt_s) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        if let Some(s) = opt_s {
            write_str(buf, hdrs_start + i * FIDL_VECTOR_HEADER_SIZE, ool, s, elem_max)?;
        }
        i += 1;
    }
    Ok(())
}

/// Generic `#[inline(always)]` scalar vector encoder over any [`WireScalar`]
/// element type (zero monomorphized SDK symbols; delegates to verified
/// [`alloc_vec_ool`] and `T::write_wire`).
#[inline(always)]
pub fn write_vec<T: WireScalar>(
    buf: &mut [u8],
    hdr_off: usize,
    ool: &mut usize,
    src: &[T],
    max_len: usize,
) -> Result<(), Status> {
    let start = alloc_vec_ool(buf, hdr_off, ool, src.len(), T::WIRE_SIZE, max_len)?;
    let mut i: usize = 0;
    while i < src.len() {
        let Some(&v) = src.get(i) else {
            return Err(Status::INVALID_ARGS);
        };
        if !v.write_wire(buf, start + i * T::WIRE_SIZE) {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        i += 1;
    }
    Ok(())
}

// ============================================================================
// Safe `EncodeCursor<'a>` (`#[repr(C)]`, 48 bytes)
// ============================================================================

/// Safe, bounds-checked FIDL v2 encoding cursor (`#[repr(C)]`, 48 bytes,
/// `8`-byte aligned), mirroring [`crate::view::DecodeCursor`].
#[curry::opaque]
#[repr(C)]
pub struct EncodeCursor<'a> {
    buf: &'a mut [u8],
    handles: &'a mut [NullableHandle],
    ool: usize,
    hcount: usize,
}

const _: () = assert!(size_of::<EncodeCursor<'_>>() == 48);
const _: () = assert!(align_of::<EncodeCursor<'_>>() == 8);
const _: () = assert!(offset_of!(EncodeCursor<'_>, buf) == 0);
const _: () = assert!(offset_of!(EncodeCursor<'_>, handles) == 16);
const _: () = assert!(offset_of!(EncodeCursor<'_>, ool) == 32);
const _: () = assert!(offset_of!(EncodeCursor<'_>, hcount) == 40);

impl<'a> EncodeCursor<'a> {
    /// Create an encoding cursor over 8-byte-aligned `buf`, zeroing the initial
    /// inline region `[0..inline_end)`.
    ///
    /// Returns `None` if `buf` or `inline_end` is not 8-byte aligned or
    /// `inline_end > buf.len()`.
    #[curry::verified]
    pub fn new(
        buf: &'a mut [u8],
        handles: &'a mut [NullableHandle],
        inline_end: usize,
    ) -> Option<Self> {
        if ((buf.as_ptr() as usize) & 7) != 0 || (inline_end & 7) != 0 || inline_end > buf.len() {
            return None;
        }
        if !zero_range(buf, 0, inline_end) {
            return None;
        }
        Some(Self { buf, handles, ool: inline_end, hcount: 0 })
    }

    /// Current out-of-line byte offset (total encoded byte count so far).
    #[curry::verified]
    pub const fn bytes_written(&self) -> usize {
        self.ool
    }

    /// Number of handles written so far.
    #[curry::verified]
    pub const fn handles_written(&self) -> usize {
        self.hcount
    }

    /// Write the 16-byte transactional header at offset 0.
    #[curry::verified]
    pub fn write_header(&mut self, txid: u32, ordinal: u64, flexible: bool) -> Result<(), Status> {
        write_header(self.buf, txid, ordinal, flexible)
    }

    /// Write a `u8` at `off`.
    #[curry::verified]
    pub fn write_u8(&mut self, off: usize, val: u8) -> bool {
        write_u8(self.buf, off, val)
    }

    /// Write a little-endian `u16` at `off`.
    #[curry::verified]
    pub fn write_u16(&mut self, off: usize, val: u16) -> bool {
        write_u16(self.buf, off, val)
    }

    /// Write a little-endian `u32` at `off`.
    #[curry::verified]
    pub fn write_u32(&mut self, off: usize, val: u32) -> bool {
        write_u32(self.buf, off, val)
    }

    /// Write a little-endian `u64` at `off`.
    #[curry::verified]
    pub fn write_u64(&mut self, off: usize, val: u64) -> bool {
        write_u64(self.buf, off, val)
    }

    /// Write a canonical `bool` at `off`.
    #[curry::verified]
    pub fn write_bool(&mut self, off: usize, val: bool) -> bool {
        write_bool(self.buf, off, val)
    }

    /// Encode a `string` whose 16-byte header sits at `hdr_off`.
    #[curry::verified]
    pub fn write_str(&mut self, hdr_off: usize, s: &str, max_len: usize) -> Result<(), Status> {
        write_str(self.buf, hdr_off, &mut self.ool, s, max_len)
    }

    /// Encode a `vector<uint8>` whose 16-byte header sits at `hdr_off`.
    #[curry::verified]
    pub fn write_u8_vec(
        &mut self,
        hdr_off: usize,
        src: &[u8],
        max_len: usize,
    ) -> Result<(), Status> {
        write_u8_vec(self.buf, hdr_off, &mut self.ool, src, max_len)
    }

    /// Encode a `vector<T>` for any [`WireScalar`] `T`.
    #[inline(always)]
    pub fn write_vec<T: WireScalar>(
        &mut self,
        hdr_off: usize,
        src: &[T],
        max_len: usize,
    ) -> Result<(), Status> {
        write_vec(self.buf, hdr_off, &mut self.ool, src, max_len)
    }

    /// Encode a `vector<bool>` whose 16-byte header sits at `hdr_off`.
    #[curry::verified]
    pub fn write_bool_vec(
        &mut self,
        hdr_off: usize,
        src: &[bool],
        max_len: usize,
    ) -> Result<(), Status> {
        write_bool_vec(self.buf, hdr_off, &mut self.ool, src, max_len)
    }

    /// Encode a `vector<string>` whose 16-byte header sits at `hdr_off`.
    #[curry::verified]
    pub fn write_str_vec(
        &mut self,
        hdr_off: usize,
        src: &[&str],
        elem_max: usize,
        max_len: usize,
    ) -> Result<(), Status> {
        write_str_vec(self.buf, hdr_off, &mut self.ool, src, elem_max, max_len)
    }

    /// Encode a `vector<string?>` whose 16-byte header sits at `hdr_off`.
    #[curry::verified]
    pub fn write_opt_str_vec(
        &mut self,
        hdr_off: usize,
        src: &[Option<&str>],
        elem_max: usize,
        max_len: usize,
    ) -> Result<(), Status> {
        write_opt_str_vec(self.buf, hdr_off, &mut self.ool, src, elem_max, max_len)
    }

    /// Write a handle presence marker at `off` and push `handle` if valid.
    #[curry::verified]
    pub fn write_handle(&mut self, off: usize, handle: NullableHandle) -> Result<(), Status> {
        write_handle(self.buf, off, self.handles, &mut self.hcount, handle)
    }

    /// Finish encoding and return `(bytes_written, handles_written)`.
    #[curry::verified]
    pub const fn finish(self) -> (usize, usize) {
        (self.ool, self.hcount)
    }
}
