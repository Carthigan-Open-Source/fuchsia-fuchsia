// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compact `&[u32]` coding-table opcodes, flags, and header-word helpers.

/// Maximum FIDL v2 out-of-line recursion depth (`FIDL_RECURSION_DEPTH`).
pub const MAX_OOL_DEPTH: u32 = 32;

/// Sentinel type index indicating an unknown/reserved table or union ordinal.
pub const TYPE_UNKNOWN: u32 = u32::MAX;

/// Unconstrained handle rights sentinel (`ZX_RIGHT_SAME_RIGHTS`), matching `Schema.lean`.
pub const ZX_RIGHT_SAME_RIGHTS: u32 = 0x8000_0000;

/// Type-header flag bit 0: value is nullable/optional.
pub const FLAG_NULLABLE: u8 = 0x01;

/// Type-header flag bit 1: union is flexible (allows unknown ordinals).
pub const FLAG_FLEXIBLE: u8 = 0x02;

/// Struct-op high bit: entry is a zero-padding interval `(off, len)` rather than a field.
pub const STRUCT_OP_PAD_BIT: u32 = 0x8000_0000;

/// Opcode 0: trivial type of `inline_size` bytes (scalars, trivial structs/arrays).
/// Layout: `[hdr]`.
pub const OP_TRIVIAL: u8 = 0;

/// Opcode 1: canonical FIDL `bool` (1 byte, must be `0` or `1`).
/// Layout: `[hdr(inline_size=1)]`.
pub const OP_BOOL: u8 = 1;

/// Opcode 2: strict bits over 1/2/4/8-byte unsigned integer (`flags = width`).
/// Layout: `[hdr(flags=w, inline_size=w), mask_lo, mask_hi]`.
pub const OP_STRICT_BITS: u8 = 2;

/// Opcode 3: strict enum over 1/2/4-byte integer (`flags = width`).
/// Layout: `[hdr(flags=w, inline_size=w), count, member_0, ..., member_{count-1}]`.
pub const OP_STRICT_ENUM32: u8 = 3;

/// Opcode 4: strict enum over 8-byte integer (`flags = 8`).
/// Layout: `[hdr(flags=8, inline_size=8), count, lo_0, hi_0, ..., lo_{count-1}, hi_{count-1}]`.
pub const OP_STRICT_ENUM64: u8 = 4;

/// Opcode 5: Zircon handle (`flags = FLAG_NULLABLE?`, `inline_size = 4`).
/// Layout: `[hdr, obj_type, req_rights]`.
pub const OP_HANDLE: u8 = 5;

/// Opcode 6: UTF-8 string (`flags = FLAG_NULLABLE?`, `inline_size = 16`).
/// Layout: `[hdr, max_len]` (`u32::MAX` for unbounded).
pub const OP_STRING: u8 = 6;

/// Opcode 7: vector of trivial elements (`flags = FLAG_NULLABLE?`, `inline_size = 16`).
/// Layout: `[hdr, max_count, elem_size]`.
pub const OP_TRIVIAL_VECTOR: u8 = 7;

/// Opcode 8: vector of non-trivial elements (`flags = FLAG_NULLABLE?`, `inline_size = 16`).
/// Layout: `[hdr, max_count, elem_idx]`.
pub const OP_VECTOR: u8 = 8;

/// Opcode 9: fixed-size array of non-trivial elements (`inline_size = count * elem_size`).
/// Layout: `[hdr, count, elem_idx]`.
pub const OP_ARRAY: u8 = 9;

/// Opcode 10: struct with gap/tail padding and non-trivial fields in ascending offset order.
/// Layout: `[hdr(inline_size), num_ops, op0_tag_off, op0_arg, ...]`.
/// - If `(tag_off & STRUCT_OP_PAD_BIT) != 0`: pad at `tag_off & 0x7fff_ffff` of length `arg`.
/// - Otherwise: field at offset `tag_off` with coding-table index `arg`.
pub const OP_STRUCT: u8 = 10;

/// Opcode 11: boxed (optional) out-of-line object (`inline_size = 8`).
/// Layout: `[hdr(inline_size=8), inner_idx]`.
pub const OP_BOX: u8 = 11;

/// Opcode 12: FIDL table (`inline_size = 16`).
/// Layout: `[hdr(inline_size=16), num_known, type_idx_ord1, ..., type_idx_ordN]`.
/// Reserved/unknown ordinals in `1..=num_known` carry `TYPE_UNKNOWN`.
pub const OP_TABLE: u8 = 12;

/// Opcode 13: FIDL union (`flags = FLAG_NULLABLE | FLAG_FLEXIBLE`, `inline_size = 16`).
/// Layout: `[hdr(flags, inline_size=16), num_known, type_idx_ord1, ..., type_idx_ordN]`.
/// Reserved/unknown ordinals in `1..=num_known` carry `TYPE_UNKNOWN`.
pub const OP_UNION: u8 = 13;

/// Pack a coding-table type header word from `(opcode, flags, inline_size)`.
#[inline(always)]
pub const fn type_header(opcode: u8, flags: u8, inline_size: u16) -> u32 {
    ((inline_size as u32) << 16) | ((flags as u32) << 8) | (opcode as u32)
}

/// Pack a struct padding op word (`STRUCT_OP_PAD_BIT | offset`).
#[inline(always)]
pub const fn struct_pad_op(offset: u32) -> u32 {
    STRUCT_OP_PAD_BIT | (offset & 0x7fff_ffff)
}

#[inline(always)]
pub(crate) const fn hdr_opcode(w: u32) -> u8 {
    (w & 0xff) as u8
}

#[inline(always)]
pub(crate) const fn hdr_flags(w: u32) -> u8 {
    ((w >> 8) & 0xff) as u8
}

#[inline(always)]
pub(crate) const fn hdr_inline_size(w: u32) -> usize {
    (w >> 16) as usize
}

#[inline(always)]
pub(crate) const fn is_leaf_op(op: u8) -> bool {
    op <= OP_TRIVIAL_VECTOR
}
