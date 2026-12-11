-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Extracted
import Assumptions
import Spec

/-!
# Hardware Operation Safety Proofs (`proof/Proof/HwOps.lean`)

Discharges Theorems 13–18 declared in `spec/Contract.lean`:
13. `emit_op_del_safe`
14. `emit_op_shorten_safe`
15. `emit_op_merge_safe`
16. `emit_op_split_safe`
17. `emit_op_extend_safe`
18. `emit_op_coalesce_safe`
-/

namespace SysmemProtectedRanges.Proof

open Aeneas Aeneas.Std Result
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions
open SysmemProtectedRanges.Spec

-- ============================================================================
-- 1. Scalar, Vec, and List Helpers
-- ============================================================================

private theorem hw_uscalar_max_u64 : UScalar.max .U64 = U64.max := by
  simp [UScalarTy.numBits, U64.max, U64.numBits]

private theorem hw_u64_add_ok (x y : Std.U64) (h : x.val + y.val ≤ U64.max) :
    ∃ z : Std.U64, (x + y : Result Std.U64) = ok z ∧ z.val = x.val + y.val := by
  have h' : x.val + y.val ≤ UScalar.max .U64 := by rwa [hw_uscalar_max_u64]
  have heq := UScalar.add_equiv x y
  split at heq
  · rename_i z hm
    exact ⟨z, Result.match.isOk.mp hm, heq.2.1⟩
  · exfalso; apply heq
    have : 0 < 2 ^ (UScalarTy.U64).numBits := by simp
    simp only [UScalar.inBounds, UScalar.max] at h' ⊢; omega
  · contradiction

private theorem hw_u64_sub_ok (x y : Std.U64) (h : y.val ≤ x.val) :
    ∃ z : Std.U64, (x - y : Result Std.U64) = ok z ∧ z.val = x.val - y.val := by
  have heq := UScalar.sub_equiv x y
  split at heq
  · rename_i z hm
    exact ⟨z, Result.match.isOk.mp hm, by omega⟩
  · omega
  · contradiction

private theorem hw_usize_max_ge_10 : 10 ≤ Usize.max := by
  rcases System.Platform.numBits_eq with h | h <;>
    simp [Usize.max, Usize.numBits, h]

private theorem hw_vec_push_ok {α : Type _} (v : alloc.vec.Vec α) (x : α)
    (h : v.val.length < Usize.max) :
    ∃ v1 : alloc.vec.Vec α, alloc.vec.Vec.push v x = ok v1 ∧ v1.val = v.val ++ [x] := by
  unfold alloc.vec.Vec.push
  have hbool : (decide (List.length v.val + 1 ≤ U32.max) ||
                decide (List.length v.val + 1 ≤ Usize.max)) = true := by
    simp; exact Or.inr h
  simp only [hbool, ↓reduceDIte]
  exact ⟨_, rfl, by simp⟩

private theorem hw_range_ext {a b : Range}
    (hb : a.begin = b.begin) (hl : a.length = b.length) : a = b := by
  cases a; cases b
  simp only at hb hl
  subst hb; subst hl; rfl

private theorem hw_sortedCoalesced_to_disjoint {rs : List Range} (h : SortedCoalesced rs) :
    SortedDisjoint rs := by
  induction rs with
  | nil => trivial
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact h
    | cons r₂ tail =>
      rcases h with ⟨hv₁, hlt, hrest⟩
      exact ⟨hv₁, Nat.le_of_lt hlt, ih hrest⟩

private theorem hw_sortedDisjoint_allValid {rs : List Range} (h : SortedDisjoint rs) :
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

private theorem hw_sortedDisjoint_head_le_all {r₁ : Range} {rest : List Range}
    (h : SortedDisjoint (r₁ :: rest)) :
    ∀ r ∈ rest, RangeEnd r₁ ≤ r.begin.val := by
  induction rest generalizing r₁ with
  | nil => intro r hr; cases hr
  | cons r₂ tail ih =>
    rcases h with ⟨_, hle, hrest⟩
    intro r hr
    simp only [List.mem_cons] at hr
    rcases hr with rfl | hmem
    · exact hle
    · have h2 := ih hrest r hmem
      have hv2 := hw_sortedDisjoint_allValid hrest r₂ (by simp)
      simp only [RangeEnd, RangeValid] at hle h2 hv2 ⊢
      omega

private theorem hw_sortedDisjoint_nodup {rs : List Range} (h : SortedDisjoint rs) :
    rs.Nodup := by
  induction rs with
  | nil => exact List.nodup_nil
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact List.nodup_singleton r₁
    | cons r₂ tail =>
      have hle_all := hw_sortedDisjoint_head_le_all h
      rcases h with ⟨hv₁, _, hrest⟩
      refine List.nodup_cons.mpr ⟨?_, ih hrest⟩
      intro hmem
      have hle := hle_all r₁ hmem
      simp only [RangeEnd, RangeValid] at hle hv₁
      omega

private theorem hw_sortedDisjoint_disjoint_of_ne {rs : List Range} (h : SortedDisjoint rs)
    {r₁ r₂ : Range} (h1 : r₁ ∈ rs) (h2 : r₂ ∈ rs) (hne : r₁ ≠ r₂) :
    ∀ a, InRange r₁ a → ¬ InRange r₂ a := by
  induction rs with
  | nil => cases h1
  | cons x rest ih =>
    simp only [List.mem_cons] at h1 h2
    cases rest with
    | nil =>
      simp only [List.not_mem_nil, or_false] at h1 h2
      subst h1; subst h2; exact absurd rfl hne
    | cons y tail =>
      have hle_all := hw_sortedDisjoint_head_le_all h
      rcases h with ⟨_, _, hrest⟩
      rcases h1 with rfl | h1' <;> rcases h2 with rfl | h2'
      · exact absurd rfl hne
      · have hle := hle_all r₂ h2'
        intro a ha hb
        unfold InRange RangeEnd at ha hb hle
        omega
      · have hle := hle_all r₁ h1'
        intro a ha hb
        unfold InRange RangeEnd at ha hb hle
        omega
      · exact ih hrest h1' h2'

private theorem hw_sortedDisjoint_end_le_begin_of_lt {rs : List Range} (h : SortedDisjoint rs) :
    ∀ {i j : Nat} (hi : i < rs.length) (hj : j < rs.length),
      i < j → RangeEnd (rs[i]'hi) ≤ (rs[j]'hj).begin.val := by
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
        exact hw_sortedDisjoint_head_le_all h _ (List.getElem_mem (by simp at hj; omega))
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

private theorem hw_sortedCoalesced_end_lt_begin_of_lt {rs : List Range} (h : SortedCoalesced rs) :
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
        cases rest with
        | nil => simp at hj
        | cons r₂ tail =>
          rcases h with ⟨_, h12, hrest⟩
          simp only [List.getElem_cons_zero, List.getElem_cons_succ]
          cases j' with
          | zero =>
            simp only [List.getElem_cons_zero]
            exact h12
          | succ j'' =>
            have h2 := hw_sortedDisjoint_head_le_all (hw_sortedCoalesced_to_disjoint hrest)
              ((r₂ :: tail)[j'' + 1]'(by simp only [List.length_cons] at hj ⊢; omega))
              (List.getElem_mem (by simp only [List.length_cons] at hj ⊢; omega))
            have hv2 := hw_sortedDisjoint_allValid (hw_sortedCoalesced_to_disjoint hrest) r₂ (by simp)
            simp only [RangeEnd, RangeValid] at h12 h2 hv2 ⊢
            omega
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

private theorem hw_not_mem_of_sub_ne {rs : List Range} (h : SortedDisjoint rs)
    {r sub : Range} (hr : r ∈ rs) (hsub_v : RangeValid sub)
    (hsub_in : ∀ a, InRange sub a → InRange r a) (hne : sub ≠ r) :
    sub ∉ rs := by
  intro hmem
  have hdisj := hw_sortedDisjoint_disjoint_of_ne h hmem hr hne
  have ha : InRange sub sub.begin.val := by
    simp only [InRange, RangeEnd, RangeValid] at hsub_v ⊢
    omega
  exact hdisj sub.begin.val ha (hsub_in sub.begin.val ha)

private theorem hw_erase_cons_ne {x y : Range} {l : List Range} (hne : y ≠ x) :
    (y :: l).erase x = y :: l.erase x := by
  exact List.erase_cons_tail (by simp [hne])

private theorem hw_erase_cons_self {x : Range} {l : List Range} :
    (x :: l).erase x = l := by
  simp

private theorem hw_mem_erase_iff {x y : Range} {l : List Range} (hnodup : l.Nodup) :
    y ∈ l.erase x ↔ y ∈ l ∧ y ≠ x := by
  rw [hnodup.mem_erase_iff]
  exact and_comm

-- ============================================================================
-- 2. Theorem 13: `emit_op_del_safe`
-- ============================================================================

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
  have hsd := hw_sortedCoalesced_to_disjoint hvalid
  have hnodup := hw_sortedDisjoint_nodup hsd
  have hold_v : RangeValid old_range := hw_sortedDisjoint_allValid hsd old_range hmem
  have hmax := hw_usize_max_ge_10
  unfold emit_op_del_range
  obtain ⟨ops1, hops1, hops1_val⟩ :=
    hw_vec_push_ok (alloc.vec.Vec.new HwOp) (HwOp.DelProtectedRange old_range)
      (by simp [alloc.vec.Vec.new]; omega)
  rw [hops1, bind_ok]
  obtain ⟨ops2, hops2, hops2_val⟩ :=
    hw_vec_push_ok ops1 (HwOp.UnUseRange old_range)
      (by simp [hops1_val, alloc.vec.Vec.new]; omega)
  have hops_list : ops2.val = [HwOp.DelProtectedRange old_range, HwOp.UnUseRange old_range] := by
    simp [hops2_val, hops1_val, alloc.vec.Vec.new]
  refine ⟨ops2, hops2, ?_⟩
  rw [hops_list]
  let st0 : HwState := { hw_ranges := hw_ranges, used := InRangeList hw_ranges }
  let st1 : HwState := { hw_ranges := hw_ranges.erase old_range, used := InRangeList hw_ranges }
  let st2 : HwState :=
    { hw_ranges := hw_ranges.erase old_range
    , used := fun a => InRangeList hw_ranges a ∧ ¬ InRange old_range a }
  have hstep1 : HwOpStep req max_rc is_mod st0 (HwOp.DelProtectedRange old_range) st1 := by
    refine ⟨hmem, Or.inl ⟨hdisj, ?_⟩, rfl, rfl⟩
    intro a ha ⟨r, hr_mem, hr_in⟩
    rw [hw_mem_erase_iff hnodup] at hr_mem
    exact hw_sortedDisjoint_disjoint_of_ne hsd hmem hr_mem.1 hr_mem.2.symm a ha hr_in
  have hstep2 : HwOpStep req max_rc is_mod st1 (HwOp.UnUseRange old_range) st2 := by
    refine ⟨hold_v, ?_, rfl, fun a => Iff.rfl⟩
    intro a ha
    refine ⟨⟨old_range, hmem, ha⟩, ?_⟩
    rintro ⟨r, hr_mem, hr_in⟩
    rw [hw_mem_erase_iff hnodup] at hr_mem
    exact hw_sortedDisjoint_disjoint_of_ne hsd hmem hr_mem.1 hr_mem.2.symm a ha hr_in
  refine ⟨st2, ValidHwTrace.cons st0 st1 st2 _ _ hstep1
    (ValidHwTrace.cons st1 st2 st2 _ _ hstep2 (ValidHwTrace.nil st2)), ?_, ?_⟩
  · intro r
    exact hw_mem_erase_iff hnodup
  · intro a
    constructor
    · rintro ⟨⟨r, hr_mem, hr_in⟩, hnot_old⟩
      have hne : r ≠ old_range := by
        intro heq; subst heq; exact hnot_old hr_in
      exact ⟨r, (hw_mem_erase_iff hnodup).mpr ⟨hr_mem, hne⟩, hr_in⟩
    · rintro ⟨r, hr_mem, hr_in⟩
      rw [hw_mem_erase_iff hnodup] at hr_mem
      exact ⟨⟨r, hr_mem.1, hr_in⟩,
        hw_sortedDisjoint_disjoint_of_ne hsd hr_mem.1 hmem hr_mem.2 a hr_in⟩

-- ============================================================================
-- 3. Theorem 14: `emit_op_shorten_safe`
-- ============================================================================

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
  have hsd := hw_sortedCoalesced_to_disjoint hvalid
  have hnodup := hw_sortedDisjoint_nodup hsd
  have hold_v : RangeValid old_range := hw_sortedDisjoint_allValid hsd old_range hmem
  have hmax := hw_usize_max_ge_10
  unfold emit_op_shorten_range
  obtain ⟨old_end, hold_end, hold_end_val⟩ :=
    hw_u64_add_ok old_range.begin old_range.length hold_v.2
  rw [hold_end, bind_ok]
  obtain ⟨new_end, hnew_end, hnew_end_val⟩ :=
    hw_u64_add_ok new_range.begin new_range.length hnew.2
  rw [hnew_end, bind_ok]
  -- Compute the removed range and its properties uniformly across the two cases.
  have hrem_ex : ∃ (rem_begin rem_len : Std.U64),
      (if old_range.begin = new_range.begin then
        do let i2 ← old_end - new_end; ok (new_end, i2)
       else
        do let i2 ← new_range.begin - old_range.begin; ok (old_range.begin, i2)) =
        ok (rem_begin, rem_len) ∧
      RangeValid { begin := rem_begin, length := rem_len } ∧
      (∀ a, InRange { begin := rem_begin, length := rem_len } a ↔
        InRange old_range a ∧ ¬ InRange new_range a) ∧
      ({ begin := rem_begin, length := rem_len } : Range) ≠ old_range := by
    by_cases hbeq : old_range.begin = new_range.begin
    · simp only [hbeq, ↓reduceIte]
      have hlt_end : new_end.val < old_end.val := by
        have hbv : old_range.begin.val = new_range.begin.val := congrArg UScalar.val hbeq
        omega
      obtain ⟨i2, hi2, hi2_val⟩ := hw_u64_sub_ok old_end new_end (by omega)
      rw [hi2, bind_ok]
      refine ⟨new_end, i2, rfl, ?_, ?_, ?_⟩
      · unfold RangeValid RangeEnd; dsimp only; unfold RangeValid RangeEnd at hold_v; omega
      · intro a
        have hbv : old_range.begin.val = new_range.begin.val := congrArg UScalar.val hbeq
        unfold InRange RangeEnd; dsimp only; omega
      · intro heq
        have hlen_eq : i2.val = old_range.length.val :=
          congrArg (fun r => r.length.val) heq
        have hbv : old_range.begin.val = new_range.begin.val := congrArg UScalar.val hbeq
        unfold RangeValid at hnew
        omega
    · simp only [hbeq, ↓reduceIte]
      have hend_eq : RangeEnd old_range = RangeEnd new_range :=
        hone_end.resolve_left hbeq
      have hlt_beg : old_range.begin.val < new_range.begin.val := by
        unfold RangeEnd at hend_eq; omega
      obtain ⟨i2, hi2, hi2_val⟩ := hw_u64_sub_ok new_range.begin old_range.begin (by omega)
      rw [hi2, bind_ok]
      refine ⟨old_range.begin, i2, rfl, ?_, ?_, ?_⟩
      · unfold RangeValid RangeEnd; dsimp only
        unfold RangeValid RangeEnd at hold_v hnew; omega
      · intro a
        unfold InRange RangeEnd at hend_eq ⊢; dsimp only; omega
      · intro heq
        have hlen_eq : i2.val = old_range.length.val :=
          congrArg (fun r => r.length.val) heq
        unfold RangeEnd at hend_eq; unfold RangeValid at hnew
        omega
  obtain ⟨rem_begin, rem_len, hrem_eq, hrem_v, hrem_iff, hrem_ne_old⟩ := hrem_ex
  rw [hrem_eq, bind_ok]
  set rem : Range := { begin := rem_begin, length := rem_len }
  change ∃ ops,
    (do
      let ops ← alloc.vec.Vec.push (alloc.vec.Vec.new HwOp) (HwOp.AddProtectedRange rem)
      let ops1 ←
        if is_mod then alloc.vec.Vec.push ops (HwOp.ModProtectedRange old_range new_range)
        else do
          let ops2 ← alloc.vec.Vec.push ops (HwOp.AddProtectedRange new_range)
          alloc.vec.Vec.push ops2 (HwOp.DelProtectedRange old_range)
      let ops2 ← alloc.vec.Vec.push ops1 (HwOp.DelProtectedRange rem)
      alloc.vec.Vec.push ops2 (HwOp.UnUseRange rem)) = ok ops ∧ _
  have hnew_in_old : ∀ a, InRange new_range a → InRange old_range a := by
    intro a ha; simp only [InRange, RangeEnd] at ha hsub ⊢; omega
  have hnew_ne_old : new_range ≠ old_range := by
    intro heq; subst heq; omega
  have hnew_ne_rem : new_range ≠ rem := by
    intro heq
    have ha : InRange new_range new_range.begin.val := by
      simp only [InRange, RangeEnd, RangeValid] at hnew ⊢; omega
    have hrem_a : InRange rem new_range.begin.val := heq ▸ ha
    exact ((hrem_iff _).mp hrem_a).2 ha
  have hrem_not_mem : rem ∉ hw_ranges :=
    hw_not_mem_of_sub_ne hsd hmem hrem_v (fun a ha => ((hrem_iff a).mp ha).1) hrem_ne_old
  have hnew_not_mem : new_range ∉ hw_ranges :=
    hw_not_mem_of_sub_ne hsd hmem hnew hnew_in_old hnew_ne_old
  have hrem_disj_new : ∀ a, InRange rem a → ¬ InRange new_range a :=
    fun a ha => ((hrem_iff a).mp ha).2
  -- Push step 1: AddProtectedRange rem
  obtain ⟨ops0, hops0, hops0_val⟩ :=
    hw_vec_push_ok (alloc.vec.Vec.new HwOp) (HwOp.AddProtectedRange rem)
      (by simp [alloc.vec.Vec.new]; omega)
  rw [hops0, bind_ok]
  -- Initial state and step 1
  let st0 : HwState := { hw_ranges := hw_ranges, used := InRangeList hw_ranges }
  let st1 : HwState := { hw_ranges := rem :: hw_ranges, used := InRangeList hw_ranges }
  have hstep1 : HwOpStep req max_rc is_mod st0 (HwOp.AddProtectedRange rem) st1 := by
    refine ⟨hrem_v, hrem_not_mem, ?_, ?_, rfl, rfl⟩
    · cases is_mod <;> simp at hslots <;> simp [st0] <;> omega
    · intro a ha; exact ⟨old_range, hmem, ((hrem_iff a).mp ha).1⟩
  -- Middle state after Mod (if is_mod) or Add + Del (if !is_mod)
  let st2 : HwState :=
    { hw_ranges := new_range :: rem :: hw_ranges.erase old_range
    , used := InRangeList hw_ranges }
  let st3 : HwState :=
    { hw_ranges := new_range :: hw_ranges.erase old_range
    , used := InRangeList hw_ranges }
  let st4 : HwState :=
    { hw_ranges := new_range :: hw_ranges.erase old_range
    , used := fun a => InRangeList hw_ranges a ∧ ¬ InRange rem a }
  -- Tail steps 3 & 4: DelProtectedRange rem, UnUseRange rem
  have hstep3 : HwOpStep req max_rc is_mod st2 (HwOp.DelProtectedRange rem) st3 := by
    have her3 : (new_range :: rem :: hw_ranges.erase old_range).erase rem = st3.hw_ranges := by
      rw [hw_erase_cons_ne hnew_ne_rem, hw_erase_cons_self]
    refine ⟨by simp [st2], Or.inl ⟨?_, ?_⟩, her3.symm, rfl⟩
    · intro a ha
      have ⟨h1, h2⟩ := (hrem_iff a).mp ha
      exact hno_req a h1 h2
    · intro a ha
      rw [show st2.hw_ranges.erase rem = st3.hw_ranges from her3]
      rintro ⟨r, hr_mem, hr_in⟩
      simp only [st3, List.mem_cons] at hr_mem
      rcases hr_mem with rfl | hr_er
      · exact hrem_disj_new a ha hr_in
      · rw [hw_mem_erase_iff hnodup] at hr_er
        exact hw_sortedDisjoint_disjoint_of_ne hsd hmem hr_er.1 hr_er.2.symm a
          ((hrem_iff a).mp ha).1 hr_in
  have hstep4 : HwOpStep req max_rc is_mod st3 (HwOp.UnUseRange rem) st4 := by
    refine ⟨hrem_v, ?_, rfl, fun a => Iff.rfl⟩
    intro a ha
    refine ⟨⟨old_range, hmem, ((hrem_iff a).mp ha).1⟩, ?_⟩
    rintro ⟨r, hr_mem, hr_in⟩
    simp only [st3, List.mem_cons] at hr_mem
    rcases hr_mem with rfl | hr_er
    · exact hrem_disj_new a ha hr_in
    · rw [hw_mem_erase_iff hnodup] at hr_er
      exact hw_sortedDisjoint_disjoint_of_ne hsd hmem hr_er.1 hr_er.2.symm a
        ((hrem_iff a).mp ha).1 hr_in
  have htail_post :
      (∀ r, r ∈ st4.hw_ranges ↔ (r ∈ hw_ranges ∧ r ≠ old_range) ∨ r = new_range) ∧
      (∀ a, st4.used a ↔ InRangeList st4.hw_ranges a) := by
    refine ⟨?_, ?_⟩
    · intro r
      simp only [st4, List.mem_cons, hw_mem_erase_iff hnodup]
      exact or_comm
    · intro a
      constructor
      · rintro ⟨⟨r, hr_mem, hr_in⟩, hnot_rem⟩
        by_cases hro : r = old_range
        · subst hro
          have hnew_a : InRange new_range a := by
            by_contra hnot_new
            exact hnot_rem ((hrem_iff a).mpr ⟨hr_in, hnot_new⟩)
          exact ⟨new_range, by simp [st4], hnew_a⟩
        · exact ⟨r, by simp [st4, hw_mem_erase_iff hnodup, hr_mem, hro], hr_in⟩
      · rintro ⟨r, hr_mem, hr_in⟩
        simp only [st4, List.mem_cons, hw_mem_erase_iff hnodup] at hr_mem
        rcases hr_mem with rfl | ⟨hr_hw, hr_ne⟩
        · refine ⟨⟨old_range, hmem, hnew_in_old a hr_in⟩, ?_⟩
          intro hrem_a; exact hrem_disj_new a hrem_a hr_in
        · refine ⟨⟨r, hr_hw, hr_in⟩, ?_⟩
          intro hrem_a
          exact hw_sortedDisjoint_disjoint_of_ne hsd hr_hw hmem hr_ne a hr_in
            ((hrem_iff a).mp hrem_a).1
  cases is_mod with
  | true =>
    simp only [↓reduceIte]
    obtain ⟨ops1, hops1, hops1_val⟩ :=
      hw_vec_push_ok ops0 (HwOp.ModProtectedRange old_range new_range)
        (by simp [hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops1, bind_ok]
    obtain ⟨ops2, hops2, hops2_val⟩ :=
      hw_vec_push_ok ops1 (HwOp.DelProtectedRange rem)
        (by simp [hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops2, bind_ok]
    obtain ⟨ops3, hops3, hops3_val⟩ :=
      hw_vec_push_ok ops2 (HwOp.UnUseRange rem)
        (by simp [hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    have hops_list : ops3.val =
        [HwOp.AddProtectedRange rem,
         HwOp.ModProtectedRange old_range new_range,
         HwOp.DelProtectedRange rem,
         HwOp.UnUseRange rem] := by
      simp [hops3_val, hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]
    refine ⟨ops3, hops3, st4, ?_, htail_post⟩
    rw [hops_list]
    have hstep2 : HwOpStep req max_rc true st1 (HwOp.ModProtectedRange old_range new_range) st2 := by
      refine ⟨rfl, by simp [st1, hmem], hnew, ?_, hone_end, ?_, Or.inr ?_, ?_, rfl⟩
      · show new_range ∉ (rem :: hw_ranges).erase old_range
        rw [hw_erase_cons_ne hrem_ne_old, List.mem_cons]
        rintro (h | h)
        · exact hnew_ne_rem h
        · rw [hw_mem_erase_iff hnodup] at h; exact hnew_not_mem h.1
      · intro a ha; exact ⟨old_range, hmem, hnew_in_old a ha⟩
      · intro a ha hnot_new
        have hrem_er : rem ∈ (rem :: hw_ranges).erase old_range := by
          rw [hw_erase_cons_ne hrem_ne_old]; simp
        exact ⟨rem, hrem_er, (hrem_iff a).mpr ⟨ha, hnot_new⟩⟩
      · show st2.hw_ranges = new_range :: (rem :: hw_ranges).erase old_range
        rw [hw_erase_cons_ne hrem_ne_old]
    exact ValidHwTrace.cons st0 st1 st4 _ _ hstep1
      (ValidHwTrace.cons st1 st2 st4 _ _ hstep2
        (ValidHwTrace.cons st2 st3 st4 _ _ hstep3
          (ValidHwTrace.cons st3 st4 st4 _ _ hstep4 (ValidHwTrace.nil st4))))
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte]
    obtain ⟨ops1a, hops1a, hops1a_val⟩ :=
      hw_vec_push_ok ops0 (HwOp.AddProtectedRange new_range)
        (by simp [hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops1a, bind_ok]
    obtain ⟨ops1, hops1, hops1_val⟩ :=
      hw_vec_push_ok ops1a (HwOp.DelProtectedRange old_range)
        (by simp [hops1a_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops1, bind_ok]
    obtain ⟨ops2, hops2, hops2_val⟩ :=
      hw_vec_push_ok ops1 (HwOp.DelProtectedRange rem)
        (by simp [hops1_val, hops1a_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops2, bind_ok]
    obtain ⟨ops3, hops3, hops3_val⟩ :=
      hw_vec_push_ok ops2 (HwOp.UnUseRange rem)
        (by simp [hops2_val, hops1_val, hops1a_val, hops0_val, alloc.vec.Vec.new]; omega)
    have hops_list : ops3.val =
        [HwOp.AddProtectedRange rem,
         HwOp.AddProtectedRange new_range,
         HwOp.DelProtectedRange old_range,
         HwOp.DelProtectedRange rem,
         HwOp.UnUseRange rem] := by
      simp [hops3_val, hops2_val, hops1_val, hops1a_val, hops0_val, alloc.vec.Vec.new]
    refine ⟨ops3, hops3, st4, ?_, htail_post⟩
    rw [hops_list]
    let st1b : HwState :=
      { hw_ranges := new_range :: rem :: hw_ranges
      , used := InRangeList hw_ranges }
    have hstep2a : HwOpStep req max_rc false st1 (HwOp.AddProtectedRange new_range) st1b := by
      refine ⟨hnew, ?_, ?_, ?_, rfl, rfl⟩
      · simp [st1, hnew_ne_rem, hnew_not_mem]
      · simp at hslots; simp [st1]; omega
      · intro a ha; exact ⟨old_range, hmem, hnew_in_old a ha⟩
    have hstep2b : HwOpStep req max_rc false st1b (HwOp.DelProtectedRange old_range) st2 := by
      refine ⟨by simp [st1b, hmem], Or.inr ?_, ?_, rfl⟩
      · intro a ha
        have her : (new_range :: rem :: hw_ranges).erase old_range =
            new_range :: rem :: hw_ranges.erase old_range := by
          rw [hw_erase_cons_ne hnew_ne_old, hw_erase_cons_ne hrem_ne_old]
        rw [show st1b.hw_ranges = new_range :: rem :: hw_ranges from rfl, her]
        by_cases hnew_a : InRange new_range a
        · exact ⟨new_range, by simp, hnew_a⟩
        · exact ⟨rem, by simp, (hrem_iff a).mpr ⟨ha, hnew_a⟩⟩
      · show st2.hw_ranges = (new_range :: rem :: hw_ranges).erase old_range
        rw [hw_erase_cons_ne hnew_ne_old, hw_erase_cons_ne hrem_ne_old]
    exact ValidHwTrace.cons st0 st1 st4 _ _ hstep1
      (ValidHwTrace.cons st1 st1b st4 _ _ hstep2a
        (ValidHwTrace.cons st1b st2 st4 _ _ hstep2b
          (ValidHwTrace.cons st2 st3 st4 _ _ hstep3
            (ValidHwTrace.cons st3 st4 st4 _ _ hstep4 (ValidHwTrace.nil st4)))))

-- ============================================================================
-- 4. Theorem 15: `emit_op_merge_safe`
-- ============================================================================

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
  obtain ⟨idx, hidx1, hget1, hget2⟩ := hadj
  have hidx0 : idx < hw_ranges.length := by omega
  have hsd := hw_sortedCoalesced_to_disjoint hvalid
  have hnodup := hw_sortedDisjoint_nodup hsd
  have hfirst_mem : first_range ∈ hw_ranges := hget1 ▸ List.getElem_mem hidx0
  have hsecond_mem : second_range ∈ hw_ranges := hget2 ▸ List.getElem_mem hidx1
  have hfirst_v : RangeValid first_range := hw_sortedDisjoint_allValid hsd first_range hfirst_mem
  have hsecond_v : RangeValid second_range := hw_sortedDisjoint_allValid hsd second_range hsecond_mem
  have hgap_lt : RangeEnd first_range < second_range.begin.val := by
    have hlt := hw_sortedCoalesced_end_lt_begin_of_lt hvalid hidx0 hidx1 (by omega)
    rwa [hget1, hget2] at hlt
  have hmax := hw_usize_max_ge_10
  unfold emit_op_merge_ranges
  obtain ⟨first_end, hfirst_end, hfirst_end_val⟩ :=
    hw_u64_add_ok first_range.begin first_range.length hfirst_v.2
  rw [hfirst_end, bind_ok]
  obtain ⟨second_end, hsecond_end, hsecond_end_val⟩ :=
    hw_u64_add_ok second_range.begin second_range.length hsecond_v.2
  rw [hsecond_end, bind_ok]
  obtain ⟨gap_len, hgap_len, hgap_len_val⟩ :=
    hw_u64_sub_ok second_range.begin first_end (by unfold RangeEnd at hgap_lt; omega)
  rw [hgap_len, bind_ok]
  obtain ⟨merged_len, hmerged_len, hmerged_len_val⟩ :=
    hw_u64_sub_ok second_end first_range.begin
      (by simp only [RangeEnd, RangeValid] at hgap_lt hfirst_v hsecond_v; omega)
  rw [hmerged_len, bind_ok]
  set gap : Range := { begin := first_end, length := gap_len }
  set merged : Range := { first_range with length := merged_len }
  have hgap_v : RangeValid gap := by
    simp only [RangeValid, RangeEnd] at hfirst_v hsecond_v hgap_lt ⊢
    dsimp only [gap]
    omega
  have hmerged_v : RangeValid merged := by
    simp only [RangeValid, RangeEnd] at hfirst_v hsecond_v hgap_lt ⊢
    dsimp only [merged]
    omega
  have hgap_disj_hw : ∀ r ∈ hw_ranges, ∀ a, InRange gap a → ¬ InRange r a := by
    intro r hr a hga hra
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
    by_cases hki : k ≤ idx
    · have hle : RangeEnd (hw_ranges[k]'hk) ≤ RangeEnd first_range := by
        rcases Nat.eq_or_lt_of_le hki with rfl | hlt
        · rw [hget1]
        · have h1 := hw_sortedDisjoint_end_le_begin_of_lt hsd hk hidx0 hlt
          rw [hget1] at h1
          simp only [RangeEnd, RangeValid] at h1 hfirst_v ⊢; omega
      simp only [InRange, RangeEnd] at hga hra hle; dsimp only [gap] at hga; omega
    · have hge : second_range.begin.val ≤ (hw_ranges[k]'hk).begin.val := by
        rcases Nat.eq_or_lt_of_le (show idx + 1 ≤ k by omega) with rfl | hlt
        · rw [hget2]
        · have h1 := hw_sortedDisjoint_end_le_begin_of_lt hsd hidx1 hk hlt
          rw [hget2] at h1
          simp only [RangeEnd, RangeValid] at h1 hsecond_v ⊢; omega
      simp only [InRange, RangeEnd] at hga hra hge; dsimp only [gap] at hga; omega
  have hgap_not_in_hw : ∀ a, InRange gap a → ¬ InRangeList hw_ranges a := by
    intro a hga ⟨r, hr, hra⟩
    exact hgap_disj_hw r hr a hga hra
  have hmerged_iff : ∀ a, InRange merged a ↔
      InRange first_range a ∨ InRange gap a ∨ InRange second_range a := by
    intro a
    simp only [InRange, RangeEnd, RangeValid] at hfirst_v hsecond_v hgap_lt ⊢
    dsimp only [merged, gap]
    omega
  have hfirst_ne_second : first_range ≠ second_range := by
    intro heq
    rw [heq] at hgap_lt
    simp only [RangeEnd, RangeValid] at hgap_lt hsecond_v
    omega
  have hmerged_not_mem : merged ∉ hw_ranges := by
    intro hmem
    have hga : InRange gap gap.begin.val := by
      simp only [InRange, RangeEnd, RangeValid] at hgap_v ⊢; omega
    exact hgap_disj_hw merged hmem gap.begin.val hga
      ((hmerged_iff gap.begin.val).mpr (Or.inr (Or.inl hga)))
  have hmerged_ne_first : merged ≠ first_range := fun h => hmerged_not_mem (h ▸ hfirst_mem)
  have hmerged_ne_second : merged ≠ second_range := fun h => hmerged_not_mem (h ▸ hsecond_mem)
  have hmerged_eq_iff : ∀ r : Range,
      r = merged ↔ (r.begin = first_range.begin ∧ RangeEnd r = RangeEnd second_range) := by
    intro r
    constructor
    · rintro rfl
      refine ⟨rfl, ?_⟩
      simp only [RangeEnd, RangeValid] at hfirst_v hsecond_v hgap_lt ⊢
      dsimp only [merged]
      omega
    · rintro ⟨hb, he⟩
      apply hw_range_ext (b := merged) hb
      apply UScalar.eq_of_val_eq
      have hbv : r.begin.val = first_range.begin.val := congrArg UScalar.val hb
      simp only [RangeEnd, RangeValid] at he hfirst_v hsecond_v hgap_lt
      dsimp only [merged]
      omega
  -- Push step 1: UseRange gap
  obtain ⟨ops0, hops0, hops0_val⟩ :=
    hw_vec_push_ok (alloc.vec.Vec.new HwOp) (HwOp.UseRange gap)
      (by simp [alloc.vec.Vec.new]; omega)
  rw [hops0, bind_ok]
  let st0 : HwState := { hw_ranges := hw_ranges, used := InRangeList hw_ranges }
  let used1 : Nat → Prop := fun a => InRangeList hw_ranges a ∨ InRange gap a
  let st1 : HwState := { hw_ranges := hw_ranges, used := used1 }
  let st2 : HwState :=
    { hw_ranges := merged :: (hw_ranges.erase first_range).erase second_range
    , used := used1 }
  have hstep1 : HwOpStep req max_rc is_mod st0 (HwOp.UseRange gap) st1 :=
    ⟨hgap_v, hgap_not_in_hw, rfl, fun _ => Iff.rfl⟩
  have hmerged_used : ∀ a, InRange merged a → st1.used a := by
    intro a ha
    rcases (hmerged_iff a).mp ha with h1 | h2 | h3
    · exact Or.inl ⟨first_range, hfirst_mem, h1⟩
    · exact Or.inr h2
    · exact Or.inl ⟨second_range, hsecond_mem, h3⟩
  have hnodup_er1 : (hw_ranges.erase first_range).Nodup := hnodup.erase first_range
  have hst2_mem : ∀ r, r ∈ st2.hw_ranges ↔
      (r ∈ hw_ranges ∧ r ≠ first_range ∧ r ≠ second_range) ∨
      (r.begin = first_range.begin ∧ RangeEnd r = RangeEnd second_range) := by
    intro r
    simp only [st2, List.mem_cons, hw_mem_erase_iff hnodup_er1, hw_mem_erase_iff hnodup,
      hmerged_eq_iff, and_assoc]
    exact or_comm
  have hst2_used : ∀ a, st2.used a ↔ InRangeList st2.hw_ranges a := by
    intro a
    constructor
    · rintro (⟨r, hr_mem, hr_in⟩ | hga)
      · by_cases h1 : r = first_range
        · subst h1
          exact ⟨merged, by simp [st2], (hmerged_iff a).mpr (Or.inl hr_in)⟩
        · by_cases h2 : r = second_range
          · subst h2
            exact ⟨merged, by simp [st2], (hmerged_iff a).mpr (Or.inr (Or.inr hr_in))⟩
          · exact ⟨r, (hst2_mem r).mpr (Or.inl ⟨hr_mem, h1, h2⟩), hr_in⟩
      · exact ⟨merged, by simp [st2], (hmerged_iff a).mpr (Or.inr (Or.inl hga))⟩
    · rintro ⟨r, hr_mem, hr_in⟩
      rcases (hst2_mem r).mp hr_mem with ⟨hr_hw, _, _⟩ | hreq_m
      · exact Or.inl ⟨r, hr_hw, hr_in⟩
      · have hrm : r = merged := (hmerged_eq_iff r).mpr hreq_m
        subst hrm
        exact hmerged_used a hr_in
  have hzero_step : HwOpStep req max_rc is_mod st2 (HwOp.ZeroProtectedSubRange gap) st2 := by
    refine ⟨hgap_v, ⟨merged, by simp [st2], ?_, ?_⟩, rfl⟩
    · intro a hga; exact (hmerged_iff a).mpr (Or.inr (Or.inl hga))
    · intro r' hr' hov
      rcases (hst2_mem r').mp hr' with ⟨hr'_hw, _, _⟩ | hreq_m
      · exfalso
        rcases hov with ⟨_, _, h1, h2⟩
        let a := max gap.begin.val r'.begin.val
        have hga : InRange gap a := by
          simp only [InRange, RangeEnd, RangeValid] at h1 h2 hgap_v ⊢; omega
        have hra : InRange r' a := by
          have hr'_v := hw_sortedDisjoint_allValid hsd r' hr'_hw
          simp only [InRange, RangeEnd, RangeValid] at h1 h2 hr'_v ⊢; omega
        exact hgap_disj_hw r' hr'_hw a hga hra
      · exact (hmerged_eq_iff r').mpr hreq_m
  -- Helper to handle the optional trailing ZeroProtectedSubRange
  have hfinish : ∀ (ops_mid : alloc.vec.Vec HwOp),
      ops_mid.val.length ≤ 5 →
      ValidHwTrace req max_rc is_mod st0 ops_mid.val st2 →
      ∃ ops,
        (if is_dynamic then alloc.vec.Vec.push ops_mid (HwOp.ZeroProtectedSubRange gap)
         else ok ops_mid) = ok ops ∧
        ∃ st', ValidHwTrace req max_rc is_mod st0 ops.val st' ∧
          (∀ r, r ∈ st'.hw_ranges ↔
            (r ∈ hw_ranges ∧ r ≠ first_range ∧ r ≠ second_range) ∨
            (r.begin = first_range.begin ∧ RangeEnd r = RangeEnd second_range)) ∧
          (∀ a, st'.used a ↔ InRangeList st'.hw_ranges a) := by
    intro ops_mid hlen htr
    cases is_dynamic with
    | false =>
      exact ⟨ops_mid, rfl, st2, htr, hst2_mem, hst2_used⟩
    | true =>
      obtain ⟨ops_fin, hops_fin, hops_fin_val⟩ :=
        hw_vec_push_ok ops_mid (HwOp.ZeroProtectedSubRange gap) (by omega)
      refine ⟨ops_fin, hops_fin, st2, ?_, hst2_mem, hst2_used⟩
      rw [hops_fin_val]
      -- Append single valid step to a ValidHwTrace
      have htrace_append : ∀ {s0 s1 s2 : HwState} {l1 l2 : List HwOp},
          ValidHwTrace req max_rc is_mod s0 l1 s1 →
          ValidHwTrace req max_rc is_mod s1 l2 s2 →
          ValidHwTrace req max_rc is_mod s0 (l1 ++ l2) s2 := by
        intro s0 s1 s2 l1 l2 h1 h2
        induction h1 with
        | nil _ => exact h2
        | cons _ _ _ _ _ hs _ ih => exact ValidHwTrace.cons _ _ _ _ _ hs (ih h2)
      exact htrace_append htr (ValidHwTrace.cons st2 st2 st2 _ _ hzero_step (ValidHwTrace.nil st2))
  cases is_mod with
  | true =>
    simp only [↓reduceIte]
    obtain ⟨ops1, hops1, hops1_val⟩ :=
      hw_vec_push_ok ops0 (HwOp.ModProtectedRange first_range merged)
        (by simp [hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops1, bind_ok]
    obtain ⟨ops2, hops2, hops2_val⟩ :=
      hw_vec_push_ok ops1 (HwOp.DelProtectedRange second_range)
        (by simp [hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops2, bind_ok]
    apply hfinish ops2 (by simp [hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new])
    have hops_list : ops2.val =
        [HwOp.UseRange gap,
         HwOp.ModProtectedRange first_range merged,
         HwOp.DelProtectedRange second_range] := by
      simp [hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]
    rw [hops_list]
    let st1b : HwState := { hw_ranges := merged :: hw_ranges.erase first_range, used := used1 }
    have hstep2 : HwOpStep req max_rc true st1 (HwOp.ModProtectedRange first_range merged) st1b := by
      refine ⟨rfl, hfirst_mem, hmerged_v, ?_, Or.inl rfl, hmerged_used, Or.inr ?_, rfl, rfl⟩
      · intro hm; rw [hw_mem_erase_iff hnodup] at hm; exact hmerged_not_mem hm.1
      · intro a ha hnot_m
        exact absurd ((hmerged_iff a).mpr (Or.inl ha)) hnot_m
    have hstep3 : HwOpStep req max_rc true st1b (HwOp.DelProtectedRange second_range) st2 := by
      refine ⟨by simp [st1b, hw_mem_erase_iff hnodup, hsecond_mem, hfirst_ne_second.symm],
        Or.inr ?_, ?_, rfl⟩
      · intro a ha
        have hmem_m : merged ∈ (merged :: hw_ranges.erase first_range).erase second_range := by
          rw [hw_erase_cons_ne hmerged_ne_second]; simp
        exact ⟨merged, hmem_m, (hmerged_iff a).mpr (Or.inr (Or.inr ha))⟩
      · show st2.hw_ranges = (merged :: hw_ranges.erase first_range).erase second_range
        rw [hw_erase_cons_ne hmerged_ne_second]
    exact ValidHwTrace.cons st0 st1 st2 _ _ hstep1
      (ValidHwTrace.cons st1 st1b st2 _ _ hstep2
        (ValidHwTrace.cons st1b st2 st2 _ _ hstep3 (ValidHwTrace.nil st2)))
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte]
    obtain ⟨ops1, hops1, hops1_val⟩ :=
      hw_vec_push_ok ops0 (HwOp.AddProtectedRange merged)
        (by simp [hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops1, bind_ok]
    obtain ⟨ops2, hops2, hops2_val⟩ :=
      hw_vec_push_ok ops1 (HwOp.DelProtectedRange first_range)
        (by simp [hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops2, bind_ok]
    obtain ⟨ops3, hops3, hops3_val⟩ :=
      hw_vec_push_ok ops2 (HwOp.DelProtectedRange second_range)
        (by simp [hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops3, bind_ok]
    apply hfinish ops3 (by simp [hops3_val, hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new])
    have hops_list : ops3.val =
        [HwOp.UseRange gap,
         HwOp.AddProtectedRange merged,
         HwOp.DelProtectedRange first_range,
         HwOp.DelProtectedRange second_range] := by
      simp [hops3_val, hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]
    rw [hops_list]
    let st1a : HwState := { hw_ranges := merged :: hw_ranges, used := used1 }
    let st1b : HwState := { hw_ranges := merged :: hw_ranges.erase first_range, used := used1 }
    have hstep2a : HwOpStep req max_rc false st1 (HwOp.AddProtectedRange merged) st1a := by
      refine ⟨hmerged_v, hmerged_not_mem, ?_, hmerged_used, rfl, rfl⟩
      simp at hslots; exact hslots
    have hstep2b : HwOpStep req max_rc false st1a (HwOp.DelProtectedRange first_range) st1b := by
      refine ⟨by simp [st1a, hfirst_mem], Or.inr ?_, ?_, rfl⟩
      · intro a ha
        have hmem_m : merged ∈ (merged :: hw_ranges).erase first_range := by
          rw [hw_erase_cons_ne hmerged_ne_first]; simp
        exact ⟨merged, hmem_m, (hmerged_iff a).mpr (Or.inl ha)⟩
      · show st1b.hw_ranges = (merged :: hw_ranges).erase first_range
        rw [hw_erase_cons_ne hmerged_ne_first]
    have hstep2c : HwOpStep req max_rc false st1b (HwOp.DelProtectedRange second_range) st2 := by
      refine ⟨by simp [st1b, hw_mem_erase_iff hnodup, hsecond_mem, hfirst_ne_second.symm],
        Or.inr ?_, ?_, rfl⟩
      · intro a ha
        have hmem_m : merged ∈ (merged :: hw_ranges.erase first_range).erase second_range := by
          rw [hw_erase_cons_ne hmerged_ne_second]; simp
        exact ⟨merged, hmem_m, (hmerged_iff a).mpr (Or.inr (Or.inr ha))⟩
      · show st2.hw_ranges = (merged :: hw_ranges.erase first_range).erase second_range
        rw [hw_erase_cons_ne hmerged_ne_second]
    exact ValidHwTrace.cons st0 st1 st2 _ _ hstep1
      (ValidHwTrace.cons st1 st1a st2 _ _ hstep2a
        (ValidHwTrace.cons st1a st1b st2 _ _ hstep2b
          (ValidHwTrace.cons st1b st2 st2 _ _ hstep2c (ValidHwTrace.nil st2))))

-- ============================================================================
-- 5. Theorem 16: `emit_op_split_safe`
-- ============================================================================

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
  have hsd := hw_sortedCoalesced_to_disjoint hvalid
  have hnodup := hw_sortedDisjoint_nodup hsd
  have horig_v : RangeValid range_to_split := hw_sortedDisjoint_allValid hsd range_to_split hmem
  have hmax := hw_usize_max_ge_10
  unfold emit_op_split_range
  obtain ⟨orig_end, horig_end, horig_end_val⟩ :=
    hw_u64_add_ok range_to_split.begin range_to_split.length horig_v.2
  rw [horig_end, bind_ok]
  obtain ⟨gap_end, hgap_end, hgap_end_val⟩ :=
    hw_u64_add_ok gap.begin gap.length hgap.2
  rw [hgap_end, bind_ok]
  obtain ⟨left_len, hleft_len, hleft_len_val⟩ :=
    hw_u64_sub_ok gap.begin range_to_split.begin (by omega)
  rw [hleft_len, bind_ok]
  obtain ⟨right_len, hright_len, hright_len_val⟩ :=
    hw_u64_sub_ok orig_end gap_end (by unfold RangeEnd at hinter; omega)
  rw [hright_len, bind_ok]
  set left_r : Range := { range_to_split with length := left_len }
  set right_r : Range := { begin := gap_end, length := right_len }
  have hleft_v : RangeValid left_r := by
    simp only [RangeValid, RangeEnd] at horig_v hgap hinter ⊢
    dsimp only [left_r]; omega
  have hright_v : RangeValid right_r := by
    simp only [RangeValid, RangeEnd] at horig_v hgap hinter ⊢
    dsimp only [right_r]; omega
  have hleft_in_orig : ∀ a, InRange left_r a → InRange range_to_split a := by
    intro a ha; simp only [InRange, RangeEnd] at ha hinter ⊢; dsimp only [left_r] at ha; omega
  have hgap_in_orig : ∀ a, InRange gap a → InRange range_to_split a := by
    intro a ha; simp only [InRange, RangeEnd] at ha hinter ⊢; omega
  have hright_in_orig : ∀ a, InRange right_r a → InRange range_to_split a := by
    intro a ha; simp only [InRange, RangeEnd, RangeValid] at ha hinter hgap ⊢
    dsimp only [right_r] at ha; omega
  have hpartition : ∀ a, InRange range_to_split a ↔
      InRange left_r a ∨ InRange gap a ∨ InRange right_r a := by
    intro a
    simp only [InRange, RangeEnd, RangeValid] at hinter hgap horig_v ⊢
    dsimp only [left_r, right_r]
    omega
  have hleft_ne_orig : left_r ≠ range_to_split := by
    intro heq
    have hl : left_len.val = range_to_split.length.val := congrArg (fun r => r.length.val) heq
    simp only [RangeEnd, RangeValid] at hinter hgap; omega
  have hgap_ne_orig : gap ≠ range_to_split := by
    intro heq
    have hb : gap.begin.val = range_to_split.begin.val := congrArg (fun r => r.begin.val) heq
    omega
  have hright_ne_orig : right_r ≠ range_to_split := by
    intro heq
    have hb : gap_end.val = range_to_split.begin.val := congrArg (fun r => r.begin.val) heq
    simp only [RangeEnd, RangeValid] at hinter hgap; omega
  have hgap_ne_left : gap ≠ left_r := by
    intro heq
    have hb : gap.begin.val = range_to_split.begin.val := congrArg (fun r => r.begin.val) heq
    omega
  have hright_ne_gap : right_r ≠ gap := by
    intro heq
    have hb : gap_end.val = gap.begin.val := congrArg (fun r => r.begin.val) heq
    unfold RangeValid at hgap; omega
  have hright_ne_left : right_r ≠ left_r := by
    intro heq
    have hb : gap_end.val = range_to_split.begin.val := congrArg (fun r => r.begin.val) heq
    unfold RangeValid at hgap; omega
  have hleft_not_mem : left_r ∉ hw_ranges :=
    hw_not_mem_of_sub_ne hsd hmem hleft_v hleft_in_orig hleft_ne_orig
  have hgap_not_mem : gap ∉ hw_ranges :=
    hw_not_mem_of_sub_ne hsd hmem hgap hgap_in_orig hgap_ne_orig
  have hright_not_mem : right_r ∉ hw_ranges :=
    hw_not_mem_of_sub_ne hsd hmem hright_v hright_in_orig hright_ne_orig
  have hright_end_eq : RangeEnd range_to_split = RangeEnd right_r := by
    unfold RangeEnd at hinter ⊢; dsimp only [right_r]; omega
  -- Push steps 1 & 2: AddProtectedRange left_r, AddProtectedRange gap
  obtain ⟨ops0, hops0, hops0_val⟩ :=
    hw_vec_push_ok (alloc.vec.Vec.new HwOp) (HwOp.AddProtectedRange left_r)
      (by simp [alloc.vec.Vec.new]; omega)
  rw [hops0, bind_ok]
  obtain ⟨ops1, hops1, hops1_val⟩ :=
    hw_vec_push_ok ops0 (HwOp.AddProtectedRange gap)
      (by simp [hops0_val, alloc.vec.Vec.new]; omega)
  rw [hops1, bind_ok]
  let st0 : HwState := { hw_ranges := hw_ranges, used := InRangeList hw_ranges }
  let st1 : HwState := { hw_ranges := left_r :: hw_ranges, used := InRangeList hw_ranges }
  let st2 : HwState := { hw_ranges := gap :: left_r :: hw_ranges, used := InRangeList hw_ranges }
  let st3 : HwState :=
    { hw_ranges := right_r :: gap :: left_r :: hw_ranges.erase range_to_split
    , used := InRangeList hw_ranges }
  let st4 : HwState :=
    { hw_ranges := right_r :: left_r :: hw_ranges.erase range_to_split
    , used := InRangeList hw_ranges }
  let st5 : HwState :=
    { hw_ranges := right_r :: left_r :: hw_ranges.erase range_to_split
    , used := fun a => InRangeList hw_ranges a ∧ ¬ InRange gap a }
  have hstep1 : HwOpStep req max_rc is_mod st0 (HwOp.AddProtectedRange left_r) st1 := by
    refine ⟨hleft_v, hleft_not_mem, ?_, ?_, rfl, rfl⟩
    · cases is_mod <;> simp at hslots <;> simp [st0] <;> omega
    · intro a ha; exact ⟨range_to_split, hmem, hleft_in_orig a ha⟩
  have hstep2 : HwOpStep req max_rc is_mod st1 (HwOp.AddProtectedRange gap) st2 := by
    refine ⟨hgap, by simp [st1, hgap_ne_left, hgap_not_mem], ?_, ?_, rfl, rfl⟩
    · cases is_mod <;> simp at hslots <;> simp [st1] <;> omega
    · intro a ha; exact ⟨range_to_split, hmem, hgap_in_orig a ha⟩
  have hgap_disj_st4 : ∀ a, InRange gap a → ¬ InRangeList st4.hw_ranges a := by
    intro a hga ⟨r, hr_mem, hr_in⟩
    simp only [st4, List.mem_cons, hw_mem_erase_iff hnodup] at hr_mem
    rcases hr_mem with rfl | rfl | ⟨hr_hw, hr_ne⟩
    · unfold InRange RangeEnd at hga hr_in; dsimp only [right_r] at hr_in; omega
    · unfold InRange RangeEnd at hga hr_in; dsimp only [left_r] at hr_in; omega
    · exact hw_sortedDisjoint_disjoint_of_ne hsd hmem hr_hw hr_ne.symm a
        (hgap_in_orig a hga) hr_in
  have hstep4 : HwOpStep req max_rc is_mod st3 (HwOp.DelProtectedRange gap) st4 := by
    have her4 : (right_r :: gap :: left_r :: hw_ranges.erase range_to_split).erase gap = st4.hw_ranges := by
      rw [hw_erase_cons_ne hright_ne_gap, hw_erase_cons_self]
    refine ⟨by simp [st3], Or.inl ⟨hno_req, ?_⟩, her4.symm, rfl⟩
    intro a hga
    rw [show st3.hw_ranges.erase gap = st4.hw_ranges from her4]
    exact hgap_disj_st4 a hga
  have hstep5 : HwOpStep req max_rc is_mod st4 (HwOp.UnUseRange gap) st5 := by
    refine ⟨hgap, ?_, rfl, fun _ => Iff.rfl⟩
    intro a hga
    exact ⟨⟨range_to_split, hmem, hgap_in_orig a hga⟩, hgap_disj_st4 a hga⟩
  have hpost_ranges :
      ∀ a, InRangeList st5.hw_ranges a ↔ InRangeList hw_ranges a ∧ ¬ InRange gap a := by
    intro a
    constructor
    · intro hin
      have hnot_gap : ¬ InRange gap a := fun hga => hgap_disj_st4 a hga hin
      rcases hin with ⟨r, hr_mem, hr_in⟩
      simp only [st5, List.mem_cons, hw_mem_erase_iff hnodup] at hr_mem
      refine ⟨?_, hnot_gap⟩
      rcases hr_mem with rfl | rfl | ⟨hr_hw, _⟩
      · exact ⟨range_to_split, hmem, hright_in_orig a hr_in⟩
      · exact ⟨range_to_split, hmem, hleft_in_orig a hr_in⟩
      · exact ⟨r, hr_hw, hr_in⟩
    · rintro ⟨⟨r, hr_mem, hr_in⟩, hnot_gap⟩
      by_cases hro : r = range_to_split
      · subst hro
        rcases (hpartition a).mp hr_in with hl | hg | hr
        · exact ⟨left_r, by simp [st5], hl⟩
        · exact absurd hg hnot_gap
        · exact ⟨right_r, by simp [st5], hr⟩
      · exact ⟨r, by simp [st5, hw_mem_erase_iff hnodup, hr_mem, hro], hr_in⟩
  have hpost_used : ∀ a, st5.used a ↔ InRangeList st5.hw_ranges a :=
    fun a => (hpost_ranges a).symm
  cases is_mod with
  | true =>
    simp only [↓reduceIte]
    obtain ⟨ops2, hops2, hops2_val⟩ :=
      hw_vec_push_ok ops1 (HwOp.ModProtectedRange range_to_split right_r)
        (by simp [hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops2, bind_ok]
    obtain ⟨ops3, hops3, hops3_val⟩ :=
      hw_vec_push_ok ops2 (HwOp.DelProtectedRange gap)
        (by simp [hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops3, bind_ok]
    obtain ⟨ops4, hops4, hops4_val⟩ :=
      hw_vec_push_ok ops3 (HwOp.UnUseRange gap)
        (by simp [hops3_val, hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    have hops_list : ops4.val =
        [HwOp.AddProtectedRange left_r,
         HwOp.AddProtectedRange gap,
         HwOp.ModProtectedRange range_to_split right_r,
         HwOp.DelProtectedRange gap,
         HwOp.UnUseRange gap] := by
      simp [hops4_val, hops3_val, hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]
    refine ⟨ops4, hops4, st5, ?_, hpost_ranges, hpost_used⟩
    rw [hops_list]
    have hstep3 : HwOpStep req max_rc true st2
        (HwOp.ModProtectedRange range_to_split right_r) st3 := by
      refine ⟨rfl, by simp [st2, hmem], hright_v, ?_, Or.inr hright_end_eq, ?_, Or.inr ?_, ?_, rfl⟩
      · show right_r ∉ (gap :: left_r :: hw_ranges).erase range_to_split
        rw [hw_erase_cons_ne hgap_ne_orig, hw_erase_cons_ne hleft_ne_orig,
            List.mem_cons, List.mem_cons]
        rintro (h | h | h)
        · exact hright_ne_gap h
        · exact hright_ne_left h
        · rw [hw_mem_erase_iff hnodup] at h; exact hright_not_mem h.1
      · intro a ha; exact ⟨range_to_split, hmem, hright_in_orig a ha⟩
      · intro a ha hnot_r
        have her : (gap :: left_r :: hw_ranges).erase range_to_split =
            gap :: left_r :: hw_ranges.erase range_to_split := by
          rw [hw_erase_cons_ne hgap_ne_orig, hw_erase_cons_ne hleft_ne_orig]
        rw [show st2.hw_ranges = gap :: left_r :: hw_ranges from rfl, her]
        rcases (hpartition a).mp ha with hl | hg | hr
        · exact ⟨left_r, by simp, hl⟩
        · exact ⟨gap, by simp, hg⟩
        · exact absurd hr hnot_r
      · show st3.hw_ranges = right_r :: (gap :: left_r :: hw_ranges).erase range_to_split
        rw [hw_erase_cons_ne hgap_ne_orig, hw_erase_cons_ne hleft_ne_orig]
    exact ValidHwTrace.cons st0 st1 st5 _ _ hstep1
      (ValidHwTrace.cons st1 st2 st5 _ _ hstep2
        (ValidHwTrace.cons st2 st3 st5 _ _ hstep3
          (ValidHwTrace.cons st3 st4 st5 _ _ hstep4
            (ValidHwTrace.cons st4 st5 st5 _ _ hstep5 (ValidHwTrace.nil st5)))))
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte]
    obtain ⟨ops2a, hops2a, hops2a_val⟩ :=
      hw_vec_push_ok ops1 (HwOp.AddProtectedRange right_r)
        (by simp [hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops2a, bind_ok]
    obtain ⟨ops2, hops2, hops2_val⟩ :=
      hw_vec_push_ok ops2a (HwOp.DelProtectedRange range_to_split)
        (by simp [hops2a_val, hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops2, bind_ok]
    obtain ⟨ops3, hops3, hops3_val⟩ :=
      hw_vec_push_ok ops2 (HwOp.DelProtectedRange gap)
        (by simp [hops2_val, hops2a_val, hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops3, bind_ok]
    obtain ⟨ops4, hops4, hops4_val⟩ :=
      hw_vec_push_ok ops3 (HwOp.UnUseRange gap)
        (by simp [hops3_val, hops2_val, hops2a_val, hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    have hops_list : ops4.val =
        [HwOp.AddProtectedRange left_r,
         HwOp.AddProtectedRange gap,
         HwOp.AddProtectedRange right_r,
         HwOp.DelProtectedRange range_to_split,
         HwOp.DelProtectedRange gap,
         HwOp.UnUseRange gap] := by
      simp [hops4_val, hops3_val, hops2_val, hops2a_val, hops1_val, hops0_val, alloc.vec.Vec.new]
    refine ⟨ops4, hops4, st5, ?_, hpost_ranges, hpost_used⟩
    rw [hops_list]
    let st2b : HwState :=
      { hw_ranges := right_r :: gap :: left_r :: hw_ranges
      , used := InRangeList hw_ranges }
    have hstep3a : HwOpStep req max_rc false st2 (HwOp.AddProtectedRange right_r) st2b := by
      refine ⟨hright_v, by simp [st2, hright_ne_gap, hright_ne_left, hright_not_mem],
        ?_, ?_, rfl, rfl⟩
      · simp at hslots; simp [st2]; omega
      · intro a ha; exact ⟨range_to_split, hmem, hright_in_orig a ha⟩
    have hstep3b : HwOpStep req max_rc false st2b (HwOp.DelProtectedRange range_to_split) st3 := by
      refine ⟨by simp [st2b, hmem], Or.inr ?_, ?_, rfl⟩
      · intro a ha
        have her : (right_r :: gap :: left_r :: hw_ranges).erase range_to_split =
            right_r :: gap :: left_r :: hw_ranges.erase range_to_split := by
          rw [hw_erase_cons_ne hright_ne_orig, hw_erase_cons_ne hgap_ne_orig,
              hw_erase_cons_ne hleft_ne_orig]
        rw [show st2b.hw_ranges = right_r :: gap :: left_r :: hw_ranges from rfl, her]
        rcases (hpartition a).mp ha with hl | hg | hr
        · exact ⟨left_r, by simp, hl⟩
        · exact ⟨gap, by simp, hg⟩
        · exact ⟨right_r, by simp, hr⟩
      · show st3.hw_ranges = (right_r :: gap :: left_r :: hw_ranges).erase range_to_split
        rw [hw_erase_cons_ne hright_ne_orig, hw_erase_cons_ne hgap_ne_orig,
            hw_erase_cons_ne hleft_ne_orig]
    exact ValidHwTrace.cons st0 st1 st5 _ _ hstep1
      (ValidHwTrace.cons st1 st2 st5 _ _ hstep2
        (ValidHwTrace.cons st2 st2b st5 _ _ hstep3a
          (ValidHwTrace.cons st2b st3 st5 _ _ hstep3b
            (ValidHwTrace.cons st3 st4 st5 _ _ hstep4
              (ValidHwTrace.cons st4 st5 st5 _ _ hstep5 (ValidHwTrace.nil st5))))))

-- ============================================================================
-- 6. Theorem 17: `emit_op_extend_safe`
-- ============================================================================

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
  have hsd := hw_sortedCoalesced_to_disjoint hvalid
  have hnodup := hw_sortedDisjoint_nodup hsd
  have hold_v : RangeValid old_range := hw_sortedDisjoint_allValid hsd old_range hmem
  have hmax := hw_usize_max_ge_10
  unfold emit_op_extend_range_end
  obtain ⟨old_end, hold_end, hold_end_val⟩ :=
    hw_u64_add_ok old_range.begin old_range.length hold_v.2
  rw [hold_end, bind_ok]
  obtain ⟨new_end, hnew_end, hnew_end_val⟩ :=
    hw_u64_add_ok new_range.begin new_range.length hnew.2
  rw [hnew_end, bind_ok]
  obtain ⟨ext_len, hext_len, hext_len_val⟩ :=
    hw_u64_sub_ok new_end old_end (by unfold RangeEnd at hext; omega)
  rw [hext_len, bind_ok]
  set ext : Range := { begin := old_end, length := ext_len }
  have hext_v : RangeValid ext := by
    simp only [RangeValid, RangeEnd] at hold_v hnew hext ⊢
    dsimp only [ext]; omega
  have hext_iff : ∀ a, InRange ext a ↔ RangeEnd old_range ≤ a ∧ a < RangeEnd new_range := by
    intro a; simp only [InRange, RangeEnd] at hext ⊢; dsimp only [ext]; omega
  have hnew_iff : ∀ a, InRange new_range a ↔ InRange old_range a ∨ InRange ext a := by
    intro a
    have hbv : old_range.begin.val = new_range.begin.val := congrArg UScalar.val hbegin
    simp only [InRange, RangeEnd, RangeValid] at hext hold_v hnew ⊢
    dsimp only [ext]; omega
  have hnew_not_mem : new_range ∉ hw_ranges := by
    intro hnm
    have he_in : InRange ext old_end.val := by
      simp only [InRange, RangeEnd] at hext ⊢; dsimp only [ext]; omega
    have hnew_in : InRange new_range old_end.val := (hnew_iff old_end.val).mpr (Or.inr he_in)
    exact hdisj old_end.val (by simp only [RangeEnd]; omega)
      (by simp only [RangeEnd] at hext ⊢; omega)
      ⟨new_range, hnm, hnew_in⟩
  have hnew_ne_old : new_range ≠ old_range := fun h => hnew_not_mem (h ▸ hmem)
  obtain ⟨ops0, hops0, hops0_val⟩ :=
    hw_vec_push_ok (alloc.vec.Vec.new HwOp) (HwOp.UseRange ext)
      (by simp [alloc.vec.Vec.new]; omega)
  rw [hops0, bind_ok]
  obtain ⟨ops1, hops1, hops1_val⟩ :=
    hw_vec_push_ok ops0 (HwOp.AddProtectedRange new_range)
      (by simp [hops0_val, alloc.vec.Vec.new]; omega)
  rw [hops1, bind_ok]
  obtain ⟨ops2, hops2, hops2_val⟩ :=
    hw_vec_push_ok ops1 (HwOp.DelProtectedRange old_range)
      (by simp [hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
  have hops_list : ops2.val =
      [HwOp.UseRange ext,
       HwOp.AddProtectedRange new_range,
       HwOp.DelProtectedRange old_range] := by
    simp [hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]
  refine ⟨ops2, hops2, ?_⟩
  rw [hops_list]
  let st0 : HwState := { hw_ranges := hw_ranges, used := InRangeList hw_ranges }
  let used1 : Nat → Prop := fun a => InRangeList hw_ranges a ∨ InRange ext a
  let st1 : HwState := { hw_ranges := hw_ranges, used := used1 }
  let st2 : HwState := { hw_ranges := new_range :: hw_ranges, used := used1 }
  let st3 : HwState := { hw_ranges := new_range :: hw_ranges.erase old_range, used := used1 }
  have hstep1 : HwOpStep req max_rc is_mod st0 (HwOp.UseRange ext) st1 := by
    refine ⟨hext_v, ?_, rfl, fun _ => Iff.rfl⟩
    intro a ha
    have ⟨h1, h2⟩ := (hext_iff a).mp ha
    exact hdisj a h1 h2
  have hstep2 : HwOpStep req max_rc is_mod st1 (HwOp.AddProtectedRange new_range) st2 := by
    refine ⟨hnew, hnew_not_mem, hslots, ?_, rfl, rfl⟩
    intro a ha
    rcases (hnew_iff a).mp ha with h1 | h2
    · exact Or.inl ⟨old_range, hmem, h1⟩
    · exact Or.inr h2
  have hstep3 : HwOpStep req max_rc is_mod st2 (HwOp.DelProtectedRange old_range) st3 := by
    refine ⟨by simp [st2, hmem], Or.inr ?_, ?_, rfl⟩
    · intro a ha
      have hmem_n : new_range ∈ (new_range :: hw_ranges).erase old_range := by
        rw [hw_erase_cons_ne hnew_ne_old]; simp
      exact ⟨new_range, hmem_n, (hnew_iff a).mpr (Or.inl ha)⟩
    · show st3.hw_ranges = (new_range :: hw_ranges).erase old_range
      rw [hw_erase_cons_ne hnew_ne_old]
  refine ⟨st3, ValidHwTrace.cons st0 st1 st3 _ _ hstep1
    (ValidHwTrace.cons st1 st2 st3 _ _ hstep2
      (ValidHwTrace.cons st2 st3 st3 _ _ hstep3 (ValidHwTrace.nil st3))), ?_, ?_⟩
  · intro r
    simp only [st3, List.mem_cons, hw_mem_erase_iff hnodup]
    exact or_comm
  · intro a
    constructor
    · rintro (⟨r, hr_mem, hr_in⟩ | hea)
      · by_cases hro : r = old_range
        · subst hro
          exact ⟨new_range, by simp [st3], (hnew_iff a).mpr (Or.inl hr_in)⟩
        · exact ⟨r, by simp [st3, hw_mem_erase_iff hnodup, hr_mem, hro], hr_in⟩
      · exact ⟨new_range, by simp [st3], (hnew_iff a).mpr (Or.inr hea)⟩
    · rintro ⟨r, hr_mem, hr_in⟩
      simp only [st3, List.mem_cons, hw_mem_erase_iff hnodup] at hr_mem
      rcases hr_mem with rfl | ⟨hr_hw, _⟩
      · rcases (hnew_iff a).mp hr_in with h1 | h2
        · exact Or.inl ⟨old_range, hmem, h1⟩
        · exact Or.inr h2
      · exact Or.inl ⟨r, hr_hw, hr_in⟩

-- ============================================================================
-- 7. Theorem 18: `emit_op_coalesce_safe`
-- ============================================================================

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
  have hnodup := hw_sortedDisjoint_nodup hvalid
  have hfirst_v : RangeValid first_block := hw_sortedDisjoint_allValid hvalid first_block hfirst
  have hsecond_v : RangeValid second_block := hw_sortedDisjoint_allValid hvalid second_block hsecond
  have hmax := hw_usize_max_ge_10
  unfold emit_op_coalesce_adjacent
  obtain ⟨second_end, hsecond_end, hsecond_end_val⟩ :=
    hw_u64_add_ok second_block.begin second_block.length hsecond_v.2
  rw [hsecond_end, bind_ok]
  obtain ⟨merged_len, hmerged_len, hmerged_len_val⟩ :=
    hw_u64_sub_ok second_end first_block.begin
      (by simp only [RangeEnd, RangeValid] at htouch hfirst_v hsecond_v; omega)
  rw [hmerged_len, bind_ok]
  set merged : Range := { first_block with length := merged_len }
  have hmerged_v : RangeValid merged := by
    simp only [RangeValid, RangeEnd] at hfirst_v hsecond_v htouch ⊢
    dsimp only [merged]; omega
  have hmerged_iff : ∀ a, InRange merged a ↔ InRange first_block a ∨ InRange second_block a := by
    intro a
    simp only [InRange, RangeEnd, RangeValid] at hfirst_v hsecond_v htouch ⊢
    dsimp only [merged]; omega
  have hfirst_ne_second : first_block ≠ second_block := by
    intro heq
    rw [heq] at htouch
    simp only [RangeEnd, RangeValid] at htouch hsecond_v
    omega
  have hmerged_ne_first : merged ≠ first_block := by
    intro heq
    have hl : merged_len.val = first_block.length.val := congrArg (fun r => r.length.val) heq
    simp only [RangeEnd, RangeValid] at htouch hfirst_v hsecond_v; omega
  have hmerged_ne_second : merged ≠ second_block := by
    intro heq
    have hb : first_block.begin.val = second_block.begin.val :=
      congrArg (fun r => r.begin.val) heq
    simp only [RangeEnd, RangeValid] at htouch hfirst_v; omega
  have hmerged_not_mem : merged ∉ hw_ranges := by
    intro hmem
    have hdisj := hw_sortedDisjoint_disjoint_of_ne hvalid hmem hfirst hmerged_ne_first
    have ha : InRange first_block first_block.begin.val := by
      simp only [InRange, RangeEnd, RangeValid] at hfirst_v ⊢; omega
    exact hdisj first_block.begin.val ((hmerged_iff _).mpr (Or.inl ha)) ha
  have hmerged_used : ∀ a, InRange merged a → InRangeList hw_ranges a := by
    intro a ha
    rcases (hmerged_iff a).mp ha with h1 | h2
    · exact ⟨first_block, hfirst, h1⟩
    · exact ⟨second_block, hsecond, h2⟩
  let st0 : HwState := { hw_ranges := hw_ranges, used := InRangeList hw_ranges }
  let st_mid : HwState :=
    { hw_ranges := merged :: hw_ranges.erase first_block, used := InRangeList hw_ranges }
  let st_fin : HwState :=
    { hw_ranges := merged :: (hw_ranges.erase first_block).erase second_block
    , used := InRangeList hw_ranges }
  have hnodup_er1 : (hw_ranges.erase first_block).Nodup := hnodup.erase first_block
  have hpost_ranges : ∀ a, InRangeList st_fin.hw_ranges a ↔ InRangeList hw_ranges a := by
    intro a
    constructor
    · rintro ⟨r, hr_mem, hr_in⟩
      simp only [st_fin, List.mem_cons, hw_mem_erase_iff hnodup_er1, hw_mem_erase_iff hnodup] at hr_mem
      rcases hr_mem with rfl | ⟨⟨hr_hw, _⟩, _⟩
      · exact hmerged_used a hr_in
      · exact ⟨r, hr_hw, hr_in⟩
    · rintro ⟨r, hr_mem, hr_in⟩
      by_cases h1 : r = first_block
      · subst h1
        exact ⟨merged, by simp [st_fin], (hmerged_iff a).mpr (Or.inl hr_in)⟩
      · by_cases h2 : r = second_block
        · subst h2
          exact ⟨merged, by simp [st_fin], (hmerged_iff a).mpr (Or.inr hr_in)⟩
        · exact ⟨r, by simp [st_fin, hw_mem_erase_iff hnodup_er1, hw_mem_erase_iff hnodup,
            hr_mem, h1, h2], hr_in⟩
  have hpost_used : ∀ a, st_fin.used a ↔ InRangeList st_fin.hw_ranges a :=
    fun a => (hpost_ranges a).symm
  have hdel_second : HwOpStep req max_rc is_mod st_mid (HwOp.DelProtectedRange second_block) st_fin := by
    refine ⟨by simp [st_mid, hw_mem_erase_iff hnodup, hsecond, hfirst_ne_second.symm],
      Or.inr ?_, ?_, rfl⟩
    · intro a ha
      have hmem_m : merged ∈ (merged :: hw_ranges.erase first_block).erase second_block := by
        rw [hw_erase_cons_ne hmerged_ne_second]; simp
      exact ⟨merged, hmem_m, (hmerged_iff a).mpr (Or.inr ha)⟩
    · show st_fin.hw_ranges = (merged :: hw_ranges.erase first_block).erase second_block
      rw [hw_erase_cons_ne hmerged_ne_second]
  cases is_mod with
  | true =>
    simp only [↓reduceIte]
    obtain ⟨ops0, hops0, hops0_val⟩ :=
      hw_vec_push_ok (alloc.vec.Vec.new HwOp) (HwOp.ModProtectedRange first_block merged)
        (by simp [alloc.vec.Vec.new]; omega)
    rw [hops0, bind_ok]
    obtain ⟨ops1, hops1, hops1_val⟩ :=
      hw_vec_push_ok ops0 (HwOp.DelProtectedRange second_block)
        (by simp [hops0_val, alloc.vec.Vec.new]; omega)
    have hops_list : ops1.val =
        [HwOp.ModProtectedRange first_block merged,
         HwOp.DelProtectedRange second_block] := by
      simp [hops1_val, hops0_val, alloc.vec.Vec.new]
    refine ⟨ops1, hops1, st_fin, ?_, hpost_ranges, hpost_used⟩
    rw [hops_list]
    have hstep1 : HwOpStep req max_rc true st0 (HwOp.ModProtectedRange first_block merged) st_mid := by
      refine ⟨rfl, hfirst, hmerged_v, ?_, Or.inl rfl, hmerged_used, Or.inr ?_, rfl, rfl⟩
      · intro hm; rw [hw_mem_erase_iff hnodup] at hm; exact hmerged_not_mem hm.1
      · intro a ha hnot_m
        exact absurd ((hmerged_iff a).mpr (Or.inl ha)) hnot_m
    exact ValidHwTrace.cons st0 st_mid st_fin _ _ hstep1
      (ValidHwTrace.cons st_mid st_fin st_fin _ _ hdel_second (ValidHwTrace.nil st_fin))
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte]
    obtain ⟨ops0, hops0, hops0_val⟩ :=
      hw_vec_push_ok (alloc.vec.Vec.new HwOp) (HwOp.AddProtectedRange merged)
        (by simp [alloc.vec.Vec.new]; omega)
    rw [hops0, bind_ok]
    obtain ⟨ops1, hops1, hops1_val⟩ :=
      hw_vec_push_ok ops0 (HwOp.DelProtectedRange first_block)
        (by simp [hops0_val, alloc.vec.Vec.new]; omega)
    rw [hops1, bind_ok]
    obtain ⟨ops2, hops2, hops2_val⟩ :=
      hw_vec_push_ok ops1 (HwOp.DelProtectedRange second_block)
        (by simp [hops1_val, hops0_val, alloc.vec.Vec.new]; omega)
    have hops_list : ops2.val =
        [HwOp.AddProtectedRange merged,
         HwOp.DelProtectedRange first_block,
         HwOp.DelProtectedRange second_block] := by
      simp [hops2_val, hops1_val, hops0_val, alloc.vec.Vec.new]
    refine ⟨ops2, hops2, st_fin, ?_, hpost_ranges, hpost_used⟩
    rw [hops_list]
    let st1 : HwState := { hw_ranges := merged :: hw_ranges, used := InRangeList hw_ranges }
    have hstep1 : HwOpStep req max_rc false st0 (HwOp.AddProtectedRange merged) st1 := by
      refine ⟨hmerged_v, hmerged_not_mem, ?_, hmerged_used, rfl, rfl⟩
      simp at hslots; exact hslots
    have hstep2 : HwOpStep req max_rc false st1 (HwOp.DelProtectedRange first_block) st_mid := by
      refine ⟨by simp [st1, hfirst], Or.inr ?_, ?_, rfl⟩
      · intro a ha
        have hmem_m : merged ∈ (merged :: hw_ranges).erase first_block := by
          rw [hw_erase_cons_ne hmerged_ne_first]; simp
        exact ⟨merged, hmem_m, (hmerged_iff a).mpr (Or.inl ha)⟩
      · show st_mid.hw_ranges = (merged :: hw_ranges).erase first_block
        rw [hw_erase_cons_ne hmerged_ne_first]
    exact ValidHwTrace.cons st0 st1 st_fin _ _ hstep1
      (ValidHwTrace.cons st1 st_mid st_fin _ _ hstep2
        (ValidHwTrace.cons st_mid st_fin st_fin _ _ hdel_second (ValidHwTrace.nil st_fin)))

end SysmemProtectedRanges.Proof
