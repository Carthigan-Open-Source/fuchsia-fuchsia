// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pure-safe-Rust core for sysmem's hardware-protected memory range planner (`ProtectedRanges`).
//!
//! Designed for formal verification in Lean 4 via Charon + Aeneas: `#![no_std]` + `alloc`,
//! `#![forbid(unsafe_code)]`, panic-free on valid inputs, and operating over sorted `&[Range]`
//! slices.

#![no_std]
#![forbid(unsafe_code)]
// `Vec::new()` + `Vec::push(...)` translates cleanly in Charon/Aeneas without `vec![]` boxing.
#![allow(clippy::vec_init_then_push)]

extern crate alloc;

use alloc::vec::Vec;

/// Half-open byte range `[begin, begin + length)`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Range {
    pub begin: u64,
    pub length: u64,
}

/// Checked `a + b` returning `None` on `u64` overflow.
pub const fn checked_add_u64(a: u64, b: u64) -> Option<u64> {
    if a > u64::MAX - b { None } else { Some(a + b) }
}

/// Rounds `val` down to a multiple of `multiple`, returning `None` if `multiple == 0`.
pub const fn check_round_down_u64(val: u64, multiple: u64) -> Option<u64> {
    if multiple == 0 { None } else { Some((val / multiple) * multiple) }
}

/// Rounds `val` up to a multiple of `multiple`, returning `None` if `multiple == 0` or on `u64`
/// overflow.
pub const fn check_round_up_u64(val: u64, multiple: u64) -> Option<u64> {
    if multiple == 0 {
        return None;
    }
    let rem = val % multiple;
    if rem == 0 {
        Some(val)
    } else {
        let delta = multiple - rem;
        if val > u64::MAX - delta { None } else { Some(val + delta) }
    }
}

impl Range {
    /// Constructs a range `[begin, begin + length)`.
    pub const fn begin_length(begin: u64, length: u64) -> Self {
        Self { begin, length }
    }

    /// Constructs a range `[begin, end)`. Callers must ensure `end >= begin`.
    pub const fn begin_end(begin: u64, end: u64) -> Self {
        Self { begin, length: end - begin }
    }

    /// Returns the inclusive start offset.
    pub const fn begin(&self) -> u64 {
        self.begin
    }

    /// Returns the exclusive end offset (`begin + length`).
    ///
    /// # Panics
    ///
    /// Panics on `u64` overflow in overflow-checked builds; callers with untrusted inputs should
    /// use [`Self::checked_end`].
    pub const fn end(&self) -> u64 {
        self.begin + self.length
    }

    /// Returns the exclusive end offset `begin + length` if it does not overflow `u64`.
    pub const fn checked_end(&self) -> Option<u64> {
        checked_add_u64(self.begin, self.length)
    }

    /// Returns the length in bytes.
    pub const fn length(&self) -> u64 {
        self.length
    }

    /// Returns `true` if `length == 0`.
    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Returns `true` iff non-overflowing ranges `a` and `b` share at least one offset.
    pub const fn is_overlap(a: Range, b: Range) -> bool {
        if a.length == 0 || b.length == 0 {
            return false;
        }
        let a_end = match checked_add_u64(a.begin, a.length) {
            Some(e) => e,
            None => return false,
        };
        let b_end = match checked_add_u64(b.begin, b.length) {
            Some(e) => e,
            None => return false,
        };
        if a_end <= b.begin {
            return false;
        }
        if b_end <= a.begin {
            return false;
        }
        true
    }

    /// Returns the non-empty intersection of `a` and `b`, or `None` if disjoint or overflowing.
    pub const fn checked_intersect(a: Range, b: Range) -> Option<Range> {
        let a_end = match checked_add_u64(a.begin, a.length) {
            Some(e) => e,
            None => return None,
        };
        let b_end = match checked_add_u64(b.begin, b.length) {
            Some(e) => e,
            None => return None,
        };
        let new_begin = if a.begin >= b.begin { a.begin } else { b.begin };
        let new_end = if a_end <= b_end { a_end } else { b_end };
        if new_end <= new_begin {
            None
        } else {
            Some(Range { begin: new_begin, length: new_end - new_begin })
        }
    }
}

/// Returns `true` iff `a` is completely covered by `b` (and neither overflows `u64`).
pub const fn is_covered_by(a: Range, b: Range) -> bool {
    let a_end = match checked_add_u64(a.begin, a.length) {
        Some(e) => e,
        None => return false,
    };
    let b_end = match checked_add_u64(b.begin, b.length) {
        Some(e) => e,
        None => return false,
    };
    b.begin <= a.begin && b_end >= a_end
}

/// Returns `a - b` as `(leftover_left, leftover_right)` (either or both may be empty).
/// Returns `None` if `a` or `b` overflows `u64`.
pub const fn subtract_ranges(a: Range, b: Range) -> Option<(Range, Range)> {
    let a_end = match checked_add_u64(a.begin, a.length) {
        Some(e) => e,
        None => return None,
    };
    let b_end = match checked_add_u64(b.begin, b.length) {
        Some(e) => e,
        None => return None,
    };
    let left = if b.begin > a.begin {
        let left_end = if b.begin < a_end { b.begin } else { a_end };
        Range { begin: a.begin, length: left_end - a.begin }
    } else {
        Range { begin: a.begin, length: 0 }
    };
    let right = if b_end < a_end {
        let right_begin = if b_end > a.begin { b_end } else { a.begin };
        Range { begin: right_begin, length: a_end - right_begin }
    } else {
        Range { begin: a_end, length: 0 }
    };
    Some((left, right))
}

/// Aligns `range` outward to `alignment`: rounds `begin` down and `end` up.
/// Returns `None` if `alignment == 0` or `end` overflows `u64`.
pub const fn align_requested_range(range: Range, alignment: u64) -> Option<Range> {
    let end = match checked_add_u64(range.begin, range.length) {
        Some(e) => e,
        None => return None,
    };
    let aligned_start = match check_round_down_u64(range.begin, alignment) {
        Some(s) => s,
        None => return None,
    };
    let aligned_end = match check_round_up_u64(end, alignment) {
        Some(e) => e,
        None => return None,
    };
    Some(Range { begin: aligned_start, length: aligned_end - aligned_start })
}

/// Returns `true` iff any range in `ranges` overlaps `target`.
fn any_overlap(ranges: &[Range], target: Range) -> bool {
    let mut i = 0;
    while i < ranges.len() {
        if Range::is_overlap(target, ranges[i]) {
            return true;
        }
        i += 1;
    }
    false
}

/// Finds a range in `old_ranges` that has zero overlap with any range in `new_ranges`.
///
/// Deleting such a range is guaranteed to preserve continuous protection of every offset in
/// `old_ranges ∩ new_ranges`.
pub fn find_range_to_delete(old_ranges: &[Range], new_ranges: &[Range]) -> Option<Range> {
    let mut i = 0;
    while i < old_ranges.len() {
        let old_r = old_ranges[i];
        if !any_overlap(new_ranges, old_r) {
            return Some(old_r);
        }
        i += 1;
    }
    None
}

/// Computes `(min_overlapping_begin, max_overlapping_end)` across all ranges in `new_ranges`
/// that overlap `old_r`, or `None` if no range in `new_ranges` overlaps `old_r`.
fn overlap_span(old_r: Range, new_ranges: &[Range]) -> Option<(u64, u64)> {
    let mut span: Option<(u64, u64)> = None;
    let mut i = 0;
    while i < new_ranges.len() {
        let nr = new_ranges[i];
        if Range::is_overlap(old_r, nr) {
            let nr_end = nr.begin + nr.length;
            span = match span {
                None => Some((nr.begin, nr_end)),
                Some((cur_min, cur_max)) => {
                    let next_min = if nr.begin < cur_min { nr.begin } else { cur_min };
                    let next_max = if nr_end > cur_max { nr_end } else { cur_max };
                    Some((next_min, next_max))
                }
            };
        }
        i += 1;
    }
    span
}

/// Finds an `old_range` in `old_ranges` with a leading or trailing portion not overlapping any
/// range in `new_ranges`, returning `Some((old_range, shortened_range))`.
///
/// Always modifies strictly one end at a time (`shortened.begin == old.begin` or
/// `shortened.end == old.end`), and never removes any offset overlapping `new_ranges`.
pub fn find_range_to_shorten(old_ranges: &[Range], new_ranges: &[Range]) -> Option<(Range, Range)> {
    let mut i = 0;
    while i < old_ranges.len() {
        let old_r = old_ranges[i];
        let old_end = old_r.begin + old_r.length;
        if let Some((min_begin, max_end)) = overlap_span(old_r, new_ranges) {
            if min_begin > old_r.begin {
                if min_begin < old_end {
                    return Some((old_r, Range { begin: min_begin, length: old_end - min_begin }));
                }
            }
            if max_end < old_end {
                if max_end > old_r.begin {
                    return Some((
                        old_r,
                        Range { begin: old_r.begin, length: max_end - old_r.begin },
                    ));
                }
            }
        }
        i += 1;
    }
    None
}

/// Loop state for [`best_interior_gap_for`].
#[derive(Copy, Clone)]
struct GapScanState {
    best: Option<Range>,
    prev_end: Option<u64>,
}

/// Pure step function updating [`GapScanState`] with one overlapping `new_ranges` entry.
fn step_interior_gap(
    state: GapScanState,
    old_end: u64,
    old_interior: Range,
    nr: Range,
) -> GapScanState {
    let mut best = state.best;
    if let Some(pe) = state.prev_end {
        if pe < nr.begin {
            let gap = Range { begin: pe, length: nr.begin - pe };
            if is_covered_by(gap, old_interior) {
                let take = match best {
                    None => true,
                    Some(bg) => gap.length > bg.length,
                };
                if take {
                    best = Some(gap);
                }
            }
        }
    }
    let nr_end = nr.begin + nr.length;
    let clamped = if nr_end <= old_end { nr_end } else { old_end };
    GapScanState { best, prev_end: Some(clamped) }
}

/// Finds the largest gap between consecutive ranges in `new_ranges` that is strictly interior to
/// `old_r` (`old_r.begin < gap.begin` and `gap.end < old_r.end`).
fn best_interior_gap_for(old_r: Range, new_ranges: &[Range]) -> Option<Range> {
    if old_r.length <= 2 {
        return None;
    }
    let old_end = old_r.begin + old_r.length;
    let old_interior = Range { begin: old_r.begin + 1, length: old_r.length - 2 };
    let mut state = GapScanState { best: None, prev_end: None };
    let mut i = 0;
    while i < new_ranges.len() {
        let nr = new_ranges[i];
        if Range::is_overlap(old_r, nr) {
            state = step_interior_gap(state, old_end, old_interior, nr);
        }
        i += 1;
    }
    state.best
}

/// Finds the largest gap in `new_ranges` strictly interior to some range in `old_ranges`,
/// returning `Some((old_range, gap))`.
pub fn find_best_split(old_ranges: &[Range], new_ranges: &[Range]) -> Option<(Range, Range)> {
    let mut best: Option<(Range, Range)> = None;
    let mut i = 0;
    while i < old_ranges.len() {
        let old_r = old_ranges[i];
        if let Some(gap) = best_interior_gap_for(old_r, new_ranges) {
            let take = match best {
                None => true,
                Some((_, bg)) => gap.length > bg.length,
            };
            if take {
                best = Some((old_r, gap));
            }
        }
        i += 1;
    }
    best
}

/// Returns `true` iff `gap` is completely covered by some single range in `new_ranges`.
fn is_covered_by_any(gap: Range, new_ranges: &[Range]) -> bool {
    let mut i = 0;
    while i < new_ranges.len() {
        if is_covered_by(gap, new_ranges[i]) {
            return true;
        }
        i += 1;
    }
    false
}

/// Finds the smallest gap between two consecutive ranges `(prev, next)` in `old_ranges` that is
/// completely covered by a range in `new_ranges`, returning `Some((prev, next))`.
pub fn find_best_merge(old_ranges: &[Range], new_ranges: &[Range]) -> Option<(Range, Range)> {
    let mut best: Option<(u64, Range, Range)> = None;
    let mut i = 0;
    while i + 1 < old_ranges.len() {
        let prev = old_ranges[i];
        let next = old_ranges[i + 1];
        let prev_end = prev.begin + prev.length;
        if prev_end < next.begin {
            let gap = Range { begin: prev_end, length: next.begin - prev_end };
            if is_covered_by_any(gap, new_ranges) {
                let take = match best {
                    None => true,
                    Some((best_len, _, _)) => gap.length < best_len,
                };
                if take {
                    best = Some((gap.length, prev, next));
                }
            }
        }
        i += 1;
    }
    match best {
        Some((_, p, n)) => Some((p, n)),
        None => None,
    }
}

/// Returns `true` iff `sub_range` satisfies the TEE zeroing precondition against `active_ranges`:
/// `sub_range` is non-empty, does not overflow `u64`, is wholly covered by at least one range in
/// `active_ranges`, and overlaps strictly one range in `active_ranges` (no other range overlaps
/// `sub_range`).
pub fn can_zero_sub_range(active_ranges: &[Range], sub_range: Range) -> bool {
    if sub_range.length == 0 {
        return false;
    }
    if checked_add_u64(sub_range.begin, sub_range.length).is_none() {
        return false;
    }
    let mut covering_count: usize = 0;
    let mut overlapping_count: usize = 0;
    let mut i = 0;
    while i < active_ranges.len() {
        let r = active_ranges[i];
        if Range::is_overlap(sub_range, r) {
            if overlapping_count == usize::MAX {
                return false;
            }
            overlapping_count += 1;
            if is_covered_by(sub_range, r) {
                if covering_count == usize::MAX {
                    return false;
                }
                covering_count += 1;
            }
        }
        i += 1;
    }
    covering_count == 1 && overlapping_count == 1
}

/// Computes the exact sorted, disjoint list of sub-ranges of `query` that are NOT covered by any
/// range in sorted, disjoint `active_ranges`.
///
/// Guarantees that every byte in the returned ranges lies in `query` and outside every range in
/// `active_ranges`, so callers performing CPU unused-page guard checks never touch a protected
/// byte.
pub fn compute_unprotected_ranges(active_ranges: &[Range], query: Range) -> Vec<Range> {
    let mut out = Vec::new();
    if query.length == 0 {
        return out;
    }
    let query_end = match checked_add_u64(query.begin, query.length) {
        Some(e) => e,
        None => return out,
    };
    let mut cursor = query.begin;
    let mut i = 0;
    while i < active_ranges.len() && cursor < query_end {
        let r = active_ranges[i];
        let r_end = r.begin + r.length;
        if r_end <= cursor {
            i += 1;
            continue;
        }
        if r.begin >= query_end {
            break;
        }
        if r.begin > cursor {
            out.push(Range { begin: cursor, length: r.begin - cursor });
        }
        if r_end > cursor {
            cursor = if r_end < query_end { r_end } else { query_end };
        }
        i += 1;
    }
    if cursor < query_end {
        out.push(Range { begin: cursor, length: query_end - cursor });
    }
    out
}

/// Inserts `val` into `v` at index `idx` (`idx <= v.len()`), shifting later elements right.
fn vec_insert_at(v: &mut Vec<Range>, idx: usize, val: Range) {
    v.push(val);
    let mut i = v.len() - 1;
    while i > idx {
        v[i] = v[i - 1];
        i -= 1;
    }
    v[idx] = val;
}

/// Removes and returns the element at `idx` (`idx < v.len()`), preserving order.
fn vec_remove_at(v: &mut Vec<Range>, idx: usize) -> Range {
    let removed = v[idx];
    let last = v.len() - 1;
    let mut i = idx;
    while i < last {
        v[i] = v[i + 1];
        i += 1;
    }
    v.resize(last, removed);
    removed
}

/// Copies a `&[Range]` slice into a newly allocated `Vec<Range>`.
fn clone_slice(src: &[Range]) -> Vec<Range> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < src.len() {
        out.push(src[i]);
        i += 1;
    }
    out
}

/// Returns `true` iff `a` and `b` have identical lengths and elements.
fn slices_eq(a: &[Range], b: &[Range]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i].begin != b[i].begin || a[i].length != b[i].length {
            return false;
        }
        i += 1;
    }
    true
}

/// Returns `true` iff `a` is strictly ordered before `b` by `(length, begin)` descending.
const fn gap_gt_desc(a: Range, b: Range) -> bool {
    a.length > b.length || (a.length == b.length && a.begin > b.begin)
}

/// Finds the insertion index for `gap` in `v` (sorted descending by `(length, begin)`).
fn find_gap_insert_idx(v: &[Range], gap: Range) -> usize {
    let mut idx = 0;
    while idx < v.len() {
        if gap_gt_desc(gap, v[idx]) {
            break;
        }
        idx += 1;
    }
    idx
}

/// Inserts `gap` into `v` keeping `v` sorted by `(length, begin)` descending (largest-first,
/// breaking ties by larger `begin`), capped at at most `max_gaps` entries.
fn insert_gap_by_length_desc(v: &mut Vec<Range>, gap: Range, max_gaps: usize) {
    if max_gaps == 0 {
        return;
    }
    if v.len() >= max_gaps && !gap_gt_desc(gap, v[max_gaps - 1]) {
        return;
    }
    let idx = find_gap_insert_idx(v, gap);
    vec_insert_at(v, idx, gap);
    if v.len() > max_gaps {
        v.resize(max_gaps, gap);
    }
}

/// Inserts `gap` into `v` keeping `v` sorted by ascending `begin`.
fn insert_by_begin_asc(v: &mut Vec<Range>, gap: Range) {
    let mut idx = 0;
    while idx < v.len() {
        if gap.begin < v[idx].begin {
            break;
        }
        idx += 1;
    }
    vec_insert_at(v, idx, gap);
}

/// Builds the optimal set of at most `max_logical_range_count` hardware protection ranges
/// covering `coalesced_required` (sorted, maximally coalesced non-empty ranges).
///
/// Minimizes total covered bytes (maximizes loanable/unprotected bytes) by selecting the
/// `min(max_logical_range_count - 1, coalesced_required.len() - 1)` largest interior gaps and
/// forming the complementary ranges spanning `[first.begin, last.end)`.
pub fn build_goal_ranges(
    coalesced_required: &[Range],
    max_logical_range_count: usize,
) -> Vec<Range> {
    if coalesced_required.is_empty() || max_logical_range_count == 0 {
        return Vec::new();
    }
    if coalesced_required.len() <= max_logical_range_count {
        return clone_slice(coalesced_required);
    }

    // Collect the top `max_logical_range_count - 1` interior gaps sorted largest-first
    // (ties broken by larger begin), capping `gaps_desc` at `max_gaps` for O(R * K) time and O(K)
    // space.
    let max_gaps = max_logical_range_count - 1;
    let mut gaps_desc: Vec<Range> = Vec::new();
    let mut i = 0;
    while i + 1 < coalesced_required.len() {
        let left = coalesced_required[i];
        let right = coalesced_required[i + 1];
        let left_end = left.begin + left.length;
        if left_end < right.begin {
            insert_gap_by_length_desc(
                &mut gaps_desc,
                Range { begin: left_end, length: right.begin - left_end },
                max_gaps,
            );
        }
        i += 1;
    }

    // Sort the chosen gaps by ascending `begin`.
    let take_count = if max_gaps < gaps_desc.len() { max_gaps } else { gaps_desc.len() };
    let mut chosen_gaps: Vec<Range> = Vec::new();
    let mut j = 0;
    while j < take_count {
        insert_by_begin_asc(&mut chosen_gaps, gaps_desc[j]);
        j += 1;
    }

    let first_begin = coalesced_required[0].begin;
    let last_r = coalesced_required[coalesced_required.len() - 1];
    let last_end = last_r.begin + last_r.length;

    let mut goal: Vec<Range> = Vec::new();
    if chosen_gaps.is_empty() {
        goal.push(Range { begin: first_begin, length: last_end - first_begin });
        return goal;
    }

    let first_gap = chosen_gaps[0];
    goal.push(Range { begin: first_begin, length: first_gap.begin - first_begin });

    let mut k = 0;
    while k + 1 < chosen_gaps.len() {
        let g_prev = chosen_gaps[k];
        let g_next = chosen_gaps[k + 1];
        let g_prev_end = g_prev.begin + g_prev.length;
        goal.push(Range { begin: g_prev_end, length: g_next.begin - g_prev_end });
        k += 1;
    }

    let last_gap = chosen_gaps[chosen_gaps.len() - 1];
    let last_gap_end = last_gap.begin + last_gap.length;
    goal.push(Range { begin: last_gap_end, length: last_end - last_gap_end });
    goal
}

/// Incremental optimization action planned by [`plan_next_step`].
// `Debug` is intentionally omitted: deriving `Debug` on tuple-variant enums causes Charon/Aeneas
// to emit opaque `core::fmt` axioms in `Extracted.lean`, which fails the axiom-free audit.
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum StepAction {
    /// Active ranges already equal `goal_ranges`.
    Done,
    /// Delete a range disjoint from `goal_ranges`.
    Delete(Range),
    /// Shorten `old_range` to `new_range` (modifying strictly one end).
    Shorten(Range, Range),
    /// Split `range_to_split` around interior `gap`.
    Split(Range, Range),
    /// Merge `(first, second)` to reclaim a range slot, then split `(range_to_split, gap)`.
    MergeThenSplit(Range, Range, Range, Range),
}

/// Finds the index of `target` in `ranges`, or `None` if absent.
fn find_range_idx(ranges: &[Range], target: Range) -> Option<usize> {
    let mut i = 0;
    while i < ranges.len() {
        if ranges[i].begin == target.begin && ranges[i].length == target.length {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Applies a pure logical merge of adjacent ranges `(first, second)` to `ranges`.
fn apply_merge_vec(ranges: &[Range], first: Range, second: Range) -> Vec<Range> {
    let mut out = clone_slice(ranges);
    if let Some(idx) = find_range_idx(&out, first) {
        if idx + 1 < out.len()
            && out[idx + 1].begin == second.begin
            && out[idx + 1].length == second.length
        {
            let second_end = second.begin + second.length;
            let _ = vec_remove_at(&mut out, idx + 1);
            out[idx] = Range { begin: first.begin, length: second_end - first.begin };
        }
    }
    out
}

/// Applies a pure logical split of `range_to_split` around interior `gap` to `ranges`.
fn apply_split_vec(ranges: &mut Vec<Range>, range_to_split: Range, gap: Range) {
    if let Some(idx) = find_range_idx(ranges, range_to_split) {
        let orig_end = range_to_split.begin + range_to_split.length;
        let gap_end = gap.begin + gap.length;
        let left = Range { begin: range_to_split.begin, length: gap.begin - range_to_split.begin };
        let right = Range { begin: gap_end, length: orig_end - gap_end };
        ranges[idx] = left;
        vec_insert_at(ranges, idx + 1, right);
    }
}

/// Plans the next incremental optimization step from `ranges` toward `goal_ranges` under logical
/// range limit `max_logical_range_count`.
///
/// Mirrors `ProtectedRanges::step_toward_optimal_ranges_internal` (with `allow_use_range = true`):
/// returns `Some(StepAction::Done)` when `ranges == goal_ranges`, otherwise chooses Delete,
/// Shorten, Split, or MergeThenSplit. Returns `None` only if no case matches (proved unreachable
/// under valid invariants).
pub fn plan_next_step(
    ranges: &[Range],
    goal_ranges: &[Range],
    max_logical_range_count: usize,
) -> Option<StepAction> {
    if slices_eq(ranges, goal_ranges) {
        return Some(StepAction::Done);
    }
    // Priority:
    // * clean delete
    // * clean shorten
    // * if `ranges.len() < max_logical_range_count`: split (pick max size gap)
    // * else: merge (pick min size gap) then split (pick max size gap)
    if let Some(r) = find_range_to_delete(ranges, goal_ranges) {
        return Some(StepAction::Delete(r));
    }
    if let Some((old_r, new_r)) = find_range_to_shorten(ranges, goal_ranges) {
        return Some(StepAction::Shorten(old_r, new_r));
    }
    // Once we're done with splits, we're also done with merges (the count of implied splits is
    // always >= the count of implied merges).
    if let Some((range_to_split, gap)) = find_best_split(ranges, goal_ranges) {
        if ranges.len() < max_logical_range_count {
            return Some(StepAction::Split(range_to_split, gap));
        }
        // Merge first if we need to reclaim a range slot, since merge can fail (`use_range`)
        // and is easier to unwind before splitting.
        if let Some((first, second)) = find_best_merge(ranges, goal_ranges) {
            let merged = apply_merge_vec(ranges, first, second);
            // Re-find the best split because the merge may have merged `range_to_split`
            // with an adjacent range. Since we only merged, at least that gap still exists.
            if let Some((updated_split, updated_gap)) = find_best_split(&merged, goal_ranges) {
                return Some(StepAction::MergeThenSplit(first, second, updated_split, updated_gap));
            }
        }
    }
    None
}

/// Applies `action` to `ranges`, returning the updated sorted active range list.
pub fn apply_step(ranges: &[Range], action: StepAction) -> Vec<Range> {
    match action {
        StepAction::Done => clone_slice(ranges),
        StepAction::Delete(r) => {
            let mut out = clone_slice(ranges);
            if let Some(idx) = find_range_idx(&out, r) {
                let _ = vec_remove_at(&mut out, idx);
            }
            out
        }
        StepAction::Shorten(old_r, new_r) => {
            let mut out = clone_slice(ranges);
            if let Some(idx) = find_range_idx(&out, old_r) {
                out[idx] = new_r;
            }
            out
        }
        StepAction::Split(range_to_split, gap) => {
            let mut out = clone_slice(ranges);
            apply_split_vec(&mut out, range_to_split, gap);
            out
        }
        StepAction::MergeThenSplit(first, second, range_to_split, gap) => {
            let mut out = apply_merge_vec(ranges, first, second);
            apply_split_vec(&mut out, range_to_split, gap);
            out
        }
    }
}

/// Low-level hardware / VMO control operation emitted by `emit_op_*` functions.
// `Debug` is intentionally omitted: deriving `Debug` on tuple-variant enums causes Charon/Aeneas
// to emit opaque `core::fmt` axioms in `Extracted.lean`, which fails the axiom-free audit.
#[derive(Copy, Clone, Eq, PartialEq)]
pub enum HwOp {
    /// Commit / reclaim pages before covering them with a HW protection range.
    UseRange(Range),
    /// Decommit / loan pages after removing all HW protection ranges covering them.
    UnUseRange(Range),
    /// Add a HW-protected range.
    AddProtectedRange(Range),
    /// Delete an existing HW-protected range.
    DelProtectedRange(Range),
    /// Modify an existing HW-protected range (`old_range` -> `new_range`, one end only).
    ModProtectedRange(Range, Range),
    /// Zero a protected sub-range via the TEE.
    ZeroProtectedSubRange(Range),
}

/// Emits the hardware op sequence for `do_op_del_range`.
pub fn emit_op_del_range(old_range: Range) -> Vec<HwOp> {
    let mut ops = Vec::new();
    ops.push(HwOp::DelProtectedRange(old_range));
    ops.push(HwOp::UnUseRange(old_range));
    ops
}

/// Emits the hardware op sequence for `do_op_shorten_range`.
pub fn emit_op_shorten_range(
    old_range: Range,
    new_range: Range,
    is_mod_available: bool,
) -> Vec<HwOp> {
    let old_end = old_range.begin + old_range.length;
    let new_end = new_range.begin + new_range.length;
    let temp_range = if old_range.begin == new_range.begin {
        Range { begin: new_end, length: old_end - new_end }
    } else {
        Range { begin: old_range.begin, length: new_range.begin - old_range.begin }
    };
    let mut ops = Vec::new();
    ops.push(HwOp::AddProtectedRange(temp_range));
    if is_mod_available {
        ops.push(HwOp::ModProtectedRange(old_range, new_range));
    } else {
        ops.push(HwOp::AddProtectedRange(new_range));
        ops.push(HwOp::DelProtectedRange(old_range));
    }
    ops.push(HwOp::DelProtectedRange(temp_range));
    ops.push(HwOp::UnUseRange(temp_range));
    ops
}

/// Emits the hardware op sequence for `do_op_merge_ranges`.
pub fn emit_op_merge_ranges(
    first_range: Range,
    second_range: Range,
    is_mod_available: bool,
    is_dynamic: bool,
) -> Vec<HwOp> {
    let first_end = first_range.begin + first_range.length;
    let second_end = second_range.begin + second_range.length;
    let gap_going_away = Range { begin: first_end, length: second_range.begin - first_end };
    let new_range = Range { begin: first_range.begin, length: second_end - first_range.begin };
    let mut ops = Vec::new();
    ops.push(HwOp::UseRange(gap_going_away));
    if is_mod_available {
        ops.push(HwOp::ModProtectedRange(first_range, new_range));
        ops.push(HwOp::DelProtectedRange(second_range));
    } else {
        ops.push(HwOp::AddProtectedRange(new_range));
        ops.push(HwOp::DelProtectedRange(first_range));
        ops.push(HwOp::DelProtectedRange(second_range));
    }
    if is_dynamic {
        ops.push(HwOp::ZeroProtectedSubRange(gap_going_away));
    }
    ops
}

/// Emits the hardware op sequence for `do_op_split_range`.
pub fn emit_op_split_range(
    range_to_split: Range,
    new_gap_to_stop_using: Range,
    is_mod_available: bool,
) -> Vec<HwOp> {
    let orig_end = range_to_split.begin + range_to_split.length;
    let gap_end = new_gap_to_stop_using.begin + new_gap_to_stop_using.length;
    let new_left = Range {
        begin: range_to_split.begin,
        length: new_gap_to_stop_using.begin - range_to_split.begin,
    };
    let new_right = Range { begin: gap_end, length: orig_end - gap_end };
    let mut ops = Vec::new();
    ops.push(HwOp::AddProtectedRange(new_left));
    ops.push(HwOp::AddProtectedRange(new_gap_to_stop_using));
    if is_mod_available {
        ops.push(HwOp::ModProtectedRange(range_to_split, new_right));
    } else {
        ops.push(HwOp::AddProtectedRange(new_right));
        ops.push(HwOp::DelProtectedRange(range_to_split));
    }
    ops.push(HwOp::DelProtectedRange(new_gap_to_stop_using));
    ops.push(HwOp::UnUseRange(new_gap_to_stop_using));
    ops
}

/// Emits the hardware op sequence for `do_op_extend_range_end`.
pub fn emit_op_extend_range_end(old_range: Range, new_range: Range) -> Vec<HwOp> {
    let old_end = old_range.begin + old_range.length;
    let new_end = new_range.begin + new_range.length;
    let ext = Range { begin: old_end, length: new_end - old_end };
    let mut ops = Vec::new();
    ops.push(HwOp::UseRange(ext));
    ops.push(HwOp::AddProtectedRange(new_range));
    ops.push(HwOp::DelProtectedRange(old_range));
    ops
}

/// Emits the hardware op sequence for `try_coalesce_adjacent_active_ranges_at`.
pub fn emit_op_coalesce_adjacent(
    first_block: Range,
    second_block: Range,
    is_mod_available: bool,
) -> Vec<HwOp> {
    let second_end = second_block.begin + second_block.length;
    let new_range = Range { begin: first_block.begin, length: second_end - first_block.begin };
    let mut ops = Vec::new();
    if is_mod_available {
        ops.push(HwOp::ModProtectedRange(first_block, new_range));
        ops.push(HwOp::DelProtectedRange(second_block));
    } else {
        ops.push(HwOp::AddProtectedRange(new_range));
        ops.push(HwOp::DelProtectedRange(first_block));
        ops.push(HwOp::DelProtectedRange(second_block));
    }
    ops
}

/// Coalesces a slice of valid ranges sorted by ascending `begin` into a sorted, maximally
/// coalesced (`SortedCoalesced`) list covering the exact same set of bytes.
pub fn coalesce_sorted_ranges(required: &[Range]) -> Vec<Range> {
    let mut out: Vec<Range> = Vec::new();
    if required.is_empty() {
        return out;
    }
    let mut cur_begin = required[0].begin;
    let mut cur_end = required[0].begin + required[0].length;
    let mut i = 1;
    while i < required.len() {
        let r = required[i];
        let r_end = r.begin + r.length;
        if r.begin <= cur_end {
            if r_end > cur_end {
                cur_end = r_end;
            }
        } else {
            out.push(Range { begin: cur_begin, length: cur_end - cur_begin });
            cur_begin = r.begin;
            cur_end = r_end;
        }
        i += 1;
    }
    out.push(Range { begin: cur_begin, length: cur_end - cur_begin });
    out
}

/// Plan produced by [`plan_fixup_add`] for covering `new_required_range` during `add_range`.
// `Debug`, `Eq`, and `PartialEq` are intentionally omitted: deriving them on this enum (with
// tuple/Option payloads) causes Charon/Aeneas to emit opaque `core::fmt` / `core::cmp` axioms in
// `Extracted.lean`, which fails the axiom-free audit.
#[derive(Copy, Clone)]
pub enum FixupAddPlan {
    /// `new_required_range` is already wholly covered by an existing active range.
    AlreadyCovered,
    /// Active `ranges` was empty; add `new_required_range` directly.
    AddFirst(Range),
    /// Extend `old_range` to `new_range`, optionally coalescing with `next_range` if touching.
    ExtendEnd(Range, Range, Option<Range>),
    /// Prepend `adjusted` before `next_range` (coalescing if touching), and optionally merge
    /// `(merge_left, merge_right)` if adding exceeded `max_logical_range_count`.
    Prepend(Range, Option<Range>, Option<(Range, Range)>),
}

/// Plans the fixup steps for `fixup_ranges_during_add`.
pub fn plan_fixup_add(
    ranges: &[Range],
    goal_ranges: &[Range],
    new_required_range: Range,
    max_logical_range_count: usize,
) -> Option<FixupAddPlan> {
    if ranges.is_empty() {
        return Some(FixupAddPlan::AddFirst(new_required_range));
    }
    let new_req_end = new_required_range.begin + new_required_range.length;

    // Find the first index `after_idx` with `ranges[after_idx].begin > new_required_range.begin`.
    let mut after_idx = 0;
    while after_idx < ranges.len() {
        if ranges[after_idx].begin > new_required_range.begin {
            break;
        }
        after_idx += 1;
    }

    if after_idx > 0 {
        let prev_range = ranges[after_idx - 1];
        let prev_end = prev_range.begin + prev_range.length;
        if prev_range.begin <= new_required_range.begin && prev_end >= new_req_end {
            return Some(FixupAddPlan::AlreadyCovered);
        }
        let mut new_end = new_req_end;
        let mut coalesce_next: Option<Range> = None;
        if after_idx < ranges.len() {
            let next_range = ranges[after_idx];
            if next_range.begin <= new_end {
                new_end = next_range.begin;
                coalesce_next = Some(next_range);
            }
        }
        if new_end <= prev_end {
            return Some(FixupAddPlan::AlreadyCovered);
        }
        let extended = Range { begin: prev_range.begin, length: new_end - prev_range.begin };
        return Some(FixupAddPlan::ExtendEnd(prev_range, extended, coalesce_next));
    }

    // No prior range exists; `ranges[0]` is `next_range`.
    let next_range = ranges[0];
    let adj_end = if new_req_end < next_range.begin { new_req_end } else { next_range.begin };
    let adjusted =
        Range { begin: new_required_range.begin, length: adj_end - new_required_range.begin };
    if adj_end == next_range.begin {
        return Some(FixupAddPlan::Prepend(adjusted, Some(next_range), None));
    }
    if ranges.len() < max_logical_range_count {
        return Some(FixupAddPlan::Prepend(adjusted, None, None));
    }
    let mut with_added = clone_slice(ranges);
    vec_insert_at(&mut with_added, 0, adjusted);
    let merge_pair = match find_best_merge(&with_added, goal_ranges) {
        Some(pair) => pair,
        None => return None,
    };
    Some(FixupAddPlan::Prepend(adjusted, None, Some(merge_pair)))
}

/// Applies `plan` to `ranges`, modeling `use_range` success/failure (`primary_use_ok` for the
/// initial add/extend and `merge_use_ok` for an optional post-prepend merge) including OOM
/// rollback.
pub fn apply_fixup_add(
    ranges: &[Range],
    plan: FixupAddPlan,
    primary_use_ok: bool,
    merge_use_ok: bool,
) -> (bool, Vec<Range>) {
    match plan {
        FixupAddPlan::AlreadyCovered => (true, clone_slice(ranges)),
        FixupAddPlan::AddFirst(r) => {
            if !primary_use_ok {
                return (false, clone_slice(ranges));
            }
            let mut out = Vec::new();
            out.push(r);
            (true, out)
        }
        FixupAddPlan::ExtendEnd(old_r, new_r, coalesce_next) => {
            if !primary_use_ok {
                return (false, clone_slice(ranges));
            }
            let mut out = clone_slice(ranges);
            if let Some(idx) = find_range_idx(&out, old_r) {
                out[idx] = new_r;
                if let Some(next_r) = coalesce_next {
                    if idx + 1 < out.len()
                        && out[idx + 1].begin == next_r.begin
                        && out[idx + 1].length == next_r.length
                    {
                        let next_end = next_r.begin + next_r.length;
                        let _ = vec_remove_at(&mut out, idx + 1);
                        out[idx] = Range { begin: new_r.begin, length: next_end - new_r.begin };
                    }
                }
            }
            (true, out)
        }
        FixupAddPlan::Prepend(adjusted, coalesce_next, merge_pair) => {
            if !primary_use_ok {
                return (false, clone_slice(ranges));
            }
            let mut out = clone_slice(ranges);
            if let Some(next_r) = coalesce_next {
                if !out.is_empty() && out[0].begin == next_r.begin && out[0].length == next_r.length
                {
                    let next_end = next_r.begin + next_r.length;
                    out[0] = Range { begin: adjusted.begin, length: next_end - adjusted.begin };
                }
                return (true, out);
            }
            vec_insert_at(&mut out, 0, adjusted);
            match merge_pair {
                None => (true, out),
                Some((m_left, m_right)) => {
                    if !merge_use_ok {
                        // Roll back the prepended `adjusted` range.
                        let _ = vec_remove_at(&mut out, 0);
                        (false, out)
                    } else {
                        let merged = apply_merge_vec(&out, m_left, m_right);
                        (true, merged)
                    }
                }
            }
        }
    }
}

/// Plans the next optimization step when `allow_use_range == false` (used during
/// `fixup_ranges_during_delete`): performs Delete, Shorten, or Split without merging, and returns
/// `Some(StepAction::Done)` when `ranges == goal_ranges` or when no `use_range`-free step exists.
pub fn plan_next_step_no_use(
    ranges: &[Range],
    goal_ranges: &[Range],
    max_logical_range_count: usize,
) -> Option<StepAction> {
    if slices_eq(ranges, goal_ranges) {
        return Some(StepAction::Done);
    }
    if let Some(r) = find_range_to_delete(ranges, goal_ranges) {
        return Some(StepAction::Delete(r));
    }
    if let Some((old_r, new_r)) = find_range_to_shorten(ranges, goal_ranges) {
        return Some(StepAction::Shorten(old_r, new_r));
    }
    if let Some((range_to_split, gap)) = find_best_split(ranges, goal_ranges) {
        if ranges.len() < max_logical_range_count {
            return Some(StepAction::Split(range_to_split, gap));
        }
        return Some(StepAction::Done);
    }
    None
}

/// Filters `ranges` to retain only those ranges overlapping at least one range in `required`
/// (used at the end of `fixup_ranges_during_delete`).
pub fn filter_overlapping_ranges(ranges: &[Range], required: &[Range]) -> Vec<Range> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < ranges.len() {
        let r = ranges[i];
        if any_overlap(required, r) {
            out.push(r);
        }
        i += 1;
    }
    out
}

/// Sums the `length` of every range in `ranges`, returning `None` on `u64` overflow.
pub fn sum_range_lengths(ranges: &[Range]) -> Option<u64> {
    let mut total: u64 = 0;
    let mut i = 0;
    while i < ranges.len() {
        total = match checked_add_u64(total, ranges[i].length) {
            Some(v) => v,
            None => return None,
        };
        i += 1;
    }
    Some(total)
}

/// Computes loanable (unprotected) bytes `pool_size - ranges_bytes`, returning `None` if
/// `ranges_bytes > pool_size`.
pub const fn compute_loanable_bytes(pool_size: u64, ranges_bytes: u64) -> Option<u64> {
    if ranges_bytes > pool_size { None } else { Some(pool_size - ranges_bytes) }
}
