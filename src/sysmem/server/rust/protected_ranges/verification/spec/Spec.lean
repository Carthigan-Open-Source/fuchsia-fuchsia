-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Assumptions
import Extracted

/-!
# Mathematical Specification of `sysmem_protected_ranges_core` (`spec/Spec.lean`)

This security-critical module (`spec/Spec.lean`, classified as High risk in
`RISK.md` and governed by `../REVIEW.md`) defines byte-set semantics,
non-overflowing range validity, and sorted-disjoint list invariants for
`sysmem_protected_ranges_core`.
-/

namespace SysmemProtectedRanges.Spec

open Aeneas.Std
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions

deriving instance DecidableEq for Range

/--
**Informal**: Exclusive mathematical end offset (`begin + length`) of range `r`
in unbounded natural numbers.
-/
def RangeEnd (r : Range) : Nat :=
  r.begin.val + r.length.val

/--
**Informal**: A range `r` is non-overflowing (`RangeNoOverflow`) iff
`r.begin + r.length ≤ u64::MAX` (it may be empty).
-/
def RangeNoOverflow (r : Range) : Prop :=
  RangeEnd r ≤ U64.max

/--
**Informal**: A range `r` is valid (`RangeValid`) iff it is non-empty
(`length > 0`) and its exclusive end offset does not overflow `u64`.
-/
def RangeValid (r : Range) : Prop :=
  0 < r.length.val ∧ RangeEnd r ≤ U64.max

/--
**Informal**: Byte address `addr` belongs to the half-open range
`[r.begin, r.begin + r.length)`.
-/
def InRange (r : Range) (addr : Nat) : Prop :=
  r.begin.val ≤ addr ∧ addr < RangeEnd r

/--
**Informal**: Two ranges `a` and `b` overlap (`RangesOverlap`) iff both are
non-empty and their half-open intervals share at least one byte address.
-/
def RangesOverlap (a b : Range) : Prop :=
  0 < a.length.val ∧ 0 < b.length.val ∧
  a.begin.val < RangeEnd b ∧ b.begin.val < RangeEnd a

/--
**Informal**: Byte address `addr` is covered by at least one range in list `rs`.
-/
def InRangeList (rs : List Range) (addr : Nat) : Prop :=
  ∃ r ∈ rs, InRange r addr

/--
**Informal**: Every range in `rs` is valid (`RangeValid`).
-/
def AllRangesValid (rs : List Range) : Prop :=
  ∀ r ∈ rs, RangeValid r

/--
**Informal**: A list of ranges is sorted and pairwise disjoint (`SortedDisjoint`)
iff every range is valid and every adjacent pair satisfies `r_i.end ≤ r_{i+1}.begin`.
-/
def SortedDisjoint : List Range → Prop
  | [] => True
  | [r] => RangeValid r
  | r₁ :: r₂ :: rest =>
      RangeValid r₁ ∧ RangeEnd r₁ ≤ r₂.begin.val ∧ SortedDisjoint (r₂ :: rest)

/--
**Informal**: A list of ranges is strictly sorted and maximally coalesced
(`SortedCoalesced`) iff every range is valid and every adjacent pair has a
strictly positive gap (`RangeEnd r₁ < r₂.begin`).
-/
def SortedCoalesced : List Range → Prop
  | [] => True
  | [r] => RangeValid r
  | r₁ :: r₂ :: rest =>
      RangeValid r₁ ∧ RangeEnd r₁ < r₂.begin.val ∧ SortedCoalesced (r₂ :: rest)

/--
**Informal**: Total number of bytes covered by a list of ranges, computed as
the sum of `length` fields in unbounded natural numbers.
-/
def sumLengths : List Range → Nat
  | [] => 0
  | r :: rest => r.length.val + sumLengths rest

/--
**Informal**: Number of bytes shared by two ranges `a` and `b` (`0` if they
are disjoint).
-/
def interLen (a b : Range) : Nat :=
  min (RangeEnd a) (RangeEnd b) - max a.begin.val b.begin.val

/--
**Informal**: Total number of bytes of range `r` that overlap ranges in `goal`
(equals the exact intersection size when `goal` is `SortedDisjoint`).
-/
def overlapLen (r : Range) : List Range → Nat
  | [] => 0
  | g :: rest => interLen r g + overlapLen r rest

/--
**Informal**: Excess-byte potential (`excessBytes ranges goal`): total number
of bytes covered by `ranges` that lie outside `goal`. Serves as a strictly
decreasing finite termination measure for incremental optimization steps.
-/
def excessBytes (ranges goal : List Range) : Nat :=
  match ranges with
  | [] => 0
  | r :: rest => (r.length.val - overlapLen r goal) + excessBytes rest goal

/--
**Informal**: State invariant (`GoalCompatible req ranges goal K`) relating
the coalesced required ranges `req`, the current active ranges `ranges`, the
target arrangement `goal`, and the logical range limit `K`: all three lists
are sorted and maximally coalesced, `1 ≤ K`, both `ranges` and `goal` have at
most `K` ranges and cover every byte of `req`, every range in `goal` starts
and ends on bytes of `req`, and either `goal.length = K` or `goal` covers no
bytes outside `req`.
-/
def GoalCompatible (req ranges goal : List Range) (K : Nat) : Prop :=
  SortedCoalesced req ∧
  SortedCoalesced ranges ∧
  SortedCoalesced goal ∧
  1 ≤ K ∧
  ranges.length ≤ K ∧
  goal.length ≤ K ∧
  (∀ addr, InRangeList req addr → InRangeList ranges addr) ∧
  (∀ addr, InRangeList req addr → InRangeList goal addr) ∧
  (∀ g ∈ goal, InRangeList req g.begin.val ∧ InRangeList req (RangeEnd g - 1)) ∧
  (goal.length = K ∨ ∀ addr, InRangeList goal addr → InRangeList req addr)

/--
**Informal**: Finite-step convergence predicate (`ReachesGoalIn goal K n ranges`):
starting from active arrangement `ranges`, repeatedly invoking
`plan_next_step` and `apply_step` under logical range limit `K` reaches
`ranges = goal` in exactly `n` steps (each step executing a non-`Done` action).
-/
inductive ReachesGoalIn (goal : List Range) (K : Usize) : Nat → List Range → Prop where
  | done (ranges : List Range) (h : ranges = goal) :
      ReachesGoalIn goal K 0 ranges
  | step (n : Nat) (ranges ranges' : List Range) (act : StepAction)
      (h_ne : ranges ≠ goal)
      (h_plan : ∀ s : Slice Range, s.val = ranges →
        ∀ gs : Slice Range, gs.val = goal →
          plan_next_step s gs K = .ok (some act))
      (h_not_done : act ≠ StepAction.Done)
      (h_apply : ∀ s : Slice Range, s.val = ranges →
        ∃ v, apply_step s act = .ok v ∧ v.val = ranges')
      (h_rest : ReachesGoalIn goal K n ranges') :
      ReachesGoalIn goal K (n + 1) ranges

/--
**Informal**: A list of ranges is sorted by non-decreasing `begin` offset
(`SortedByBegin`).
-/
def SortedByBegin : List Range → Prop
  | [] => True
  | [_] => True
  | r₁ :: r₂ :: rest => r₁.begin.val ≤ r₂.begin.val ∧ SortedByBegin (r₂ :: rest)

/--
**Informal**: Abstract hardware/VMO state (`HwState`) tracking the currently
active hardware protection ranges (`hw_ranges`) and the predicate of byte
addresses currently marked used (`used`, via `use_range` / `un_use_range`).
-/
structure HwState where
  hw_ranges : List Range
  used : Nat → Prop

/--
**Informal**: Single hardware operation transition (`HwOpStep req max_rc is_mod
st op st'`) enforcing all intra-operation hardware and TEE safety contracts:
transient HW range count `≤ max_rc`, no duplicate HW ranges on
`AddProtectedRange` or `ModProtectedRange`, continuous DMA protection and
non-overlap-during-zeroing under TEE disruption rules on `DelProtectedRange`
and `ModProtectedRange`, exact single-range non-overlapping coverage on
`ZeroProtectedSubRange`, and exact `UseRange` / `UnUseRange` pairing with no
double-use or un-using of protected bytes.
-/
def HwOpStep (req : List Range) (max_rc : Nat) (is_mod : Bool)
    (st : HwState) (op : HwOp) (st' : HwState) : Prop :=
  match op with
  | .UseRange u =>
      RangeValid u ∧
      (∀ a, InRange u a → ¬ st.used a) ∧
      st'.hw_ranges = st.hw_ranges ∧
      (∀ a, st'.used a ↔ st.used a ∨ InRange u a)
  | .UnUseRange u =>
      RangeValid u ∧
      (∀ a, InRange u a → st.used a ∧ ¬ InRangeList st.hw_ranges a) ∧
      st'.hw_ranges = st.hw_ranges ∧
      (∀ a, st'.used a ↔ st.used a ∧ ¬ InRange u a)
  | .AddProtectedRange r =>
      RangeValid r ∧
      r ∉ st.hw_ranges ∧
      st.hw_ranges.length + 1 ≤ max_rc ∧
      (∀ a, InRange r a → st.used a) ∧
      st'.hw_ranges = r :: st.hw_ranges ∧
      st'.used = st.used
  | .DelProtectedRange r =>
      r ∈ st.hw_ranges ∧
      (((∀ a, InRange r a → ¬ InRangeList req a) ∧
        (∀ a, InRange r a → ¬ InRangeList (st.hw_ranges.erase r) a)) ∨
       (∀ a, InRange r a → InRangeList (st.hw_ranges.erase r) a)) ∧
      st'.hw_ranges = st.hw_ranges.erase r ∧
      st'.used = st.used
  | .ModProtectedRange old_r new_r =>
      is_mod = true ∧
      old_r ∈ st.hw_ranges ∧
      RangeValid new_r ∧
      new_r ∉ st.hw_ranges.erase old_r ∧
      (old_r.begin = new_r.begin ∨ RangeEnd old_r = RangeEnd new_r) ∧
      (∀ a, InRange new_r a → st.used a) ∧
      (((∀ a, InRange old_r a → ¬ InRangeList req a) ∧
        (∀ a, InRange old_r a → ¬ InRangeList (st.hw_ranges.erase old_r) a)) ∨
       (∀ a, InRange old_r a → ¬ InRange new_r a →
         InRangeList (st.hw_ranges.erase old_r) a)) ∧
      st'.hw_ranges = new_r :: st.hw_ranges.erase old_r ∧
      st'.used = st.used
  | .ZeroProtectedSubRange sub =>
      RangeValid sub ∧
      (∃ r ∈ st.hw_ranges,
        (∀ a, InRange sub a → InRange r a) ∧
        (∀ r' ∈ st.hw_ranges, RangesOverlap sub r' → r' = r)) ∧
      st' = st

/--
**Informal**: Multi-step valid hardware trace (`ValidHwTrace req max_rc is_mod
st ops st'`): every operation in `ops` satisfies `HwOpStep` sequentially from
`st` to `st'`.
-/
inductive ValidHwTrace (req : List Range) (max_rc : Nat) (is_mod : Bool) :
    HwState → List HwOp → HwState → Prop where
  | nil (st : HwState) : ValidHwTrace req max_rc is_mod st [] st
  | cons (st st₁ st₂ : HwState) (op : HwOp) (ops : List HwOp)
      (hstep : HwOpStep req max_rc is_mod st op st₁)
      (hrest : ValidHwTrace req max_rc is_mod st₁ ops st₂) :
      ValidHwTrace req max_rc is_mod st (op :: ops) st₂

/--
**Informal**: Finite-step convergence predicate for `use_range`-free
optimization (`ReachesNoUseDone goal K n ranges`): repeatedly invoking
`plan_next_step_no_use` and `apply_step` reaches `StepAction.Done` in `n` steps
without ever returning `MergeThenSplit`.
-/
inductive ReachesNoUseDone (goal : List Range) (K : Usize) :
    Nat → List Range → List Range → Prop where
  | done (ranges : List Range)
      (h_plan : ∀ s : Slice Range, s.val = ranges →
        ∀ gs : Slice Range, gs.val = goal →
          plan_next_step_no_use s gs K = .ok (some StepAction.Done)) :
      ReachesNoUseDone goal K 0 ranges ranges
  | step (n : Nat) (ranges ranges' final : List Range) (act : StepAction)
      (h_plan : ∀ s : Slice Range, s.val = ranges →
        ∀ gs : Slice Range, gs.val = goal →
          plan_next_step_no_use s gs K = .ok (some act))
      (h_not_done : act ≠ StepAction.Done)
      (h_no_merge : ∀ a b c d, act ≠ StepAction.MergeThenSplit a b c d)
      (h_apply : ∀ s : Slice Range, s.val = ranges →
        ∃ v, apply_step s act = .ok v ∧ v.val = ranges')
      (h_rest : ReachesNoUseDone goal K n ranges' final) :
      ReachesNoUseDone goal K (n + 1) ranges final

end SysmemProtectedRanges.Spec
