-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Assumptions
import Spec
import Proof
import Extracted

/-!
# Top-Level Verified Contract for `sysmem_protected_ranges_core` (`spec/Contract.lean`)

This security-critical module (`spec/Contract.lean`, classified as High risk in
`RISK.md` and governed by `../REVIEW.md`) states the top-level security and
correctness theorems for `//src/sysmem/server/rust/protected_ranges/core`,
delegates each proof body to `SysmemProtectedRanges.Proof`, and audits the
transitive axiom footprint of every theorem using `#print axioms`.
-/

namespace SysmemProtectedRanges.Contract

open Aeneas.Std
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions
open SysmemProtectedRanges.Spec

/--
**Informal**: `align_requested_range` never panics on any `range` and
`alignment`. Whenever it returns `some aligned`, `alignment > 0`, `aligned`
does not overflow `u64`, both `aligned.begin` and `RangeEnd aligned` are
multiples of `alignment`, and `aligned` covers every byte of `range`.
-/
theorem align_requested_range_spec (range : Range) (alignment : U64) :
    ∃ res, align_requested_range range alignment = .ok res ∧
      match res with
      | none => True
      | some aligned =>
          0 < alignment.val ∧
          RangeNoOverflow aligned ∧
          aligned.begin.val % alignment.val = 0 ∧
          RangeEnd aligned % alignment.val = 0 ∧
          ∀ addr, InRange range addr → InRange aligned addr := by
  exact SysmemProtectedRanges.Proof.align_requested_range_spec range alignment

#print axioms align_requested_range_spec

/--
**Informal**: `subtract_ranges a b` never panics on any `a` and `b`. Whenever
it returns `some (left, right)`, both `left` and `right` do not overflow `u64`,
they are disjoint, and their union is the exact byte-wise set difference
`a \ b`.
-/
theorem subtract_ranges_spec (a b : Range) :
    ∃ res, subtract_ranges a b = .ok res ∧
      match res with
      | none => ¬ (RangeNoOverflow a ∧ RangeNoOverflow b)
      | some (left, right) =>
          RangeNoOverflow left ∧
          RangeNoOverflow right ∧
          ¬ RangesOverlap left right ∧
          ∀ addr, (InRange left addr ∨ InRange right addr) ↔
            (InRange a addr ∧ ¬ InRange b addr) := by
  exact SysmemProtectedRanges.Proof.subtract_ranges_spec a b

#print axioms subtract_ranges_spec

/--
**Informal**: Continuous-protection safety of `find_range_to_delete`: on any
slices `old_ranges` and `new_ranges`, `find_range_to_delete` never panics; if
it returns `some r`, then `r ∈ old_ranges` and `r` has zero overlap with every
range in `new_ranges` (so deleting `r` cannot disrupt any byte in
`old_ranges ∩ new_ranges`).
-/
theorem find_range_to_delete_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_range_to_delete old_ranges new_ranges = .ok res ∧
      match res with
      | none => True
      | some r =>
          r ∈ old_ranges.val ∧
          ∀ nr ∈ new_ranges.val, ¬ RangesOverlap r nr := by
  exact SysmemProtectedRanges.Proof.find_range_to_delete_spec old_ranges new_ranges hold hnew

#print axioms find_range_to_delete_spec

/--
**Informal**: Continuous-protection and single-end-modification safety of
`find_range_to_shorten`: on valid `old_ranges` and `new_ranges`,
`find_range_to_shorten` never panics; if it returns `some (old_r, new_r)`,
then `old_r ∈ old_ranges`, `new_r` is a valid strict sub-range of `old_r`,
strictly one end is modified (`new_r.begin = old_r.begin` or
`RangeEnd new_r = RangeEnd old_r`), and every byte removed from `old_r`
(`InRange old_r addr ∧ ¬ InRange new_r addr`) lies outside `new_ranges`.
-/
theorem find_range_to_shorten_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_range_to_shorten old_ranges new_ranges = .ok res ∧
      match res with
      | none => True
      | some (old_r, new_r) =>
          old_r ∈ old_ranges.val ∧
          RangeValid new_r ∧
          old_r.begin.val ≤ new_r.begin.val ∧
          RangeEnd new_r ≤ RangeEnd old_r ∧
          new_r ≠ old_r ∧
          (new_r.begin = old_r.begin ∨ RangeEnd new_r = RangeEnd old_r) ∧
          ∀ addr, InRange old_r addr → ¬ InRange new_r addr →
            ¬ InRangeList new_ranges.val addr := by
  exact SysmemProtectedRanges.Proof.find_range_to_shorten_spec old_ranges new_ranges hold hnew

#print axioms find_range_to_shorten_spec

/--
**Informal**: Continuous-protection safety of `find_best_split`: on valid
`old_ranges` and sorted-disjoint `new_ranges`, `find_best_split` never panics;
if it returns `some (old_r, gap)`, then `old_r ∈ old_ranges`, `gap` is a valid
range strictly interior to `old_r` (`old_r.begin < gap.begin` and
`RangeEnd gap < RangeEnd old_r`), and `gap` has zero overlap with every range
in `new_ranges`.
-/
theorem find_best_split_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : SortedDisjoint new_ranges.val) :
    ∃ res, find_best_split old_ranges new_ranges = .ok res ∧
      match res with
      | none => True
      | some (old_r, gap) =>
          old_r ∈ old_ranges.val ∧
          RangeValid gap ∧
          old_r.begin.val < gap.begin.val ∧
          RangeEnd gap < RangeEnd old_r ∧
          ∀ nr ∈ new_ranges.val, ¬ RangesOverlap gap nr := by
  exact SysmemProtectedRanges.Proof.find_best_split_spec old_ranges new_ranges hold hnew

#print axioms find_best_split_spec

/--
**Informal**: Safety of `find_best_merge`: on sorted-disjoint `old_ranges` and
valid `new_ranges`, `find_best_merge` never panics; if it returns
`some (prev, next)`, then `prev ∈ old_ranges`, `next ∈ old_ranges`,
`RangeEnd prev < next.begin`, and the gap `[RangeEnd prev, next.begin)` is
wholly covered by some single range in `new_ranges`.
-/
theorem find_best_merge_spec
    (old_ranges new_ranges : Slice Range)
    (hold : SortedDisjoint old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_best_merge old_ranges new_ranges = .ok res ∧
      match res with
      | none => True
      | some (prev, next) =>
          prev ∈ old_ranges.val ∧
          next ∈ old_ranges.val ∧
          RangeEnd prev < next.begin.val ∧
          ∃ nr ∈ new_ranges.val,
            nr.begin.val ≤ RangeEnd prev ∧ next.begin.val ≤ RangeEnd nr := by
  exact SysmemProtectedRanges.Proof.find_best_merge_spec old_ranges new_ranges hold hnew

#print axioms find_best_merge_spec

/--
**Informal**: Exact TEE zeroing precondition (`can_zero_sub_range`): on valid
`active_ranges` and arbitrary `sub_range`, `can_zero_sub_range` never panics
and returns `true` if and only if `sub_range` is valid (`RangeValid sub_range`)
and there exists a unique index `i < active_ranges.len()` whose range overlaps
`sub_range`, and that unique range wholly covers `sub_range`.
-/
theorem can_zero_sub_range_spec
    (active_ranges : Slice Range) (sub_range : Range)
    (hactive : AllRangesValid active_ranges.val) :
    ∃ res, can_zero_sub_range active_ranges sub_range = .ok res ∧
      (res = true ↔
        RangeValid sub_range ∧
        ∃ i : Nat, ∃ hi : i < active_ranges.val.length,
          (∀ addr, InRange sub_range addr → InRange active_ranges.val[i] addr) ∧
          (∀ j : Nat, (hj : j < active_ranges.val.length) →
            RangesOverlap sub_range active_ranges.val[j] → j = i)) := by
  exact SysmemProtectedRanges.Proof.can_zero_sub_range_spec active_ranges sub_range hactive

#print axioms can_zero_sub_range_spec

/--
**Informal**: Unprotected-gap complement soundness
(`compute_unprotected_ranges`): on sorted-disjoint `active_ranges` with
capacity headroom (`CanEmitGaps active_ranges`) and any non-overflowing `query`,
`compute_unprotected_ranges` never panics and returns a sorted-disjoint vector
`out` whose byte set is the exact set difference `query \ active_ranges` (so
CPU unused-page guard checks never touch a protected byte).
-/
theorem compute_unprotected_ranges_spec
    (active_ranges : Slice Range) (query : Range)
    (hactive : SortedDisjoint active_ranges.val)
    (hcap : CanEmitGaps active_ranges)
    (hquery : RangeNoOverflow query) :
    ∃ out, compute_unprotected_ranges active_ranges query = .ok out ∧
      SortedDisjoint out.val ∧
      ∀ addr, InRangeList out.val addr ↔
        (InRange query addr ∧ ¬ InRangeList active_ranges.val addr) := by
  exact SysmemProtectedRanges.Proof.compute_unprotected_ranges_spec
    active_ranges query hactive hcap hquery

#print axioms compute_unprotected_ranges_spec

/--
**Informal**: Global optimality of `build_goal_ranges`: for any sorted,
maximally coalesced required ranges `coalesced_required` (with capacity
headroom `len + 1 ≤ Usize.max`) and logical range limit `K ≥ 1`,
`build_goal_ranges` never panics and produces a sorted, maximally coalesced
arrangement `goal` of at most `K` ranges that covers every byte of
`coalesced_required`, starts and ends every range on required bytes, and
covers at most as many total bytes (i.e., leaves at least as many unprotected
loanable bytes) as *any* other sorted-disjoint arrangement `other` of at most
`K` ranges covering `coalesced_required`.
-/
theorem build_goal_ranges_optimal
    (coalesced_required : Slice Range) (K : Usize)
    (hreq : SortedCoalesced coalesced_required.val)
    (hK : 1 ≤ K.val)
    (hcap : coalesced_required.val.length + 1 ≤ Usize.max) :
    ∃ goal, build_goal_ranges coalesced_required K = .ok goal ∧
      SortedCoalesced goal.val ∧
      goal.val.length ≤ K.val ∧
      (∀ addr, InRangeList coalesced_required.val addr → InRangeList goal.val addr) ∧
      (∀ g ∈ goal.val,
        InRangeList coalesced_required.val g.begin.val ∧
        InRangeList coalesced_required.val (RangeEnd g - 1)) ∧
      (goal.val.length = K.val ∨
        ∀ addr, InRangeList goal.val addr → InRangeList coalesced_required.val addr) ∧
      (∀ other : List Range,
        SortedDisjoint other →
        other.length ≤ K.val →
        (∀ addr, InRangeList coalesced_required.val addr → InRangeList other addr) →
        sumLengths goal.val ≤ sumLengths other) := by
  exact SysmemProtectedRanges.Proof.build_goal_ranges_optimal
    coalesced_required K hreq hK hcap

#print axioms build_goal_ranges_optimal

/--
**Informal**: Single-step progress and invariant preservation for
`plan_next_step` + `apply_step`: under `GoalCompatible req ranges goal K`
with `K + 1 ≤ Usize.max`, `plan_next_step` never panics and never returns
`none` (ruling out any stuck state). It returns `Done` iff `ranges = goal`;
otherwise it returns a non-`Done` action whose `apply_step` result `ranges'`
preserves `GoalCompatible` and strictly decreases `excessBytes ranges' goal`.
-/
theorem plan_next_step_progress
    (req : List Range) (ranges goal : Slice Range) (K : Usize)
    (hcompat : GoalCompatible req ranges.val goal.val K.val)
    (hcap : K.val + 1 ≤ Usize.max) :
    ∃ act, plan_next_step ranges goal K = .ok (some act) ∧
      (ranges.val = goal.val → act = StepAction.Done) ∧
      (ranges.val ≠ goal.val →
        act ≠ StepAction.Done ∧
        ∃ ranges', apply_step ranges act = .ok ranges' ∧
          GoalCompatible req ranges'.val goal.val K.val ∧
          excessBytes ranges'.val goal.val < excessBytes ranges.val goal.val) := by
  exact SysmemProtectedRanges.Proof.plan_next_step_progress
    req ranges goal K hcompat hcap

#print axioms plan_next_step_progress

/--
**Informal**: End-to-end finite-step convergence to a globally optimal final
arrangement: starting from any valid active arrangement `ranges` of at most
`K ≥ 1` ranges covering `coalesced_required` after the last incoming change,
repeatedly stepping via `plan_next_step` and `apply_step` stops in finitely
many steps (`n ≤ excessBytes ranges goal`) at the final arrangement
`goal = build_goal_ranges coalesced_required K`, and that final arrangement
covers at most as many total bytes as any other valid arrangement of at most
`K` ranges covering `coalesced_required`.
-/
theorem step_terminates_at_optimal_goal
    (coalesced_required ranges : Slice Range) (K : Usize)
    (hreq : SortedCoalesced coalesced_required.val)
    (hranges : SortedCoalesced ranges.val)
    (hK : 1 ≤ K.val)
    (hrlen : ranges.val.length ≤ K.val)
    (hKcap : K.val + 1 ≤ Usize.max)
    (hrcap : coalesced_required.val.length + 1 ≤ Usize.max)
    (hcov : ∀ addr, InRangeList coalesced_required.val addr → InRangeList ranges.val addr) :
    ∃ goal, build_goal_ranges coalesced_required K = .ok goal ∧
      (∃ n, n ≤ excessBytes ranges.val goal.val ∧
        ReachesGoalIn goal.val K n ranges.val) ∧
      (∀ other : List Range,
        SortedDisjoint other →
        other.length ≤ K.val →
        (∀ addr, InRangeList coalesced_required.val addr → InRangeList other addr) →
        sumLengths goal.val ≤ sumLengths other) := by
  exact SysmemProtectedRanges.Proof.step_terminates_at_optimal_goal
    coalesced_required ranges K hreq hranges hK hrlen hKcap hrcap hcov

#print axioms step_terminates_at_optimal_goal

/--
**Informal**: Tight linear `O(K)` step-count bound for incremental optimization
(`step_terminates_in_linear_steps`): under the same hypotheses as
`step_terminates_at_optimal_goal`, repeated `plan_next_step` + `apply_step`
reaches the globally optimal final arrangement `goal` in at most
`3 * ranges.len + goal.len` steps (hence at most `4 * K` steps, independent of
pool byte size).
-/
theorem step_terminates_in_linear_steps
    (coalesced_required ranges : Slice Range) (K : Usize)
    (hreq : SortedCoalesced coalesced_required.val)
    (hranges : SortedCoalesced ranges.val)
    (hK : 1 ≤ K.val)
    (hrlen : ranges.val.length ≤ K.val)
    (hKcap : K.val + 1 ≤ Usize.max)
    (hrcap : coalesced_required.val.length + 1 ≤ Usize.max)
    (hcov : ∀ addr, InRangeList coalesced_required.val addr → InRangeList ranges.val addr) :
    ∃ goal, build_goal_ranges coalesced_required K = .ok goal ∧
      (∃ n, n ≤ 3 * ranges.val.length + goal.val.length ∧
        ReachesGoalIn goal.val K n ranges.val) ∧
      (∀ other : List Range,
        SortedDisjoint other →
        other.length ≤ K.val →
        (∀ addr, InRangeList coalesced_required.val addr → InRangeList other addr) →
        sumLengths goal.val ≤ sumLengths other) := by
  exact SysmemProtectedRanges.Proof.step_terminates_in_linear_steps
    coalesced_required ranges K hreq hranges hK hrlen hKcap hrcap hcov

#print axioms step_terminates_in_linear_steps

/--
**Informal**: Intra-operation HW safety of `emit_op_del_range`: deleting an
active range `old_range` that has zero overlap with `req` executes a valid
`ValidHwTrace` removing `old_range` from `hw_ranges` and un-using exactly
`old_range`.
-/
theorem emit_op_del_safe
    (req hw_ranges : List Range) (old_range : Range) (max_rc : Nat) (is_mod : Bool)
    (hvalid : SortedCoalesced hw_ranges)
    (hmem : old_range ∈ hw_ranges)
    (hdisj : ∀ a, InRange old_range a → ¬ InRangeList req a) :
    ∃ ops, emit_op_del_range old_range = .ok ops ∧
      ∃ st', ValidHwTrace req max_rc is_mod
        { hw_ranges := hw_ranges, used := InRangeList hw_ranges } ops.val st' ∧
        (∀ r, r ∈ st'.hw_ranges ↔ r ∈ hw_ranges ∧ r ≠ old_range) ∧
        (∀ a, st'.used a ↔ InRangeList st'.hw_ranges a) := by
  exact SysmemProtectedRanges.Proof.emit_op_del_safe
    req hw_ranges old_range max_rc is_mod hvalid hmem hdisj

#print axioms emit_op_del_safe

/--
**Informal**: Intra-operation HW safety of `emit_op_shorten_range`: shortening
`old_range` to strict single-end sub-range `new_range` whose removed portion
does not overlap `req` (with `hw_ranges.length + (if is_mod then 1 else 2) ≤
max_rc`) executes a valid `ValidHwTrace` preserving continuous DMA protection
for `req`, respecting `max_rc` transiently, and leaving `hw_ranges` with
`old_range` replaced by `new_range` and `used` matching `hw_ranges`.
-/
theorem emit_op_shorten_safe
    (req hw_ranges : List Range) (old_range new_range : Range) (max_rc : Nat) (is_mod : Bool)
    (hvalid : SortedCoalesced hw_ranges)
    (hmem : old_range ∈ hw_ranges)
    (hnew : RangeValid new_range)
    (hsub : old_range.begin.val ≤ new_range.begin.val ∧ RangeEnd new_range ≤ RangeEnd old_range)
    (hstrict : new_range.length.val < old_range.length.val)
    (hone_end : old_range.begin = new_range.begin ∨ RangeEnd old_range = RangeEnd new_range)
    (hno_req : ∀ a, InRange old_range a → ¬ InRange new_range a → ¬ InRangeList req a)
    (hslots : hw_ranges.length + (if is_mod then 1 else 2) ≤ max_rc) :
    ∃ ops, emit_op_shorten_range old_range new_range is_mod = .ok ops ∧
      ∃ st', ValidHwTrace req max_rc is_mod
        { hw_ranges := hw_ranges, used := InRangeList hw_ranges } ops.val st' ∧
        (∀ r, r ∈ st'.hw_ranges ↔ (r ∈ hw_ranges ∧ r ≠ old_range) ∨ r = new_range) ∧
        (∀ a, st'.used a ↔ InRangeList st'.hw_ranges a) := by
  exact SysmemProtectedRanges.Proof.emit_op_shorten_safe
    req hw_ranges old_range new_range max_rc is_mod hvalid hmem hnew hsub hstrict
    hone_end hno_req hslots

#print axioms emit_op_shorten_safe

/--
**Informal**: Intra-operation HW safety of `emit_op_merge_ranges`: merging
adjacent active ranges `(first_range, second_range)` separated by an unused
gap (with `hw_ranges.length + (if is_mod then 0 else 1) ≤ max_rc`) executes a
valid `ValidHwTrace` that marks the gap used before HW modification, preserves
continuous DMA protection, satisfies the TEE zeroing precondition on the gap
when `is_dynamic = true`, and replaces `(first_range, second_range)` with the
merged range.
-/
theorem emit_op_merge_safe
    (req hw_ranges : List Range) (first_range second_range : Range)
    (max_rc : Nat) (is_mod is_dynamic : Bool)
    (hvalid : SortedCoalesced hw_ranges)
    (hadj : ∃ i, ∃ hi : i + 1 < hw_ranges.length,
      hw_ranges[i] = first_range ∧ hw_ranges[i + 1] = second_range)
    (hslots : hw_ranges.length + (if is_mod then 0 else 1) ≤ max_rc) :
    ∃ ops, emit_op_merge_ranges first_range second_range is_mod is_dynamic = .ok ops ∧
      ∃ st', ValidHwTrace req max_rc is_mod
        { hw_ranges := hw_ranges, used := InRangeList hw_ranges } ops.val st' ∧
        (∀ r, r ∈ st'.hw_ranges ↔
          (r ∈ hw_ranges ∧ r ≠ first_range ∧ r ≠ second_range) ∨
          (r.begin = first_range.begin ∧ RangeEnd r = RangeEnd second_range)) ∧
        (∀ a, st'.used a ↔ InRangeList st'.hw_ranges a) := by
  exact SysmemProtectedRanges.Proof.emit_op_merge_safe
    req hw_ranges first_range second_range max_rc is_mod is_dynamic hvalid hadj hslots

#print axioms emit_op_merge_safe

/--
**Informal**: Intra-operation HW safety of `emit_op_split_range`: splitting
`range_to_split` around a strictly interior `gap` disjoint from `req` (with
`hw_ranges.length + (if is_mod then 2 else 3) ≤ max_rc`) executes a valid
`ValidHwTrace` preserving continuous DMA protection via temporary overlap,
respecting `max_rc` transiently, and leaving `range_to_split` replaced by its
left and right halves with `gap` un-used.
-/
theorem emit_op_split_safe
    (req hw_ranges : List Range) (range_to_split gap : Range)
    (max_rc : Nat) (is_mod : Bool)
    (hvalid : SortedCoalesced hw_ranges)
    (hmem : range_to_split ∈ hw_ranges)
    (hgap : RangeValid gap)
    (hinter : range_to_split.begin.val < gap.begin.val ∧ RangeEnd gap < RangeEnd range_to_split)
    (hno_req : ∀ a, InRange gap a → ¬ InRangeList req a)
    (hslots : hw_ranges.length + (if is_mod then 2 else 3) ≤ max_rc) :
    ∃ ops, emit_op_split_range range_to_split gap is_mod = .ok ops ∧
      ∃ st', ValidHwTrace req max_rc is_mod
        { hw_ranges := hw_ranges, used := InRangeList hw_ranges } ops.val st' ∧
        (∀ a, InRangeList st'.hw_ranges a ↔ InRangeList hw_ranges a ∧ ¬ InRange gap a) ∧
        (∀ a, st'.used a ↔ InRangeList st'.hw_ranges a) := by
  exact SysmemProtectedRanges.Proof.emit_op_split_safe
    req hw_ranges range_to_split gap max_rc is_mod hvalid hmem hgap hinter hno_req hslots

#print axioms emit_op_split_safe

/--
**Informal**: Intra-operation HW safety of `emit_op_extend_range_end`:
extending `old_range` to `new_range` (`old_range.begin = new_range.begin`,
`RangeEnd old_range < RangeEnd new_range`, extension disjoint from all other
active ranges, `hw_ranges.length + 1 ≤ max_rc`) executes a valid `ValidHwTrace`
marking the extension used before adding `new_range` and deleting `old_range`
while 100% covered by `new_range`.
-/
theorem emit_op_extend_safe
    (req hw_ranges : List Range) (old_range new_range : Range)
    (max_rc : Nat) (is_mod : Bool)
    (hvalid : SortedCoalesced hw_ranges)
    (hmem : old_range ∈ hw_ranges)
    (hnew : RangeValid new_range)
    (hbegin : old_range.begin = new_range.begin)
    (hext : RangeEnd old_range < RangeEnd new_range)
    (hdisj : ∀ a, RangeEnd old_range ≤ a → a < RangeEnd new_range → ¬ InRangeList hw_ranges a)
    (hslots : hw_ranges.length + 1 ≤ max_rc) :
    ∃ ops, emit_op_extend_range_end old_range new_range = .ok ops ∧
      ∃ st', ValidHwTrace req max_rc is_mod
        { hw_ranges := hw_ranges, used := InRangeList hw_ranges } ops.val st' ∧
        (∀ r, r ∈ st'.hw_ranges ↔ (r ∈ hw_ranges ∧ r ≠ old_range) ∨ r = new_range) ∧
        (∀ a, st'.used a ↔ InRangeList st'.hw_ranges a) := by
  exact SysmemProtectedRanges.Proof.emit_op_extend_safe
    req hw_ranges old_range new_range max_rc is_mod hvalid hmem hnew hbegin hext hdisj hslots

#print axioms emit_op_extend_safe

/--
**Informal**: Intra-operation HW safety of `emit_op_coalesce_adjacent`:
coalescing two barely-touching active ranges (`RangeEnd first_block =
second_block.begin`, with `hw_ranges.length + (if is_mod then 0 else 1) ≤
max_rc`) executes a valid `ValidHwTrace` with zero `UseRange`/`UnUseRange`
calls, continuous coverage of all bytes, and exact merged post-state.
-/
theorem emit_op_coalesce_safe
    (req hw_ranges : List Range) (first_block second_block : Range)
    (max_rc : Nat) (is_mod : Bool)
    (hvalid : SortedDisjoint hw_ranges)
    (hfirst : first_block ∈ hw_ranges)
    (hsecond : second_block ∈ hw_ranges)
    (htouch : RangeEnd first_block = second_block.begin.val)
    (hslots : hw_ranges.length + (if is_mod then 0 else 1) ≤ max_rc) :
    ∃ ops, emit_op_coalesce_adjacent first_block second_block is_mod = .ok ops ∧
      ∃ st', ValidHwTrace req max_rc is_mod
        { hw_ranges := hw_ranges, used := InRangeList hw_ranges } ops.val st' ∧
        (∀ a, InRangeList st'.hw_ranges a ↔ InRangeList hw_ranges a) ∧
        (∀ a, st'.used a ↔ InRangeList st'.hw_ranges a) := by
  exact SysmemProtectedRanges.Proof.emit_op_coalesce_safe
    req hw_ranges first_block second_block max_rc is_mod hvalid hfirst hsecond htouch hslots

#print axioms emit_op_coalesce_safe

/--
**Informal**: Exact coalescing soundness of `coalesce_sorted_ranges`: given
valid ranges sorted by ascending `begin` (`required.len ≤ Usize.max`),
`coalesce_sorted_ranges` never panics and produces a `SortedCoalesced` vector
covering the exact same set of byte addresses as `required`.
-/
theorem coalesce_sorted_ranges_spec
    (required : Slice Range)
    (hvalid : AllRangesValid required.val)
    (hsorted : SortedByBegin required.val) :
    ∃ out, coalesce_sorted_ranges required = .ok out ∧
      SortedCoalesced out.val ∧
      ∀ addr, InRangeList out.val addr ↔ InRangeList required.val addr := by
  exact SysmemProtectedRanges.Proof.coalesce_sorted_ranges_spec required hvalid hsorted

#print axioms coalesce_sorted_ranges_spec

/--
**Informal**: Totality, soundness, and OOM rollback of `plan_fixup_add` +
`apply_fixup_add`: on valid `ranges` (`ranges.len ≤ K`, `K + 1 ≤ Usize.max`),
valid `goal` (`goal.len ≤ K`, covering `new_req` and overlapping every active
range in `ranges`), and a valid `new_req` that does not overshoot the next
active range (`∀ r ∈ ranges, new_req.begin < r.begin → RangeEnd new_req ≤
RangeEnd r`), `plan_fixup_add` is total (always returns `some plan`, never
panicking or returning `none`), and for any `use_range` outcomes
`(primary_use_ok, merge_use_ok)`, `apply_fixup_add` never panics, preserves
`SortedCoalesced` and `out.len ≤ K`, rolls back cleanly to `out = ranges` on
`ok = false`, and covers `ranges ∪ new_req` on `ok = true`.
-/
theorem fixup_add_spec
    (ranges goal : Slice Range) (new_req : Range) (K : Usize)
    (primary_use_ok merge_use_ok : Bool)
    (hranges : SortedCoalesced ranges.val)
    (hgoal : SortedCoalesced goal.val)
    (hnew : RangeValid new_req)
    (hK : 1 ≤ K.val)
    (hrlen : ranges.val.length ≤ K.val)
    (hglen : goal.val.length ≤ K.val)
    (hKcap : K.val + 1 ≤ Usize.max)
    (hgoal_cov_new : ∀ a, InRange new_req a → InRangeList goal.val a)
    (hactive_overlap_goal : ∀ r ∈ ranges.val, ∃ g ∈ goal.val, RangesOverlap r g)
    (hno_overshoot : ∀ r ∈ ranges.val, new_req.begin.val < r.begin.val →
      RangeEnd new_req ≤ RangeEnd r) :
    ∃ plan, plan_fixup_add ranges goal new_req K = .ok (some plan) ∧
      ∃ ok out, apply_fixup_add ranges plan primary_use_ok merge_use_ok = .ok (ok, out) ∧
        SortedCoalesced out.val ∧
        out.val.length ≤ K.val ∧
        (ok = false → out.val = ranges.val) ∧
        (ok = true → ∀ addr,
          (InRangeList ranges.val addr ∨ InRange new_req addr) → InRangeList out.val addr) := by
  exact SysmemProtectedRanges.Proof.fixup_add_spec
    ranges goal new_req K primary_use_ok merge_use_ok
    hranges hgoal hnew hK hrlen hglen hKcap hgoal_cov_new hactive_overlap_goal hno_overshoot

#print axioms fixup_add_spec

/--
**Informal**: Termination and invariant preservation of `fixup_ranges_during_delete`
(`plan_next_step_no_use` loop + `filter_overlapping_ranges`): under
`GoalCompatible req ranges goal K` with `K + 1 ≤ Usize.max`, repeated
`plan_next_step_no_use` + `apply_step` terminates in at most
`3 * ranges.len + goal.len` steps without ever issuing `MergeThenSplit`
(never calling `use_range`), reaching a `GoalCompatible` state `mid`; and
`filter_overlapping_ranges` on `mid` and `req` produces a `SortedCoalesced`
list `out` (`out.len ≤ K`) that still covers all of `req` and retains only
ranges overlapping `req`.
-/
theorem fixup_delete_spec
    (req ranges goal : Slice Range) (K : Usize)
    (hcompat : GoalCompatible req.val ranges.val goal.val K.val)
    (hKcap : K.val + 1 ≤ Usize.max) :
    ∃ n mid, n ≤ 3 * ranges.val.length + goal.val.length ∧
      ReachesNoUseDone goal.val K n ranges.val mid ∧
      GoalCompatible req.val mid goal.val K.val ∧
      ∀ smid : Slice Range, smid.val = mid →
        ∃ out, filter_overlapping_ranges smid req = .ok out ∧
          SortedCoalesced out.val ∧
          out.val.length ≤ K.val ∧
          (∀ addr, InRangeList req.val addr → InRangeList out.val addr) ∧
          (∀ r ∈ out.val, ∃ q ∈ req.val, RangesOverlap r q) := by
  exact SysmemProtectedRanges.Proof.fixup_delete_spec req ranges goal K hcompat hKcap

#print axioms fixup_delete_spec

/--
**Informal**: Byte-accounting and underflow-freedom (`ranges_bytes_bounded_by_pool`):
for any `SortedDisjoint` list of ranges all contained within `[pool_base,
pool_base + pool_size)` (with `pool_base + pool_size ≤ U64.max`),
`sum_range_lengths ranges` never overflows and equals `sumLengths ranges ≤
pool_size`, and `compute_loanable_bytes pool_size total` succeeds with
`loan + total = pool_size` (ruling out subtraction underflow in
`get_efficiency`, `get_loanable_ratio`, and `get_loanable_bytes`).
-/
theorem ranges_bytes_bounded_by_pool
    (ranges : Slice Range) (pool_base pool_size : U64)
    (hdisj : SortedDisjoint ranges.val)
    (hpool : pool_base.val + pool_size.val ≤ U64.max)
    (hin : ∀ r ∈ ranges.val,
      pool_base.val ≤ r.begin.val ∧ RangeEnd r ≤ pool_base.val + pool_size.val) :
    ∃ total, sum_range_lengths ranges = .ok (some total) ∧
      total.val = sumLengths ranges.val ∧
      total.val ≤ pool_size.val ∧
      ∃ loan, compute_loanable_bytes pool_size total = .ok (some loan) ∧
        loan.val + total.val = pool_size.val := by
  exact SysmemProtectedRanges.Proof.ranges_bytes_bounded_by_pool
    ranges pool_base pool_size hdisj hpool hin

#print axioms ranges_bytes_bounded_by_pool

end SysmemProtectedRanges.Contract
