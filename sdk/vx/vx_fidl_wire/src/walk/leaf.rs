// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Leaf type validators (zero explicit stack frame pushes).

use vx_core::slice::{read_u16_le, read_u32_le, read_u64_le};
use vx_fidl_wire::{
    is_valid_utf8, validate_handle_presence, validate_handle_rights, validate_vector_header,
};

use crate::format::{
    FLAG_NULLABLE, MAX_OOL_DEPTH, OP_BOOL, OP_HANDLE, OP_STRICT_BITS, OP_STRICT_ENUM32,
    OP_STRICT_ENUM64, OP_STRING, OP_TRIVIAL, OP_TRIVIAL_VECTOR, ZX_RIGHT_SAME_RIGHTS, hdr_flags,
    hdr_opcode,
};
use crate::stack::{LeafStatus, WalkCursor, claim_ool_inline, leaf_from_bool};

/// Read an unsigned little-endian integer of width `1`, `2`, `4`, or `8` bytes at `off`.
#[curry::verified]
pub(crate) fn read_scalar_u64(buf: &[u8], off: usize, width: u8) -> Option<u64> {
    match width {
        1 => buf.get(off).map(|&b| b as u64),
        2 => read_u16_le(buf, off).map(|v| v as u64),
        4 => read_u32_le(buf, off).map(|v| v as u64),
        8 => read_u64_le(buf, off),
        _ => None,
    }
}

/// Validate an `OP_STRICT_BITS` value at `off`.
#[curry::verified]
fn check_strict_bits(buf: &[u8], tables: &[u32], idx: usize, width: u8, off: usize) -> bool {
    let Some(&mask_lo) = tables.get(idx + 1) else {
        return false;
    };
    let Some(&mask_hi) = tables.get(idx + 2) else {
        return false;
    };
    let Some(val) = read_scalar_u64(buf, off, width) else {
        return false;
    };
    let mask = (mask_lo as u64) | ((mask_hi as u64) << 32);
    (val & !mask) == 0
}

/// Validate an `OP_STRICT_ENUM32` value (1/2/4-byte integer) at `off`.
#[curry::verified]
fn check_strict_enum32(buf: &[u8], tables: &[u32], idx: usize, width: u8, off: usize) -> bool {
    let Some(&count) = tables.get(idx + 1) else {
        return false;
    };
    let Some(val_u64) = read_scalar_u64(buf, off, width) else {
        return false;
    };
    let val = val_u64 as u32;
    let base = idx + 2;
    let mut i: usize = 0;
    let n = count as usize;
    while i < n {
        let Some(&m) = tables.get(base + i) else {
            return false;
        };
        if m == val {
            return true;
        }
        i += 1;
    }
    false
}

/// Validate an `OP_STRICT_ENUM64` value (8-byte integer) at `off`.
#[curry::verified]
fn check_strict_enum64(buf: &[u8], tables: &[u32], idx: usize, off: usize) -> bool {
    let Some(&count) = tables.get(idx + 1) else {
        return false;
    };
    let Some(val) = read_u64_le(buf, off) else {
        return false;
    };
    let base = idx + 2;
    let mut i: usize = 0;
    let n = count as usize;
    while i < n {
        let pos = base + i * 2;
        let Some(&lo) = tables.get(pos) else {
            return false;
        };
        let Some(&hi) = tables.get(pos + 1) else {
            return false;
        };
        let member = (lo as u64) | ((hi as u64) << 32);
        if member == val {
            return true;
        }
        i += 1;
    }
    false
}

/// Dispatch strict bits/enum leaf opcodes (`OP_STRICT_BITS`, `OP_STRICT_ENUM32`, `OP_STRICT_ENUM64`).
#[curry::verified]
fn check_strict_scalar_leaf(
    buf: &[u8],
    tables: &[u32],
    idx: usize,
    op: u8,
    flags: u8,
    off: usize,
) -> LeafStatus {
    let ok = match op {
        OP_STRICT_BITS => check_strict_bits(buf, tables, idx, flags, off),
        OP_STRICT_ENUM32 => check_strict_enum32(buf, tables, idx, flags, off),
        OP_STRICT_ENUM64 => check_strict_enum64(buf, tables, idx, off),
        _ => false,
    };
    leaf_from_bool(ok)
}

/// Validate an `OP_HANDLE` at `off`, checking presence, subtype, and rights.
#[curry::verified]
fn check_handle_op(
    cur: &mut WalkCursor<'_>,
    tables: &[u32],
    idx: usize,
    flags: u8,
    off: usize,
) -> LeafStatus {
    let Some(&obj_type) = tables.get(idx + 1) else {
        return LeafStatus::Invalid;
    };
    let Some(&raw_rights) = tables.get(idx + 2) else {
        return LeafStatus::Invalid;
    };
    let Some(end) = off.checked_add(4) else {
        return LeafStatus::Invalid;
    };
    let Some(hdr) = cur.buf.get(off..end) else {
        return LeafStatus::Invalid;
    };
    let nullable = (flags & FLAG_NULLABLE) != 0;
    let Some(present) = validate_handle_presence(hdr, nullable) else {
        return LeafStatus::Invalid;
    };
    if present {
        let Some(hi) = cur.handles.get(cur.next_handle) else {
            return LeafStatus::Invalid;
        };
        let req_rights = if raw_rights == ZX_RIGHT_SAME_RIGHTS { 0 } else { raw_rights };
        if !validate_handle_rights(
            hi.object_type().into_raw(),
            hi.rights().bits(),
            obj_type,
            req_rights,
        ) {
            return LeafStatus::Invalid;
        }
        cur.next_handle += 1;
    }
    LeafStatus::Valid
}

/// Validate an `OP_STRING` at `off`, claiming its OOL body and checking UTF-8 and padding.
#[curry::verified]
fn check_string_op(
    cur: &mut WalkCursor<'_>,
    tables: &[u32],
    idx: usize,
    flags: u8,
    off: usize,
    ool_depth: u32,
) -> LeafStatus {
    let Some(&max_len) = tables.get(idx + 1) else {
        return LeafStatus::Invalid;
    };
    let Some(end) = off.checked_add(16) else {
        return LeafStatus::Invalid;
    };
    let Some(hdr) = cur.buf.get(off..end) else {
        return LeafStatus::Invalid;
    };
    let nullable = (flags & FLAG_NULLABLE) != 0;
    let Some(count_opt) = validate_vector_header(hdr, max_len as u64, 1, nullable) else {
        return LeafStatus::Invalid;
    };
    if let Some(count) = count_opt {
        if count == 0 {
            return LeafStatus::Valid;
        }
        if ool_depth >= MAX_OOL_DEPTH {
            return LeafStatus::Invalid;
        }
        let len = count as usize;
        let Some(start) = claim_ool_inline(cur, len) else {
            return LeafStatus::Invalid;
        };
        let Some(data) = cur.buf.get(start..start + len) else {
            return LeafStatus::Invalid;
        };
        if !is_valid_utf8(data) {
            return LeafStatus::Invalid;
        }
    }
    LeafStatus::Valid
}

/// Validate an `OP_TRIVIAL_VECTOR` at `off` in O(1) without pushing a stack frame.
#[curry::verified]
fn check_trivial_vector_op(
    cur: &mut WalkCursor<'_>,
    tables: &[u32],
    idx: usize,
    flags: u8,
    off: usize,
    ool_depth: u32,
) -> LeafStatus {
    let Some(&max_count) = tables.get(idx + 1) else {
        return LeafStatus::Invalid;
    };
    let Some(&elem_size) = tables.get(idx + 2) else {
        return LeafStatus::Invalid;
    };
    let Some(end) = off.checked_add(16) else {
        return LeafStatus::Invalid;
    };
    let Some(hdr) = cur.buf.get(off..end) else {
        return LeafStatus::Invalid;
    };
    let nullable = (flags & FLAG_NULLABLE) != 0;
    let Some(count_opt) = validate_vector_header(hdr, max_count as u64, elem_size as u64, nullable)
    else {
        return LeafStatus::Invalid;
    };
    if let Some(count) = count_opt {
        if count == 0 {
            return LeafStatus::Valid;
        }
        if ool_depth >= MAX_OOL_DEPTH {
            return LeafStatus::Invalid;
        }
        let Some(body_len) = (count as usize).checked_mul(elem_size as usize) else {
            return LeafStatus::Invalid;
        };
        if claim_ool_inline(cur, body_len).is_none() {
            return LeafStatus::Invalid;
        }
    }
    LeafStatus::Valid
}

/// Dispatch leaf types directly via tail calls; return `LeafStatus::Compound` for compound types.
#[curry::verified]
pub(crate) fn check_leaf(
    cur: &mut WalkCursor<'_>,
    tables: &[u32],
    type_idx: u32,
    off: usize,
    ool_depth: u32,
) -> LeafStatus {
    let idx = type_idx as usize;
    let Some(&hdr) = tables.get(idx) else {
        return LeafStatus::Invalid;
    };
    let op = hdr_opcode(hdr);
    let flags = hdr_flags(hdr);
    match op {
        OP_TRIVIAL => LeafStatus::Valid,
        OP_BOOL => leaf_from_bool(cur.buf.get(off).is_some_and(|&b| b <= 1)),
        OP_HANDLE => check_handle_op(cur, tables, idx, flags, off),
        OP_STRING => check_string_op(cur, tables, idx, flags, off, ool_depth),
        OP_TRIVIAL_VECTOR => check_trivial_vector_op(cur, tables, idx, flags, off, ool_depth),
        OP_STRICT_BITS | OP_STRICT_ENUM32 | OP_STRICT_ENUM64 => {
            check_strict_scalar_leaf(cur.buf, tables, idx, op, flags, off)
        }
        _ => LeafStatus::Compound,
    }
}
