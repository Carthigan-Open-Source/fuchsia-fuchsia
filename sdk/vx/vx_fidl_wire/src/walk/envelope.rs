// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! FIDL v2 envelope validation helpers shared by tables and unions.

use vx_fidl_wire::Envelope;

use crate::compound::enter_compound;
use crate::format::{MAX_OOL_DEPTH, hdr_inline_size};
use crate::leaf::check_leaf;
use crate::stack::{FrameKind, LeafStatus, WalkCursor, WalkState, claim_ool, push_frame};

/// Skip a valid unknown flexible envelope (inline or out-of-line).
///
/// Per the FIDL v2 wire-format specification and upstream GIDL (`recursive_depth.gidl`),
/// traversing any present envelope (inline or out-of-line) increments recursion depth by 1.
#[curry::verified]
pub(crate) fn skip_unknown_envelope(
    cur: &mut WalkCursor<'_>,
    env: Envelope,
    ool_depth: u32,
) -> bool {
    if ool_depth >= MAX_OOL_DEPTH {
        return false;
    }
    match env {
        Envelope::Inline { num_handles, .. } => {
            let nh = num_handles as usize;
            let Some(rem_h) = cur.handles.len().checked_sub(cur.next_handle) else {
                return false;
            };
            if nh > rem_h {
                return false;
            }
            cur.next_handle += nh;
            true
        }
        Envelope::OutOfLine { num_bytes, num_handles } => {
            let nb = num_bytes as usize;
            let nh = num_handles as usize;
            let Some(rem_b) = cur.buf.len().checked_sub(cur.ool) else {
                return false;
            };
            let Some(rem_h) = cur.handles.len().checked_sub(cur.next_handle) else {
                return false;
            };
            if nb > rem_b || nh > rem_h {
                return false;
            }
            cur.ool += nb;
            cur.next_handle += nh;
            true
        }
        Envelope::Zero => false,
    }
}

/// Push a sentinel frame (`FrameKind::EndEnv` or `FrameKind::PopOol`) passed in scalar
/// registers (`ab = (a as u64) | ((b as u64) << 32)`, `aux16 = c = 0`), increment
/// `ool_depth` if `ool_dec != 0`, and tail-enter compound `type_idx` at `off`.
#[curry::verified]
pub(crate) fn push_sentinel_and_enter(
    state: &mut WalkState<'_>,
    tables: &[u32],
    kind: FrameKind,
    ool_dec: u8,
    ab: u64,
    type_idx: u32,
    off: usize,
) -> bool {
    if !push_frame(&mut state.stack, kind, ool_dec, 0, ab as u32, (ab >> 32) as u32, 0) {
        return false;
    }
    state.ool_depth += ool_dec as u32;
    enter_compound(state, tables, type_idx, off)
}

/// Validate a known inline envelope (`ty_size <= 4`).
///
/// Per the FIDL v2 wire-format specification and upstream GIDL (`recursive_depth.gidl`),
/// traversing any present envelope (inline or out-of-line) increments recursion depth by 1.
#[curry::verified]
fn check_known_inline_envelope(
    state: &mut WalkState<'_>,
    tables: &[u32],
    env_off: usize,
    value: u32,
    num_handles: u16,
    field_type_idx: u32,
    ty_size: usize,
) -> bool {
    if state.ool_depth >= MAX_OOL_DEPTH {
        return false;
    }
    if ty_size < 4 && (value >> (ty_size * 8)) != 0 {
        return false;
    }
    let expected_ool = state.cur.ool;
    let Some(expected_h) = state.cur.next_handle.checked_add(num_handles as usize) else {
        return false;
    };
    if expected_h > state.cur.handles.len() {
        return false;
    }
    match check_leaf(&mut state.cur, tables, field_type_idx, env_off, state.ool_depth + 1) {
        LeafStatus::Valid => state.cur.ool == expected_ool && state.cur.next_handle == expected_h,
        LeafStatus::Invalid => false,
        LeafStatus::Compound => {
            let ab = (expected_ool as u32 as u64) | ((expected_h as u32 as u64) << 32);
            push_sentinel_and_enter(
                state,
                tables,
                FrameKind::EndEnv,
                1,
                ab,
                field_type_idx,
                env_off,
            )
        }
    }
}

/// Validate a known out-of-line envelope (`ty_size > 4`).
#[curry::verified]
fn check_known_ool_envelope(
    state: &mut WalkState<'_>,
    tables: &[u32],
    num_bytes: u32,
    num_handles: u16,
    field_type_idx: u32,
    ty_size: usize,
) -> bool {
    if state.ool_depth >= MAX_OOL_DEPTH {
        return false;
    }
    let nb = num_bytes as usize;
    let nh = num_handles as usize;
    let Some(rem_b) = state.cur.buf.len().checked_sub(state.cur.ool) else {
        return false;
    };
    let Some(rem_h) = state.cur.handles.len().checked_sub(state.cur.next_handle) else {
        return false;
    };
    if nb > rem_b || nh > rem_h {
        return false;
    }
    let expected_ool = state.cur.ool + nb;
    let expected_h = state.cur.next_handle + nh;
    let Some(p) = claim_ool(&mut state.cur, ty_size) else {
        return false;
    };
    if state.cur.ool > expected_ool {
        return false;
    }
    match check_leaf(&mut state.cur, tables, field_type_idx, p, state.ool_depth + 1) {
        LeafStatus::Valid => state.cur.ool == expected_ool && state.cur.next_handle == expected_h,
        LeafStatus::Invalid => false,
        LeafStatus::Compound => {
            let ab = (expected_ool as u32 as u64) | ((expected_h as u32 as u64) << 32);
            push_sentinel_and_enter(state, tables, FrameKind::EndEnv, 1, ab, field_type_idx, p)
        }
    }
}

/// Dispatch a non-zero envelope for a known field/variant type index.
#[curry::verified]
pub(crate) fn check_known_envelope(
    state: &mut WalkState<'_>,
    tables: &[u32],
    env_off: usize,
    env: Envelope,
    field_type_idx: u32,
) -> bool {
    let Some(&hdr) = tables.get(field_type_idx as usize) else {
        return false;
    };
    let ty_size = hdr_inline_size(hdr);
    match env {
        Envelope::Inline { value, num_handles } => {
            if ty_size > 4 {
                return false;
            }
            check_known_inline_envelope(
                state,
                tables,
                env_off,
                value,
                num_handles,
                field_type_idx,
                ty_size,
            )
        }
        Envelope::OutOfLine { num_bytes, num_handles } => {
            if ty_size <= 4 {
                return false;
            }
            check_known_ool_envelope(state, tables, num_bytes, num_handles, field_type_idx, ty_size)
        }
        Envelope::Zero => false,
    }
}
