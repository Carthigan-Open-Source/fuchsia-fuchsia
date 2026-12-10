-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Proof.BaseLemmas
import Proof.GoalOptimality
import Proof.StepProgress
import Proof.LinearTermination
import Proof.HwOps
import Proof.CoalesceAndFixup

namespace SysmemProtectedRanges.Proof

open Aeneas Aeneas.Std Result
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions
open SysmemProtectedRanges.Spec
open SysmemProtectedRanges.Proof.Base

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
  obtain ⟨goal, hbuild, hgoal_sc, hgoal_len, hgoal_cov, hgoal_ends, hgoal_tight, hopt⟩ :=
    build_goal_ranges_optimal coalesced_required K hreq hK hrcap
  have hcompat : GoalCompatible coalesced_required.val ranges.val goal.val K.val :=
    ⟨hreq, hranges, hgoal_sc, hK, hrlen, hgoal_len, hcov, hgoal_cov, hgoal_ends, hgoal_tight⟩
  let gs : Slice Range := alloc.vec.Vec.deref goal
  have hgs_val : gs.val = goal.val := vec_deref_val goal
  obtain ⟨n, hn_le, hreach⟩ :=
    reaches_goal_of_compatible coalesced_required.val gs K hKcap
      (excessBytes ranges.val goal.val) ranges.val
      (by rw [hgs_val]; exact hcompat) (by rw [hgs_val])
  rw [hgs_val] at hn_le hreach
  exact ⟨goal, hbuild, ⟨n, hn_le, hreach⟩, hopt⟩

end SysmemProtectedRanges.Proof
