// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Frame steppers, main non-recursive driver loop, and public validation entry points.

use vx_core::slice::read_u64_le;
use vx_fidl_wire::{
    FIDL_DYNAMIC_FLAGS_FLEXIBLE, FIDL_DYNAMIC_FLAGS_STRICT, FIDL_ENVELOPE_SIZE, FIDL_HEADER_SIZE,
    all_zero, check_header_with_flags, validate_envelope,
};
use vx_zx::HandleInfo;

use crate::compound::enter_compound;
use crate::envelope::{check_known_envelope, skip_unknown_envelope};
use crate::format::{
    OP_STRUCT, STRUCT_OP_PAD_BIT, TYPE_UNKNOWN, hdr_inline_size, hdr_opcode, is_leaf_op,
};
use crate::leaf::check_leaf;
use crate::stack::{
    FrameKind, LeafStatus, StructWalkCursor, StructWalkResult, WalkCursor, WalkStack, WalkState,
    claim_ool, pop_top_frame,
};

/// Shared inner loop for both `FrameKind::Struct` and flat root `OP_STRUCT` payloads:
/// validates pads and leaf fields in-place, updating `sw` if a compound child is hit.
///
/// Packs `(base_off: u32, ool_depth: u32)` into `base_and_depth` to minimize register pressure.
#[curry::verified]
fn walk_struct_ops(
    cur: &mut WalkCursor<'_>,
    tables: &[u32],
    base_and_depth: u64,
    sw: &mut StructWalkCursor,
) -> StructWalkResult {
    let base_off = (base_and_depth as u32) as usize;
    let ool_depth = (base_and_depth >> 32) as u32;
    let mut idx = sw.op_idx as usize;
    let mut r = sw.rem;
    while r > 0 {
        let (Some(&tag_off), Some(&arg)) = (tables.get(idx), tables.get(idx + 1)) else {
            return StructWalkResult::Invalid;
        };
        idx += 2;
        r -= 1;
        if (tag_off & STRUCT_OP_PAD_BIT) != 0 {
            let pad_off = base_off + (tag_off & 0x7fff_ffff) as usize;
            let Some(slice) = cur.buf.get(pad_off..pad_off + arg as usize) else {
                return StructWalkResult::Invalid;
            };
            if !all_zero(slice) {
                return StructWalkResult::Invalid;
            }
        } else {
            let field_off = base_off + tag_off as usize;
            sw.child_type = arg;
            sw.child_off = field_off as u32;
            match check_leaf(cur, tables, arg, field_off, ool_depth) {
                LeafStatus::Valid => {}
                LeafStatus::Invalid => return StructWalkResult::Invalid,
                LeafStatus::Compound => {
                    sw.op_idx = idx as u32;
                    sw.rem = r;
                    return StructWalkResult::Compound;
                }
            }
        }
    }
    sw.op_idx = idx as u32;
    sw.rem = 0;
    StructWalkResult::Done
}

/// Advance the top `FrameKind::Struct`, checking pads and leaf fields in-place until a
/// compound field is pushed or the struct finishes.
#[curry::verified]
fn step_struct_frame(state: &mut WalkState<'_>, tables: &[u32]) -> bool {
    let Some(f) = state.stack.top() else {
        return false;
    };
    let mut sw = StructWalkCursor { op_idx: f.b, rem: f.c, child_type: 0, child_off: 0 };
    let base_and_depth = (f.a as u64) | ((state.ool_depth as u64) << 32);
    match walk_struct_ops(&mut state.cur, tables, base_and_depth, &mut sw) {
        StructWalkResult::Done => {
            pop_top_frame(state);
            true
        }
        StructWalkResult::Invalid => false,
        StructWalkResult::Compound => {
            if let Some(slot) = state.stack.top_mut() {
                slot.b = sw.op_idx;
                slot.c = sw.rem;
            }
            enter_compound(state, tables, sw.child_type, sw.child_off as usize)
        }
    }
}

/// Advance a `FrameKind::SeqLeaf` (vector or array of leaf elements) in a tight loop.
#[curry::verified]
fn step_seq_leaf_frame(state: &mut WalkState<'_>, tables: &[u32]) -> bool {
    let Some(f) = state.stack.top() else {
        return false;
    };
    let elem_size = f.aux16 as usize;
    let elem_idx = f.b;
    let mut cur_off = f.a as usize;
    let mut rem = f.c;
    while rem > 0 {
        if check_leaf(&mut state.cur, tables, elem_idx, cur_off, state.ool_depth)
            != LeafStatus::Valid
        {
            return false;
        }
        cur_off += elem_size;
        rem -= 1;
    }
    pop_top_frame(state);
    true
}

/// Advance a `FrameKind::SeqCompound` (vector or array of compound elements) by one element.
#[curry::verified]
fn step_seq_compound_frame(state: &mut WalkState<'_>, tables: &[u32]) -> bool {
    let Some(f) = state.stack.top() else {
        return false;
    };
    if f.c == 0 {
        pop_top_frame(state);
        return true;
    }
    let this_off = f.a as usize;
    let Some(next_off) = f.a.checked_add(f.aux16 as u32) else {
        return false;
    };
    let next_rem = f.c - 1;
    if let Some(slot) = state.stack.top_mut() {
        slot.a = next_off;
        slot.c = next_rem;
    }
    enter_compound(state, tables, f.b, this_off)
}

/// Save table frame continuation and dispatch one non-zero table envelope slot.
#[curry::verified]
fn step_table_nonzero_slot(
    state: &mut WalkState<'_>,
    tables: &[u32],
    this_ord: u16,
    this_env_off: usize,
    next_rem: u32,
    next_ord: u16,
) -> bool {
    let Some(slot) = state.stack.top_mut() else {
        return false;
    };
    let known_idx = slot.b as usize;
    if next_rem == 0 {
        // Tail slot of a table: no further slots remain; convert in-place to `PopOol` so
        // the child envelope frame coalesces `ool_dec` without consuming an extra slot.
        slot.kind = FrameKind::PopOol;
    } else {
        slot.a = (this_env_off + FIDL_ENVELOPE_SIZE) as u32;
        slot.c = next_rem;
        slot.aux16 = next_ord;
    }
    let Some(&num_known) = tables.get(known_idx) else {
        return false;
    };
    let Some(env_slice) = state.cur.buf.get(this_env_off..this_env_off + FIDL_ENVELOPE_SIZE) else {
        return false;
    };
    let Some(env) = validate_envelope(env_slice) else {
        return false;
    };
    let field_type = if (this_ord as u32) <= num_known {
        let Some(&t) = tables.get(known_idx + this_ord as usize) else {
            return false;
        };
        t
    } else {
        TYPE_UNKNOWN
    };
    if field_type == TYPE_UNKNOWN {
        skip_unknown_envelope(&mut state.cur, env, state.ool_depth)
    } else {
        check_known_envelope(state, tables, this_env_off, env, field_type)
    }
}

/// Advance the top `FrameKind::Table`, skipping absent zero envelopes in-place and
/// tail-delegating the first non-zero slot to [`step_table_nonzero_slot`].
#[curry::verified]
fn step_table_frame(
    state: &mut WalkState<'_>,
    tables: &[u32],
    mut env_off: usize,
    mut rem: u32,
    mut cur_ord: u16,
) -> bool {
    while rem > 0 {
        let this_env_off = env_off;
        let this_ord = cur_ord;
        env_off += FIDL_ENVELOPE_SIZE;
        rem -= 1;
        cur_ord = cur_ord.saturating_add(1);
        let Some(word) = read_u64_le(state.cur.buf, this_env_off) else {
            return false;
        };
        if word == 0 {
            continue;
        }
        return step_table_nonzero_slot(state, tables, this_ord, this_env_off, rem, cur_ord);
    }
    pop_top_frame(state);
    true
}

/// Verify exact byte and handle consumption when popping a `FrameKind::EndEnv`.
#[curry::verified]
fn step_end_env_frame(state: &mut WalkState<'_>) -> bool {
    let Some(f) = state.stack.top() else {
        return false;
    };
    if state.cur.ool != f.a as usize || state.cur.next_handle != f.b as usize {
        return false;
    }
    pop_top_frame(state);
    true
}

/// Drive the explicit frame stack until empty or validation failure.
#[curry::verified]
fn run_walk_loop(state: &mut WalkState<'_>, tables: &[u32]) -> bool {
    while state.stack.sp > 0 {
        let Some(f) = state.stack.top() else {
            return false;
        };
        let ok = match f.kind {
            FrameKind::Struct => step_struct_frame(state, tables),
            FrameKind::SeqLeaf => step_seq_leaf_frame(state, tables),
            FrameKind::SeqCompound => step_seq_compound_frame(state, tables),
            FrameKind::Table => step_table_frame(state, tables, f.a as usize, f.c, f.aux16),
            FrameKind::EndEnv => step_end_env_frame(state),
            FrameKind::PopOol => {
                pop_top_frame(state);
                true
            }
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Fast path for leaf and flat root `OP_STRUCT` payloads: validates leaves and flat structs
/// directly without allocating `WalkStack`, returning `StructWalkResult::Compound` when the
/// root requires the explicit frame stack so [`validate_at`] can tail-call [`validate_compound_at`].
#[curry::verified]
fn validate_root_struct(
    tables: &[u32],
    root_idx: u32,
    root_hdr: u32,
    cur: &mut WalkCursor<'_>,
    primary_off: usize,
) -> StructWalkResult {
    let op = hdr_opcode(root_hdr);
    if is_leaf_op(op) {
        return if check_leaf(cur, tables, root_idx, primary_off, 0) == LeafStatus::Valid
            && cur.ool == cur.buf.len()
            && cur.next_handle == cur.handles.len()
        {
            StructWalkResult::Done
        } else {
            StructWalkResult::Invalid
        };
    }
    if op != OP_STRUCT {
        return StructWalkResult::Compound;
    }
    let idx = root_idx as usize;
    let Some(&num_ops) = tables.get(idx + 1) else {
        return StructWalkResult::Invalid;
    };
    let mut sw =
        StructWalkCursor { op_idx: (idx + 2) as u32, rem: num_ops, child_type: 0, child_off: 0 };
    match walk_struct_ops(cur, tables, primary_off as u32 as u64, &mut sw) {
        StructWalkResult::Done => {
            if cur.ool == cur.buf.len() && cur.next_handle == cur.handles.len() {
                StructWalkResult::Done
            } else {
                StructWalkResult::Invalid
            }
        }
        other => other,
    }
}

/// Validate a compound root type using the uninitialized explicit frame stack.
///
/// Packs `(root_idx, primary_off)` into `root_and_off` so all 8 scalar arguments fit in
/// AArch64 registers `x0..x7`, enabling a zero-overhead tail call from [`validate_at`].
#[curry::verified]
fn validate_compound_at(
    tables: &[u32],
    bytes: &[u8],
    handles: &[HandleInfo],
    root_and_off: u64,
    ool: usize,
) -> bool {
    let root_idx = root_and_off as u32;
    let primary_off = (root_and_off >> 32) as usize;
    let mut state = WalkState {
        cur: WalkCursor { buf: bytes, handles, ool, next_handle: 0 },
        ool_depth: 0,
        stack: WalkStack::new(),
    };
    enter_compound(&mut state, tables, root_idx, primary_off)
        && run_walk_loop(&mut state, tables)
        && state.cur.ool == bytes.len()
        && state.cur.next_handle == handles.len()
}

/// Validate a primary object starting at byte offset `primary_off` in 8-byte-aligned `bytes`,
/// verifying primary tail padding, all reachable out-of-line data, and full byte/handle exhaustion.
#[curry::verified]
fn validate_at(
    tables: &[u32],
    root_idx: u32,
    bytes: &[u8],
    handles: &[HandleInfo],
    primary_off: usize,
) -> bool {
    if ((bytes.as_ptr() as usize) & 7) != 0
        || bytes.len() > u32::MAX as usize
        || handles.len() > u32::MAX as usize
    {
        return false;
    }
    let Some(&root_hdr) = tables.get(root_idx as usize) else {
        return false;
    };
    let init_ool = {
        let mut cur = WalkCursor { buf: bytes, handles, ool: primary_off, next_handle: 0 };
        if claim_ool(&mut cur, hdr_inline_size(root_hdr)).is_none() {
            return false;
        }
        let ool = cur.ool;
        match validate_root_struct(tables, root_idx, root_hdr, &mut cur, primary_off) {
            StructWalkResult::Done => return true,
            StructWalkResult::Invalid => return false,
            StructWalkResult::Compound => ool,
        }
    };
    let root_and_off = (root_idx as u64) | ((primary_off as u64) << 32);
    validate_compound_at(tables, bytes, handles, root_and_off, init_ool)
}

// ============================================================================
// Public Entry Points
// ============================================================================

/// Validate a standalone FIDL v2 message payload (`bytes`, 8-byte aligned) and its
/// accompanying `handles` against coding table `tables` rooted at `root_idx`.
///
/// Matches `Fuchsia.Fidl.Wire.Schema.decodeValue`.
#[curry::verified]
pub fn validate(tables: &[u32], root_idx: u32, bytes: &[u8], handles: &[HandleInfo]) -> bool {
    validate_at(tables, root_idx, bytes, handles, 0)
}

/// Validate a complete FIDL v2 transactional message (16-byte header + optional body)
/// against coding table `tables` rooted at `root_idx` (`None` for empty body).
///
/// Per RFC-0138 (`0138_handling_unknown_interactions.md`), all 256 `dynamic_flags`
/// values (`0x00..=0xff`, including mismatched strictness bit 7 and reserved bits) are
/// accepted on known ordinals; `flexible` is retained in the signature for API/ABI stability.
///
/// Returns `Some(txid)` on success or `None` if header or body validation fails.
/// Matches `Fuchsia.Fidl.Wire.Schema.decodeTransactionalMsg`.
#[curry::verified]
pub fn validate_transactional(
    tables: &[u32],
    root_idx: Option<u32>,
    two_way: bool,
    flexible: bool,
    expected_ordinal: u64,
    bytes: &[u8],
    handles: &[HandleInfo],
) -> Option<u32> {
    let dyn_flags = if flexible { FIDL_DYNAMIC_FLAGS_FLEXIBLE } else { FIDL_DYNAMIC_FLAGS_STRICT };
    let txid = check_header_with_flags(bytes, expected_ordinal, two_way, dyn_flags, 0)?;
    if !two_way && txid != 0 {
        return None;
    }
    match root_idx {
        None => {
            if bytes.len() == FIDL_HEADER_SIZE && handles.is_empty() {
                Some(txid)
            } else {
                None
            }
        }
        Some(idx) => {
            if validate_at(tables, idx, bytes, handles, FIDL_HEADER_SIZE) {
                Some(txid)
            } else {
                None
            }
        }
    }
}
