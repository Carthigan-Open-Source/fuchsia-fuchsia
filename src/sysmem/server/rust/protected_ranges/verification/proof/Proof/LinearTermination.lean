-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Extracted
import Assumptions
import Spec
import Proof.BaseLemmas
import Proof.GoalOptimality
import Proof.StepProgress

set_option maxRecDepth 8192
set_option maxHeartbeats 800000

/-!
# Tight Linear Step-Count Bound for Incremental Optimization (`proof/Proof/LinearTermination.lean`)

Discharges Theorem 12 declared in `spec/Contract.lean`:
- `SysmemProtectedRanges.Proof.step_terminates_in_linear_steps`

Defines a structural potential `stepBudget (ranges goal : List Range) : Nat`
bounded by `2 * ranges.length + goal.length ≤ 3 * ranges.length + goal.length`,
proves that every non-`Done` step of `plan_next_step` + `apply_step` strictly
decreases `stepBudget`, and inducts on `stepBudget` to obtain an `O(K)` step
bound (`n ≤ 3 * ranges.length + goal.length`).
-/

namespace SysmemProtectedRanges.Proof

open Aeneas Aeneas.Std Result
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions
open SysmemProtectedRanges.Spec

-- ============================================================================
-- 1. Loop, Scalar, Slice, and Vec Helpers
-- ============================================================================

private theorem loop_done {α β : Type _} (body : α → Result (ControlFlow α β)) (x : α) (r : β)
    (h : body x = ok (.done r)) :
    loop body x = ok r := by
  conv => lhs; rw [loop]
  simp [h, bind_ok]

private theorem loop_cont {α β : Type _} (body : α → Result (ControlFlow α β)) (x y : α)
    (h : body x = ok (.cont y)) :
    loop body x = loop body y := by
  conv => lhs; rw [loop]
  simp [h, bind_ok]

private theorem uscalar_max_usize : UScalar.max .Usize = Usize.max := by
  rcases System.Platform.numBits_eq with h | h <;>
    simp [UScalar.max, UScalarTy.numBits, Usize.max, Usize.numBits, h]

private theorem uscalar_max_u64 : UScalar.max .U64 = U64.max := by
  simp [UScalarTy.numBits, U64.max, U64.numBits]

private theorem usize_max_ge_one : 1 ≤ Usize.max := by
  rcases System.Platform.numBits_eq with h | h <;>
    simp [Usize.max, Usize.numBits, h]

private theorem u64_val_le_max (x : Std.U64) : x.val ≤ U64.max := by
  scalar_tac

private theorem usize_val_le_max (x : Std.Usize) : x.val ≤ Usize.max := by
  scalar_tac

private theorem u64_MAX_val : core.num.U64.MAX.val = U64.max := by
  simp [core.num.U64.MAX, U64.max, U64.numBits, U64.rMax]

private theorem slice_len_val {α : Type _} (s : Slice α) :
    (Slice.len s).val = s.val.length := by
  simp [Slice.len]

private theorem slice_length_le_max {α : Type _} (s : Slice α) :
    s.val.length ≤ Usize.max := by
  have h := usize_val_le_max (Slice.len s)
  rwa [slice_len_val] at h

private theorem slice_index_ok {α : Type _} (s : Slice α) (i : Std.Usize)
    (h : i.val < s.val.length) :
    Slice.index_usize s i = ok (s.val[i.val]'h) := by
  simp [Slice.index_usize, List.getElem?_eq_getElem h]

private theorem uscalar_add_ok {ty : UScalarTy} (x y : UScalar ty)
    (h : x.val + y.val ≤ UScalar.max ty) :
    ∃ z : UScalar ty, (x + y : Result (UScalar ty)) = ok z ∧ z.val = x.val + y.val := by
  have heq := UScalar.add_equiv x y
  split at heq
  · rename_i z hm
    exact ⟨z, Result.match.isOk.mp hm, heq.2.1⟩
  · exfalso; apply heq
    have : 0 < 2 ^ ty.numBits := by simp
    simp only [UScalar.inBounds, UScalar.max] at h ⊢; omega
  · contradiction

private theorem u64_add_ok (x y : Std.U64) (h : x.val + y.val ≤ U64.max) :
    ∃ z : Std.U64, (x + y : Result Std.U64) = ok z ∧ z.val = x.val + y.val :=
  uscalar_add_ok x y (by rwa [uscalar_max_u64])

private theorem usize_add_ok (x y : Std.Usize) (h : x.val + y.val ≤ Usize.max) :
    ∃ z : Std.Usize, (x + y : Result Std.Usize) = ok z ∧ z.val = x.val + y.val :=
  uscalar_add_ok x y (by rwa [uscalar_max_usize])

private theorem uscalar_sub_ok {ty : UScalarTy} (x y : UScalar ty)
    (h : y.val ≤ x.val) :
    ∃ z : UScalar ty, (x - y : Result (UScalar ty)) = ok z ∧ z.val = x.val - y.val := by
  have heq := UScalar.sub_equiv x y
  split at heq
  · rename_i z hm
    exact ⟨z, Result.match.isOk.mp hm, by omega⟩
  · omega
  · contradiction

private theorem u64_sub_ok (x y : Std.U64) (h : y.val ≤ x.val) :
    ∃ z : Std.U64, (x - y : Result Std.U64) = ok z ∧ z.val = x.val - y.val :=
  uscalar_sub_ok x y h

private theorem usize_sub_ok (x y : Std.Usize) (h : y.val ≤ x.val) :
    ∃ z : Std.Usize, (x - y : Result Std.Usize) = ok z ∧ z.val = x.val - y.val :=
  uscalar_sub_ok x y h

private theorem vec_new_val {α : Type _} : (alloc.vec.Vec.new α).val = [] := rfl

private theorem vec_len_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.len v).val = v.val.length := by
  simp [alloc.vec.Vec.len]

private theorem vec_deref_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.deref v).val = v.val := by
  simp [alloc.vec.Vec.deref]

private theorem vec_index_ok {α : Type _} (v : alloc.vec.Vec α) (i : Std.Usize)
    (h : i.val < v.val.length) :
    alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice α) v i = ok (v.val[i.val]'h) := by
  simp [alloc.vec.Vec.index_slice_index, alloc.vec.Vec.index_usize, List.getElem?_eq_getElem h]

private theorem vec_index_mut_ok {α : Type _} (v : alloc.vec.Vec α) (i : Std.Usize)
    (h : i.val < v.val.length) :
    alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice α) v i =
      ok (v.val[i.val]'h, v.set i) := by
  simp [alloc.vec.Vec.index_mut_slice_index, alloc.vec.Vec.index_mut_usize,
    alloc.vec.Vec.index_usize, List.getElem?_eq_getElem h]

private theorem vec_set_val {α : Type _} (v : alloc.vec.Vec α) (i : Std.Usize) (x : α) :
    (v.set i x).val = v.val.set i.val x := by
  simp [alloc.vec.Vec.set]

private theorem vec_push_ok {α : Type _} (v : alloc.vec.Vec α) (x : α)
    (h : v.val.length < Usize.max) :
    ∃ v1 : alloc.vec.Vec α, alloc.vec.Vec.push v x = ok v1 ∧ v1.val = v.val ++ [x] := by
  unfold alloc.vec.Vec.push
  have hbool : (decide (List.length v.val + 1 ≤ U32.max) ||
                decide (List.length v.val + 1 ≤ Usize.max)) = true := by
    simp; exact Or.inr h
  simp only [hbool, ↓reduceDIte]
  exact ⟨_, rfl, by simp⟩

private theorem vec_resize_truncate_ok (v : alloc.vec.Vec Range) (new_len : Std.Usize) (val : Range)
    (h : new_len.val < v.val.length) :
    ∃ v' : alloc.vec.Vec Range,
      alloc.vec.Vec.resize Range.Insts.CoreCloneClone v new_len val = ok v' ∧
      v'.val = v.val.take new_len.val := by
  unfold alloc.vec.Vec.resize
  have hlt : new_len.val < v.length := h
  simp only [hlt, ↓reduceIte]
  refine ⟨_, rfl, ?_⟩
  simp [List.resize, show new_len.val - v.val.length = 0 by omega]

-- ============================================================================
-- 2. Specification and List Helpers
-- ============================================================================

private theorem sortedCoalesced_to_sortedDisjoint {rs : List Range} (h : SortedCoalesced rs) :
    SortedDisjoint rs := by
  induction rs with
  | nil => trivial
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact h
    | cons r₂ tail =>
      exact ⟨h.1, Nat.le_of_lt h.2.1, ih h.2.2⟩

private theorem sortedCoalesced_allRangesValid {rs : List Range} (h : SortedCoalesced rs) :
    AllRangesValid rs := by
  induction rs with
  | nil => intro r hr; cases hr
  | cons r₁ rest ih =>
    cases rest with
    | nil =>
      intro r hr
      simp only [List.mem_singleton] at hr
      subst hr; exact h
    | cons r₂ tail =>
      rcases h with ⟨hv₁, _, hrest⟩
      intro r hr
      simp only [List.mem_cons] at hr
      rcases hr with rfl | hmem
      · exact hv₁
      · exact ih hrest r (List.mem_cons.mpr hmem)

private theorem sortedCoalesced_head_lt_all {r₁ : Range} {rest : List Range}
    (h : SortedCoalesced (r₁ :: rest)) :
    ∀ r ∈ rest, RangeEnd r₁ < r.begin.val := by
  induction rest generalizing r₁ with
  | nil => intro r hr; cases hr
  | cons r₂ tail ih =>
    rcases h with ⟨_, hlt, hrest⟩
    intro r hr
    simp only [List.mem_cons] at hr
    rcases hr with rfl | hmem
    · exact hlt
    · have h2 := ih hrest r hmem
      have hv2 := sortedCoalesced_allRangesValid hrest r₂ (by simp)
      unfold RangeEnd at hlt h2 ⊢; unfold RangeValid at hv2; omega

private theorem sortedCoalesced_end_lt_begin_of_lt {rs : List Range} (h : SortedCoalesced rs) :
    ∀ {i j : Nat} (hi : i < rs.length) (hj : j < rs.length),
      i < j → RangeEnd (rs[i]'hi) < (rs[j]'hj).begin.val := by
  induction rs with
  | nil => intro i _ hi; simp at hi
  | cons r₁ rest ih =>
    intro i j hi hj hlt
    cases i with
    | zero =>
      cases j with
      | zero => omega
      | succ j' =>
        simp only [List.getElem_cons_zero, List.getElem_cons_succ]
        exact sortedCoalesced_head_lt_all h _ (List.getElem_mem (by simp at hj; omega))
    | succ i' =>
      cases j with
      | zero => omega
      | succ j' =>
        simp only [List.getElem_cons_succ]
        cases rest with
        | nil => simp at hi
        | cons r₂ tail =>
          simp only [List.length_cons] at hi hj
          exact ih h.2.2 (by simp only [List.length_cons]; omega)
            (by simp only [List.length_cons]; omega) (by omega)

private theorem sortedCoalesced_of_getElem {rs : List Range}
    (hval : AllRangesValid rs)
    (hord : ∀ i (hi : i + 1 < rs.length),
      RangeEnd (rs[i]'(by omega)) < (rs[i + 1]'hi).begin.val) :
    SortedCoalesced rs := by
  induction rs with
  | nil => trivial
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact hval r₁ (by simp)
    | cons r₂ tail =>
      refine ⟨hval r₁ (by simp), hord 0 (by simp), ih ?_ ?_⟩
      · intro r hr; exact hval r (by simp [hr])
      · intro i hi
        have := hord (i + 1) (by simp at hi ⊢; omega)
        simpa using this

private theorem sortedCoalesced_getElem_inj {rs : List Range} (h : SortedCoalesced rs)
    {i j : Nat} (hi : i < rs.length) (hj : j < rs.length)
    (heq : rs[i]'hi = rs[j]'hj) : i = j := by
  rcases Nat.lt_trichotomy i j with hlt | rfl | hgt
  · have hsep := sortedCoalesced_end_lt_begin_of_lt h hi hj hlt
    rw [heq] at hsep
    have hv := sortedCoalesced_allRangesValid h _ (List.getElem_mem hj)
    unfold RangeValid at hv; unfold RangeEnd at hsep; omega
  · rfl
  · have hsep := sortedCoalesced_end_lt_begin_of_lt h hj hi hgt
    rw [heq] at hsep
    have hv := sortedCoalesced_allRangesValid h _ (List.getElem_mem hi)
    unfold RangeValid at hv; unfold RangeEnd at hsep; omega

private theorem inRange_overlap {a b : Range} {addr : Nat}
    (ha : InRange a addr) (hb : InRange b addr) :
    RangesOverlap a b := by
  unfold InRange RangeEnd at ha hb
  unfold RangesOverlap RangeEnd
  omega

private theorem list_split_at_idx {α : Type _} (l : List α) {idx : Nat} (h : idx < l.length) :
    l = l.take idx ++ [l[idx]'h] ++ l.drop (idx + 1) := by
  have h1 := (List.take_append_drop idx l).symm
  have hdrop : l.drop idx = l[idx]'h :: l.drop (idx + 1) := List.drop_eq_getElem_cons h
  rw [hdrop] at h1
  simp only [List.append_assoc, List.singleton_append]
  exact h1

private theorem list_set_as_append {α : Type _} (l : List α) {idx : Nat} (h : idx < l.length)
    (v : α) :
    l.set idx v = l.take idx ++ [v] ++ l.drop (idx + 1) := by
  apply List.ext_getElem
  · simp; omega
  · intro k hk1 hk2
    have htake_len : (l.take idx).length = idx := List.length_take_of_le (by omega)
    by_cases hlt : k < idx
    · rw [List.getElem_set_ne (by omega)]
      simp only [List.append_assoc]
      rw [List.getElem_append_left (by omega), List.getElem_take]
    · by_cases heq : k = idx
      · subst heq
        rw [List.getElem_set_self]
        simp only [List.append_assoc]
        rw [List.getElem_append_right (by omega)]
        simp [htake_len]
      · rw [List.getElem_set_ne (by omega)]
        simp only [List.append_assoc]
        rw [List.getElem_append_right (by omega)]
        have hk_sub : k - (l.take idx).length = (k - idx - 1) + 1 := by omega
        simp only [List.singleton_append, hk_sub, List.getElem_cons_succ, List.getElem_drop]
        congr 1; omega

private theorem list_split_at_adj {α : Type _} (l : List α) {m : Nat} (hm : m + 1 < l.length) :
    l = l.take m ++ [l[m]'(by omega), l[m + 1]'hm] ++ l.drop (m + 2) := by
  have h1 := list_split_at_idx l (by omega : m < l.length)
  have hdrop : l.drop (m + 1) = l[m + 1]'hm :: l.drop (m + 2) := List.drop_eq_getElem_cons hm
  rw [hdrop] at h1
  simp only [List.append_assoc, List.cons_append, List.nil_append] at h1 ⊢
  exact h1

-- ============================================================================
-- 3. Structural Potential `stepBudget` and Algebraic Decrease Lemmas
-- ============================================================================

private def inRangeListBool (rs : List Range) (addr : Nat) : Bool :=
  rs.any (fun r => decide (r.begin.val ≤ addr ∧ addr < RangeEnd r))

private theorem inRangeListBool_eq_true_iff (rs : List Range) (addr : Nat) :
    inRangeListBool rs addr = true ↔ InRangeList rs addr := by
  unfold inRangeListBool InRangeList InRange
  simp [List.any_eq_true]

private theorem inRangeListBool_eq_false_iff (rs : List Range) (addr : Nat) :
    inRangeListBool rs addr = false ↔ ¬ InRangeList rs addr := by
  rw [← Bool.not_eq_true, inRangeListBool_eq_true_iff]

private def endpointProtrudes (goal : List Range) (r : Range) : Nat :=
  (if inRangeListBool goal r.begin.val then 0 else 1) +
  (if inRangeListBool goal (RangeEnd r - 1) then 0 else 1)

private def countProtrudingEnds (ranges goal : List Range) : Nat :=
  match ranges with
  | [] => 0
  | r :: rest => endpointProtrudes goal r + countProtrudingEnds rest goal

private theorem endpointProtrudes_le_two (goal : List Range) (r : Range) :
    endpointProtrudes goal r ≤ 2 := by
  unfold endpointProtrudes
  split_ifs <;> omega

private theorem countProtrudingEnds_le (ranges goal : List Range) :
    countProtrudingEnds ranges goal ≤ 2 * ranges.length := by
  induction ranges with
  | nil => simp [countProtrudingEnds]
  | cons r rest ih =>
    simp only [countProtrudingEnds, List.length_cons]
    have := endpointProtrudes_le_two goal r
    omega

private theorem countProtrudingEnds_append (a b goal : List Range) :
    countProtrudingEnds (a ++ b) goal =
      countProtrudingEnds a goal + countProtrudingEnds b goal := by
  induction a with
  | nil => simp [countProtrudingEnds]
  | cons r rest ih =>
    simp only [List.cons_append, countProtrudingEnds, ih]
    omega

private theorem endpointProtrudes_disjoint {r : Range} {goal : List Range}
    (hr : RangeValid r) (hno : ∀ g ∈ goal, ¬ RangesOverlap r g) :
    endpointProtrudes goal r = 2 := by
  have hb : inRangeListBool goal r.begin.val = false := by
    rw [inRangeListBool_eq_false_iff]
    rintro ⟨g, hg, haddr⟩
    exact hno g hg (inRange_overlap ⟨le_refl _, by unfold RangeEnd; unfold RangeValid at hr; omega⟩ haddr)
  have he : inRangeListBool goal (RangeEnd r - 1) = false := by
    rw [inRangeListBool_eq_false_iff]
    rintro ⟨g, hg, haddr⟩
    exact hno g hg (inRange_overlap
      ⟨by unfold RangeEnd; unfold RangeValid at hr; omega,
       by unfold RangeEnd; unfold RangeValid at hr; omega⟩ haddr)
  simp [endpointProtrudes, hb, he]

private theorem endpointProtrudes_shorten_left {old_r new_r : Range} {goal : List Range}
    (hend : RangeEnd new_r = RangeEnd old_r)
    (hold_out : ¬ InRangeList goal old_r.begin.val)
    (hnew_in : InRangeList goal new_r.begin.val) :
    endpointProtrudes goal new_r + 1 = endpointProtrudes goal old_r := by
  have h1 : inRangeListBool goal old_r.begin.val = false :=
    (inRangeListBool_eq_false_iff goal _).mpr hold_out
  have h2 : inRangeListBool goal new_r.begin.val = true :=
    (inRangeListBool_eq_true_iff goal _).mpr hnew_in
  unfold endpointProtrudes
  rw [h1, h2, hend]
  simp only [Bool.false_eq_true, ↓reduceIte]
  omega

private theorem endpointProtrudes_shorten_right {old_r new_r : Range} {goal : List Range}
    (hbeg : new_r.begin = old_r.begin)
    (hold_out : ¬ InRangeList goal (RangeEnd old_r - 1))
    (hnew_in : InRangeList goal (RangeEnd new_r - 1)) :
    endpointProtrudes goal new_r + 1 = endpointProtrudes goal old_r := by
  have h1 : inRangeListBool goal (RangeEnd old_r - 1) = false :=
    (inRangeListBool_eq_false_iff goal _).mpr hold_out
  have h2 : inRangeListBool goal (RangeEnd new_r - 1) = true :=
    (inRangeListBool_eq_true_iff goal _).mpr hnew_in
  unfold endpointProtrudes
  rw [h1, h2, hbeg]
  simp only [Bool.false_eq_true, ↓reduceIte]

private theorem endpointProtrudes_split {r left_r right_r g₁ g₂ : Range} {goal : List Range}
    (hg₁ : g₁ ∈ goal) (hg₂ : g₂ ∈ goal)
    (hvg₁ : RangeValid g₁) (hvg₂ : RangeValid g₂)
    (hlb : left_r.begin.val = r.begin.val)
    (hle : RangeEnd left_r = RangeEnd g₁)
    (hrb : right_r.begin.val = g₂.begin.val)
    (hre : RangeEnd right_r = RangeEnd r) :
    endpointProtrudes goal left_r + endpointProtrudes goal right_r = endpointProtrudes goal r := by
  have hle_in : inRangeListBool goal (RangeEnd left_r - 1) = true := by
    rw [inRangeListBool_eq_true_iff, hle]
    exact ⟨g₁, hg₁, by unfold RangeEnd; unfold RangeValid at hvg₁; omega,
      by unfold RangeEnd; unfold RangeValid at hvg₁; omega⟩
  have hrb_in : inRangeListBool goal right_r.begin.val = true := by
    rw [inRangeListBool_eq_true_iff, hrb]
    exact ⟨g₂, hg₂, le_refl _, by unfold RangeEnd; unfold RangeValid at hvg₂; omega⟩
  unfold endpointProtrudes
  rw [hle_in, hrb_in, hlb, hre]
  simp

private theorem endpointProtrudes_merge {first second merged_r : Range} {goal : List Range}
    (hmb : merged_r.begin.val = first.begin.val)
    (hme : RangeEnd merged_r = RangeEnd second) :
    endpointProtrudes goal merged_r ≤
      endpointProtrudes goal first + endpointProtrudes goal second := by
  unfold endpointProtrudes
  rw [hmb, hme]
  split_ifs <;> omega

private def rangesOverlapBool (a b : Range) : Bool :=
  decide (0 < a.length.val ∧ 0 < b.length.val ∧
    a.begin.val < RangeEnd b ∧ b.begin.val < RangeEnd a)

private theorem rangesOverlapBool_eq_true_iff (a b : Range) :
    rangesOverlapBool a b = true ↔ RangesOverlap a b := by
  unfold rangesOverlapBool RangesOverlap
  simp

private def isGapBridged (ranges : List Range) (g₁ g₂ : Range) : Bool :=
  ranges.any (fun r => rangesOverlapBool r g₁ && rangesOverlapBool r g₂)

private theorem isGapBridged_eq_true_iff (ranges : List Range) (g₁ g₂ : Range) :
    isGapBridged ranges g₁ g₂ = true ↔
      ∃ r ∈ ranges, RangesOverlap r g₁ ∧ RangesOverlap r g₂ := by
  unfold isGapBridged
  simp [List.any_eq_true, rangesOverlapBool_eq_true_iff]

private theorem isGapBridged_eq_false_iff (ranges : List Range) (g₁ g₂ : Range) :
    isGapBridged ranges g₁ g₂ = false ↔
      ∀ r ∈ ranges, ¬ (RangesOverlap r g₁ ∧ RangesOverlap r g₂) := by
  rw [← Bool.not_eq_true, isGapBridged_eq_true_iff]
  push Not
  rfl

private def countBridgedGaps (ranges : List Range) : List Range → Nat
  | [] => 0
  | [_] => 0
  | g₁ :: g₂ :: rest =>
      (if isGapBridged ranges g₁ g₂ then 1 else 0) + countBridgedGaps ranges (g₂ :: rest)

private theorem countBridgedGaps_le (ranges goal : List Range) :
    countBridgedGaps ranges goal ≤ goal.length := by
  induction goal with
  | nil => simp [countBridgedGaps]
  | cons g₁ rest ih =>
    cases rest with
    | nil => simp [countBridgedGaps]
    | cons g₂ tail =>
      simp only [countBridgedGaps, List.length_cons] at ih ⊢
      split_ifs <;> omega

private theorem countBridgedGaps_mono {rs₁ rs₂ : List Range} (goal : List Range)
    (hmono : ∀ j (hj : j + 1 < goal.length),
      isGapBridged rs₁ (goal[j]'(by omega)) (goal[j + 1]'hj) = true →
      isGapBridged rs₂ (goal[j]'(by omega)) (goal[j + 1]'hj) = true) :
    countBridgedGaps rs₁ goal ≤ countBridgedGaps rs₂ goal := by
  induction goal with
  | nil => simp [countBridgedGaps]
  | cons g₁ rest ih =>
    cases rest with
    | nil => simp [countBridgedGaps]
    | cons g₂ tail =>
      simp only [countBridgedGaps]
      have h0 : (if isGapBridged rs₁ g₁ g₂ then 1 else 0) ≤
          (if isGapBridged rs₂ g₁ g₂ then 1 else 0) := by
        cases hb1 : isGapBridged rs₁ g₁ g₂ with
        | false => simp
        | true =>
          have hb2 : isGapBridged rs₂ g₁ g₂ = true := hmono 0 (by simp) hb1
          simp [hb2]
      have htail : countBridgedGaps rs₁ (g₂ :: tail) ≤ countBridgedGaps rs₂ (g₂ :: tail) :=
        ih (fun j hj => hmono (j + 1) (by simp at hj ⊢; omega))
      omega

private theorem countBridgedGaps_lt {rs₁ rs₂ : List Range} (goal : List Range)
    (hmono : ∀ j (hj : j + 1 < goal.length),
      isGapBridged rs₁ (goal[j]'(by omega)) (goal[j + 1]'hj) = true →
      isGapBridged rs₂ (goal[j]'(by omega)) (goal[j + 1]'hj) = true)
    {j₀ : Nat} (hj₀ : j₀ + 1 < goal.length)
    (hwas : isGapBridged rs₂ (goal[j₀]'(by omega)) (goal[j₀ + 1]'hj₀) = true)
    (hnot : isGapBridged rs₁ (goal[j₀]'(by omega)) (goal[j₀ + 1]'hj₀) = false) :
    countBridgedGaps rs₁ goal < countBridgedGaps rs₂ goal := by
  induction goal generalizing j₀ with
  | nil => simp at hj₀
  | cons g₁ rest ih =>
    cases rest with
    | nil => simp at hj₀
    | cons g₂ tail =>
      simp only [countBridgedGaps]
      cases j₀ with
      | zero =>
        simp only [List.getElem_cons_zero, List.getElem_cons_succ] at hwas hnot
        have htail : countBridgedGaps rs₁ (g₂ :: tail) ≤ countBridgedGaps rs₂ (g₂ :: tail) :=
          countBridgedGaps_mono (g₂ :: tail) (fun j hj => hmono (j + 1) (by simp at hj ⊢; omega))
        simp [hwas, hnot]
        omega
      | succ j' =>
        simp only [List.getElem_cons_succ] at hwas hnot
        have h0 : (if isGapBridged rs₁ g₁ g₂ then 1 else 0) ≤
            (if isGapBridged rs₂ g₁ g₂ then 1 else 0) := by
          cases hb1 : isGapBridged rs₁ g₁ g₂ with
          | false => simp
          | true =>
            have hb2 : isGapBridged rs₂ g₁ g₂ = true := hmono 0 (by simp) hb1
            simp [hb2]
        have htail : countBridgedGaps rs₁ (g₂ :: tail) < countBridgedGaps rs₂ (g₂ :: tail) :=
          ih (fun j hj => hmono (j + 1) (by simp at hj ⊢; omega))
            (by simp at hj₀ ⊢; omega) hwas hnot
        omega

private theorem isGapBridged_of_subrange {rs₁ rs₂ : List Range}
    (hsub : ∀ r₁ ∈ rs₁, ∃ r₂ ∈ rs₂, r₂.begin.val ≤ r₁.begin.val ∧ RangeEnd r₁ ≤ RangeEnd r₂)
    (g₁ g₂ : Range) :
    isGapBridged rs₁ g₁ g₂ = true → isGapBridged rs₂ g₁ g₂ = true := by
  rw [isGapBridged_eq_true_iff, isGapBridged_eq_true_iff]
  rintro ⟨r₁, hr₁, hov₁, hov₂⟩
  obtain ⟨r₂, hr₂, hb, he⟩ := hsub r₁ hr₁
  refine ⟨r₂, hr₂, ?_, ?_⟩
  · unfold RangesOverlap RangeEnd at hov₁ ⊢
    unfold RangeEnd at he
    exact ⟨by omega, hov₁.2.1, by omega, by omega⟩
  · unfold RangesOverlap RangeEnd at hov₂ ⊢
    unfold RangeEnd at he
    exact ⟨by omega, hov₂.2.1, by omega, by omega⟩

/-- Structural termination potential for incremental optimization:
    number of protruding active-range endpoints plus number of goal gaps
    bridged by an active range. Bounded by `2 * ranges.length + goal.length`. -/
private def stepBudget (ranges goal : List Range) : Nat :=
  countProtrudingEnds ranges goal + countBridgedGaps ranges goal

private theorem stepBudget_le (ranges goal : List Range) :
    stepBudget ranges goal ≤ 3 * ranges.length + goal.length := by
  unfold stepBudget
  have h1 := countProtrudingEnds_le ranges goal
  have h2 := countBridgedGaps_le ranges goal
  omega

-- ============================================================================
-- 4. Targeted Helper Specs for `plan_next_step` and `apply_step`
-- ============================================================================

private theorem checked_add_u64_spec (a b : Std.U64) :
    ∃ res, checked_add_u64 a b = ok res ∧
      match res with
      | none => U64.max < a.val + b.val
      | some s => s.val = a.val + b.val ∧ a.val + b.val ≤ U64.max := by
  unfold checked_add_u64
  have hb_max := u64_val_le_max b
  obtain ⟨diff, hdiff, hdiff_val⟩ := u64_sub_ok core.num.U64.MAX b (by rw [u64_MAX_val]; exact hb_max)
  rw [hdiff, bind_ok]
  rw [u64_MAX_val] at hdiff_val
  by_cases hgt : a > diff
  · simp only [hgt, ↓reduceIte]
    have hgt_nat : diff.val < a.val := by scalar_tac
    exact ⟨none, rfl, by omega⟩
  · simp only [hgt, ↓reduceIte]
    have hle_nat : a.val ≤ diff.val := by scalar_tac
    obtain ⟨s, hs, hs_val⟩ := u64_add_ok a b (by omega)
    rw [hs, bind_ok]
    exact ⟨some s, rfl, hs_val, by omega⟩

private theorem is_overlap_spec (a b : Range) (ha : RangeValid a) (hb : RangeValid b) :
    ∃ res, Range.is_overlap a b = ok res ∧ (res = true ↔ RangesOverlap a b) := by
  unfold Range.is_overlap
  have ha_ne : a.length ≠ 0#u64 := fun h => by
    have := congrArg UScalar.val h; simp at this; unfold RangeValid at ha; omega
  have hb_ne : b.length ≠ 0#u64 := fun h => by
    have := congrArg UScalar.val h; simp at this; unfold RangeValid at hb; omega
  simp only [ha_ne, hb_ne, ↓reduceIte]
  obtain ⟨oa, hoa, hoa_spec⟩ := checked_add_u64_spec a.begin a.length
  rw [hoa, bind_ok]
  cases oa with
  | none => unfold RangeValid RangeEnd at ha; omega
  | some ea =>
    dsimp only
    obtain ⟨hea_val, _⟩ := hoa_spec
    obtain ⟨ob, hob, hob_spec⟩ := checked_add_u64_spec b.begin b.length
    rw [hob, bind_ok]
    cases ob with
    | none => unfold RangeValid RangeEnd at hb; omega
    | some eb =>
      dsimp only
      obtain ⟨heb_val, _⟩ := hob_spec
      by_cases h1 : ea <= b.begin
      · simp only [h1, ↓reduceIte]
        have h1_nat : ea.val ≤ b.begin.val := by scalar_tac
        refine ⟨false, rfl, ?_⟩
        simp only [Bool.false_eq_true, false_iff]
        unfold RangesOverlap RangeEnd; omega
      · simp only [h1, ↓reduceIte]
        have h1_nat : b.begin.val < ea.val := by scalar_tac
        by_cases h2 : eb <= a.begin
        · simp only [h2, ↓reduceIte]
          have h2_nat : eb.val ≤ a.begin.val := by scalar_tac
          refine ⟨false, rfl, ?_⟩
          simp only [Bool.false_eq_true, false_iff]
          unfold RangesOverlap RangeEnd; omega
        · simp only [h2, ↓reduceIte]
          have h2_nat : a.begin.val < eb.val := by scalar_tac
          refine ⟨true, rfl, ?_⟩
          simp only [true_iff]
          exact ⟨ha.1, hb.1, by unfold RangeEnd; omega, by unfold RangeEnd; omega⟩

private theorem is_covered_by_spec (a b : Range) (ha : RangeNoOverflow a) (hb : RangeNoOverflow b) :
    ∃ res, is_covered_by a b = ok res ∧
      (res = true ↔ b.begin.val ≤ a.begin.val ∧ RangeEnd a ≤ RangeEnd b) := by
  unfold is_covered_by
  obtain ⟨oa, hoa, hoa_spec⟩ := checked_add_u64_spec a.begin a.length
  rw [hoa, bind_ok]
  cases oa with
  | none => unfold RangeNoOverflow RangeEnd at ha; omega
  | some ea =>
    dsimp only
    obtain ⟨hea_val, _⟩ := hoa_spec
    obtain ⟨ob, hob, hob_spec⟩ := checked_add_u64_spec b.begin b.length
    rw [hob, bind_ok]
    cases ob with
    | none => unfold RangeNoOverflow RangeEnd at hb; omega
    | some eb =>
      dsimp only
      obtain ⟨heb_val, _⟩ := hob_spec
      by_cases h1 : b.begin <= a.begin
      · simp only [h1, ↓reduceIte]
        have h1_nat : b.begin.val ≤ a.begin.val := by scalar_tac
        refine ⟨decide (eb ≥ ea), rfl, ?_⟩
        simp only [decide_eq_true_eq]
        constructor
        · intro hge
          have hge_nat : ea.val ≤ eb.val := by scalar_tac
          exact ⟨h1_nat, by unfold RangeEnd; omega⟩
        · intro ⟨_, hle⟩
          have : ea.val ≤ eb.val := by unfold RangeEnd at hle; omega
          scalar_tac
      · simp only [h1, ↓reduceIte]
        have h1_nat : a.begin.val < b.begin.val := by scalar_tac
        refine ⟨false, rfl, ?_⟩
        simp only [Bool.false_eq_true, false_iff]
        omega

-- 4a. `find_range_to_delete` (complete `none` branch)

private theorem any_overlap_loop_spec
    (ranges : Slice Range) (target : Range)
    (hr : AllRangesValid ranges.val) (ht : RangeValid target) :
    ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ ranges.val.length →
      ranges.val.length - i.val = fuel →
      ∃ res, any_overlap_loop ranges target i = ok res ∧
        (res = true ↔ ∃ k : Nat, ∃ hk : k < ranges.val.length,
          i.val ≤ k ∧ RangesOverlap target (ranges.val[k]'hk)) := by
  intro fuel
  induction fuel with
  | zero =>
    intro i hi hfuel
    have hnotlt : ¬ (i < Slice.len ranges) := by
      have := slice_len_val ranges; scalar_tac
    have hbody : any_overlap_loop.body ranges target i = ok (.done false) := by
      unfold any_overlap_loop.body; simp [hnotlt]
    refine ⟨false, ?_, ?_⟩
    · unfold any_overlap_loop; exact loop_done _ i _ hbody
    · simp only [Bool.false_eq_true, false_iff]; rintro ⟨k, hk, hle, _⟩; omega
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < ranges.val.length := by omega
    have hlt_u : i < Slice.len ranges := by
      have := slice_len_val ranges; scalar_tac
    have hidx := slice_index_ok ranges i hlt
    have hv := hr _ (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := is_overlap_spec target (ranges.val[i.val]'hlt) ht hv
    cases b with
    | true =>
      have hbody : any_overlap_loop.body ranges target i = ok (.done true) := by
        unfold any_overlap_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb]
      refine ⟨true, ?_, ?_⟩
      · unfold any_overlap_loop; exact loop_done _ i _ hbody
      · simp only [true_iff]; exact ⟨i.val, hlt, le_refl _, hb_iff.mp rfl⟩
    | false =>
      have hmax := slice_length_le_max ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hbody : any_overlap_loop.body ranges target i = ok (.cont i2) := by
        unfold any_overlap_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      obtain ⟨res, hres, hres_iff⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
      refine ⟨res, ?_, ?_⟩
      · unfold any_overlap_loop at hres ⊢
        rw [loop_cont _ i i2 hbody]; exact hres
      · rw [hres_iff]
        have hno_i : ¬ RangesOverlap target (ranges.val[i.val]'hlt) := fun hov =>
          Bool.noConfusion (hb_iff.mpr hov)
        constructor
        · rintro ⟨k, hk, hle, hov⟩; exact ⟨k, hk, by simp at hi2_val; omega, hov⟩
        · rintro ⟨k, hk, hle, hov⟩
          have hne : k ≠ i.val := fun heq => hno_i (by subst heq; exact hov)
          exact ⟨k, hk, by simp at hi2_val; omega, hov⟩

private theorem any_overlap_spec
    (ranges : Slice Range) (target : Range)
    (hr : AllRangesValid ranges.val) (ht : RangeValid target) :
    ∃ res, any_overlap ranges target = ok res ∧
      (res = true ↔ ∃ r ∈ ranges.val, RangesOverlap target r) := by
  unfold any_overlap
  obtain ⟨res, hres, hres_iff⟩ :=
    any_overlap_loop_spec ranges target hr ht ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  rw [hres_iff]
  constructor
  · rintro ⟨k, hk, _, hov⟩; exact ⟨ranges.val[k]'hk, List.getElem_mem hk, hov⟩
  · rintro ⟨r, hmem, hov⟩
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
    exact ⟨k, hk, by simp, hov⟩

private theorem find_range_to_delete_full_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_range_to_delete old_ranges new_ranges = ok res ∧
      match res with
      | none => ∀ r ∈ old_ranges.val, ∃ nr ∈ new_ranges.val, RangesOverlap r nr
      | some r => r ∈ old_ranges.val ∧ ∀ nr ∈ new_ranges.val, ¬ RangesOverlap r nr := by
  have hloop : ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      ∃ res, find_range_to_delete_loop old_ranges new_ranges i = ok res ∧
        match res with
        | none => ∀ k (hk : k < old_ranges.val.length), i.val ≤ k →
            ∃ nr ∈ new_ranges.val, RangesOverlap (old_ranges.val[k]'hk) nr
        | some r => r ∈ old_ranges.val ∧ ∀ nr ∈ new_ranges.val, ¬ RangesOverlap r nr := by
    intro fuel
    induction fuel with
    | zero =>
      intro i hi hfuel
      have hnotlt : ¬ (i < Slice.len old_ranges) := by
        have := slice_len_val old_ranges; scalar_tac
      have hbody : find_range_to_delete_loop.body old_ranges new_ranges i = ok (.done none) := by
        unfold find_range_to_delete_loop.body; simp [hnotlt]
      refine ⟨none, ?_, fun k hk hle => by omega⟩
      unfold find_range_to_delete_loop; exact loop_done _ i _ hbody
    | succ fuel ih =>
      intro i hi hfuel
      have hlt : i.val < old_ranges.val.length := by omega
      have hlt_u : i < Slice.len old_ranges := by
        have := slice_len_val old_ranges; scalar_tac
      have hidx := slice_index_ok old_ranges i hlt
      set old_r := old_ranges.val[i.val]'hlt
      have hv := hold _ (List.getElem_mem hlt)
      obtain ⟨b, hb, hb_iff⟩ := any_overlap_spec new_ranges old_r hnew hv
      cases b with
      | false =>
        have hbody : find_range_to_delete_loop.body old_ranges new_ranges i =
            ok (.done (some old_r)) := by
          unfold find_range_to_delete_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true]
        refine ⟨some old_r, ?_, List.getElem_mem hlt, fun nr hnr hov =>
          Bool.noConfusion (hb_iff.mpr ⟨nr, hnr, hov⟩)⟩
        unfold find_range_to_delete_loop; exact loop_done _ i _ hbody
      | true =>
        have hmax := slice_length_le_max old_ranges
        obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
        have hbody : find_range_to_delete_loop.body old_ranges new_ranges i = ok (.cont i2) := by
          unfold find_range_to_delete_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, ↓reduceIte, hi2]
        obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
        refine ⟨res, ?_, ?_⟩
        · unfold find_range_to_delete_loop at hres ⊢
          rw [loop_cont _ i i2 hbody]; exact hres
        · cases res with
          | some r => exact hspec
          | none =>
            intro k hk hle
            rcases Nat.eq_or_lt_of_le hle with rfl | hgt
            · exact hb_iff.mp rfl
            · exact hspec k hk (by simp at hi2_val; omega)
  unfold find_range_to_delete
  obtain ⟨res, hres, hspec⟩ := hloop old_ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  cases res with
  | some r => exact hspec
  | none =>
    intro r hr
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
    exact hspec k hk (by simp)

-- 4b. `find_range_to_shorten` (endpoint tightening on `some`, endpoint coverage on `none`)

private def OverlapSpanInv (old_r : Range) (new_ranges : Slice Range)
    (span : Option (Std.U64 × Std.U64)) (i : Nat) : Prop :=
  match span with
  | none => ∀ k (hk : k < new_ranges.val.length), k < i →
      ¬ RangesOverlap old_r (new_ranges.val[k]'hk)
  | some (min_b, max_e) =>
      (∀ k (hk : k < new_ranges.val.length), k < i →
        RangesOverlap old_r (new_ranges.val[k]'hk) →
        min_b.val ≤ (new_ranges.val[k]'hk).begin.val ∧
        RangeEnd (new_ranges.val[k]'hk) ≤ max_e.val) ∧
      (∃ k₁, ∃ hk₁ : k₁ < new_ranges.val.length, k₁ < i ∧
        RangesOverlap old_r (new_ranges.val[k₁]'hk₁) ∧
        (new_ranges.val[k₁]'hk₁).begin.val = min_b.val) ∧
      (∃ k₂, ∃ hk₂ : k₂ < new_ranges.val.length, k₂ < i ∧
        RangesOverlap old_r (new_ranges.val[k₂]'hk₂) ∧
        RangeEnd (new_ranges.val[k₂]'hk₂) = max_e.val)

private theorem overlap_span_loop_spec
    (old_r : Range) (new_ranges : Slice Range)
    (hold : RangeValid old_r) (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (span : Option (Std.U64 × Std.U64)) (i : Std.Usize),
      i.val ≤ new_ranges.val.length →
      new_ranges.val.length - i.val = fuel →
      OverlapSpanInv old_r new_ranges span i.val →
      ∃ res, overlap_span_loop old_r new_ranges span i = ok res ∧
        OverlapSpanInv old_r new_ranges res new_ranges.val.length := by
  intro fuel
  induction fuel with
  | zero =>
    intro span i hi hfuel hinv
    have heq : i.val = new_ranges.val.length := by omega
    have hnotlt : ¬ (i < Slice.len new_ranges) := by
      have := slice_len_val new_ranges; scalar_tac
    have hbody : overlap_span_loop.body old_r new_ranges span i = ok (.done span) := by
      unfold overlap_span_loop.body; simp [hnotlt]
    refine ⟨span, ?_, by rw [← heq]; exact hinv⟩
    unfold overlap_span_loop; exact loop_done _ (span, i) _ hbody
  | succ fuel ih =>
    intro span i hi hfuel hinv
    have hlt : i.val < new_ranges.val.length := by omega
    have hlt_u : i < Slice.len new_ranges := by
      have := slice_len_val new_ranges; scalar_tac
    have hidx := slice_index_ok new_ranges i hlt
    set nr := new_ranges.val[i.val]'hlt
    have hv_nr := hnew _ (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := is_overlap_spec old_r nr hold hv_nr
    have hmax := slice_length_le_max new_ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    cases b with
    | false =>
      have hbody : overlap_span_loop.body old_r new_ranges span i = ok (.cont (span, i2)) := by
        unfold overlap_span_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      have hno_i : ¬ RangesOverlap old_r nr := fun hov => Bool.noConfusion (hb_iff.mpr hov)
      have hinv' : OverlapSpanInv old_r new_ranges span i2.val := by
        cases span with
        | none =>
          intro k hk hlt'
          by_cases hki : k = i.val
          · subst hki; exact hno_i
          · exact hinv k hk (by simp at hi2_val; omega)
        | some p =>
          rcases p with ⟨mb, me⟩
          rcases hinv with ⟨hall, ⟨k₁, hk₁, hlt₁, hov₁, heq₁⟩, ⟨k₂, hk₂, hlt₂, hov₂, heq₂⟩⟩
          refine ⟨?_, ⟨k₁, hk₁, by simp at hi2_val; omega, hov₁, heq₁⟩,
            ⟨k₂, hk₂, by simp at hi2_val; omega, hov₂, heq₂⟩⟩
          intro k hk hlt' hov
          by_cases hki : k = i.val
          · subst hki; exact False.elim (hno_i hov)
          · exact hall k hk (by simp at hi2_val; omega) hov
      obtain ⟨res, hres, hspec⟩ := ih span i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hinv'
      refine ⟨res, ?_, hspec⟩
      unfold overlap_span_loop at hres ⊢
      rw [loop_cont _ (span, i) (span, i2) hbody]; exact hres
    | true =>
      have hov_i : RangesOverlap old_r nr := hb_iff.mp rfl
      obtain ⟨nr_end, hnr_end, hnr_end_val⟩ := u64_add_ok nr.begin nr.length hv_nr.2
      cases span with
      | none =>
        let span1 : Option (Std.U64 × Std.U64) := some (nr.begin, nr_end)
        have hbody : overlap_span_loop.body old_r new_ranges none i = ok (.cont (span1, i2)) := by
          unfold overlap_span_loop.body
          simp [hlt_u, hidx, hb, hnr_end, hi2, span1]
        have hinv' : OverlapSpanInv old_r new_ranges span1 i2.val := by
          refine ⟨?_, ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, rfl⟩,
            ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, by unfold RangeEnd; exact hnr_end_val.symm⟩⟩
          intro k hk hlt' hov
          by_cases hki : k = i.val
          · subst hki; exact ⟨le_refl _, by change RangeEnd nr ≤ nr_end.val; unfold RangeEnd; omega⟩
          · exact False.elim (hinv k hk (by simp at hi2_val; omega) hov)
        obtain ⟨res, hres, hspec⟩ := ih span1 i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hinv'
        refine ⟨res, ?_, hspec⟩
        unfold overlap_span_loop at hres ⊢
        rw [loop_cont _ (none, i) (span1, i2) hbody]; exact hres
      | some p =>
        rcases p with ⟨cur_min, cur_max⟩
        rcases hinv with ⟨hall, ⟨k₁, hk₁, hlt₁, hov₁, heq₁⟩, ⟨k₂, hk₂, hlt₂, hov₂, heq₂⟩⟩
        let next_min : Std.U64 := if nr.begin < cur_min then nr.begin else cur_min
        let next_max : Std.U64 := if nr_end > cur_max then nr_end else cur_max
        let span1 : Option (Std.U64 × Std.U64) := some (next_min, next_max)
        have hbody : overlap_span_loop.body old_r new_ranges (some (cur_min, cur_max)) i =
            ok (.cont (span1, i2)) := by
          unfold overlap_span_loop.body
          dsimp only [span1, next_min, next_max]
          by_cases hm1 : nr.begin < cur_min <;> by_cases hm2 : nr_end > cur_max
          · have hm1' : nr.begin.val < cur_min.val := by scalar_tac
            have hm2' : cur_max.val < nr_end.val := by scalar_tac
            simp [hlt_u, hidx, hb, hnr_end, hm1, hm2, hm1', hm2', hi2]
          · have hm1' : nr.begin.val < cur_min.val := by scalar_tac
            have hm2' : ¬ (cur_max.val < nr_end.val) := by scalar_tac
            simp [hlt_u, hidx, hb, hnr_end, hm1, hm2, hm1', hm2', hi2]
          · have hm1' : ¬ (nr.begin.val < cur_min.val) := by scalar_tac
            have hm2' : cur_max.val < nr_end.val := by scalar_tac
            simp [hlt_u, hidx, hb, hnr_end, hm1, hm2, hm1', hm2', hi2]
          · have hm1' : ¬ (nr.begin.val < cur_min.val) := by scalar_tac
            have hm2' : ¬ (cur_max.val < nr_end.val) := by scalar_tac
            simp [hlt_u, hidx, hb, hnr_end, hm1, hm2, hm1', hm2', hi2]
        have hmin_le : next_min.val ≤ cur_min.val ∧ next_min.val ≤ nr.begin.val := by
          dsimp [next_min]; split_ifs with hltm
          · have : nr.begin.val < cur_min.val := by scalar_tac
            omega
          · have : cur_min.val ≤ nr.begin.val := by scalar_tac
            omega
        have hmax_ge : cur_max.val ≤ next_max.val ∧ nr_end.val ≤ next_max.val := by
          dsimp [next_max]; split_ifs with hgtm
          · have : cur_max.val < nr_end.val := by scalar_tac
            omega
          · have : nr_end.val ≤ cur_max.val := by scalar_tac
            omega
        have hinv' : OverlapSpanInv old_r new_ranges span1 i2.val := by
          refine ⟨?_, ?_, ?_⟩
          · intro k hk hlt' hov
            by_cases hki : k = i.val
            · subst hki; exact ⟨hmin_le.2, by change RangeEnd nr ≤ next_max.val; unfold RangeEnd; omega⟩
            · have ⟨h1, h2⟩ := hall k hk (by simp at hi2_val; omega) hov
              omega
          · dsimp [span1, next_min]
            split_ifs
            · exact ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, rfl⟩
            · exact ⟨k₁, hk₁, by simp at hi2_val; omega, hov₁, heq₁⟩
          · dsimp [span1, next_max]
            split_ifs
            · exact ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, by unfold RangeEnd; exact hnr_end_val.symm⟩
            · exact ⟨k₂, hk₂, by simp at hi2_val; omega, hov₂, heq₂⟩
        obtain ⟨res, hres, hspec⟩ := ih span1 i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hinv'
        refine ⟨res, ?_, hspec⟩
        unfold overlap_span_loop at hres ⊢
        rw [loop_cont _ (some (cur_min, cur_max), i) (span1, i2) hbody]; exact hres

private theorem overlap_span_spec
    (old_r : Range) (new_ranges : Slice Range)
    (hold : RangeValid old_r) (hnew : AllRangesValid new_ranges.val) :
    ∃ res, overlap_span old_r new_ranges = ok res ∧
      match res with
      | none => ∀ nr ∈ new_ranges.val, ¬ RangesOverlap old_r nr
      | some (min_b, max_e) =>
          (∀ nr ∈ new_ranges.val, RangesOverlap old_r nr →
            min_b.val ≤ nr.begin.val ∧ RangeEnd nr ≤ max_e.val) ∧
          (∃ nr₁ ∈ new_ranges.val, RangesOverlap old_r nr₁ ∧ nr₁.begin.val = min_b.val) ∧
          (∃ nr₂ ∈ new_ranges.val, RangesOverlap old_r nr₂ ∧ RangeEnd nr₂ = max_e.val) := by
  unfold overlap_span
  obtain ⟨res, hres, hspec⟩ :=
    overlap_span_loop_spec old_r new_ranges hold hnew
      new_ranges.val.length none 0#usize (by simp) (by simp) (fun _ _ hlt => by simp at hlt)
  refine ⟨res, hres, ?_⟩
  cases res with
  | none =>
    intro nr hnr
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hnr
    exact hspec k hk hk
  | some p =>
    rcases p with ⟨mb, me⟩
    rcases hspec with ⟨hall, ⟨k₁, hk₁, _, hov₁, heq₁⟩, ⟨k₂, hk₂, _, hov₂, heq₂⟩⟩
    refine ⟨?_, ⟨new_ranges.val[k₁]'hk₁, List.getElem_mem hk₁, hov₁, heq₁⟩,
      ⟨new_ranges.val[k₂]'hk₂, List.getElem_mem hk₂, hov₂, heq₂⟩⟩
    intro nr hnr hov
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hnr
    exact hall k hk hk hov

private theorem find_range_to_shorten_extra_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_range_to_shorten old_ranges new_ranges = ok res ∧
      match res with
      | none =>
          ∀ r ∈ old_ranges.val,
            (∃ nr ∈ new_ranges.val, RangesOverlap r nr) →
            InRangeList new_ranges.val r.begin.val ∧
            InRangeList new_ranges.val (RangeEnd r - 1)
      | some (old_r, new_r) =>
          old_r ∈ old_ranges.val ∧
          old_r.begin.val ≤ new_r.begin.val ∧
          RangeEnd new_r ≤ RangeEnd old_r ∧
          ((RangeEnd new_r = RangeEnd old_r ∧
            ¬ InRangeList new_ranges.val old_r.begin.val ∧
            InRangeList new_ranges.val new_r.begin.val) ∨
           (new_r.begin = old_r.begin ∧
            ¬ InRangeList new_ranges.val (RangeEnd old_r - 1) ∧
            InRangeList new_ranges.val (RangeEnd new_r - 1))) := by
  have hloop : ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      ∃ res, find_range_to_shorten_loop old_ranges new_ranges i = ok res ∧
        match res with
        | none =>
            ∀ k (hk : k < old_ranges.val.length), i.val ≤ k →
              (∃ nr ∈ new_ranges.val, RangesOverlap (old_ranges.val[k]'hk) nr) →
              InRangeList new_ranges.val (old_ranges.val[k]'hk).begin.val ∧
              InRangeList new_ranges.val (RangeEnd (old_ranges.val[k]'hk) - 1)
        | some (old_r, new_r) =>
            old_r ∈ old_ranges.val ∧
            old_r.begin.val ≤ new_r.begin.val ∧
            RangeEnd new_r ≤ RangeEnd old_r ∧
            ((RangeEnd new_r = RangeEnd old_r ∧
              ¬ InRangeList new_ranges.val old_r.begin.val ∧
              InRangeList new_ranges.val new_r.begin.val) ∨
             (new_r.begin = old_r.begin ∧
              ¬ InRangeList new_ranges.val (RangeEnd old_r - 1) ∧
              InRangeList new_ranges.val (RangeEnd new_r - 1))) := by
    intro fuel
    induction fuel with
    | zero =>
      intro i hi hfuel
      have hnotlt : ¬ (i < Slice.len old_ranges) := by
        have := slice_len_val old_ranges; scalar_tac
      have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i = ok (.done none) := by
        unfold find_range_to_shorten_loop.body; simp [hnotlt]
      refine ⟨none, ?_, fun k hk hle _ => by omega⟩
      unfold find_range_to_shorten_loop; exact loop_done _ i _ hbody
    | succ fuel ih =>
      intro i hi hfuel
      have hlt : i.val < old_ranges.val.length := by omega
      have hlt_u : i < Slice.len old_ranges := by
        have := slice_len_val old_ranges; scalar_tac
      have hidx := slice_index_ok old_ranges i hlt
      set old_r := old_ranges.val[i.val]'hlt
      have hv := hold _ (List.getElem_mem hlt)
      obtain ⟨old_end, hold_end, hold_end_val⟩ := u64_add_ok old_r.begin old_r.length hv.2
      obtain ⟨o, ho, ho_spec⟩ := overlap_span_spec old_r new_ranges hv hnew
      have hmax := slice_length_le_max old_ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      cases o with
      | none =>
        have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i = ok (.cont i2) := by
          unfold find_range_to_shorten_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hold_end, ho, hi2]
        obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
        refine ⟨res, ?_, ?_⟩
        · unfold find_range_to_shorten_loop at hres ⊢
          rw [loop_cont _ i i2 hbody]; exact hres
        · cases res with
          | some p => exact hspec
          | none =>
            intro k hk hle hov
            rcases Nat.eq_or_lt_of_le hle with rfl | hgt
            · rcases hov with ⟨nr, hnr, hov'⟩; exact False.elim (ho_spec nr hnr hov')
            · exact hspec k hk (by simp at hi2_val; omega) hov
      | some p =>
        rcases p with ⟨min_begin, max_end⟩
        rcases ho_spec with ⟨ho_bound, ⟨nr₁, hnr₁, hov₁, hbeq₁⟩, ⟨nr₂, hnr₂, hov₂, heeq₂⟩⟩
        have hvnr₁ := hnew nr₁ hnr₁
        have hvnr₂ := hnew nr₂ hnr₂
        have hmin_lt_end : min_begin.val < old_end.val := by
          unfold RangesOverlap RangeEnd at hov₁; omega
        have hbeg_lt_max : old_r.begin.val < max_end.val := by
          unfold RangesOverlap at hov₂; unfold RangeEnd at hov₂ heeq₂; omega
        by_cases h1 : min_begin > old_r.begin
        · have h1_nat : old_r.begin.val < min_begin.val := by scalar_tac
          obtain ⟨len, hlen, hlen_val⟩ := u64_sub_ok old_end min_begin (by omega)
          let new_r : Range := { begin := min_begin, length := len }
          have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i =
              ok (.done (some (old_r, new_r))) := by
            unfold find_range_to_shorten_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hold_end, ho]
            simp [h1_nat, hmin_lt_end, hlen, new_r]
          refine ⟨some (old_r, new_r), ?_, List.getElem_mem hlt, by dsimp [new_r]; omega,
            by unfold RangeEnd; dsimp [new_r]; omega, Or.inl ⟨?_, ?_, ?_⟩⟩
          · unfold find_range_to_shorten_loop; exact loop_done _ i _ hbody
          · unfold RangeEnd; dsimp [new_r]; omega
          · rintro ⟨nr, hnr, haddr⟩
            have hov := inRange_overlap
              ⟨le_refl _, by unfold RangeEnd; unfold RangeValid at hv; omega⟩ haddr
            have hle := (ho_bound nr hnr hov).1
            unfold InRange at haddr; omega
          · refine ⟨nr₁, hnr₁, ?_⟩
            dsimp [new_r]; unfold InRange RangeEnd; unfold RangeValid at hvnr₁; omega
        · have h1_nat : ¬ (old_r.begin.val < min_begin.val) := by scalar_tac
          by_cases h3 : max_end < old_end
          · have h3_nat : max_end.val < old_end.val := by scalar_tac
            obtain ⟨len, hlen, hlen_val⟩ := u64_sub_ok max_end old_r.begin (by omega)
            let new_r : Range := { old_r with length := len }
            have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i =
                ok (.done (some (old_r, new_r))) := by
              unfold find_range_to_shorten_loop.body
              simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hold_end, ho]
              simp [h1_nat, h3_nat, hbeg_lt_max, hlen, new_r]
            refine ⟨some (old_r, new_r), ?_, List.getElem_mem hlt, le_refl _,
              by unfold RangeEnd; dsimp [new_r]; omega, Or.inr ⟨rfl, ?_, ?_⟩⟩
            · unfold find_range_to_shorten_loop; exact loop_done _ i _ hbody
            · rintro ⟨nr, hnr, haddr⟩
              have h_in : InRange old_r (RangeEnd old_r - 1) := by
                unfold InRange RangeEnd; unfold RangeValid at hv; omega
              have hov := inRange_overlap h_in haddr
              have hle := (ho_bound nr hnr hov).2
              unfold InRange RangeEnd at haddr hle; omega
            · refine ⟨nr₂, hnr₂, ?_⟩
              have hne : RangeEnd new_r = RangeEnd nr₂ := by
                unfold RangeEnd at heeq₂ ⊢; dsimp [new_r]; omega
              rw [hne]
              unfold InRange RangeEnd; unfold RangeValid at hvnr₂; omega
          · have h3_nat : ¬ (max_end.val < old_end.val) := by scalar_tac
            have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i = ok (.cont i2) := by
              unfold find_range_to_shorten_loop.body
              simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hold_end, ho]
              simp [h1_nat, h3_nat, hi2]
            obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
            refine ⟨res, ?_, ?_⟩
            · unfold find_range_to_shorten_loop at hres ⊢
              rw [loop_cont _ i i2 hbody]; exact hres
            · cases res with
              | some p => exact hspec
              | none =>
                intro k hk hle hov
                rcases Nat.eq_or_lt_of_le hle with rfl | hgt
                · refine ⟨⟨nr₁, hnr₁, ?_⟩, ⟨nr₂, hnr₂, ?_⟩⟩
                  · unfold InRange; unfold RangesOverlap at hov₁
                    change nr₁.begin.val ≤ old_r.begin.val ∧ old_r.begin.val < RangeEnd nr₁
                    omega
                  · unfold InRange; unfold RangesOverlap at hov₂
                    change nr₂.begin.val ≤ RangeEnd old_r - 1 ∧ RangeEnd old_r - 1 < RangeEnd nr₂
                    unfold RangeEnd at hov₂ heeq₂ ⊢; unfold RangeValid at hv; omega
                · exact hspec k hk (by simp at hi2_val; omega) hov
  unfold find_range_to_shorten
  obtain ⟨res, hres, hspec⟩ := hloop old_ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  cases res with
  | some p => exact hspec
  | none =>
    intro r hr hov
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
    exact hspec k hk (by simp) hov

-- 4c. `find_best_split` (exact goal-gap endpoints)

private def GapEndpointsInv (goal : List Range) (old_end : Nat) (state : GapScanState) : Prop :=
  (∀ pe, state.prev_end = some pe →
    pe.val = old_end ∨ ∃ g ∈ goal, RangeEnd g = pe.val) ∧
  (∀ gap, state.best = some gap →
    ∃ g₁ ∈ goal, ∃ g₂ ∈ goal, gap.begin.val = RangeEnd g₁ ∧ RangeEnd gap = g₂.begin.val)

private theorem step_interior_gap_endpoints
    {goal : List Range} {state : GapScanState} {old_end : Std.U64}
    {old_interior nr : Range}
    (hno_int : RangeNoOverflow old_interior)
    (hint_lt : RangeEnd old_interior < old_end.val)
    (hnr_mem : nr ∈ goal) (hnr_val : RangeValid nr)
    (hinv : GapEndpointsInv goal old_end.val state) :
    ∃ state', step_interior_gap state old_end old_interior nr = ok state' ∧
      GapEndpointsInv goal old_end.val state' := by
  unfold step_interior_gap
  obtain ⟨nr_end, hnr_end, hnr_end_val⟩ := u64_add_ok nr.begin nr.length hnr_val.2
  have finish : ∀ (best : Option Range),
      (∀ gap, best = some gap →
        ∃ g₁ ∈ goal, ∃ g₂ ∈ goal, gap.begin.val = RangeEnd g₁ ∧ RangeEnd gap = g₂.begin.val) →
      ∃ state',
        (do
          let nr_end ← nr.begin + nr.length
          if nr_end <= old_end then ok ({ best := best, prev_end := some nr_end } : GapScanState)
          else ok ({ best := best, prev_end := some old_end } : GapScanState)) = ok state' ∧
        GapEndpointsInv goal old_end.val state' := by
    intro best hbest_inv
    rw [hnr_end, bind_ok]
    by_cases hle : nr_end <= old_end
    · simp only [hle, ↓reduceIte]
      refine ⟨{ best := best, prev_end := some nr_end }, rfl, ?_, hbest_inv⟩
      intro pe hpe; injection hpe with h; subst h
      right; exact ⟨nr, hnr_mem, by unfold RangeEnd; omega⟩
    · simp only [hle, ↓reduceIte]
      refine ⟨{ best := best, prev_end := some old_end }, rfl, ?_, hbest_inv⟩
      intro pe hpe; injection hpe with h; subst h
      left; rfl
  cases hpe : state.prev_end with
  | none =>
    simp only [bind_ok]
    exact finish state.best hinv.2
  | some pe =>
    dsimp only
    by_cases hlt : pe < nr.begin
    · have hlt_nat : pe.val < nr.begin.val := by scalar_tac
      obtain ⟨glen, hglen, hglen_val⟩ := u64_sub_ok nr.begin pe (by omega)
      let cand : Range := { begin := pe, length := glen }
      have hcand_no : RangeNoOverflow cand := by
        unfold RangeNoOverflow RangeEnd; dsimp [cand]
        have := u64_val_le_max nr.begin; omega
      obtain ⟨bcov, hbcov, hbcov_iff⟩ := is_covered_by_spec cand old_interior hcand_no hno_int
      dsimp [cand] at hbcov
      cases bcov with
      | false =>
        simp only [hlt, ↓reduceIte, hglen, bind_ok, hbcov, Bool.false_eq_true]
        exact finish state.best hinv.2
      | true =>
        have hcov := hbcov_iff.mp rfl
        have hcand_end : RangeEnd cand = nr.begin.val := by
          unfold RangeEnd; dsimp [cand]; omega
        have hpe_lt_end : pe.val < old_end.val := by omega
        have hg₁_ex : ∃ g₁ ∈ goal, RangeEnd g₁ = pe.val := by
          rcases hinv.1 pe hpe with heq | hex
          · omega
          · exact hex
        have hcand_inv : ∃ g₁ ∈ goal, ∃ g₂ ∈ goal,
            cand.begin.val = RangeEnd g₁ ∧ RangeEnd cand = g₂.begin.val := by
          obtain ⟨g₁, hg₁, hge₁⟩ := hg₁_ex
          exact ⟨g₁, hg₁, nr, hnr_mem, hge₁.symm, hcand_end⟩
        simp only [hlt, ↓reduceIte, hglen, bind_ok, hbcov]
        cases hst : state.best with
        | none =>
          obtain ⟨st', hst', hinv'⟩ :=
            finish (some cand) (fun gap hgap => by injection hgap with h; subst h; exact hcand_inv)
          refine ⟨st', ?_, hinv'⟩
          simpa [cand] using hst'
        | some bg =>
          by_cases htake : glen > bg.length
          · obtain ⟨st', hst', hinv'⟩ :=
              finish (some cand) (fun gap hgap => by injection hgap with h; subst h; exact hcand_inv)
            refine ⟨st', ?_, hinv'⟩
            simpa [htake, cand] using hst'
          · obtain ⟨st', hst', hinv'⟩ :=
              finish (some bg) (fun gap hgap => by rw [← hst] at hgap; exact hinv.2 gap hgap)
            refine ⟨st', ?_, hinv'⟩
            simpa [htake] using hst'
    · simp only [hlt, ↓reduceIte, bind_ok]
      exact finish state.best hinv.2

private theorem best_interior_gap_for_endpoints
    (old_r : Range) (goal : Slice Range)
    (hold : RangeValid old_r) (hgoal : AllRangesValid goal.val) :
    ∃ res, best_interior_gap_for old_r goal = ok res ∧
      ∀ gap, res = some gap →
        ∃ g₁ ∈ goal.val, ∃ g₂ ∈ goal.val,
          gap.begin.val = RangeEnd g₁ ∧ RangeEnd gap = g₂.begin.val := by
  unfold best_interior_gap_for
  by_cases hle2 : old_r.length <= 2#u64
  · simp only [hle2, ↓reduceIte]
    exact ⟨none, rfl, fun _ h => by cases h⟩
  · simp only [hle2, ↓reduceIte]
    have hgt2 : 2 < old_r.length.val := by scalar_tac
    obtain ⟨old_end, hold_end, hold_end_val⟩ := u64_add_ok old_r.begin old_r.length hold.2
    obtain ⟨ibeg, hibeg, hibeg_val⟩ := u64_add_ok old_r.begin 1#u64 (by
      unfold RangeValid RangeEnd at hold; simp; omega)
    obtain ⟨ilen, hilen, hilen_val⟩ := u64_sub_ok old_r.length 2#u64 (by simp; omega)
    rw [hold_end, bind_ok, hibeg, bind_ok, hilen, bind_ok]
    let old_int : Range := { begin := ibeg, length := ilen }
    have hno_int : RangeNoOverflow old_int := by
      unfold RangeNoOverflow RangeEnd; dsimp [old_int]
      unfold RangeValid RangeEnd at hold; simp at hibeg_val hilen_val; omega
    have hint_lt : RangeEnd old_int < old_end.val := by
      unfold RangeEnd; dsimp [old_int]; simp at hibeg_val hilen_val; omega
    have hloop : ∀ (fuel : Nat) (state : GapScanState) (i : Std.Usize),
        i.val ≤ goal.val.length →
        goal.val.length - i.val = fuel →
        GapEndpointsInv goal.val old_end.val state →
        ∃ state', best_interior_gap_for_loop old_r.begin old_r.length goal old_end
          ibeg ilen state i = ok state' ∧
          GapEndpointsInv goal.val old_end.val state' := by
      intro fuel
      induction fuel with
      | zero =>
        intro state i hi hfuel hinv
        have hnotlt : ¬ (i < Slice.len goal) := by
          have := slice_len_val goal; scalar_tac
        have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length goal old_end
            ibeg ilen state i = ok (.done state) := by
          unfold best_interior_gap_for_loop.body; simp [hnotlt]
        refine ⟨state, ?_, hinv⟩
        unfold best_interior_gap_for_loop; exact loop_done _ (state, i) _ hbody
      | succ fuel ih =>
        intro state i hi hfuel hinv
        have hlt : i.val < goal.val.length := by omega
        have hlt_u : i < Slice.len goal := by
          have := slice_len_val goal; scalar_tac
        have hidx := slice_index_ok goal i hlt
        set nr := goal.val[i.val]'hlt
        have hv_nr := hgoal _ (List.getElem_mem hlt)
        have hov_r : RangeValid { begin := old_r.begin, length := old_r.length } := hold
        obtain ⟨b, hb, _⟩ := is_overlap_spec { begin := old_r.begin, length := old_r.length } nr hov_r hv_nr
        have hmax := slice_length_le_max goal
        obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
        cases b with
        | false =>
          have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length goal old_end
              ibeg ilen state i = ok (.cont (state, i2)) := by
            unfold best_interior_gap_for_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
          obtain ⟨state', hs', hinv'⟩ :=
            ih state i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hinv
          refine ⟨state', ?_, hinv'⟩
          unfold best_interior_gap_for_loop at hs' ⊢
          rw [loop_cont _ (state, i) (state, i2) hbody]; exact hs'
        | true =>
          obtain ⟨state1, hs1, hinv1⟩ :=
            step_interior_gap_endpoints hno_int hint_lt (List.getElem_mem hlt) hv_nr hinv
          have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length goal old_end
              ibeg ilen state i = ok (.cont (state1, i2)) := by
            unfold best_interior_gap_for_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, ↓reduceIte]
            rw [show ({ begin := ibeg, length := ilen } : Range) = old_int from rfl, hs1, bind_ok, hi2, bind_ok]
          obtain ⟨state', hs', hinv'⟩ :=
            ih state1 i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hinv1
          refine ⟨state', ?_, hinv'⟩
          unfold best_interior_gap_for_loop at hs' ⊢
          rw [loop_cont _ (state, i) (state1, i2) hbody]; exact hs'
    obtain ⟨state', hs', hinv'⟩ :=
      hloop goal.val.length { best := none, prev_end := none } 0#usize
        (by simp) (by simp) ⟨(fun _ h => by cases h), (fun _ h => by cases h)⟩
    rw [hs', bind_ok]
    exact ⟨state'.best, rfl, hinv'.2⟩

private theorem find_best_split_endpoints_spec
    (old_ranges goal : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hgoal : SortedCoalesced goal.val) :
    ∃ res, find_best_split old_ranges goal = ok res ∧
      match res with
      | none => True
      | some (old_r, gap) =>
          old_r ∈ old_ranges.val ∧
          RangeValid gap ∧
          old_r.begin.val < gap.begin.val ∧
          RangeEnd gap < RangeEnd old_r ∧
          (∀ g ∈ goal.val, ¬ RangesOverlap gap g) ∧
          ∃ j, ∃ hj : j + 1 < goal.val.length,
            gap.begin.val = RangeEnd (goal.val[j]'(by omega)) ∧
            RangeEnd gap = (goal.val[j + 1]'hj).begin.val := by
  have hgoal_val := sortedCoalesced_allRangesValid hgoal
  have hgoal_sd := sortedCoalesced_to_sortedDisjoint hgoal
  obtain ⟨res0, hres0, hspec0⟩ := find_best_split_spec old_ranges goal hold hgoal_sd
  have hloop : ∀ (fuel : Nat) (best : Option (Range × Range)) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      (∀ r gap, best = some (r, gap) →
        ∃ g₁ ∈ goal.val, ∃ g₂ ∈ goal.val,
          gap.begin.val = RangeEnd g₁ ∧ RangeEnd gap = g₂.begin.val) →
      ∃ res, find_best_split_loop old_ranges goal best i = ok res ∧
        ∀ r gap, res = some (r, gap) →
          ∃ g₁ ∈ goal.val, ∃ g₂ ∈ goal.val,
            gap.begin.val = RangeEnd g₁ ∧ RangeEnd gap = g₂.begin.val := by
    intro fuel
    induction fuel with
    | zero =>
      intro best i hi hfuel hbest
      have hnotlt : ¬ (i < Slice.len old_ranges) := by
        have := slice_len_val old_ranges; scalar_tac
      have hbody : find_best_split_loop.body old_ranges goal best i = ok (.done best) := by
        unfold find_best_split_loop.body; simp [hnotlt]
      refine ⟨best, ?_, hbest⟩
      unfold find_best_split_loop; exact loop_done _ (best, i) _ hbody
    | succ fuel ih =>
      intro best i hi hfuel hbest
      have hlt : i.val < old_ranges.val.length := by omega
      have hlt_u : i < Slice.len old_ranges := by
        have := slice_len_val old_ranges; scalar_tac
      have hidx := slice_index_ok old_ranges i hlt
      set old_r := old_ranges.val[i.val]'hlt
      have hv_old := hold _ (List.getElem_mem hlt)
      obtain ⟨og, hog, hog_spec⟩ := best_interior_gap_for_endpoints old_r goal hv_old hgoal_val
      have hmax := slice_length_le_max old_ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hstep : ∃ best1,
          find_best_split_loop.body old_ranges goal best i = ok (.cont (best1, i2)) ∧
          ∀ r gap, best1 = some (r, gap) →
            ∃ g₁ ∈ goal.val, ∃ g₂ ∈ goal.val,
              gap.begin.val = RangeEnd g₁ ∧ RangeEnd gap = g₂.begin.val := by
        cases og with
        | none =>
          refine ⟨best, ?_, hbest⟩
          unfold find_best_split_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hog, hi2]
        | some gap =>
          cases hst : best with
          | none =>
            refine ⟨some (old_r, gap), ?_, ?_⟩
            · unfold find_best_split_loop.body
              simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hog, hi2]
              simp
            · intro r g heq
              injection heq with h1; injection h1 with _ hg; subst hg
              exact hog_spec gap rfl
          | some p =>
            rcases p with ⟨br, bg⟩
            by_cases htake : gap.length > bg.length
            · have htake_nat : bg.length.val < gap.length.val := by scalar_tac
              refine ⟨some (old_r, gap), ?_, ?_⟩
              · unfold find_best_split_loop.body
                simp [hlt_u, hidx, hog, htake_nat, hi2]
              · intro r g heq
                injection heq with h1; injection h1 with _ hg; subst hg
                exact hog_spec gap rfl
            · have htake_nat : ¬ (bg.length.val < gap.length.val) := by scalar_tac
              refine ⟨some (br, bg), ?_, ?_⟩
              · unfold find_best_split_loop.body
                simp [hlt_u, hidx, hog, htake_nat, hi2]
              · intro r g heq
                rw [← hst] at heq; exact hbest r g heq
      obtain ⟨best1, hbody, hbest1⟩ := hstep
      obtain ⟨res, hres, hspec⟩ := ih best1 i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hbest1
      refine ⟨res, ?_, hspec⟩
      unfold find_best_split_loop at hres ⊢
      rw [loop_cont _ (best, i) (best1, i2) hbody]; exact hres
  obtain ⟨res1, hres1, hspec1⟩ :=
    hloop old_ranges.val.length none 0#usize (by simp) (by simp) (fun _ _ h => by cases h)
  have hres_eq : res1 = res0 := Result.ok_injective (hres1.symm.trans hres0)
  subst hres_eq
  refine ⟨res1, hres0, ?_⟩
  cases res1 with
  | none => trivial
  | some p =>
    rcases p with ⟨old_r, gap⟩
    rcases hspec0 with ⟨hmem, hv_gap, hb_gt, he_lt, hdisj⟩
    obtain ⟨g₁, hg₁, g₂, hg₂, hgap_b, hgap_e⟩ := hspec1 old_r gap rfl
    obtain ⟨a, ha, rfl⟩ := List.mem_iff_getElem.mp hg₁
    obtain ⟨b, hb, rfl⟩ := List.mem_iff_getElem.mp hg₂
    have hab : a < b := by
      rcases Nat.lt_trichotomy a b with hlt | heq | hgt
      · exact hlt
      · subst heq
        have hva := hgoal_val _ (List.getElem_mem ha)
        unfold RangeValid at hva hv_gap; unfold RangeEnd at hva hv_gap hgap_b hgap_e; omega
      · have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal hb ha hgt
        have hvb := hgoal_val _ (List.getElem_mem hb)
        unfold RangeValid at hvb hv_gap; unfold RangeEnd at hvb hv_gap hgap_b hgap_e hsep; omega
    have hb_eq : b = a + 1 := by
      by_contra hne
      have ha1 : a + 1 < b := by omega
      have ha1_lt : a + 1 < goal.val.length := by omega
      have hsep1 := sortedCoalesced_end_lt_begin_of_lt hgoal ha ha1_lt (by omega)
      have hsep2 := sortedCoalesced_end_lt_begin_of_lt hgoal ha1_lt hb ha1
      have hva1 := hgoal_val _ (List.getElem_mem ha1_lt)
      apply hdisj (goal.val[a + 1]'ha1_lt) (List.getElem_mem ha1_lt)
      unfold RangesOverlap RangeEnd at *
      unfold RangeValid RangeEnd at hv_gap hva1
      exact ⟨hv_gap.1, hva1.1, by omega, by omega⟩
    subst hb_eq
    exact ⟨hmem, hv_gap, hb_gt, he_lt, hdisj, a, hb, hgap_b, hgap_e⟩

-- 4d. `find_best_merge` (adjacency of returned pair)

private theorem is_covered_by_any_ok
    (gap : Range) (new_ranges : Slice Range)
    (hgap : RangeNoOverflow gap) (hnew : AllRangesValid new_ranges.val) :
    ∃ res, is_covered_by_any gap new_ranges = ok res := by
  have hloop : ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ new_ranges.val.length →
      new_ranges.val.length - i.val = fuel →
      ∃ res, is_covered_by_any_loop gap new_ranges i = ok res := by
    intro fuel
    induction fuel with
    | zero =>
      intro i hi hfuel
      have hnotlt : ¬ (i < Slice.len new_ranges) := by
        have := slice_len_val new_ranges; scalar_tac
      have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.done false) := by
        unfold is_covered_by_any_loop.body; simp [hnotlt]
      exact ⟨false, by unfold is_covered_by_any_loop; exact loop_done _ i _ hbody⟩
    | succ fuel ih =>
      intro i hi hfuel
      have hlt : i.val < new_ranges.val.length := by omega
      have hlt_u : i < Slice.len new_ranges := by
        have := slice_len_val new_ranges; scalar_tac
      have hidx := slice_index_ok new_ranges i hlt
      have hv := hnew _ (List.getElem_mem hlt)
      obtain ⟨b, hb, _⟩ := is_covered_by_spec gap (new_ranges.val[i.val]'hlt) hgap hv.2
      cases b with
      | true =>
        have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.done true) := by
          unfold is_covered_by_any_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb]
        exact ⟨true, by unfold is_covered_by_any_loop; exact loop_done _ i _ hbody⟩
      | false =>
        have hmax := slice_length_le_max new_ranges
        obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
        have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.cont i2) := by
          unfold is_covered_by_any_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
        obtain ⟨res, hres⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
        refine ⟨res, ?_⟩
        unfold is_covered_by_any_loop at hres ⊢
        rw [loop_cont _ i i2 hbody]; exact hres
  unfold is_covered_by_any
  exact hloop new_ranges.val.length 0#usize (by simp) (by simp)

private theorem find_best_merge_adj_spec
    (old_ranges new_ranges : Slice Range)
    (hold : SortedCoalesced old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_best_merge old_ranges new_ranges = ok res ∧
      match res with
      | none => True
      | some (prev, next) =>
          (∃ m, ∃ hm : m + 1 < old_ranges.val.length,
            old_ranges.val[m]'(by omega) = prev ∧ old_ranges.val[m + 1]'hm = next) ∧
          RangeEnd prev < next.begin.val ∧
          ∃ nr ∈ new_ranges.val,
            nr.begin.val ≤ RangeEnd prev ∧ next.begin.val ≤ RangeEnd nr := by
  have hold_val := sortedCoalesced_allRangesValid hold
  have hold_sd := sortedCoalesced_to_sortedDisjoint hold
  obtain ⟨res0, hres0, hspec0⟩ := find_best_merge_spec old_ranges new_ranges hold_sd hnew
  have hloop : ∀ (fuel : Nat) (best : Option (Std.U64 × Range × Range)) (i : Std.Usize),
      i.val < Usize.max →
      old_ranges.val.length - (i.val + 1) = fuel →
      (∀ len p n, best = some (len, p, n) →
        ∃ m, ∃ hm : m + 1 < old_ranges.val.length,
          old_ranges.val[m]'(by omega) = p ∧ old_ranges.val[m + 1]'hm = n) →
      ∃ res, find_best_merge_loop old_ranges new_ranges best i = ok res ∧
        ∀ len p n, res = some (len, p, n) →
          ∃ m, ∃ hm : m + 1 < old_ranges.val.length,
            old_ranges.val[m]'(by omega) = p ∧ old_ranges.val[m + 1]'hm = n := by
    intro fuel
    induction fuel with
    | zero =>
      intro best i hi_max hfuel hbest
      obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hnotlt : ¬ (i1 < Slice.len old_ranges) := by
        have := slice_len_val old_ranges; simp at hi1_val; scalar_tac
      have hbody : find_best_merge_loop.body old_ranges new_ranges best i = ok (.done best) := by
        unfold find_best_merge_loop.body; simp only [hi1, bind_ok, hnotlt, ↓reduceIte]
      refine ⟨best, ?_, hbest⟩
      unfold find_best_merge_loop; exact loop_done _ (best, i) _ hbody
    | succ fuel ih =>
      intro best i hi_max hfuel hbest
      obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hi1_lt : i1.val < old_ranges.val.length := by simp at hi1_val; omega
      have hi_lt : i.val < old_ranges.val.length := by simp at hi1_val; omega
      have hi1_lt_u : i1 < Slice.len old_ranges := by
        have := slice_len_val old_ranges; scalar_tac
      have hidx0 := slice_index_ok old_ranges i hi_lt
      have hidx1 := slice_index_ok old_ranges i1 hi1_lt
      set prev := old_ranges.val[i.val]'hi_lt
      set next := old_ranges.val[i1.val]'hi1_lt
      have hv_prev := hold_val _ (List.getElem_mem hi_lt)
      obtain ⟨prev_end, hprev_end, hprev_end_val⟩ := u64_add_ok prev.begin prev.length hv_prev.2
      have hstep : ∃ best1,
          find_best_merge_loop.body old_ranges new_ranges best i = ok (.cont (best1, i1)) ∧
          ∀ len p n, best1 = some (len, p, n) →
            ∃ m, ∃ hm : m + 1 < old_ranges.val.length,
              old_ranges.val[m]'(by omega) = p ∧ old_ranges.val[m + 1]'hm = n := by
        by_cases hgap_lt : prev_end < next.begin
        · have hgap_lt_nat : prev_end.val < next.begin.val := by scalar_tac
          obtain ⟨glen, hglen, hglen_val⟩ := u64_sub_ok next.begin prev_end (by omega)
          let gap : Range := { begin := prev_end, length := glen }
          have hgap_no : RangeNoOverflow gap := by
            unfold RangeNoOverflow RangeEnd; dsimp [gap]
            have := u64_val_le_max next.begin; omega
          obtain ⟨bcov, hbcov⟩ := is_covered_by_any_ok gap new_ranges hgap_no hnew
          dsimp [gap] at hbcov
          cases bcov with
          | false =>
            refine ⟨best, ?_, hbest⟩
            unfold find_best_merge_loop.body
            simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
              hgap_lt, hglen, hbcov, Bool.false_eq_true]
          | true =>
            have hadj_i : ∃ m, ∃ hm : m + 1 < old_ranges.val.length,
                old_ranges.val[m]'(by omega) = prev ∧ old_ranges.val[m + 1]'hm = next :=
              ⟨i.val, by simp at hi1_val; omega, rfl, by simp [next, hi1_val]⟩
            cases hst : best with
            | none =>
              refine ⟨some (glen, prev, next), ?_, ?_⟩
              · unfold find_best_merge_loop.body
                simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
                  hgap_lt, hglen, hbcov]
                simp
              · intro len p n heq
                injection heq with h1; injection h1 with _ h2; injection h2 with hp hn
                subst hp; subst hn; exact hadj_i
            | some t =>
              rcases t with ⟨bl, bp, bn⟩
              by_cases htake : glen < bl
              · have htake_nat : glen.val < bl.val := by scalar_tac
                refine ⟨some (glen, prev, next), ?_, ?_⟩
                · unfold find_best_merge_loop.body
                  simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
                    hgap_lt, hglen, hbcov]
                  simp [htake_nat]
                · intro len p n heq
                  injection heq with h1; injection h1 with _ h2; injection h2 with hp hn
                  subst hp; subst hn; exact hadj_i
              · have htake_nat : ¬ (glen.val < bl.val) := by scalar_tac
                refine ⟨some (bl, bp, bn), ?_, ?_⟩
                · unfold find_best_merge_loop.body
                  simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
                    hgap_lt, hglen, hbcov]
                  simp [htake_nat]
                · intro len p n heq
                  rw [← hst] at heq; exact hbest len p n heq
        · refine ⟨best, ?_, hbest⟩
          unfold find_best_merge_loop.body
          simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end, hgap_lt, ↓reduceIte]
      obtain ⟨best1, hbody, hbest1⟩ := hstep
      have hmax := slice_length_le_max old_ranges
      obtain ⟨res, hres, hspec⟩ := ih best1 i1 (by omega) (by simp at hi1_val; omega) hbest1
      refine ⟨res, ?_, hspec⟩
      unfold find_best_merge_loop at hres ⊢
      rw [loop_cont _ (best, i) (best1, i1) hbody]; exact hres
  have h0_lt : (0#usize).val < Usize.max := by
    have := usize_max_ge_one; simp; omega
  obtain ⟨best, hbest, hbest_adj⟩ :=
    hloop (old_ranges.val.length - 1) none 0#usize h0_lt (by simp) (fun _ _ _ h => by cases h)
  refine ⟨res0, hres0, ?_⟩
  cases hb : best with
  | none =>
    have hfm : find_best_merge old_ranges new_ranges = ok none := by
      unfold find_best_merge; rw [hb] at hbest; rw [hbest, bind_ok]
    have hres_none : res0 = none := Result.ok_injective (hres0.symm.trans hfm)
    rw [hres_none]; trivial
  | some t =>
    rcases t with ⟨len, bp, bn⟩
    have hfm : find_best_merge old_ranges new_ranges = ok (some (bp, bn)) := by
      unfold find_best_merge; rw [hb] at hbest; rw [hbest, bind_ok]; rfl
    have hres_some : res0 = some (bp, bn) := Result.ok_injective (hres0.symm.trans hfm)
    rw [hres_some] at hspec0 ⊢
    exact ⟨hbest_adj len bp bn hb, hspec0.2.2.1, hspec0.2.2.2⟩

-- 4e. Vec / Slice operation specs for `apply_step`, `apply_split_vec`, `apply_merge_vec`

private theorem clone_slice_spec (src : Slice Range) :
    ∃ v, clone_slice src = ok v ∧ v.val = src.val := by
  have hloop : ∀ (fuel : Nat) (out : alloc.vec.Vec Range) (i : Std.Usize),
      i.val ≤ src.val.length →
      src.val.length - i.val = fuel →
      out.val = src.val.take i.val →
      ∃ res, clone_slice_loop src out i = ok res ∧ res.val = src.val := by
    intro fuel
    induction fuel with
    | zero =>
      intro out i hi hfuel hout
      have heq : i.val = src.val.length := by omega
      have hnotlt : ¬ (i < Slice.len src) := by
        have := slice_len_val src; scalar_tac
      have hbody : clone_slice_loop.body src out i = ok (.done out) := by
        unfold clone_slice_loop.body; simp [hnotlt]
      refine ⟨out, ?_, by rw [hout, heq, List.take_length]⟩
      unfold clone_slice_loop; exact loop_done _ (out, i) _ hbody
    | succ fuel ih =>
      intro out i hi hfuel hout
      have hlt : i.val < src.val.length := by omega
      have hlt_u : i < Slice.len src := by
        have := slice_len_val src; scalar_tac
      have hidx := slice_index_ok src i hlt
      have hmax := slice_length_le_max src
      have hout_len : out.val.length = i.val := by rw [hout, List.length_take_of_le hi]
      obtain ⟨out1, hout1, hout1_val⟩ := vec_push_ok out (src.val[i.val]'hlt) (by omega)
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hbody : clone_slice_loop.body src out i = ok (.cont (out1, i2)) := by
        unfold clone_slice_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hout1, hi2]
      have hout1_take : out1.val = src.val.take i2.val := by
        have hi2_eq : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
        rw [hout1_val, hout, hi2_eq, List.take_add_one, List.getElem?_eq_getElem hlt]
        rfl
      obtain ⟨res, hres, hres_val⟩ :=
        ih out1 i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hout1_take
      refine ⟨res, ?_, hres_val⟩
      unfold clone_slice_loop at hres ⊢
      rw [loop_cont _ (out, i) (out1, i2) hbody]; exact hres
  unfold clone_slice
  exact hloop src.val.length (alloc.vec.Vec.new Range) 0#usize
    (by simp) (by simp) (by rw [vec_new_val]; simp)

private theorem find_range_idx_spec (ranges : Slice Range) (target : Range) :
    ∃ res, find_range_idx ranges target = ok res ∧
      match res with
      | none => target ∉ ranges.val
      | some idx => ∃ h : idx.val < ranges.val.length, ranges.val[idx.val]'h = target := by
  have hloop : ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ ranges.val.length →
      ranges.val.length - i.val = fuel →
      ∃ res, find_range_idx_loop ranges target i = ok res ∧
        match res with
        | none => ∀ k (hk : k < ranges.val.length), i.val ≤ k → ranges.val[k]'hk ≠ target
        | some idx =>
            ∃ h : idx.val < ranges.val.length,
              i.val ≤ idx.val ∧ ranges.val[idx.val]'h = target := by
    intro fuel
    induction fuel with
    | zero =>
      intro i hi hfuel
      have hnotlt : ¬ (i < Slice.len ranges) := by
        have := slice_len_val ranges; scalar_tac
      have hbody : find_range_idx_loop.body ranges target i = ok (.done none) := by
        unfold find_range_idx_loop.body; simp [hnotlt]
      refine ⟨none, ?_, fun k hk hge => by omega⟩
      unfold find_range_idx_loop; exact loop_done _ i _ hbody
    | succ fuel ih =>
      intro i hi hfuel
      have hlt : i.val < ranges.val.length := by omega
      have hlt_u : i < Slice.len ranges := by
        have := slice_len_val ranges; scalar_tac
      have hidx := slice_index_ok ranges i hlt
      set r := ranges.val[i.val]'hlt
      have hmax := slice_length_le_max ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      by_cases hbeq : r.begin = target.begin
      · by_cases hleq : r.length = target.length
        · have hbody : find_range_idx_loop.body ranges target i = ok (.done (some i)) := by
            unfold find_range_idx_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbeq, hleq]
          refine ⟨some i, ?_, hlt, le_refl _, ?_⟩
          · unfold find_range_idx_loop; exact loop_done _ i _ hbody
          · cases hr : ranges.val[i.val]'hlt
            cases target
            simp only [r, hr] at hbeq hleq; simp [hbeq, hleq]
        · have hbody : find_range_idx_loop.body ranges target i = ok (.cont i2) := by
            unfold find_range_idx_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbeq, hleq, hi2]
          obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
          refine ⟨res, ?_, ?_⟩
          · unfold find_range_idx_loop at hres ⊢
            rw [loop_cont _ i i2 hbody]; exact hres
          · cases res with
            | none =>
              intro k hk hge heq
              by_cases hki : k = i.val
              · subst hki; exact hleq (congrArg Range.length heq)
              · exact hspec k hk (by simp at hi2_val; omega) heq
            | some idx =>
              rcases hspec with ⟨h1, h2, h3⟩
              exact ⟨h1, by simp at hi2_val; omega, h3⟩
      · have hbody : find_range_idx_loop.body ranges target i = ok (.cont i2) := by
          unfold find_range_idx_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbeq, hi2]
        obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
        refine ⟨res, ?_, ?_⟩
        · unfold find_range_idx_loop at hres ⊢
          rw [loop_cont _ i i2 hbody]; exact hres
        · cases res with
          | none =>
            intro k hk hge heq
            by_cases hki : k = i.val
            · subst hki; exact hbeq (congrArg Range.begin heq)
            · exact hspec k hk (by simp at hi2_val; omega) heq
          | some idx =>
            rcases hspec with ⟨h1, h2, h3⟩
            exact ⟨h1, by simp at hi2_val; omega, h3⟩
  unfold find_range_idx
  obtain ⟨res, hres, hspec⟩ := hloop ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  cases res with
  | none =>
    intro hmem
    obtain ⟨k, hk, hget⟩ := List.mem_iff_getElem.mp hmem
    exact hspec k hk (by simp) hget
  | some idx =>
    rcases hspec with ⟨h1, _, h3⟩
    exact ⟨h1, h3⟩

private theorem vec_remove_at_spec
    (v : alloc.vec.Vec Range) (idx : Std.Usize) (hidx : idx.val < v.val.length) :
    ∃ rem v', vec_remove_at v idx = ok (rem, v') ∧
      rem = v.val[idx.val]'hidx ∧
      v'.val = v.val.take idx.val ++ v.val.drop (idx.val + 1) := by
  have hloop : ∀ (orig : List Range) (last : Std.Usize),
      (hidx_o : idx.val < orig.length) → (hlast : last.val = orig.length - 1) →
      ∀ (fuel : Nat) (w : alloc.vec.Vec Range) (i : Std.Usize),
        (hi_ge : idx.val ≤ i.val) → (hi_le : i.val ≤ last.val) → last.val - i.val = fuel →
        (hwlen : w.val.length = orig.length) →
        (∀ k (hk : k < idx.val), w.val[k]'(by omega) = orig[k]'(by omega)) →
        (∀ k (_hk1 : idx.val ≤ k) (hk2 : k < i.val), w.val[k]'(by omega) = orig[k + 1]'(by omega)) →
        (∀ k (_hk1 : i.val ≤ k) (hk2 : k < orig.length), w.val[k]'(by omega) = orig[k]'(by omega)) →
        ∃ w', vec_remove_at_loop w last i = ok w' ∧
          ∃ hwlen' : w'.val.length = orig.length,
            (∀ k (hk : k < idx.val), w'.val[k]'(by omega) = orig[k]'(by omega)) ∧
            (∀ k (_hk1 : idx.val ≤ k) (hk2 : k < last.val),
              w'.val[k]'(by omega) = orig[k + 1]'(by omega)) := by
    intro orig last hidx_o hlast fuel
    induction fuel with
    | zero =>
      intro w i hi_ge hi_le hfuel hwlen hlo hmid _
      have hi_eq : i.val = last.val := by omega
      have hnotlt : ¬ (i < last) := by scalar_tac
      have hbody : vec_remove_at_loop.body last w i = ok (.done w) := by
        unfold vec_remove_at_loop.body; simp [hnotlt]
      refine ⟨w, ?_, hwlen, hlo, fun k hk1 hk2 => hmid k hk1 (by omega)⟩
      unfold vec_remove_at_loop; exact loop_done _ (w, i) _ hbody
    | succ fuel ih =>
      intro w i hi_ge hi_le hfuel hwlen hlo hmid hhi
      have hlt_nat : i.val < last.val := by omega
      have hlt : i < last := by scalar_tac
      have hlast_max := usize_val_le_max last
      obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hi1_lt : i1.val < w.val.length := by simp at hi1_val; omega
      have hi_lt : i.val < w.val.length := by omega
      have hget := vec_index_ok w i1 hi1_lt
      have hmut := vec_index_mut_ok w i hi_lt
      set w1 := w.set i (w.val[i1.val]'hi1_lt)
      have hw1_val : w1.val = w.val.set i.val (w.val[i1.val]'hi1_lt) := vec_set_val w i _
      have hbody : vec_remove_at_loop.body last w i = ok (.cont (w1, i1)) := by
        unfold vec_remove_at_loop.body
        simp only [hlt, ↓reduceIte, hi1, bind_ok, hget, hmut, w1]; rfl
      have hw1_len : w1.val.length = orig.length := by rw [hw1_val, List.length_set, hwlen]
      obtain ⟨w', hw', hrest⟩ :=
        ih w1 i1 (by simp at hi1_val; omega) (by simp at hi1_val; omega)
          (by simp at hi1_val; omega) hw1_len
          (fun k hk => by simp only [hw1_val]; rw [List.getElem_set_ne (by omega)]; exact hlo k hk)
          (fun k hk1 hk2 => by
            simp only [hw1_val]
            by_cases hki : k = i.val
            · subst hki; rw [List.getElem_set_self]
              have hi1_eq : i1.val = i.val + 1 := by simp at hi1_val; omega
              simpa [hi1_eq] using hhi i1.val (by omega) (by omega)
            · rw [List.getElem_set_ne (by omega)]
              exact hmid k hk1 (by simp at hi1_val; omega))
          (fun k hk1 hk2 => by
            simp only [hw1_val]; rw [List.getElem_set_ne (by simp at hi1_val; omega)]
            exact hhi k (by simp at hi1_val; omega) hk2)
      refine ⟨w', ?_, hrest⟩
      unfold vec_remove_at_loop at hw' ⊢
      rw [loop_cont _ (w, i) (w1, i1) hbody]; exact hw'
  unfold vec_remove_at
  have hget := vec_index_ok v idx hidx
  rw [hget, bind_ok]
  have hlen_val := vec_len_val v
  obtain ⟨last, hlast, hlast_val⟩ := usize_sub_ok (alloc.vec.Vec.len v) 1#usize (by simp; omega)
  dsimp only; rw [hlast, bind_ok]
  have hlast_eq : last.val = v.val.length - 1 := by simp at hlast_val; omega
  obtain ⟨v1, hv1, hv1_len, hlo1, hmid1⟩ :=
    hloop v.val last hidx hlast_eq (last.val - idx.val) v idx
      (le_refl _) (by omega) rfl rfl (fun _ _ => rfl) (fun _ h1 h2 => by omega) (fun _ _ _ => rfl)
  rw [hv1, bind_ok]
  obtain ⟨v2, hv2, hv2_val⟩ := vec_resize_truncate_ok v1 last (v.val[idx.val]'hidx) (by omega)
  rw [hv2, bind_ok]
  refine ⟨v.val[idx.val]'hidx, v2, rfl, rfl, ?_⟩
  rw [hv2_val]
  apply List.ext_getElem
  · simp [hv1_len]; omega
  · intro k hk1 hk2
    have htake_len : (v.val.take idx.val).length = idx.val := List.length_take_of_le (by omega)
    rw [List.getElem_take]
    by_cases hlt : k < idx.val
    · rw [hlo1 k hlt, List.getElem_append_left (by omega)]; simp
    · rw [hmid1 k (by omega) (by simp [hv1_len] at hk1; omega)]
      rw [List.getElem_append_right (by omega), List.getElem_drop]
      congr 1; omega

private theorem vec_insert_at_spec
    (v : alloc.vec.Vec Range) (idx : Std.Usize) (val : Range)
    (hcap : v.val.length < Usize.max) (hidx : idx.val ≤ v.val.length) :
    ∃ v', vec_insert_at v idx val = ok v' ∧
      v'.val = v.val.take idx.val ++ [val] ++ v.val.drop idx.val := by
  have hloop : ∀ (orig : List Range), (hidx_o : idx.val ≤ orig.length) →
      ∀ (fuel : Nat) (w : alloc.vec.Vec Range) (i : Std.Usize),
        (hi_ge : idx.val ≤ i.val) → (hi_le : i.val ≤ orig.length) → i.val - idx.val = fuel →
        (hwlen : w.val.length = orig.length + 1) →
        (∀ k (hk : k < i.val), w.val[k]'(by omega) = orig[k]'(by omega)) →
        (∀ k (hk1 : i.val < k) (hk2 : k ≤ orig.length),
          w.val[k]'(by omega) = orig[k - 1]'(by omega)) →
        ∃ w', vec_insert_at_loop w idx i = ok w' ∧
          ∃ hwlen' : w'.val.length = orig.length + 1,
            (∀ k (hk : k < idx.val), w'.val[k]'(by omega) = orig[k]'(by omega)) ∧
            (∀ k (hk1 : idx.val < k) (hk2 : k ≤ orig.length),
              w'.val[k]'(by omega) = orig[k - 1]'(by omega)) := by
    intro orig hidx_o fuel
    induction fuel with
    | zero =>
      intro w i hi_ge hi_le hfuel hwlen hlo hhi
      have hi_eq : i.val = idx.val := by omega
      have hnotgt : ¬ (i > idx) := by scalar_tac
      have hbody : vec_insert_at_loop.body idx w i = ok (.done w) := by
        unfold vec_insert_at_loop.body; simp [hnotgt]
      refine ⟨w, ?_, hwlen, fun k hk => hlo k (by omega), fun k hk1 hk2 => hhi k (by omega) hk2⟩
      unfold vec_insert_at_loop; exact loop_done _ (w, i) _ hbody
    | succ fuel ih =>
      intro w i hi_ge hi_le hfuel hwlen hlo hhi
      have hgt_nat : idx.val < i.val := by omega
      have hgt : i > idx := by scalar_tac
      obtain ⟨i1, hi1, hi1_val⟩ := usize_sub_ok i 1#usize (by simp; omega)
      have hi1_lt : i1.val < w.val.length := by simp at hi1_val; omega
      have hi_lt : i.val < w.val.length := by omega
      have hget := vec_index_ok w i1 hi1_lt
      have hmut := vec_index_mut_ok w i hi_lt
      set w1 := w.set i (w.val[i1.val]'hi1_lt)
      have hw1_val : w1.val = w.val.set i.val (w.val[i1.val]'hi1_lt) := vec_set_val w i _
      have hbody : vec_insert_at_loop.body idx w i = ok (.cont (w1, i1)) := by
        unfold vec_insert_at_loop.body
        simp only [hgt, ↓reduceIte, hi1, bind_ok, hget, hmut, w1]; rfl
      have hw1_len : w1.val.length = orig.length + 1 := by rw [hw1_val, List.length_set, hwlen]
      obtain ⟨w', hw', hrest⟩ :=
        ih w1 i1 (by simp at hi1_val; omega) (by simp at hi1_val; omega)
          (by simp at hi1_val; omega) hw1_len
          (fun k hk => by
            simp only [hw1_val]; rw [List.getElem_set_ne (by simp at hi1_val; omega)]
            exact hlo k (by simp at hi1_val; omega))
          (fun k hk1 hk2 => by
            simp only [hw1_val]
            by_cases hki : k = i.val
            · subst hki; rw [List.getElem_set_self]
              have heq_idx : i1.val = i.val - 1 := by simp at hi1_val; omega
              simpa [heq_idx] using hlo i1.val (by omega)
            · rw [List.getElem_set_ne (by omega)]
              exact hhi k (by simp at hi1_val; omega) hk2)
      refine ⟨w', ?_, hrest⟩
      unfold vec_insert_at_loop at hw' ⊢
      rw [loop_cont _ (w, i) (w1, i1) hbody]; exact hw'
  unfold vec_insert_at
  obtain ⟨v1, hv1, hv1_val⟩ := vec_push_ok v val hcap
  rw [hv1, bind_ok]
  have hv1_len : v1.val.length = v.val.length + 1 := by rw [hv1_val]; simp
  have hlen_val : (alloc.vec.Vec.len v1).val = v.val.length + 1 := by rw [vec_len_val, hv1_len]
  obtain ⟨i1, hi1, hi1_val⟩ := usize_sub_ok (alloc.vec.Vec.len v1) 1#usize (by simp; omega)
  dsimp only; rw [hi1, bind_ok]
  have hi1_eq : i1.val = v.val.length := by simp at hi1_val; omega
  obtain ⟨v2, hv2, hv2_len, hlo2, hhi2⟩ :=
    hloop v.val hidx (i1.val - idx.val) v1 i1 (by omega) (by omega) rfl hv1_len
      (fun k hk => by simp only [hv1_val]; rw [List.getElem_append_left (by omega)])
      (fun k hk1 hk2 => by omega)
  rw [hv2, bind_ok]
  have hidx_lt : idx.val < v2.val.length := by omega
  have hmut := vec_index_mut_ok v2 idx hidx_lt
  rw [hmut, bind_ok]
  refine ⟨v2.set idx val, rfl, ?_⟩
  rw [vec_set_val]
  apply List.ext_getElem
  · simp [hv2_len]; omega
  · intro k hk1 hk2
    have htake_len : (v.val.take idx.val).length = idx.val := List.length_take_of_le hidx
    by_cases hlt : k < idx.val
    · rw [List.getElem_set_ne (by omega), hlo2 k hlt]
      rw [List.getElem_append_left (by simp [htake_len]; omega), List.getElem_append_left (by omega)]
      simp
    · by_cases heq : k = idx.val
      · subst heq
        rw [List.getElem_set_self, List.getElem_append_left (by simp [htake_len]),
          List.getElem_append_right (by omega)]
        simp [htake_len]
      · rw [List.getElem_set_ne (by omega), hhi2 k (by omega) (by simp [hv2_len] at hk1; omega)]
        rw [List.getElem_append_right (by simp [htake_len]; omega)]
        simp only [List.length_append, htake_len, List.length_singleton, List.getElem_drop]
        congr 1; omega

private theorem slices_eq_spec (a b : Slice Range) :
    ∃ res, slices_eq a b = ok res ∧ (res = true ↔ a.val = b.val) := by
  have hloop : (hlen : a.val.length = b.val.length) →
      ∀ (fuel : Nat) (i : Std.Usize),
        i.val ≤ a.val.length → a.val.length - i.val = fuel →
        ∃ res, slices_eq_loop a b i = ok res ∧
          (res = true ↔ ∀ k (hk : k < a.val.length), i.val ≤ k → a.val[k]'hk = b.val[k]'(by omega)) := by
    intro hlen fuel
    induction fuel with
    | zero =>
      intro i hi hfuel
      have hnotlt : ¬ (i < Slice.len a) := by
        have := slice_len_val a; scalar_tac
      have hbody : slices_eq_loop.body a b i = ok (.done true) := by
        unfold slices_eq_loop.body; simp [hnotlt]
      refine ⟨true, ?_, ?_⟩
      · unfold slices_eq_loop; exact loop_done _ i _ hbody
      · simp only [true_iff]; intro k hk hge; omega
    | succ fuel ih =>
      intro i hi hfuel
      have hlt : i.val < a.val.length := by omega
      have hlt_b : i.val < b.val.length := by omega
      have hlt_u : i < Slice.len a := by
        have := slice_len_val a; scalar_tac
      have hidxa := slice_index_ok a i hlt
      have hidxb := slice_index_ok b i hlt_b
      set ra := a.val[i.val]'hlt
      set rb := b.val[i.val]'hlt_b
      by_cases hbeq : ra.begin = rb.begin
      · have hbne : (ra.begin != rb.begin) = false := by simp [hbeq]
        by_cases hleq : ra.length = rb.length
        · have hlne : (ra.length != rb.length) = false := by simp [hleq]
          have hmax := slice_length_le_max a
          obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
          have hbody : slices_eq_loop.body a b i = ok (.cont i2) := by
            unfold slices_eq_loop.body
            simp only [hlt_u, ↓reduceIte, hidxa, bind_ok, hidxb, hbne, hlne, Bool.false_eq_true, hi2]
          obtain ⟨res, hres, hres_iff⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
          refine ⟨res, ?_, ?_⟩
          · unfold slices_eq_loop at hres ⊢
            rw [loop_cont _ i i2 hbody]; exact hres
          · rw [hres_iff]
            have hreq : ra = rb := by
              rcases hra : ra with ⟨ab, al⟩; rcases hrb : rb with ⟨bb, bl⟩
              rw [hra, hrb] at hbeq hleq; dsimp at hbeq hleq; simp [hbeq, hleq]
            constructor
            · intro hall k hk hge
              by_cases hki : k = i.val
              · subst hki; exact hreq
              · exact hall k hk (by simp at hi2_val; omega)
            · intro hall k hk hge; exact hall k hk (by simp at hi2_val; omega)
        · have hlne : (ra.length != rb.length) = true := bne_iff_ne.mpr hleq
          have hbody : slices_eq_loop.body a b i = ok (.done false) := by
            unfold slices_eq_loop.body
            simp only [hlt_u, ↓reduceIte, hidxa, bind_ok, hidxb, hbne, Bool.false_eq_true, hlne]
          refine ⟨false, ?_, ?_⟩
          · unfold slices_eq_loop; exact loop_done _ i _ hbody
          · simp only [Bool.false_eq_true, false_iff]
            intro hall; exact hleq (congrArg Range.length (hall i.val hlt (le_refl _)))
      · have hbne : (ra.begin != rb.begin) = true := bne_iff_ne.mpr hbeq
        have hbody : slices_eq_loop.body a b i = ok (.done false) := by
          unfold slices_eq_loop.body
          simp only [hlt_u, ↓reduceIte, hidxa, bind_ok, hidxb, hbne]
        refine ⟨false, ?_, ?_⟩
        · unfold slices_eq_loop; exact loop_done _ i _ hbody
        · simp only [Bool.false_eq_true, false_iff]
          intro hall; exact hbeq (congrArg Range.begin (hall i.val hlt (le_refl _)))
  unfold slices_eq
  by_cases hlen : Slice.len a = Slice.len b
  · have hne : (Slice.len a != Slice.len b) = false := by simp [hlen]
    simp only [hne, Bool.false_eq_true, ↓reduceIte]
    have hlen_nat : a.val.length = b.val.length := by
      have ha := slice_len_val a; have hb := slice_len_val b
      have := congrArg UScalar.val hlen; omega
    obtain ⟨res, hres, hres_iff⟩ := hloop hlen_nat a.val.length 0#usize (by simp) (by simp)
    refine ⟨res, hres, ?_⟩
    rw [hres_iff]
    constructor
    · intro hall; exact List.ext_getElem hlen_nat (fun k hk _ => hall k hk (by simp))
    · intro heq k hk _; simp [heq]
  · have hne : (Slice.len a != Slice.len b) = true := bne_iff_ne.mpr hlen
    simp only [hne, ↓reduceIte]
    refine ⟨false, rfl, ?_⟩
    simp only [Bool.false_eq_true, false_iff]
    intro heq; apply hlen; apply UScalar.eq_of_val_eq
    rw [slice_len_val, slice_len_val, heq]

-- 4f. `apply_split_vec` and `apply_merge_vec` budget lemmas

private theorem apply_split_vec_budget_spec
    {ranges : alloc.vec.Vec Range} {goal : List Range}
    {rts gap : Range} {j : Nat}
    (hrs_sc : SortedCoalesced ranges.val)
    (hgoal_sc : SortedCoalesced goal)
    (hcap : ranges.val.length + 1 ≤ Usize.max)
    (hmem : rts ∈ ranges.val)
    (hv_gap : RangeValid gap)
    (hgap_b_gt : rts.begin.val < gap.begin.val)
    (hgap_e_lt : RangeEnd gap < RangeEnd rts)
    (hj : j + 1 < goal.length)
    (hgap_b_eq : gap.begin.val = RangeEnd (goal[j]'(by omega)))
    (hgap_e_eq : RangeEnd gap = (goal[j + 1]'hj).begin.val) :
    ∃ out, apply_split_vec ranges rts gap = ok out ∧
      stepBudget out.val goal < stepBudget ranges.val goal := by
  unfold apply_split_vec
  dsimp only
  have hderef : (alloc.vec.Vec.deref ranges).val = ranges.val := vec_deref_val ranges
  obtain ⟨o, ho, ho_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref ranges) rts
  rw [ho, bind_ok]
  cases o with
  | none => rw [hderef] at ho_spec; exact False.elim (ho_spec hmem)
  | some idx =>
    rcases ho_spec with ⟨hidx_lt', hidx_eq'⟩
    have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
    have hidx_eq : ranges.val[idx.val]'hidx_lt = rts := by simpa [hderef] using hidx_eq'
    have hv_rts := sortedCoalesced_allRangesValid hrs_sc rts hmem
    obtain ⟨orig_end, horig_end, horig_end_val⟩ := u64_add_ok rts.begin rts.length hv_rts.2
    obtain ⟨gap_end, hgap_end, hgap_end_val⟩ := u64_add_ok gap.begin gap.length hv_gap.2
    obtain ⟨left_len, hleft_len, hleft_len_val⟩ := u64_sub_ok gap.begin rts.begin (by omega)
    obtain ⟨right_len, hright_len, hright_len_val⟩ :=
      u64_sub_ok orig_end gap_end (by unfold RangeEnd at hgap_e_lt; omega)
    have hmut := vec_index_mut_ok ranges idx hidx_lt
    let left_r : Range := { rts with length := left_len }
    let right_r : Range := { begin := gap_end, length := right_len }
    set ranges1 := ranges.set idx left_r
    have hr1_val : ranges1.val = ranges.val.set idx.val left_r := vec_set_val ranges idx left_r
    have hr1_len : ranges1.val.length = ranges.val.length := by rw [hr1_val, List.length_set]
    obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    have hidx1_nat : idx1.val = idx.val + 1 := by simpa using hidx1_val
    obtain ⟨out, hout, hout_val⟩ := vec_insert_at_spec ranges1 idx1 right_r (by omega) (by omega)
    have hlb : left_r.begin.val = rts.begin.val := rfl
    have hle : RangeEnd left_r = gap.begin.val := by unfold RangeEnd; dsimp [left_r]; omega
    have hrb : right_r.begin.val = RangeEnd gap := by unfold RangeEnd; dsimp [right_r]; omega
    have hre : RangeEnd right_r = RangeEnd rts := by
      unfold RangeEnd at hgap_e_lt ⊢; dsimp [right_r]; omega
    have hout_eq : out.val =
        ranges.val.take idx.val ++ [left_r, right_r] ++ ranges.val.drop (idx.val + 1) := by
      rw [hout_val, hr1_val, hidx1_nat, list_set_as_append ranges.val hidx_lt left_r]
      have htake_len : (ranges.val.take idx.val).length = idx.val := List.length_take_of_le (by omega)
      have h1 : (ranges.val.take idx.val ++ [left_r] ++ ranges.val.drop (idx.val + 1)).take (idx.val + 1) =
          ranges.val.take idx.val ++ [left_r] := by
        rw [List.take_append_of_le_length (by simp [htake_len])]
        exact List.take_of_length_le (by simp [htake_len])
      have h2 : (ranges.val.take idx.val ++ [left_r] ++ ranges.val.drop (idx.val + 1)).drop (idx.val + 1) =
          ranges.val.drop (idx.val + 1) := by
        rw [List.drop_append_of_le_length (by simp [htake_len])]
        have hlen_eq : (ranges.val.take idx.val ++ [left_r]).length = idx.val + 1 := by simp [htake_len]
        simp [hlen_eq]
      rw [h1, h2]; simp [List.append_assoc]
    have hsplit_r : ranges.val =
        ranges.val.take idx.val ++ [rts] ++ ranges.val.drop (idx.val + 1) := by
      simpa [hidx_eq] using list_split_at_idx ranges.val hidx_lt
    set g₁ := goal[j]'(by omega)
    set g₂ := goal[j + 1]'hj
    have hvg₁ := sortedCoalesced_allRangesValid hgoal_sc g₁ (List.getElem_mem _)
    have hvg₂ := sortedCoalesced_allRangesValid hgoal_sc g₂ (List.getElem_mem _)
    have hpe_eq : countProtrudingEnds out.val goal = countProtrudingEnds ranges.val goal := by
      have hp_pair := endpointProtrudes_split (List.getElem_mem (by omega : j < goal.length))
        (List.getElem_mem hj) hvg₁ hvg₂ hlb (by rw [hle, hgap_b_eq]) (by rw [hrb, hgap_e_eq]) hre
      conv_lhs => rw [hout_eq]
      conv_rhs => rw [hsplit_r]
      rw [countProtrudingEnds_append, countProtrudingEnds_append,
        countProtrudingEnds_append, countProtrudingEnds_append]
      simp only [countProtrudingEnds]
      omega
    have hsub : ∀ r' ∈ out.val,
        ∃ r ∈ ranges.val, r.begin.val ≤ r'.begin.val ∧ RangeEnd r' ≤ RangeEnd r := by
      intro r' hr'
      rw [hout_eq] at hr'
      simp only [List.mem_append, List.mem_cons, List.not_mem_nil, or_false] at hr'
      rcases hr' with (h1 | rfl | rfl) | h2
      · exact ⟨r', List.mem_of_mem_take h1, le_refl _, le_refl _⟩
      · exact ⟨rts, hmem, by omega, by unfold RangeValid at hv_gap; unfold RangeEnd at hv_gap hgap_e_lt hle ⊢; omega⟩
      · exact ⟨rts, hmem, by unfold RangeValid at hv_gap; unfold RangeEnd at hv_gap hrb; omega, by omega⟩
      · exact ⟨r', List.mem_of_mem_drop h2, le_refl _, le_refl _⟩
    have hgap_b_g1 : gap.begin.val = RangeEnd g₁ := hgap_b_eq
    have hgap_e_g2 : RangeEnd gap = g₂.begin.val := hgap_e_eq
    have hgap_lt_end : gap.begin.val < RangeEnd gap := by
      unfold RangeValid at hv_gap; unfold RangeEnd; omega
    have hwas : isGapBridged ranges.val g₁ g₂ = true := by
      rw [isGapBridged_eq_true_iff]
      refine ⟨rts, hmem, ?_, ?_⟩
      · unfold RangesOverlap
        have h1 : g₁.begin.val < RangeEnd g₁ := by unfold RangeValid at hvg₁; unfold RangeEnd; omega
        exact ⟨hv_rts.1, hvg₁.1, by omega, by omega⟩
      · unfold RangesOverlap
        have h1 : g₂.begin.val < RangeEnd g₂ := by unfold RangeValid at hvg₂; unfold RangeEnd; omega
        exact ⟨hv_rts.1, hvg₂.1, by omega, by omega⟩
    have hnot : isGapBridged out.val g₁ g₂ = false := by
      rw [isGapBridged_eq_false_iff]
      intro r' hr' ⟨hov1, hov2⟩
      rw [hout_eq] at hr'
      simp only [List.mem_append, List.mem_cons, List.not_mem_nil, or_false] at hr'
      rcases hr' with (h1 | rfl | rfl) | h2
      · obtain ⟨k, hk, hk_eq⟩ := List.mem_iff_getElem.mp h1
        have hlt_k : k < idx.val := by simp at hk; omega
        have hr'_eq : ranges.val[k]'(by omega) = r' := by
          rw [List.getElem_take] at hk_eq; exact hk_eq
        have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega : k < ranges.val.length) hidx_lt hlt_k
        rw [hr'_eq, hidx_eq] at hsep
        unfold RangesOverlap at hov2
        omega
      · unfold RangesOverlap at hov2
        omega
      · unfold RangesOverlap at hov1
        omega
      · obtain ⟨k, hk, hk_eq⟩ := List.mem_iff_getElem.mp h2
        have hk_lt : idx.val + 1 + k < ranges.val.length := by simp at hk; omega
        have hr'_eq : ranges.val[idx.val + 1 + k]'hk_lt = r' := by
          rw [List.getElem_drop] at hk_eq; exact hk_eq
        have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc hidx_lt hk_lt (by omega)
        rw [hr'_eq, hidx_eq] at hsep
        unfold RangesOverlap at hov1
        omega
    have hbg_lt : countBridgedGaps out.val goal < countBridgedGaps ranges.val goal :=
      countBridgedGaps_lt goal (fun k hk => isGapBridged_of_subrange hsub _ _) hj hwas hnot
    refine ⟨out, ?_, by unfold stepBudget; omega⟩
    dsimp only
    rw [horig_end, bind_ok, hgap_end, bind_ok, hleft_len, bind_ok, hright_len, bind_ok]
    change (do
      let (_, index_mut_back) ←
        alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice Range) ranges idx
      let ranges1 := index_mut_back left_r
      let i2 ← idx + 1#usize
      vec_insert_at ranges1 i2 right_r) = ok out
    rw [hmut, bind_ok]
    simp only [hidx1, bind_ok]
    exact hout

private theorem apply_merge_vec_budget_spec
    {ranges : Slice Range} {goal : List Range}
    {first second : Range} {m : Nat}
    (hrs_sc : SortedCoalesced ranges.val)
    (hgoal_sc : SortedCoalesced goal)
    (hm : m + 1 < ranges.val.length)
    (hm_f : ranges.val[m]'(by omega) = first)
    (hm_s : ranges.val[m + 1]'hm = second)
    (hgap_lt : RangeEnd first < second.begin.val)
    (hcov_gap : ∃ g ∈ goal, g.begin.val ≤ RangeEnd first ∧ second.begin.val ≤ RangeEnd g)
    (hends_in : InRangeList goal (RangeEnd first - 1) ∧ InRangeList goal second.begin.val) :
    ∃ merged, apply_merge_vec ranges first second = ok merged ∧
      SortedCoalesced merged.val ∧
      merged.val.length + 1 = ranges.val.length ∧
      stepBudget merged.val goal ≤ stepBudget ranges.val goal := by
  unfold apply_merge_vec
  obtain ⟨out0, hout0, hout0_val⟩ := clone_slice_spec ranges
  rw [hout0, bind_ok]
  dsimp only
  have hderef : (alloc.vec.Vec.deref out0).val = ranges.val := by rw [vec_deref_val, hout0_val]
  obtain ⟨o, ho, ho_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out0) first
  rw [ho, bind_ok]
  cases o with
  | none =>
    rw [hderef] at ho_spec
    exact False.elim (ho_spec (hm_f ▸ List.getElem_mem (by omega)))
  | some idx =>
    rcases ho_spec with ⟨hidx_lt', hidx_eq'⟩
    have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
    have hidx_eq : ranges.val[idx.val]'hidx_lt = first := by simpa [hderef] using hidx_eq'
    have hidx_m : idx.val = m := sortedCoalesced_getElem_inj hrs_sc hidx_lt (by omega) (hidx_eq.trans hm_f.symm)
    have hmax := slice_length_le_max ranges
    obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    have hidx1_nat : idx1.val = m + 1 := by simp at hidx1_val; omega
    have hidx1_lt_out0 : idx1.val < out0.val.length := by rw [hout0_val]; omega
    have hidx1_lt_u : idx1 < alloc.vec.Vec.len out0 := by
      have := vec_len_val out0; scalar_tac
    have hget1 := vec_index_ok out0 idx1 hidx1_lt_out0
    have hget1_val : out0.val[idx1.val]'hidx1_lt_out0 = second := by
      simpa [hout0_val, hidx1_nat] using hm_s
    have hv_f := sortedCoalesced_allRangesValid hrs_sc first (hm_f ▸ List.getElem_mem (by omega))
    have hv_s := sortedCoalesced_allRangesValid hrs_sc second (hm_s ▸ List.getElem_mem hm)
    obtain ⟨second_end, hsecond_end, hsecond_end_val⟩ := u64_add_ok second.begin second.length hv_s.2
    obtain ⟨_, out1, hout1, _, hout1_val⟩ := vec_remove_at_spec out0 idx1 hidx1_lt_out0
    obtain ⟨mlen, hmlen, hmlen_val⟩ := u64_sub_ok second_end first.begin (by
      unfold RangeValid at hv_f hv_s; unfold RangeEnd at hv_f hv_s hgap_lt; omega)
    have hidx_lt_out1 : idx.val < out1.val.length := by rw [hout1_val, hout0_val]; simp; omega
    have hmut := vec_index_mut_ok out1 idx hidx_lt_out1
    let merged_r : Range := { first with length := mlen }
    set out2 := out1.set idx merged_r
    have hout2_val : out2.val = out1.val.set idx.val merged_r := vec_set_val out1 idx merged_r
    have htake_len : (ranges.val.take m).length = m := List.length_take_of_le (by omega)
    have hout2_eq : out2.val =
        ranges.val.take m ++ [merged_r] ++ ranges.val.drop (m + 2) := by
      have hout1_eq : out1.val = ranges.val.take m ++ [first] ++ ranges.val.drop (m + 2) := by
        rw [hout1_val, hout0_val, hidx1_nat]
        rw [List.take_succ_eq_append_getElem (by omega), hm_f]
      rw [hout2_val, hout1_eq, hidx_m]
      apply List.ext_getElem
      · simp [htake_len]
      · intro k hk1 hk2
        by_cases c1 : k < m
        · rw [List.getElem_set_ne (by omega)]
          simp only [List.append_assoc]
          rw [List.getElem_append_left (by omega), List.getElem_append_left (by omega)]
        · by_cases c2 : k = m
          · subst c2
            rw [List.getElem_set_self]
            simp only [List.append_assoc]
            rw [List.getElem_append_right (by omega)]; simp [htake_len]
          · rw [List.getElem_set_ne (by omega)]
            simp only [List.append_assoc, List.getElem_append_right (show (ranges.val.take m).length ≤ k by omega)]
            have hsub1 : k - (ranges.val.take m).length = (k - m - 1) + 1 := by omega
            simp only [hsub1, List.singleton_append, List.getElem_cons_succ]
    have hv_m : RangeValid merged_r := by
      unfold RangeValid at hv_f hv_s ⊢; unfold RangeEnd at hv_f hv_s hgap_lt ⊢; dsimp [merged_r]; omega
    have hmb : merged_r.begin.val = first.begin.val := rfl
    have hme : RangeEnd merged_r = RangeEnd second := by
      unfold RangeEnd at hgap_lt ⊢; dsimp [merged_r]
      unfold RangeValid RangeEnd at hv_f hv_s; omega
    have hout2_len : out2.val.length + 1 = ranges.val.length := by rw [hout2_eq]; simp; omega
    have hget_out2 : ∀ k (hk : k < out2.val.length),
        (k < m → out2.val[k]'hk = ranges.val[k]'(by omega)) ∧
        (k = m → out2.val[k]'hk = merged_r) ∧
        (m + 1 ≤ k → out2.val[k]'hk = ranges.val[k + 1]'(by omega)) := by
      intro k hk
      refine ⟨?_, ?_, ?_⟩
      · intro hlt
        simp only [hout2_eq, List.append_assoc]
        rw [List.getElem_append_left (by omega), List.getElem_take]
      · intro heq; subst heq
        simp only [hout2_eq, List.append_assoc]
        rw [List.getElem_append_right (by omega)]; simp [htake_len]
      · intro hge
        simp only [hout2_eq, List.append_assoc]
        rw [List.getElem_append_right (by omega)]
        have : k - (ranges.val.take m).length = (k - m - 1) + 1 := by omega
        simp only [this, List.singleton_append, List.getElem_cons_succ, List.getElem_drop]
        congr 1; omega
    have hout2_sc : SortedCoalesced out2.val := by
      apply sortedCoalesced_of_getElem
      · intro x hx
        obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hx
        rcases hget_out2 k hk with ⟨h1, h2, h3⟩
        by_cases c1 : k < m
        · rw [h1 c1]; exact sortedCoalesced_allRangesValid hrs_sc _ (List.getElem_mem _)
        · by_cases c2 : k = m
          · rw [h2 c2]; exact hv_m
          · rw [h3 (by omega)]; exact sortedCoalesced_allRangesValid hrs_sc _ (List.getElem_mem _)
      · intro i hi
        rcases hget_out2 i (by omega) with ⟨h1, h2, h3⟩
        rcases hget_out2 (i + 1) hi with ⟨g1, g2, g3⟩
        by_cases c1 : i + 1 < m
        · rw [h1 (by omega), g1 c1]
          exact sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega) (by omega) (by omega)
        · by_cases c2 : i + 1 = m
          · rw [h1 (by omega), g2 c2]
            have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega : i < ranges.val.length)
              (by omega : m < ranges.val.length) (by omega)
            rw [hm_f] at hsep; omega
          · by_cases c3 : i = m
            · rw [h2 c3, g3 (by omega)]
              have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc hm
                (by omega : i + 1 + 1 < ranges.val.length) (by omega)
              rw [hm_s] at hsep; omega
            · rw [h3 (by omega), g3 (by omega)]
              exact sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega) (by omega) (by omega)
    -- Protruding ends do not increase
    have hpe_le : countProtrudingEnds out2.val goal ≤ countProtrudingEnds ranges.val goal := by
      have hsplit_r : ranges.val =
          ranges.val.take m ++ [first, second] ++ ranges.val.drop (m + 2) := by
        simpa [hm_f, hm_s] using list_split_at_adj ranges.val hm
      have hm_pe := endpointProtrudes_merge (goal := goal) hmb hme
      conv_lhs => rw [hout2_eq]
      conv_rhs => rw [hsplit_r]
      rw [countProtrudingEnds_append, countProtrudingEnds_append,
        countProtrudingEnds_append, countProtrudingEnds_append]
      simp only [countProtrudingEnds]
      omega
    -- Bridged gaps do not increase (because first's end and second's begin lie in goal)
    obtain ⟨g_cov, hg_cov, hcov1, hcov2⟩ := hcov_gap
    obtain ⟨c, hc, rfl⟩ := List.mem_iff_getElem.mp hg_cov
    have hgc_lt_f : (goal[c]'hc).begin.val < RangeEnd first := by
      have hf_pos : 0 < RangeEnd first := by unfold RangeValid at hv_f; unfold RangeEnd; omega
      rcases hends_in.1 with ⟨g', hg', haddr'⟩
      obtain ⟨c', hc', rfl⟩ := List.mem_iff_getElem.mp hg'
      rcases Nat.lt_trichotomy c' c with hlt | rfl | hgt
      · have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hc' hc hlt
        unfold InRange at haddr'; omega
      · unfold InRange at haddr'; omega
      · have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hc hc' hgt
        have hvc := sortedCoalesced_allRangesValid hgoal_sc _ (List.getElem_mem hc)
        unfold RangeValid at hvc; unfold InRange at haddr'; omega
    have hs_lt_gc : second.begin.val < RangeEnd (goal[c]'hc) := by
      rcases hends_in.2 with ⟨g', hg', haddr'⟩
      obtain ⟨c', hc', rfl⟩ := List.mem_iff_getElem.mp hg'
      rcases Nat.lt_trichotomy c' c with hlt | rfl | hgt
      · have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hc' hc hlt
        unfold InRange at haddr'; omega
      · unfold InRange at haddr'; omega
      · have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hc hc' hgt
        unfold InRange at haddr'; omega
    have hbg_le : countBridgedGaps out2.val goal ≤ countBridgedGaps ranges.val goal := by
      apply countBridgedGaps_mono goal
      intro j hj hbr
      rw [isGapBridged_eq_true_iff] at hbr ⊢
      obtain ⟨r', hr', hov1, hov2⟩ := hbr
      rw [hout2_eq] at hr'
      simp only [List.mem_append, List.mem_singleton] at hr'
      rcases hr' with (h1 | rfl) | h2
      · exact ⟨r', List.mem_of_mem_take h1, hov1, hov2⟩
      · -- merged_r bridges (goal[j], goal[j+1]); split on j + 1 ≤ c vs c ≤ j
        have hgj_val := sortedCoalesced_allRangesValid hgoal_sc _ (List.getElem_mem (by omega : j < goal.length))
        have hgj1_val := sortedCoalesced_allRangesValid hgoal_sc _ (List.getElem_mem hj)
        have hsep_j := sortedCoalesced_end_lt_begin_of_lt hgoal_sc (by omega : j < goal.length) hj (by omega)
        by_cases hjc : j + 1 ≤ c
        · have hj1_le_c : (goal[j + 1]'hj).begin.val ≤ (goal[c]'hc).begin.val := by
            rcases Nat.eq_or_lt_of_le hjc with rfl | hlt
            · exact le_refl _
            · have := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hj hc hlt
              unfold RangeValid RangeEnd at hgj1_val this; omega
          refine ⟨first, hm_f ▸ List.getElem_mem (by omega), ?_, ?_⟩
          · unfold RangesOverlap at hov1 ⊢; unfold RangeValid RangeEnd at hv_f hgj_val hsep_j
            exact ⟨hv_f.1, hgj_val.1, by omega, by omega⟩
          · unfold RangesOverlap at hov1 hov2 ⊢; unfold RangeValid RangeEnd at hv_f hgj_val hgj1_val hsep_j
            exact ⟨hv_f.1, hgj1_val.1, by omega, by omega⟩
        · have hcj : c ≤ j := by omega
          have hc_le_j : RangeEnd (goal[c]'hc) ≤ RangeEnd (goal[j]'(by omega)) := by
            rcases Nat.eq_or_lt_of_le hcj with rfl | hlt
            · exact le_refl _
            · have := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hc (by omega : j < goal.length) hlt
              have hgj_pos : (goal[j]'(by omega)).begin.val < RangeEnd (goal[j]'(by omega)) := by
                unfold RangeValid at hgj_val; unfold RangeEnd; omega
              omega
          refine ⟨second, hm_s ▸ List.getElem_mem hm, ?_, ?_⟩
          · unfold RangesOverlap at hov2 ⊢
            have hgj_pos : (goal[j]'(by omega)).begin.val < RangeEnd (goal[j]'(by omega)) := by
              unfold RangeValid at hgj_val; unfold RangeEnd; omega
            exact ⟨hv_s.1, hgj_val.1, by omega, by omega⟩
          · unfold RangesOverlap at hov2 ⊢
            have hgj1_pos : (goal[j + 1]'hj).begin.val < RangeEnd (goal[j + 1]'hj) := by
              unfold RangeValid at hgj1_val; unfold RangeEnd; omega
            exact ⟨hv_s.1, hgj1_val.1, by omega, by omega⟩
      · exact ⟨r', List.mem_of_mem_drop h2, hov1, hov2⟩
    refine ⟨out2, ?_, hout2_sc, hout2_len, by unfold stepBudget; omega⟩
    dsimp only
    rw [hidx1, bind_ok]
    simp only [hidx1_lt_u, ↓reduceIte, hget1, bind_ok, hget1_val, hsecond_end, hout1, hmlen]
    change (do
      let (_, index_mut_back) ←
        alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice Range) out1 idx
      ok (index_mut_back merged_r)) = ok out2
    rw [hmut, bind_ok]
    rfl

-- ============================================================================
-- 5. Single-Step Budget Decrease
-- ============================================================================

private theorem plan_next_step_budget_lt
    (req : List Range) (ranges goal : Slice Range) (K : Usize)
    (hcompat : GoalCompatible req ranges.val goal.val K.val)
    (hcap : K.val + 1 ≤ Usize.max)
    (hne : ranges.val ≠ goal.val) :
    ∃ act, plan_next_step ranges goal K = .ok (some act) ∧
      act ≠ StepAction.Done ∧
      ∃ ranges', apply_step ranges act = .ok ranges' ∧
        GoalCompatible req ranges'.val goal.val K.val ∧
        stepBudget ranges'.val goal.val < stepBudget ranges.val goal.val := by
  obtain ⟨act, hplan, _, hne_spec⟩ := plan_next_step_progress req ranges goal K hcompat hcap
  obtain ⟨hnot_done, ranges', happly, hcompat', _⟩ := hne_spec hne
  refine ⟨act, hplan, hnot_done, ranges', happly, hcompat', ?_⟩
  rcases hcompat with ⟨_, hrs_sc, hgoal_sc, _, hrlen, _, _, _, _, _⟩
  have hrs_val := sortedCoalesced_allRangesValid hrs_sc
  have hgoal_val := sortedCoalesced_allRangesValid hgoal_sc
  -- Unfold `plan_next_step` to identify which action was chosen
  have hplan_u := hplan
  unfold plan_next_step at hplan_u
  obtain ⟨beq, hbeq, hbeq_iff⟩ := slices_eq_spec ranges goal
  rw [hbeq, bind_ok] at hplan_u
  cases beq with
  | true =>
    exact False.elim (hne (hbeq_iff.mp rfl))
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte] at hplan_u
    obtain ⟨odel, hodel, hodel_spec⟩ := find_range_to_delete_full_spec ranges goal hrs_val hgoal_val
    rw [hodel, bind_ok] at hplan_u
    cases odel with
    | some r =>
      -- Case 1: Delete r
      rcases hodel_spec with ⟨hr_mem, hr_no_ov⟩
      have hact_eq : act = StepAction.Delete r := by
        have h1 := Result.ok_injective hplan_u
        injection h1 with h2; exact h2.symm
      subst hact_eq
      have happly_u := happly
      unfold apply_step at happly_u; dsimp only at happly_u
      obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
      rw [hout, bind_ok] at happly_u
      have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
      obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) r
      rw [hoidx, bind_ok] at happly_u
      cases oidx with
      | none => rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec hr_mem)
      | some idx =>
        rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
        have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
        have hidx_eq : ranges.val[idx.val]'hidx_lt = r := by simpa [hderef] using hidx_eq'
        obtain ⟨_, out1, hout1, _, hout1_val⟩ := vec_remove_at_spec out idx (by rw [hout_val]; exact hidx_lt)
        dsimp only at happly_u; rw [hout1, bind_ok] at happly_u
        have hres_eq := Result.ok_injective happly_u
        have hr'_val : ranges'.val = ranges.val.take idx.val ++ ranges.val.drop (idx.val + 1) := by
          rw [← hres_eq, hout1_val, hout_val]
        have hsplit : ranges.val = ranges.val.take idx.val ++ [r] ++ ranges.val.drop (idx.val + 1) := by
          simpa [hidx_eq] using list_split_at_idx ranges.val hidx_lt
        have hpe_r : endpointProtrudes goal.val r = 2 :=
          endpointProtrudes_disjoint (hrs_val r hr_mem) hr_no_ov
        have hpe_lt : countProtrudingEnds ranges'.val goal.val < countProtrudingEnds ranges.val goal.val := by
          conv_rhs => rw [hsplit]
          rw [hr'_val, countProtrudingEnds_append, countProtrudingEnds_append, countProtrudingEnds_append]
          simp only [countProtrudingEnds, hpe_r]; omega
        have hsub : ∀ r' ∈ ranges'.val,
            ∃ x ∈ ranges.val, x.begin.val ≤ r'.begin.val ∧ RangeEnd r' ≤ RangeEnd x := by
          intro r' hr'
          rw [hr'_val, List.mem_append] at hr'
          rcases hr' with h1 | h2
          · exact ⟨r', List.mem_of_mem_take h1, le_refl _, le_refl _⟩
          · exact ⟨r', List.mem_of_mem_drop h2, le_refl _, le_refl _⟩
        have hbg_le : countBridgedGaps ranges'.val goal.val ≤ countBridgedGaps ranges.val goal.val :=
          countBridgedGaps_mono goal.val (fun j hj => isGapBridged_of_subrange hsub _ _)
        unfold stepBudget; omega
    | none =>
      dsimp only at hplan_u
      obtain ⟨osh, hosh, hosh_spec⟩ := find_range_to_shorten_extra_spec ranges goal hrs_val hgoal_val
      rw [hosh, bind_ok] at hplan_u
      cases osh with
      | some p =>
        -- Case 2: Shorten old_r new_r
        rcases p with ⟨old_r, new_r⟩
        rcases hosh_spec with ⟨hr_mem, hsub_b, hsub_e, htight⟩
        have hact_eq : act = StepAction.Shorten old_r new_r := by
          have h1 := Result.ok_injective hplan_u
          injection h1 with h2; exact h2.symm
        subst hact_eq
        have happly_u := happly
        unfold apply_step at happly_u; dsimp only at happly_u
        obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
        rw [hout, bind_ok] at happly_u
        have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
        obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) old_r
        rw [hoidx, bind_ok] at happly_u
        cases oidx with
        | none => rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec hr_mem)
        | some idx =>
          rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
          have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
          have hidx_eq : ranges.val[idx.val]'hidx_lt = old_r := by simpa [hderef] using hidx_eq'
          have hmut := vec_index_mut_ok out idx (by rw [hout_val]; exact hidx_lt)
          dsimp only at happly_u; rw [hmut, bind_ok] at happly_u
          have hres_eq := Result.ok_injective happly_u
          have hr'_val : ranges'.val =
              ranges.val.take idx.val ++ [new_r] ++ ranges.val.drop (idx.val + 1) := by
            rw [← hres_eq, vec_set_val, hout_val, list_set_as_append ranges.val hidx_lt new_r]
          have hsplit : ranges.val =
              ranges.val.take idx.val ++ [old_r] ++ ranges.val.drop (idx.val + 1) := by
            simpa [hidx_eq] using list_split_at_idx ranges.val hidx_lt
          have hpe_drop : endpointProtrudes goal.val new_r + 1 = endpointProtrudes goal.val old_r := by
            rcases htight with ⟨he, hout_b, hin_b⟩ | ⟨hb, hout_e, hin_e⟩
            · exact endpointProtrudes_shorten_left he hout_b hin_b
            · exact endpointProtrudes_shorten_right hb hout_e hin_e
          have hpe_lt : countProtrudingEnds ranges'.val goal.val < countProtrudingEnds ranges.val goal.val := by
            conv_rhs => rw [hsplit]
            rw [hr'_val, countProtrudingEnds_append, countProtrudingEnds_append,
              countProtrudingEnds_append, countProtrudingEnds_append]
            simp only [countProtrudingEnds]; omega
          have hsub : ∀ r' ∈ ranges'.val,
              ∃ x ∈ ranges.val, x.begin.val ≤ r'.begin.val ∧ RangeEnd r' ≤ RangeEnd x := by
            intro r' hr'
            rw [hr'_val] at hr'
            simp only [List.mem_append, List.mem_singleton] at hr'
            rcases hr' with (h1 | rfl) | h2
            · exact ⟨r', List.mem_of_mem_take h1, le_refl _, le_refl _⟩
            · exact ⟨old_r, hr_mem, hsub_b, hsub_e⟩
            · exact ⟨r', List.mem_of_mem_drop h2, le_refl _, le_refl _⟩
          have hbg_le : countBridgedGaps ranges'.val goal.val ≤ countBridgedGaps ranges.val goal.val :=
            countBridgedGaps_mono goal.val (fun j hj => isGapBridged_of_subrange hsub _ _)
          unfold stepBudget; omega
      | none =>
        dsimp only at hplan_u
        obtain ⟨osp, hosp, hosp_spec⟩ := find_best_split_endpoints_spec ranges goal hrs_val hgoal_sc
        rw [hosp, bind_ok] at hplan_u
        cases osp with
        | none =>
          have h := Result.ok_injective hplan_u
          cases h
        | some p =>
          rcases p with ⟨rts, gap⟩
          rcases hosp_spec with ⟨hrts_mem, hv_gap, hgap_b_gt, hgap_e_lt, _, j, hj, hgap_b_eq, hgap_e_eq⟩
          dsimp only at hplan_u
          by_cases hlt_K : Slice.len ranges < K
          · -- Case 3: Split rts gap
            simp only [hlt_K, ↓reduceIte] at hplan_u
            have hact_eq : act = StepAction.Split rts gap := by
              have h1 := Result.ok_injective hplan_u
              injection h1 with h2; exact h2.symm
            subst hact_eq
            have happly_u := happly
            unfold apply_step at happly_u; dsimp only at happly_u
            obtain ⟨out0, hout0, hout0_val⟩ := clone_slice_spec ranges
            rw [hout0, bind_ok] at happly_u
            obtain ⟨out1, hout1, hlt_budget⟩ :=
              apply_split_vec_budget_spec (ranges := out0) (goal := goal.val)
                (by rw [hout0_val]; exact hrs_sc) hgoal_sc (by rw [hout0_val]; omega)
                (by rw [hout0_val]; exact hrts_mem) hv_gap hgap_b_gt hgap_e_lt hj hgap_b_eq hgap_e_eq
            rw [hout1] at happly_u
            have hres_eq := Result.ok_injective happly_u
            rw [← hres_eq]; rw [hout0_val] at hlt_budget; exact hlt_budget
          · -- Case 4: MergeThenSplit
            simp only [hlt_K, ↓reduceIte] at hplan_u
            obtain ⟨om, hom, hom_spec⟩ := find_best_merge_adj_spec ranges goal hrs_sc hgoal_val
            rw [hom, bind_ok] at hplan_u
            cases om with
            | none =>
              change ok none = ok (some act) at hplan_u
              have h := Result.ok_injective hplan_u
              cases h
            | some mp =>
              rcases mp with ⟨first, second⟩
              rcases hom_spec with ⟨⟨m, hm, hm_f, hm_s⟩, hgap_lt, hcov_gap⟩
              have hf_ends := hosh_spec first (hm_f ▸ List.getElem_mem (by omega))
                (hodel_spec first (hm_f ▸ List.getElem_mem (by omega)))
              have hs_ends := hosh_spec second (hm_s ▸ List.getElem_mem hm)
                (hodel_spec second (hm_s ▸ List.getElem_mem hm))
              obtain ⟨merged, hmerged, hmerged_sc, hmerged_len, hmerged_budget⟩ :=
                apply_merge_vec_budget_spec hrs_sc hgoal_sc hm hm_f hm_s hgap_lt hcov_gap
                  ⟨hf_ends.2, hs_ends.1⟩
              change (do
                let merged ← apply_merge_vec ranges first second
                let o4 ← find_best_split merged.deref goal
                match o4 with
                | none => ok none
                | some p2 =>
                  let (updated_split, updated_gap) := p2
                  ok (some (StepAction.MergeThenSplit first second updated_split updated_gap))) =
                ok (some act) at hplan_u
              rw [hmerged, bind_ok] at hplan_u
              have hderef_m : (alloc.vec.Vec.deref merged).val = merged.val := vec_deref_val merged
              obtain ⟨osp2, hosp2, hosp2_spec⟩ :=
                find_best_split_endpoints_spec (alloc.vec.Vec.deref merged) goal
                  (by rw [hderef_m]; exact sortedCoalesced_allRangesValid hmerged_sc) hgoal_sc
              rw [hosp2, bind_ok] at hplan_u
              cases osp2 with
              | none =>
                have h := Result.ok_injective hplan_u
                cases h
              | some sp2 =>
                rcases sp2 with ⟨u_split, u_gap⟩
                rcases hosp2_spec with ⟨hu_mem', hu_vgap, hu_b_gt, hu_e_lt, _, j2, hj2, hu_b_eq, hu_e_eq⟩
                have hu_mem : u_split ∈ merged.val := by rw [hderef_m] at hu_mem'; exact hu_mem'
                have hact_eq : act = StepAction.MergeThenSplit first second u_split u_gap := by
                  have h1 := Result.ok_injective hplan_u
                  injection h1 with h2; exact h2.symm
                subst hact_eq
                have happly_u := happly
                unfold apply_step at happly_u; dsimp only at happly_u
                rw [hmerged, bind_ok] at happly_u
                obtain ⟨out2, hout2, hlt_budget⟩ :=
                  apply_split_vec_budget_spec (ranges := merged) (goal := goal.val)
                    hmerged_sc hgoal_sc (by omega) hu_mem hu_vgap hu_b_gt hu_e_lt hj2 hu_b_eq hu_e_eq
                rw [hout2] at happly_u
                have hres_eq := Result.ok_injective happly_u
                rw [← hres_eq]
                omega

-- ============================================================================
-- 6. Theorem 12: `step_terminates_in_linear_steps`
-- ============================================================================

private theorem reaches_goal_in_stepBudget
    (req : List Range) (goal : Slice Range) (K : Usize)
    (hcap : K.val + 1 ≤ Usize.max) :
    ∀ (fuel : Nat) (rs : List Range),
      GoalCompatible req rs goal.val K.val →
      stepBudget rs goal.val ≤ fuel →
      ∃ n, n ≤ stepBudget rs goal.val ∧ ReachesGoalIn goal.val K n rs := by
  intro fuel
  induction fuel with
  | zero =>
    intro rs hcompat hbud
    by_cases heq : rs = goal.val
    · exact ⟨0, Nat.zero_le _, ReachesGoalIn.done rs heq⟩
    · exfalso
      have hrlen : rs.length ≤ Usize.max := by
        have := hcompat.2.2.2.2.1; omega
      let s0 : Slice Range := Slice.from rs hrlen
      have hs0_val : s0.val = rs := Slice.from_val rs hrlen
      obtain ⟨_, _, _, ranges', _, _, hlt⟩ :=
        plan_next_step_budget_lt req s0 goal K (by rw [hs0_val]; exact hcompat) hcap
          (by rw [hs0_val]; exact heq)
      rw [hs0_val] at hlt
      omega
  | succ fuel ih =>
    intro rs hcompat hbud
    by_cases heq : rs = goal.val
    · exact ⟨0, Nat.zero_le _, ReachesGoalIn.done rs heq⟩
    · have hrlen : rs.length ≤ Usize.max := by
        have := hcompat.2.2.2.2.1; omega
      let s0 : Slice Range := Slice.from rs hrlen
      have hs0_val : s0.val = rs := Slice.from_val rs hrlen
      obtain ⟨act, hplan0, hnot_done, ranges', happly0, hcompat', hlt⟩ :=
        plan_next_step_budget_lt req s0 goal K (by rw [hs0_val]; exact hcompat) hcap
          (by rw [hs0_val]; exact heq)
      rw [hs0_val] at hlt
      obtain ⟨n', hn'_le, hreach'⟩ := ih ranges'.val hcompat' (by omega)
      refine ⟨n' + 1, by omega, ReachesGoalIn.step n' rs ranges'.val act heq ?_ hnot_done ?_ hreach'⟩
      · intro s hs gs hgs
        have hs_eq : s = s0 := (Slice.eq_iff s s0).mpr (by rw [hs, hs0_val])
        have hgs_eq : gs = goal := (Slice.eq_iff gs goal).mpr hgs
        rw [hs_eq, hgs_eq]
        exact hplan0
      · intro s hs
        have hs_eq : s = s0 := (Slice.eq_iff s s0).mpr (by rw [hs, hs0_val])
        rw [hs_eq]
        exact ⟨ranges', happly0, rfl⟩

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
  obtain ⟨goal, hgoal, hgoal_sc, hgoal_len, hgoal_cov, hgoal_ends, hgoal_tight, hgoal_opt⟩ :=
    build_goal_ranges_optimal coalesced_required K hreq hK hrcap
  have hcompat : GoalCompatible coalesced_required.val ranges.val goal.val K.val :=
    ⟨hreq, hranges, hgoal_sc, hK, hrlen, hgoal_len, hcov, hgoal_cov, hgoal_ends, hgoal_tight⟩
  let gs : Slice Range := Slice.from goal.val (by omega)
  have hgs_val : gs.val = goal.val := Slice.from_val goal.val (by omega)
  obtain ⟨n, hn_le, hreach⟩ :=
    reaches_goal_in_stepBudget coalesced_required.val gs K hKcap
      (stepBudget ranges.val gs.val) ranges.val (by rw [hgs_val]; exact hcompat) (le_refl _)
  rw [hgs_val] at hn_le hreach
  have hbud_le := stepBudget_le ranges.val goal.val
  exact ⟨goal, hgoal, ⟨n, by omega, hreach⟩, hgoal_opt⟩

end SysmemProtectedRanges.Proof
