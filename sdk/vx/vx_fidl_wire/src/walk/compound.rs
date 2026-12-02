// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compound type entry helpers (vector, array, struct, box, table, union).

use vx_core::slice::read_u64_le;
use vx_fidl_wire::{
    Envelope, FIDL_ALLOC_ABSENT, FIDL_ALLOC_PRESENT, FIDL_ENVELOPE_SIZE, FIDL_UNION_SIZE,
    validate_envelope, validate_table_header, validate_vector_header,
};

use crate::envelope::{check_known_envelope, push_sentinel_and_enter, skip_unknown_envelope};
use crate::format::{
    FLAG_FLEXIBLE, FLAG_NULLABLE, MAX_OOL_DEPTH, OP_ARRAY, OP_BOX, OP_STRUCT, OP_TABLE, OP_UNION,
    OP_VECTOR, TYPE_UNKNOWN, hdr_flags, hdr_inline_size, hdr_opcode, is_leaf_op,
};
use crate::leaf::check_leaf;
use crate::stack::{Frame, FrameKind, LeafStatus, WalkState, claim_ool};

/// Enter an `OP_VECTOR` (non-trivial element type).
#[curry::verified]
fn enter_vector(
    state: &mut WalkState<'_>,
    tables: &[u32],
    idx: usize,
    flags: u8,
    off: usize,
) -> bool {
    let Some(&max_count) = tables.get(idx + 1) else {
        return false;
    };
    let Some(&elem_idx) = tables.get(idx + 2) else {
        return false;
    };
    let Some(&elem_hdr) = tables.get(elem_idx as usize) else {
        return false;
    };
    let elem_size = hdr_inline_size(elem_hdr);
    let Some(end) = off.checked_add(16) else {
        return false;
    };
    let Some(hdr) = state.cur.buf.get(off..end) else {
        return false;
    };
    let nullable = (flags & FLAG_NULLABLE) != 0;
    let Some(count_opt) = validate_vector_header(hdr, max_count as u64, elem_size as u64, nullable)
    else {
        return false;
    };
    let Some(count) = count_opt else {
        return true;
    };
    if state.ool_depth >= MAX_OOL_DEPTH {
        return false;
    }
    let Some(body_len) = (count as usize).checked_mul(elem_size) else {
        return false;
    };
    let Some(start) = claim_ool(&mut state.cur, body_len) else {
        return false;
    };
    if count == 0 {
        return true;
    }
    let kind =
        if is_leaf_op(hdr_opcode(elem_hdr)) { FrameKind::SeqLeaf } else { FrameKind::SeqCompound };
    let frame = Frame {
        kind,
        ool_dec: 1,
        aux16: elem_size as u16,
        a: start as u32,
        b: elem_idx,
        c: count as u32,
    };
    if !state.stack.push(frame) {
        return false;
    }
    state.ool_depth += 1;
    true
}

/// Enter an `OP_ARRAY` (fixed-size inline array of non-trivial elements).
#[curry::verified]
fn enter_array(state: &mut WalkState<'_>, tables: &[u32], idx: usize, off: usize) -> bool {
    let Some(&count) = tables.get(idx + 1) else {
        return false;
    };
    let Some(&elem_idx) = tables.get(idx + 2) else {
        return false;
    };
    let Some(&elem_hdr) = tables.get(elem_idx as usize) else {
        return false;
    };
    let elem_size = hdr_inline_size(elem_hdr);
    if count == 0 {
        return true;
    }
    let kind =
        if is_leaf_op(hdr_opcode(elem_hdr)) { FrameKind::SeqLeaf } else { FrameKind::SeqCompound };
    let frame =
        Frame { kind, ool_dec: 0, aux16: elem_size as u16, a: off as u32, b: elem_idx, c: count };
    state.stack.push(frame)
}

/// Enter an `OP_STRUCT` (pushes a `FrameKind::Struct` if `num_ops > 0`).
#[curry::verified]
fn enter_struct(state: &mut WalkState<'_>, tables: &[u32], idx: usize, off: usize) -> bool {
    let Some(&num_ops) = tables.get(idx + 1) else {
        return false;
    };
    if num_ops == 0 {
        return true;
    }
    let frame = Frame {
        kind: FrameKind::Struct,
        ool_dec: 0,
        aux16: 0,
        a: off as u32,
        b: (idx + 2) as u32,
        c: num_ops,
    };
    state.stack.push(frame)
}

/// Finish entering a present `OP_BOX` after claiming `p` out-of-line.
#[curry::verified]
fn finish_present_box(state: &mut WalkState<'_>, tables: &[u32], inner_idx: u32, p: usize) -> bool {
    match check_leaf(&mut state.cur, tables, inner_idx, p, state.ool_depth + 1) {
        LeafStatus::Valid => true,
        LeafStatus::Invalid => false,
        LeafStatus::Compound => {
            push_sentinel_and_enter(state, tables, FrameKind::PopOol, 1, 0, inner_idx, p)
        }
    }
}

/// Enter an `OP_BOX` (8-byte presence indicator + out-of-line inner object).
#[curry::verified]
fn enter_box(state: &mut WalkState<'_>, tables: &[u32], idx: usize, off: usize) -> bool {
    let Some(&inner_idx) = tables.get(idx + 1) else {
        return false;
    };
    let Some(&inner_hdr) = tables.get(inner_idx as usize) else {
        return false;
    };
    if (off & 7) != 0 {
        return false;
    }
    let Some(presence) = read_u64_le(state.cur.buf, off) else {
        return false;
    };
    if presence == FIDL_ALLOC_ABSENT {
        return true;
    }
    if presence != FIDL_ALLOC_PRESENT || state.ool_depth >= MAX_OOL_DEPTH {
        return false;
    }
    let Some(p) = claim_ool(&mut state.cur, hdr_inline_size(inner_hdr)) else {
        return false;
    };
    finish_present_box(state, tables, inner_idx, p)
}

/// Enter an `OP_TABLE` (16-byte table header + out-of-line envelope array).
#[curry::verified]
fn enter_table(state: &mut WalkState<'_>, tables: &[u32], idx: usize, off: usize) -> bool {
    let Some(&num_known) = tables.get(idx + 1) else {
        return false;
    };
    if num_known >= u16::MAX as u32 {
        return false;
    }
    let Some(end) = off.checked_add(16) else {
        return false;
    };
    let Some(hdr) = state.cur.buf.get(off..end) else {
        return false;
    };
    let Some(max_ord) = validate_table_header(hdr, u32::MAX as u64) else {
        return false;
    };
    if max_ord == 0 {
        return true;
    }
    if state.ool_depth >= MAX_OOL_DEPTH {
        return false;
    }
    let Some(arr_len) = (max_ord as usize).checked_mul(FIDL_ENVELOPE_SIZE) else {
        return false;
    };
    let Some(rem) = state.cur.buf.len().checked_sub(state.cur.ool) else {
        return false;
    };
    if arr_len > rem {
        return false;
    }
    let p = state.cur.ool;
    state.cur.ool = p + arr_len;
    let frame = Frame {
        kind: FrameKind::Table,
        ool_dec: 1,
        aux16: 1,
        a: p as u32,
        b: (idx + 1) as u32,
        c: max_ord as u32,
    };
    if !state.stack.push(frame) {
        return false;
    }
    state.ool_depth += 1;
    true
}

/// Dispatch a present (`ordinal != 0`, `env != Zero`) union arm against `tables`.
#[curry::verified]
fn dispatch_union_arm(
    state: &mut WalkState<'_>,
    tables: &[u32],
    idx: usize,
    flags: u8,
    ordinal: u64,
    env_off: usize,
    env: Envelope,
) -> bool {
    let Some(&num_known) = tables.get(idx + 1) else {
        return false;
    };
    let known_type = if ordinal <= num_known as u64 {
        let Some(&t) = tables.get(idx + 1 + ordinal as usize) else {
            return false;
        };
        t
    } else {
        TYPE_UNKNOWN
    };
    if known_type != TYPE_UNKNOWN {
        check_known_envelope(state, tables, env_off, env, known_type)
    } else if (flags & FLAG_FLEXIBLE) != 0 {
        skip_unknown_envelope(&mut state.cur, env, state.ool_depth)
    } else {
        false
    }
}

/// Enter an `OP_UNION` (8-byte ordinal + 8-byte envelope, strict or flexible).
#[curry::verified]
fn enter_union(
    state: &mut WalkState<'_>,
    tables: &[u32],
    idx: usize,
    flags: u8,
    off: usize,
) -> bool {
    if (off & 7) != 0 {
        return false;
    }
    let Some(end) = off.checked_add(FIDL_UNION_SIZE) else {
        return false;
    };
    let Some(ordinal) = read_u64_le(state.cur.buf, off) else {
        return false;
    };
    let env_off = off + 8;
    let Some(env_slice) = state.cur.buf.get(env_off..end) else {
        return false;
    };
    let Some(env) = validate_envelope(env_slice) else {
        return false;
    };
    if ordinal == 0 {
        return env == Envelope::Zero && (flags & FLAG_NULLABLE) != 0;
    }
    if env == Envelope::Zero {
        return false;
    }
    dispatch_union_arm(state, tables, idx, flags, ordinal, env_off, env)
}

/// Enter a compound type descriptor at `type_idx` and byte offset `off`.
#[curry::verified]
pub(crate) fn enter_compound(
    state: &mut WalkState<'_>,
    tables: &[u32],
    type_idx: u32,
    off: usize,
) -> bool {
    let idx = type_idx as usize;
    let Some(&hdr) = tables.get(idx) else {
        return false;
    };
    let op = hdr_opcode(hdr);
    let flags = hdr_flags(hdr);
    match op {
        OP_VECTOR => enter_vector(state, tables, idx, flags, off),
        OP_ARRAY => enter_array(state, tables, idx, off),
        OP_STRUCT => enter_struct(state, tables, idx, off),
        OP_BOX => enter_box(state, tables, idx, off),
        OP_TABLE => enter_table(state, tables, idx, off),
        OP_UNION => enter_union(state, tables, idx, flags, off),
        _ => false,
    }
}
