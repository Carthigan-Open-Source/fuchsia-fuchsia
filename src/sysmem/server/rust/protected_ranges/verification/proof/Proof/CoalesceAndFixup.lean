-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Extracted
import Assumptions
import Spec
import Proof.BaseLemmas
import Proof.StepProgress

set_option maxRecDepth 8192
set_option maxHeartbeats 800000

/-!
# Formal Proofs for Coalescing, Fixup Add/Delete, and Pool Byte Accounting
(`proof/Proof/CoalesceAndFixup.lean`)

Discharges Theorems 19–22 declared in `spec/Contract.lean`:
19. `coalesce_sorted_ranges_spec`
20. `fixup_add_spec`
21. `fixup_delete_spec`
22. `ranges_bytes_bounded_by_pool`
-/

namespace SysmemProtectedRanges.Proof

open Aeneas Aeneas.Std Result
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions
open SysmemProtectedRanges.Spec

-- ============================================================================
-- 1. Basic Loop, Scalar, Slice, and Vec Helpers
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

private theorem slice_is_empty_ok {α : Type _} (s : Slice α) :
    core.slice.Slice.is_empty s = ok (decide (s.val.length = 0)) := by
  simp [core.slice.Slice.is_empty, Slice.length]

private theorem vec_new_val {α : Type _} : (alloc.vec.Vec.new α).val = [] := rfl

private theorem vec_len_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.len v).val = v.val.length := by
  simp [alloc.vec.Vec.len]

private theorem vec_deref_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.deref v).val = v.val := by
  simp [alloc.vec.Vec.deref]

private theorem vec_is_empty_ok {α : Type _} (v : alloc.vec.Vec α) :
    alloc.vec.Vec.is_empty v = ok (decide (v.val.length = 0)) := by
  simp [alloc.vec.Vec.is_empty, alloc.vec.Vec.length]

private theorem vec_push_ok {α : Type _} (v : alloc.vec.Vec α) (x : α)
    (h : v.val.length < Usize.max) :
    ∃ v1 : alloc.vec.Vec α, alloc.vec.Vec.push v x = ok v1 ∧ v1.val = v.val ++ [x] := by
  unfold alloc.vec.Vec.push
  have hbool : (decide (List.length v.val + 1 ≤ U32.max) ||
                decide (List.length v.val + 1 ≤ Usize.max)) = true := by
    simp; exact Or.inr h
  simp only [hbool, ↓reduceDIte]
  exact ⟨_, rfl, by simp⟩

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
    have hbody : any_overlap_loop.body ranges target i = ok (.done false) := by
      unfold any_overlap_loop.body
      have hnotlt : ¬ (i < Slice.len ranges) := by
        have := slice_len_val ranges; scalar_tac
      simp [hnotlt]
    refine ⟨false, ?_, ?_⟩
    · unfold any_overlap_loop; exact loop_done _ i _ hbody
    · simp only [Bool.false_eq_true, false_iff]; rintro ⟨k, hk, hle, _⟩; omega
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < ranges.val.length := by omega
    have hlt_u : i < Slice.len ranges := by
      have := slice_len_val ranges; scalar_tac
    have hidx := slice_index_ok ranges i hlt
    have hv : RangeValid (ranges.val[i.val]'hlt) := hr _ (List.getElem_mem hlt)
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
        have hno_i : ¬ RangesOverlap target (ranges.val[i.val]'hlt) := by
          intro hov; exact Bool.noConfusion (hb_iff.mpr hov)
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

private theorem is_covered_by_any_loop_spec
    (gap : Range) (new_ranges : Slice Range)
    (hg : RangeNoOverflow gap) (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ new_ranges.val.length →
      new_ranges.val.length - i.val = fuel →
      ∃ res, is_covered_by_any_loop gap new_ranges i = ok res ∧
        (res = true ↔ ∃ k : Nat, ∃ hk : k < new_ranges.val.length,
          i.val ≤ k ∧ (new_ranges.val[k]'hk).begin.val ≤ gap.begin.val ∧
          RangeEnd gap ≤ RangeEnd (new_ranges.val[k]'hk)) := by
  intro fuel
  induction fuel with
  | zero =>
    intro i hi hfuel
    have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.done false) := by
      unfold is_covered_by_any_loop.body
      have hnotlt : ¬ (i < Slice.len new_ranges) := by
        have := slice_len_val new_ranges; scalar_tac
      simp [hnotlt]
    refine ⟨false, ?_, ?_⟩
    · unfold is_covered_by_any_loop; exact loop_done _ i _ hbody
    · simp only [Bool.false_eq_true, false_iff]; rintro ⟨k, hk, hle, _⟩; omega
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < new_ranges.val.length := by omega
    have hlt_u : i < Slice.len new_ranges := by
      have := slice_len_val new_ranges; scalar_tac
    have hidx := slice_index_ok new_ranges i hlt
    have hv : RangeNoOverflow (new_ranges.val[i.val]'hlt) := (hnew _ (List.getElem_mem hlt)).2
    obtain ⟨b, hb, hb_iff⟩ := is_covered_by_spec gap (new_ranges.val[i.val]'hlt) hg hv
    cases b with
    | true =>
      have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.done true) := by
        unfold is_covered_by_any_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb]
      refine ⟨true, ?_, ?_⟩
      · unfold is_covered_by_any_loop; exact loop_done _ i _ hbody
      · simp only [true_iff]
        have ⟨h1, h2⟩ := hb_iff.mp rfl
        exact ⟨i.val, hlt, le_refl _, h1, h2⟩
    | false =>
      have hmax := slice_length_le_max new_ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.cont i2) := by
        unfold is_covered_by_any_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      obtain ⟨res, hres, hres_iff⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
      refine ⟨res, ?_, ?_⟩
      · unfold is_covered_by_any_loop at hres ⊢
        rw [loop_cont _ i i2 hbody]; exact hres
      · rw [hres_iff]
        have hno_i : ¬ ((new_ranges.val[i.val]'hlt).begin.val ≤ gap.begin.val ∧
            RangeEnd gap ≤ RangeEnd (new_ranges.val[i.val]'hlt)) := fun h =>
          Bool.noConfusion (hb_iff.mpr h)
        constructor
        · rintro ⟨k, hk, hle, h1, h2⟩; exact ⟨k, hk, by simp at hi2_val; omega, h1, h2⟩
        · rintro ⟨k, hk, hle, h1, h2⟩
          have hne : k ≠ i.val := fun heq => hno_i (by subst heq; exact ⟨h1, h2⟩)
          exact ⟨k, hk, by simp at hi2_val; omega, h1, h2⟩

private theorem is_covered_by_any_spec
    (gap : Range) (new_ranges : Slice Range)
    (hg : RangeNoOverflow gap) (hnew : AllRangesValid new_ranges.val) :
    ∃ res, is_covered_by_any gap new_ranges = ok res ∧
      (res = true ↔ ∃ nr ∈ new_ranges.val, nr.begin.val ≤ gap.begin.val ∧ RangeEnd gap ≤ RangeEnd nr) := by
  unfold is_covered_by_any
  obtain ⟨res, hres, hres_iff⟩ :=
    is_covered_by_any_loop_spec gap new_ranges hg hnew new_ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  rw [hres_iff]
  constructor
  · rintro ⟨k, hk, _, h1, h2⟩; exact ⟨new_ranges.val[k]'hk, List.getElem_mem hk, h1, h2⟩
  · rintro ⟨nr, hmem, h1, h2⟩
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
    exact ⟨k, hk, by simp, h1, h2⟩

private theorem clone_slice_loop_spec (src : Slice Range) :
    ∀ (fuel : Nat) (out : alloc.vec.Vec Range) (i : Std.Usize),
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
    refine ⟨out, ?_, ?_⟩
    · unfold clone_slice_loop; exact loop_done _ (out, i) _ hbody
    · rw [hout, heq, List.take_length]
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

private theorem clone_slice_spec (src : Slice Range) :
    ∃ v, clone_slice src = ok v ∧ v.val = src.val := by
  unfold clone_slice
  exact clone_slice_loop_spec src src.val.length (alloc.vec.Vec.new Range) 0#usize
    (by simp) (by simp) (by rw [vec_new_val]; simp)

private theorem vec_insert_at_loop_spec
    (orig : List Range) (idx : Std.Usize) (hidx : idx.val ≤ orig.length) :
    ∀ (fuel : Nat) (v : alloc.vec.Vec Range) (i : Std.Usize),
      (hi_ge : idx.val ≤ i.val) →
      (hi_le : i.val ≤ orig.length) →
      i.val - idx.val = fuel →
      (hvlen : v.val.length = orig.length + 1) →
      (∀ k (hk : k < i.val), v.val[k]'(by omega) = orig[k]'(by omega)) →
      (∀ k (hk1 : i.val < k) (hk2 : k ≤ orig.length),
        v.val[k]'(by omega) = orig[k - 1]'(by omega)) →
      ∃ v', vec_insert_at_loop v idx i = ok v' ∧
        ∃ hvlen' : v'.val.length = orig.length + 1,
          (∀ k (hk : k < idx.val), v'.val[k]'(by omega) = orig[k]'(by omega)) ∧
          (∀ k (hk1 : idx.val < k) (hk2 : k ≤ orig.length),
            v'.val[k]'(by omega) = orig[k - 1]'(by omega)) := by
  intro fuel
  induction fuel with
  | zero =>
    intro v i hi_ge hi_le hfuel hvlen hlo hhi
    have hnotgt : ¬ (i > idx) := by scalar_tac
    have hbody : vec_insert_at_loop.body idx v i = ok (.done v) := by
      unfold vec_insert_at_loop.body; simp [hnotgt]
    refine ⟨v, ?_, hvlen, fun k hk => hlo k (by omega), fun k hk1 hk2 => hhi k (by omega) hk2⟩
    unfold vec_insert_at_loop; exact loop_done _ (v, i) _ hbody
  | succ fuel ih =>
    intro v i hi_ge hi_le hfuel hvlen hlo hhi
    have hgt : i > idx := by scalar_tac
    obtain ⟨i1, hi1, hi1_val⟩ := usize_sub_ok i 1#usize (by simp; omega)
    have hi1_lt : i1.val < v.val.length := by simp at hi1_val; omega
    have hi_lt : i.val < v.val.length := by omega
    have hget := vec_index_ok v i1 hi1_lt
    have hmut := vec_index_mut_ok v i hi_lt
    set v1 := v.set i (v.val[i1.val]'hi1_lt)
    have hv1_val : v1.val = v.val.set i.val (v.val[i1.val]'hi1_lt) := vec_set_val v i _
    have hbody : vec_insert_at_loop.body idx v i = ok (.cont (v1, i1)) := by
      unfold vec_insert_at_loop.body
      simp only [hgt, ↓reduceIte, hi1, bind_ok, hget, hmut, v1]; rfl
    have hv1_len : v1.val.length = orig.length + 1 := by rw [hv1_val, List.length_set, hvlen]
    have hlo' : ∀ k (hk : k < i1.val), v1.val[k]'(by omega) = orig[k]'(by omega) := by
      intro k hk; simp only [hv1_val]
      rw [List.getElem_set_ne (by simp at hi1_val; omega)]
      exact hlo k (by simp at hi1_val; omega)
    have hhi' : ∀ k (hk1 : i1.val < k) (hk2 : k ≤ orig.length),
        v1.val[k]'(by omega) = orig[k - 1]'(by omega) := by
      intro k hk1 hk2; simp only [hv1_val]
      by_cases hki : k = i.val
      · subst hki; rw [List.getElem_set_self]
        have heq_idx : i1.val = i.val - 1 := by simp at hi1_val; omega
        simpa [heq_idx] using hlo i1.val (by omega)
      · rw [List.getElem_set_ne (by omega)]
        exact hhi k (by simp at hi1_val; omega) hk2
    obtain ⟨v', hv', hrest⟩ :=
      ih v1 i1 (by simp at hi1_val; omega) (by simp at hi1_val; omega)
        (by simp at hi1_val; omega) hv1_len hlo' hhi'
    refine ⟨v', ?_, hrest⟩
    unfold vec_insert_at_loop at hv' ⊢
    rw [loop_cont _ (v, i) (v1, i1) hbody]; exact hv'

private theorem vec_insert_at_spec
    (v : alloc.vec.Vec Range) (idx : Std.Usize) (val : Range)
    (hcap : v.val.length < Usize.max) (hidx : idx.val ≤ v.val.length) :
    ∃ v', vec_insert_at v idx val = ok v' ∧
      v'.val = v.val.take idx.val ++ [val] ++ v.val.drop idx.val := by
  unfold vec_insert_at
  obtain ⟨v1, hv1, hv1_val⟩ := vec_push_ok v val hcap
  rw [hv1, bind_ok]
  have hv1_len : v1.val.length = v.val.length + 1 := by rw [hv1_val]; simp
  have hlen_val : (alloc.vec.Vec.len v1).val = v.val.length + 1 := by rw [vec_len_val, hv1_len]
  obtain ⟨i1, hi1, hi1_val⟩ := usize_sub_ok (alloc.vec.Vec.len v1) 1#usize (by simp; omega)
  dsimp only; rw [hi1, bind_ok]
  have hi1_eq : i1.val = v.val.length := by simp at hi1_val; omega
  have hlo0 : ∀ k (hk : k < i1.val), v1.val[k]'(by omega) = v.val[k]'(by omega) := by
    intro k hk; simp only [hv1_val]; rw [List.getElem_append_left (by omega)]
  obtain ⟨v2, hv2, hv2_len, hlo2, hhi2⟩ :=
    vec_insert_at_loop_spec v.val idx hidx (i1.val - idx.val) v1 i1
      (by omega) (by omega) rfl hv1_len hlo0 (fun _ hk1 hk2 => by omega)
  rw [hv2, bind_ok]
  have hmut := vec_index_mut_ok v2 idx (by omega)
  rw [hmut, bind_ok]
  refine ⟨v2.set idx val, rfl, ?_⟩
  rw [vec_set_val]
  apply List.ext_getElem
  · simp [hv2_len]; omega
  · intro k hk1 hk2
    have htake_len : (v.val.take idx.val).length = idx.val := List.length_take_of_le hidx
    by_cases hlt : k < idx.val
    · rw [List.getElem_set_ne (by omega), hlo2 k hlt,
        List.getElem_append_left (by simp [htake_len]; omega),
        List.getElem_append_left (by omega)]
      simp
    · by_cases heq : k = idx.val
      · subst heq
        rw [List.getElem_set_self, List.getElem_append_left (by simp [htake_len]),
          List.getElem_append_right (by omega)]
        simp [htake_len]
      · rw [List.getElem_set_ne (by omega), hhi2 k (by omega) (by simp [hv2_len] at hk1; omega),
          List.getElem_append_right (by simp [htake_len]; omega)]
        simp only [List.length_append, htake_len, List.length_singleton, List.getElem_drop]
        congr 1; omega

private theorem vec_remove_at_loop_spec
    (orig : List Range) (idx last : Std.Usize)
    (hidx : idx.val < orig.length) (hlast : last.val = orig.length - 1) :
    ∀ (fuel : Nat) (v : alloc.vec.Vec Range) (i : Std.Usize),
      (hi_ge : idx.val ≤ i.val) →
      (hi_le : i.val ≤ last.val) →
      last.val - i.val = fuel →
      (hvlen : v.val.length = orig.length) →
      (∀ k (hk : k < idx.val), v.val[k]'(by omega) = orig[k]'(by omega)) →
      (∀ k (_hk1 : idx.val ≤ k) (hk2 : k < i.val),
        v.val[k]'(by omega) = orig[k + 1]'(by omega)) →
      (∀ k (_hk1 : i.val ≤ k) (hk2 : k < orig.length),
        v.val[k]'(by omega) = orig[k]'(by omega)) →
      ∃ v', vec_remove_at_loop v last i = ok v' ∧
        ∃ hvlen' : v'.val.length = orig.length,
          (∀ k (hk : k < idx.val), v'.val[k]'(by omega) = orig[k]'(by omega)) ∧
          (∀ k (_hk1 : idx.val ≤ k) (hk2 : k < last.val),
            v'.val[k]'(by omega) = orig[k + 1]'(by omega)) := by
  intro fuel
  induction fuel with
  | zero =>
    intro v i hi_ge hi_le hfuel hvlen hlo hmid hhi
    have hnotlt : ¬ (i < last) := by scalar_tac
    have hbody : vec_remove_at_loop.body last v i = ok (.done v) := by
      unfold vec_remove_at_loop.body; simp [hnotlt]
    refine ⟨v, ?_, hvlen, hlo, fun k hk1 hk2 => hmid k hk1 (by omega)⟩
    unfold vec_remove_at_loop; exact loop_done _ (v, i) _ hbody
  | succ fuel ih =>
    intro v i hi_ge hi_le hfuel hvlen hlo hmid hhi
    have hlt : i < last := by scalar_tac
    have hlast_max := usize_val_le_max last
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi1_lt : i1.val < v.val.length := by simp at hi1_val; omega
    have hi_lt : i.val < v.val.length := by omega
    have hget := vec_index_ok v i1 hi1_lt
    have hmut := vec_index_mut_ok v i hi_lt
    set v1 := v.set i (v.val[i1.val]'hi1_lt)
    have hv1_val : v1.val = v.val.set i.val (v.val[i1.val]'hi1_lt) := vec_set_val v i _
    have hbody : vec_remove_at_loop.body last v i = ok (.cont (v1, i1)) := by
      unfold vec_remove_at_loop.body
      simp only [hlt, ↓reduceIte, hi1, bind_ok, hget, hmut, v1]; rfl
    have hv1_len : v1.val.length = orig.length := by rw [hv1_val, List.length_set, hvlen]
    have hlo' : ∀ k (hk : k < idx.val), v1.val[k]'(by omega) = orig[k]'(by omega) := by
      intro k hk; simp only [hv1_val]; rw [List.getElem_set_ne (by omega)]; exact hlo k hk
    have hmid' : ∀ k (_hk1 : idx.val ≤ k) (hk2 : k < i1.val),
        v1.val[k]'(by omega) = orig[k + 1]'(by omega) := by
      intro k _hk1 hk2; simp only [hv1_val]
      by_cases hki : k = i.val
      · subst hki; rw [List.getElem_set_self]
        have hi1_eq : i1.val = i.val + 1 := by simp at hi1_val; omega
        simpa [hi1_eq] using hhi i1.val (by omega) (by omega)
      · rw [List.getElem_set_ne (by omega)]
        exact hmid k _hk1 (by simp at hi1_val; omega)
    have hhi' : ∀ k (_hk1 : i1.val ≤ k) (hk2 : k < orig.length),
        v1.val[k]'(by omega) = orig[k]'(by omega) := by
      intro k _hk1 hk2; simp only [hv1_val]
      rw [List.getElem_set_ne (by simp at hi1_val; omega)]
      exact hhi k (by simp at hi1_val; omega) hk2
    obtain ⟨v', hv', hrest⟩ :=
      ih v1 i1 (by simp at hi1_val; omega) (by simp at hi1_val; omega)
        (by simp at hi1_val; omega) hv1_len hlo' hmid' hhi'
    refine ⟨v', ?_, hrest⟩
    unfold vec_remove_at_loop at hv' ⊢
    rw [loop_cont _ (v, i) (v1, i1) hbody]; exact hv'

private theorem vec_remove_at_spec
    (v : alloc.vec.Vec Range) (idx : Std.Usize) (hidx : idx.val < v.val.length) :
    ∃ rem v', vec_remove_at v idx = ok (rem, v') ∧
      rem = v.val[idx.val]'hidx ∧
      v'.val = v.val.take idx.val ++ v.val.drop (idx.val + 1) := by
  unfold vec_remove_at
  have hget := vec_index_ok v idx hidx
  rw [hget, bind_ok]
  have hlen_val := vec_len_val v
  obtain ⟨last, hlast, hlast_val⟩ := usize_sub_ok (alloc.vec.Vec.len v) 1#usize (by simp; omega)
  dsimp only; rw [hlast, bind_ok]
  have hlast_eq : last.val = v.val.length - 1 := by simp at hlast_val; omega
  obtain ⟨v1, hv1, hv1_len, hlo1, hmid1⟩ :=
    vec_remove_at_loop_spec v.val idx last hidx hlast_eq (last.val - idx.val) v idx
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
    · rw [hmid1 k (by omega) (by simp [hv1_len] at hk1; omega),
        List.getElem_append_right (by omega), List.getElem_drop]
      congr 1; omega

private theorem find_range_idx_loop_spec (ranges : Slice Range) (target : Range) :
    ∀ (fuel : Nat) (i : Std.Usize),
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
        · cases hr : ranges.val[i.val]'hlt; cases target
          simp only [r, hr] at hbeq hleq; simp [hbeq, hleq]
      · have hbody : find_range_idx_loop.body ranges target i = ok (.cont i2) := by
          unfold find_range_idx_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbeq, hleq, hi2]
        obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
        refine ⟨res, ?_, ?_⟩
        · unfold find_range_idx_loop at hres ⊢; rw [loop_cont _ i i2 hbody]; exact hres
        · cases res with
          | none =>
            intro k hk hge heq
            by_cases hki : k = i.val
            · subst hki; exact hleq (congrArg Range.length heq)
            · exact hspec k hk (by simp at hi2_val; omega) heq
          | some idx =>
            rcases hspec with ⟨h1, h2, h3⟩; exact ⟨h1, by simp at hi2_val; omega, h3⟩
    · have hbody : find_range_idx_loop.body ranges target i = ok (.cont i2) := by
        unfold find_range_idx_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbeq, hi2]
      obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
      refine ⟨res, ?_, ?_⟩
      · unfold find_range_idx_loop at hres ⊢; rw [loop_cont _ i i2 hbody]; exact hres
      · cases res with
        | none =>
          intro k hk hge heq
          by_cases hki : k = i.val
          · subst hki; exact hbeq (congrArg Range.begin heq)
          · exact hspec k hk (by simp at hi2_val; omega) heq
        | some idx =>
          rcases hspec with ⟨h1, h2, h3⟩; exact ⟨h1, by simp at hi2_val; omega, h3⟩

private theorem find_range_idx_spec (ranges : Slice Range) (target : Range) :
    ∃ res, find_range_idx ranges target = ok res ∧
      match res with
      | none => target ∉ ranges.val
      | some idx => ∃ h : idx.val < ranges.val.length, ranges.val[idx.val]'h = target := by
  unfold find_range_idx
  obtain ⟨res, hres, hspec⟩ :=
    find_range_idx_loop_spec ranges target ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  cases res with
  | none =>
    intro hmem
    obtain ⟨k, hk, hget⟩ := List.mem_iff_getElem.mp hmem
    exact hspec k hk (by simp) hget
  | some idx =>
    rcases hspec with ⟨h1, _, h3⟩; exact ⟨h1, h3⟩

private theorem slices_eq_loop_spec (a b : Slice Range) (hlen : a.val.length = b.val.length) :
    ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ a.val.length →
      a.val.length - i.val = fuel →
      ∃ res, slices_eq_loop a b i = ok res ∧
        (res = true ↔ ∀ k (hk : k < a.val.length), i.val ≤ k → a.val[k]'hk = b.val[k]'(by omega)) := by
  intro fuel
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
        obtain ⟨res, hres, hres_iff⟩ :=
          ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
        refine ⟨res, ?_, ?_⟩
        · unfold slices_eq_loop at hres ⊢; rw [loop_cont _ i i2 hbody]; exact hres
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

private theorem slices_eq_spec (a b : Slice Range) :
    ∃ res, slices_eq a b = ok res ∧ (res = true ↔ a.val = b.val) := by
  unfold slices_eq
  by_cases hlen : Slice.len a = Slice.len b
  · have hne : (Slice.len a != Slice.len b) = false := by simp [hlen]
    simp only [hne, Bool.false_eq_true, ↓reduceIte]
    have hlen_nat : a.val.length = b.val.length := by
      have ha := slice_len_val a; have hb := slice_len_val b
      have := congrArg UScalar.val hlen; omega
    obtain ⟨res, hres, hres_iff⟩ :=
      slices_eq_loop_spec a b hlen_nat a.val.length 0#usize (by simp) (by simp)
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

-- ============================================================================
-- 2. Mathematical Specification Lemmas
-- ============================================================================

private theorem sortedDisjoint_allRangesValid {rs : List Range} (h : SortedDisjoint rs) :
    AllRangesValid rs := by
  induction rs with
  | nil => intro r hr; cases hr
  | cons r₁ rest ih =>
    cases rest with
    | nil =>
      intro r hr; simp only [List.mem_singleton] at hr; subst hr; exact h
    | cons r₂ tail =>
      rcases h with ⟨hv₁, _, hrest⟩
      intro r hr; simp only [List.mem_cons] at hr
      rcases hr with rfl | hmem
      · exact hv₁
      · exact ih hrest r (List.mem_cons.mpr hmem)

private theorem sortedCoalesced_to_sortedDisjoint {rs : List Range} (h : SortedCoalesced rs) :
    SortedDisjoint rs := by
  induction rs with
  | nil => trivial
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact h
    | cons r₂ tail => exact ⟨h.1, Nat.le_of_lt h.2.1, ih h.2.2⟩

private theorem sortedCoalesced_allRangesValid {rs : List Range} (h : SortedCoalesced rs) :
    AllRangesValid rs :=
  sortedDisjoint_allRangesValid (sortedCoalesced_to_sortedDisjoint h)

private theorem sortedCoalesced_head_lt_all {r₁ : Range} {rest : List Range}
    (h : SortedCoalesced (r₁ :: rest)) :
    ∀ r ∈ rest, RangeEnd r₁ < r.begin.val := by
  induction rest generalizing r₁ with
  | nil => intro r hr; cases hr
  | cons r₂ tail ih =>
    rcases h with ⟨_, hlt, hrest⟩
    intro r hr; simp only [List.mem_cons] at hr
    rcases hr with rfl | hmem
    · exact hlt
    · have h2 := ih hrest r hmem
      have hv2 := sortedCoalesced_allRangesValid hrest r₂ (by simp)
      unfold RangeEnd RangeValid at *; omega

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
          exact ih h.2.2 (by simp; omega) (by simp; omega) (by omega)

private theorem sortedCoalesced_getElem_inj {rs : List Range} (h : SortedCoalesced rs)
    {i j : Nat} (hi : i < rs.length) (hj : j < rs.length)
    (heq : rs[i]'hi = rs[j]'hj) : i = j := by
  by_contra hne
  rcases Nat.lt_or_gt_of_ne hne with hlt | hgt
  · have hsep := sortedCoalesced_end_lt_begin_of_lt h hi hj hlt
    have hv := sortedCoalesced_allRangesValid h _ (List.getElem_mem hi)
    rw [heq] at hsep hv; unfold RangeEnd RangeValid at *; omega
  · have hsep := sortedCoalesced_end_lt_begin_of_lt h hj hi hgt
    have hv := sortedCoalesced_allRangesValid h _ (List.getElem_mem hj)
    rw [heq] at hsep; unfold RangeEnd RangeValid at *; omega

private theorem sortedCoalesced_append_singleton {rs : List Range} {g : Range}
    (hs : SortedCoalesced rs) (hg : RangeValid g)
    (hlt : ∀ r ∈ rs, RangeEnd r < g.begin.val) :
    SortedCoalesced (rs ++ [g]) := by
  induction rs with
  | nil => exact hg
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact ⟨hs, hlt r₁ (by simp), hg⟩
    | cons r₂ tail =>
      rcases hs with ⟨hv₁, h12, hrest⟩
      exact ⟨hv₁, h12, ih hrest (fun r hr => hlt r (by simp [hr]))⟩

private theorem sortedCoalesced_sublist {l₁ l₂ : List Range}
    (h : SortedCoalesced l₂) (hsub : l₁.Sublist l₂) : SortedCoalesced l₁ := by
  induction hsub with
  | slnil => trivial
  | @cons l₁' l₂' a _ ih =>
    have htail : SortedCoalesced l₂' := by
      cases l₂' with | nil => trivial | cons _ _ => exact h.2.2
    exact ih htail
  | @cons_cons l₁' l₂' a hsub' ih =>
    have htail : SortedCoalesced l₂' := by
      cases l₂' with | nil => trivial | cons _ _ => exact h.2.2
    have hrec := ih htail
    cases l₁' with
    | nil => exact sortedCoalesced_allRangesValid h a (by simp)
    | cons x xs =>
      have hv_a := sortedCoalesced_allRangesValid h a (by simp)
      have hx_mem : x ∈ l₂' := hsub'.subset (by simp)
      exact ⟨hv_a, sortedCoalesced_head_lt_all h x hx_mem, hrec⟩

private theorem sortedCoalesced_of_getElem {rs : List Range}
    (hval : AllRangesValid rs)
    (hadj : ∀ i (hi : i + 1 < rs.length),
      RangeEnd (rs[i]'(by omega)) < (rs[i + 1]'hi).begin.val) :
    SortedCoalesced rs := by
  induction rs with
  | nil => trivial
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact hval r₁ (by simp)
    | cons r₂ tail =>
      refine ⟨hval r₁ (by simp), ?_, ih (fun r hr => hval r (List.mem_cons_of_mem _ hr)) ?_⟩
      · have h0 := hadj 0 (by simp)
        simpa using h0
      · intro i hi
        have hi' : (i + 1) + 1 < (r₁ :: r₂ :: tail).length := by simp at hi ⊢; omega
        have hstep := hadj (i + 1) hi'
        simpa using hstep

private theorem sortedByBegin_le_of_le {rs : List Range} (h : SortedByBegin rs) :
    ∀ {i j : Nat} (hi : i < rs.length) (hj : j < rs.length),
      i ≤ j → (rs[i]'hi).begin.val ≤ (rs[j]'hj).begin.val := by
  induction rs with
  | nil => intro i _ hi; simp at hi
  | cons r₁ rest ih =>
    intro i j hi hj hle
    cases rest with
    | nil =>
      simp only [List.length_singleton] at hi hj
      have hi0 : i = 0 := by omega
      have hj0 : j = 0 := by omega
      subst hi0; subst hj0; exact le_refl _
    | cons r₂ tail =>
      rcases h with ⟨h12, hrest⟩
      cases i with
      | zero =>
        cases j with
        | zero => exact le_refl _
        | succ j' =>
          simp only [List.getElem_cons_zero, List.getElem_cons_succ]
          have h2j := ih hrest (i := 0) (j := j') (by simp) (by simp only [List.length_cons] at hj ⊢; omega) (Nat.zero_le _)
          simp only [List.getElem_cons_zero] at h2j
          omega
      | succ i' =>
        cases j with
        | zero => omega
        | succ j' =>
          simp only [List.getElem_cons_succ]
          exact ih hrest (by simp only [List.length_cons] at hi ⊢; omega)
            (by simp only [List.length_cons] at hj ⊢; omega) (by omega)

private theorem inRange_overlap {a b : Range} {addr : Nat}
    (ha : InRange a addr) (hb : InRange b addr) :
    RangesOverlap a b := by
  unfold InRange RangeEnd at ha hb
  unfold RangesOverlap RangeEnd
  omega

-- ============================================================================
-- 3. Theorem 19: `coalesce_sorted_ranges_spec`
-- ============================================================================

private theorem coalesce_sorted_ranges_loop_spec
    (required : Slice Range)
    (hvalid : AllRangesValid required.val)
    (hsorted : SortedByBegin required.val) :
    ∀ (fuel : Nat) (out : alloc.vec.Vec Range) (cur_begin cur_end : Std.U64) (i : Std.Usize),
      1 ≤ i.val →
      i.val ≤ required.val.length →
      required.val.length - i.val = fuel →
      out.val.length + 1 ≤ i.val →
      cur_begin.val < cur_end.val →
      SortedCoalesced out.val →
      (∀ x ∈ out.val, RangeEnd x < cur_begin.val) →
      (∀ k (hk : k < required.val.length), i.val ≤ k → cur_begin.val ≤ (required.val[k]'hk).begin.val) →
      (∀ addr, (InRangeList out.val addr ∨ (cur_begin.val ≤ addr ∧ addr < cur_end.val)) ↔
        ∃ k : Nat, ∃ hk : k < required.val.length, k < i.val ∧ InRange (required.val[k]'hk) addr) →
      ∃ out' cb' ce',
        coalesce_sorted_ranges_loop required out cur_begin cur_end i = ok (out', cb', ce') ∧
        out'.val.length + 1 ≤ required.val.length ∧
        cb'.val < ce'.val ∧
        SortedCoalesced out'.val ∧
        (∀ x ∈ out'.val, RangeEnd x < cb'.val) ∧
        (∀ addr, (InRangeList out'.val addr ∨ (cb'.val ≤ addr ∧ addr < ce'.val)) ↔
          InRangeList required.val addr) := by
  intro fuel
  induction fuel with
  | zero =>
    intro out cb ce i hi1 hi2 hfuel hlen hlt hsc hprev hmono hcov
    have hi_eq : i.val = required.val.length := by omega
    have hnotlt : ¬ (i < Slice.len required) := by
      have := slice_len_val required; scalar_tac
    have hbody : coalesce_sorted_ranges_loop.body required out cb ce i = ok (.done (out, cb, ce)) := by
      unfold coalesce_sorted_ranges_loop.body; simp [hnotlt]
    refine ⟨out, cb, ce, ?_, by omega, hlt, hsc, hprev, ?_⟩
    · unfold coalesce_sorted_ranges_loop; exact loop_done _ (out, cb, ce, i) _ hbody
    · intro addr; rw [hcov addr]
      constructor
      · rintro ⟨k, hk, _, haddr⟩; exact ⟨required.val[k]'hk, List.getElem_mem hk, haddr⟩
      · rintro ⟨r, hmem, haddr⟩
        obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
        exact ⟨k, hk, by omega, haddr⟩
  | succ fuel ih =>
    intro out cb ce i hi1 hi2 hfuel hlen hlt hsc hprev hmono hcov
    have hlt_i : i.val < required.val.length := by omega
    have hlt_u : i < Slice.len required := by
      have := slice_len_val required; scalar_tac
    have hidx := slice_index_ok required i hlt_i
    set r := required.val[i.val]'hlt_i
    have hvr : RangeValid r := hvalid r (List.getElem_mem hlt_i)
    obtain ⟨r_end, hr_end, hr_end_val⟩ := u64_add_ok r.begin r.length hvr.2
    have hmax := slice_length_le_max required
    obtain ⟨i2, hi2_eq, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi2_nat : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
    have hcb_le_r : cb.val ≤ r.begin.val := hmono i.val hlt_i (le_refl _)
    by_cases hmerge : r.begin <= ce
    · have hmerge_nat : r.begin.val ≤ ce.val := by scalar_tac
      by_cases hgrow : r_end > ce
      · have hgrow_nat : ce.val < r_end.val := by scalar_tac
        have hbody : coalesce_sorted_ranges_loop.body required out cb ce i =
            ok (.cont (out, cb, r_end, i2)) := by
          unfold coalesce_sorted_ranges_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hr_end, hmerge, hgrow, hi2_eq]
          rfl
        obtain ⟨out', cb', ce', hres, hrest⟩ := ih out cb r_end i2
          (by omega) (by omega) (by omega) (by omega) (by omega) hsc hprev
          (fun k hk hge => hmono k hk (by omega))
          (by
            intro addr
            constructor
            · rintro (hout | ⟨h1, h2⟩)
              · obtain ⟨k, hk, hki, haddr⟩ := (hcov addr).mp (Or.inl hout)
                exact ⟨k, hk, by omega, haddr⟩
              · by_cases hlt_ce : addr < ce.val
                · obtain ⟨k, hk, hki, haddr⟩ := (hcov addr).mp (Or.inr ⟨h1, hlt_ce⟩)
                  exact ⟨k, hk, by omega, haddr⟩
                · refine ⟨i.val, hlt_i, by omega, ?_⟩
                  change InRange r addr; unfold InRange RangeEnd; omega
            · rintro ⟨k, hk, hki2, haddr⟩
              by_cases hki : k < i.val
              · rcases (hcov addr).mpr ⟨k, hk, hki, haddr⟩ with hout | ⟨h1, h2⟩
                · exact Or.inl hout
                · exact Or.inr ⟨h1, by omega⟩
              · have hkeq : k = i.val := by omega
                subst hkeq
                change InRange r addr at haddr
                unfold InRange RangeEnd at haddr
                exact Or.inr ⟨by omega, by omega⟩)
        refine ⟨out', cb', ce', ?_, hrest⟩
        unfold coalesce_sorted_ranges_loop at hres ⊢
        rw [loop_cont _ (out, cb, ce, i) (out, cb, r_end, i2) hbody]; exact hres
      · have hgrow_nat : r_end.val ≤ ce.val := by scalar_tac
        have hbody : coalesce_sorted_ranges_loop.body required out cb ce i =
            ok (.cont (out, cb, ce, i2)) := by
          unfold coalesce_sorted_ranges_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hr_end, hmerge, hgrow, hi2_eq]
          rfl
        obtain ⟨out', cb', ce', hres, hrest⟩ := ih out cb ce i2
          (by omega) (by omega) (by omega) (by omega) hlt hsc hprev
          (fun k hk hge => hmono k hk (by omega))
          (by
            intro addr
            constructor
            · intro h
              obtain ⟨k, hk, hki, haddr⟩ := (hcov addr).mp h
              exact ⟨k, hk, by omega, haddr⟩
            · rintro ⟨k, hk, hki2, haddr⟩
              by_cases hki : k < i.val
              · exact (hcov addr).mpr ⟨k, hk, hki, haddr⟩
              · have hkeq : k = i.val := by omega
                subst hkeq
                change InRange r addr at haddr
                unfold InRange RangeEnd at haddr
                exact Or.inr ⟨by omega, by omega⟩)
        refine ⟨out', cb', ce', ?_, hrest⟩
        unfold coalesce_sorted_ranges_loop at hres ⊢
        rw [loop_cont _ (out, cb, ce, i) (out, cb, ce, i2) hbody]; exact hres
    · have hgap_nat : ce.val < r.begin.val := by scalar_tac
      obtain ⟨clen, hclen, hclen_val⟩ := u64_sub_ok ce cb (by omega)
      set cur : Range := { begin := cb, length := clen }
      have hcur_end : RangeEnd cur = ce.val := by unfold RangeEnd cur; dsimp; omega
      have hcur_val : RangeValid cur := ⟨by dsimp [cur]; omega, by rw [hcur_end]; exact u64_val_le_max ce⟩
      obtain ⟨out2, hout2, hout2_val⟩ := vec_push_ok out cur (by omega)
      have hbody : coalesce_sorted_ranges_loop.body required out cb ce i =
          ok (.cont (out2, r.begin, r_end, i2)) := by
        unfold coalesce_sorted_ranges_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hr_end, hmerge, hclen, hi2_eq]
        dsimp only [cur] at hout2
        rw [hout2, bind_ok, bind_ok]
        rfl
      have hout2_sc : SortedCoalesced out2.val := by
        rw [hout2_val]; exact sortedCoalesced_append_singleton hsc hcur_val hprev
      have hout2_prev : ∀ x ∈ out2.val, RangeEnd x < r.begin.val := by
        rw [hout2_val]
        intro x hx; simp only [List.mem_append, List.mem_singleton] at hx
        rcases hx with hx_old | rfl
        · have := hprev x hx_old; omega
        · rw [hcur_end]; exact hgap_nat
      have hmono' : ∀ k (hk : k < required.val.length), i2.val ≤ k →
          r.begin.val ≤ (required.val[k]'hk).begin.val := by
        intro k hk hge
        exact sortedByBegin_le_of_le hsorted hlt_i hk (by omega)
      obtain ⟨out', cb', ce', hres, hrest⟩ := ih out2 r.begin r_end i2
        (by omega) (by omega) (by omega)
        (by rw [hout2_val]; simp; omega)
        (by unfold RangeValid at hvr; omega) hout2_sc hout2_prev hmono'
        (by
          intro addr
          have hcur_in : InRange cur addr ↔ cb.val ≤ addr ∧ addr < ce.val := by
            unfold InRange; rw [hcur_end]
          have hout2_in : InRangeList out2.val addr ↔
              InRangeList out.val addr ∨ (cb.val ≤ addr ∧ addr < ce.val) := by
            unfold InRangeList; rw [hout2_val]
            constructor
            · rintro ⟨x, hx, hax⟩
              simp only [List.mem_append, List.mem_singleton] at hx
              rcases hx with hx1 | rfl
              · exact Or.inl ⟨x, hx1, hax⟩
              · exact Or.inr (hcur_in.mp hax)
            · rintro (⟨x, hx, hax⟩ | hcur_a)
              · exact ⟨x, List.mem_append_left _ hx, hax⟩
              · exact ⟨cur, List.mem_append_right _ (by simp), hcur_in.mpr hcur_a⟩
          rw [hout2_in, hcov addr]
          constructor
          · rintro (⟨k, hk, hki, haddr⟩ | ⟨h1, h2⟩)
            · exact ⟨k, hk, by omega, haddr⟩
            · refine ⟨i.val, hlt_i, by omega, ?_⟩
              change InRange r addr; unfold InRange RangeEnd; omega
          · rintro ⟨k, hk, hki2, haddr⟩
            by_cases hki : k < i.val
            · exact Or.inl ⟨k, hk, hki, haddr⟩
            · have hkeq : k = i.val := by omega
              subst hkeq
              change InRange r addr at haddr
              unfold InRange RangeEnd at haddr
              exact Or.inr ⟨haddr.1, by omega⟩)
      refine ⟨out', cb', ce', ?_, hrest⟩
      unfold coalesce_sorted_ranges_loop at hres ⊢
      rw [loop_cont _ (out, cb, ce, i) (out2, r.begin, r_end, i2) hbody]; exact hres

theorem coalesce_sorted_ranges_spec
    (required : Slice Range)
    (hvalid : AllRangesValid required.val)
    (hsorted : SortedByBegin required.val) :
    ∃ out, coalesce_sorted_ranges required = .ok out ∧
      SortedCoalesced out.val ∧
      ∀ addr, InRangeList out.val addr ↔ InRangeList required.val addr := by
  unfold coalesce_sorted_ranges
  rw [slice_is_empty_ok, bind_ok]
  by_cases hempty : required.val.length = 0
  · simp only [hempty, decide_true, ↓reduceIte]
    have hnil : required.val = [] := List.eq_nil_of_length_eq_zero hempty
    refine ⟨alloc.vec.Vec.new Range, rfl, by rw [vec_new_val]; trivial, ?_⟩
    intro addr; rw [vec_new_val, hnil]
  · simp only [hempty, decide_false, Bool.false_eq_true, ↓reduceIte]
    have hpos : 0 < required.val.length := by omega
    have hidx0 := slice_index_ok required 0#usize (by simp; exact hpos)
    rw [hidx0, bind_ok]
    set r0 := required.val[(0#usize).val]'(by simp; exact hpos)
    have hvr0 : RangeValid r0 := hvalid r0 (List.getElem_mem _)
    obtain ⟨ce0, hce0, hce0_val⟩ := u64_add_ok r0.begin r0.length hvr0.2
    rw [hce0, bind_ok]
    obtain ⟨out1, cb1, ce1, hloop, hlen1, hlt1, hsc1, hprev1, hcov1⟩ :=
      coalesce_sorted_ranges_loop_spec required hvalid hsorted
        (required.val.length - 1) (alloc.vec.Vec.new Range) r0.begin ce0 1#usize
        (by simp) (by simp; omega) (by simp)
        (by rw [vec_new_val]; simp)
        (by unfold RangeValid at hvr0; omega)
        (by rw [vec_new_val]; trivial)
        (by rw [vec_new_val]; intro x hx; cases hx)
        (by
          intro k hk hge
          exact sortedByBegin_le_of_le hsorted (by simp; exact hpos) hk (by simp at hge ⊢))
        (by
          intro addr
          rw [vec_new_val]
          constructor
          · rintro (⟨x, hx, _⟩ | ⟨h1, h2⟩)
            · cases hx
            · refine ⟨0, hpos, by simp, ?_⟩
              unfold InRange RangeEnd
              have hr0_eq : required.val[0]'hpos = r0 := rfl
              rw [hr0_eq]; exact ⟨h1, by omega⟩
          · rintro ⟨k, hk, hk1, haddr⟩
            have hk0 : k = 0 := by simp at hk1; omega
            subst hk0
            have hr0_eq : required.val[0]'hk = r0 := rfl
            rw [hr0_eq] at haddr
            unfold InRange RangeEnd at haddr
            exact Or.inr ⟨haddr.1, by omega⟩)
    rw [hloop, bind_ok]
    obtain ⟨fl, hfl, hfl_val⟩ := u64_sub_ok ce1 cb1 (by omega)
    change ∃ out, (do let i ← ce1 - cb1; alloc.vec.Vec.push out1 ({ begin := cb1, length := i } : Range)) = ok out ∧ _
    rw [hfl, bind_ok]
    set lastR : Range := { begin := cb1, length := fl }
    have hlast_end : RangeEnd lastR = ce1.val := by unfold RangeEnd lastR; dsimp; omega
    have hlast_val : RangeValid lastR :=
      ⟨by dsimp [lastR]; omega, by rw [hlast_end]; exact u64_val_le_max ce1⟩
    have hmax := slice_length_le_max required
    obtain ⟨out2, hout2, hout2_val⟩ := vec_push_ok out1 lastR (by omega)
    refine ⟨out2, hout2, ?_, ?_⟩
    · rw [hout2_val]; exact sortedCoalesced_append_singleton hsc1 hlast_val hprev1
    · intro addr
      rw [← hcov1 addr, hout2_val]
      unfold InRangeList
      constructor
      · rintro ⟨x, hx, hax⟩
        simp only [List.mem_append, List.mem_singleton] at hx
        rcases hx with hx1 | rfl
        · exact Or.inl ⟨x, hx1, hax⟩
        · unfold InRange at hax; rw [hlast_end] at hax; exact Or.inr hax
      · rintro (⟨x, hx, hax⟩ | ⟨h1, h2⟩)
        · exact ⟨x, List.mem_append_left _ hx, hax⟩
        · refine ⟨lastR, List.mem_append_right _ (by simp), ?_⟩
          unfold InRange; rw [hlast_end]; exact ⟨h1, h2⟩

-- ============================================================================
-- 4. Theorem 22: `ranges_bytes_bounded_by_pool`
-- ============================================================================

private theorem sortedDisjoint_head_le_all {r₁ : Range} {rest : List Range}
    (h : SortedDisjoint (r₁ :: rest)) :
    ∀ r ∈ rest, RangeEnd r₁ ≤ r.begin.val := by
  induction rest generalizing r₁ with
  | nil => intro r hr; cases hr
  | cons r₂ tail ih =>
    rcases h with ⟨_, hle, hrest⟩
    intro r hr; simp only [List.mem_cons] at hr
    rcases hr with rfl | hmem
    · exact hle
    · have h2 := ih hrest r hmem
      have hv2 := sortedDisjoint_allRangesValid hrest r₂ (by simp)
      unfold RangeEnd at hle h2 ⊢; unfold RangeValid at hv2; omega

private theorem sumLengths_le_span :
    ∀ (rs : List Range) (lo hi : Nat),
      SortedDisjoint rs →
      lo ≤ hi →
      (∀ r ∈ rs, lo ≤ r.begin.val ∧ RangeEnd r ≤ hi) →
      sumLengths rs ≤ hi - lo := by
  intro rs
  induction rs with
  | nil => intro lo hi _ _ _; simp [sumLengths]
  | cons r₁ rest ih =>
    intro lo hi hdisj hle hin
    have hr₁ := hin r₁ (by simp)
    cases rest with
    | nil =>
      simp only [sumLengths, Nat.add_zero]
      unfold RangeEnd at hr₁; omega
    | cons r₂ tail =>
      have hrest : SortedDisjoint (r₂ :: tail) := hdisj.2.2
      have hrest_in : ∀ r ∈ (r₂ :: tail), RangeEnd r₁ ≤ r.begin.val ∧ RangeEnd r ≤ hi := by
        intro r hr
        exact ⟨sortedDisjoint_head_le_all hdisj r hr, (hin r (List.mem_cons_of_mem _ hr)).2⟩
      have hsub := ih (RangeEnd r₁) hi hrest hr₁.2 hrest_in
      have hsum_eq : sumLengths (r₁ :: r₂ :: tail) = r₁.length.val + sumLengths (r₂ :: tail) := rfl
      rw [hsum_eq]
      unfold RangeEnd at hr₁ hsub
      omega

private theorem sumLengths_append_singleton (rs : List Range) (r : Range) :
    sumLengths (rs ++ [r]) = sumLengths rs + r.length.val := by
  induction rs with
  | nil => simp [sumLengths]
  | cons x xs ih => simp [sumLengths, ih]; omega

private theorem sumLengths_take_add_drop (rs : List Range) (k : Nat) :
    sumLengths (rs.take k) + sumLengths (rs.drop k) = sumLengths rs := by
  have h1 : ∀ a b : List Range, sumLengths (a ++ b) = sumLengths a + sumLengths b := by
    intro a b
    induction a with
    | nil => simp [sumLengths]
    | cons x xs ih => simp [sumLengths, ih]; omega
  rw [← h1, List.take_append_drop]

private theorem sum_range_lengths_loop_spec
    (ranges : Slice Range) (hsum_le : sumLengths ranges.val ≤ U64.max) :
    ∀ (fuel : Nat) (total : Std.U64) (i : Std.Usize),
      i.val ≤ ranges.val.length →
      ranges.val.length - i.val = fuel →
      total.val = sumLengths (ranges.val.take i.val) →
      ∃ res, sum_range_lengths_loop ranges total i = ok (some res) ∧
        res.val = sumLengths ranges.val := by
  intro fuel
  induction fuel with
  | zero =>
    intro total i hi hfuel htot
    have heq : i.val = ranges.val.length := by omega
    have hnotlt : ¬ (i < Slice.len ranges) := by
      have := slice_len_val ranges; scalar_tac
    have hbody : sum_range_lengths_loop.body ranges total i = ok (.done (some total)) := by
      unfold sum_range_lengths_loop.body; simp [hnotlt]
    refine ⟨total, ?_, ?_⟩
    · unfold sum_range_lengths_loop; exact loop_done _ (total, i) _ hbody
    · rw [htot, heq, List.take_length]
  | succ fuel ih =>
    intro total i hi hfuel htot
    have hlt : i.val < ranges.val.length := by omega
    have hlt_u : i < Slice.len ranges := by
      have := slice_len_val ranges; scalar_tac
    have hidx := slice_index_ok ranges i hlt
    set r := ranges.val[i.val]'hlt
    have htake_next : ranges.val.take (i.val + 1) = ranges.val.take i.val ++ [r] := by
      rw [List.take_add_one, List.getElem?_eq_getElem hlt]; rfl
    have hsum_next : sumLengths (ranges.val.take (i.val + 1)) = total.val + r.length.val := by
      rw [htake_next, sumLengths_append_singleton, htot]
    have hsum_bound : total.val + r.length.val ≤ U64.max := by
      have hsplit := sumLengths_take_add_drop ranges.val (i.val + 1)
      omega
    obtain ⟨o, ho, ho_spec⟩ := checked_add_u64_spec total r.length
    cases o with
    | none => omega
    | some v =>
      obtain ⟨hv_val, _⟩ := ho_spec
      have hmax := slice_length_le_max ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hbody : sum_range_lengths_loop.body ranges total i = ok (.cont (v, i2)) := by
        unfold sum_range_lengths_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, ho, hi2]
      have hv_take : v.val = sumLengths (ranges.val.take i2.val) := by
        have hi2_eq : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
        rw [hi2_eq, hsum_next, hv_val]
      obtain ⟨res, hres, hres_val⟩ :=
        ih v i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hv_take
      refine ⟨res, ?_, hres_val⟩
      unfold sum_range_lengths_loop at hres ⊢
      rw [loop_cont _ (total, i) (v, i2) hbody]; exact hres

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
  have hbound : sumLengths ranges.val ≤ pool_size.val := by
    have h := sumLengths_le_span ranges.val pool_base.val (pool_base.val + pool_size.val)
      hdisj (by omega) hin
    omega
  have hsum_u64 : sumLengths ranges.val ≤ U64.max := by omega
  unfold sum_range_lengths
  obtain ⟨total, htot_eq, htot_val⟩ :=
    sum_range_lengths_loop_spec ranges hsum_u64 ranges.val.length 0#u64 0#usize
      (by simp) (by simp) (by simp [sumLengths])
  have htot_le : total.val ≤ pool_size.val := by omega
  refine ⟨total, htot_eq, htot_val, htot_le, ?_⟩
  unfold compute_loanable_bytes
  have hnotgt : ¬ (total > pool_size) := by scalar_tac
  simp only [hnotgt, ↓reduceIte]
  obtain ⟨loan, hloan, hloan_val⟩ := u64_sub_ok pool_size total htot_le
  rw [hloan, bind_ok]
  exact ⟨loan, rfl, by omega⟩

-- ============================================================================
-- 5. Theorem 20: `fixup_add_spec`
-- ============================================================================

private theorem plan_fixup_add_loop_spec (ranges : Slice Range) (target_begin : Std.U64) :
    ∀ (fuel : Nat) (i : Std.Usize) (hi : i.val ≤ ranges.val.length),
      ranges.val.length - i.val = fuel →
      (∀ k (hk : k < i.val), (ranges.val[k]'(by omega)).begin.val ≤ target_begin.val) →
      ∃ res : Std.Usize,
        plan_fixup_add_loop ranges target_begin i = ok res ∧
        ∃ hres : res.val ≤ ranges.val.length,
        (∀ k (hk : k < res.val), (ranges.val[k]'(by omega)).begin.val ≤ target_begin.val) ∧
        (∀ h : res.val < ranges.val.length, target_begin.val < (ranges.val[res.val]'h).begin.val) := by
  intro fuel
  induction fuel with
  | zero =>
    intro i hi hfuel hprev
    have hnotlt : ¬ (i < Slice.len ranges) := by
      have := slice_len_val ranges; scalar_tac
    have hbody : plan_fixup_add_loop.body ranges target_begin i = ok (.done i) := by
      unfold plan_fixup_add_loop.body; simp [hnotlt]
    refine ⟨i, ?_, hi, hprev, fun h => by omega⟩
    unfold plan_fixup_add_loop; exact loop_done _ i _ hbody
  | succ fuel ih =>
    intro i hi hfuel hprev
    have hlt : i.val < ranges.val.length := by omega
    have hlt_u : i < Slice.len ranges := by
      have := slice_len_val ranges; scalar_tac
    have hidx := slice_index_ok ranges i hlt
    set r := ranges.val[i.val]'hlt
    by_cases hgt : r.begin > target_begin
    · have hgt_nat : target_begin.val < r.begin.val := by scalar_tac
      have hbody : plan_fixup_add_loop.body ranges target_begin i = ok (.done i) := by
        unfold plan_fixup_add_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hgt]
      refine ⟨i, ?_, hi, hprev, fun _ => hgt_nat⟩
      unfold plan_fixup_add_loop; exact loop_done _ i _ hbody
    · have hle_nat : r.begin.val ≤ target_begin.val := by scalar_tac
      have hmax := slice_length_le_max ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hi2_nat : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
      have hbody : plan_fixup_add_loop.body ranges target_begin i = ok (.cont i2) := by
        unfold plan_fixup_add_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hgt, hi2]
      have hprev' : ∀ k (hk : k < i2.val), (ranges.val[k]'(by omega)).begin.val ≤ target_begin.val := by
        intro k hk
        by_cases hki : k < i.val
        · exact hprev k hki
        · have hkeq : k = i.val := by omega
          subst hkeq; exact hle_nat
      obtain ⟨res, hres, hrest⟩ :=
        ih i2 (by omega) (by omega) hprev'
      refine ⟨res, ?_, hrest⟩
      unfold plan_fixup_add_loop at hres ⊢
      rw [loop_cont _ i i2 hbody]; exact hres

private theorem find_best_merge_loop_adj_spec
    (old_ranges new_ranges : Slice Range)
    (hold : SortedDisjoint old_ranges.val)
    (hnew : AllRangesValid new_ranges.val)
    (_hpos : 0 < old_ranges.val.length) :
    ∀ (fuel : Nat) (best : Option (Std.U64 × Range × Range)) (i : Std.Usize),
      i.val < old_ranges.val.length →
      (old_ranges.val.length - 1) - i.val = fuel →
      (match best with
       | none => True
       | some (_, prev, next) =>
           ∃ k, ∃ hk : k + 1 < old_ranges.val.length,
             old_ranges.val[k]'(by omega) = prev ∧ old_ranges.val[k + 1]'hk = next) →
      ∃ res, find_best_merge_loop old_ranges new_ranges best i = ok res ∧
        match res with
        | none => True
        | some (_, prev, next) =>
            ∃ k, ∃ hk : k + 1 < old_ranges.val.length,
              old_ranges.val[k]'(by omega) = prev ∧ old_ranges.val[k + 1]'hk = next := by
  intro fuel
  induction fuel with
  | zero =>
    intro best i hi hfuel hbest
    have hmax := slice_length_le_max old_ranges
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi1_nat : i1.val = i.val + 1 := by simp at hi1_val; exact hi1_val
    have hnotlt : ¬ (i1 < Slice.len old_ranges) := by
      have := slice_len_val old_ranges; scalar_tac
    have hbody : find_best_merge_loop.body old_ranges new_ranges best i = ok (.done best) := by
      unfold find_best_merge_loop.body; simp only [hi1, bind_ok, hnotlt, ↓reduceIte]
    refine ⟨best, ?_, hbest⟩
    unfold find_best_merge_loop; exact loop_done _ (best, i) _ hbody
  | succ fuel ih =>
    intro best i hi hfuel hbest
    have hmax := slice_length_le_max old_ranges
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi1_eq : i1.val = i.val + 1 := by simp at hi1_val; exact hi1_val
    have hlt1_nat : i.val + 1 < old_ranges.val.length := by omega
    have hlt1 : i1 < Slice.len old_ranges := by
      have := slice_len_val old_ranges; scalar_tac
    have hidx0 := slice_index_ok old_ranges i hi
    have hidx1 := slice_index_ok old_ranges i1 (by omega)
    set prev := old_ranges.val[i.val]'hi
    set next := old_ranges.val[i1.val]'(by omega)
    have hvp : RangeValid prev := sortedDisjoint_allRangesValid hold prev (List.getElem_mem _)
    obtain ⟨pe, hpe, hpe_val⟩ := u64_add_ok prev.begin prev.length hvp.2
    have hfuel1 : (old_ranges.val.length - 1) - i1.val = fuel := by omega
    by_cases hgap : pe < next.begin
    · have hgap_nat : pe.val < next.begin.val := by scalar_tac
      obtain ⟨gl, hgl, hgl_val⟩ := u64_sub_ok next.begin pe (by omega)
      set gap : Range := { begin := pe, length := gl }
      have hgap_no : RangeNoOverflow gap := by
        unfold RangeNoOverflow RangeEnd gap; dsimp
        have := u64_val_le_max next.begin; omega
      obtain ⟨b, hb, _⟩ := is_covered_by_any_spec gap new_ranges hgap_no hnew
      dsimp only [gap] at hb
      cases b with
      | false =>
        have hbody : find_best_merge_loop.body old_ranges new_ranges best i = ok (.cont (best, i1)) := by
          unfold find_best_merge_loop.body
          simp only [hi1, bind_ok, hlt1, ↓reduceIte, hidx0, hidx1, hpe, hgap, hgl, hb,
            Bool.false_eq_true]
        obtain ⟨res, hres, hspec⟩ := ih best i1 (by omega) hfuel1 hbest
        refine ⟨res, ?_, hspec⟩
        unfold find_best_merge_loop at hres ⊢
        rw [loop_cont _ (best, i) (best, i1) hbody]; exact hres
      | true =>
        have hstep : ∃ best1,
            find_best_merge_loop.body old_ranges new_ranges best i = ok (.cont (best1, i1)) ∧
            (match best1 with
             | none => True
             | some (_, p, n) =>
                 ∃ k, ∃ hk : k + 1 < old_ranges.val.length,
                   old_ranges.val[k]'(by omega) = p ∧ old_ranges.val[k + 1]'hk = n) := by
          cases best with
          | none =>
            refine ⟨some (gl, prev, next), ?_, ⟨i.val, hlt1_nat, rfl, by simp [next, hi1_eq]⟩⟩
            unfold find_best_merge_loop.body
            simp only [hi1, bind_ok, hlt1, ↓reduceIte, hidx0, hidx1, hpe, hgap, hgl, hb]
            simp [bind_ok]
          | some t =>
            rcases t with ⟨bl, bp, bn⟩
            by_cases htake : gl < bl
            · have htake_nat : gl.val < bl.val := by scalar_tac
              refine ⟨some (gl, prev, next), ?_, ⟨i.val, hlt1_nat, rfl, by simp [next, hi1_eq]⟩⟩
              unfold find_best_merge_loop.body
              simp only [hi1, bind_ok, hlt1, ↓reduceIte, hidx0, hidx1, hpe, hgap, hgl, hb]
              simp [htake_nat, bind_ok]
            · have htake_nat : ¬ (gl.val < bl.val) := by scalar_tac
              refine ⟨some (bl, bp, bn), ?_, hbest⟩
              unfold find_best_merge_loop.body
              simp only [hi1, bind_ok, hlt1, ↓reduceIte, hidx0, hidx1, hpe, hgap, hgl, hb]
              simp [htake_nat, bind_ok]
        obtain ⟨best1, hbody, hbest1⟩ := hstep
        obtain ⟨res, hres, hspec⟩ := ih best1 i1 (by omega) hfuel1 hbest1
        refine ⟨res, ?_, hspec⟩
        unfold find_best_merge_loop at hres ⊢
        rw [loop_cont _ (best, i) (best1, i1) hbody]; exact hres
    · have hbody : find_best_merge_loop.body old_ranges new_ranges best i = ok (.cont (best, i1)) := by
        unfold find_best_merge_loop.body
        simp only [hi1, bind_ok, hlt1, ↓reduceIte, hidx0, hidx1, hpe, hgap]
      obtain ⟨res, hres, hspec⟩ := ih best i1 (by omega) hfuel1 hbest
      refine ⟨res, ?_, hspec⟩
      unfold find_best_merge_loop at hres ⊢
      rw [loop_cont _ (best, i) (best, i1) hbody]; exact hres

private theorem find_best_merge_adj_spec
    (old_ranges new_ranges : Slice Range)
    (hold : SortedDisjoint old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_best_merge old_ranges new_ranges = ok res ∧
      match res with
      | none => True
      | some (prev, next) =>
          ∃ k, ∃ hk : k + 1 < old_ranges.val.length,
            old_ranges.val[k]'(by omega) = prev ∧ old_ranges.val[k + 1]'hk = next := by
  unfold find_best_merge
  by_cases hempty : old_ranges.val.length = 0
  · have hge1 := usize_max_ge_one
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok 0#usize 1#usize (by simp; omega)
    have hnotlt : ¬ (i1 < Slice.len old_ranges) := by
      have := slice_len_val old_ranges; simp at hi1_val; scalar_tac
    have hbody : find_best_merge_loop.body old_ranges new_ranges none 0#usize = ok (.done none) := by
      unfold find_best_merge_loop.body; simp only [hi1, bind_ok, hnotlt, ↓reduceIte]
    have hloop : find_best_merge_loop old_ranges new_ranges none 0#usize = ok none := by
      unfold find_best_merge_loop; exact loop_done _ (none, 0#usize) _ hbody
    rw [hloop, bind_ok]; exact ⟨none, rfl, trivial⟩
  · have hpos : 0 < old_ranges.val.length := by omega
    obtain ⟨best, hbest, hspec⟩ :=
      find_best_merge_loop_adj_spec old_ranges new_ranges hold hnew hpos
        (old_ranges.val.length - 1) none 0#usize (by simp; exact hpos) (by simp) trivial
    rw [hbest, bind_ok]
    cases best with
    | none => exact ⟨none, rfl, trivial⟩
    | some t =>
      rcases t with ⟨_, p, n⟩
      exact ⟨some (p, n), rfl, hspec⟩

private theorem sortedCoalesced_merge_adj
    {rs : List Range} {k : Nat} (hrs : SortedCoalesced rs)
    (hk : k + 1 < rs.length)
    (m : Range)
    (hmb : m.begin = (rs[k]'(by omega)).begin)
    (hme : RangeEnd m = RangeEnd (rs[k + 1]'hk)) :
    let out := (rs.take (k + 1) ++ rs.drop (k + 2)).set k m
    SortedCoalesced out ∧
    out.length + 1 = rs.length ∧
    ∀ addr, InRangeList rs addr → InRangeList out addr := by
  set base := rs.take (k + 1) ++ rs.drop (k + 2)
  set out := base.set k m
  have htake_len : (rs.take (k + 1)).length = k + 1 := List.length_take_of_le (by omega)
  have hbase_len : base.length = rs.length - 1 := by
    simp [base, htake_len]; omega
  have hout_len : out.length = rs.length - 1 := by
    simp [out, hbase_len]
  have hvk : RangeValid (rs[k]'(by omega)) := sortedCoalesced_allRangesValid hrs _ (List.getElem_mem _)
  have hvk1 : RangeValid (rs[k + 1]'hk) := sortedCoalesced_allRangesValid hrs _ (List.getElem_mem _)
  have hsep_k : RangeEnd (rs[k]'(by omega)) < (rs[k + 1]'hk).begin.val :=
    sortedCoalesced_end_lt_begin_of_lt hrs (by omega) hk (by omega)
  have hvm : RangeValid m := by
    unfold RangeValid at hvk hvk1 ⊢
    unfold RangeEnd at hvk hvk1 hsep_k hme ⊢
    rw [hmb] at hme ⊢; omega
  have hget_base : ∀ j (hj : j < base.length),
      base[j]'hj = if j < k + 1 then rs[j]'(by omega) else rs[j + 1]'(by omega) := by
    intro j hj
    by_cases hlt : j < k + 1
    · simp only [hlt, ↓reduceIte, base]
      rw [List.getElem_append_left (by omega), List.getElem_take]
    · simp only [hlt, ↓reduceIte, base]
      rw [List.getElem_append_right (by omega), List.getElem_drop]
      congr 1; omega
  have hget_out : ∀ j (hj : j < out.length),
      out[j]'hj =
        if j < k then rs[j]'(by omega)
        else if j = k then m
        else rs[j + 1]'(by omega) := by
    intro j hj
    by_cases hjk : j = k
    · subst hjk
      simp only [Nat.lt_irrefl, ↓reduceIte, out]
      rw [List.getElem_set_self]
    · simp only [out]
      rw [List.getElem_set_ne (by omega)]
      rw [hget_base j (by omega)]
      by_cases hlt : j < k
      · have hlt1 : j < k + 1 := by omega
        simp [hlt, hlt1]
      · have hnotlt1 : ¬ (j < k + 1) := by omega
        simp [hlt, hjk, hnotlt1]
  have hsc : SortedCoalesced out := by
    apply sortedCoalesced_of_getElem
    · intro r hr
      obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hr
      rw [hget_out j hj]
      split_ifs
      · exact sortedCoalesced_allRangesValid hrs _ (List.getElem_mem _)
      · exact hvm
      · exact sortedCoalesced_allRangesValid hrs _ (List.getElem_mem _)
    · intro i hi
      rw [hget_out i (by omega), hget_out (i + 1) hi]
      by_cases hi1 : i + 1 < k
      · have hi0 : i < k := by omega
        simp only [hi0, hi1, ↓reduceIte]
        exact sortedCoalesced_end_lt_begin_of_lt hrs (by omega) (by omega) (by omega)
      · by_cases hi2 : i + 1 = k
        · have hi0 : i < k := by omega
          simp only [hi0, hi2, Nat.lt_irrefl, ↓reduceIte]
          rw [hmb]
          exact sortedCoalesced_end_lt_begin_of_lt hrs (by omega) (by omega : k < rs.length) (by omega)
        · by_cases hi3 : i = k
          · subst hi3
            simp only [Nat.lt_irrefl, ↓reduceIte, show ¬ (i + 1 < i) by omega,
              show ¬ (i + 1 = i) by omega]
            rw [hme]
            exact sortedCoalesced_end_lt_begin_of_lt hrs hk (by omega) (by omega)
          · have hnot1 : ¬ (i < k) := by omega
            have hnot2 : ¬ (i + 1 < k) := by omega
            simp only [hnot1, hi3, hnot2, hi2, ↓reduceIte]
            exact sortedCoalesced_end_lt_begin_of_lt hrs (by omega) (by omega) (by omega)
  refine ⟨hsc, by omega, ?_⟩
  intro addr ⟨r, hr, haddr⟩
  obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hr
  by_cases hlt : j < k
  · refine ⟨out[j]'(by omega), List.getElem_mem _, ?_⟩
    rw [hget_out j (by omega)]; simp [hlt, haddr]
  · by_cases hjk : j = k
    · subst hjk
      refine ⟨out[j]'(by omega), List.getElem_mem _, ?_⟩
      rw [hget_out j (by omega)]
      simp only [Nat.lt_irrefl, ↓reduceIte]
      unfold InRange at haddr ⊢; rw [hmb, hme]
      unfold RangeValid at hvk1; unfold RangeEnd at hvk1 hsep_k haddr ⊢; omega
    · by_cases hjk1 : j = k + 1
      · subst hjk1
        refine ⟨out[k]'(by omega), List.getElem_mem _, ?_⟩
        rw [hget_out k (by omega)]
        simp only [Nat.lt_irrefl, ↓reduceIte]
        unfold InRange at haddr ⊢; rw [hmb, hme]
        unfold RangeValid at hvk; unfold RangeEnd at hvk hsep_k haddr ⊢; omega
      · refine ⟨out[j - 1]'(by omega), List.getElem_mem _, ?_⟩
        rw [hget_out (j - 1) (by omega)]
        simp only [show ¬ (j - 1 < k) by omega, show ¬ (j - 1 = k) by omega, ↓reduceIte]
        have hjeq : j - 1 + 1 = j := by omega
        simpa [hjeq] using haddr

private theorem apply_merge_vec_adj_spec
    (ranges : Slice Range) (first second : Range)
    (hrs : SortedCoalesced ranges.val)
    (k : Nat) (hk : k + 1 < ranges.val.length)
    (hf : ranges.val[k]'(by omega) = first)
    (hs : ranges.val[k + 1]'hk = second) :
    ∃ merged, apply_merge_vec ranges first second = ok merged ∧
      SortedCoalesced merged.val ∧
      merged.val.length + 1 = ranges.val.length ∧
      ∀ addr, InRangeList ranges.val addr → InRangeList merged.val addr := by
  unfold apply_merge_vec
  obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
  rw [hout, bind_ok]
  dsimp only
  have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
  obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) first
  rw [hoidx, bind_ok]
  cases oidx with
  | none =>
    rw [hderef] at hoidx_spec
    exact False.elim (hoidx_spec (hf ▸ List.getElem_mem (by omega)))
  | some idx =>
    rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
    have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
    have hidx_eq : ranges.val[idx.val]'hidx_lt = first := by simpa [hderef] using hidx_eq'
    have hidx_k : idx.val = k := sortedCoalesced_getElem_inj hrs hidx_lt (by omega) (by rw [hidx_eq, hf])
    have hmax := slice_length_le_max ranges
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    have hi1_eq : i1.val = k + 1 := by simp at hi1_val; omega
    dsimp only; rw [hi1, bind_ok]
    have hlt_i1 : i1 < alloc.vec.Vec.len out := by
      have := vec_len_val out; rw [hout_val] at this; scalar_tac
    simp only [hlt_i1, ↓reduceIte]
    have hget1 := vec_index_ok out i1 (by rw [hout_val]; omega)
    have hget1_eq : out.val[i1.val]'(by rw [hout_val]; omega) = second := by
      simpa [hout_val, hi1_eq] using hs
    rw [hget1, bind_ok, hget1_eq]
    simp only [↓reduceIte, bind_ok]
    have hvs : RangeValid second := sortedCoalesced_allRangesValid hrs second (hs ▸ List.getElem_mem hk)
    obtain ⟨se, hse, hse_val⟩ := u64_add_ok second.begin second.length hvs.2
    rw [hse, bind_ok]
    obtain ⟨_, out1, hout1, _, hout1_val⟩ := vec_remove_at_spec out i1 (by rw [hout_val]; omega)
    have hvf : RangeValid first := sortedCoalesced_allRangesValid hrs first (hf ▸ List.getElem_mem (by omega))
    have hsep := sortedCoalesced_end_lt_begin_of_lt hrs (by omega : k < ranges.val.length) hk (by omega)
    rw [hf, hs] at hsep
    obtain ⟨mlen, hmlen, hmlen_val⟩ := u64_sub_ok se first.begin (by unfold RangeValid RangeEnd at *; omega)
    have hout1_len : out1.val.length = ranges.val.length - 1 := by
      rw [hout1_val, hout_val, hi1_eq]; simp; omega
    have hmut := vec_index_mut_ok out1 idx (by omega)
    set m : Range := { first with length := mlen }
    set res := out1.set idx m
    have hres_val : res.val = (ranges.val.take (k + 1) ++ ranges.val.drop (k + 2)).set k m := by
      rw [vec_set_val, hout1_val, hout_val, hidx_k, hi1_eq]
    have hm_b : m.begin = (ranges.val[k]'(by omega)).begin := by rw [hf]
    have hm_e : RangeEnd m = RangeEnd (ranges.val[k + 1]'hk) := by
      rw [hs]; unfold RangeEnd m; dsimp; unfold RangeValid at hvf hvs; unfold RangeEnd at hsep; omega
    have ⟨hsc, hlen_m, hcov_m⟩ := sortedCoalesced_merge_adj hrs hk m hm_b hm_e
    have hmut' : out1.index_mut_usize idx = ok (out1.val[idx.val]'(by omega), out1.set idx) := by
      simpa using hmut
    exact ⟨res, by simp [hout1, hmlen, hmut', res, m],
      by rw [hres_val]; exact hsc,
      by rw [hres_val]; exact hlen_m, by rw [hres_val]; exact hcov_m⟩

private theorem sortedCoalesced_set_range
    {rs : List Range} {k : Nat} (hrs : SortedCoalesced rs)
    (hk : k < rs.length) (r' : Range) (hvr' : RangeValid r')
    (hleft : ∀ h : 0 < k, RangeEnd (rs[k - 1]'(by omega)) < r'.begin.val)
    (hright : ∀ h : k + 1 < rs.length, RangeEnd r' < (rs[k + 1]'h).begin.val) :
    SortedCoalesced (rs.set k r') := by
  apply sortedCoalesced_of_getElem
  · intro r hr
    obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hr
    by_cases hjk : j = k
    · subst hjk; rw [List.getElem_set_self]; exact hvr'
    · rw [List.getElem_set_ne (by omega)]
      exact sortedCoalesced_allRangesValid hrs _ (List.getElem_mem (by simp at hj; omega))
  · intro i hi
    have hi_rs : i + 1 < rs.length := by simp at hi; exact hi
    by_cases hik : i = k
    · subst hik
      rw [List.getElem_set_self, List.getElem_set_ne (by omega)]
      exact hright hi_rs
    · by_cases hi1k : i + 1 = k
      · rw [List.getElem_set_ne (by omega)]
        have hkm1 : i = k - 1 := by omega
        have hkpos : 0 < k := by omega
        have h1 : (rs.set k r')[i + 1]'(by simp; exact hi_rs) = r' := by
          simp [hi1k]
        rw [h1]
        simpa [hkm1] using hleft hkpos
      · rw [List.getElem_set_ne (by omega), List.getElem_set_ne (by omega)]
        exact sortedCoalesced_end_lt_begin_of_lt hrs (by omega) hi_rs (by omega)

private theorem fixup_add_apply_spec
    (ranges goal : Slice Range) (new_req : Range) (K : Usize)
    (plan : FixupAddPlan) (primary_use_ok merge_use_ok : Bool)
    (hranges : SortedCoalesced ranges.val)
    (hgoal : SortedCoalesced goal.val)
    (hnew : RangeValid new_req)
    (hK : 1 ≤ K.val)
    (hrlen : ranges.val.length ≤ K.val)
    (hKcap : K.val + 1 ≤ Usize.max)
    (hno_overshoot : ∀ r ∈ ranges.val, new_req.begin.val < r.begin.val →
      RangeEnd new_req ≤ RangeEnd r)
    (hplan : plan_fixup_add ranges goal new_req K = .ok (some plan)) :
    ∃ ok out, apply_fixup_add ranges plan primary_use_ok merge_use_ok = .ok (ok, out) ∧
      SortedCoalesced out.val ∧
      out.val.length ≤ K.val ∧
      (ok = false → out.val = ranges.val) ∧
      (ok = true → ∀ addr,
        (InRangeList ranges.val addr ∨ InRange new_req addr) → InRangeList out.val addr) := by
  unfold plan_fixup_add at hplan
  rw [slice_is_empty_ok, bind_ok] at hplan
  by_cases hempty : ranges.val.length = 0
  · simp only [hempty, decide_true, ↓reduceIte, ok.injEq, Option.some.injEq] at hplan
    subst hplan
    have hnil : ranges.val = [] := List.eq_nil_of_length_eq_zero hempty
    unfold apply_fixup_add
    cases primary_use_ok with
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte]
      obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
      rw [hv, bind_ok]
      exact ⟨false, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
        fun _ => hv_val, fun h => Bool.noConfusion h⟩
    | true =>
      simp only [↓reduceIte]
      obtain ⟨v, hv, hv_val⟩ := vec_push_ok (alloc.vec.Vec.new Range) new_req (by rw [vec_new_val]; simp; omega)
      rw [hv, bind_ok]
      rw [vec_new_val, List.nil_append] at hv_val
      refine ⟨true, v, rfl, by rw [hv_val]; exact hnew, by rw [hv_val]; simp; omega,
        fun h => Bool.noConfusion h, ?_⟩
      intro _ addr haddr
      rw [hv_val]
      rcases haddr with ⟨r, hr, _⟩ | hnew_a
      · rw [hnil] at hr; cases hr
      · exact ⟨new_req, by simp, hnew_a⟩
  · simp only [hempty, decide_false, Bool.false_eq_true, ↓reduceIte] at hplan
    have hpos : 0 < ranges.val.length := by omega
    obtain ⟨nre, hnre, hnre_val⟩ := u64_add_ok new_req.begin new_req.length hnew.2
    rw [hnre, bind_ok] at hplan
    obtain ⟨after_idx, hafter, hafter_le, hafter_prev, hafter_gt⟩ :=
      plan_fixup_add_loop_spec ranges new_req.begin ranges.val.length 0#usize
        (by simp) (by simp) (fun k hk => by simp at hk)
    rw [hafter, bind_ok] at hplan
    by_cases hgt0 : after_idx > 0#usize
    · have hgt0_nat : 0 < after_idx.val := by scalar_tac
      simp only [hgt0, ↓reduceIte] at hplan
      obtain ⟨i, hi, hi_val⟩ := usize_sub_ok after_idx 1#usize (by simp; omega)
      have hi_eq : i.val = after_idx.val - 1 := by simp at hi_val; omega
      have hi_lt : i.val < ranges.val.length := by omega
      rw [hi, bind_ok] at hplan
      have hidx_prev := slice_index_ok ranges i hi_lt
      rw [hidx_prev, bind_ok] at hplan
      set prev_range := ranges.val[i.val]'hi_lt
      have hv_prev : RangeValid prev_range :=
        sortedCoalesced_allRangesValid hranges prev_range (List.getElem_mem hi_lt)
      obtain ⟨prev_end, hpe, hpe_val⟩ := u64_add_ok prev_range.begin prev_range.length hv_prev.2
      rw [hpe, bind_ok] at hplan
      have hprev_beg_le : prev_range.begin.val ≤ new_req.begin.val :=
        hafter_prev i.val (by omega)
      have hprev_beg_u : prev_range.begin <= new_req.begin := by scalar_tac
      simp only [hprev_beg_u, ↓reduceIte] at hplan
      by_cases hcov_prev : prev_end >= nre
      · have hcov_nat : nre.val ≤ prev_end.val := by scalar_tac
        simp only [hcov_prev, ↓reduceIte, ok.injEq, Option.some.injEq] at hplan
        subst hplan
        unfold apply_fixup_add
        obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
        rw [hv, bind_ok]
        refine ⟨true, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
          fun h => Bool.noConfusion h, ?_⟩
        intro _ addr haddr
        rw [hv_val]
        rcases haddr with hr_a | hn_a
        · exact hr_a
        · refine ⟨prev_range, List.getElem_mem hi_lt, ?_⟩
          unfold InRange RangeEnd at hn_a ⊢; omega
      · have hnotcov_nat : prev_end.val < nre.val := by scalar_tac
        simp only [hcov_prev, ↓reduceIte] at hplan
        by_cases hafter_lt : after_idx < Slice.len ranges
        · have hafter_lt_nat : after_idx.val < ranges.val.length := by
            have := slice_len_val ranges; scalar_tac
          simp only [hafter_lt, ↓reduceIte] at hplan
          have hidx_next := slice_index_ok ranges after_idx hafter_lt_nat
          rw [hidx_next, bind_ok] at hplan
          set next_range := ranges.val[after_idx.val]'hafter_lt_nat
          have hv_next : RangeValid next_range :=
            sortedCoalesced_allRangesValid hranges next_range (List.getElem_mem hafter_lt_nat)
          have hnr_lt_next : new_req.begin.val < next_range.begin.val := hafter_gt hafter_lt_nat
          have hno_over : RangeEnd new_req ≤ RangeEnd next_range :=
            hno_overshoot next_range (List.getElem_mem hafter_lt_nat) hnr_lt_next
          have hsep_pn : RangeEnd prev_range < next_range.begin.val :=
            sortedCoalesced_end_lt_begin_of_lt hranges hi_lt hafter_lt_nat (by omega)
          by_cases htouch : next_range.begin <= nre
          · have htouch_nat : next_range.begin.val ≤ nre.val := by scalar_tac
            simp only [htouch, ↓reduceIte, bind_ok] at hplan
            have hnotle_nat : ¬ (next_range.begin.val ≤ prev_end.val) := by
              unfold RangeEnd at hsep_pn; omega
            obtain ⟨ext_len, hext_len, hext_len_val⟩ :=
              u64_sub_ok next_range.begin prev_range.begin (by unfold RangeEnd RangeValid at *; omega)
            simp [hnotle_nat, hext_len] at hplan
            subst hplan
            unfold apply_fixup_add
            cases primary_use_ok with
            | false =>
              simp only [Bool.false_eq_true, ↓reduceIte]
              obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
              rw [hv, bind_ok]
              exact ⟨false, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
                fun _ => hv_val, fun h => Bool.noConfusion h⟩
            | true =>
              simp only [↓reduceIte]
              obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
              rw [hout, bind_ok]
              have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
              obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) prev_range
              simp only [hoidx, bind_ok]
              cases oidx with
              | none =>
                rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec (List.getElem_mem hi_lt))
              | some idx =>
                rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
                have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
                have hidx_eq : ranges.val[idx.val]'hidx_lt = prev_range := by simpa [hderef] using hidx_eq'
                have hidx_i : idx.val = i.val :=
                  sortedCoalesced_getElem_inj hranges hidx_lt hi_lt hidx_eq
                have hmut1' : out.index_mut_usize idx = ok (out.val[idx.val]'(by rw [hout_val]; exact hidx_lt), out.set idx) := by
                  simpa using vec_index_mut_ok out idx (by rw [hout_val]; exact hidx_lt)
                have hmax := slice_length_le_max ranges
                obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
                have hidx1_eq : idx1.val = after_idx.val := by simp at hidx1_val; omega
                set ext_r : Range := { prev_range with length := ext_len }
                set out1 := out.set idx ext_r
                have hout1_val : out1.val = ranges.val.set i.val ext_r := by
                  rw [vec_set_val, hout_val, hidx_i]
                have hlt_idx1_nat : idx1.val < out1.val.length := by
                  rw [hout1_val, List.length_set]; omega
                have hget_next' : out1.index_usize idx1 = ok (out1.val[idx1.val]'hlt_idx1_nat) := by
                  simpa using vec_index_ok out1 idx1 hlt_idx1_nat
                have hget_next_eq : out1.val[idx1.val]'hlt_idx1_nat = next_range := by
                  simp only [hout1_val]
                  rw [List.getElem_set_ne (by omega)]
                  dsimp [next_range]; congr 1
                obtain ⟨ne, hne, hne_val⟩ := u64_add_ok next_range.begin next_range.length hv_next.2
                obtain ⟨_, out2, hout2, _, hout2_val⟩ :=
                  vec_remove_at_spec out1 idx1 hlt_idx1_nat
                obtain ⟨mlen, hmlen, hmlen_val⟩ :=
                  u64_sub_ok ne ext_r.begin (by dsimp [ext_r]; unfold RangeValid RangeEnd at *; omega)
                have hout2_len : out2.val.length = ranges.val.length - 1 := by
                  rw [hout2_val, hout1_val]; simp; omega
                have hmut2' : out2.index_mut_usize idx = ok (out2.val[idx.val]'(by omega), out2.set idx) := by
                  simpa using vec_index_mut_ok out2 idx (by omega)
                set m : Range := { ext_r with length := mlen }
                set out3 := out2.set idx m
                have hstep_eval :
                    (match some idx with
                      | none => ok (true, out)
                      | some idx => do
                        let (_, index_mut_back) ← alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice Range) out idx
                        let i ← idx + 1#usize
                        if i < (index_mut_back { begin := prev_range.begin, length := ext_len }).len then do
                            let r ← alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice Range) (index_mut_back { begin := prev_range.begin, length := ext_len }) i
                            if r.begin = next_range.begin then do
                                let r1 ← alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice Range) (index_mut_back { begin := prev_range.begin, length := ext_len }) i
                                if r1.length = next_range.length then do
                                    let next_end ← next_range.begin + next_range.length
                                    let (_, out2) ← vec_remove_at (index_mut_back { begin := prev_range.begin, length := ext_len }) i
                                    let i2 ← next_end - prev_range.begin
                                    let (_, index_mut_back1) ← alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice Range) out2 idx
                                    ok (true, index_mut_back1 { begin := prev_range.begin, length := i2 })
                                  else ok (true, index_mut_back { begin := prev_range.begin, length := ext_len })
                              else ok (true, index_mut_back { begin := prev_range.begin, length := ext_len })
                          else ok (true, index_mut_back { begin := prev_range.begin, length := ext_len })) =
                    ok (true, out3) := by
                  simp [hmut1', hidx1, show out.set idx ext_r = out1 from rfl, ext_r,
                    hlt_idx1_nat, hget_next', hget_next_eq, hne, hout2, hmlen, hmut2', out3, m]
                have hout3_val : out3.val = (ranges.val.take (i.val + 1) ++ ranges.val.drop (i.val + 2)).set i.val m := by
                  rw [vec_set_val, hout2_val, hout1_val, hidx_i, hidx1_eq]
                  have hi1_eq : i.val + 1 = after_idx.val := by omega
                  rw [hi1_eq]
                  apply List.ext_getElem
                  · simp; omega
                  · intro j hj1 hj2
                    by_cases hji : j = i.val
                    · subst hji; rw [List.getElem_set_self, List.getElem_set_self]
                    · rw [List.getElem_set_ne (by omega), List.getElem_set_ne (by omega)]
                      have htl1 : ((ranges.val.set i.val ext_r).take after_idx.val).length = after_idx.val :=
                        List.length_take_of_le (by simp; omega)
                      have htl2 : (ranges.val.take after_idx.val).length = after_idx.val :=
                        List.length_take_of_le (by omega)
                      by_cases hlt_j : j < after_idx.val
                      · rw [List.getElem_append_left (by omega), List.getElem_append_left (by omega),
                          List.getElem_take, List.getElem_take, List.getElem_set_ne (by omega)]
                      · rw [List.getElem_append_right (by omega), List.getElem_append_right (by omega),
                          List.getElem_drop, List.getElem_drop, List.getElem_set_ne (by omega)]
                        congr 1; omega
                have hi_adj : i.val + 1 < ranges.val.length := by omega
                have hm_b : m.begin = (ranges.val[i.val]'hi_lt).begin := rfl
                have hm_e : RangeEnd m = RangeEnd (ranges.val[i.val + 1]'hi_adj) := by
                  have hnext_eq : ranges.val[i.val + 1]'hi_adj = next_range := by
                    dsimp [next_range]; congr 1; omega
                  rw [hnext_eq]; unfold RangeEnd m ext_r; dsimp
                  dsimp [ext_r] at hmlen_val
                  unfold RangeValid at hv_prev hv_next; unfold RangeEnd at hsep_pn; omega
                have ⟨hsc, hlen_m, hcov_m⟩ := sortedCoalesced_merge_adj hranges hi_adj m hm_b hm_e
                refine ⟨true, out3, hstep_eval, by rw [hout3_val]; exact hsc,
                  by rw [hout3_val]; omega, fun h => Bool.noConfusion h, ?_⟩
                intro _ addr haddr
                rw [hout3_val]
                rcases haddr with hr_a | hn_a
                · exact hcov_m addr hr_a
                · refine ⟨m, ?_, ?_⟩
                  · have hi_lt_out : i.val < ((ranges.val.take (i.val + 1) ++ ranges.val.drop (i.val + 2)).set i.val m).length := by
                      simp; omega
                    have hmem := List.getElem_mem hi_lt_out
                    rwa [List.getElem_set_self] at hmem
                  · unfold InRange at hn_a ⊢
                    have hnext_eq : ranges.val[i.val + 1]'hi_adj = next_range := by
                      dsimp [next_range]; congr 1; omega
                    rw [hm_b, hm_e, hnext_eq]
                    change prev_range.begin.val ≤ addr ∧ addr < RangeEnd next_range
                    exact ⟨by omega, by omega⟩
          · have hnotouch_nat : nre.val < next_range.begin.val := by scalar_tac
            simp only [htouch, ↓reduceIte, bind_ok] at hplan
            have hnotle_nat : ¬ (nre.val ≤ prev_end.val) := by omega
            obtain ⟨ext_len, hext_len, hext_len_val⟩ :=
              u64_sub_ok nre prev_range.begin (by unfold RangeValid at hv_prev; omega)
            simp [hnotle_nat, hext_len] at hplan
            subst hplan
            unfold apply_fixup_add
            cases primary_use_ok with
            | false =>
              simp only [Bool.false_eq_true, ↓reduceIte]
              obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
              rw [hv, bind_ok]
              exact ⟨false, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
                fun _ => hv_val, fun h => Bool.noConfusion h⟩
            | true =>
              simp only [↓reduceIte]
              obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
              rw [hout, bind_ok]
              have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
              obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) prev_range
              simp only [hoidx, bind_ok]
              cases oidx with
              | none =>
                rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec (List.getElem_mem hi_lt))
              | some idx =>
                rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
                have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
                have hidx_eq : ranges.val[idx.val]'hidx_lt = prev_range := by simpa [hderef] using hidx_eq'
                have hidx_i : idx.val = i.val :=
                  sortedCoalesced_getElem_inj hranges hidx_lt hi_lt hidx_eq
                have hmut := vec_index_mut_ok out idx (by rw [hout_val]; exact hidx_lt)
                dsimp only; rw [hmut, bind_ok]
                set ext_r : Range := { prev_range with length := ext_len }
                set out1 := out.set idx ext_r
                have hout1_val : out1.val = ranges.val.set i.val ext_r := by
                  rw [vec_set_val, hout_val, hidx_i]
                have hext_end : RangeEnd ext_r = nre.val := by
                  unfold RangeEnd ext_r; dsimp; unfold RangeValid at hv_prev; omega
                have hext_val : RangeValid ext_r := by
                  refine ⟨by dsimp [ext_r]; unfold RangeValid at hv_prev; omega, ?_⟩
                  rw [hext_end]; exact u64_val_le_max nre
                have hsc : SortedCoalesced out1.val := by
                  rw [hout1_val]
                  apply sortedCoalesced_set_range hranges hi_lt ext_r hext_val
                  · intro hpos_i
                    exact sortedCoalesced_end_lt_begin_of_lt hranges (by omega) hi_lt (by omega)
                  · intro hnext_lt
                    rw [hext_end]
                    have hnext_eq : ranges.val[i.val + 1]'hnext_lt = next_range := by
                      dsimp [next_range]; congr 1; omega
                    rw [hnext_eq]; exact hnotouch_nat
                refine ⟨true, out1, rfl, hsc, by rw [hout1_val, List.length_set]; exact hrlen,
                  fun h => Bool.noConfusion h, ?_⟩
                intro _ addr haddr
                rw [hout1_val]
                rcases haddr with ⟨r, hr, haddr_r⟩ | hn_a
                · obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hr
                  by_cases hji : j = i.val
                  · subst hji
                    refine ⟨ext_r, ?_, ?_⟩
                    · have hmem := List.getElem_mem (l := ranges.val.set i.val ext_r) (n := i.val) (by simp; exact hi_lt)
                      rwa [List.getElem_set_self] at hmem
                    · change InRange prev_range addr at haddr_r
                      unfold InRange at haddr_r ⊢; rw [hext_end]
                      unfold RangeEnd at haddr_r; dsimp [ext_r]; exact ⟨haddr_r.1, by omega⟩
                  · refine ⟨ranges.val[j]'hj, ?_, haddr_r⟩
                    have hmem := List.getElem_mem (l := ranges.val.set i.val ext_r) (n := j) (by simp; exact hj)
                    rwa [List.getElem_set_ne (by omega)] at hmem
                · refine ⟨ext_r, ?_, ?_⟩
                  · have hmem := List.getElem_mem (l := ranges.val.set i.val ext_r) (n := i.val) (by simp; exact hi_lt)
                    rwa [List.getElem_set_self] at hmem
                  · unfold InRange at hn_a ⊢; rw [hext_end]
                    unfold RangeEnd at hn_a; dsimp [ext_r]; exact ⟨by omega, by omega⟩
        · have hafter_eq : after_idx.val = ranges.val.length := by
            have := slice_len_val ranges; scalar_tac
          simp only [hafter_lt, ↓reduceIte, bind_ok] at hplan
          have hnotle_nat : ¬ (nre.val ≤ prev_end.val) := by omega
          obtain ⟨ext_len, hext_len, hext_len_val⟩ :=
            u64_sub_ok nre prev_range.begin (by unfold RangeValid at hv_prev; omega)
          simp [hnotle_nat, hext_len] at hplan
          subst hplan
          unfold apply_fixup_add
          cases primary_use_ok with
          | false =>
            simp only [Bool.false_eq_true, ↓reduceIte]
            obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
            rw [hv, bind_ok]
            exact ⟨false, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
              fun _ => hv_val, fun h => Bool.noConfusion h⟩
          | true =>
            simp only [↓reduceIte]
            obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
            rw [hout, bind_ok]
            have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
            obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) prev_range
            simp only [hoidx, bind_ok]
            cases oidx with
            | none =>
              rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec (List.getElem_mem hi_lt))
            | some idx =>
              rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
              have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
              have hidx_eq : ranges.val[idx.val]'hidx_lt = prev_range := by simpa [hderef] using hidx_eq'
              have hidx_i : idx.val = i.val :=
                sortedCoalesced_getElem_inj hranges hidx_lt hi_lt hidx_eq
              have hmut := vec_index_mut_ok out idx (by rw [hout_val]; exact hidx_lt)
              dsimp only; rw [hmut, bind_ok]
              set ext_r : Range := { prev_range with length := ext_len }
              set out1 := out.set idx ext_r
              have hout1_val : out1.val = ranges.val.set i.val ext_r := by
                rw [vec_set_val, hout_val, hidx_i]
              have hext_end : RangeEnd ext_r = nre.val := by
                unfold RangeEnd ext_r; dsimp; unfold RangeValid at hv_prev; omega
              have hext_val : RangeValid ext_r := by
                refine ⟨by dsimp [ext_r]; unfold RangeValid at hv_prev; omega, ?_⟩
                rw [hext_end]; exact u64_val_le_max nre
              have hsc : SortedCoalesced out1.val := by
                rw [hout1_val]
                apply sortedCoalesced_set_range hranges hi_lt ext_r hext_val
                · intro hpos_i
                  exact sortedCoalesced_end_lt_begin_of_lt hranges (by omega) hi_lt (by omega)
                · intro hnext_lt; omega
              refine ⟨true, out1, rfl, hsc, by rw [hout1_val, List.length_set]; exact hrlen,
                fun h => Bool.noConfusion h, ?_⟩
              intro _ addr haddr
              rw [hout1_val]
              rcases haddr with ⟨r, hr, haddr_r⟩ | hn_a
              · obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hr
                by_cases hji : j = i.val
                · subst hji
                  refine ⟨ext_r, ?_, ?_⟩
                  · have hmem := List.getElem_mem (l := ranges.val.set i.val ext_r) (n := i.val) (by simp; exact hi_lt)
                    rwa [List.getElem_set_self] at hmem
                  · change InRange prev_range addr at haddr_r
                    unfold InRange at haddr_r ⊢; rw [hext_end]
                    unfold RangeEnd at haddr_r; dsimp [ext_r]; exact ⟨haddr_r.1, by omega⟩
                · refine ⟨ranges.val[j]'hj, ?_, haddr_r⟩
                  have hmem := List.getElem_mem (l := ranges.val.set i.val ext_r) (n := j) (by simp; exact hj)
                  rwa [List.getElem_set_ne (by omega)] at hmem
              · refine ⟨ext_r, ?_, ?_⟩
                · have hmem := List.getElem_mem (l := ranges.val.set i.val ext_r) (n := i.val) (by simp; exact hi_lt)
                  rwa [List.getElem_set_self] at hmem
                · unfold InRange at hn_a ⊢; rw [hext_end]
                  unfold RangeEnd at hn_a; dsimp [ext_r]; exact ⟨by omega, by omega⟩
    · -- `after_idx = 0`: Prepend before `ranges[0]`
      have hafter0 : after_idx.val = 0 := by scalar_tac
      simp only [hgt0, ↓reduceIte] at hplan
      have hidx0 := slice_index_ok ranges 0#usize (by simp; exact hpos)
      rw [hidx0, bind_ok] at hplan
      set next_range := ranges.val[(0#usize).val]'(by simp; exact hpos)
      have hv_next : RangeValid next_range :=
        sortedCoalesced_allRangesValid hranges next_range (List.getElem_mem _)
      have hnr_lt0 : new_req.begin.val < next_range.begin.val := by
        simpa [next_range, hafter0] using hafter_gt (by omega : after_idx.val < ranges.val.length)
      have hno_over : RangeEnd new_req ≤ RangeEnd next_range :=
        hno_overshoot next_range (List.getElem_mem _) hnr_lt0
      by_cases hlt_next : nre < next_range.begin
      · have hlt_next_nat : nre.val < next_range.begin.val := by scalar_tac
        simp only [hlt_next, ↓reduceIte, bind_ok] at hplan
        obtain ⟨alen, halen, halen_val⟩ := u64_sub_ok nre new_req.begin (by omega)
        rw [halen, bind_ok] at hplan
        have hnoteq : nre ≠ next_range.begin := fun heq => by
          have := congrArg UScalar.val heq; omega
        simp only [hnoteq, ↓reduceIte] at hplan
        set adjusted : Range := { new_req with length := alen }
        have hadj_eq : adjusted = new_req := by
          rcases new_req with ⟨nb, nl⟩
          dsimp [adjusted] at *
          have : alen = nl := UScalar.eq_of_val_eq (by omega)
          simp [this]
        have hsc_prep : SortedCoalesced (adjusted :: ranges.val) := by
          cases hr_eq : ranges.val with
          | nil => rw [hr_eq] at hpos; simp at hpos
          | cons r0 tail =>
            have hr0_eq : r0 = next_range := by simp [next_range, hr_eq]
            rw [hadj_eq, hr0_eq]
            refine ⟨hnew, ?_, ?_⟩
            · unfold RangeEnd; omega
            · rw [← hr0_eq, ← hr_eq]; exact hranges
        by_cases hlt_K : Slice.len ranges < K
        · have hlt_K_nat : ranges.val.length < K.val := by
            have := slice_len_val ranges; scalar_tac
          simp only [hlt_K, ↓reduceIte, ok.injEq, Option.some.injEq] at hplan
          subst hplan
          unfold apply_fixup_add
          cases primary_use_ok with
          | false =>
            simp only [Bool.false_eq_true, ↓reduceIte]
            obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
            rw [hv, bind_ok]
            exact ⟨false, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
              fun _ => hv_val, fun h => Bool.noConfusion h⟩
          | true =>
            simp only [↓reduceIte]
            obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
            rw [hout, bind_ok]
            obtain ⟨out1, hout1, hout1_val⟩ :=
              vec_insert_at_spec out 0#usize adjusted (by rw [hout_val]; omega) (by simp)
            rw [hout1, bind_ok]
            have hout1_eq : out1.val = adjusted :: ranges.val := by
              rw [hout1_val, hout_val]; simp
            refine ⟨true, out1, rfl, by rw [hout1_eq]; exact hsc_prep,
              by rw [hout1_eq]; simp; omega, fun h => Bool.noConfusion h, ?_⟩
            intro _ addr haddr
            rw [hout1_eq, hadj_eq]
            rcases haddr with ⟨r, hr, haddr_r⟩ | hn_a
            · exact ⟨r, List.mem_cons_of_mem _ hr, haddr_r⟩
            · exact ⟨new_req, by simp, hn_a⟩
        · have hge_K_nat : K.val ≤ ranges.val.length := by
            have := slice_len_val ranges; scalar_tac
          simp only [hlt_K, ↓reduceIte] at hplan
          obtain ⟨wa0, hwa0, hwa0_val⟩ := clone_slice_spec ranges
          rw [hwa0, bind_ok] at hplan
          obtain ⟨wa1, hwa1, hwa1_val⟩ :=
            vec_insert_at_spec wa0 0#usize adjusted (by rw [hwa0_val]; omega) (by simp)
          rw [hwa1, bind_ok] at hplan
          have hwa1_eq : wa1.val = adjusted :: ranges.val := by
            rw [hwa1_val, hwa0_val]; simp
          have hwa1_deref : (alloc.vec.Vec.deref wa1).val = adjusted :: ranges.val := by
            rw [vec_deref_val, hwa1_eq]
          have hwa1_sd : SortedDisjoint (alloc.vec.Vec.deref wa1).val := by
            rw [hwa1_deref]; exact sortedCoalesced_to_sortedDisjoint hsc_prep
          obtain ⟨om, hom, hom_spec⟩ :=
            find_best_merge_adj_spec (alloc.vec.Vec.deref wa1) goal hwa1_sd
              (sortedCoalesced_allRangesValid hgoal)
          rw [hom, bind_ok] at hplan
          cases om with
          | none => simp at hplan
          | some mp =>
            rcases mp with ⟨m_left, m_right⟩
            simp only [ok.injEq, Option.some.injEq] at hplan
            subst hplan
            rcases hom_spec with ⟨k, hk_wa, hf_wa, hs_wa⟩
            rw [hwa1_deref] at hk_wa
            have hf_list : (adjusted :: ranges.val)[k]'(by omega) = m_left := by
              simpa [hwa1_deref] using hf_wa
            have hs_list : (adjusted :: ranges.val)[k + 1]'hk_wa = m_right := by
              simpa [hwa1_deref] using hs_wa
            unfold apply_fixup_add
            cases primary_use_ok with
            | false =>
              simp only [Bool.false_eq_true, ↓reduceIte]
              obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
              rw [hv, bind_ok]
              exact ⟨false, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
                fun _ => hv_val, fun h => Bool.noConfusion h⟩
            | true =>
              simp only [↓reduceIte]
              obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
              rw [hout, bind_ok]
              obtain ⟨out1, hout1, hout1_val⟩ :=
                vec_insert_at_spec out 0#usize adjusted (by rw [hout_val]; omega) (by simp)
              rw [hout1, bind_ok]
              have hout1_eq : out1.val = adjusted :: ranges.val := by
                rw [hout1_val, hout_val]; simp
              cases merge_use_ok with
              | false =>
                simp only [Bool.false_eq_true, ↓reduceIte]
                obtain ⟨_, out2, hout2, _, hout2_val⟩ :=
                  vec_remove_at_spec out1 0#usize (by rw [hout1_eq]; simp)
                rw [hout2, bind_ok]
                have hout2_eq : out2.val = ranges.val := by
                  rw [hout2_val, hout1_eq]; simp
                exact ⟨false, out2, rfl, by rw [hout2_eq]; exact hranges,
                  by rw [hout2_eq]; exact hrlen, fun _ => hout2_eq, fun h => Bool.noConfusion h⟩
              | true =>
                simp only [↓reduceIte]
                have hout1_deref : (alloc.vec.Vec.deref out1).val = adjusted :: ranges.val := by
                  rw [vec_deref_val, hout1_eq]
                obtain ⟨merged, hmerged, hmerged_sc, hmerged_len, hmerged_cov⟩ :=
                  apply_merge_vec_adj_spec (alloc.vec.Vec.deref out1) m_left m_right
                    (by rw [hout1_deref]; exact hsc_prep) k
                    (by rw [hout1_deref]; exact hk_wa)
                    (by simpa [hout1_deref] using hf_list)
                    (by simpa [hout1_deref] using hs_list)
                rw [hout1_deref] at hmerged_len hmerged_cov
                refine ⟨true, merged, by simp [hmerged], hmerged_sc, by simp at hmerged_len; omega,
                  fun h => Bool.noConfusion h, ?_⟩
                intro _ addr haddr
                apply hmerged_cov addr
                rw [hadj_eq]
                rcases haddr with ⟨r, hr, haddr_r⟩ | hn_a
                · exact ⟨r, List.mem_cons_of_mem _ hr, haddr_r⟩
                · exact ⟨new_req, by simp, hn_a⟩
      · -- `next_range.begin ≤ nre`: adj_end = next_range.begin, coalesce with ranges[0]
        have hge_next_nat : next_range.begin.val ≤ nre.val := by scalar_tac
        simp only [hlt_next, ↓reduceIte, bind_ok] at hplan
        obtain ⟨alen, halen, halen_val⟩ := u64_sub_ok next_range.begin new_req.begin (by omega)
        rw [halen, bind_ok] at hplan
        simp only [ok.injEq, Option.some.injEq] at hplan
        subst hplan
        set adjusted : Range := { new_req with length := alen }
        unfold apply_fixup_add
        cases primary_use_ok with
        | false =>
          simp only [Bool.false_eq_true, ↓reduceIte]
          obtain ⟨v, hv, hv_val⟩ := clone_slice_spec ranges
          rw [hv, bind_ok]
          exact ⟨false, v, rfl, by rw [hv_val]; exact hranges, by rw [hv_val]; exact hrlen,
            fun _ => hv_val, fun h => Bool.noConfusion h⟩
        | true =>
          simp only [↓reduceIte]
          obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
          rw [hout, bind_ok]
          rw [vec_is_empty_ok, bind_ok]
          have hnotempty : ¬ (out.val.length = 0) := by rw [hout_val]; omega
          simp only [hnotempty, decide_false, Bool.false_eq_true, ↓reduceIte]
          have hget0 := vec_index_ok out 0#usize (by rw [hout_val]; simp; exact hpos)
          have hget0_eq : out.val[(0#usize).val]'(by rw [hout_val]; simp; exact hpos) = next_range := by
            simp only [hout_val]; rfl
          rw [hget0, bind_ok, hget0_eq]
          simp only [↓reduceIte]
          obtain ⟨ne, hne, hne_val⟩ := u64_add_ok next_range.begin next_range.length hv_next.2
          rw [hne, bind_ok]
          obtain ⟨mlen, hmlen, hmlen_val⟩ :=
            u64_sub_ok ne adjusted.begin (by dsimp [adjusted]; unfold RangeValid at hv_next; omega)
          rw [hmlen, bind_ok]
          have hmut := vec_index_mut_ok out 0#usize (by rw [hout_val]; simp; exact hpos)
          rw [hmut, bind_ok]
          set m : Range := { adjusted with length := mlen }
          set out1 := out.set 0#usize m
          have hout1_val : out1.val = ranges.val.set 0 m := by rw [vec_set_val, hout_val]; rfl
          have hm_b : m.begin = new_req.begin := rfl
          have hm_e : RangeEnd m = RangeEnd next_range := by
            unfold RangeEnd; dsimp [m, adjusted] at hmlen_val ⊢
            unfold RangeValid at hv_next; omega
          have hvm : RangeValid m := by
            refine ⟨by dsimp [m, adjusted] at hmlen_val ⊢; unfold RangeValid at hv_next; omega, ?_⟩
            rw [hm_e]; exact hv_next.2
          have hsc : SortedCoalesced out1.val := by
            rw [hout1_val]
            apply sortedCoalesced_set_range hranges hpos m hvm
            · intro h0; omega
            · intro h1
              rw [hm_e]
              exact sortedCoalesced_end_lt_begin_of_lt hranges hpos h1 (by omega)
          refine ⟨true, out1, rfl, hsc, by rw [hout1_val, List.length_set]; exact hrlen,
            fun h => Bool.noConfusion h, ?_⟩
          intro _ addr haddr
          rw [hout1_val]
          rcases haddr with ⟨r, hr, haddr_r⟩ | hn_a
          · obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hr
            by_cases hj0 : j = 0
            · subst hj0
              refine ⟨m, ?_, ?_⟩
              · have h0lt : 0 < (ranges.val.set 0 m).length := by simp; exact hpos
                have hmem := List.getElem_mem h0lt
                rwa [List.getElem_set_self] at hmem
              · unfold InRange at haddr_r ⊢; rw [hm_b, hm_e]
                have hr0 : ranges.val[0]'hj = next_range := rfl
                rw [hr0] at haddr_r
                exact ⟨by omega, haddr_r.2⟩
            · refine ⟨ranges.val[j]'hj, ?_, haddr_r⟩
              have hjlt : j < (ranges.val.set 0 m).length := by simp; exact hj
              have hmem := List.getElem_mem hjlt
              rwa [List.getElem_set_ne (by omega)] at hmem
          · refine ⟨m, ?_, ?_⟩
            · have h0lt : 0 < (ranges.val.set 0 m).length := by simp; exact hpos
              have hmem := List.getElem_mem h0lt
              rwa [List.getElem_set_self] at hmem
            · unfold InRange at hn_a ⊢; rw [hm_b, hm_e]; exact ⟨hn_a.1, by omega⟩

private theorem no_merge_pigeonhole_len
    {rs gs : List Range}
    (hrs : SortedCoalesced rs) (hgs : SortedCoalesced gs)
    (hov : ∀ r ∈ rs, ∃ g ∈ gs, RangesOverlap r g)
    (hno_merge : ∀ m (hm : m + 1 < rs.length),
      ∀ g ∈ gs, ¬ (g.begin.val ≤ RangeEnd (rs[m]'(by omega)) ∧
        (rs[m + 1]'hm).begin.val ≤ RangeEnd g)) :
    rs.length ≤ gs.length := by
  have hchoice : ∀ k (hk : k < rs.length), ∃ (j : Nat) (hj : j < gs.length), RangesOverlap (rs[k]'hk) (gs[j]'hj) := by
    intro k hk
    obtain ⟨g, hg, h⟩ := hov (rs[k]'hk) (List.getElem_mem hk)
    obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hg
    exact ⟨j, hj, h⟩
  have hstep : ∀ k (hk : k < rs.length), ∃ (j : Nat) (hj : j < gs.length), k ≤ j ∧ RangesOverlap (rs[k]'hk) (gs[j]'hj) := by
    intro k
    induction k with
    | zero =>
      intro hk
      obtain ⟨j, hj, h⟩ := hchoice 0 hk
      exact ⟨j, hj, Nat.zero_le _, h⟩
    | succ k ih =>
      intro hk
      obtain ⟨j1, hj1, hkj1, hov1⟩ := ih (by omega)
      obtain ⟨j2, hj2, hov2⟩ := hchoice (k + 1) hk
      have hlt_j : j1 < j2 := by
        by_contra hnot
        have hle : j2 ≤ j1 := by omega
        rcases Nat.eq_or_lt_of_le hle with rfl | hlt'
        · apply hno_merge k hk (gs[j2]'hj2) (List.getElem_mem hj2)
          unfold RangesOverlap at hov1 hov2
          exact ⟨by omega, by omega⟩
        · have hsep_g := sortedCoalesced_end_lt_begin_of_lt hgs hj2 hj1 hlt'
          have hsep_r := sortedCoalesced_end_lt_begin_of_lt hrs (show k < rs.length by omega) hk (Nat.lt_succ_self k)
          unfold RangesOverlap RangeEnd at hov1 hov2
          unfold RangeEnd at hsep_g hsep_r
          omega
      exact ⟨j2, hj2, by omega, hov2⟩
  cases hlen : rs.length with
  | zero => exact Nat.zero_le _
  | succ m =>
    obtain ⟨j, hj, hmj, _⟩ := hstep m (by omega)
    omega

private theorem plan_fixup_add_total
    (ranges goal : Slice Range) (new_req : Range) (K : Usize)
    (hranges : SortedCoalesced ranges.val)
    (hgoal : SortedCoalesced goal.val)
    (hnew : RangeValid new_req)
    (hK : 1 ≤ K.val)
    (hrlen : ranges.val.length ≤ K.val)
    (hglen : goal.val.length ≤ K.val)
    (hKcap : K.val + 1 ≤ Usize.max)
    (hgoal_cov_new : ∀ a, InRange new_req a → InRangeList goal.val a)
    (hactive_overlap_goal : ∀ r ∈ ranges.val, ∃ g ∈ goal.val, RangesOverlap r g) :
    ∃ plan, plan_fixup_add ranges goal new_req K = .ok (some plan) := by
  unfold plan_fixup_add
  rw [slice_is_empty_ok, bind_ok]
  by_cases hempty : ranges.val.length = 0
  · simp only [hempty, decide_true, ↓reduceIte]
    exact ⟨_, rfl⟩
  · simp only [hempty, decide_false, Bool.false_eq_true, ↓reduceIte]
    have hpos : 0 < ranges.val.length := by omega
    obtain ⟨nre, hnre, hnre_val⟩ := u64_add_ok new_req.begin new_req.length hnew.2
    rw [hnre, bind_ok]
    obtain ⟨after_idx, hafter, hafter_le, hafter_prev, hafter_gt⟩ :=
      plan_fixup_add_loop_spec ranges new_req.begin ranges.val.length 0#usize
        (by simp) (by simp) (fun k hk => by simp at hk)
    rw [hafter, bind_ok]
    by_cases hgt0 : after_idx > 0#usize
    · have hgt0_nat : 0 < after_idx.val := by scalar_tac
      simp only [hgt0, ↓reduceIte]
      obtain ⟨i, hi, hi_val⟩ := usize_sub_ok after_idx 1#usize (by simp; omega)
      have hi_eq : i.val = after_idx.val - 1 := by simp at hi_val; omega
      have hi_lt : i.val < ranges.val.length := by omega
      rw [hi, bind_ok]
      have hidx_prev := slice_index_ok ranges i hi_lt
      rw [hidx_prev, bind_ok]
      set prev_range := ranges.val[i.val]'hi_lt
      have hv_prev : RangeValid prev_range :=
        sortedCoalesced_allRangesValid hranges prev_range (List.getElem_mem hi_lt)
      obtain ⟨prev_end, hpe, hpe_val⟩ := u64_add_ok prev_range.begin prev_range.length hv_prev.2
      rw [hpe, bind_ok]
      have hprev_beg_le : prev_range.begin.val ≤ new_req.begin.val :=
        hafter_prev i.val (by omega)
      have hprev_beg_u : prev_range.begin <= new_req.begin := by scalar_tac
      simp only [hprev_beg_u, ↓reduceIte]
      by_cases hcov_prev : prev_end >= nre
      · simp only [hcov_prev, ↓reduceIte]
        exact ⟨_, rfl⟩
      · have hnotcov_nat : prev_end.val < nre.val := by scalar_tac
        simp only [hcov_prev, ↓reduceIte]
        by_cases hafter_lt : after_idx < Slice.len ranges
        · have hafter_lt_nat : after_idx.val < ranges.val.length := by
            have := slice_len_val ranges; scalar_tac
          simp only [hafter_lt, ↓reduceIte]
          have hidx_next := slice_index_ok ranges after_idx hafter_lt_nat
          rw [hidx_next, bind_ok]
          set next_range := ranges.val[after_idx.val]'hafter_lt_nat
          have hsep_pn : RangeEnd prev_range < next_range.begin.val :=
            sortedCoalesced_end_lt_begin_of_lt hranges hi_lt hafter_lt_nat (by omega)
          by_cases htouch : next_range.begin <= nre
          · simp only [htouch, ↓reduceIte, bind_ok]
            have hnotle_nat : ¬ (next_range.begin.val ≤ prev_end.val) := by
              unfold RangeEnd at hsep_pn; omega
            obtain ⟨ext_len, hext_len, _⟩ :=
              u64_sub_ok next_range.begin prev_range.begin (by unfold RangeValid at hv_prev; unfold RangeEnd at hsep_pn; omega)
            exact ⟨_, by simp [hnotle_nat, hext_len]; rfl⟩
          · simp only [htouch, ↓reduceIte, bind_ok]
            have hnotle_nat : ¬ (nre.val ≤ prev_end.val) := by omega
            obtain ⟨ext_len, hext_len, _⟩ :=
              u64_sub_ok nre prev_range.begin (by unfold RangeValid at hv_prev; omega)
            exact ⟨_, by simp [hnotle_nat, hext_len]; rfl⟩
        · simp only [hafter_lt, ↓reduceIte, bind_ok]
          have hnotle_nat : ¬ (nre.val ≤ prev_end.val) := by omega
          obtain ⟨ext_len, hext_len, _⟩ :=
            u64_sub_ok nre prev_range.begin (by unfold RangeValid at hv_prev; omega)
          exact ⟨_, by simp [hnotle_nat, hext_len]; rfl⟩
    · have hafter0 : after_idx.val = 0 := by scalar_tac
      simp only [hgt0, ↓reduceIte]
      have hidx0 := slice_index_ok ranges 0#usize (by simp; exact hpos)
      rw [hidx0, bind_ok]
      set next_range := ranges.val[(0#usize).val]'(by simp; exact hpos)
      have hnr_lt0 : new_req.begin.val < next_range.begin.val := by
        simpa [next_range, hafter0] using hafter_gt (by omega : after_idx.val < ranges.val.length)
      by_cases hlt_next : nre < next_range.begin
      · have hlt_next_nat : nre.val < next_range.begin.val := by scalar_tac
        simp only [hlt_next, ↓reduceIte, bind_ok]
        obtain ⟨alen, halen, halen_val⟩ := u64_sub_ok nre new_req.begin (by omega)
        rw [halen, bind_ok]
        have hnoteq : nre ≠ next_range.begin := fun heq => by
          have := congrArg UScalar.val heq; omega
        simp only [hnoteq, ↓reduceIte]
        set adjusted : Range := { new_req with length := alen }
        have hadj_eq : adjusted = new_req := by
          rcases new_req with ⟨nb, nl⟩
          dsimp [adjusted] at *
          have : alen = nl := UScalar.eq_of_val_eq (by omega)
          simp [this]
        by_cases hlt_K : Slice.len ranges < K
        · simp only [hlt_K, ↓reduceIte]
          exact ⟨_, rfl⟩
        · have hge_K_nat : K.val ≤ ranges.val.length := by
            have := slice_len_val ranges; scalar_tac
          simp only [hlt_K, ↓reduceIte]
          obtain ⟨wa0, hwa0, hwa0_val⟩ := clone_slice_spec ranges
          rw [hwa0, bind_ok]
          obtain ⟨wa1, hwa1, hwa1_val⟩ :=
            vec_insert_at_spec wa0 0#usize adjusted (by rw [hwa0_val]; omega) (by simp)
          rw [hwa1, bind_ok]
          have hwa1_eq : wa1.val = adjusted :: ranges.val := by
            rw [hwa1_val, hwa0_val]; simp
          have hwa1_deref : (alloc.vec.Vec.deref wa1).val = adjusted :: ranges.val := by
            rw [vec_deref_val, hwa1_eq]
          have hsc_prep : SortedCoalesced (adjusted :: ranges.val) := by
            cases hr_eq : ranges.val with
            | nil => rw [hr_eq] at hpos; simp at hpos
            | cons r0 tail =>
              have hr0_eq : r0 = next_range := by simp [next_range, hr_eq]
              rw [hadj_eq, hr0_eq]
              refine ⟨hnew, ?_, ?_⟩
              · unfold RangeEnd; omega
              · rw [← hr0_eq, ← hr_eq]; exact hranges
          have hwa1_sd : SortedDisjoint (alloc.vec.Vec.deref wa1).val := by
            rw [hwa1_deref]; exact sortedCoalesced_to_sortedDisjoint hsc_prep
          obtain ⟨om, hom, hom_spec⟩ :=
            SysmemProtectedRanges.Proof.Base.find_best_merge_full_spec (alloc.vec.Vec.deref wa1) goal hwa1_sd
              (sortedCoalesced_allRangesValid hgoal)
          rw [hom, bind_ok]
          cases om with
          | none =>
            exfalso
            have hov_all : ∀ r ∈ adjusted :: ranges.val, ∃ g ∈ goal.val, RangesOverlap r g := by
              intro r hr
              simp only [List.mem_cons] at hr
              rcases hr with rfl | hr_mem
              · rw [hadj_eq]
                obtain ⟨g, hg, hga⟩ := hgoal_cov_new new_req.begin.val
                  ⟨le_refl _, by unfold RangeValid at hnew; unfold RangeEnd; omega⟩
                have hvg := sortedCoalesced_allRangesValid hgoal g hg
                refine ⟨g, hg, hnew.1, hvg.1, ?_, ?_⟩
                · unfold InRange at hga; omega
                · unfold RangeValid at hnew; unfold InRange at hga; unfold RangeEnd; omega
              · exact hactive_overlap_goal r hr_mem
            have hno_merge : ∀ m (hm : m + 1 < (adjusted :: ranges.val).length),
                ∀ g ∈ goal.val, ¬ (g.begin.val ≤ RangeEnd ((adjusted :: ranges.val)[m]'(by omega)) ∧
                  ((adjusted :: ranges.val)[m + 1]'hm).begin.val ≤ RangeEnd g) := by
              intro m hm g hg
              have hm' : m + 1 < (alloc.vec.Vec.deref wa1).val.length := by rw [hwa1_deref]; exact hm
              have hsep := sortedCoalesced_end_lt_begin_of_lt hsc_prep
                (show m < (adjusted :: ranges.val).length by omega) hm (Nat.lt_succ_self m)
              have hsep' : RangeEnd ((alloc.vec.Vec.deref wa1).val[m]'(by omega)) <
                  ((alloc.vec.Vec.deref wa1).val[m + 1]'hm').begin.val := by
                simpa [hwa1_deref] using hsep
              simpa [hwa1_deref] using hom_spec m hm' hsep' g hg
            have hlen_le := no_merge_pigeonhole_len hsc_prep hgoal hov_all hno_merge
            simp at hlen_le
            omega
          | some _ =>
            exact ⟨_, rfl⟩
      · simp only [hlt_next, ↓reduceIte, bind_ok]
        obtain ⟨alen, halen, _⟩ := u64_sub_ok next_range.begin new_req.begin (by omega)
        rw [halen, bind_ok]
        exact ⟨_, by simp; rfl⟩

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
  obtain ⟨plan, hplan⟩ := plan_fixup_add_total ranges goal new_req K
    hranges hgoal hnew hK hrlen hglen hKcap hgoal_cov_new hactive_overlap_goal
  exact ⟨plan, hplan, fixup_add_apply_spec ranges goal new_req K plan primary_use_ok merge_use_ok
    hranges hgoal hnew hK hrlen hKcap hno_overshoot hplan⟩

-- ============================================================================
-- 6. Theorem 21: `fixup_delete_spec`
-- ============================================================================

-- 6a. Strong endpoint specifications for `find_range_to_shorten` and `find_best_split`

private theorem overlap_span_loop_endpoints
    (old_r : Range) (new_ranges : Slice Range)
    (hold : RangeValid old_r) (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (span : Option (Std.U64 × Std.U64)) (i : Std.Usize) (hi : i.val ≤ new_ranges.val.length),
      new_ranges.val.length - i.val = fuel →
      (match span with
       | none => ∀ k (hk : k < i.val), ¬ RangesOverlap old_r (new_ranges.val[k]'(by omega))
       | some (mb, me) =>
           (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ g.begin = mb) ∧
           (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ RangeEnd g = me.val) ∧
           (∀ k (hk : k < i.val), RangesOverlap old_r (new_ranges.val[k]'(by omega)) →
             mb.val ≤ (new_ranges.val[k]'(by omega)).begin.val ∧
             RangeEnd (new_ranges.val[k]'(by omega)) ≤ me.val)) →
      ∃ res, overlap_span_loop old_r new_ranges span i = ok res ∧
        match res with
        | none => ∀ nr ∈ new_ranges.val, ¬ RangesOverlap old_r nr
        | some (mb, me) =>
            (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ g.begin = mb) ∧
            (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ RangeEnd g = me.val) ∧
            (∀ nr ∈ new_ranges.val, RangesOverlap old_r nr →
              mb.val ≤ nr.begin.val ∧ RangeEnd nr ≤ me.val) := by
  intro fuel
  induction fuel with
  | zero =>
    intro span i hi hfuel hinv
    have hi_eq : i.val = new_ranges.val.length := by omega
    have hnotlt : ¬ (i < Slice.len new_ranges) := by
      have := slice_len_val new_ranges; scalar_tac
    have hbody : overlap_span_loop.body old_r new_ranges span i = ok (.done span) := by
      unfold overlap_span_loop.body; simp [hnotlt]
    refine ⟨span, ?_, ?_⟩
    · unfold overlap_span_loop; exact loop_done _ (span, i) _ hbody
    · cases span with
      | none =>
        intro nr hnr
        obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hnr
        exact hinv k (by omega)
      | some p =>
        rcases p with ⟨mb, me⟩
        rcases hinv with ⟨h1, h2, h3⟩
        refine ⟨h1, h2, ?_⟩
        intro nr hnr hov
        obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hnr
        exact h3 k (by omega) hov
  | succ fuel ih =>
    intro span i hi hfuel hinv
    have hlt : i.val < new_ranges.val.length := by omega
    have hlt_u : i < Slice.len new_ranges := by
      have := slice_len_val new_ranges; scalar_tac
    have hidx := slice_index_ok new_ranges i hlt
    set nr := new_ranges.val[i.val]'hlt
    have hvnr : RangeValid nr := hnew nr (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := is_overlap_spec old_r nr hold hvnr
    have hmax := slice_length_le_max new_ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi2_nat : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
    cases b with
    | false =>
      have hno_i : ¬ RangesOverlap old_r nr := fun hov => Bool.noConfusion (hb_iff.mpr hov)
      have hbody : overlap_span_loop.body old_r new_ranges span i = ok (.cont (span, i2)) := by
        unfold overlap_span_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      obtain ⟨res, hres, hspec⟩ := ih span i2 (by omega) (by omega) (by
        cases span with
        | none =>
          intro k hk
          by_cases hki : k < i.val
          · exact hinv k hki
          · have : k = i.val := by omega
            subst this; exact hno_i
        | some p =>
          rcases p with ⟨mb, me⟩
          rcases hinv with ⟨h1, h2, h3⟩
          refine ⟨h1, h2, ?_⟩
          intro k hk hov
          by_cases hki : k < i.val
          · exact h3 k hki hov
          · have : k = i.val := by omega
            subst this; exact False.elim (hno_i hov))
      refine ⟨res, ?_, hspec⟩
      unfold overlap_span_loop at hres ⊢
      rw [loop_cont _ (span, i) (span, i2) hbody]; exact hres
    | true =>
      have hov_i : RangesOverlap old_r nr := hb_iff.mp rfl
      obtain ⟨nr_end, hne, hne_val⟩ := u64_add_ok nr.begin nr.length hvnr.2
      have hstep : ∃ span1,
          overlap_span_loop.body old_r new_ranges span i = ok (.cont (span1, i2)) ∧
          match span1 with
          | none => False
          | some (mb, me) =>
              (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ g.begin = mb) ∧
              (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ RangeEnd g = me.val) ∧
              (∀ k (hk : k < i2.val), RangesOverlap old_r (new_ranges.val[k]'(by omega)) →
                mb.val ≤ (new_ranges.val[k]'(by omega)).begin.val ∧
                RangeEnd (new_ranges.val[k]'(by omega)) ≤ me.val) := by
        cases span with
        | none =>
          refine ⟨some (nr.begin, nr_end), ?_,
            ⟨nr, List.getElem_mem hlt, hov_i, rfl⟩,
            ⟨nr, List.getElem_mem hlt, hov_i, by unfold RangeEnd; omega⟩, ?_⟩
          · unfold overlap_span_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, hne, hi2]
            simp [bind_ok]
          · intro k hk hov
            by_cases hki : k < i.val
            · exact False.elim (hinv k hki hov)
            · have : k = i.val := by omega
              subst this
              change nr.begin.val ≤ nr.begin.val ∧ RangeEnd nr ≤ nr_end.val
              unfold RangeEnd; exact ⟨le_refl _, by omega⟩
        | some p =>
          rcases p with ⟨cm, cx⟩
          rcases hinv with ⟨h1, h2, h3⟩
          set nm := if nr.begin < cm then nr.begin else cm
          set nx := if nr_end > cx then nr_end else cx
          refine ⟨some (nm, nx), ?_, ?_, ?_, ?_⟩
          · unfold overlap_span_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, hne, hi2]
            by_cases h1c : nr.begin < cm <;> by_cases h2c : nr_end > cx
            · have h1n : nr.begin.val < cm.val := by scalar_tac
              have h2n : cx.val < nr_end.val := by scalar_tac
              simp [nm, nx, h1c, h2c, h1n, h2n]
            · have h1n : nr.begin.val < cm.val := by scalar_tac
              have h2n : ¬ (cx.val < nr_end.val) := by scalar_tac
              simp [nm, nx, h1c, h2c, h1n, h2n]
            · have h1n : ¬ (nr.begin.val < cm.val) := by scalar_tac
              have h2n : cx.val < nr_end.val := by scalar_tac
              simp [nm, nx, h1c, h2c, h1n, h2n]
            · have h1n : ¬ (nr.begin.val < cm.val) := by scalar_tac
              have h2n : ¬ (cx.val < nr_end.val) := by scalar_tac
              simp [nm, nx, h1c, h2c, h1n, h2n]
          · by_cases h : nr.begin < cm
            · simp only [nm, h, ↓reduceIte]; exact ⟨nr, List.getElem_mem hlt, hov_i, rfl⟩
            · simp only [nm, h, ↓reduceIte]; exact h1
          · by_cases h : nr_end > cx
            · simp only [nx, h, ↓reduceIte]
              exact ⟨nr, List.getElem_mem hlt, hov_i, by unfold RangeEnd; omega⟩
            · simp only [nx, h, ↓reduceIte]; exact h2
          · intro k hk hov
            have hnm_le_nr : nm.val ≤ nr.begin.val := by
              by_cases h : nr.begin < cm
              · simp [nm, h]
              · simp only [nm, h, ↓reduceIte]; scalar_tac
            have hnm_le_cm : nm.val ≤ cm.val := by
              by_cases h : nr.begin < cm
              · simp only [nm, h, ↓reduceIte]; scalar_tac
              · simp [nm, h]
            have hnr_le_nx : nr_end.val ≤ nx.val := by
              by_cases h : nr_end > cx
              · simp [nx, h]
              · simp only [nx, h, ↓reduceIte]; scalar_tac
            have hcx_le_nx : cx.val ≤ nx.val := by
              by_cases h : nr_end > cx
              · simp only [nx, h, ↓reduceIte]; scalar_tac
              · simp [nx, h]
            by_cases hki : k < i.val
            · have ⟨ha, hb_le⟩ := h3 k hki hov
              exact ⟨by omega, by omega⟩
            · have : k = i.val := by omega
              subst this
              change nm.val ≤ nr.begin.val ∧ RangeEnd nr ≤ nx.val
              unfold RangeEnd; exact ⟨hnm_le_nr, by omega⟩
      obtain ⟨span1, hbody, hinv1⟩ := hstep
      obtain ⟨res, hres, hspec⟩ := ih span1 i2 (by omega) (by omega) (by
        cases span1 with | none => exact False.elim hinv1 | some _ => exact hinv1)
      refine ⟨res, ?_, hspec⟩
      unfold overlap_span_loop at hres ⊢
      rw [loop_cont _ (span, i) (span1, i2) hbody]; exact hres

private theorem overlap_span_endpoints
    (old_r : Range) (new_ranges : Slice Range)
    (hold : RangeValid old_r) (hnew : AllRangesValid new_ranges.val) :
    ∃ res, overlap_span old_r new_ranges = ok res ∧
      match res with
      | none => ∀ nr ∈ new_ranges.val, ¬ RangesOverlap old_r nr
      | some (mb, me) =>
          (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ g.begin = mb) ∧
          (∃ g ∈ new_ranges.val, RangesOverlap old_r g ∧ RangeEnd g = me.val) ∧
          (∀ nr ∈ new_ranges.val, RangesOverlap old_r nr →
            mb.val ≤ nr.begin.val ∧ RangeEnd nr ≤ me.val) := by
  unfold overlap_span
  exact overlap_span_loop_endpoints old_r new_ranges hold hnew
    new_ranges.val.length none 0#usize (by simp) (by simp) (fun k hk => by simp at hk)

private theorem find_range_to_shorten_loop_endpoints
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      ∃ res, find_range_to_shorten_loop old_ranges new_ranges i = ok res ∧
        match res with
        | none => True
        | some (old_r, new_r) =>
            old_r ∈ old_ranges.val ∧
            RangeValid new_r ∧
            old_r.begin.val ≤ new_r.begin.val ∧
            RangeEnd new_r ≤ RangeEnd old_r ∧
            ((old_r.begin.val < new_r.begin.val ∧ RangeEnd new_r = RangeEnd old_r ∧
              ¬ InRangeList new_ranges.val old_r.begin.val ∧
              InRangeList new_ranges.val new_r.begin.val) ∨
             (new_r.begin = old_r.begin ∧ RangeEnd new_r < RangeEnd old_r ∧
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
    refine ⟨none, ?_, trivial⟩
    unfold find_range_to_shorten_loop; exact loop_done _ i _ hbody
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < old_ranges.val.length := by omega
    have hlt_u : i < Slice.len old_ranges := by
      have := slice_len_val old_ranges; scalar_tac
    have hidx := slice_index_ok old_ranges i hlt
    set old_r := old_ranges.val[i.val]'hlt
    have hv_old : RangeValid old_r := hold old_r (List.getElem_mem hlt)
    obtain ⟨old_end, hoe, hoe_val⟩ := u64_add_ok old_r.begin old_r.length hv_old.2
    obtain ⟨osp, hosp, hosp_spec⟩ := overlap_span_endpoints old_r new_ranges hv_old hnew
    have hmax := slice_length_le_max old_ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi2_nat : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
    cases osp with
    | none =>
      have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i = ok (.cont i2) := by
        unfold find_range_to_shorten_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hoe, hosp, hi2]
      obtain ⟨res, hres, hspec⟩ := ih i2 (by omega) (by omega)
      refine ⟨res, ?_, hspec⟩
      unfold find_range_to_shorten_loop at hres ⊢
      rw [loop_cont _ i i2 hbody]; exact hres
    | some p =>
      rcases p with ⟨mb, me⟩
      rcases hosp_spec with ⟨⟨g_min, hg_min_mem, hg_min_ov, hg_min_b⟩,
        ⟨g_max, hg_max_mem, hg_max_ov, hg_max_e⟩, hspan_all⟩
      have hv_gmin : RangeValid g_min := hnew g_min hg_min_mem
      have hv_gmax : RangeValid g_max := hnew g_max hg_max_mem
      -- Helper for the right-shorten branch
      have hright_branch : ∀ (hnot_left : ¬ (mb > old_r.begin ∧ mb < old_end)),
          ∃ res,
            (if me < old_end then
               if me > old_r.begin then do
                 let i2 ← me - old_r.begin
                 ok (ControlFlow.done (some (old_r, { old_r with length := i2 })))
               else do let i2 ← i + 1#usize; ok (ControlFlow.cont i2)
             else do let i2 ← i + 1#usize; ok (ControlFlow.cont i2)) = ok res ∧
            match res with
            | .cont j => j = i2
            | .done (some (o, n)) =>
                o ∈ old_ranges.val ∧ RangeValid n ∧
                o.begin.val ≤ n.begin.val ∧ RangeEnd n ≤ RangeEnd o ∧
                (n.begin = o.begin ∧ RangeEnd n < RangeEnd o ∧
                 ¬ InRangeList new_ranges.val (RangeEnd o - 1) ∧
                 InRangeList new_ranges.val (RangeEnd n - 1))
            | .done none => False := by
        intro _
        by_cases hme1 : me < old_end
        · have hme1_nat : me.val < old_end.val := by scalar_tac
          by_cases hme2 : me > old_r.begin
          · have hme2_nat : old_r.begin.val < me.val := by scalar_tac
            obtain ⟨nl, hnl, hnl_val⟩ := u64_sub_ok me old_r.begin (by omega)
            set new_r : Range := { old_r with length := nl }
            have hne_end : RangeEnd new_r = me.val := by unfold RangeEnd new_r; dsimp; omega
            refine ⟨.done (some (old_r, new_r)), by simp [hme1, hme2, hnl, new_r],
              List.getElem_mem hlt,
              ⟨by dsimp [new_r]; omega, by rw [hne_end]; exact u64_val_le_max me⟩,
              le_refl _, by rw [hne_end]; unfold RangeEnd; omega,
              rfl, by rw [hne_end]; unfold RangeEnd; omega, ?_, ?_⟩
            · intro ⟨g, hg, haddr⟩
              have hov : RangesOverlap old_r g :=
                inRange_overlap ⟨by have := hv_old.1; unfold RangeEnd; omega,
                  by have := hv_old.1; unfold RangeEnd; omega⟩ haddr
              have hle := (hspan_all g hg hov).2
              unfold InRange at haddr; unfold RangeEnd at haddr hle; omega
            · refine ⟨g_max, hg_max_mem, ?_⟩
              unfold InRange; rw [hne_end, ← hg_max_e]
              unfold RangeValid at hv_gmax; unfold RangeEnd at hv_gmax ⊢; omega
          · exact ⟨.cont i2, by simp [hme1, hme2, hi2], rfl⟩
        · exact ⟨.cont i2, by simp [hme1, hi2], rfl⟩
      by_cases hmb1 : mb > old_r.begin
      · have hmb1_nat : old_r.begin.val < mb.val := by scalar_tac
        by_cases hmb2 : mb < old_end
        · have hmb2_nat : mb.val < old_end.val := by scalar_tac
          obtain ⟨nl, hnl, hnl_val⟩ := u64_sub_ok old_end mb (by omega)
          set new_r : Range := { begin := mb, length := nl }
          have hne_end : RangeEnd new_r = RangeEnd old_r := by
            unfold RangeEnd new_r; dsimp; omega
          have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i =
              ok (.done (some (old_r, new_r))) := by
            unfold find_range_to_shorten_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hoe, hosp]
            change (if mb > old_r.begin then
              if mb < old_end then do let i2 ← old_end - mb; ok (ControlFlow.done (some (old_r, ({ begin := mb, length := i2 } : Range))))
              else _ else _) = _
            simp [hmb1, hmb2, hnl, new_r]
          refine ⟨some (old_r, new_r), ?_, List.getElem_mem hlt,
            ⟨by dsimp [new_r]; omega, by rw [hne_end]; exact hv_old.2⟩,
            by dsimp [new_r]; omega, by rw [hne_end], Or.inl ⟨hmb1_nat, hne_end, ?_, ?_⟩⟩
          · unfold find_range_to_shorten_loop; exact loop_done _ i _ hbody
          · intro ⟨g, hg, haddr⟩
            have hov : RangesOverlap old_r g :=
              inRange_overlap ⟨le_refl _, by unfold RangeValid at hv_old; unfold RangeEnd; omega⟩ haddr
            have hle := (hspan_all g hg hov).1
            unfold InRange at haddr; omega
          · refine ⟨g_min, hg_min_mem, ?_⟩
            unfold InRange RangeEnd; dsimp [new_r]; rw [hg_min_b]
            unfold RangeValid at hv_gmin; exact ⟨le_refl _, by omega⟩
        · obtain ⟨cf, hcf, hcf_spec⟩ := hright_branch (fun h => hmb2 h.2)
          have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i = ok cf := by
            unfold find_range_to_shorten_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hoe, hosp]
            change (if mb > old_r.begin then if mb < old_end then _ else _ else _) = _
            simp only [hmb1, hmb2, ↓reduceIte]
            exact hcf
          cases cf with
          | cont j =>
            subst hcf_spec
            obtain ⟨res, hres, hspec⟩ := ih j (by omega) (by omega)
            refine ⟨res, ?_, hspec⟩
            unfold find_range_to_shorten_loop at hres ⊢
            rw [loop_cont _ i j hbody]; exact hres
          | done r =>
            cases r with
            | none => exact False.elim hcf_spec
            | some q =>
              rcases q with ⟨o, n⟩
              rcases hcf_spec with ⟨h1, h2, h3, h4, h5⟩
              refine ⟨some (o, n), ?_, h1, h2, h3, h4, Or.inr h5⟩
              unfold find_range_to_shorten_loop; exact loop_done _ i _ hbody
      · obtain ⟨cf, hcf, hcf_spec⟩ := hright_branch (fun h => hmb1 h.1)
        have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i = ok cf := by
          unfold find_range_to_shorten_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hoe, hosp]
          change (if mb > old_r.begin then _ else _) = _
          simp only [hmb1, ↓reduceIte]
          exact hcf
        cases cf with
        | cont j =>
          subst hcf_spec
          obtain ⟨res, hres, hspec⟩ := ih j (by omega) (by omega)
          refine ⟨res, ?_, hspec⟩
          unfold find_range_to_shorten_loop at hres ⊢
          rw [loop_cont _ i j hbody]; exact hres
        | done r =>
          cases r with
          | none => exact False.elim hcf_spec
          | some q =>
            rcases q with ⟨o, n⟩
            rcases hcf_spec with ⟨h1, h2, h3, h4, h5⟩
            refine ⟨some (o, n), ?_, h1, h2, h3, h4, Or.inr h5⟩
            unfold find_range_to_shorten_loop; exact loop_done _ i _ hbody

private theorem find_range_to_shorten_endpoints
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_range_to_shorten old_ranges new_ranges = ok res ∧
      match res with
      | none => True
      | some (old_r, new_r) =>
          old_r ∈ old_ranges.val ∧
          RangeValid new_r ∧
          old_r.begin.val ≤ new_r.begin.val ∧
          RangeEnd new_r ≤ RangeEnd old_r ∧
          ((old_r.begin.val < new_r.begin.val ∧ RangeEnd new_r = RangeEnd old_r ∧
            ¬ InRangeList new_ranges.val old_r.begin.val ∧
            InRangeList new_ranges.val new_r.begin.val) ∨
           (new_r.begin = old_r.begin ∧ RangeEnd new_r < RangeEnd old_r ∧
            ¬ InRangeList new_ranges.val (RangeEnd old_r - 1) ∧
            InRangeList new_ranges.val (RangeEnd new_r - 1))) := by
  unfold find_range_to_shorten
  exact find_range_to_shorten_loop_endpoints old_ranges new_ranges hold hnew
    old_ranges.val.length 0#usize (by simp) (by simp)

private def GapEndpointsOk (old_r : Range) (new_ranges : List Range) (gap : Range) : Prop :=
  RangeValid gap ∧
  old_r.begin.val < gap.begin.val ∧
  RangeEnd gap < RangeEnd old_r ∧
  (∃ g₁ ∈ new_ranges, RangeEnd g₁ = gap.begin.val) ∧
  (∃ g₂ ∈ new_ranges, g₂.begin.val = RangeEnd gap)

private theorem step_interior_gap_endpoints
    (old_r : Range) (new_ranges : List Range)
    (old_end : Std.U64) (old_interior : Range) (state : GapScanState) (nr : Range)
    (hoe : old_end.val = RangeEnd old_r)
    (hint_b : old_interior.begin.val = old_r.begin.val + 1)
    (hint_e : RangeEnd old_interior = old_end.val - 1)
    (hint_no : RangeNoOverflow old_interior)
    (hnr_mem : nr ∈ new_ranges) (hvnr : RangeValid nr)
    (hpe : match state.prev_end with
           | none => True
           | some pe => pe = old_end ∨ ∃ g ∈ new_ranges, RangeEnd g = pe.val)
    (hbest : match state.best with
             | none => True
             | some gap => GapEndpointsOk old_r new_ranges gap) :
    ∃ state1, step_interior_gap state old_end old_interior nr = ok state1 ∧
      (match state1.prev_end with
       | none => True
       | some pe => pe = old_end ∨ ∃ g ∈ new_ranges, RangeEnd g = pe.val) ∧
      (match state1.best with
       | none => True
       | some gap => GapEndpointsOk old_r new_ranges gap) := by
  obtain ⟨nr_end, hne, hne_val⟩ := u64_add_ok nr.begin nr.length hvnr.2
  have hfinish : ∀ (best1 : Option Range),
      (match best1 with | none => True | some gap => GapEndpointsOk old_r new_ranges gap) →
      ∃ state1,
        (do
          let nr_end ← nr.begin + nr.length
          if nr_end <= old_end then ok ({ best := best1, prev_end := some nr_end } : GapScanState)
          else ok ({ best := best1, prev_end := some old_end } : GapScanState)) = ok state1 ∧
        (match state1.prev_end with
         | none => True
         | some pe => pe = old_end ∨ ∃ g ∈ new_ranges, RangeEnd g = pe.val) ∧
        (match state1.best with
         | none => True
         | some gap => GapEndpointsOk old_r new_ranges gap) := by
    intro best1 hbest1_ok
    rw [hne, bind_ok]
    by_cases hle : nr_end <= old_end
    · simp only [hle, ↓reduceIte]
      exact ⟨{ best := best1, prev_end := some nr_end }, rfl,
        Or.inr ⟨nr, hnr_mem, by unfold RangeEnd; omega⟩, hbest1_ok⟩
    · simp only [hle, ↓reduceIte]
      exact ⟨{ best := best1, prev_end := some old_end }, rfl, Or.inl rfl, hbest1_ok⟩
  unfold step_interior_gap
  cases hst : state.prev_end with
  | none =>
    simp only [bind_ok]
    exact hfinish state.best hbest
  | some pe =>
    rw [hst] at hpe
    by_cases hlt : pe < nr.begin
    · have hlt_nat : pe.val < nr.begin.val := by scalar_tac
      obtain ⟨gl, hgl, hgl_val⟩ := u64_sub_ok nr.begin pe (by omega)
      set gap : Range := { begin := pe, length := gl }
      have hgap_end : RangeEnd gap = nr.begin.val := by unfold RangeEnd gap; dsimp; omega
      have hgap_no : RangeNoOverflow gap := by
        unfold RangeNoOverflow; rw [hgap_end]; exact u64_val_le_max nr.begin
      obtain ⟨bc, hbc, hbc_iff⟩ := is_covered_by_spec gap old_interior hgap_no hint_no
      dsimp only [gap] at hbc
      cases bc with
      | false =>
        simp only [hlt, ↓reduceIte, hgl, bind_ok, hbc, Bool.false_eq_true]
        exact hfinish state.best hbest
      | true =>
        have ⟨hc1, hc2⟩ := hbc_iff.mp rfl
        have hpe_ne : pe ≠ old_end := fun heq => by
          have := congrArg UScalar.val heq; omega
        have hg1 : ∃ g ∈ new_ranges, RangeEnd g = pe.val := by
          rcases hpe with heq | hex
          · exact False.elim (hpe_ne heq)
          · exact hex
        have hgap_ok : GapEndpointsOk old_r new_ranges gap :=
          ⟨⟨by dsimp [gap]; omega, hgap_no⟩, by dsimp [gap] at hc1 ⊢; omega, by omega,
           hg1, ⟨nr, hnr_mem, by rw [hgap_end]⟩⟩
        cases hsb : state.best with
        | none =>
          have hfin := hfinish (some gap) hgap_ok
          simp only [hlt, ↓reduceIte, hgl, bind_ok, hbc]
          simpa [gap] using hfin
        | some bg =>
          by_cases htake : gl > bg.length
          · have htake_nat : bg.length.val < gl.val := by scalar_tac
            have hfin := hfinish (some gap) hgap_ok
            simp only [hlt, ↓reduceIte, hgl, bind_ok, hbc]
            simpa [htake_nat, gap] using hfin
          · have htake_nat : ¬ (bg.length.val < gl.val) := by scalar_tac
            have hfin := hfinish (some bg) (by rw [hsb] at hbest; exact hbest)
            simp only [hlt, ↓reduceIte, hgl, bind_ok, hbc]
            simpa [htake_nat] using hfin
    · simp only [hlt, ↓reduceIte, bind_ok]
      exact hfinish state.best hbest

private theorem best_interior_gap_for_loop_endpoints
    (old_r : Range) (new_ranges : Slice Range)
    (old_end : Std.U64) (old_interior : Range)
    (hv_old : RangeValid old_r) (hnew : AllRangesValid new_ranges.val)
    (hoe : old_end.val = RangeEnd old_r)
    (hint_b : old_interior.begin.val = old_r.begin.val + 1)
    (hint_e : RangeEnd old_interior = old_end.val - 1)
    (hint_no : RangeNoOverflow old_interior) :
    ∀ (fuel : Nat) (state : GapScanState) (i : Std.Usize),
      i.val ≤ new_ranges.val.length →
      new_ranges.val.length - i.val = fuel →
      (match state.prev_end with
       | none => True
       | some pe => pe = old_end ∨ ∃ g ∈ new_ranges.val, RangeEnd g = pe.val) →
      (match state.best with
       | none => True
       | some gap => GapEndpointsOk old_r new_ranges.val gap) →
      ∃ state',
        best_interior_gap_for_loop old_r.begin old_r.length new_ranges old_end
          old_interior.begin old_interior.length state i = ok state' ∧
        (match state'.best with
         | none => True
         | some gap => GapEndpointsOk old_r new_ranges.val gap) := by
  intro fuel
  induction fuel with
  | zero =>
    intro state i hi hfuel _ hbest
    have hnotlt : ¬ (i < Slice.len new_ranges) := by
      have := slice_len_val new_ranges; scalar_tac
    have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length new_ranges old_end
        old_interior.begin old_interior.length state i = ok (.done state) := by
      unfold best_interior_gap_for_loop.body; simp [hnotlt]
    refine ⟨state, ?_, hbest⟩
    unfold best_interior_gap_for_loop; exact loop_done _ (state, i) _ hbody
  | succ fuel ih =>
    intro state i hi hfuel hpe hbest
    have hlt : i.val < new_ranges.val.length := by omega
    have hlt_u : i < Slice.len new_ranges := by
      have := slice_len_val new_ranges; scalar_tac
    have hidx := slice_index_ok new_ranges i hlt
    set nr := new_ranges.val[i.val]'hlt
    have hvnr : RangeValid nr := hnew nr (List.getElem_mem hlt)
    have hr_mk : ({ begin := old_r.begin, length := old_r.length } : Range) = old_r := rfl
    have hint_mk : ({ begin := old_interior.begin, length := old_interior.length } : Range) = old_interior := rfl
    obtain ⟨b, hb, _⟩ := is_overlap_spec old_r nr hv_old hvnr
    have hmax := slice_length_le_max new_ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi2_nat : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
    cases b with
    | false =>
      have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length new_ranges old_end
          old_interior.begin old_interior.length state i = ok (.cont (state, i2)) := by
        unfold best_interior_gap_for_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      obtain ⟨state', hs', hspec⟩ := ih state i2 (by omega) (by omega) hpe hbest
      refine ⟨state', ?_, hspec⟩
      unfold best_interior_gap_for_loop at hs' ⊢
      rw [loop_cont _ (state, i) (state, i2) hbody]; exact hs'
    | true =>
      obtain ⟨state1, hst1, hpe1, hbest1⟩ :=
        step_interior_gap_endpoints old_r new_ranges.val old_end old_interior state nr
          hoe hint_b hint_e hint_no (List.getElem_mem hlt) hvnr hpe hbest
      have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length new_ranges old_end
          old_interior.begin old_interior.length state i = ok (.cont (state1, i2)) := by
        unfold best_interior_gap_for_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, hst1, hi2]
      obtain ⟨state', hs', hspec⟩ := ih state1 i2 (by omega) (by omega) hpe1 hbest1
      refine ⟨state', ?_, hspec⟩
      unfold best_interior_gap_for_loop at hs' ⊢
      rw [loop_cont _ (state, i) (state1, i2) hbody]; exact hs'

private theorem best_interior_gap_for_endpoints
    (old_r : Range) (new_ranges : Slice Range)
    (hv_old : RangeValid old_r) (hnew : AllRangesValid new_ranges.val) :
    ∃ res, best_interior_gap_for old_r new_ranges = ok res ∧
      match res with
      | none => True
      | some gap => GapEndpointsOk old_r new_ranges.val gap := by
  unfold best_interior_gap_for
  by_cases hle2 : old_r.length <= 2#u64
  · simp only [hle2, ↓reduceIte]; exact ⟨none, rfl, trivial⟩
  · have hgt2 : 2 < old_r.length.val := by scalar_tac
    simp only [hle2, ↓reduceIte]
    obtain ⟨old_end, hoe, hoe_val⟩ := u64_add_ok old_r.begin old_r.length hv_old.2
    rw [hoe, bind_ok]
    obtain ⟨ib, hib, hib_val⟩ := u64_add_ok old_r.begin 1#u64 (by have := hv_old.2; unfold RangeEnd at this; simp; omega)
    rw [hib, bind_ok]
    obtain ⟨il, hil, hil_val⟩ := u64_sub_ok old_r.length 2#u64 (by simp; omega)
    rw [hil, bind_ok]
    set old_interior : Range := { begin := ib, length := il }
    have hint_b : old_interior.begin.val = old_r.begin.val + 1 := by dsimp [old_interior]; simp at hib_val; exact hib_val
    have hint_e : RangeEnd old_interior = old_end.val - 1 := by
      unfold RangeEnd old_interior; dsimp; simp at hib_val hil_val; omega
    have hint_no : RangeNoOverflow old_interior := by
      unfold RangeNoOverflow; rw [hint_e]; have := u64_val_le_max old_end; omega
    obtain ⟨st, hst, hst_spec⟩ :=
      best_interior_gap_for_loop_endpoints old_r new_ranges old_end old_interior hv_old hnew
        hoe_val hint_b hint_e hint_no new_ranges.val.length { best := none, prev_end := none }
        0#usize (by simp) (by simp) trivial trivial
    rw [hst, bind_ok]
    exact ⟨st.best, rfl, hst_spec⟩

private theorem find_best_split_loop_endpoints
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (best : Option (Range × Range)) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      (match best with
       | none => True
       | some (old_r, gap) => old_r ∈ old_ranges.val ∧ GapEndpointsOk old_r new_ranges.val gap) →
      ∃ res, find_best_split_loop old_ranges new_ranges best i = ok res ∧
        match res with
        | none => True
        | some (old_r, gap) => old_r ∈ old_ranges.val ∧ GapEndpointsOk old_r new_ranges.val gap := by
  intro fuel
  induction fuel with
  | zero =>
    intro best i hi hfuel hbest
    have hnotlt : ¬ (i < Slice.len old_ranges) := by
      have := slice_len_val old_ranges; scalar_tac
    have hbody : find_best_split_loop.body old_ranges new_ranges best i = ok (.done best) := by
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
    have hv_old : RangeValid old_r := hold old_r (List.getElem_mem hlt)
    obtain ⟨og, hog, hog_spec⟩ := best_interior_gap_for_endpoints old_r new_ranges hv_old hnew
    have hmax := slice_length_le_max old_ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi2_nat : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
    cases og with
    | none =>
      have hbody : find_best_split_loop.body old_ranges new_ranges best i = ok (.cont (best, i2)) := by
        unfold find_best_split_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hog, hi2]
      obtain ⟨res, hres, hspec⟩ := ih best i2 (by omega) (by omega) hbest
      refine ⟨res, ?_, hspec⟩
      unfold find_best_split_loop at hres ⊢
      rw [loop_cont _ (best, i) (best, i2) hbody]; exact hres
    | some gap =>
      have hstep : ∃ best1,
          find_best_split_loop.body old_ranges new_ranges best i = ok (.cont (best1, i2)) ∧
          (match best1 with
           | none => True
           | some (o, g) => o ∈ old_ranges.val ∧ GapEndpointsOk o new_ranges.val g) := by
        cases best with
        | none =>
          refine ⟨some (old_r, gap), ?_, List.getElem_mem hlt, hog_spec⟩
          unfold find_best_split_loop.body
          simp [hlt_u, hidx, hog, hi2]
        | some p =>
          rcases p with ⟨bo, bg⟩
          by_cases htake : gap.length > bg.length
          · have htake_nat : bg.length.val < gap.length.val := by scalar_tac
            refine ⟨some (old_r, gap), ?_, List.getElem_mem hlt, hog_spec⟩
            unfold find_best_split_loop.body
            simp [hlt_u, hidx, hog, htake_nat, hi2]
          · have htake_nat : ¬ (bg.length.val < gap.length.val) := by scalar_tac
            refine ⟨some (bo, bg), ?_, hbest⟩
            unfold find_best_split_loop.body
            simp [hlt_u, hidx, hog, htake_nat, hi2]
      obtain ⟨best1, hbody, hbest1⟩ := hstep
      obtain ⟨res, hres, hspec⟩ := ih best1 i2 (by omega) (by omega) hbest1
      refine ⟨res, ?_, hspec⟩
      unfold find_best_split_loop at hres ⊢
      rw [loop_cont _ (best, i) (best1, i2) hbody]; exact hres

private theorem find_best_split_endpoints
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_best_split old_ranges new_ranges = ok res ∧
      match res with
      | none => True
      | some (old_r, gap) => old_r ∈ old_ranges.val ∧ GapEndpointsOk old_r new_ranges.val gap := by
  unfold find_best_split
  exact find_best_split_loop_endpoints old_ranges new_ranges hold hnew
    old_ranges.val.length none 0#usize (by simp) (by simp) trivial

-- 6b. Linear potential function for `plan_next_step_no_use`

private def inRangeB (r : Range) (addr : Nat) : Bool :=
  decide (r.begin.val ≤ addr ∧ addr < RangeEnd r)

private def inRangeListB (rs : List Range) (addr : Nat) : Bool :=
  rs.any (fun r => inRangeB r addr)

private def overlapsB (a b : Range) : Bool :=
  decide (RangesOverlap a b)

private def overlapsListB (r : Range) (gs : List Range) : Bool :=
  gs.any (fun g => overlapsB r g)

private theorem inRangeListB_eq_true (rs : List Range) (addr : Nat) :
    inRangeListB rs addr = true ↔ InRangeList rs addr := by
  unfold inRangeListB inRangeB InRangeList InRange
  simp only [List.any_eq_true, decide_eq_true_eq]

private theorem inRangeListB_eq_false (rs : List Range) (addr : Nat) :
    inRangeListB rs addr = false ↔ ¬ InRangeList rs addr := by
  rw [← Bool.not_eq_true, inRangeListB_eq_true]

private theorem overlapsListB_eq_true (r : Range) (gs : List Range) :
    overlapsListB r gs = true ↔ ∃ g ∈ gs, RangesOverlap r g := by
  unfold overlapsListB overlapsB
  simp only [List.any_eq_true, decide_eq_true_eq]

private theorem overlapsListB_eq_false (r : Range) (gs : List Range) :
    overlapsListB r gs = false ↔ ∀ g ∈ gs, ¬ RangesOverlap r g := by
  rw [← Bool.not_eq_true, overlapsListB_eq_true]
  push Not; rfl

private def rangeBadness (r : Range) (gs : List Range) : Nat :=
  (if overlapsListB r gs then 0 else 1) +
  (if inRangeListB gs r.begin.val then 0 else 1) +
  (if inRangeListB gs (RangeEnd r - 1) then 0 else 1)

private def sumRangeBadness (rs gs : List Range) : Nat :=
  match rs with
  | [] => 0
  | r :: rest => rangeBadness r gs + sumRangeBadness rest gs

private def bridgeCount (rs gs : List Range) : Nat :=
  match gs with
  | [] => 0
  | [_] => 0
  | g₁ :: g₂ :: rest =>
      (if inRangeListB rs (RangeEnd g₁) then 1 else 0) + bridgeCount rs (g₂ :: rest)

private def noUsePot (rs gs : List Range) : Nat :=
  sumRangeBadness rs gs + bridgeCount rs gs

private theorem rangeBadness_le_three (r : Range) (gs : List Range) :
    rangeBadness r gs ≤ 3 := by
  unfold rangeBadness; split_ifs <;> omega

private theorem sumRangeBadness_le (rs gs : List Range) :
    sumRangeBadness rs gs ≤ 3 * rs.length := by
  induction rs with
  | nil => simp [sumRangeBadness]
  | cons r rest ih =>
    have h1 := rangeBadness_le_three r gs
    simp only [sumRangeBadness, List.length_cons]
    omega

private theorem bridgeCount_le (rs gs : List Range) :
    bridgeCount rs gs ≤ gs.length := by
  induction gs with
  | nil => simp [bridgeCount]
  | cons g₁ rest ih =>
    cases rest with
    | nil => simp [bridgeCount]
    | cons g₂ tail =>
      simp only [bridgeCount, List.length_cons] at ih ⊢
      split_ifs <;> omega

private theorem noUsePot_le (rs gs : List Range) :
    noUsePot rs gs ≤ 3 * rs.length + gs.length := by
  unfold noUsePot
  have h1 := sumRangeBadness_le rs gs
  have h2 := bridgeCount_le rs gs
  omega

private theorem sumRangeBadness_append (a b gs : List Range) :
    sumRangeBadness (a ++ b) gs = sumRangeBadness a gs + sumRangeBadness b gs := by
  induction a with
  | nil => simp [sumRangeBadness]
  | cons r rest ih => simp [sumRangeBadness, ih]; omega

private theorem sumRangeBadness_split_idx (rs gs : List Range) {idx : Nat} (hidx : idx < rs.length) :
    sumRangeBadness rs gs =
      sumRangeBadness (rs.take idx) gs + rangeBadness (rs[idx]'hidx) gs +
      sumRangeBadness (rs.drop (idx + 1)) gs := by
  have hdecomp : rs = rs.take idx ++ [rs[idx]'hidx] ++ rs.drop (idx + 1) := by
    have h1 := List.take_append_drop idx rs
    have h2 : rs.drop idx = rs[idx]'hidx :: rs.drop (idx + 1) := List.drop_eq_getElem_cons hidx
    rw [h2] at h1
    simp only [List.append_assoc, List.singleton_append]
    exact h1.symm
  conv_lhs => rw [hdecomp]
  rw [sumRangeBadness_append, sumRangeBadness_append]
  simp [sumRangeBadness]

private theorem sumRangeBadness_set (rs gs : List Range) {idx : Nat} (hidx : idx < rs.length) (r' : Range) :
    sumRangeBadness (rs.set idx r') gs =
      sumRangeBadness (rs.take idx) gs + rangeBadness r' gs +
      sumRangeBadness (rs.drop (idx + 1)) gs := by
  have hdecomp : rs.set idx r' = rs.take idx ++ [r'] ++ rs.drop (idx + 1) := by
    apply List.ext_getElem
    · simp; omega
    · intro k hk1 hk2
      have htl : (rs.take idx).length = idx := List.length_take_of_le (by omega)
      by_cases hlt : k < idx
      · rw [List.getElem_set_ne (by omega),
          List.getElem_append_left (by simp [htl]; omega),
          List.getElem_append_left (by omega), List.getElem_take]
      · by_cases heq : k = idx
        · subst heq
          rw [List.getElem_set_self, List.getElem_append_left (by simp [htl]),
            List.getElem_append_right (by omega)]
          simp [htl]
        · rw [List.getElem_set_ne (by omega),
            List.getElem_append_right (by simp [htl]; omega), List.getElem_drop]
          simp only [List.length_append, htl, List.length_singleton]
          congr 1; omega
  rw [hdecomp, sumRangeBadness_append, sumRangeBadness_append]
  simp [sumRangeBadness]

private theorem bridgeCount_mono {rs' rs gs : List Range}
    (hsub : ∀ a, InRangeList rs' a → InRangeList rs a) :
    bridgeCount rs' gs ≤ bridgeCount rs gs := by
  induction gs with
  | nil => simp [bridgeCount]
  | cons g₁ rest ih =>
    cases rest with
    | nil => simp [bridgeCount]
    | cons g₂ tail =>
      simp only [bridgeCount]
      have h1 : (if inRangeListB rs' (RangeEnd g₁) = true then 1 else 0) ≤
          (if inRangeListB rs (RangeEnd g₁) = true then 1 else 0) := by
        cases hb' : inRangeListB rs' (RangeEnd g₁) with
        | false => simp
        | true =>
          have hmem : InRangeList rs (RangeEnd g₁) :=
            hsub _ ((inRangeListB_eq_true _ _).mp hb')
          rw [(inRangeListB_eq_true _ _).mpr hmem]
      omega

private theorem bridgeCount_lt_of_drop {rs' rs gs : List Range}
    (hsub : ∀ a, InRangeList rs' a → InRangeList rs a)
    {j : Nat} (hj : j + 1 < gs.length)
    (hwas : InRangeList rs (RangeEnd (gs[j]'(by omega))))
    (hnow : ¬ InRangeList rs' (RangeEnd (gs[j]'(by omega)))) :
    bridgeCount rs' gs < bridgeCount rs gs := by
  induction gs generalizing j with
  | nil => simp at hj
  | cons g₁ rest ih =>
    cases rest with
    | nil => simp at hj
    | cons g₂ tail =>
      simp only [bridgeCount]
      cases j with
      | zero =>
        simp only [List.getElem_cons_zero] at hwas hnow
        rw [(inRangeListB_eq_true _ _).mpr hwas, (inRangeListB_eq_false _ _).mpr hnow]
        have hrest := bridgeCount_mono (gs := g₂ :: tail) hsub
        simp only [Bool.false_eq_true, ↓reduceIte]
        omega
      | succ j' =>
        simp only [List.getElem_cons_succ] at hwas hnow
        have hlt_rest := ih (by simp only [List.length_cons] at hj ⊢; omega) hwas hnow
        have h1 : (if inRangeListB rs' (RangeEnd g₁) = true then 1 else 0) ≤
            (if inRangeListB rs (RangeEnd g₁) = true then 1 else 0) := by
          cases hb' : inRangeListB rs' (RangeEnd g₁) with
          | false => simp
          | true =>
            rw [(inRangeListB_eq_true _ _).mpr (hsub _ ((inRangeListB_eq_true _ _).mp hb'))]
        omega

-- 6c. Connecting `plan_next_step_no_use` with `plan_next_step_progress` and `noUsePot`

private theorem apply_step_no_use_pot_lt
    (req : List Range) (ranges goal : Slice Range) (K : Usize)
    (hcompat : GoalCompatible req ranges.val goal.val K.val)
    (hKcap : K.val + 1 ≤ Usize.max) :
    ∃ act, plan_next_step_no_use ranges goal K = ok (some act) ∧
      (∀ a b c d, act ≠ StepAction.MergeThenSplit a b c d) ∧
      (act ≠ StepAction.Done →
        ∃ ranges', apply_step ranges act = ok ranges' ∧
          GoalCompatible req ranges'.val goal.val K.val ∧
          noUsePot ranges'.val goal.val < noUsePot ranges.val goal.val) := by
  have hcompat_orig := hcompat
  rcases hcompat with ⟨_, hrs_sc, hgoal_sc, _, hrlen, _, _, _, _, _⟩
  have hrs_val : AllRangesValid ranges.val := sortedCoalesced_allRangesValid hrs_sc
  have hgoal_val : AllRangesValid goal.val := sortedCoalesced_allRangesValid hgoal_sc
  obtain ⟨act_full, hplan_full, _, hne_full⟩ :=
    plan_next_step_progress req ranges goal K hcompat_orig hKcap
  unfold plan_next_step_no_use
  unfold plan_next_step at hplan_full
  obtain ⟨beq, hbeq, hbeq_iff⟩ := slices_eq_spec ranges goal
  rw [hbeq, bind_ok] at hplan_full ⊢
  cases beq with
  | true =>
    refine ⟨StepAction.Done, by simp, by simp, fun h => False.elim (h rfl)⟩
  | false =>
    have hne : ranges.val ≠ goal.val := fun heq => Bool.noConfusion (hbeq_iff.mpr heq)
    simp only [Bool.false_eq_true, ↓reduceIte] at hplan_full ⊢
    obtain ⟨odel, hodel, hodel_spec⟩ := find_range_to_delete_spec ranges goal hrs_val hgoal_val
    rw [hodel, bind_ok] at hplan_full ⊢
    cases odel with
    | some r =>
      -- Delete(r)
      simp only [ok.injEq, Option.some.injEq] at hplan_full
      subst hplan_full
      rcases hodel_spec with ⟨hr_mem, hr_no_ov⟩
      obtain ⟨_, ranges', happly, hcompat', _⟩ := hne_full hne
      refine ⟨StepAction.Delete r, rfl, by simp, fun _ => ⟨ranges', happly, hcompat', ?_⟩⟩
      -- Compute ranges'.val from apply_step ranges (Delete r)
      have happly_eval : ∃ idx : Std.Usize, ∃ hidx : idx.val < ranges.val.length,
          ranges.val[idx.val]'hidx = r ∧
          ranges'.val = ranges.val.take idx.val ++ ranges.val.drop (idx.val + 1) := by
        unfold apply_step at happly
        obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
        simp only [hout, bind_ok] at happly
        have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
        obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) r
        rw [hoidx, bind_ok] at happly
        cases oidx with
        | none => rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec hr_mem)
        | some idx =>
          rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
          have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
          have hidx_eq : ranges.val[idx.val]'hidx_lt = r := by simpa [hderef] using hidx_eq'
          obtain ⟨_, out1, hout1, _, hout1_val⟩ :=
            vec_remove_at_spec out idx (by rw [hout_val]; exact hidx_lt)
          have hr'_eq : out1 = ranges' := by simpa [hout1] using happly
          subst hr'_eq
          exact ⟨idx, hidx_lt, hidx_eq, by rw [hout1_val, hout_val]⟩
      obtain ⟨idx, hidx, hidx_eq, hr'_val⟩ := happly_eval
      unfold noUsePot
      have hbad_lt : sumRangeBadness ranges'.val goal.val < sumRangeBadness ranges.val goal.val := by
        rw [hr'_val, sumRangeBadness_append, sumRangeBadness_split_idx ranges.val goal.val hidx, hidx_eq]
        have hrb_pos : 1 ≤ rangeBadness r goal.val := by
          unfold rangeBadness
          rw [(overlapsListB_eq_false r goal.val).mpr hr_no_ov]
          simp only [Bool.false_eq_true, ↓reduceIte]; omega
        omega
      have hbr_le : bridgeCount ranges'.val goal.val ≤ bridgeCount ranges.val goal.val := by
        apply bridgeCount_mono
        intro a ⟨x, hx, hax⟩
        rw [hr'_val] at hx
        refine ⟨x, ?_, hax⟩
        simp only [List.mem_append] at hx
        rcases hx with ht | hd
        · exact List.mem_of_mem_take ht
        · exact List.mem_of_mem_drop hd
      omega
    | none =>
      dsimp only at hplan_full ⊢
      obtain ⟨osh, hosh, hosh_spec⟩ := find_range_to_shorten_endpoints ranges goal hrs_val hgoal_val
      rw [hosh, bind_ok] at hplan_full ⊢
      cases osh with
      | some p =>
        -- Shorten(old_r, new_r)
        rcases p with ⟨old_r, new_r⟩
        have hact_eq : act_full = StepAction.Shorten old_r new_r := by
          simpa using hplan_full.symm
        subst hact_eq
        rcases hosh_spec with ⟨hr_mem, hv_new, hsub_b, hsub_e, hcase⟩
        obtain ⟨_, ranges', happly, hcompat', _⟩ := hne_full hne
        refine ⟨StepAction.Shorten old_r new_r, rfl, by simp, fun _ => ⟨ranges', happly, hcompat', ?_⟩⟩
        have happly_eval : ∃ idx : Std.Usize, ∃ hidx : idx.val < ranges.val.length,
            ranges.val[idx.val]'hidx = old_r ∧
            ranges'.val = ranges.val.set idx.val new_r := by
          unfold apply_step at happly
          obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
          simp only [hout, bind_ok] at happly
          have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
          obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) old_r
          rw [hoidx, bind_ok] at happly
          cases oidx with
          | none => rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec hr_mem)
          | some idx =>
            rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
            have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
            have hidx_eq : ranges.val[idx.val]'hidx_lt = old_r := by simpa [hderef] using hidx_eq'
            have hmut := vec_index_mut_ok out idx (by rw [hout_val]; exact hidx_lt)
            have hr'_eq : out.set idx new_r = ranges' := by simpa [hmut] using happly
            subst hr'_eq
            exact ⟨idx, hidx_lt, hidx_eq, by rw [vec_set_val, hout_val]⟩
        obtain ⟨idx, hidx, hidx_eq, hr'_val⟩ := happly_eval
        unfold noUsePot
        have hbad_lt : sumRangeBadness ranges'.val goal.val < sumRangeBadness ranges.val goal.val := by
          rw [hr'_val, sumRangeBadness_set ranges.val goal.val hidx new_r,
            sumRangeBadness_split_idx ranges.val goal.val hidx, hidx_eq]
          have hrb_lt : rangeBadness new_r goal.val < rangeBadness old_r goal.val := by
            rcases hcase with ⟨hb_lt, he_eq, hnot_old_b, hin_new_b⟩ | ⟨hb_eq, he_lt, hnot_old_e, hin_new_e⟩
            · have hov_new : ∃ g ∈ goal.val, RangesOverlap new_r g := by
                rcases hin_new_b with ⟨g, hg, hag⟩
                exact ⟨g, hg, inRange_overlap ⟨le_refl _, by have := hv_new.1; unfold RangeEnd; omega⟩ hag⟩
              have hov_old : ∃ g ∈ goal.val, RangesOverlap old_r g := by
                rcases hin_new_b with ⟨g, hg, hag⟩
                exact ⟨g, hg, inRange_overlap ⟨by omega, by have := hv_new.1; unfold RangeEnd at he_eq ⊢; omega⟩ hag⟩
              unfold rangeBadness
              rw [(overlapsListB_eq_true new_r goal.val).mpr hov_new,
                (overlapsListB_eq_true old_r goal.val).mpr hov_old,
                (inRangeListB_eq_true goal.val new_r.begin.val).mpr hin_new_b,
                (inRangeListB_eq_false goal.val old_r.begin.val).mpr hnot_old_b, he_eq]
              simp
            · have hov_new : ∃ g ∈ goal.val, RangesOverlap new_r g := by
                rcases hin_new_e with ⟨g, hg, hag⟩
                exact ⟨g, hg, inRange_overlap ⟨by have := hv_new.1; unfold RangeEnd; omega,
                  by have := hv_new.1; unfold RangeEnd; omega⟩ hag⟩
              have hov_old : ∃ g ∈ goal.val, RangesOverlap old_r g := by
                rcases hin_new_e with ⟨g, hg, hag⟩
                exact ⟨g, hg, inRange_overlap ⟨by have := hv_new.1; unfold RangeEnd; omega,
                  by have := hv_new.1; unfold RangeEnd at he_lt ⊢; omega⟩ hag⟩
              unfold rangeBadness
              rw [(overlapsListB_eq_true new_r goal.val).mpr hov_new,
                (overlapsListB_eq_true old_r goal.val).mpr hov_old,
                (inRangeListB_eq_true goal.val (RangeEnd new_r - 1)).mpr hin_new_e,
                (inRangeListB_eq_false goal.val (RangeEnd old_r - 1)).mpr hnot_old_e, hb_eq]
              simp
          omega
        have hbr_le : bridgeCount ranges'.val goal.val ≤ bridgeCount ranges.val goal.val := by
          apply bridgeCount_mono
          intro a ⟨x, hx, hax⟩
          rw [hr'_val] at hx
          obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hx
          have hj_len : j < ranges.val.length := by simp at hj; exact hj
          by_cases hji : j = idx.val
          · subst hji
            rw [List.getElem_set_self] at hax
            refine ⟨old_r, hr_mem, ?_⟩
            unfold InRange at hax ⊢; omega
          · rw [List.getElem_set_ne (by omega)] at hax
            exact ⟨ranges.val[j]'hj_len, List.getElem_mem hj_len, hax⟩
        omega
      | none =>
        dsimp only at hplan_full ⊢
        obtain ⟨osp, hosp, hosp_spec⟩ := find_best_split_endpoints ranges goal hrs_val hgoal_val
        rw [hosp, bind_ok] at hplan_full ⊢
        cases osp with
        | none => simp at hplan_full
        | some sp =>
          rcases sp with ⟨range_to_split, gap⟩
          rcases hosp_spec with ⟨hrts_mem, hv_gap, hgap_b_gt, hgap_e_lt,
            ⟨g₁, hg₁_mem, hg₁_end⟩, ⟨g₂, hg₂_mem, hg₂_beg⟩⟩
          dsimp only at hplan_full ⊢
          by_cases hlt_K : Slice.len ranges < K
          · -- Split(range_to_split, gap)
            simp only [hlt_K, ↓reduceIte] at hplan_full ⊢
            have hact_eq : act_full = StepAction.Split range_to_split gap := by
              simpa using hplan_full.symm
            subst hact_eq
            obtain ⟨_, ranges', happly, hcompat', _⟩ := hne_full hne
            refine ⟨StepAction.Split range_to_split gap, rfl, by simp,
              fun _ => ⟨ranges', happly, hcompat', ?_⟩⟩
            have hlt_K_nat : ranges.val.length < K.val := by
              have := slice_len_val ranges; scalar_tac
            have hv_rts : RangeValid range_to_split := hrs_val range_to_split hrts_mem
            -- Compute ranges'.val from apply_step ranges (Split range_to_split gap)
            have happly_eval : ∃ idx : Nat, ∃ hidx : idx < ranges.val.length,
                ∃ left right : Range,
                ranges.val[idx]'hidx = range_to_split ∧
                left.begin = range_to_split.begin ∧
                RangeEnd left = gap.begin.val ∧
                right.begin.val = RangeEnd gap ∧
                RangeEnd right = RangeEnd range_to_split ∧
                ranges'.val = ranges.val.take idx ++ [left, right] ++ ranges.val.drop (idx + 1) := by
              unfold apply_step at happly; dsimp only at happly
              obtain ⟨out0, hout0, hout0_val⟩ := clone_slice_spec ranges
              rw [hout0, bind_ok] at happly
              unfold apply_split_vec at happly; dsimp only at happly
              have hderef : (alloc.vec.Vec.deref out0).val = ranges.val := by rw [vec_deref_val, hout0_val]
              obtain ⟨oidx, hoidx, hoidx_spec⟩ :=
                find_range_idx_spec (alloc.vec.Vec.deref out0) range_to_split
              rw [hoidx, bind_ok] at happly
              cases oidx with
              | none => rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec hrts_mem)
              | some idx =>
                rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
                have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
                have hidx_eq : ranges.val[idx.val]'hidx_lt = range_to_split := by simpa [hderef] using hidx_eq'
                obtain ⟨orig_end, hoe, hoe_val⟩ := u64_add_ok range_to_split.begin range_to_split.length hv_rts.2
                obtain ⟨gap_end, hge, hge_val⟩ := u64_add_ok gap.begin gap.length hv_gap.2
                obtain ⟨ll, hll, hll_val⟩ := u64_sub_ok gap.begin range_to_split.begin (by omega)
                obtain ⟨rl, hrl, hrl_val⟩ := u64_sub_ok orig_end gap_end (by unfold RangeEnd at hgap_e_lt; omega)
                have hmut := vec_index_mut_ok out0 idx (by rw [hout0_val]; exact hidx_lt)
                set left : Range := { range_to_split with length := ll }
                set right : Range := { begin := gap_end, length := rl }
                set out1 := out0.set idx left
                have hout1_val : out1.val = ranges.val.set idx.val left := by rw [vec_set_val, hout0_val]
                obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
                have hidx1_eq : idx1.val = idx.val + 1 := by simp at hidx1_val; exact hidx1_val
                obtain ⟨out2, hout2, hout2_val⟩ :=
                  vec_insert_at_spec out1 idx1 right (by rw [hout1_val, List.length_set]; omega)
                    (by rw [hout1_val, List.length_set]; omega)
                dsimp only [out1, left, right] at hout2
                have hr'_eq : out2 = ranges' := by
                  simpa [hoe, hge, hll, hrl, hmut, hidx1, hout2] using happly
                subst hr'_eq
                refine ⟨idx.val, hidx_lt, left, right, hidx_eq, rfl,
                  by unfold RangeEnd left; dsimp; omega,
                  by dsimp [right]; unfold RangeEnd; omega,
                  by unfold RangeEnd right; dsimp; unfold RangeEnd at hgap_e_lt; omega, ?_⟩
                rw [hout2_val, hout1_val, hidx1_eq]
                apply List.ext_getElem
                · simp; omega
                · intro k hk1 hk2
                  have htl1 : ((ranges.val.set idx.val left).take (idx.val + 1)).length = idx.val + 1 :=
                    List.length_take_of_le (by simp; omega)
                  have htl2 : (ranges.val.take idx.val).length = idx.val :=
                    List.length_take_of_le (by omega)
                  by_cases hlt1 : k < idx.val
                  · rw [List.getElem_append_left (by simp [htl1]; omega),
                      List.getElem_append_left (by omega), List.getElem_take,
                      List.getElem_set_ne (by omega),
                      List.getElem_append_left (by simp [htl2]; omega),
                      List.getElem_append_left (by omega), List.getElem_take]
                  · by_cases heq0 : k = idx.val
                    · subst heq0
                      rw [List.getElem_append_left (by simp [htl1]),
                        List.getElem_append_left (by omega), List.getElem_take,
                        List.getElem_set_self,
                        List.getElem_append_left (by simp [htl2]),
                        List.getElem_append_right (by omega)]
                      simp [htl2]
                    · by_cases heq1 : k = idx.val + 1
                      · subst heq1
                        rw [List.getElem_append_left (by simp [htl1]),
                          List.getElem_append_right (by omega),
                          List.getElem_append_left (by simp [htl2]),
                          List.getElem_append_right (by omega)]
                        simp [htl1, htl2]
                      · rw [List.getElem_append_right (by simp [htl1]; omega),
                          List.getElem_drop, List.getElem_set_ne (by omega),
                          List.getElem_append_right (by simp [htl2]; omega),
                          List.getElem_drop]
                        simp only [List.length_append, htl1, htl2, List.length_cons, List.length_nil]
            obtain ⟨idx, hidx, left, right, hidx_eq, hlb, hle, hrb, hre, hr'_val⟩ := happly_eval
            have hge_def : RangeEnd gap = gap.begin.val + gap.length.val := rfl
            have hrts_end_def : RangeEnd range_to_split = range_to_split.begin.val + range_to_split.length.val := rfl
            have hvg₁ : RangeValid g₁ := hgoal_val g₁ hg₁_mem
            have hvg₂ : RangeValid g₂ := hgoal_val g₂ hg₂_mem
            have hbad_eq : sumRangeBadness ranges'.val goal.val = sumRangeBadness ranges.val goal.val := by
              rw [hr'_val, sumRangeBadness_append, sumRangeBadness_append,
                sumRangeBadness_split_idx ranges.val goal.val hidx, hidx_eq]
              simp only [sumRangeBadness, Nat.add_zero]
              have hin_le : InRangeList goal.val (RangeEnd left - 1) := by
                refine ⟨g₁, hg₁_mem, ?_⟩
                unfold InRange; rw [hle, ← hg₁_end]
                have := hvg₁.1; unfold RangeEnd; omega
              have hin_rb : InRangeList goal.val right.begin.val := by
                refine ⟨g₂, hg₂_mem, ?_⟩
                unfold InRange RangeEnd; rw [hrb, ← hg₂_beg]
                have := hvg₂.1; exact ⟨le_refl _, by omega⟩
              have hov_left : ∃ g ∈ goal.val, RangesOverlap left g := by
                refine ⟨g₁, hg₁_mem, inRange_overlap (addr := RangeEnd left - 1) ?_ ?_⟩
                · unfold InRange; rw [hlb, hle]; exact ⟨by omega, by omega⟩
                · unfold InRange; rw [hle, ← hg₁_end]; have := hvg₁.1; unfold RangeEnd; omega
              have hov_right : ∃ g ∈ goal.val, RangesOverlap right g := by
                refine ⟨g₂, hg₂_mem, inRange_overlap (addr := right.begin.val) ?_ ?_⟩
                · unfold InRange; rw [hrb, hre]; exact ⟨le_refl _, hgap_e_lt⟩
                · unfold InRange RangeEnd; rw [hrb, ← hg₂_beg]; have := hvg₂.1; exact ⟨le_refl _, by omega⟩
              have hov_rts : ∃ g ∈ goal.val, RangesOverlap range_to_split g := by
                refine ⟨g₁, hg₁_mem, inRange_overlap (addr := gap.begin.val - 1) ?_ ?_⟩
                · unfold InRange; have := hv_gap.1; unfold RangeEnd at hgap_e_lt; omega
                · unfold InRange; rw [← hg₁_end]; have := hvg₁.1; unfold RangeEnd; omega
              have hrb_sum : rangeBadness left goal.val + rangeBadness right goal.val =
                  rangeBadness range_to_split goal.val := by
                unfold rangeBadness
                rw [(overlapsListB_eq_true left goal.val).mpr hov_left,
                  (overlapsListB_eq_true right goal.val).mpr hov_right,
                  (overlapsListB_eq_true range_to_split goal.val).mpr hov_rts,
                  (inRangeListB_eq_true goal.val (RangeEnd left - 1)).mpr hin_le,
                  (inRangeListB_eq_true goal.val right.begin.val).mpr hin_rb, hlb, hre]
                simp
              omega
            have hsub_bytes : ∀ a, InRangeList ranges'.val a → InRangeList ranges.val a := by
              intro a ⟨x, hx, hax⟩
              rw [hr'_val] at hx
              simp only [List.mem_append, List.mem_cons, List.not_mem_nil, or_false] at hx
              rcases hx with (ht | (rfl | rfl)) | hd
              · exact ⟨x, List.mem_of_mem_take ht, hax⟩
              · refine ⟨range_to_split, hrts_mem, ?_⟩
                unfold InRange at hax ⊢; rw [hlb, hle] at hax
                have := hv_gap.1; unfold RangeEnd at hgap_e_lt; omega
              · refine ⟨range_to_split, hrts_mem, ?_⟩
                unfold InRange at hax ⊢; rw [hrb, hre] at hax
                have := hv_gap.1; unfold RangeEnd at hgap_e_lt; omega
              · exact ⟨x, List.mem_of_mem_drop hd, hax⟩
            have hnot_gap_b : ¬ InRangeList ranges'.val gap.begin.val := by
              rintro ⟨x, hx, hax⟩
              rw [hr'_val] at hx
              simp only [List.mem_append, List.mem_cons, List.not_mem_nil, or_false] at hx
              rcases hx with (ht | (rfl | rfl)) | hd
              · obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp ht
                have hj_lt : j < idx := by simp at hj; omega
                rw [List.getElem_take] at hax
                have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega) hidx hj_lt
                rw [hidx_eq] at hsep; unfold InRange at hax; omega
              · unfold InRange at hax; rw [hle] at hax; omega
              · unfold InRange at hax; rw [hrb] at hax
                have := hv_gap.1; unfold RangeEnd at hax; omega
              · obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hd
                rw [List.getElem_drop] at hax
                have hj_lt : idx + 1 + j < ranges.val.length := by simp at hj; omega
                have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc hidx hj_lt (by omega)
                rw [hidx_eq] at hsep; unfold InRange at hax
                have := hv_gap.1; unfold RangeEnd at hgap_e_lt; omega
            obtain ⟨j₁, hj₁, hg₁_eq⟩ := List.mem_iff_getElem.mp hg₁_mem
            obtain ⟨j₂, hj₂, hg₂_eq⟩ := List.mem_iff_getElem.mp hg₂_mem
            have hj₁_lt_j₂ : j₁ < j₂ := by
              by_contra hge
              rcases Nat.eq_or_lt_of_le (Nat.le_of_not_lt hge) with rfl | hgt
              · rw [hg₁_eq] at hg₂_eq; subst hg₂_eq
                have := hv_gap.1; have := hvg₁.1; unfold RangeEnd at hg₁_end hg₂_beg; omega
              · have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hj₂ hj₁ hgt
                rw [hg₁_eq, hg₂_eq] at hsep
                have := hv_gap.1; have := hvg₁.1; have := hvg₂.1
                unfold RangeEnd at hg₁_end hg₂_beg hsep; omega
            have hbr_lt : bridgeCount ranges'.val goal.val < bridgeCount ranges.val goal.val := by
              apply bridgeCount_lt_of_drop hsub_bytes (j := j₁) (by omega)
              · rw [hg₁_eq, hg₁_end]
                refine ⟨range_to_split, hrts_mem, ?_⟩
                unfold InRange; have := hv_gap.1; unfold RangeEnd at hgap_e_lt; omega
              · rw [hg₁_eq, hg₁_end]; exact hnot_gap_b
            unfold noUsePot; omega
          · -- `ranges.len ≥ K`: plan_next_step_no_use returns `Done`
            simp only [hlt_K, ↓reduceIte]
            exact ⟨StepAction.Done, rfl, by simp, fun h => False.elim (h rfl)⟩

private theorem reaches_no_use_done_of_compatible
    (req : List Range) (goal : Slice Range) (K : Usize)
    (hKcap : K.val + 1 ≤ Usize.max) :
    ∀ (fuel : Nat) (rs : List Range),
      GoalCompatible req rs goal.val K.val →
      noUsePot rs goal.val ≤ fuel →
      ∃ n mid, n ≤ noUsePot rs goal.val ∧
        ReachesNoUseDone goal.val K n rs mid ∧
        GoalCompatible req mid goal.val K.val := by
  intro fuel
  induction fuel with
  | zero =>
    intro rs hcompat hpot
    have hrlen : rs.length ≤ Usize.max := by
      have := hcompat.2.2.2.2.1; omega
    let s0 : Slice Range := Slice.from rs hrlen
    have hs0_val : s0.val = rs := Slice.from_val rs hrlen
    obtain ⟨act, hplan0, hnomerge, hstep⟩ :=
      apply_step_no_use_pot_lt req s0 goal K (by rw [hs0_val]; exact hcompat) hKcap
    by_cases hdone : act = StepAction.Done
    · subst hdone
      refine ⟨0, rs, Nat.zero_le _, ReachesNoUseDone.done rs ?_, hcompat⟩
      intro s hs gs hgs
      have hs_eq : s = s0 := (Slice.eq_iff s s0).mpr (by rw [hs, hs0_val])
      have hgs_eq : gs = goal := (Slice.eq_iff gs goal).mpr hgs
      rw [hs_eq, hgs_eq]; exact hplan0
    · exfalso
      obtain ⟨ranges', _, _, hlt⟩ := hstep hdone
      rw [hs0_val] at hlt; omega
  | succ fuel ih =>
    intro rs hcompat hpot
    have hrlen : rs.length ≤ Usize.max := by
      have := hcompat.2.2.2.2.1; omega
    let s0 : Slice Range := Slice.from rs hrlen
    have hs0_val : s0.val = rs := Slice.from_val rs hrlen
    obtain ⟨act, hplan0, hnomerge, hstep⟩ :=
      apply_step_no_use_pot_lt req s0 goal K (by rw [hs0_val]; exact hcompat) hKcap
    by_cases hdone : act = StepAction.Done
    · subst hdone
      refine ⟨0, rs, Nat.zero_le _, ReachesNoUseDone.done rs ?_, hcompat⟩
      intro s hs gs hgs
      have hs_eq : s = s0 := (Slice.eq_iff s s0).mpr (by rw [hs, hs0_val])
      have hgs_eq : gs = goal := (Slice.eq_iff gs goal).mpr hgs
      rw [hs_eq, hgs_eq]; exact hplan0
    · obtain ⟨ranges', happly0, hcompat', hlt⟩ := hstep hdone
      rw [hs0_val] at hlt
      obtain ⟨n', mid, hn'_le, hreach', hcompat_mid⟩ := ih ranges'.val hcompat' (by omega)
      refine ⟨n' + 1, mid, by omega,
        ReachesNoUseDone.step n' rs ranges'.val mid act ?_ hdone hnomerge ?_ hreach',
        hcompat_mid⟩
      · intro s hs gs hgs
        have hs_eq : s = s0 := (Slice.eq_iff s s0).mpr (by rw [hs, hs0_val])
        have hgs_eq : gs = goal := (Slice.eq_iff gs goal).mpr hgs
        rw [hs_eq, hgs_eq]; exact hplan0
      · intro s hs
        have hs_eq : s = s0 := (Slice.eq_iff s s0).mpr (by rw [hs, hs0_val])
        rw [hs_eq]; exact ⟨ranges', happly0, rfl⟩

-- 6d. Specification of `filter_overlapping_ranges`

private theorem filter_overlapping_ranges_loop_spec
    (ranges required : Slice Range)
    (hr : AllRangesValid ranges.val)
    (hreq : AllRangesValid required.val)
    (hcap : ranges.val.length < Usize.max) :
    ∀ (fuel : Nat) (out : alloc.vec.Vec Range) (i : Std.Usize) (hi : i.val ≤ ranges.val.length),
      ranges.val.length - i.val = fuel →
      out.val.length ≤ i.val →
      out.val.Sublist (ranges.val.take i.val) →
      (∀ r ∈ out.val, ∃ q ∈ required.val, RangesOverlap r q) →
      (∀ k (hk : k < i.val), (∃ q ∈ required.val, RangesOverlap (ranges.val[k]'(by omega)) q) →
        ranges.val[k]'(by omega) ∈ out.val) →
      ∃ out', filter_overlapping_ranges_loop ranges required out i = ok out' ∧
        out'.val.Sublist ranges.val ∧
        (∀ r ∈ out'.val, ∃ q ∈ required.val, RangesOverlap r q) ∧
        (∀ r ∈ ranges.val, (∃ q ∈ required.val, RangesOverlap r q) → r ∈ out'.val) := by
  intro fuel
  induction fuel with
  | zero =>
    intro out i hi hfuel _ hsub hall hmem
    have hi_eq : i.val = ranges.val.length := by omega
    have hnotlt : ¬ (i < Slice.len ranges) := by
      have := slice_len_val ranges; scalar_tac
    have hbody : filter_overlapping_ranges_loop.body ranges required out i = ok (.done out) := by
      unfold filter_overlapping_ranges_loop.body; simp [hnotlt]
    refine ⟨out, ?_, by rwa [hi_eq, List.take_length] at hsub, hall, ?_⟩
    · unfold filter_overlapping_ranges_loop; exact loop_done _ (out, i) _ hbody
    · intro r hr_mem hov
      obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr_mem
      exact hmem k (by omega) hov
  | succ fuel ih =>
    intro out i hi hfuel hlen hsub hall hmem
    have hlt : i.val < ranges.val.length := by omega
    have hlt_u : i < Slice.len ranges := by
      have := slice_len_val ranges; scalar_tac
    have hidx := slice_index_ok ranges i hlt
    set r := ranges.val[i.val]'hlt
    have hvr : RangeValid r := hr r (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := any_overlap_spec required r hreq hvr
    have hmax := slice_length_le_max ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi2_nat : i2.val = i.val + 1 := by simp at hi2_val; exact hi2_val
    have htake_next : ranges.val.take i2.val = ranges.val.take i.val ++ [r] := by
      rw [hi2_nat, List.take_add_one, List.getElem?_eq_getElem hlt]; rfl
    cases b with
    | true =>
      have hov_r : ∃ q ∈ required.val, RangesOverlap r q := hb_iff.mp rfl
      obtain ⟨out1, hout1, hout1_val⟩ := vec_push_ok out r (by omega)
      have hbody : filter_overlapping_ranges_loop.body ranges required out i = ok (.cont (out1, i2)) := by
        unfold filter_overlapping_ranges_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, hout1, hi2]
      have hsub1 : out1.val.Sublist (ranges.val.take i2.val) := by
        rw [hout1_val, htake_next]
        exact List.Sublist.append hsub (List.Sublist.refl [r])
      have hall1 : ∀ x ∈ out1.val, ∃ q ∈ required.val, RangesOverlap x q := by
        rw [hout1_val]
        intro x hx; simp only [List.mem_append, List.mem_singleton] at hx
        rcases hx with hx1 | rfl
        · exact hall x hx1
        · exact hov_r
      have hmem1 : ∀ k (hk : k < i2.val),
          (∃ q ∈ required.val, RangesOverlap (ranges.val[k]'(by omega)) q) →
          ranges.val[k]'(by omega) ∈ out1.val := by
        intro k hk hov
        rw [hout1_val]
        by_cases hki : k < i.val
        · exact List.mem_append_left _ (hmem k hki hov)
        · have hkeq : k = i.val := by omega
          subst hkeq; exact List.mem_append_right _ (by simp [r])
      obtain ⟨out', hout', hspec⟩ :=
        ih out1 i2 (by omega) (by omega) (by rw [hout1_val]; simp; omega) hsub1 hall1 hmem1
      refine ⟨out', ?_, hspec⟩
      unfold filter_overlapping_ranges_loop at hout' ⊢
      rw [loop_cont _ (out, i) (out1, i2) hbody]; exact hout'
    | false =>
      have hno_r : ¬ ∃ q ∈ required.val, RangesOverlap r q :=
        fun hov => Bool.noConfusion (hb_iff.mpr hov)
      have hbody : filter_overlapping_ranges_loop.body ranges required out i = ok (.cont (out, i2)) := by
        unfold filter_overlapping_ranges_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      have hsub1 : out.val.Sublist (ranges.val.take i2.val) := by
        rw [htake_next]
        exact hsub.trans (List.sublist_append_left _ _)
      have hmem1 : ∀ k (hk : k < i2.val),
          (∃ q ∈ required.val, RangesOverlap (ranges.val[k]'(by omega)) q) →
          ranges.val[k]'(by omega) ∈ out.val := by
        intro k hk hov
        by_cases hki : k < i.val
        · exact hmem k hki hov
        · have hkeq : k = i.val := by omega
          subst hkeq; exact False.elim (hno_r hov)
      obtain ⟨out', hout', hspec⟩ :=
        ih out i2 (by omega) (by omega) (by omega) hsub1 hall hmem1
      refine ⟨out', ?_, hspec⟩
      unfold filter_overlapping_ranges_loop at hout' ⊢
      rw [loop_cont _ (out, i) (out, i2) hbody]; exact hout'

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
  obtain ⟨n, mid, hn_le, hreach, hcompat_mid⟩ :=
    reaches_no_use_done_of_compatible req.val goal K hKcap
      (noUsePot ranges.val goal.val) ranges.val hcompat (le_refl _)
  have hpot_le := noUsePot_le ranges.val goal.val
  refine ⟨n, mid, by omega, hreach, hcompat_mid, ?_⟩
  intro smid hsmid
  rcases hcompat_mid with ⟨hreq_sc, hmid_sc, _, _, hmid_len, _, hcov_mid, _, _, _⟩
  unfold filter_overlapping_ranges
  obtain ⟨out, hout, hsub, hall_ov, hmem_ov⟩ :=
    filter_overlapping_ranges_loop_spec smid req
      (by rw [hsmid]; exact sortedCoalesced_allRangesValid hmid_sc)
      (sortedCoalesced_allRangesValid hreq_sc)
      (by rw [hsmid]; omega)
      smid.val.length (alloc.vec.Vec.new Range) 0#usize
      (by simp) (by simp) (by rw [vec_new_val]; simp)
      (by rw [vec_new_val]; simp)
      (by rw [vec_new_val]; intro r hr; cases hr)
      (fun k hk => by simp at hk)
  rw [hsmid] at hsub hmem_ov
  refine ⟨out, hout, sortedCoalesced_sublist hmid_sc hsub,
    le_trans hsub.length_le hmid_len, ?_, hall_ov⟩
  intro addr ⟨q, hq, haq⟩
  obtain ⟨r, hr, har⟩ := hcov_mid addr ⟨q, hq, haq⟩
  exact ⟨r, hmem_ov r hr ⟨q, hq, inRange_overlap har haq⟩, har⟩

end SysmemProtectedRanges.Proof
