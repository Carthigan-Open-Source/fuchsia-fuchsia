-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Extracted
import Assumptions
import Spec

set_option maxRecDepth 8192
set_option maxHeartbeats 800000

namespace SysmemProtectedRanges.Proof.Base

open Aeneas Aeneas.Std Result
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions
open SysmemProtectedRanges.Spec

-- ============================================================================
-- 1. Loop, Scalar, Slice, and Vec Helpers
-- ============================================================================

theorem loop_done {α β : Type _} (body : α → Result (ControlFlow α β)) (x : α) (r : β)
    (h : body x = ok (.done r)) :
    loop body x = ok r := by
  conv => lhs; rw [loop]
  simp [h, bind_ok]

theorem loop_cont {α β : Type _} (body : α → Result (ControlFlow α β)) (x y : α)
    (h : body x = ok (.cont y)) :
    loop body x = loop body y := by
  conv => lhs; rw [loop]
  simp [h, bind_ok]

theorem bind_ok_step {α β : Type _} {m₁ : Result α} {a : α} {f : α → Result β}
    (hm : m₁ = ok a) :
    (do let x ← m₁; f x) = f a := by
  simp only [hm, bind_ok]

theorem uscalar_max_usize : UScalar.max .Usize = Usize.max := by
  rcases System.Platform.numBits_eq with h | h <;>
    simp [UScalar.max, UScalarTy.numBits, Usize.max, Usize.numBits, h]

theorem uscalar_max_u64 : UScalar.max .U64 = U64.max := by
  simp [UScalarTy.numBits, U64.max, U64.numBits]

theorem usize_max_ge_one : 1 ≤ Usize.max := by
  rcases System.Platform.numBits_eq with h | h <;>
    simp [Usize.max, Usize.numBits, h]

theorem u64_val_le_max (x : Std.U64) : x.val ≤ U64.max := by
  scalar_tac

theorem usize_val_le_max (x : Std.Usize) : x.val ≤ Usize.max := by
  scalar_tac

theorem slice_len_val {α : Type _} (s : Slice α) :
    (Slice.len s).val = s.val.length := by
  simp [Slice.len]

theorem slice_length_le_max {α : Type _} (s : Slice α) :
    s.val.length ≤ Usize.max := by
  have h := usize_val_le_max (Slice.len s)
  rwa [slice_len_val] at h

theorem u64_MAX_val : core.num.U64.MAX.val = U64.max := by
  simp [core.num.U64.MAX, U64.max, U64.numBits, U64.rMax]

theorem usize_MAX_val : core.num.Usize.MAX.val = Usize.max := by
  rcases System.Platform.numBits_eq with h | h <;>
    simp [core.num.Usize.MAX, Usize.max, Usize.numBits, h]

theorem uscalar_add_ok {ty : UScalarTy} (x y : UScalar ty)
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

theorem u64_add_ok (x y : Std.U64) (h : x.val + y.val ≤ U64.max) :
    ∃ z : Std.U64, (x + y : Result Std.U64) = ok z ∧ z.val = x.val + y.val :=
  uscalar_add_ok x y (by rwa [uscalar_max_u64])

theorem usize_add_ok (x y : Std.Usize) (h : x.val + y.val ≤ Usize.max) :
    ∃ z : Std.Usize, (x + y : Result Std.Usize) = ok z ∧ z.val = x.val + y.val :=
  uscalar_add_ok x y (by rwa [uscalar_max_usize])

theorem uscalar_sub_ok {ty : UScalarTy} (x y : UScalar ty)
    (h : y.val ≤ x.val) :
    ∃ z : UScalar ty, (x - y : Result (UScalar ty)) = ok z ∧ z.val = x.val - y.val := by
  have heq := UScalar.sub_equiv x y
  split at heq
  · rename_i z hm
    exact ⟨z, Result.match.isOk.mp hm, by omega⟩
  · omega
  · contradiction

theorem u64_sub_ok (x y : Std.U64) (h : y.val ≤ x.val) :
    ∃ z : Std.U64, (x - y : Result Std.U64) = ok z ∧ z.val = x.val - y.val :=
  uscalar_sub_ok x y h

theorem uscalar_mul_ok {ty : UScalarTy} (x y : UScalar ty)
    (h : x.val * y.val ≤ UScalar.max ty) :
    ∃ z : UScalar ty, (x * y : Result (UScalar ty)) = ok z ∧ z.val = x.val * y.val := by
  have heq := UScalar.mul_equiv x y
  have hmul_def : (x * y : Result (UScalar ty)) = UScalar.mul x y := rfl
  rw [hmul_def]
  split at heq
  · rename_i z hm
    exact ⟨z, Result.match.isOk.mp hm, heq.2.1⟩
  · omega
  · contradiction

theorem u64_mul_ok (x y : Std.U64) (h : x.val * y.val ≤ U64.max) :
    ∃ z : Std.U64, (x * y : Result Std.U64) = ok z ∧ z.val = x.val * y.val :=
  uscalar_mul_ok x y (by rwa [uscalar_max_u64])

theorem uscalar_div_ok {ty : UScalarTy} (x y : UScalar ty)
    (h : y.val ≠ 0) :
    ∃ z : UScalar ty, (x / y : Result (UScalar ty)) = ok z ∧ z.val = x.val / y.val := by
  have hdiv_def : (x / y : Result (UScalar ty)) = UScalar.div x y := rfl
  rw [hdiv_def]
  unfold UScalar.div
  have hbv : (y.bv != 0) = true := by
    apply bne_iff_ne.mpr
    intro hz
    apply h
    rw [UScalar.val]
    exact congrArg BitVec.toNat hz
  rw [hbv]
  simp only [↓reduceIte]
  refine ⟨⟨BitVec.udiv x.bv y.bv⟩, rfl, ?_⟩
  change (BitVec.udiv x.bv y.bv).toNat = x.bv.toNat / y.bv.toNat
  exact BitVec.toNat_udiv

theorem uscalar_rem_ok {ty : UScalarTy} (x y : UScalar ty)
    (h : y.val ≠ 0) :
    ∃ z : UScalar ty, (x % y : Result (UScalar ty)) = ok z ∧ z.val = x.val % y.val := by
  have hrem_def : (x % y : Result (UScalar ty)) = UScalar.rem x y := rfl
  rw [hrem_def]
  unfold UScalar.rem
  have hnz : (y.val != 0) = true := bne_iff_ne.mpr h
  rw [hnz]
  simp only [↓reduceIte]
  refine ⟨⟨BitVec.umod x.bv y.bv⟩, rfl, ?_⟩
  change (BitVec.umod x.bv y.bv).toNat = x.bv.toNat % y.bv.toNat
  exact BitVec.toNat_umod

theorem slice_index_ok {α : Type _} (s : Slice α) (i : Std.Usize)
    (h : i.val < s.val.length) :
    Slice.index_usize s i = ok (s.val[i.val]'h) := by
  simp [Slice.index_usize, List.getElem?_eq_getElem h]

theorem option_is_none_none {α : Type _} :
    core.option.Option.is_none (none : Option α) = true := rfl

theorem option_is_none_some {α : Type _} (x : α) :
    core.option.Option.is_none (some x) = false := rfl

theorem vec_new_val {α : Type _} : (alloc.vec.Vec.new α).val = [] := rfl

theorem vec_push_ok {α : Type _} (v : alloc.vec.Vec α) (x : α)
    (h : v.val.length < Usize.max) :
    ∃ v1 : alloc.vec.Vec α, alloc.vec.Vec.push v x = ok v1 ∧ v1.val = v.val ++ [x] := by
  unfold alloc.vec.Vec.push
  have hbool : (decide (List.length v.val + 1 ≤ U32.max) ||
                decide (List.length v.val + 1 ≤ Usize.max)) = true := by
    simp; exact Or.inr h
  simp only [hbool, ↓reduceDIte]
  exact ⟨_, rfl, by simp⟩

-- ============================================================================
-- 2. Mathematical Specification Lemmas
-- ============================================================================

theorem sortedDisjoint_allRangesValid {rs : List Range} (h : SortedDisjoint rs) :
    AllRangesValid rs := by
  induction rs with
  | nil => intro r hr; cases hr
  | cons r₁ rest ih =>
    cases rest with
    | nil =>
      intro r hr
      simp only [List.mem_singleton] at hr
      subst hr
      exact h
    | cons r₂ tail =>
      rcases h with ⟨hv₁, _, hrest⟩
      intro r hr
      simp only [List.mem_cons] at hr
      rcases hr with rfl | hmem
      · exact hv₁
      · exact ih hrest r (List.mem_cons.mpr hmem)

theorem sortedDisjoint_head_le_all {r₁ : Range} {rest : List Range}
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
    · have h2 : RangeEnd r₂ ≤ r.begin.val := ih hrest r hmem
      have hv2 : RangeValid r₂ := sortedDisjoint_allRangesValid hrest r₂ (by simp)
      unfold RangeEnd at hle h2 ⊢
      unfold RangeValid at hv2
      omega

theorem sortedDisjoint_end_le_begin_of_lt {rs : List Range} (h : SortedDisjoint rs) :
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
        exact sortedDisjoint_head_le_all h _ (List.getElem_mem (by simp at hj; omega))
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

theorem sortedDisjoint_begin_le_begin_of_le {rs : List Range} (h : SortedDisjoint rs)
    {i j : Nat} (hi : i < rs.length) (hj : j < rs.length) (hle : i ≤ j) :
    (rs[i]'hi).begin.val ≤ (rs[j]'hj).begin.val := by
  rcases Nat.eq_or_lt_of_le hle with rfl | hlt
  · exact le_refl _
  · have h1 := sortedDisjoint_end_le_begin_of_lt h hi hj hlt
    unfold RangeEnd at h1
    omega

theorem sortedDisjoint_append_singleton {rs : List Range} {g : Range}
    (hs : SortedDisjoint rs) (hg : RangeValid g)
    (hle : ∀ r ∈ rs, RangeEnd r ≤ g.begin.val) :
    SortedDisjoint (rs ++ [g]) := by
  induction rs with
  | nil => exact hg
  | cons r₁ rest ih =>
    cases rest with
    | nil =>
      exact ⟨hs, hle r₁ (by simp), hg⟩
    | cons r₂ tail =>
      rcases hs with ⟨hv₁, h12, hrest⟩
      refine ⟨hv₁, h12, ih hrest ?_⟩
      intro r hr
      exact hle r (by simp [hr])

theorem inRange_overlap {a b : Range} {addr : Nat}
    (ha : InRange a addr) (hb : InRange b addr) :
    RangesOverlap a b := by
  unfold InRange RangeEnd at ha hb
  unfold RangesOverlap RangeEnd
  omega

theorem rangeValid_of_noOverflow_pos {r : Range}
    (hpos : 0 < r.length.val) (hno : RangeNoOverflow r) : RangeValid r :=
  ⟨hpos, hno⟩

-- ============================================================================
-- 3. Core Helper Function Specifications
-- ============================================================================

theorem checked_add_u64_spec (a b : Std.U64) :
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

theorem check_round_down_u64_spec (val multiple : Std.U64) :
    ∃ res, check_round_down_u64 val multiple = ok res ∧
      match res with
      | none => multiple.val = 0
      | some s =>
          0 < multiple.val ∧
          s.val ≤ val.val ∧
          s.val % multiple.val = 0 := by
  unfold check_round_down_u64
  by_cases hm : multiple = 0#u64
  · simp only [hm, ↓reduceIte]
    refine ⟨none, rfl, ?_⟩
    simp
  · simp only [hm, ↓reduceIte]
    have hm_pos : 0 < multiple.val := by
      by_contra h0
      apply hm
      apply UScalar.eq_of_val_eq
      simp; omega
    obtain ⟨q, hq, hq_val⟩ := uscalar_div_ok val multiple (by omega)
    rw [hq, bind_ok]
    have hmul_le : q.val * multiple.val ≤ val.val := by
      rw [hq_val]
      exact Nat.div_mul_le_self val.val multiple.val
    have hval_max := u64_val_le_max val
    obtain ⟨p, hp, hp_val⟩ := u64_mul_ok q multiple (by omega)
    rw [hp, bind_ok]
    refine ⟨some p, rfl, hm_pos, by omega, ?_⟩
    rw [hp_val]
    exact Nat.mul_mod_left q.val multiple.val

theorem check_round_up_u64_spec (val multiple : Std.U64) :
    ∃ res, check_round_up_u64 val multiple = ok res ∧
      match res with
      | none => True
      | some s =>
          0 < multiple.val ∧
          val.val ≤ s.val ∧
          s.val % multiple.val = 0 := by
  unfold check_round_up_u64
  by_cases hm : multiple = 0#u64
  · simp only [hm, ↓reduceIte]
    exact ⟨none, rfl, trivial⟩
  · simp only [hm, ↓reduceIte]
    have hm_pos : 0 < multiple.val := by
      by_contra h0
      apply hm
      apply UScalar.eq_of_val_eq
      simp; omega
    obtain ⟨rem, hrem, hrem_val⟩ := uscalar_rem_ok val multiple (by omega)
    rw [hrem, bind_ok]
    by_cases hr0 : rem = 0#u64
    · simp only [hr0, ↓reduceIte]
      have hmod0 : val.val % multiple.val = 0 := by
        rw [← hrem_val, hr0]; simp
      exact ⟨some val, rfl, hm_pos, le_refl _, hmod0⟩
    · simp only [hr0, ↓reduceIte]
      have hrem_lt : rem.val < multiple.val := by
        rw [hrem_val]; exact Nat.mod_lt val.val hm_pos
      obtain ⟨delta, hdelta, hdelta_val⟩ := u64_sub_ok multiple rem (by omega)
      rw [hdelta, bind_ok]
      have hdelta_max := u64_val_le_max delta
      obtain ⟨lim, hlim, hlim_val⟩ := u64_sub_ok core.num.U64.MAX delta (by rw [u64_MAX_val]; exact hdelta_max)
      rw [hlim, bind_ok]
      rw [u64_MAX_val] at hlim_val
      by_cases hgt : val > lim
      · simp only [hgt, ↓reduceIte]
        exact ⟨none, rfl, trivial⟩
      · simp only [hgt, ↓reduceIte]
        have hle_lim : val.val ≤ lim.val := by scalar_tac
        obtain ⟨s, hs, hs_val⟩ := u64_add_ok val delta (by omega)
        rw [hs, bind_ok]
        refine ⟨some s, rfl, hm_pos, by omega, ?_⟩
        have hdiv := Nat.div_add_mod val.val multiple.val
        have hs_eq : s.val = (val.val / multiple.val + 1) * multiple.val := by
          have : (val.val / multiple.val + 1) * multiple.val =
              multiple.val * (val.val / multiple.val) + multiple.val := by
            rw [Nat.add_mul, Nat.one_mul, Nat.mul_comm]
          omega
        rw [hs_eq]
        exact Nat.mul_mod_left _ _

theorem is_overlap_spec (a b : Range) (ha : RangeValid a) (hb : RangeValid b) :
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
  | none =>
    unfold RangeValid RangeEnd at ha; omega
  | some ea =>
    dsimp only
    obtain ⟨hea_val, _⟩ := hoa_spec
    obtain ⟨ob, hob, hob_spec⟩ := checked_add_u64_spec b.begin b.length
    rw [hob, bind_ok]
    cases ob with
    | none =>
      unfold RangeValid RangeEnd at hb; omega
    | some eb =>
      dsimp only
      obtain ⟨heb_val, _⟩ := hob_spec
      by_cases h1 : ea <= b.begin
      · simp only [h1, ↓reduceIte]
        have h1_nat : ea.val ≤ b.begin.val := by scalar_tac
        refine ⟨false, rfl, ?_⟩
        simp only [Bool.false_eq_true, false_iff]
        unfold RangesOverlap RangeEnd
        omega
      · simp only [h1, ↓reduceIte]
        have h1_nat : b.begin.val < ea.val := by scalar_tac
        by_cases h2 : eb <= a.begin
        · simp only [h2, ↓reduceIte]
          have h2_nat : eb.val ≤ a.begin.val := by scalar_tac
          refine ⟨false, rfl, ?_⟩
          simp only [Bool.false_eq_true, false_iff]
          unfold RangesOverlap RangeEnd
          omega
        · simp only [h2, ↓reduceIte]
          have h2_nat : a.begin.val < eb.val := by scalar_tac
          refine ⟨true, rfl, ?_⟩
          simp only [true_iff]
          exact ⟨ha.1, hb.1, by unfold RangeEnd; omega, by unfold RangeEnd; omega⟩

theorem is_covered_by_spec (a b : Range) (ha : RangeNoOverflow a) (hb : RangeNoOverflow b) :
    ∃ res, is_covered_by a b = ok res ∧
      (res = true ↔ b.begin.val ≤ a.begin.val ∧ RangeEnd a ≤ RangeEnd b) := by
  unfold is_covered_by
  obtain ⟨oa, hoa, hoa_spec⟩ := checked_add_u64_spec a.begin a.length
  rw [hoa, bind_ok]
  cases oa with
  | none =>
    unfold RangeNoOverflow RangeEnd at ha; omega
  | some ea =>
    dsimp only
    obtain ⟨hea_val, _⟩ := hoa_spec
    obtain ⟨ob, hob, hob_spec⟩ := checked_add_u64_spec b.begin b.length
    rw [hob, bind_ok]
    cases ob with
    | none =>
      unfold RangeNoOverflow RangeEnd at hb; omega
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

-- ============================================================================
-- 4. Theorem 1: `align_requested_range_spec`
-- ============================================================================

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
  unfold align_requested_range
  obtain ⟨o, ho, ho_spec⟩ := checked_add_u64_spec range.begin range.length
  rw [ho, bind_ok]
  cases o with
  | none => exact ⟨none, rfl, trivial⟩
  | some e =>
    dsimp only
    obtain ⟨he_val, he_max⟩ := ho_spec
    obtain ⟨o1, ho1, ho1_spec⟩ := check_round_down_u64_spec range.begin alignment
    rw [ho1, bind_ok]
    cases o1 with
    | none => exact ⟨none, rfl, trivial⟩
    | some s =>
      dsimp only
      obtain ⟨halign_pos, hs_le, hs_mod⟩ := ho1_spec
      obtain ⟨o2, ho2, ho2_spec⟩ := check_round_up_u64_spec e alignment
      rw [ho2, bind_ok]
      cases o2 with
      | none => exact ⟨none, rfl, trivial⟩
      | some e1 =>
        dsimp only
        obtain ⟨_, he_le_e1, he1_mod⟩ := ho2_spec
        obtain ⟨len, hlen, hlen_val⟩ := u64_sub_ok e1 s (by omega)
        rw [hlen, bind_ok]
        refine ⟨some { begin := s, length := len }, rfl, ?_⟩
        have he1_max := u64_val_le_max e1
        have hend : RangeEnd { begin := s, length := len } = e1.val := by
          unfold RangeEnd; dsimp; omega
        refine ⟨halign_pos, ?_, hs_mod, ?_, ?_⟩
        · unfold RangeNoOverflow; rw [hend]; exact he1_max
        · rw [hend]; exact he1_mod
        · intro addr haddr
          unfold InRange RangeEnd at haddr ⊢
          dsimp
          omega

-- ============================================================================
-- 5. Theorem 2: `subtract_ranges_spec`
-- ============================================================================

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
  unfold subtract_ranges
  obtain ⟨oa, hoa, hoa_spec⟩ := checked_add_u64_spec a.begin a.length
  rw [hoa, bind_ok]
  cases oa with
  | none =>
    refine ⟨none, rfl, ?_⟩
    intro ⟨ha, _⟩
    unfold RangeNoOverflow RangeEnd at ha
    omega
  | some ea =>
    dsimp only
    obtain ⟨hea_val, hea_max⟩ := hoa_spec
    obtain ⟨ob, hob, hob_spec⟩ := checked_add_u64_spec b.begin b.length
    rw [hob, bind_ok]
    cases ob with
    | none =>
      refine ⟨none, rfl, ?_⟩
      intro ⟨_, hb⟩
      unfold RangeNoOverflow RangeEnd at hb
      omega
    | some eb =>
      dsimp only
      obtain ⟨heb_val, heb_max⟩ := hob_spec
      have hleft : ∃ left_len : Std.U64,
          (if b.begin > a.begin then
            do
            let left_end ← if b.begin < ea then ok b.begin else ok ea
            left_end - a.begin
           else ok 0#u64) = ok left_len ∧
          a.begin.val + left_len.val ≤ ea.val ∧
          (left_len.val > 0 → a.begin.val + left_len.val ≤ b.begin.val) ∧
          (∀ addr, InRange { a with length := left_len } addr ↔
            a.begin.val ≤ addr ∧ addr < ea.val ∧ addr < b.begin.val) := by
        by_cases hba : b.begin > a.begin
        · simp only [hba, ↓reduceIte]
          have hba_nat : a.begin.val < b.begin.val := by scalar_tac
          by_cases hbe : b.begin < ea
          · simp only [hbe, ↓reduceIte, bind_ok]
            have hbe_nat : b.begin.val < ea.val := by scalar_tac
            obtain ⟨l, hl, hl_val⟩ := u64_sub_ok b.begin a.begin (by omega)
            refine ⟨l, hl, by omega, by omega, ?_⟩
            intro addr; unfold InRange RangeEnd; dsimp; omega
          · simp only [hbe, ↓reduceIte, bind_ok]
            have hbe_nat : ea.val ≤ b.begin.val := by scalar_tac
            obtain ⟨l, hl, hl_val⟩ := u64_sub_ok ea a.begin (by omega)
            refine ⟨l, hl, by omega, by omega, ?_⟩
            intro addr; unfold InRange RangeEnd; dsimp; omega
        · simp only [hba, ↓reduceIte]
          have hba_nat : b.begin.val ≤ a.begin.val := by scalar_tac
          refine ⟨0#u64, rfl, by simp; omega, by simp, ?_⟩
          intro addr; unfold InRange RangeEnd; simp; omega
      obtain ⟨left_len, hleft_eq, hleft_end_le, hleft_le_b, hleft_in⟩ := hleft
      rw [hleft_eq, bind_ok]
      have hright : ∃ right : Range,
          (if eb < ea then
            do
            let right_begin ← if eb > a.begin then ok eb else ok a.begin
            let i1 ← ea - right_begin
            ok (some ({ a with length := left_len }, ({ begin := right_begin, length := i1 } : Range)))
           else ok (some ({ a with length := left_len }, ({ begin := ea, length := 0#u64 } : Range)))) =
            ok (some ({ a with length := left_len }, right)) ∧
          RangeNoOverflow right ∧
          (right.length.val > 0 → eb.val ≤ right.begin.val) ∧
          (∀ addr, InRange right addr ↔
            a.begin.val ≤ addr ∧ addr < ea.val ∧ eb.val ≤ addr) := by
        by_cases heb_ea : eb < ea
        · simp only [heb_ea, ↓reduceIte]
          have heb_ea_nat : eb.val < ea.val := by scalar_tac
          by_cases heb_ab : eb > a.begin
          · simp only [heb_ab, ↓reduceIte, bind_ok]
            have heb_ab_nat : a.begin.val < eb.val := by scalar_tac
            obtain ⟨rlen, hrlen, hrlen_val⟩ := u64_sub_ok ea eb (by omega)
            rw [hrlen, bind_ok]
            refine ⟨{ begin := eb, length := rlen }, rfl, ?_, by dsimp; omega, ?_⟩
            · unfold RangeNoOverflow RangeEnd; dsimp; omega
            · intro addr; unfold InRange RangeEnd; dsimp; omega
          · simp only [heb_ab, ↓reduceIte, bind_ok]
            have heb_ab_nat : eb.val ≤ a.begin.val := by scalar_tac
            obtain ⟨rlen, hrlen, hrlen_val⟩ := u64_sub_ok ea a.begin (by omega)
            rw [hrlen, bind_ok]
            refine ⟨{ begin := a.begin, length := rlen }, rfl, ?_, by dsimp; omega, ?_⟩
            · unfold RangeNoOverflow RangeEnd; dsimp; omega
            · intro addr; unfold InRange RangeEnd; dsimp; omega
        · simp only [heb_ea, ↓reduceIte]
          have heb_ea_nat : ea.val ≤ eb.val := by scalar_tac
          refine ⟨{ begin := ea, length := 0#u64 }, rfl, ?_, by simp, ?_⟩
          · unfold RangeNoOverflow RangeEnd; simp; omega
          · intro addr; unfold InRange RangeEnd; simp; omega
      obtain ⟨right, hright_eq, hright_no, hright_ge_eb, hright_in⟩ := hright
      refine ⟨some ({ a with length := left_len }, right), hright_eq, ?_, hright_no, ?_, ?_⟩
      · unfold RangeNoOverflow RangeEnd; dsimp; omega
      · intro hov
        rcases hov with ⟨hl_pos, hr_pos, _, hrb_lt⟩
        have h1 := hleft_le_b hl_pos
        have h2 := hright_ge_eb hr_pos
        unfold RangeEnd at hrb_lt
        dsimp at hrb_lt
        omega
      · intro addr
        rw [hleft_in, hright_in]
        unfold InRange RangeEnd
        omega

-- ============================================================================
-- 6. Theorem 3: `find_range_to_delete_spec`
-- ============================================================================

theorem any_overlap_loop_spec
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
    have heq : i.val = ranges.val.length := by omega
    have hbody : any_overlap_loop.body ranges target i = ok (.done false) := by
      unfold any_overlap_loop.body
      have hnotlt : ¬ (i < Slice.len ranges) := by
        have hlen := slice_len_val ranges
        scalar_tac
      simp [hnotlt]
    refine ⟨false, ?_, ?_⟩
    · unfold any_overlap_loop
      exact loop_done _ i _ hbody
    · simp only [Bool.false_eq_true, false_iff]
      rintro ⟨k, hk, hle, _⟩
      omega
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < ranges.val.length := by omega
    have hlt_u : i < Slice.len ranges := by
      have hlen := slice_len_val ranges
      scalar_tac
    have hidx := slice_index_ok ranges i hlt
    have hv : RangeValid (ranges.val[i.val]'hlt) := hr _ (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := is_overlap_spec target (ranges.val[i.val]'hlt) ht hv
    cases b with
    | true =>
      have hbody : any_overlap_loop.body ranges target i = ok (.done true) := by
        unfold any_overlap_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb]
      refine ⟨true, ?_, ?_⟩
      · unfold any_overlap_loop
        exact loop_done _ i _ hbody
      · simp only [true_iff]
        exact ⟨i.val, hlt, le_refl _, hb_iff.mp rfl⟩
    | false =>
      have hmax := slice_length_le_max ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hbody : any_overlap_loop.body ranges target i = ok (.cont i2) := by
        unfold any_overlap_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      obtain ⟨res, hres, hres_iff⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
      refine ⟨res, ?_, ?_⟩
      · unfold any_overlap_loop at hres ⊢
        rw [loop_cont _ i i2 hbody]
        exact hres
      · rw [hres_iff]
        have hno_i : ¬ RangesOverlap target (ranges.val[i.val]'hlt) := by
          intro hov; exact Bool.noConfusion (hb_iff.mpr hov)
        constructor
        · rintro ⟨k, hk, hle, hov⟩
          exact ⟨k, hk, by simp at hi2_val; omega, hov⟩
        · rintro ⟨k, hk, hle, hov⟩
          have hne : k ≠ i.val := by
            intro heq; subst heq; exact hno_i hov
          exact ⟨k, hk, by simp at hi2_val; omega, hov⟩

theorem any_overlap_spec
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
  · rintro ⟨k, hk, _, hov⟩
    exact ⟨ranges.val[k]'hk, List.getElem_mem hk, hov⟩
  · rintro ⟨r, hmem, hov⟩
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
    exact ⟨k, hk, by simp, hov⟩

theorem find_range_to_delete_loop_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      ∃ res, find_range_to_delete_loop old_ranges new_ranges i = ok res ∧
        match res with
        | none =>
            ∀ k : Nat, (hk : k < old_ranges.val.length) → i.val ≤ k →
              ∃ nr ∈ new_ranges.val, RangesOverlap (old_ranges.val[k]'hk) nr
        | some r =>
            r ∈ old_ranges.val ∧
            ∀ nr ∈ new_ranges.val, ¬ RangesOverlap r nr := by
  intro fuel
  induction fuel with
  | zero =>
    intro i hi hfuel
    have hbody : find_range_to_delete_loop.body old_ranges new_ranges i = ok (.done none) := by
      unfold find_range_to_delete_loop.body
      have hnotlt : ¬ (i < Slice.len old_ranges) := by
        have hlen := slice_len_val old_ranges
        scalar_tac
      simp [hnotlt]
    refine ⟨none, ?_, fun k hk hle => by omega⟩
    unfold find_range_to_delete_loop
    exact loop_done _ i _ hbody
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < old_ranges.val.length := by omega
    have hlt_u : i < Slice.len old_ranges := by
      have hlen := slice_len_val old_ranges
      scalar_tac
    have hidx := slice_index_ok old_ranges i hlt
    set old_r := old_ranges.val[i.val]'hlt
    have hv : RangeValid old_r := hold _ (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := any_overlap_spec new_ranges old_r hnew hv
    cases b with
    | false =>
      have hbody : find_range_to_delete_loop.body old_ranges new_ranges i = ok (.done (some old_r)) := by
        unfold find_range_to_delete_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true]
      refine ⟨some old_r, ?_, List.getElem_mem hlt, ?_⟩
      · unfold find_range_to_delete_loop
        exact loop_done _ i _ hbody
      · intro nr hnr hov
        exact Bool.noConfusion (hb_iff.mpr ⟨nr, hnr, hov⟩)
    | true =>
      have hmax := slice_length_le_max old_ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      have hbody : find_range_to_delete_loop.body old_ranges new_ranges i = ok (.cont i2) := by
        unfold find_range_to_delete_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, ↓reduceIte, hi2]
      obtain ⟨res, hres, hspec⟩ := ih i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega)
      refine ⟨res, ?_, ?_⟩
      · unfold find_range_to_delete_loop at hres ⊢
        rw [loop_cont _ i i2 hbody]
        exact hres
      · cases res with
        | some r => exact hspec
        | none =>
          intro k hk hle
          rcases Nat.eq_or_lt_of_le hle with rfl | hgt
          · exact hb_iff.mp rfl
          · exact hspec k hk (by simp at hi2_val; omega)

theorem find_range_to_delete_full_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_range_to_delete old_ranges new_ranges = .ok res ∧
      match res with
      | none => ∀ r ∈ old_ranges.val, ∃ nr ∈ new_ranges.val, RangesOverlap r nr
      | some r =>
          r ∈ old_ranges.val ∧
          ∀ nr ∈ new_ranges.val, ¬ RangesOverlap r nr := by
  unfold find_range_to_delete
  obtain ⟨res, hres, hspec⟩ := find_range_to_delete_loop_spec old_ranges new_ranges hold hnew
    old_ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  cases res with
  | some r => exact hspec
  | none =>
    intro r hr
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
    exact hspec k hk (by simp)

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
  obtain ⟨res, hres, hspec⟩ := find_range_to_delete_full_spec old_ranges new_ranges hold hnew
  refine ⟨res, hres, ?_⟩
  cases res with
  | none => trivial
  | some r => exact hspec

-- ============================================================================
-- 7. Theorem 4: `find_range_to_shorten_spec`
-- ============================================================================

def OverlapSpanInv (old_r : Range) (new_ranges : Slice Range)
    (span : Option (Std.U64 × Std.U64)) (n : Nat) : Prop :=
  match span with
  | none =>
      ∀ k : Nat, (hk : k < new_ranges.val.length) → k < n →
        ¬ RangesOverlap old_r (new_ranges.val[k]'hk)
  | some (min_b, max_e) =>
      (∀ k : Nat, (hk : k < new_ranges.val.length) → k < n →
        RangesOverlap old_r (new_ranges.val[k]'hk) →
        min_b.val ≤ (new_ranges.val[k]'hk).begin.val ∧
        RangeEnd (new_ranges.val[k]'hk) ≤ max_e.val) ∧
      (∃ k₁ : Nat, ∃ hk₁ : k₁ < new_ranges.val.length, k₁ < n ∧
        RangesOverlap old_r (new_ranges.val[k₁]'hk₁) ∧
        (new_ranges.val[k₁]'hk₁).begin.val = min_b.val) ∧
      (∃ k₂ : Nat, ∃ hk₂ : k₂ < new_ranges.val.length, k₂ < n ∧
        RangesOverlap old_r (new_ranges.val[k₂]'hk₂) ∧
        RangeEnd (new_ranges.val[k₂]'hk₂) = max_e.val)

theorem overlap_span_loop_spec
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
    have hbody : overlap_span_loop.body old_r new_ranges span i = ok (.done span) := by
      unfold overlap_span_loop.body
      have hnotlt : ¬ (i < Slice.len new_ranges) := by
        have hlen := slice_len_val new_ranges
        scalar_tac
      simp [hnotlt]
    refine ⟨span, ?_, ?_⟩
    · unfold overlap_span_loop
      exact loop_done _ (span, i) _ hbody
    · rwa [← heq]
  | succ fuel ih =>
    intro span i hi hfuel hinv
    have hlt : i.val < new_ranges.val.length := by omega
    have hlt_u : i < Slice.len new_ranges := by
      have hlen := slice_len_val new_ranges
      scalar_tac
    have hidx := slice_index_ok new_ranges i hlt
    set nr := new_ranges.val[i.val]'hlt
    have hvnr : RangeValid nr := hnew _ (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := is_overlap_spec old_r nr hold hvnr
    have hmax := slice_length_le_max new_ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    cases b with
    | false =>
      have hbody : overlap_span_loop.body old_r new_ranges span i = ok (.cont (span, i2)) := by
        unfold overlap_span_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, Bool.false_eq_true, hi2]
      have hinv' : OverlapSpanInv old_r new_ranges span i2.val := by
        have hno : ¬ RangesOverlap old_r nr := fun hov => Bool.noConfusion (hb_iff.mpr hov)
        cases span with
        | none =>
          intro k hk hkn hov
          have hne : k ≠ i.val := by intro heq; subst heq; exact hno hov
          exact hinv k hk (by simp at hi2_val; omega) hov
        | some p =>
          rcases p with ⟨mb, me⟩
          rcases hinv with ⟨hall, ⟨k₁, hk₁, hk₁n, hov₁, heq₁⟩, ⟨k₂, hk₂, hk₂n, hov₂, heq₂⟩⟩
          refine ⟨?_, ⟨k₁, hk₁, by simp at hi2_val; omega, hov₁, heq₁⟩,
            ⟨k₂, hk₂, by simp at hi2_val; omega, hov₂, heq₂⟩⟩
          intro k hk hkn hov
          have hne : k ≠ i.val := by intro heq; subst heq; exact hno hov
          exact hall k hk (by simp at hi2_val; omega) hov
      obtain ⟨res, hres, hspec⟩ := ih span i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hinv'
      refine ⟨res, ?_, hspec⟩
      unfold overlap_span_loop at hres ⊢
      rw [loop_cont _ (span, i) (span, i2) hbody]
      exact hres
    | true =>
      have hov_i : RangesOverlap old_r nr := hb_iff.mp rfl
      obtain ⟨nr_end, hnr_end, hnr_end_val⟩ := u64_add_ok nr.begin nr.length hvnr.2
      have hstep : ∃ span1 : Option (Std.U64 × Std.U64),
          overlap_span_loop.body old_r new_ranges span i = ok (.cont (span1, i2)) ∧
          OverlapSpanInv old_r new_ranges span1 i2.val := by
        cases span with
        | none =>
          refine ⟨some (nr.begin, nr_end), ?_, ?_, ?_, ?_⟩
          · unfold overlap_span_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, hnr_end, hi2]
            simp
          · intro k hk hkn hov
            by_cases hki : k = i.val
            · subst hki
              change nr.begin.val ≤ nr.begin.val ∧ RangeEnd nr ≤ nr_end.val
              exact ⟨le_refl _, by unfold RangeEnd; omega⟩
            · exfalso
              exact hinv k hk (by simp at hi2_val; omega) hov
          · exact ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, rfl⟩
          · exact ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, by
              change RangeEnd nr = nr_end.val; unfold RangeEnd; omega⟩
        | some p =>
          rcases p with ⟨cur_min, cur_max⟩
          rcases hinv with ⟨hall, ⟨k₁, hk₁, hk₁n, hov₁, heq₁⟩, ⟨k₂, hk₂, hk₂n, hov₂, heq₂⟩⟩
          let next_min := if nr.begin < cur_min then nr.begin else cur_min
          let next_max := if nr_end > cur_max then nr_end else cur_max
          refine ⟨some (next_min, next_max), ?_, ?_⟩
          · unfold overlap_span_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb, hnr_end, hi2]
            by_cases h1 : nr.begin < cur_min <;> by_cases h2 : nr_end > cur_max
            · have h1n : nr.begin.val < cur_min.val := by scalar_tac
              have h2n : cur_max.val < nr_end.val := by scalar_tac
              simp [next_min, next_max, h1n, h2n]
            · have h1n : nr.begin.val < cur_min.val := by scalar_tac
              have h2n : ¬ (cur_max.val < nr_end.val) := by scalar_tac
              simp [next_min, next_max, h1n, h2n]
            · have h1n : ¬ (nr.begin.val < cur_min.val) := by scalar_tac
              have h2n : cur_max.val < nr_end.val := by scalar_tac
              simp [next_min, next_max, h1n, h2n]
            · have h1n : ¬ (nr.begin.val < cur_min.val) := by scalar_tac
              have h2n : ¬ (cur_max.val < nr_end.val) := by scalar_tac
              simp [next_min, next_max, h1n, h2n]
          · have hmin_le1 : next_min.val ≤ nr.begin.val := by
              dsimp [next_min]; split_ifs with h1
              · exact le_refl _
              · scalar_tac
            have hmin_le2 : next_min.val ≤ cur_min.val := by
              dsimp [next_min]; split_ifs with h1
              · scalar_tac
              · exact le_refl _
            have hmax_ge1 : nr_end.val ≤ next_max.val := by
              dsimp [next_max]; split_ifs with h2
              · exact le_refl _
              · scalar_tac
            have hmax_ge2 : cur_max.val ≤ next_max.val := by
              dsimp [next_max]; split_ifs with h2
              · scalar_tac
              · exact le_refl _
            refine ⟨?_, ?_, ?_⟩
            · intro k hk hkn hov
              by_cases hki : k = i.val
              · subst hki
                change next_min.val ≤ nr.begin.val ∧ RangeEnd nr ≤ next_max.val
                exact ⟨hmin_le1, by unfold RangeEnd; omega⟩
              · have ⟨h1, h2⟩ := hall k hk (by simp at hi2_val; omega) hov
                exact ⟨le_trans hmin_le2 h1, le_trans h2 hmax_ge2⟩
            · by_cases h1 : nr.begin < cur_min
              · exact ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, by
                  change nr.begin.val = next_min.val; dsimp [next_min]; simp [h1]⟩
              · exact ⟨k₁, hk₁, by simp at hi2_val; omega, hov₁, by dsimp [next_min]; simp [h1, heq₁]⟩
            · by_cases h2 : nr_end > cur_max
              · exact ⟨i.val, hlt, by simp at hi2_val; omega, hov_i, by
                  change RangeEnd nr = next_max.val; dsimp [next_max]; simp [h2]; unfold RangeEnd; omega⟩
              · exact ⟨k₂, hk₂, by simp at hi2_val; omega, hov₂, by dsimp [next_max]; simp [h2, heq₂]⟩

      obtain ⟨span1, hbody, hinv'⟩ := hstep
      obtain ⟨res, hres, hspec⟩ := ih span1 i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hinv'
      refine ⟨res, ?_, hspec⟩
      unfold overlap_span_loop at hres ⊢
      rw [loop_cont _ (span, i) (span1, i2) hbody]
      exact hres

theorem overlap_span_spec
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
  have hinv0 : OverlapSpanInv old_r new_ranges none 0 := by
    intro k _ hlt; omega
  obtain ⟨res, hres, hspec⟩ :=
    overlap_span_loop_spec old_r new_ranges hold hnew
      new_ranges.val.length none 0#usize (by simp) (by simp) hinv0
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

theorem shorten_right_valid
    (old_r : Range) (old_ranges new_ranges : Slice Range)
    (max_end old_end : Std.U64)
    (hmem : old_r ∈ old_ranges.val)
    (hv : RangeValid old_r)
    (hold_end : old_end.val = RangeEnd old_r)
    (hspan : ∀ nr ∈ new_ranges.val, RangesOverlap old_r nr →
      RangeEnd nr ≤ max_end.val)
    (hlt : max_end.val < old_end.val)
    (hgt : old_r.begin.val < max_end.val)
    (len : Std.U64) (hlen : len.val = max_end.val - old_r.begin.val) :
    let new_r : Range := { old_r with length := len }
    old_r ∈ old_ranges.val ∧
    RangeValid new_r ∧
    old_r.begin.val ≤ new_r.begin.val ∧
    RangeEnd new_r ≤ RangeEnd old_r ∧
    new_r ≠ old_r ∧
    (new_r.begin = old_r.begin ∨ RangeEnd new_r = RangeEnd old_r) ∧
    ∀ addr, InRange old_r addr → ¬ InRange new_r addr →
      ¬ InRangeList new_ranges.val addr := by
  dsimp only
  unfold RangeEnd at hold_end
  refine ⟨hmem, ?_, le_refl _, ?_, ?_, Or.inl rfl, ?_⟩
  · unfold RangeValid RangeEnd at hv ⊢; dsimp; omega
  · unfold RangeEnd; dsimp; omega
  · intro heq
    have hlen_eq : len.val = old_r.length.val := congrArg (fun r => r.length.val) heq
    omega
  · intro addr hin hnot hinlist
    rcases hinlist with ⟨nr, hnr, haddr_nr⟩
    have hov : RangesOverlap old_r nr := inRange_overlap hin haddr_nr
    have hle := hspan nr hnr hov
    unfold InRange RangeEnd at hin hnot haddr_nr hle
    dsimp at hnot
    omega

theorem find_range_to_shorten_loop_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      ∃ res, find_range_to_shorten_loop old_ranges new_ranges i = ok res ∧
        match res with
        | none =>
            ∀ k : Nat, (hk : k < old_ranges.val.length) → i.val ≤ k →
              (∃ nr ∈ new_ranges.val, RangesOverlap (old_ranges.val[k]'hk) nr) →
              (∃ nr₁ ∈ new_ranges.val, RangesOverlap (old_ranges.val[k]'hk) nr₁ ∧
                nr₁.begin.val ≤ (old_ranges.val[k]'hk).begin.val) ∧
              (∃ nr₂ ∈ new_ranges.val, RangesOverlap (old_ranges.val[k]'hk) nr₂ ∧
                RangeEnd (old_ranges.val[k]'hk) ≤ RangeEnd nr₂)
        | some (old_r, new_r) =>
            old_r ∈ old_ranges.val ∧
            RangeValid new_r ∧
            old_r.begin.val ≤ new_r.begin.val ∧
            RangeEnd new_r ≤ RangeEnd old_r ∧
            new_r ≠ old_r ∧
            (new_r.begin = old_r.begin ∨ RangeEnd new_r = RangeEnd old_r) ∧
            ∀ addr, InRange old_r addr → ¬ InRange new_r addr →
              ¬ InRangeList new_ranges.val addr := by
  intro fuel
  induction fuel with
  | zero =>
    intro i hi hfuel
    have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i = ok (.done none) := by
      unfold find_range_to_shorten_loop.body
      have hnotlt : ¬ (i < Slice.len old_ranges) := by
        have hlen := slice_len_val old_ranges
        scalar_tac
      simp [hnotlt]
    refine ⟨none, ?_, fun k hk hle _ => by omega⟩
    unfold find_range_to_shorten_loop
    exact loop_done _ i _ hbody
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < old_ranges.val.length := by omega
    have hlt_u : i < Slice.len old_ranges := by
      have hlen := slice_len_val old_ranges
      scalar_tac
    have hidx := slice_index_ok old_ranges i hlt
    set old_r := old_ranges.val[i.val]'hlt
    have hv : RangeValid old_r := hold _ (List.getElem_mem hlt)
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
        rw [loop_cont _ i i2 hbody]
        exact hres
      · cases res with
        | some p => exact hspec
        | none =>
          intro k hk hle hov
          rcases Nat.eq_or_lt_of_le hle with rfl | hgt
          · rcases hov with ⟨nr, hnr, hov'⟩
            exact False.elim (ho_spec nr hnr hov')
          · exact hspec k hk (by simp at hi2_val; omega) hov
    | some p =>
      rcases p with ⟨min_begin, max_end⟩
      rcases ho_spec with ⟨ho_bound, ⟨nr₁, hnr₁, hov₁, hbeq₁⟩, ⟨nr₂, hnr₂, hov₂, heeq₂⟩⟩
      have hmin_lt_end : min_begin.val < old_end.val := by
        unfold RangesOverlap RangeEnd at hov₁; omega
      have hbeg_lt_max : old_r.begin.val < max_end.val := by
        unfold RangesOverlap at hov₂; unfold RangeEnd at hov₂ heeq₂; omega
      by_cases h1 : min_begin > old_r.begin
      · have h1_nat : old_r.begin.val < min_begin.val := by scalar_tac
        have h2_nat : min_begin.val < old_end.val := hmin_lt_end
        obtain ⟨len, hlen, hlen_val⟩ := u64_sub_ok old_end min_begin (by omega)
        let new_r : Range := { begin := min_begin, length := len }
        have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i =
            ok (.done (some (old_r, new_r))) := by
          unfold find_range_to_shorten_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hold_end, ho]
          simp [h1_nat, h2_nat, hlen, new_r]
        refine ⟨some (old_r, new_r), ?_, List.getElem_mem hlt, ?_, ?_, ?_, ?_, ?_, ?_⟩
        · unfold find_range_to_shorten_loop
          exact loop_done _ i _ hbody
        · unfold RangeValid RangeEnd at hv ⊢; dsimp [new_r]; omega
        · dsimp [new_r]; omega
        · unfold RangeEnd; dsimp [new_r]; omega
        · intro heq
          have hbeq : min_begin.val = old_r.begin.val := congrArg (fun r => r.begin.val) heq
          omega
        · right; unfold RangeEnd; dsimp [new_r]; omega
        · intro addr hin hnot hinlist
          rcases hinlist with ⟨nr, hnr, haddr_nr⟩
          have hov : RangesOverlap old_r nr := inRange_overlap hin haddr_nr
          have ⟨hmin_le, _⟩ := ho_bound nr hnr hov
          unfold InRange RangeEnd at hin hnot haddr_nr
          dsimp [new_r] at hnot
          omega
      · have h1_nat : ¬ (old_r.begin.val < min_begin.val) := by scalar_tac
        by_cases h3 : max_end < old_end
        · have h3_nat : max_end.val < old_end.val := by scalar_tac
          have h4_nat : old_r.begin.val < max_end.val := hbeg_lt_max
          obtain ⟨len, hlen, hlen_val⟩ := u64_sub_ok max_end old_r.begin (by omega)
          have hbody : find_range_to_shorten_loop.body old_ranges new_ranges i =
              ok (.done (some (old_r, { old_r with length := len }))) := by
            unfold find_range_to_shorten_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hold_end, ho]
            simp [h1_nat, h3_nat, h4_nat, hlen]
          refine ⟨some (old_r, { old_r with length := len }), ?_, ?_⟩
          · unfold find_range_to_shorten_loop
            exact loop_done _ i _ hbody
          · exact shorten_right_valid old_r old_ranges new_ranges max_end old_end
              (List.getElem_mem hlt) hv hold_end_val
              (fun nr hnr hov => (ho_bound nr hnr hov).2) h3_nat h4_nat len hlen_val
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
              · exact ⟨⟨nr₁, hnr₁, hov₁, by change nr₁.begin.val ≤ old_r.begin.val; omega⟩,
                  ⟨nr₂, hnr₂, hov₂, by
                    change RangeEnd old_r ≤ RangeEnd nr₂
                    unfold RangeEnd at heeq₂ ⊢; omega⟩⟩
              · exact hspec k hk (by simp at hi2_val; omega) hov

theorem find_range_to_shorten_full_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_range_to_shorten old_ranges new_ranges = .ok res ∧
      match res with
      | none =>
          ∀ r ∈ old_ranges.val,
            (∃ nr ∈ new_ranges.val, RangesOverlap r nr) →
            (∃ nr₁ ∈ new_ranges.val, RangesOverlap r nr₁ ∧ nr₁.begin.val ≤ r.begin.val) ∧
            (∃ nr₂ ∈ new_ranges.val, RangesOverlap r nr₂ ∧ RangeEnd r ≤ RangeEnd nr₂)
      | some (old_r, new_r) =>
          old_r ∈ old_ranges.val ∧
          RangeValid new_r ∧
          old_r.begin.val ≤ new_r.begin.val ∧
          RangeEnd new_r ≤ RangeEnd old_r ∧
          new_r ≠ old_r ∧
          (new_r.begin = old_r.begin ∨ RangeEnd new_r = RangeEnd old_r) ∧
          ∀ addr, InRange old_r addr → ¬ InRange new_r addr →
            ¬ InRangeList new_ranges.val addr := by
  unfold find_range_to_shorten
  obtain ⟨res, hres, hspec⟩ := find_range_to_shorten_loop_spec old_ranges new_ranges hold hnew
    old_ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  cases res with
  | some p => exact hspec
  | none =>
    intro r hr hov
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
    exact hspec k hk (by simp) hov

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
  obtain ⟨res, hres, hspec⟩ := find_range_to_shorten_full_spec old_ranges new_ranges hold hnew
  refine ⟨res, hres, ?_⟩
  cases res with
  | none => trivial
  | some p => exact hspec

-- ============================================================================
-- 8. Theorem 5: `find_best_split_spec`
-- ============================================================================

def ValidSplitGap (old_r : Range) (new_ranges : Slice Range) (gap : Range) : Prop :=
  RangeValid gap ∧
  old_r.begin.val < gap.begin.val ∧
  RangeEnd gap < RangeEnd old_r ∧
  ∀ nr ∈ new_ranges.val, ¬ RangesOverlap gap nr

def GapScanInv (old_r : Range) (new_ranges : Slice Range)
    (state : GapScanState) (n : Nat) : Prop :=
  (∀ gap, state.best = some gap → ValidSplitGap old_r new_ranges gap) ∧
  (∀ k : Nat, (hk : k < new_ranges.val.length) → k < n →
    RangesOverlap old_r (new_ranges.val[k]'hk) →
    ∃ pe, state.prev_end = some pe ∧
      min (RangeEnd (new_ranges.val[k]'hk)) (RangeEnd old_r) ≤ pe.val)

theorem best_interior_gap_for_loop_spec
    (old_r : Range) (new_ranges : Slice Range)
    (old_end int_begin int_len : Std.U64)
    (hold : RangeValid old_r)
    (hnew : SortedDisjoint new_ranges.val)
    (hold_end : old_end.val = RangeEnd old_r)
    (hint_begin : int_begin.val = old_r.begin.val + 1)
    (hint_len : int_len.val = old_r.length.val - 2)
    (hlen_gt : 2 < old_r.length.val) :
    ∀ (fuel : Nat) (state : GapScanState) (idx : Std.Usize),
      idx.val ≤ new_ranges.val.length →
      new_ranges.val.length - idx.val = fuel →
      GapScanInv old_r new_ranges state idx.val →
      ∃ res, best_interior_gap_for_loop old_r.begin old_r.length new_ranges
          old_end int_begin int_len state idx = ok res ∧
        (∀ gap, res.best = some gap → ValidSplitGap old_r new_ranges gap) ∧
        ((state.best.isSome ∨
          ∃ a : Nat, ∃ ha : a + 1 < new_ranges.val.length,
            idx.val ≤ a + 1 ∧
            RangesOverlap old_r (new_ranges.val[a]'(by omega)) ∧
            RangesOverlap old_r (new_ranges.val[a + 1]'ha) ∧
            RangeEnd (new_ranges.val[a]'(by omega)) < (new_ranges.val[a + 1]'ha).begin.val ∧
            (idx.val = a + 1 → ∃ pe, state.prev_end = some pe ∧
              pe.val = RangeEnd (new_ranges.val[a]'(by omega)))) →
          res.best.isSome) := by
  have hnew_valid : AllRangesValid new_ranges.val := sortedDisjoint_allRangesValid hnew
  have hint_no : RangeNoOverflow { begin := int_begin, length := int_len } := by
    unfold RangeNoOverflow RangeEnd; dsimp
    unfold RangeValid RangeEnd at hold
    omega
  intro fuel
  induction fuel with
  | zero =>
    intro state idx hidx_le hfuel hinv
    have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length new_ranges
        old_end int_begin int_len state idx = ok (.done state) := by
      unfold best_interior_gap_for_loop.body
      have hnotlt : ¬ (idx < Slice.len new_ranges) := by
        have hlen := slice_len_val new_ranges
        scalar_tac
      simp [hnotlt]
    refine ⟨state, ?_, hinv.1, ?_⟩
    · unfold best_interior_gap_for_loop
      exact loop_done _ (state, idx) _ hbody
    · rintro (hs | ⟨a, ha, hle, _⟩)
      · exact hs
      · omega
  | succ fuel ih =>
    intro state idx hidx_le hfuel hinv
    have hlt : idx.val < new_ranges.val.length := by omega
    have hlt_u : idx < Slice.len new_ranges := by
      have hlen := slice_len_val new_ranges
      scalar_tac
    have hidx_ok := slice_index_ok new_ranges idx hlt
    set nr := new_ranges.val[idx.val]'hlt
    have hvnr : RangeValid nr := hnew_valid _ (List.getElem_mem hlt)
    have hr_eq : ({ begin := old_r.begin, length := old_r.length } : Range) = old_r := by
      cases old_r; rfl
    obtain ⟨b, hb, hb_iff⟩ := is_overlap_spec old_r nr hold hvnr
    have hmax := slice_length_le_max new_ranges
    obtain ⟨idx2, hidx2, hidx2_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    cases b with
    | false =>
      have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length new_ranges
          old_end int_begin int_len state idx = ok (.cont (state, idx2)) := by
        unfold best_interior_gap_for_loop.body
        simp only [hlt_u, ↓reduceIte, hidx_ok, bind_ok, hb, Bool.false_eq_true, hidx2]
      have hinv' : GapScanInv old_r new_ranges state idx2.val := by
        refine ⟨hinv.1, ?_⟩
        intro k hk hkn hov
        have hne : k ≠ idx.val := by
          intro heq; subst heq
          exact Bool.noConfusion (hb_iff.mpr hov)
        exact hinv.2 k hk (by simp at hidx2_val; omega) hov
      obtain ⟨res, hres, hspec, hcomp⟩ :=
        ih state idx2 (by simp at hidx2_val; omega) (by simp at hidx2_val; omega) hinv'
      refine ⟨res, ?_, hspec, ?_⟩
      · unfold best_interior_gap_for_loop at hres ⊢
        rw [loop_cont _ (state, idx) (state, idx2) hbody]
        exact hres
      · rintro (hs | ⟨a, ha, hle, hova, hova1, hsep, hpe_eq⟩)
        · exact hcomp (Or.inl hs)
        · have hne_a : idx.val ≠ a := by
            intro heq; apply Bool.noConfusion (hb_iff.mpr _)
            change RangesOverlap old_r (new_ranges.val[idx.val]'hlt)
            simp only [heq]; exact hova
          have hne_a1 : idx.val ≠ a + 1 := by
            intro heq; apply Bool.noConfusion (hb_iff.mpr _)
            change RangesOverlap old_r (new_ranges.val[idx.val]'hlt)
            simp only [heq]; exact hova1
          apply hcomp (Or.inr ⟨a, ha, by simp at hidx2_val; omega, hova, hova1, hsep, fun heq => by
            simp at hidx2_val; omega⟩)
    | true =>
      have hstep : ∃ state1 : GapScanState,
          step_interior_gap state old_end { begin := int_begin, length := int_len } nr = ok state1 ∧
          GapScanInv old_r new_ranges state1 idx2.val ∧
          (state.best.isSome → state1.best.isSome) ∧
          (∀ pe, state.prev_end = some pe →
            old_r.begin.val < pe.val → pe.val < nr.begin.val → nr.begin.val < RangeEnd old_r →
            state1.best.isSome) ∧
          (RangeEnd nr ≤ RangeEnd old_r →
            ∃ pe1, state1.prev_end = some pe1 ∧ pe1.val = RangeEnd nr) := by
        unfold step_interior_gap
        have hbest_step : ∃ best1 : Option Range,
            (match state.prev_end with
             | none => ok (nr, state.best)
             | some pe =>
               do
               let o ←
                 if pe < nr.begin then
                   do
                   let i ← nr.begin - pe
                   let b ← is_covered_by { begin := pe, length := i }
                       { begin := int_begin, length := int_len }
                   if b then
                     let (best1, take) ←
                       match state.best with
                       | none => ok (none, true)
                       | some bg => ok (state.best, i > bg.length)
                     if take then ok (some ({ begin := pe, length := i } : Range))
                     else ok best1
                   else ok state.best
                 else ok state.best
               ok (nr, o)) = ok (nr, best1) ∧
            (∀ gap, best1 = some gap → ValidSplitGap old_r new_ranges gap) ∧
            (state.best.isSome → best1.isSome) ∧
            (∀ pe, state.prev_end = some pe →
              old_r.begin.val < pe.val → pe.val < nr.begin.val → nr.begin.val < RangeEnd old_r →
              best1.isSome) := by
          cases hpe : state.prev_end with
          | none =>
            exact ⟨state.best, rfl, hinv.1, id, fun _ h => by cases h⟩
          | some pe =>
            by_cases hlt_pe : pe < nr.begin
            · simp only [hlt_pe, ↓reduceIte]
              have hlt_pe_nat : pe.val < nr.begin.val := by scalar_tac
              obtain ⟨glen, hglen, hglen_val⟩ := u64_sub_ok nr.begin pe (by omega)
              rw [hglen, bind_ok]
              let gap : Range := { begin := pe, length := glen }
              have hgap_no : RangeNoOverflow gap := by
                unfold RangeNoOverflow RangeEnd; dsimp [gap]
                have := u64_val_le_max nr.begin
                omega
              obtain ⟨bcov, hbcov, hbcov_iff⟩ :=
                is_covered_by_spec gap { begin := int_begin, length := int_len } hgap_no hint_no
              rw [hbcov, bind_ok]
              cases bcov with
              | false =>
                simp only [Bool.false_eq_true, ↓reduceIte, bind_ok]
                refine ⟨state.best, rfl, hinv.1, id, ?_⟩
                intro pe' hpe' hgt_b _ hlt_e
                injection hpe' with hpe_eq; subst hpe_eq
                exfalso
                apply Bool.noConfusion (hbcov_iff.mpr _)
                unfold RangeEnd at hlt_e ⊢; dsimp [gap]
                exact ⟨by omega, by omega⟩
              | true =>
                simp only [↓reduceIte]
                have hgap_valid : ValidSplitGap old_r new_ranges gap := by
                  have ⟨hcov_b, hcov_e⟩ := hbcov_iff.mp rfl
                  unfold RangeEnd at hcov_e; dsimp [gap] at hcov_b hcov_e
                  have hgap_b_gt : old_r.begin.val < gap.begin.val := by
                    dsimp [gap]; omega
                  have hgap_e_lt : RangeEnd gap < RangeEnd old_r := by
                    unfold RangeEnd; dsimp [gap]; omega
                  refine ⟨⟨by dsimp [gap]; omega, hgap_no⟩, hgap_b_gt, hgap_e_lt, ?_⟩
                  intro r' hr' hov_gap
                  obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr'
                  by_cases hki : k < idx.val
                  · by_cases hov_old : RangesOverlap old_r (new_ranges.val[k]'hk)
                    · obtain ⟨pe', hpe', hpe'_ge⟩ := hinv.2 k hk hki hov_old
                      rw [hpe] at hpe'
                      injection hpe' with hpe_eq
                      subst hpe_eq
                      unfold RangesOverlap at hov_gap
                      unfold RangeEnd at hov_gap hgap_e_lt hpe'_ge
                      dsimp [gap] at hov_gap hgap_e_lt
                      omega
                    · have hvk := hnew_valid _ (List.getElem_mem hk)
                      apply hov_old
                      unfold RangesOverlap RangeEnd at hov_gap hgap_e_lt ⊢
                      dsimp [gap] at hov_gap hgap_b_gt hgap_e_lt
                      exact ⟨hold.1, hvk.1, by omega, by omega⟩
                  · have hge_idx : idx.val ≤ k := by omega
                    have hb_le := sortedDisjoint_begin_le_begin_of_le hnew hlt hk hge_idx
                    change nr.begin.val ≤ (new_ranges.val[k]'hk).begin.val at hb_le
                    unfold RangesOverlap RangeEnd at hov_gap
                    dsimp [gap] at hov_gap
                    omega
                cases hst : state.best with
                | none =>
                  refine ⟨some gap, ?_, ?_, fun _ => rfl, fun _ _ _ _ _ => rfl⟩
                  · simp [gap]
                  · intro g hg; injection hg with hg'; subst hg'; exact hgap_valid
                | some bg =>
                  by_cases htake : glen > bg.length
                  · refine ⟨some gap, ?_, ?_, fun _ => rfl, fun _ _ _ _ _ => rfl⟩
                    · simp [htake, gap]
                    · intro g hg; injection hg with hg'; subst hg'; exact hgap_valid
                  · refine ⟨some bg, ?_, ?_, fun _ => rfl, fun _ _ _ _ _ => rfl⟩
                    · simp [htake]
                    · intro g hg; rw [← hst] at hg; exact hinv.1 g hg
            · simp only [hlt_pe, ↓reduceIte, bind_ok]
              refine ⟨state.best, rfl, hinv.1, id, ?_⟩
              intro pe' hpe' _ hlt_nat _
              injection hpe' with hpe_eq; subst hpe_eq
              have : ¬ (pe.val < nr.begin.val) := by scalar_tac
              omega
        obtain ⟨best1, hbest_eq, hbest_spec, hbest_mono, hbest_trig⟩ := hbest_step
        have hstep_tail : ∀ (m : Result (Range × Option Range)),
            m = ok (nr, best1) →
            ∃ state1 : GapScanState,
              (do
                let (nr1, best) ← m
                let nr_end ← nr1.begin + nr1.length
                if nr_end <= old_end
                then ok { best, prev_end := some nr_end }
                else ok { best, prev_end := some old_end }) = ok state1 ∧
              GapScanInv old_r new_ranges state1 idx2.val ∧
              (state.best.isSome → state1.best.isSome) ∧
              (∀ pe, state.prev_end = some pe →
                old_r.begin.val < pe.val → pe.val < nr.begin.val → nr.begin.val < RangeEnd old_r →
                state1.best.isSome) ∧
              (RangeEnd nr ≤ RangeEnd old_r →
                ∃ pe1, state1.prev_end = some pe1 ∧ pe1.val = RangeEnd nr) := by
          intro m hm
          rw [hm, bind_ok]
          obtain ⟨nr_end, hnr_end, hnr_end_val⟩ := u64_add_ok nr.begin nr.length hvnr.2
          change ∃ state1,
            (do
              let nr_end ← nr.begin + nr.length
              if nr_end <= old_end
              then ok ({ best := best1, prev_end := some nr_end } : GapScanState)
              else ok ({ best := best1, prev_end := some old_end } : GapScanState)) = ok state1 ∧
            GapScanInv old_r new_ranges state1 idx2.val ∧
            (state.best.isSome → state1.best.isSome) ∧
            (∀ pe, state.prev_end = some pe →
              old_r.begin.val < pe.val → pe.val < nr.begin.val → nr.begin.val < RangeEnd old_r →
              state1.best.isSome) ∧
            (RangeEnd nr ≤ RangeEnd old_r →
              ∃ pe1, state1.prev_end = some pe1 ∧ pe1.val = RangeEnd nr)
          rw [hnr_end, bind_ok]
          by_cases hle_end : nr_end <= old_end
          · simp only [hle_end, ↓reduceIte]
            have hle_end_nat : nr_end.val ≤ old_end.val := by scalar_tac
            refine ⟨{ best := best1, prev_end := some nr_end }, rfl, ⟨hbest_spec, ?_⟩,
              hbest_mono, hbest_trig, fun _ => ⟨nr_end, rfl, by unfold RangeEnd; omega⟩⟩
            intro k hk hkn hov
            refine ⟨nr_end, rfl, ?_⟩
            by_cases hki : k = idx.val
            · subst hki
              change min (RangeEnd nr) (RangeEnd old_r) ≤ nr_end.val
              unfold RangeEnd; omega
            · have hlt_ki : k < idx.val := by simp at hidx2_val; omega
              have hle_k := sortedDisjoint_end_le_begin_of_lt hnew hk hlt hlt_ki
              change RangeEnd (new_ranges.val[k]'hk) ≤ nr.begin.val at hle_k
              unfold RangeEnd at hle_k ⊢
              omega
          · simp only [hle_end, ↓reduceIte]
            have hgt_end_nat : old_end.val < nr_end.val := by scalar_tac
            refine ⟨{ best := best1, prev_end := some old_end }, rfl, ⟨hbest_spec, ?_⟩,
              hbest_mono, hbest_trig, fun hle => by unfold RangeEnd at hle hold_end; omega⟩
            intro k hk hkn hov
            refine ⟨old_end, rfl, ?_⟩
            omega
        exact hstep_tail _ hbest_eq
      obtain ⟨state1, hstep_eq, hinv', hmono, htrig, hpe1_spec⟩ := hstep
      have hbody : best_interior_gap_for_loop.body old_r.begin old_r.length new_ranges
          old_end int_begin int_len state idx = ok (.cont (state1, idx2)) := by
        unfold best_interior_gap_for_loop.body
        simp only [hlt_u, ↓reduceIte, hidx_ok, bind_ok, hb, hstep_eq, hidx2]
      have hidx2_nat : idx2.val = idx.val + 1 := by simpa using hidx2_val
      have hidx2_le : idx2.val ≤ new_ranges.val.length := by clear hpe1_spec; omega
      have hidx2_fuel : new_ranges.val.length - idx2.val = fuel := by clear hpe1_spec; omega
      obtain ⟨res, hres, hspec, hcomp⟩ := ih state1 idx2 hidx2_le hidx2_fuel hinv'
      refine ⟨res, ?_, hspec, ?_⟩
      · unfold best_interior_gap_for_loop at hres ⊢
        rw [loop_cont _ (state, idx) (state1, idx2) hbody]
        exact hres
      · rintro (hs | ⟨a, ha, hle, hova, hova1, hsep, hpe_eq⟩)
        · exact hcomp (Or.inl (hmono hs))
        · by_cases hidx_eq1 : idx.val = a + 1
          · obtain ⟨pe, hpe_s, hpe_val⟩ := hpe_eq hidx_eq1
            have hnr_eq : nr = new_ranges.val[a + 1]'ha := by simp [nr, hidx_eq1]
            rw [← hnr_eq] at hova1 hsep
            unfold RangesOverlap at hova hova1
            exact hcomp (Or.inl (htrig pe hpe_s (by omega) (by omega) (by omega)))
          · by_cases hidx_eq0 : idx.val = a
            · have hnr_eq : nr = new_ranges.val[a]'(by omega) := by simp [nr, hidx_eq0]
              have hle_end : RangeEnd nr ≤ RangeEnd old_r := by
                rw [hnr_eq]
                unfold RangesOverlap at hova1; omega
              obtain ⟨pe1, hpe1_s, hpe1_val⟩ := hpe1_spec hle_end
              rw [hnr_eq] at hpe1_val
              exact hcomp (Or.inr ⟨a, ha, by simp at hidx2_val; omega, hova, hova1, hsep,
                fun _ => ⟨pe1, hpe1_s, hpe1_val⟩⟩)
            · exact hcomp (Or.inr ⟨a, ha, by simp at hidx2_val; omega, hova, hova1, hsep,
                fun heq => by simp at hidx2_val; omega⟩)

theorem best_interior_gap_for_spec
    (old_r : Range) (new_ranges : Slice Range)
    (hold : RangeValid old_r) (hnew : SortedDisjoint new_ranges.val) :
    ∃ res, best_interior_gap_for old_r new_ranges = ok res ∧
      (match res with
       | none => True
       | some gap => ValidSplitGap old_r new_ranges gap) ∧
      ((∃ a : Nat, ∃ ha : a + 1 < new_ranges.val.length,
          RangesOverlap old_r (new_ranges.val[a]'(by omega)) ∧
          RangesOverlap old_r (new_ranges.val[a + 1]'ha) ∧
          RangeEnd (new_ranges.val[a]'(by omega)) < (new_ranges.val[a + 1]'ha).begin.val) →
        res.isSome) := by
  unfold best_interior_gap_for
  by_cases hle2 : old_r.length <= 2#u64
  · simp only [hle2, ↓reduceIte]
    refine ⟨none, rfl, trivial, ?_⟩
    rintro ⟨a, ha, hova, hova1, hsep⟩
    have hle2_nat : old_r.length.val ≤ 2 := by scalar_tac
    unfold RangesOverlap at hova hova1; unfold RangeEnd at hova hova1 hsep; omega
  · simp only [hle2, ↓reduceIte]
    have hgt2 : 2 < old_r.length.val := by scalar_tac
    obtain ⟨old_end, hold_end, hold_end_val⟩ := u64_add_ok old_r.begin old_r.length hold.2
    obtain ⟨ib, hib, hib_val⟩ := u64_add_ok old_r.begin 1#u64 (by
      unfold RangeValid RangeEnd at hold; simp; omega)
    obtain ⟨il, hil, hil_val⟩ := u64_sub_ok old_r.length 2#u64 (by simp; omega)
    rw [hold_end, bind_ok, hib, bind_ok, hil, bind_ok]
    have hinv0 : GapScanInv old_r new_ranges { best := none, prev_end := none } 0 :=
      ⟨(fun _ h => by cases h), (fun _ _ h => by omega)⟩
    obtain ⟨res, hres, hspec, hcomp⟩ := best_interior_gap_for_loop_spec old_r new_ranges old_end ib il
      hold hnew hold_end_val (by simp at hib_val; exact hib_val)
      (by simp at hil_val; exact hil_val) hgt2
      new_ranges.val.length { best := none, prev_end := none } 0#usize (by simp) (by simp) hinv0
    rw [hres, bind_ok]
    refine ⟨res.best, rfl, ?_, ?_⟩
    · cases hb : res.best with
      | none => trivial
      | some gap => exact hspec gap hb
    · rintro ⟨a, ha, hova, hova1, hsep⟩
      exact hcomp (Or.inr ⟨a, ha, by simp, hova, hova1, hsep, fun h => by simp at h⟩)

theorem find_best_split_loop_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : SortedDisjoint new_ranges.val) :
    ∀ (fuel : Nat) (best : Option (Range × Range)) (i : Std.Usize),
      i.val ≤ old_ranges.val.length →
      old_ranges.val.length - i.val = fuel →
      (∀ old_r gap, best = some (old_r, gap) →
        old_r ∈ old_ranges.val ∧ ValidSplitGap old_r new_ranges gap) →
      ∃ res, find_best_split_loop old_ranges new_ranges best i = ok res ∧
        (match res with
         | none => True
         | some (old_r, gap) =>
             old_r ∈ old_ranges.val ∧ ValidSplitGap old_r new_ranges gap) ∧
        ((best.isSome ∨
          ∃ k : Nat, ∃ hk : k < old_ranges.val.length, i.val ≤ k ∧
            ∃ a : Nat, ∃ ha : a + 1 < new_ranges.val.length,
              RangesOverlap (old_ranges.val[k]'hk) (new_ranges.val[a]'(by omega)) ∧
              RangesOverlap (old_ranges.val[k]'hk) (new_ranges.val[a + 1]'ha) ∧
              RangeEnd (new_ranges.val[a]'(by omega)) < (new_ranges.val[a + 1]'ha).begin.val) →
          res.isSome) := by
  intro fuel
  induction fuel with
  | zero =>
    intro best i hi hfuel hbest
    have hbody : find_best_split_loop.body old_ranges new_ranges best i = ok (.done best) := by
      unfold find_best_split_loop.body
      have hnotlt : ¬ (i < Slice.len old_ranges) := by
        have hlen := slice_len_val old_ranges
        scalar_tac
      simp [hnotlt]
    refine ⟨best, ?_, ?_, ?_⟩
    · unfold find_best_split_loop
      exact loop_done _ (best, i) _ hbody
    · cases hb : best with
      | none => trivial
      | some p => exact hbest p.1 p.2 hb
    · rintro (hs | ⟨k, hk, hle, _⟩)
      · exact hs
      · omega
  | succ fuel ih =>
    intro best i hi hfuel hbest
    have hlt : i.val < old_ranges.val.length := by omega
    have hlt_u : i < Slice.len old_ranges := by
      have hlen := slice_len_val old_ranges
      scalar_tac
    have hidx := slice_index_ok old_ranges i hlt
    set old_r := old_ranges.val[i.val]'hlt
    have hv : RangeValid old_r := hold _ (List.getElem_mem hlt)
    obtain ⟨o, ho, ho_spec, ho_comp⟩ := best_interior_gap_for_spec old_r new_ranges hv hnew
    have hmax := slice_length_le_max old_ranges
    obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hstep : ∃ best1 : Option (Range × Range),
        find_best_split_loop.body old_ranges new_ranges best i = ok (.cont (best1, i2)) ∧
        (∀ r g, best1 = some (r, g) → r ∈ old_ranges.val ∧ ValidSplitGap r new_ranges g) ∧
        (best.isSome → best1.isSome) ∧
        (o.isSome → best1.isSome) := by
      cases o with
      | none =>
        refine ⟨best, ?_, hbest, id, fun h => by cases h⟩
        unfold find_best_split_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, ho, hi2]
      | some gap =>
        cases hst : best with
        | none =>
          refine ⟨some (old_r, gap), ?_, ?_, fun _ => rfl, fun _ => rfl⟩
          · unfold find_best_split_loop.body
            simp only [hlt_u, ↓reduceIte, hidx, bind_ok, ho, hi2]
            simp
          · intro r g hrg
            injection hrg with h1
            injection h1 with hr hg
            subst hr; subst hg
            exact ⟨List.getElem_mem hlt, ho_spec⟩
        | some p =>
          rcases p with ⟨br, bg⟩
          by_cases htake : gap.length > bg.length
          · have htake_nat : bg.length.val < gap.length.val := by scalar_tac
            refine ⟨some (old_r, gap), ?_, ?_, fun _ => rfl, fun _ => rfl⟩
            · unfold find_best_split_loop.body
              simp only [hlt_u, ↓reduceIte, hidx, bind_ok, ho, hi2]
              simp [htake_nat]
            · intro r g hrg
              injection hrg with h1
              injection h1 with hr hg
              subst hr; subst hg
              exact ⟨List.getElem_mem hlt, ho_spec⟩
          · have htake_nat : ¬ (bg.length.val < gap.length.val) := by scalar_tac
            refine ⟨some (br, bg), ?_, ?_, fun _ => rfl, fun _ => rfl⟩
            · unfold find_best_split_loop.body
              simp only [hlt_u, ↓reduceIte, hidx, bind_ok, ho, hi2]
              simp [htake_nat]
            · intro r g hrg
              rw [← hst] at hrg
              exact hbest r g hrg
    obtain ⟨best1, hbody, hbest1, hmono, hotrig⟩ := hstep
    obtain ⟨res, hres, hspec, hcomp⟩ :=
      ih best1 i2 (by simp at hi2_val; omega) (by simp at hi2_val; omega) hbest1
    refine ⟨res, ?_, hspec, ?_⟩
    · unfold find_best_split_loop at hres ⊢
      rw [loop_cont _ (best, i) (best1, i2) hbody]
      exact hres
    · rintro (hs | ⟨k, hk, hle, a, ha, hova, hova1, hsep⟩)
      · exact hcomp (Or.inl (hmono hs))
      · rcases Nat.eq_or_lt_of_le hle with rfl | hgt
        · exact hcomp (Or.inl (hotrig (ho_comp ⟨a, ha, hova, hova1, hsep⟩)))
        · exact hcomp (Or.inr ⟨k, hk, by simp at hi2_val; omega, a, ha, hova, hova1, hsep⟩)

theorem find_best_split_full_spec
    (old_ranges new_ranges : Slice Range)
    (hold : AllRangesValid old_ranges.val)
    (hnew : SortedDisjoint new_ranges.val) :
    ∃ res, find_best_split old_ranges new_ranges = .ok res ∧
      (match res with
       | none =>
           ∀ r ∈ old_ranges.val,
             ∀ a : Nat, (ha : a + 1 < new_ranges.val.length) →
               RangesOverlap r (new_ranges.val[a]'(by omega)) →
               RangesOverlap r (new_ranges.val[a + 1]'ha) →
               ¬ (RangeEnd (new_ranges.val[a]'(by omega)) < (new_ranges.val[a + 1]'ha).begin.val)
       | some (old_r, gap) =>
           old_r ∈ old_ranges.val ∧
           RangeValid gap ∧
           old_r.begin.val < gap.begin.val ∧
           RangeEnd gap < RangeEnd old_r ∧
           ∀ nr ∈ new_ranges.val, ¬ RangesOverlap gap nr) := by
  unfold find_best_split
  obtain ⟨res, hres, hspec, hcomp⟩ :=
    find_best_split_loop_spec old_ranges new_ranges hold hnew
      old_ranges.val.length none 0#usize (by simp) (by simp) (by intro _ _ h; cases h)
  refine ⟨res, hres, ?_⟩
  cases res with
  | none =>
    intro r hr a ha hova hova1 hsep
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
    have := hcomp (Or.inr ⟨k, hk, by simp, a, ha, hova, hova1, hsep⟩)
    cases this
  | some p =>
    rcases p with ⟨old_r, gap⟩
    rcases hspec with ⟨hmem, hv, hb, he, hdisj⟩
    exact ⟨hmem, hv, hb, he, hdisj⟩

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
  obtain ⟨res, hres, hspec⟩ := find_best_split_full_spec old_ranges new_ranges hold hnew
  refine ⟨res, hres, ?_⟩
  cases res with
  | none => trivial
  | some p => exact hspec

-- ============================================================================
-- 9. Theorem 6: `find_best_merge_spec`
-- ============================================================================

theorem is_covered_by_any_loop_spec
    (gap : Range) (new_ranges : Slice Range)
    (hgap : RangeNoOverflow gap) (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (i : Std.Usize),
      i.val ≤ new_ranges.val.length →
      new_ranges.val.length - i.val = fuel →
      ∃ res, is_covered_by_any_loop gap new_ranges i = ok res ∧
        (res = true ↔ ∃ k : Nat, ∃ hk : k < new_ranges.val.length,
          i.val ≤ k ∧
          (new_ranges.val[k]'hk).begin.val ≤ gap.begin.val ∧
          RangeEnd gap ≤ RangeEnd (new_ranges.val[k]'hk)) := by
  intro fuel
  induction fuel with
  | zero =>
    intro i hi hfuel
    have heq : i.val = new_ranges.val.length := by omega
    have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.done false) := by
      unfold is_covered_by_any_loop.body
      have hnotlt : ¬ (i < Slice.len new_ranges) := by
        have hlen := slice_len_val new_ranges
        scalar_tac
      simp [hnotlt]
    refine ⟨false, ?_, ?_⟩
    · unfold is_covered_by_any_loop
      exact loop_done _ i _ hbody
    · simp only [Bool.false_eq_true, false_iff]
      rintro ⟨k, hk, hle, _⟩; omega
  | succ fuel ih =>
    intro i hi hfuel
    have hlt : i.val < new_ranges.val.length := by omega
    have hlt_u : i < Slice.len new_ranges := by
      have hlen := slice_len_val new_ranges
      scalar_tac
    have hidx := slice_index_ok new_ranges i hlt
    have hv : RangeValid (new_ranges.val[i.val]'hlt) := hnew _ (List.getElem_mem hlt)
    obtain ⟨b, hb, hb_iff⟩ := is_covered_by_spec gap (new_ranges.val[i.val]'hlt) hgap hv.2
    cases b with
    | true =>
      have hbody : is_covered_by_any_loop.body gap new_ranges i = ok (.done true) := by
        unfold is_covered_by_any_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hb]
      refine ⟨true, ?_, ?_⟩
      · unfold is_covered_by_any_loop
        exact loop_done _ i _ hbody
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
        rw [loop_cont _ i i2 hbody]
        exact hres
      · rw [hres_iff]
        have hno_i : ¬ ((new_ranges.val[i.val]'hlt).begin.val ≤ gap.begin.val ∧
            RangeEnd gap ≤ RangeEnd (new_ranges.val[i.val]'hlt)) := by
          intro hcov; exact Bool.noConfusion (hb_iff.mpr hcov)
        constructor
        · rintro ⟨k, hk, hle, h1, h2⟩
          exact ⟨k, hk, by simp at hi2_val; omega, h1, h2⟩
        · rintro ⟨k, hk, hle, h1, h2⟩
          have hne : k ≠ i.val := by intro heq; subst heq; exact hno_i ⟨h1, h2⟩
          exact ⟨k, hk, by simp at hi2_val; omega, h1, h2⟩

theorem is_covered_by_any_spec
    (gap : Range) (new_ranges : Slice Range)
    (hgap : RangeNoOverflow gap) (hnew : AllRangesValid new_ranges.val) :
    ∃ res, is_covered_by_any gap new_ranges = ok res ∧
      (res = true ↔ ∃ nr ∈ new_ranges.val,
        nr.begin.val ≤ gap.begin.val ∧ RangeEnd gap ≤ RangeEnd nr) := by
  unfold is_covered_by_any
  obtain ⟨res, hres, hres_iff⟩ :=
    is_covered_by_any_loop_spec gap new_ranges hgap hnew
      new_ranges.val.length 0#usize (by simp) (by simp)
  refine ⟨res, hres, ?_⟩
  rw [hres_iff]
  constructor
  · rintro ⟨k, hk, _, h1, h2⟩
    exact ⟨new_ranges.val[k]'hk, List.getElem_mem hk, h1, h2⟩
  · rintro ⟨nr, hmem, h1, h2⟩
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
    exact ⟨k, hk, by simp, h1, h2⟩

def ValidMergePair (old_ranges new_ranges : Slice Range) (prev next : Range) : Prop :=
  prev ∈ old_ranges.val ∧
  next ∈ old_ranges.val ∧
  (∃ m : Nat, ∃ hm : m + 1 < old_ranges.val.length,
    old_ranges.val[m]'(by omega) = prev ∧ old_ranges.val[m + 1]'hm = next) ∧
  RangeEnd prev < next.begin.val ∧
  ∃ nr ∈ new_ranges.val,
    nr.begin.val ≤ RangeEnd prev ∧ next.begin.val ≤ RangeEnd nr

theorem find_best_merge_loop_spec
    (old_ranges new_ranges : Slice Range)
    (hold : SortedDisjoint old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∀ (fuel : Nat) (best : Option (Std.U64 × Range × Range)) (i : Std.Usize),
      i.val < Usize.max →
      old_ranges.val.length - (i.val + 1) = fuel →
      (∀ len p n, best = some (len, p, n) → ValidMergePair old_ranges new_ranges p n) →
      ∃ res, find_best_merge_loop old_ranges new_ranges best i = ok res ∧
        (∀ len p n, res = some (len, p, n) → ValidMergePair old_ranges new_ranges p n) ∧
        ((best.isSome ∨
          ∃ m : Nat, ∃ hm : m + 1 < old_ranges.val.length,
            i.val ≤ m ∧
            RangeEnd (old_ranges.val[m]'(by omega)) < (old_ranges.val[m + 1]'hm).begin.val ∧
            ∃ nr ∈ new_ranges.val,
              nr.begin.val ≤ RangeEnd (old_ranges.val[m]'(by omega)) ∧
              (old_ranges.val[m + 1]'hm).begin.val ≤ RangeEnd nr) →
          res.isSome) := by
  have hold_valid : AllRangesValid old_ranges.val := sortedDisjoint_allRangesValid hold
  intro fuel
  induction fuel with
  | zero =>
    intro best i hi_max hfuel hbest
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hnotlt : ¬ (i1 < Slice.len old_ranges) := by
      have hlen := slice_len_val old_ranges
      simp at hi1_val
      scalar_tac
    have hbody : find_best_merge_loop.body old_ranges new_ranges best i = ok (.done best) := by
      unfold find_best_merge_loop.body
      simp only [hi1, bind_ok, hnotlt, ↓reduceIte]
    refine ⟨best, ?_, hbest, ?_⟩
    · unfold find_best_merge_loop
      exact loop_done _ (best, i) _ hbody
    · rintro (hs | ⟨m, hm, hle, _⟩)
      · exact hs
      · omega
  | succ fuel ih =>
    intro best i hi_max hfuel hbest
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi1_lt : i1.val < old_ranges.val.length := by simp at hi1_val; omega
    have hi_lt : i.val < old_ranges.val.length := by simp at hi1_val; omega
    have hi1_lt_u : i1 < Slice.len old_ranges := by
      have hlen := slice_len_val old_ranges
      scalar_tac
    have hidx0 := slice_index_ok old_ranges i hi_lt
    have hidx1 := slice_index_ok old_ranges i1 hi1_lt
    set prev := old_ranges.val[i.val]'hi_lt
    set next := old_ranges.val[i1.val]'hi1_lt
    have hv_prev : RangeValid prev := hold_valid _ (List.getElem_mem hi_lt)
    obtain ⟨prev_end, hprev_end, hprev_end_val⟩ := u64_add_ok prev.begin prev.length hv_prev.2
    have hstep : ∃ best1 : Option (Std.U64 × Range × Range),
        find_best_merge_loop.body old_ranges new_ranges best i = ok (.cont (best1, i1)) ∧
        (∀ len p n, best1 = some (len, p, n) → ValidMergePair old_ranges new_ranges p n) ∧
        (best.isSome → best1.isSome) ∧
        ((RangeEnd prev < next.begin.val ∧
          ∃ nr ∈ new_ranges.val, nr.begin.val ≤ RangeEnd prev ∧ next.begin.val ≤ RangeEnd nr) →
          best1.isSome) := by
      by_cases hgap_lt : prev_end < next.begin
      · have hgap_lt_nat : prev_end.val < next.begin.val := by scalar_tac
        obtain ⟨glen, hglen, hglen_val⟩ := u64_sub_ok next.begin prev_end (by omega)
        let gap : Range := { begin := prev_end, length := glen }
        have hgap_no : RangeNoOverflow gap := by
          unfold RangeNoOverflow RangeEnd; dsimp [gap]
          have := u64_val_le_max next.begin
          omega
        obtain ⟨bcov, hbcov, hbcov_iff⟩ := is_covered_by_any_spec gap new_ranges hgap_no hnew
        dsimp only [gap] at hbcov
        cases bcov with
        | false =>
          refine ⟨best, ?_, hbest, id, ?_⟩
          · unfold find_best_merge_loop.body
            simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
              hgap_lt, hglen, hbcov, Bool.false_eq_true]
          · rintro ⟨_, nr, hnr, h1, h2⟩
            exfalso
            apply Bool.noConfusion (hbcov_iff.mpr ⟨nr, hnr, ?_, ?_⟩)
            · dsimp [gap]; unfold RangeEnd at h1; omega
            · unfold RangeEnd at h2 ⊢; dsimp [gap]; omega
        | true =>
          have hpair : ValidMergePair old_ranges new_ranges prev next := by
            obtain ⟨nr, hnr, h1, h2⟩ := hbcov_iff.mp rfl
            dsimp [gap] at h1 h2
            unfold RangeEnd at h2
            dsimp at h2
            refine ⟨List.getElem_mem hi_lt, List.getElem_mem hi1_lt,
              ⟨i.val, by simp at hi1_val; omega, rfl, by simp [next, hi1_val]⟩,
              ?_, nr, hnr, ?_, ?_⟩
            · unfold RangeEnd; omega
            · unfold RangeEnd; omega
            · unfold RangeEnd; omega
          cases hst : best with
          | none =>
            refine ⟨some (glen, prev, next), ?_, ?_, fun _ => rfl, fun _ => rfl⟩
            · unfold find_best_merge_loop.body
              simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
                hgap_lt, hglen, hbcov]
              simp
            · intro len p n heq
              injection heq with h1
              injection h1 with _ h2
              injection h2 with hp hn
              subst hp; subst hn; exact hpair
          | some t =>
            rcases t with ⟨best_len, bp, bn⟩
            by_cases htake : glen < best_len
            · have htake_nat : glen.val < best_len.val := by scalar_tac
              refine ⟨some (glen, prev, next), ?_, ?_, fun _ => rfl, fun _ => rfl⟩
              · unfold find_best_merge_loop.body
                simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
                  hgap_lt, hglen, hbcov]
                simp [htake_nat]
              · intro len p n heq
                injection heq with h1
                injection h1 with _ h2
                injection h2 with hp hn
                subst hp; subst hn; exact hpair
            · have htake_nat : ¬ (glen.val < best_len.val) := by scalar_tac
              refine ⟨some (best_len, bp, bn), ?_, ?_, fun _ => rfl, fun _ => rfl⟩
              · unfold find_best_merge_loop.body
                simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end,
                  hgap_lt, hglen, hbcov]
                simp [htake_nat]
              · intro len p n heq
                rw [← hst] at heq
                exact hbest len p n heq
      · refine ⟨best, ?_, hbest, id, ?_⟩
        · unfold find_best_merge_loop.body
          simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hprev_end, hgap_lt, ↓reduceIte]
        · rintro ⟨hlt_nat, _⟩
          have : ¬ (prev_end.val < next.begin.val) := by scalar_tac
          unfold RangeEnd at hlt_nat; omega
    obtain ⟨best1, hbody, hbest1, hmono, htrig⟩ := hstep
    have hmax := slice_length_le_max old_ranges
    obtain ⟨res, hres, hspec, hcomp⟩ :=
      ih best1 i1 (by omega) (by simp at hi1_val; omega) hbest1
    refine ⟨res, ?_, hspec, ?_⟩
    · unfold find_best_merge_loop at hres ⊢
      rw [loop_cont _ (best, i) (best1, i1) hbody]
      exact hres
    · rintro (hs | ⟨m, hm, hle, hsep, nr, hnr, h1, h2⟩)
      · exact hcomp (Or.inl (hmono hs))
      · rcases Nat.eq_or_lt_of_le hle with rfl | hgt
        · have hnext_eq : old_ranges.val[i.val + 1]'hm = next := by simp [next, hi1_val]
          rw [hnext_eq] at hsep h2
          exact hcomp (Or.inl (htrig ⟨hsep, nr, hnr, h1, h2⟩))
        · exact hcomp (Or.inr ⟨m, hm, by simp at hi1_val; omega, hsep, nr, hnr, h1, h2⟩)

theorem find_best_merge_full_spec
    (old_ranges new_ranges : Slice Range)
    (hold : SortedDisjoint old_ranges.val)
    (hnew : AllRangesValid new_ranges.val) :
    ∃ res, find_best_merge old_ranges new_ranges = .ok res ∧
      match res with
      | none =>
          ∀ m : Nat, (hm : m + 1 < old_ranges.val.length) →
            RangeEnd (old_ranges.val[m]'(by omega)) < (old_ranges.val[m + 1]'hm).begin.val →
            ∀ nr ∈ new_ranges.val,
              ¬ (nr.begin.val ≤ RangeEnd (old_ranges.val[m]'(by omega)) ∧
                 (old_ranges.val[m + 1]'hm).begin.val ≤ RangeEnd nr)
      | some (prev, next) => ValidMergePair old_ranges new_ranges prev next := by
  unfold find_best_merge
  have h0_lt : (0#usize).val < Usize.max := by
    have := usize_max_ge_one; simp; omega
  obtain ⟨best, hbest, hspec, hcomp⟩ :=
    find_best_merge_loop_spec old_ranges new_ranges hold hnew
      (old_ranges.val.length - 1) none 0#usize h0_lt (by simp) (by intro _ _ _ h; cases h)
  rw [hbest, bind_ok]
  cases hb : best with
  | none =>
    refine ⟨none, rfl, ?_⟩
    intro m hm hsep nr hnr ⟨h1, h2⟩
    have := hcomp (Or.inr ⟨m, hm, by simp, hsep, nr, hnr, h1, h2⟩)
    rw [hb] at this; cases this
  | some t =>
    rcases t with ⟨len, p, n⟩
    exact ⟨some (p, n), rfl, hspec len p n hb⟩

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
  obtain ⟨res, hres, hspec⟩ := find_best_merge_full_spec old_ranges new_ranges hold hnew
  refine ⟨res, hres, ?_⟩
  cases res with
  | none => trivial
  | some p =>
    rcases p with ⟨prev, next⟩
    rcases hspec with ⟨h1, h2, _, h3, h4⟩
    exact ⟨h1, h2, h3, h4⟩

-- ============================================================================
-- 10. Theorem 7: `can_zero_sub_range_spec`
-- ============================================================================

theorem countP_eq_one_iff {α : Type _} (rs : List α) (p q : α → Bool)
    (himp : ∀ x, q x = true → p x = true) :
    (rs.countP p = 1 ∧ rs.countP q = 1) ↔
      ∃ i : Nat, ∃ hi : i < rs.length,
        q (rs[i]'hi) = true ∧
        ∀ j : Nat, (hj : j < rs.length) → p (rs[j]'hj) = true → j = i := by
  induction rs with
  | nil =>
    simp
  | cons x xs ih =>
    have hq_le_p : xs.countP q ≤ xs.countP p := by
      clear ih
      induction xs with
      | nil => simp
      | cons y ys ihy =>
        simp only [List.countP_cons]
        by_cases hqy : q y = true
        · have hpy := himp y hqy
          simp [hqy, hpy]; omega
        · simp [hqy]; omega
    by_cases hpx : p x = true
    · simp only [List.countP_cons, hpx, ↓reduceIte]
      constructor
      · intro ⟨hp1, hq1⟩
        have hxs_p0 : xs.countP p = 0 := by omega
        have hxs_q0 : xs.countP q = 0 := by omega
        have hqx : q x = true := by
          cases hq : q x
          · simp [hq] at hq1; omega
          · rfl
        refine ⟨0, by simp, by simpa using hqx, ?_⟩
        intro j hj hpj
        cases j with
        | zero => rfl
        | succ j' =>
          simp only [List.getElem_cons_succ] at hpj
          have hmem : xs[j']'(by simp at hj; omega) ∈ xs := List.getElem_mem _
          have h0 := List.countP_eq_zero.mp hxs_p0 _ hmem
          simp [hpj] at h0
      · rintro ⟨i, hi, hqi, huniq⟩
        have hi0 : i = 0 := (huniq 0 (by simp) (by simpa using hpx)).symm
        subst hi0
        simp only [List.getElem_cons_zero] at hqi
        have hxs_p0 : xs.countP p = 0 := by
          rw [List.countP_eq_zero]
          intro y hy
          obtain ⟨j', hj', rfl⟩ := List.mem_iff_getElem.mp hy
          intro hpy
          have := huniq (j' + 1) (by simp; omega) (by simpa using hpy)
          omega
        have hxs_q0 : xs.countP q = 0 := by omega
        simp [hqi, hxs_p0, hxs_q0]
    · have hqx : q x = false := by
        cases hq : q x
        · rfl
        · exact False.elim (hpx (himp x hq))
      have hpxf : p x = false := by
        cases hp : p x
        · rfl
        · exact False.elim (hpx hp)
      simp only [List.countP_cons, hpxf, hqx, Bool.false_eq_true, ↓reduceIte, Nat.add_zero]
      rw [ih]
      constructor
      · rintro ⟨i, hi, hqi, huniq⟩
        refine ⟨i + 1, by simp; omega, by simpa using hqi, ?_⟩
        intro j hj hpj
        cases j with
        | zero =>
          simp only [List.getElem_cons_zero] at hpj
          exact False.elim (hpx hpj)
        | succ j' =>
          simp only [List.getElem_cons_succ] at hpj
          exact congrArg Nat.succ (huniq j' (by simp at hj; omega) hpj)
      · rintro ⟨i, hi, hqi, huniq⟩
        cases i with
        | zero =>
          simp only [List.getElem_cons_zero] at hqi
          rw [hqx] at hqi; cases hqi
        | succ i' =>
          simp only [List.getElem_cons_succ] at hqi
          refine ⟨i', by simp at hi; omega, hqi, ?_⟩
          intro j hj hpj
          have := huniq (j + 1) (by simp; omega) (by simpa using hpj)
          omega

theorem covered_iff_forall_inRange (sub r : Range) (hsub : RangeValid sub) :
    (r.begin.val ≤ sub.begin.val ∧ RangeEnd sub ≤ RangeEnd r) ↔
      (∀ addr, InRange sub addr → InRange r addr) := by
  constructor
  · intro ⟨hb, he⟩ addr ⟨ha1, ha2⟩
    exact ⟨le_trans hb ha1, lt_of_lt_of_le ha2 he⟩
  · intro hall
    have hpos : 0 < sub.length.val := hsub.1
    have h1 := hall sub.begin.val ⟨le_refl _, by unfold RangeEnd; omega⟩
    have h2 := hall (RangeEnd sub - 1) ⟨by unfold RangeEnd; omega, by unfold RangeEnd; omega⟩
    unfold InRange RangeEnd at h1 h2
    unfold RangeEnd
    omega

instance (a b : Range) : Decidable (RangesOverlap a b) := by
  unfold RangesOverlap; infer_instance

def ovPred (sub : Range) (r : Range) : Bool :=
  decide (RangesOverlap sub r)

def covPred (sub : Range) (r : Range) : Bool :=
  decide (RangesOverlap sub r ∧ r.begin.val ≤ sub.begin.val ∧ RangeEnd sub ≤ RangeEnd r)

theorem can_zero_sub_range_loop_spec
    (active_ranges : Slice Range) (sub : Range)
    (hactive : AllRangesValid active_ranges.val)
    (hsub : RangeValid sub) :
    ∀ (fuel : Nat) (cov ov i : Std.Usize),
      i.val ≤ active_ranges.val.length →
      active_ranges.val.length - i.val = fuel →
      cov.val = (active_ranges.val.take i.val).countP (covPred sub) →
      ov.val = (active_ranges.val.take i.val).countP (ovPred sub) →
      ∃ res, can_zero_sub_range_loop active_ranges sub.begin sub.length cov ov i = ok res ∧
        (res = true ↔
          active_ranges.val.countP (ovPred sub) = 1 ∧
          active_ranges.val.countP (covPred sub) = 1) := by
  intro fuel
  induction fuel with
  | zero =>
    intro cov ov i hi hfuel hcov hov
    have heq : i.val = active_ranges.val.length := by omega
    have htake : active_ranges.val.take i.val = active_ranges.val := by
      rw [heq]; exact List.take_length
    rw [htake] at hcov hov
    have hnotlt : ¬ (i < Slice.len active_ranges) := by
      have hlen := slice_len_val active_ranges
      scalar_tac
    by_cases hc1 : cov = 1#usize
    · have hbody : can_zero_sub_range_loop.body active_ranges sub.begin sub.length cov ov i =
          ok (.done (decide (ov = 1#usize))) := by
        unfold can_zero_sub_range_loop.body
        simp only [hnotlt, ↓reduceIte, hc1]
      refine ⟨decide (ov = 1#usize), ?_, ?_⟩
      · unfold can_zero_sub_range_loop
        exact loop_done _ (cov, ov, i) _ hbody
      · simp only [decide_eq_true_eq]
        have hcov1 : active_ranges.val.countP (covPred sub) = 1 := by
          rw [← hcov, hc1]; simp
        constructor
        · intro ho1
          exact ⟨by rw [← hov, ho1]; simp, hcov1⟩
        · intro ⟨ho1, _⟩
          apply UScalar.eq_of_val_eq
          simp [hov, ho1]
    · have hbody : can_zero_sub_range_loop.body active_ranges sub.begin sub.length cov ov i =
          ok (.done false) := by
        unfold can_zero_sub_range_loop.body
        simp only [hnotlt, ↓reduceIte, hc1]
      refine ⟨false, ?_, ?_⟩
      · unfold can_zero_sub_range_loop
        exact loop_done _ (cov, ov, i) _ hbody
      · simp only [Bool.false_eq_true, false_iff]
        intro ⟨_, hcov1⟩
        apply hc1
        apply UScalar.eq_of_val_eq
        simp [hcov, hcov1]
  | succ fuel ih =>
    intro cov ov i hi hfuel hcov hov
    have hlt : i.val < active_ranges.val.length := by omega
    have hlt_u : i < Slice.len active_ranges := by
      have hlen := slice_len_val active_ranges
      scalar_tac
    have hidx := slice_index_ok active_ranges i hlt
    set r := active_ranges.val[i.val]'hlt
    have hvr : RangeValid r := hactive _ (List.getElem_mem hlt)
    have hsub_eq : ({ begin := sub.begin, length := sub.length } : Range) = sub := by
      cases sub; rfl
    obtain ⟨bov, hbov, hbov_iff⟩ := is_overlap_spec sub r hsub hvr
    have hmax := slice_length_le_max active_ranges
    obtain ⟨i4, hi4, hi4_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have htake_succ : active_ranges.val.take i4.val = active_ranges.val.take i.val ++ [r] := by
      have : i4.val = i.val + 1 := by simp at hi4_val; exact hi4_val
      rw [this]
      exact List.take_add_one (l := active_ranges.val) (i := i.val) |> fun h => by
        simp [r]
    have htake_len : (active_ranges.val.take i.val).length = i.val :=
      List.length_take_of_le hi
    have hov_le : ov.val ≤ i.val := by
      rw [hov]; exact Nat.le_trans List.countP_le_length (by omega)
    have hcov_le : cov.val ≤ i.val := by
      rw [hcov]; exact Nat.le_trans List.countP_le_length (by omega)
    cases bov with
    | false =>
      have hbody : can_zero_sub_range_loop.body active_ranges sub.begin sub.length cov ov i =
          ok (.cont (cov, ov, i4)) := by
        unfold can_zero_sub_range_loop.body
        simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbov, Bool.false_eq_true, hi4]
      have hno_ov : ¬ RangesOverlap sub r := fun h => Bool.noConfusion (hbov_iff.mpr h)
      have hov_pred : ovPred sub r = false := by simp [ovPred, hno_ov]
      have hcov_pred : covPred sub r = false := by simp [covPred, hno_ov]
      have hcov' : cov.val = (active_ranges.val.take i4.val).countP (covPred sub) := by
        rw [htake_succ, List.countP_append, List.countP_singleton, hcov_pred]; simp [hcov]
      have hov' : ov.val = (active_ranges.val.take i4.val).countP (ovPred sub) := by
        rw [htake_succ, List.countP_append, List.countP_singleton, hov_pred]; simp [hov]
      obtain ⟨res, hres, hspec⟩ :=
        ih cov ov i4 (by simp at hi4_val; omega) (by simp at hi4_val; omega) hcov' hov'
      refine ⟨res, ?_, hspec⟩
      unfold can_zero_sub_range_loop at hres ⊢
      rw [loop_cont _ (cov, ov, i) (cov, ov, i4) hbody]
      exact hres
    | true =>
      have hov_true : RangesOverlap sub r := hbov_iff.mp rfl
      have hov_pred : ovPred sub r = true := by simp [ovPred, hov_true]
      have hov_ne_max : ov ≠ core.num.Usize.MAX := by
        intro heq
        have : ov.val = Usize.max := by rw [heq, usize_MAX_val]
        omega
      obtain ⟨ov1, hov1, hov1_val⟩ := usize_add_ok ov 1#usize (by simp; omega)
      obtain ⟨bcov, hbcov, hbcov_iff⟩ := is_covered_by_spec sub r hsub.2 hvr.2
      cases bcov with
      | false =>
        have hbody : can_zero_sub_range_loop.body active_ranges sub.begin sub.length cov ov i =
            ok (.cont (cov, ov1, i4)) := by
          unfold can_zero_sub_range_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbov, hov_ne_max, hov1, hbcov,
            Bool.false_eq_true, hi4]
        have hno_cov : ¬ (r.begin.val ≤ sub.begin.val ∧ RangeEnd sub ≤ RangeEnd r) :=
          fun h => Bool.noConfusion (hbcov_iff.mpr h)
        have hcov_pred : covPred sub r = false := by simp [covPred, hno_cov]
        have hcov' : cov.val = (active_ranges.val.take i4.val).countP (covPred sub) := by
          rw [htake_succ, List.countP_append, List.countP_singleton, hcov_pred]; simp [hcov]
        have hov' : ov1.val = (active_ranges.val.take i4.val).countP (ovPred sub) := by
          rw [htake_succ, List.countP_append, List.countP_singleton, hov_pred]
          simp at hov1_val; simp [hov, hov1_val]
        obtain ⟨res, hres, hspec⟩ :=
          ih cov ov1 i4 (by simp at hi4_val; omega) (by simp at hi4_val; omega) hcov' hov'
        refine ⟨res, ?_, hspec⟩
        unfold can_zero_sub_range_loop at hres ⊢
        rw [loop_cont _ (cov, ov, i) (cov, ov1, i4) hbody]
        exact hres
      | true =>
        have hcov_ne_max : cov ≠ core.num.Usize.MAX := by
          intro heq
          have : cov.val = Usize.max := by rw [heq, usize_MAX_val]
          omega
        obtain ⟨cov1, hcov1, hcov1_val⟩ := usize_add_ok cov 1#usize (by simp; omega)
        have hbody : can_zero_sub_range_loop.body active_ranges sub.begin sub.length cov ov i =
            ok (.cont (cov1, ov1, i4)) := by
          unfold can_zero_sub_range_loop.body
          simp only [hlt_u, ↓reduceIte, hidx, bind_ok, hbov, hov_ne_max, hov1, hbcov,
            hcov_ne_max, hcov1, hi4]
        have hcov_true := hbcov_iff.mp rfl
        have hcov_pred : covPred sub r = true := by simp [covPred, hov_true, hcov_true]
        have hcov' : cov1.val = (active_ranges.val.take i4.val).countP (covPred sub) := by
          rw [htake_succ, List.countP_append, List.countP_singleton, hcov_pred]
          simp at hcov1_val; simp [hcov, hcov1_val]
        have hov' : ov1.val = (active_ranges.val.take i4.val).countP (ovPred sub) := by
          rw [htake_succ, List.countP_append, List.countP_singleton, hov_pred]
          simp at hov1_val; simp [hov, hov1_val]
        obtain ⟨res, hres, hspec⟩ :=
          ih cov1 ov1 i4 (by simp at hi4_val; omega) (by simp at hi4_val; omega) hcov' hov'
        refine ⟨res, ?_, hspec⟩
        unfold can_zero_sub_range_loop at hres ⊢
        rw [loop_cont _ (cov, ov, i) (cov1, ov1, i4) hbody]
        exact hres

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
  unfold can_zero_sub_range
  by_cases hlen0 : sub_range.length = 0#u64
  · simp only [hlen0, ↓reduceIte]
    refine ⟨false, rfl, ?_⟩
    simp only [Bool.false_eq_true, false_iff]
    rintro ⟨⟨hpos, _⟩, _⟩
    rw [hlen0] at hpos; simp at hpos
  · simp only [hlen0, ↓reduceIte]
    have hpos : 0 < sub_range.length.val := by
      by_contra h0
      apply hlen0
      apply UScalar.eq_of_val_eq
      simp; omega
    obtain ⟨o, ho, ho_spec⟩ := checked_add_u64_spec sub_range.begin sub_range.length
    rw [ho, bind_ok]
    cases o with
    | none =>
      rw [option_is_none_none]
      simp only [↓reduceIte]
      refine ⟨false, rfl, ?_⟩
      simp only [Bool.false_eq_true, false_iff]
      rintro ⟨⟨_, hno⟩, _⟩
      unfold RangeEnd at hno
      omega
    | some e =>
      rw [option_is_none_some]
      simp only [Bool.false_eq_true, ↓reduceIte]
      have hsub : RangeValid sub_range := ⟨hpos, ho_spec.2⟩
      obtain ⟨res, hres, hspec⟩ :=
        can_zero_sub_range_loop_spec active_ranges sub_range hactive hsub
          active_ranges.val.length 0#usize 0#usize 0#usize (by simp) (by simp) (by simp) (by simp)
      refine ⟨res, hres, ?_⟩
      rw [hspec]
      have himp : ∀ r, covPred sub_range r = true → ovPred sub_range r = true := by
        intro r h
        simp only [covPred, decide_eq_true_eq] at h
        simp only [ovPred, decide_eq_true_eq]
        exact h.1
      rw [countP_eq_one_iff active_ranges.val (ovPred sub_range) (covPred sub_range) himp]
      constructor
      · rintro ⟨i, hi, hcov, huniq⟩
        simp only [covPred, decide_eq_true_eq] at hcov
        refine ⟨hsub, i, hi, (covered_iff_forall_inRange sub_range _ hsub).mp hcov.2, ?_⟩
        intro j hj hov
        exact huniq j hj (by simp [ovPred, hov])
      · rintro ⟨_, i, hi, hall, huniq⟩
        have hcov_be := (covered_iff_forall_inRange sub_range _ hsub).mpr hall
        have hov_i : RangesOverlap sub_range (active_ranges.val[i]'hi) := by
          have hin_sub : InRange sub_range sub_range.begin.val :=
            ⟨le_refl _, by unfold RangeEnd; omega⟩
          exact inRange_overlap hin_sub (hall _ hin_sub)
        refine ⟨i, hi, by simp [covPred, hov_i, hcov_be], ?_⟩
        intro j hj hov
        simp only [ovPred, decide_eq_true_eq] at hov
        exact huniq j hj hov

-- ============================================================================
-- 11. Theorem 8: `compute_unprotected_ranges_spec`
-- ============================================================================

private structure UnprotInv (active_ranges : Slice Range) (query : Range) (e : Std.U64)
    (out : alloc.vec.Vec Range) (cursor : Std.U64) (i : Std.Usize) : Prop where
  hi_le : i.val ≤ active_ranges.val.length
  hcur_lo : query.begin.val ≤ cursor.val
  hcur_hi : cursor.val ≤ e.val
  hout_len : out.val.length ≤ i.val
  hout_sd : SortedDisjoint out.val
  hout_end : ∀ r ∈ out.val, RangeEnd r ≤ cursor.val
  hprev_covered : ∀ k : Nat, (hk : k < active_ranges.val.length) → k < i.val →
    min (RangeEnd (active_ranges.val[k]'hk)) e.val ≤ cursor.val
  hbytes : ∀ addr, InRangeList out.val addr ↔
    (query.begin.val ≤ addr ∧ addr < cursor.val ∧ ¬ InRangeList active_ranges.val addr)

theorem compute_unprotected_ranges_loop_spec
    (active_ranges : Slice Range) (query : Range) (e : Std.U64)
    (hactive : SortedDisjoint active_ranges.val)
    (hcap : CanEmitGaps active_ranges)
    (he_val : e.val = RangeEnd query)
    (he_max : RangeEnd query ≤ U64.max) :
    ∀ (fuel : Nat) (out : alloc.vec.Vec Range) (cursor : Std.U64) (i : Std.Usize),
      active_ranges.val.length - i.val = fuel →
      UnprotInv active_ranges query e out cursor i →
      ∃ out' cursor',
        compute_unprotected_ranges_loop active_ranges out e cursor i = ok (out', cursor') ∧
        out'.val.length ≤ active_ranges.val.length ∧
        query.begin.val ≤ cursor'.val ∧
        cursor'.val ≤ e.val ∧
        SortedDisjoint out'.val ∧
        (∀ r ∈ out'.val, RangeEnd r ≤ cursor'.val) ∧
        (∀ addr, InRangeList out'.val addr ↔
          (query.begin.val ≤ addr ∧ addr < cursor'.val ∧ ¬ InRangeList active_ranges.val addr)) ∧
        (∀ addr, cursor'.val ≤ addr → addr < e.val → ¬ InRangeList active_ranges.val addr) := by
  have hactive_valid : AllRangesValid active_ranges.val := sortedDisjoint_allRangesValid hactive
  intro fuel
  induction fuel with
  | zero =>
    intro out cursor i hfuel hinv
    have hi_eq : i.val = active_ranges.val.length := by have := hinv.hi_le; omega
    have hnotlt : ¬ (i < Slice.len active_ranges) := by
      have hlen := slice_len_val active_ranges
      scalar_tac
    have hbody : compute_unprotected_ranges_loop.body active_ranges e out cursor i =
        ok (.done (out, cursor)) := by
      unfold compute_unprotected_ranges_loop.body
      simp [hnotlt]
    refine ⟨out, cursor, ?_, by have := hinv.hout_len; omega,
      hinv.hcur_lo, hinv.hcur_hi, hinv.hout_sd, hinv.hout_end, hinv.hbytes, ?_⟩
    · unfold compute_unprotected_ranges_loop
      exact loop_done _ (out, cursor, i) _ hbody
    · intro addr hge hlt hin
      rcases hin with ⟨r, hmem, haddr⟩
      obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
      have hmin := hinv.hprev_covered k hk (by omega)
      unfold InRange at haddr
      omega
  | succ fuel ih =>
    intro out cursor i hfuel hinv
    have hi_lt : i.val < active_ranges.val.length := by have := hinv.hi_le; omega
    have hi_lt_u : i < Slice.len active_ranges := by
      have hlen := slice_len_val active_ranges
      scalar_tac
    by_cases hcur_lt : cursor < e
    · have hcur_lt_nat : cursor.val < e.val := by scalar_tac
      have hidx := slice_index_ok active_ranges i hi_lt
      set r := active_ranges.val[i.val]'hi_lt
      have hvr : RangeValid r := hactive_valid _ (List.getElem_mem hi_lt)
      obtain ⟨r_end, hr_end, hr_end_val⟩ := u64_add_ok r.begin r.length hvr.2
      have hmax := slice_length_le_max active_ranges
      obtain ⟨i2, hi2, hi2_val⟩ := usize_add_ok i 1#usize (by simp; omega)
      by_cases hre_le : r_end <= cursor
      · have hre_le_nat : r_end.val ≤ cursor.val := by scalar_tac
        have hbody : compute_unprotected_ranges_loop.body active_ranges e out cursor i =
            ok (.cont (out, cursor, i2)) := by
          unfold compute_unprotected_ranges_loop.body
          simp only [hi_lt_u, ↓reduceIte, hcur_lt, hidx, bind_ok, hr_end, hre_le, hi2]
        have hinv' : UnprotInv active_ranges query e out cursor i2 :=
          { hi_le := by simp at hi2_val; omega
            hcur_lo := hinv.hcur_lo
            hcur_hi := hinv.hcur_hi
            hout_len := by have := hinv.hout_len; simp at hi2_val; omega
            hout_sd := hinv.hout_sd
            hout_end := hinv.hout_end
            hprev_covered := by
              intro k hk hkn
              by_cases hki : k = i.val
              · subst hki
                change min (RangeEnd r) e.val ≤ cursor.val
                unfold RangeEnd; omega
              · exact hinv.hprev_covered k hk (by simp at hi2_val; omega)
            hbytes := hinv.hbytes }
        obtain ⟨out', cursor', hres, hrest⟩ :=
          ih out cursor i2 (by simp at hi2_val; omega) hinv'
        refine ⟨out', cursor', ?_, hrest⟩
        unfold compute_unprotected_ranges_loop at hres ⊢
        rw [loop_cont _ (out, cursor, i) (out, cursor, i2) hbody]
        exact hres
      · have hre_gt_nat : cursor.val < r_end.val := by scalar_tac
        by_cases hrb_ge : r.begin >= e
        · have hrb_ge_nat : e.val ≤ r.begin.val := by scalar_tac
          have hbody : compute_unprotected_ranges_loop.body active_ranges e out cursor i =
              ok (.done (out, cursor)) := by
            unfold compute_unprotected_ranges_loop.body
            simp only [hi_lt_u, ↓reduceIte, hcur_lt, hidx, bind_ok, hr_end, hre_le, hrb_ge]
          refine ⟨out, cursor, ?_, by have := hinv.hout_len; omega,
            hinv.hcur_lo, hinv.hcur_hi, hinv.hout_sd, hinv.hout_end, hinv.hbytes, ?_⟩
          · unfold compute_unprotected_ranges_loop
            exact loop_done _ (out, cursor, i) _ hbody
          · intro addr hge hlt hin
            rcases hin with ⟨ar, hmem, haddr⟩
            obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
            by_cases hki : k < i.val
            · have hmin := hinv.hprev_covered k hk hki
              unfold InRange at haddr
              omega
            · have hb_le := sortedDisjoint_begin_le_begin_of_le hactive hi_lt hk (by omega)
              change r.begin.val ≤ (active_ranges.val[k]'hk).begin.val at hb_le
              unfold InRange at haddr
              omega
        · have hrb_lt_nat : r.begin.val < e.val := by scalar_tac
          have hout_step : ∃ out1 : alloc.vec.Vec Range,
              (if r.begin > cursor then
                do
                let i2 ← r.begin - cursor
                alloc.vec.Vec.push out ({ begin := cursor, length := i2 } : Range)
               else ok out) = ok out1 ∧
              out1.val.length ≤ i.val + 1 ∧
              SortedDisjoint out1.val ∧
              (∀ x ∈ out1.val, RangeEnd x ≤ max cursor.val r.begin.val) ∧
              (∀ addr, InRangeList out1.val addr ↔
                InRangeList out.val addr ∨ (cursor.val ≤ addr ∧ addr < r.begin.val)) := by
            by_cases hgap : r.begin > cursor
            · simp only [hgap, ↓reduceIte]
              have hgap_nat : cursor.val < r.begin.val := by scalar_tac
              obtain ⟨glen, hglen, hglen_val⟩ := u64_sub_ok r.begin cursor (by omega)
              rw [hglen, bind_ok]
              have hpush_lt : out.val.length < Usize.max := by
                have := hinv.hout_len
                unfold CanEmitGaps at hcap
                omega
              let g : Range := { begin := cursor, length := glen }
              obtain ⟨out1, hout1, hout1_val⟩ := vec_push_ok out g hpush_lt
              have hg_valid : RangeValid g := by
                unfold RangeValid RangeEnd; dsimp [g]
                have := u64_val_le_max r.begin
                omega
              refine ⟨out1, hout1, by rw [hout1_val]; simp; have := hinv.hout_len; omega, ?_, ?_, ?_⟩
              · rw [hout1_val]
                exact sortedDisjoint_append_singleton hinv.hout_sd hg_valid
                  (fun x hx => hinv.hout_end x hx)
              · intro x hx
                rw [hout1_val, List.mem_append, List.mem_singleton] at hx
                rcases hx with hx | rfl
                · have := hinv.hout_end x hx; omega
                · unfold RangeEnd; dsimp [g]; omega
              · intro addr
                unfold InRangeList
                rw [hout1_val]
                simp only [List.mem_append, List.mem_singleton]
                constructor
                · rintro ⟨x, hx | rfl, haddr⟩
                  · exact Or.inl ⟨x, hx, haddr⟩
                  · right; unfold InRange RangeEnd at haddr; dsimp [g] at haddr; omega
                · rintro (⟨x, hx, haddr⟩ | ⟨h1, h2⟩)
                  · exact ⟨x, Or.inl hx, haddr⟩
                  · exact ⟨g, Or.inr rfl, by unfold InRange RangeEnd; dsimp [g]; omega⟩
            · simp only [hgap, ↓reduceIte]
              have hgap_nat : r.begin.val ≤ cursor.val := by scalar_tac
              refine ⟨out, rfl, by have := hinv.hout_len; omega, hinv.hout_sd, ?_, ?_⟩
              · intro x hx; have := hinv.hout_end x hx; omega
              · intro addr; constructor
                · exact Or.inl
                · rintro (h | ⟨h1, h2⟩)
                  · exact h
                  · omega
          obtain ⟨out1, hout1_eq, hout1_len, hout1_sd, hout1_end, hout1_in⟩ := hout_step
          have hre_gt_u : r_end > cursor := by scalar_tac
          let cursor1 : Std.U64 := if r_end < e then r_end else e
          have hcur1_val : cursor1.val = min r_end.val e.val := by
            dsimp [cursor1]
            by_cases hlt : r_end < e
            · simp only [hlt, ↓reduceIte]
              have : r_end.val < e.val := by scalar_tac
              omega
            · simp only [hlt, ↓reduceIte]
              have : e.val ≤ r_end.val := by scalar_tac
              omega
          have hbody : compute_unprotected_ranges_loop.body active_ranges e out cursor i =
              ok (.cont (out1, cursor1, i2)) := by
            unfold compute_unprotected_ranges_loop.body
            simp only [hi_lt_u, ↓reduceIte, hcur_lt, hidx, bind_ok, hr_end, hre_le, hrb_ge,
              hout1_eq, hre_gt_u, hi2]
            dsimp [cursor1]
            by_cases hlt : r_end < e <;> simp [hlt]
          have hinv' : UnprotInv active_ranges query e out1 cursor1 i2 :=
            { hi_le := by simp at hi2_val; omega
              hcur_lo := by have := hinv.hcur_lo; omega
              hcur_hi := by omega
              hout_len := by simp at hi2_val; omega
              hout_sd := hout1_sd
              hout_end := by
                intro x hx
                have := hout1_end x hx
                unfold RangeValid RangeEnd at hvr
                omega
              hprev_covered := by
                intro k hk hkn
                by_cases hki : k = i.val
                · subst hki
                  change min (RangeEnd r) e.val ≤ cursor1.val
                  unfold RangeEnd; omega
                · have := hinv.hprev_covered k hk (by simp at hi2_val; omega)
                  omega
              hbytes := by
                intro addr
                rw [hout1_in, hinv.hbytes]
                constructor
                · rintro (⟨h1, h2, h3⟩ | ⟨h1, h2⟩)
                  · exact ⟨h1, by omega, h3⟩
                  · refine ⟨by have := hinv.hcur_lo; omega, by omega, ?_⟩
                    intro hin
                    rcases hin with ⟨ar, hmem, haddr⟩
                    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hmem
                    by_cases hki : k < i.val
                    · have hmin := hinv.hprev_covered k hk hki
                      unfold InRange at haddr
                      omega
                    · have hb_le := sortedDisjoint_begin_le_begin_of_le hactive hi_lt hk (by omega)
                      change r.begin.val ≤ (active_ranges.val[k]'hk).begin.val at hb_le
                      unfold InRange at haddr
                      omega
                · intro ⟨hq_le, hlt_cur1, hnot_in⟩
                  by_cases hlt_cur : addr < cursor.val
                  · exact Or.inl ⟨hq_le, hlt_cur, hnot_in⟩
                  · right
                    refine ⟨by omega, ?_⟩
                    by_contra hge_rb
                    apply hnot_in
                    refine ⟨r, List.getElem_mem hi_lt, ?_⟩
                    unfold InRange RangeEnd
                    omega }
          obtain ⟨out', cursor', hres, hrest⟩ :=
            ih out1 cursor1 i2 (by simp at hi2_val; omega) hinv'
          refine ⟨out', cursor', ?_, hrest⟩
          unfold compute_unprotected_ranges_loop at hres ⊢
          rw [loop_cont _ (out, cursor, i) (out1, cursor1, i2) hbody]
          exact hres
    · have hcur_ge_nat : e.val ≤ cursor.val := by scalar_tac
      have hbody : compute_unprotected_ranges_loop.body active_ranges e out cursor i =
          ok (.done (out, cursor)) := by
        unfold compute_unprotected_ranges_loop.body
        simp only [hi_lt_u, ↓reduceIte, hcur_lt]
      refine ⟨out, cursor, ?_, by have := hinv.hout_len; omega,
        hinv.hcur_lo, hinv.hcur_hi, hinv.hout_sd, hinv.hout_end, hinv.hbytes, ?_⟩
      · unfold compute_unprotected_ranges_loop
        exact loop_done _ (out, cursor, i) _ hbody
      · intro addr hge hlt; omega

theorem compute_unprotected_ranges_spec
    (active_ranges : Slice Range) (query : Range)
    (hactive : SortedDisjoint active_ranges.val)
    (hcap : CanEmitGaps active_ranges)
    (hquery : RangeNoOverflow query) :
    ∃ out, compute_unprotected_ranges active_ranges query = .ok out ∧
      SortedDisjoint out.val ∧
      ∀ addr, InRangeList out.val addr ↔
        (InRange query addr ∧ ¬ InRangeList active_ranges.val addr) := by
  unfold compute_unprotected_ranges
  by_cases hlen0 : query.length = 0#u64
  · simp only [hlen0, ↓reduceIte]
    refine ⟨alloc.vec.Vec.new Range, rfl, ?_, ?_⟩
    · rw [vec_new_val]; exact trivial
    · intro addr
      simp only [InRangeList, vec_new_val, List.not_mem_nil, false_and, exists_false, false_iff]
      intro ⟨hin, _⟩
      unfold InRange RangeEnd at hin
      rw [hlen0] at hin; simp at hin; omega
  · simp only [hlen0, ↓reduceIte]
    obtain ⟨o, ho, ho_spec⟩ := checked_add_u64_spec query.begin query.length
    rw [ho, bind_ok]
    cases o with
    | none =>
      unfold RangeNoOverflow RangeEnd at hquery; omega
    | some e =>
      dsimp only
      obtain ⟨he_val, he_max⟩ := ho_spec
      have hinv0 : UnprotInv active_ranges query e (alloc.vec.Vec.new Range) query.begin 0#usize :=
        { hi_le := by simp
          hcur_lo := le_refl _
          hcur_hi := by omega
          hout_len := by rw [vec_new_val]; simp
          hout_sd := by rw [vec_new_val]; exact trivial
          hout_end := by rw [vec_new_val]; intro _ h; cases h
          hprev_covered := by intro _ _ h; simp at h
          hbytes := by
            intro addr
            simp only [InRangeList, vec_new_val, List.not_mem_nil, false_and, exists_false,
              false_iff]
            omega }
      obtain ⟨out, cursor, hloop, hout_len, hcur_lo, hcur_hi, hout_sd, hout_end, hbytes, htail⟩ :=
        compute_unprotected_ranges_loop_spec active_ranges query e hactive hcap he_val hquery
          active_ranges.val.length (alloc.vec.Vec.new Range) query.begin 0#usize (by simp) hinv0
      rw [hloop, bind_ok]
      change ∃ out_res,
        (if cursor < e then do
            let i ← e - cursor
            alloc.vec.Vec.push out ({ begin := cursor, length := i } : Range)
          else ok out) = ok out_res ∧
        SortedDisjoint out_res.val ∧
        ∀ addr, InRangeList out_res.val addr ↔
          (InRange query addr ∧ ¬ InRangeList active_ranges.val addr)
      by_cases hcur_lt : cursor < e
      · simp only [hcur_lt, ↓reduceIte]
        have hcur_lt_nat : cursor.val < e.val := by scalar_tac
        obtain ⟨tlen, htlen, htlen_val⟩ := u64_sub_ok e cursor (by omega)
        rw [htlen, bind_ok]
        have hpush_lt : out.val.length < Usize.max := by
          unfold CanEmitGaps at hcap; omega
        let g : Range := { begin := cursor, length := tlen }
        obtain ⟨out', hout', hout'_val⟩ := vec_push_ok out g hpush_lt
        have hg_valid : RangeValid g := by
          unfold RangeValid RangeEnd; dsimp [g]; omega
        refine ⟨out', hout', ?_, ?_⟩
        · rw [hout'_val]
          exact sortedDisjoint_append_singleton hout_sd hg_valid hout_end
        · intro addr
          have hmem_iff : InRangeList out'.val addr ↔ InRangeList out.val addr ∨ InRange g addr := by
            unfold InRangeList
            rw [hout'_val]
            simp only [List.mem_append, List.mem_singleton]
            constructor
            · rintro ⟨x, hx | rfl, haddr⟩
              · exact Or.inl ⟨x, hx, haddr⟩
              · exact Or.inr haddr
            · rintro (⟨x, hx, haddr⟩ | hg)
              · exact ⟨x, Or.inl hx, haddr⟩
              · exact ⟨g, Or.inr rfl, hg⟩
          rw [hmem_iff, hbytes]
          constructor
          · rintro (⟨h1, h2, h3⟩ | hg)
            · exact ⟨⟨h1, by unfold RangeEnd; omega⟩, h3⟩
            · unfold InRange RangeEnd at hg; dsimp [g] at hg
              refine ⟨⟨by omega, by unfold RangeEnd; omega⟩, ?_⟩
              exact htail addr (by omega) (by omega)
          · rintro ⟨⟨h1, h2⟩, hnot⟩
            unfold RangeEnd at h2
            by_cases hlt : addr < cursor.val
            · exact Or.inl ⟨h1, hlt, hnot⟩
            · right; unfold InRange RangeEnd; dsimp [g]; omega
      · simp only [hcur_lt, ↓reduceIte]
        have hcur_ge_nat : e.val ≤ cursor.val := by scalar_tac
        have hcur_eq : cursor.val = RangeEnd query := by unfold RangeEnd; omega
        refine ⟨out, rfl, hout_sd, ?_⟩
        intro addr
        rw [hbytes]
        unfold InRange
        rw [hcur_eq, and_assoc]

-- ============================================================================
-- 12. Vec/Slice Primitive Specifications
-- ============================================================================

theorem usize_sub_ok (x y : Std.Usize) (h : y.val ≤ x.val) :
    ∃ z : Std.Usize, (x - y : Result Std.Usize) = ok z ∧ z.val = x.val - y.val :=
  uscalar_sub_ok x y h

theorem vec_len_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.len v).val = v.val.length := by
  simp [alloc.vec.Vec.len]

theorem vec_length_le_max {α : Type _} (v : alloc.vec.Vec α) :
    v.val.length ≤ Usize.max := by
  have h := usize_val_le_max (alloc.vec.Vec.len v)
  rwa [vec_len_val] at h

theorem vec_deref_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.deref v).val = v.val := by
  simp [alloc.vec.Vec.deref]

theorem vec_index_ok {α : Type _} (v : alloc.vec.Vec α) (i : Std.Usize)
    (h : i.val < v.val.length) :
    alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice α) v i = ok (v.val[i.val]'h) := by
  simp [alloc.vec.Vec.index_slice_index, alloc.vec.Vec.index_usize, List.getElem?_eq_getElem h]

theorem vec_index_mut_ok {α : Type _} (v : alloc.vec.Vec α) (i : Std.Usize)
    (h : i.val < v.val.length) :
    alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice α) v i =
      ok (v.val[i.val]'h, v.set i) := by
  simp [alloc.vec.Vec.index_mut_slice_index, alloc.vec.Vec.index_mut_usize,
    alloc.vec.Vec.index_usize, List.getElem?_eq_getElem h]

theorem vec_set_val {α : Type _} (v : alloc.vec.Vec α) (i : Std.Usize) (x : α) :
    (v.set i x).val = v.val.set i.val x := by
  simp [alloc.vec.Vec.set]

theorem vec_resize_truncate_ok (v : alloc.vec.Vec Range) (new_len : Std.Usize) (val : Range)
    (h : new_len.val < v.val.length) :
    ∃ v' : alloc.vec.Vec Range,
      alloc.vec.Vec.resize Range.Insts.CoreCloneClone v new_len val = ok v' ∧
      v'.val = v.val.take new_len.val := by
  unfold alloc.vec.Vec.resize
  have hlt : new_len.val < v.length := h
  simp only [hlt, ↓reduceIte]
  refine ⟨_, rfl, ?_⟩
  simp [List.resize, show new_len.val - v.val.length = 0 by omega]

theorem slice_is_empty_ok {α : Type _} (s : Slice α) :
    core.slice.Slice.is_empty s = ok (decide (s.val.length = 0)) := by
  simp [core.slice.Slice.is_empty, Slice.length]

theorem vec_is_empty_ok {α : Type _} (v : alloc.vec.Vec α) :
    alloc.vec.Vec.is_empty v = ok (decide (v.val.length = 0)) := by
  simp [alloc.vec.Vec.is_empty, alloc.vec.Vec.length]

theorem vec_insert_at_loop_spec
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
    have hi_eq : i.val = idx.val := by omega
    have hnotgt : ¬ (i > idx) := by scalar_tac
    have hbody : vec_insert_at_loop.body idx v i = ok (.done v) := by
      unfold vec_insert_at_loop.body
      simp [hnotgt]
    refine ⟨v, ?_, hvlen, ?_, ?_⟩
    · unfold vec_insert_at_loop
      exact loop_done _ (v, i) _ hbody
    · intro k hk; exact hlo k (by omega)
    · intro k hk1 hk2; exact hhi k (by omega) hk2
  | succ fuel ih =>
    intro v i hi_ge hi_le hfuel hvlen hlo hhi
    have hgt_nat : idx.val < i.val := by omega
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
      simp only [hgt, ↓reduceIte, hi1, bind_ok, hget, hmut, v1]
      rfl
    have hv1_len : v1.val.length = orig.length + 1 := by rw [hv1_val, List.length_set, hvlen]
    have hlo' : ∀ k (hk : k < i1.val), v1.val[k]'(by omega) = orig[k]'(by omega) := by
      intro k hk
      simp only [hv1_val]
      rw [List.getElem_set_ne (by simp at hi1_val; omega)]
      exact hlo k (by simp at hi1_val; omega)
    have hhi' : ∀ k (hk1 : i1.val < k) (hk2 : k ≤ orig.length),
        v1.val[k]'(by omega) = orig[k - 1]'(by omega) := by
      intro k hk1 hk2
      simp only [hv1_val]
      by_cases hki : k = i.val
      · subst hki
        rw [List.getElem_set_self]
        have heq_idx : i1.val = i.val - 1 := by simp at hi1_val; omega
        have hlo_i1 := hlo i1.val (by omega)
        simpa [heq_idx] using hlo_i1
      · rw [List.getElem_set_ne (by omega)]
        exact hhi k (by simp at hi1_val; omega) hk2
    obtain ⟨v', hv', hrest⟩ :=
      ih v1 i1 (by simp at hi1_val; omega) (by simp at hi1_val; omega)
        (by simp at hi1_val; omega) hv1_len hlo' hhi'
    refine ⟨v', ?_, hrest⟩
    unfold vec_insert_at_loop at hv' ⊢
    rw [loop_cont _ (v, i) (v1, i1) hbody]
    exact hv'

theorem vec_insert_at_spec
    (v : alloc.vec.Vec Range) (idx : Std.Usize) (val : Range)
    (hcap : v.val.length < Usize.max) (hidx : idx.val ≤ v.val.length) :
    ∃ v', vec_insert_at v idx val = ok v' ∧
      v'.val = v.val.take idx.val ++ [val] ++ v.val.drop idx.val := by
  unfold vec_insert_at
  obtain ⟨v1, hv1, hv1_val⟩ := vec_push_ok v val hcap
  rw [hv1, bind_ok]
  have hv1_len : v1.val.length = v.val.length + 1 := by rw [hv1_val]; simp
  have hlen_val : (alloc.vec.Vec.len v1).val = v.val.length + 1 := by
    rw [vec_len_val, hv1_len]
  obtain ⟨i1, hi1, hi1_val⟩ := usize_sub_ok (alloc.vec.Vec.len v1) 1#usize (by simp; omega)
  dsimp only
  rw [hi1, bind_ok]
  have hi1_eq : i1.val = v.val.length := by simp at hi1_val; omega
  have hlo0 : ∀ k (hk : k < i1.val), v1.val[k]'(by omega) = v.val[k]'(by omega) := by
    intro k hk
    simp only [hv1_val]
    rw [List.getElem_append_left (by omega)]
  have hhi0 : ∀ k (hk1 : i1.val < k) (hk2 : k ≤ v.val.length),
      v1.val[k]'(by omega) = v.val[k - 1]'(by omega) := by
    intro k hk1 hk2; omega
  obtain ⟨v2, hv2, hv2_len, hlo2, hhi2⟩ :=
    vec_insert_at_loop_spec v.val idx hidx (i1.val - idx.val) v1 i1
      (by omega) (by omega) rfl hv1_len hlo0 hhi0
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
    · rw [List.getElem_set_ne (by omega)]
      rw [hlo2 k hlt]
      rw [List.getElem_append_left (by simp [htake_len]; omega)]
      rw [List.getElem_append_left (by omega)]
      simp
    · by_cases heq : k = idx.val
      · subst heq
        rw [List.getElem_set_self]
        rw [List.getElem_append_left (by simp [htake_len])]
        rw [List.getElem_append_right (by omega)]
        simp [htake_len]
      · rw [List.getElem_set_ne (by omega)]
        rw [hhi2 k (by omega) (by simp [hv2_len] at hk1; omega)]
        rw [List.getElem_append_right (by simp [htake_len]; omega)]
        simp only [List.length_append, htake_len, List.length_singleton, List.getElem_drop]
        congr 1; omega

theorem vec_remove_at_loop_spec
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
    have hi_eq : i.val = last.val := by omega
    have hnotlt : ¬ (i < last) := by scalar_tac
    have hbody : vec_remove_at_loop.body last v i = ok (.done v) := by
      unfold vec_remove_at_loop.body
      simp [hnotlt]
    refine ⟨v, ?_, hvlen, hlo, ?_⟩
    · unfold vec_remove_at_loop
      exact loop_done _ (v, i) _ hbody
    · intro k hk1 hk2; exact hmid k hk1 (by omega)
  | succ fuel ih =>
    intro v i hi_ge hi_le hfuel hvlen hlo hmid hhi
    have hlt_nat : i.val < last.val := by omega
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
      simp only [hlt, ↓reduceIte, hi1, bind_ok, hget, hmut, v1]
      rfl
    have hv1_len : v1.val.length = orig.length := by rw [hv1_val, List.length_set, hvlen]
    have hlo' : ∀ k (hk : k < idx.val), v1.val[k]'(by omega) = orig[k]'(by omega) := by
      intro k hk
      simp only [hv1_val]
      rw [List.getElem_set_ne (by omega)]
      exact hlo k hk
    have hmid' : ∀ k (_hk1 : idx.val ≤ k) (hk2 : k < i1.val),
        v1.val[k]'(by omega) = orig[k + 1]'(by omega) := by
      intro k _hk1 hk2
      simp only [hv1_val]
      by_cases hki : k = i.val
      · subst hki
        rw [List.getElem_set_self]
        have hi1_eq : i1.val = i.val + 1 := by simp at hi1_val; omega
        have hhi_i1 := hhi i1.val (by omega) (by omega)
        simpa [hi1_eq] using hhi_i1
      · rw [List.getElem_set_ne (by omega)]
        exact hmid k _hk1 (by simp at hi1_val; omega)
    have hhi' : ∀ k (_hk1 : i1.val ≤ k) (hk2 : k < orig.length),
        v1.val[k]'(by omega) = orig[k]'(by omega) := by
      intro k _hk1 hk2
      simp only [hv1_val]
      rw [List.getElem_set_ne (by simp at hi1_val; omega)]
      exact hhi k (by simp at hi1_val; omega) hk2
    obtain ⟨v', hv', hrest⟩ :=
      ih v1 i1 (by simp at hi1_val; omega) (by simp at hi1_val; omega)
        (by simp at hi1_val; omega) hv1_len hlo' hmid' hhi'
    refine ⟨v', ?_, hrest⟩
    unfold vec_remove_at_loop at hv' ⊢
    rw [loop_cont _ (v, i) (v1, i1) hbody]
    exact hv'

theorem vec_remove_at_spec
    (v : alloc.vec.Vec Range) (idx : Std.Usize) (hidx : idx.val < v.val.length) :
    ∃ rem v', vec_remove_at v idx = ok (rem, v') ∧
      rem = v.val[idx.val]'hidx ∧
      v'.val = v.val.take idx.val ++ v.val.drop (idx.val + 1) := by
  unfold vec_remove_at
  have hget := vec_index_ok v idx hidx
  rw [hget, bind_ok]
  have hlen_val := vec_len_val v
  obtain ⟨last, hlast, hlast_val⟩ := usize_sub_ok (alloc.vec.Vec.len v) 1#usize (by simp; omega)
  dsimp only
  rw [hlast, bind_ok]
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
    · rw [hlo1 k hlt, List.getElem_append_left (by omega)]
      simp
    · rw [hmid1 k (by omega) (by simp [hv1_len] at hk1; omega)]
      rw [List.getElem_append_right (by omega), List.getElem_drop]
      congr 1; omega

theorem clone_slice_loop_spec (src : Slice Range) :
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
      have hlen := slice_len_val src; scalar_tac
    have hbody : clone_slice_loop.body src out i = ok (.done out) := by
      unfold clone_slice_loop.body; simp [hnotlt]
    refine ⟨out, ?_, ?_⟩
    · unfold clone_slice_loop; exact loop_done _ (out, i) _ hbody
    · rw [hout, heq, List.take_length]
  | succ fuel ih =>
    intro out i hi hfuel hout
    have hlt : i.val < src.val.length := by omega
    have hlt_u : i < Slice.len src := by
      have hlen := slice_len_val src; scalar_tac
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
    rw [loop_cont _ (out, i) (out1, i2) hbody]
    exact hres

theorem clone_slice_spec (src : Slice Range) :
    ∃ v, clone_slice src = ok v ∧ v.val = src.val := by
  unfold clone_slice
  exact clone_slice_loop_spec src src.val.length (alloc.vec.Vec.new Range) 0#usize
    (by simp) (by simp) (by rw [vec_new_val]; simp)

theorem slices_eq_loop_spec (a b : Slice Range) (hlen : a.val.length = b.val.length) :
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
        · unfold slices_eq_loop at hres ⊢
          rw [loop_cont _ i i2 hbody]; exact hres
        · rw [hres_iff]
          have hreq : ra = rb := by
            rcases hra : ra with ⟨ab, al⟩
            rcases hrb : rb with ⟨bb, bl⟩
            rw [hra, hrb] at hbeq hleq
            dsimp at hbeq hleq
            simp [hbeq, hleq]
          constructor
          · intro hall k hk hge
            by_cases hki : k = i.val
            · subst hki; exact hreq
            · exact hall k hk (by simp at hi2_val; omega)
          · intro hall k hk hge
            exact hall k hk (by simp at hi2_val; omega)
      · have hlne : (ra.length != rb.length) = true := bne_iff_ne.mpr hleq
        have hbody : slices_eq_loop.body a b i = ok (.done false) := by
          unfold slices_eq_loop.body
          simp only [hlt_u, ↓reduceIte, hidxa, bind_ok, hidxb, hbne, Bool.false_eq_true, hlne]
        refine ⟨false, ?_, ?_⟩
        · unfold slices_eq_loop; exact loop_done _ i _ hbody
        · simp only [Bool.false_eq_true, false_iff]
          intro hall
          have := hall i.val hlt (le_refl _)
          exact hleq (congrArg Range.length this)
    · have hbne : (ra.begin != rb.begin) = true := bne_iff_ne.mpr hbeq
      have hbody : slices_eq_loop.body a b i = ok (.done false) := by
        unfold slices_eq_loop.body
        simp only [hlt_u, ↓reduceIte, hidxa, bind_ok, hidxb, hbne]
      refine ⟨false, ?_, ?_⟩
      · unfold slices_eq_loop; exact loop_done _ i _ hbody
      · simp only [Bool.false_eq_true, false_iff]
        intro hall
        have := hall i.val hlt (le_refl _)
        exact hbeq (congrArg Range.begin this)

theorem slices_eq_spec (a b : Slice Range) :
    ∃ res, slices_eq a b = ok res ∧ (res = true ↔ a.val = b.val) := by
  unfold slices_eq
  by_cases hlen : Slice.len a = Slice.len b
  · have hne : (Slice.len a != Slice.len b) = false := by simp [hlen]
    simp only [hne, Bool.false_eq_true, ↓reduceIte]
    have hlen_nat : a.val.length = b.val.length := by
      have ha := slice_len_val a
      have hb := slice_len_val b
      have := congrArg UScalar.val hlen
      omega
    obtain ⟨res, hres, hres_iff⟩ :=
      slices_eq_loop_spec a b hlen_nat a.val.length 0#usize (by simp) (by simp)
    refine ⟨res, hres, ?_⟩
    rw [hres_iff]
    constructor
    · intro hall
      apply List.ext_getElem hlen_nat
      intro k hk _; exact hall k hk (by simp)
    · intro heq k hk _; simp [heq]
  · have hne : (Slice.len a != Slice.len b) = true := bne_iff_ne.mpr hlen
    simp only [hne, ↓reduceIte]
    refine ⟨false, rfl, ?_⟩
    simp only [Bool.false_eq_true, false_iff]
    intro heq
    apply hlen
    apply UScalar.eq_of_val_eq
    rw [slice_len_val, slice_len_val, heq]

theorem find_range_idx_loop_spec (ranges : Slice Range) (target : Range) :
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
    refine ⟨none, ?_, ?_⟩
    · unfold find_range_idx_loop; exact loop_done _ i _ hbody
    · intro k hk hge; omega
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
          simp only [r, hr] at hbeq hleq
          simp [hbeq, hleq]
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

theorem find_range_idx_spec (ranges : Slice Range) (target : Range) :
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
    rcases hspec with ⟨h1, _, h3⟩
    exact ⟨h1, h3⟩

def geDesc (a b : Range) : Prop :=
  b.length.val < a.length.val ∨ (a.length.val = b.length.val ∧ b.begin.val ≤ a.begin.val)

theorem geDesc_trans {a b c : Range} (hab : geDesc a b) (hbc : geDesc b c) :
    geDesc a c := by
  unfold geDesc at hab hbc ⊢
  omega

theorem perm_insert_at {α : Type _} (l : List α) (x : α) (idx : Nat) :
    List.Perm (l.take idx ++ [x] ++ l.drop idx) (x :: l) := by
  have h1 : List.Perm (l.take idx ++ ([x] ++ l.drop idx)) (([x] ++ l.drop idx) ++ l.take idx) :=
    List.perm_append_comm
  have h2 : List.Perm (([x] ++ l.drop idx) ++ l.take idx) ([x] ++ (l.take idx ++ l.drop idx)) := by
    rw [List.append_assoc]
    exact List.Perm.append_left [x] List.perm_append_comm
  have h3 := h1.trans h2
  rw [List.take_append_drop] at h3
  simpa [List.append_assoc] using h3

theorem pairwise_insert_at {α : Type _} {R : α → α → Prop}
    {l : List α} {x : α} {idx : Nat}
    (hp : l.Pairwise R)
    (hbefore : ∀ k (hk : k < l.length), k < idx → R (l[k]'hk) x)
    (hafter : ∀ k (hk : k < l.length), idx ≤ k → R x (l[k]'hk)) :
    (l.take idx ++ [x] ++ l.drop idx).Pairwise R := by
  have htake : (l.take idx).Pairwise R := hp.sublist (List.take_sublist idx l)
  have hdrop : (l.drop idx).Pairwise R := hp.sublist (List.drop_sublist idx l)
  have hx_drop : ([x] ++ l.drop idx).Pairwise R := by
    simp only [List.singleton_append, List.pairwise_cons]
    refine ⟨?_, hdrop⟩
    intro y hy
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hy
    rw [List.getElem_drop]
    exact hafter (idx + k) (by simp at hk; omega) (by omega)
  rw [List.append_assoc, List.pairwise_append]
  refine ⟨htake, hx_drop, ?_⟩
  intro a ha b hb
  obtain ⟨i, hi, rfl⟩ := List.mem_iff_getElem.mp ha
  rw [List.getElem_take]
  simp only [List.singleton_append, List.mem_cons] at hb
  rcases hb with rfl | hb_drop
  · exact hbefore i (by simp at hi; omega) (by simp at hi; omega)
  · obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hb_drop
    rw [List.getElem_drop]
    exact List.pairwise_iff_getElem.mp hp i (idx + j) (by simp at hi; omega)
      (by simp at hj; omega) (by simp at hi; omega)

def gtDesc (a b : Range) : Prop :=
  a.length.val > b.length.val ∨ (a.length.val = b.length.val ∧ a.begin.val > b.begin.val)

instance : DecidableRel gtDesc := fun a b => by
  unfold gtDesc; infer_instance

theorem gap_gt_desc_spec (a b : Range) :
    ∃ res, gap_gt_desc a b = ok res ∧ (res = true ↔ gtDesc a b) := by
  unfold gap_gt_desc
  by_cases hgt : a.length > b.length
  · simp only [hgt, ↓reduceIte]
    have hgt_nat : a.length.val > b.length.val := by scalar_tac
    exact ⟨true, rfl, by simp [gtDesc, hgt_nat]⟩
  · simp only [hgt, ↓reduceIte]
    have hle_nat : a.length.val ≤ b.length.val := by scalar_tac
    by_cases heq : a.length = b.length
    · simp only [heq, ↓reduceIte]
      have heq_nat : a.length.val = b.length.val := congrArg UScalar.val heq
      by_cases hbg : a.begin > b.begin
      · have hbg_nat : a.begin.val > b.begin.val := by scalar_tac
        exact ⟨true, by simp [hbg], by simp [gtDesc, heq_nat, hbg_nat]⟩
      · have hbg_nat : a.begin.val ≤ b.begin.val := by scalar_tac
        refine ⟨false, by simp [hbg], ?_⟩
        simp only [Bool.false_eq_true, false_iff, gtDesc]; omega
    · simp only [heq, ↓reduceIte]
      have hne_nat : a.length.val ≠ b.length.val := fun h => heq (UScalar.eq_of_val_eq h)
      refine ⟨false, rfl, ?_⟩
      simp only [Bool.false_eq_true, false_iff, gtDesc]; omega

def insertDesc (l : List Range) (gap : Range) : List Range :=
  match l with
  | [] => [gap]
  | x :: xs => if gtDesc gap x then gap :: x :: xs else x :: insertDesc xs gap

theorem insertDesc_perm (l : List Range) (gap : Range) :
    List.Perm (insertDesc l gap) (gap :: l) := by
  induction l with
  | nil => exact List.Perm.refl _
  | cons x xs ih =>
    simp only [insertDesc]
    split_ifs
    · exact List.Perm.refl _
    · exact (List.Perm.cons x ih).trans (List.Perm.swap gap x xs)

theorem insertDesc_pairwise {l : List Range} (hp : l.Pairwise geDesc) (gap : Range) :
    (insertDesc l gap).Pairwise geDesc := by
  induction l with
  | nil => simp [insertDesc]
  | cons x xs ih =>
    simp only [insertDesc]
    have ⟨hhead, htail⟩ := List.pairwise_cons.mp hp
    split_ifs with hgt
    · refine List.pairwise_cons.mpr ⟨?_, hp⟩
      intro y hy
      have hgx : geDesc gap x := by
        rcases hgt with h | ⟨h1, h2⟩
        · exact Or.inl h
        · exact Or.inr ⟨h1, Nat.le_of_lt h2⟩
      simp only [List.mem_cons] at hy
      rcases hy with rfl | hy
      · exact hgx
      · exact geDesc_trans hgx (hhead y hy)
    · refine List.pairwise_cons.mpr ⟨?_, ih htail⟩
      intro y hy
      have hy' := (insertDesc_perm xs gap).subset hy
      simp only [List.mem_cons] at hy'
      rcases hy' with rfl | hy'
      · unfold geDesc; unfold gtDesc at hgt; omega
      · exact hhead y hy'

theorem insertDesc_take_eq (l : List Range) (gap : Range) (k : Nat) :
    (insertDesc (l.take k) gap).take k = (insertDesc l gap).take k := by
  induction k generalizing l with
  | zero => simp
  | succ k ih =>
    cases l with
    | nil => simp
    | cons x xs =>
      simp only [List.take_succ_cons, insertDesc]
      split_ifs
      · simp only [List.take_succ_cons]
        cases k with
        | zero => simp
        | succ m =>
          simp only [List.take_succ_cons, List.take_take]
          rw [Nat.min_eq_left (Nat.le_succ m)]
      · simp only [List.take_succ_cons, ih xs]

theorem insertDesc_eq_insert_at (l : List Range) (gap : Range) (pos : Nat)
    (hpos : pos ≤ l.length)
    (hbefore : ∀ k (hk : k < l.length), k < pos → ¬ gtDesc gap (l[k]'hk))
    (hafter : ∀ hlt : pos < l.length, gtDesc gap (l[pos]'hlt)) :
    l.take pos ++ gap :: l.drop pos = insertDesc l gap := by
  induction l generalizing pos with
  | nil =>
    have : pos = 0 := by simp at hpos; omega
    subst this; simp [insertDesc]
  | cons x xs ih =>
    cases pos with
    | zero =>
      have hgt : gtDesc gap x := hafter (by simp)
      simp [insertDesc, hgt]
    | succ p =>
      have hnot : ¬ gtDesc gap x := hbefore 0 (by simp) (by omega)
      simp only [List.take_succ_cons, List.drop_succ_cons, List.cons_append, insertDesc, hnot, ↓reduceIte]
      congr 1
      apply ih p (by simp at hpos; omega)
      · intro k hk hkp
        exact hbefore (k + 1) (by simp; omega) (by omega)
      · intro hlt
        exact hafter (by simp; omega)

theorem insertDesc_take_of_not_gt (l : List Range) (gap : Range) (k : Nat)
    (hp : l.Pairwise geDesc) (hk_pos : 0 < k) (hk_le : k ≤ l.length)
    (hnot : ¬ gtDesc gap (l[k - 1]'(by omega))) :
    (insertDesc l gap).take k = l.take k := by
  induction k generalizing l with
  | zero => omega
  | succ m ih =>
    cases l with
    | nil => simp at hk_le
    | cons x xs =>
      have ⟨hhead, htail⟩ := List.pairwise_cons.mp hp
      have hnot_x : ¬ gtDesc gap x := by
        cases m with
        | zero => exact hnot
        | succ m' =>
          simp only [Nat.add_sub_cancel] at hnot
          have hmem : (x :: xs)[m' + 1]'(by simp at hk_le ⊢; omega) ∈ xs := by
            simp only [List.getElem_cons_succ]
            exact List.getElem_mem (by simp at hk_le; omega)
          have hge := hhead _ hmem
          unfold geDesc at hge; unfold gtDesc at hnot ⊢; omega
      simp only [insertDesc, hnot_x, ↓reduceIte, List.take_succ_cons]
      congr 1
      cases m with
      | zero => simp
      | succ m' =>
        apply ih xs htail (by omega) (by simp at hk_le; omega)
        simpa using hnot

theorem find_gap_insert_idx_loop_spec
    (v : Slice Range) (gap : Range) :
    ∀ (fuel : Nat) (idx : Std.Usize),
      idx.val ≤ v.val.length →
      v.val.length - idx.val = fuel →
      (∀ k (hk : k < v.val.length), k < idx.val → ¬ gtDesc gap (v.val[k]'hk)) →
      ∃ pos : Std.Usize,
        find_gap_insert_idx_loop v gap idx = ok pos ∧
        pos.val ≤ v.val.length ∧
        (∀ k (hk : k < v.val.length), k < pos.val → ¬ gtDesc gap (v.val[k]'hk)) ∧
        (∀ hpos : pos.val < v.val.length, gtDesc gap (v.val[pos.val]'hpos)) := by
  intro fuel
  induction fuel with
  | zero =>
    intro idx hidx hfuel hbefore
    have hnotlt : ¬ (idx < Slice.len v) := by
      have := slice_len_val v; scalar_tac
    have hbody : find_gap_insert_idx_loop.body v gap idx = ok (.done idx) := by
      unfold find_gap_insert_idx_loop.body; simp [hnotlt]
    refine ⟨idx, ?_, hidx, hbefore, fun hpos => by omega⟩
    unfold find_gap_insert_idx_loop; exact loop_done _ idx _ hbody
  | succ fuel ih =>
    intro idx hidx hfuel hbefore
    have hlt : idx.val < v.val.length := by omega
    have hlt_u : idx < Slice.len v := by
      have := slice_len_val v; scalar_tac
    have hget := slice_index_ok v idx hlt
    set cur := v.val[idx.val]'hlt
    obtain ⟨b, hb, hb_iff⟩ := gap_gt_desc_spec gap cur
    have hmax := slice_length_le_max v
    obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    cases b with
    | true =>
      have hbody : find_gap_insert_idx_loop.body v gap idx = ok (.done idx) := by
        unfold find_gap_insert_idx_loop.body
        simp only [hlt_u, ↓reduceIte, hget, bind_ok, hb]
      refine ⟨idx, ?_, hidx, hbefore, fun _ => hb_iff.mp rfl⟩
      unfold find_gap_insert_idx_loop; exact loop_done _ idx _ hbody
    | false =>
      have hnot_gt : ¬ gtDesc gap cur := by
        intro h; exact Bool.false_ne_true (hb_iff.mpr h)
      have hbody : find_gap_insert_idx_loop.body v gap idx = ok (.cont idx1) := by
        unfold find_gap_insert_idx_loop.body
        simp only [hlt_u, ↓reduceIte, hget, bind_ok, hb, Bool.false_eq_true, hidx1]
      have hbefore' : ∀ k (hk : k < v.val.length), k < idx1.val → ¬ gtDesc gap (v.val[k]'hk) := by
        intro k hk hklt
        by_cases hki : k = idx.val
        · subst hki; exact hnot_gt
        · exact hbefore k hk (by simp at hidx1_val; omega)
      obtain ⟨pos, hpos, hrest⟩ :=
        ih idx1 (by simp at hidx1_val; omega) (by simp at hidx1_val; omega) hbefore'
      refine ⟨pos, ?_, hrest⟩
      unfold find_gap_insert_idx_loop at hpos ⊢
      rw [loop_cont _ idx idx1 hbody]; exact hpos

theorem insert_gap_by_length_desc_spec
    (v : alloc.vec.Vec Range) (gap : Range) (max_gaps : Std.Usize) (full : List Range)
    (hcap : max_gaps.val < Usize.max)
    (hfull_pair : full.Pairwise geDesc)
    (hv_eq : v.val = full.take max_gaps.val) :
    ∃ v' full', insert_gap_by_length_desc v gap max_gaps = ok v' ∧
      List.Perm full' (gap :: full) ∧
      full'.Pairwise geDesc ∧
      v'.val = full'.take max_gaps.val := by
  unfold insert_gap_by_length_desc
  set full' := insertDesc full gap
  have hperm' : List.Perm full' (gap :: full) := insertDesc_perm full gap
  have hpair' : full'.Pairwise geDesc := insertDesc_pairwise hfull_pair gap
  by_cases hmg0 : max_gaps = 0#usize
  · simp only [hmg0, ↓reduceIte]
    refine ⟨v, full', rfl, hperm', hpair', ?_⟩
    rw [hv_eq, hmg0]; simp
  · simp only [hmg0, ↓reduceIte]
    have hmg_pos : 0 < max_gaps.val := by
      have : max_gaps.val ≠ 0 := fun h => hmg0 (UScalar.eq_of_val_eq (by simpa using h))
      omega
    have hv_le_mg : v.val.length ≤ max_gaps.val := by
      rw [hv_eq, List.length_take]; exact Nat.min_le_left _ _
    have hinsert_helper :
        ∃ v', (do
          let s := alloc.vec.Vec.deref v
          let idx ← find_gap_insert_idx s gap
          let v1 ← vec_insert_at v idx gap
          let i2 := alloc.vec.Vec.len v1
          if i2 > max_gaps
          then alloc.vec.Vec.resize Range.Insts.CoreCloneClone v1 max_gaps gap
          else ok v1) = ok v' ∧ v'.val = full'.take max_gaps.val := by
      set s := alloc.vec.Vec.deref v
      have hs_val : s.val = v.val := vec_deref_val v
      obtain ⟨pos, hpos, hpos_le, hbefore, hafter⟩ :=
        find_gap_insert_idx_loop_spec s gap s.val.length 0#usize (by simp) (by simp)
          (fun _ _ h => by simp at h)
      have hfind : find_gap_insert_idx s gap = ok pos := hpos
      dsimp only
      rw [hfind, bind_ok]
      obtain ⟨v1, hv1, hv1_val⟩ := vec_insert_at_spec v pos gap (by omega) (by rw [← hs_val]; exact hpos_le)
      rw [hv1, bind_ok]
      have hv1_eq : v1.val = insertDesc v.val gap := by
        rw [hv1_val, List.append_assoc, List.singleton_append]
        exact insertDesc_eq_insert_at v.val gap pos.val (by rw [← hs_val]; exact hpos_le)
          (by simpa [hs_val] using hbefore) (by simpa [hs_val] using hafter)
      by_cases hgt : alloc.vec.Vec.len v1 > max_gaps
      · simp only [hgt, ↓reduceIte]
        have hgt_nat : max_gaps.val < v1.val.length := by
          have := vec_len_val v1; scalar_tac
        obtain ⟨v2, hv2, hv2_val⟩ := vec_resize_truncate_ok v1 max_gaps gap (by omega)
        refine ⟨v2, hv2, ?_⟩
        rw [hv2_val, hv1_eq, hv_eq, insertDesc_take_eq]
      · simp only [hgt, ↓reduceIte]
        have hle_nat : v1.val.length ≤ max_gaps.val := by
          have := vec_len_val v1; scalar_tac
        refine ⟨v1, rfl, ?_⟩
        have htake_self : v1.val = v1.val.take max_gaps.val := (List.take_of_length_le hle_nat).symm
        rw [htake_self, hv1_eq, hv_eq, insertDesc_take_eq]
    by_cases hge : alloc.vec.Vec.len v >= max_gaps
    · simp only [hge, ↓reduceIte]
      have hv_eq_mg : v.val.length = max_gaps.val := by
        have := vec_len_val v; scalar_tac
      have hfull_ge_mg : max_gaps.val ≤ full.length := by
        rw [hv_eq, List.length_take] at hv_eq_mg; omega
      obtain ⟨i1, hi1, hi1_val⟩ := usize_sub_ok max_gaps 1#usize (by simp; omega)
      rw [hi1, bind_ok]
      have hi1_eq : i1.val = max_gaps.val - 1 := by simp at hi1_val; omega
      have hi1_lt : i1.val < v.val.length := by omega
      have hget := vec_index_ok v i1 hi1_lt
      rw [hget, bind_ok]
      obtain ⟨b, hb, hb_iff⟩ := gap_gt_desc_spec gap (v.val[i1.val]'hi1_lt)
      rw [hb, bind_ok]
      cases b with
      | true =>
        simp only [↓reduceIte]
        obtain ⟨v', hv', hv'_val⟩ := hinsert_helper
        exact ⟨v', full', hv', hperm', hpair', hv'_val⟩
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte]
        have hnot_gt : ¬ gtDesc gap (full[max_gaps.val - 1]'(by omega)) := by
          intro h
          have heq_elem : v.val[i1.val]'hi1_lt = full[max_gaps.val - 1]'(by omega) := by
            simp only [hv_eq, List.getElem_take, hi1_eq]
          rw [← heq_elem] at h
          exact Bool.false_ne_true (hb_iff.mpr h)
        refine ⟨v, full', rfl, hperm', hpair', ?_⟩
        rw [hv_eq]
        exact (insertDesc_take_of_not_gt full gap max_gaps.val hfull_pair hmg_pos hfull_ge_mg hnot_gt).symm
    · simp only [hge, ↓reduceIte]
      obtain ⟨v', hv', hv'_val⟩ := hinsert_helper
      exact ⟨v', full', hv', hperm', hpair', hv'_val⟩

theorem insert_by_begin_asc_loop_spec
    (v : alloc.vec.Vec Range) (gap : Range) :
    ∀ (fuel : Nat) (idx : Std.Usize),
      idx.val ≤ v.val.length →
      v.val.length - idx.val = fuel →
      (∀ k (hk : k < v.val.length), k < idx.val → (v.val[k]'hk).begin.val ≤ gap.begin.val) →
      ∃ pos : Std.Usize,
        insert_by_begin_asc_loop v gap idx = ok (gap, pos) ∧
        pos.val ≤ v.val.length ∧
        (∀ k (hk : k < v.val.length), k < pos.val → (v.val[k]'hk).begin.val ≤ gap.begin.val) ∧
        (∀ hpos : pos.val < v.val.length, gap.begin.val < (v.val[pos.val]'hpos).begin.val) := by
  intro fuel
  induction fuel with
  | zero =>
    intro idx hidx hfuel hbefore
    have hnotlt : ¬ (idx < alloc.vec.Vec.len v) := by
      have := vec_len_val v; scalar_tac
    have hbody : insert_by_begin_asc_loop.body v gap idx = ok (.done (gap, idx)) := by
      unfold insert_by_begin_asc_loop.body; simp [hnotlt]
    refine ⟨idx, ?_, hidx, hbefore, fun hpos => by omega⟩
    unfold insert_by_begin_asc_loop; exact loop_done _ idx _ hbody
  | succ fuel ih =>
    intro idx hidx hfuel hbefore
    have hlt : idx.val < v.val.length := by omega
    have hlt_u : idx < alloc.vec.Vec.len v := by
      have := vec_len_val v; scalar_tac
    have hget := vec_index_ok v idx hlt
    set cur := v.val[idx.val]'hlt
    have hmax := vec_length_le_max v
    obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    by_cases hlt_b : gap.begin < cur.begin
    · have hbody : insert_by_begin_asc_loop.body v gap idx = ok (.done (gap, idx)) := by
        unfold insert_by_begin_asc_loop.body
        simp only [hlt_u, ↓reduceIte, hget, bind_ok, hlt_b]
      have hlt_nat : gap.begin.val < cur.begin.val := by scalar_tac
      refine ⟨idx, ?_, hidx, hbefore, fun _ => hlt_nat⟩
      unfold insert_by_begin_asc_loop; exact loop_done _ idx _ hbody
    · have hge_nat : cur.begin.val ≤ gap.begin.val := by scalar_tac
      have hbody : insert_by_begin_asc_loop.body v gap idx = ok (.cont idx1) := by
        unfold insert_by_begin_asc_loop.body
        simp only [hlt_u, ↓reduceIte, hget, bind_ok, hlt_b, hidx1]
      have hbefore' : ∀ k (hk : k < v.val.length), k < idx1.val →
          (v.val[k]'hk).begin.val ≤ gap.begin.val := by
        intro k hk hklt
        by_cases hki : k = idx.val
        · subst hki; exact hge_nat
        · exact hbefore k hk (by simp at hidx1_val; omega)
      obtain ⟨pos, hpos, hrest⟩ :=
        ih idx1 (by simp at hidx1_val; omega) (by simp at hidx1_val; omega) hbefore'
      refine ⟨pos, ?_, hrest⟩
      unfold insert_by_begin_asc_loop at hpos ⊢
      rw [loop_cont _ idx idx1 hbody]; exact hpos

theorem insert_by_begin_asc_spec
    (v : alloc.vec.Vec Range) (gap : Range)
    (hcap : v.val.length < Usize.max)
    (hp : v.val.Pairwise (fun a b => a.begin.val ≤ b.begin.val)) :
    ∃ v', insert_by_begin_asc v gap = ok v' ∧
      List.Perm v'.val (gap :: v.val) ∧
      v'.val.Pairwise (fun a b => a.begin.val ≤ b.begin.val) := by
  unfold insert_by_begin_asc
  obtain ⟨pos, hpos, hpos_le, hbefore, hafter0⟩ :=
    insert_by_begin_asc_loop_spec v gap v.val.length 0#usize (by simp) (by simp)
      (fun _ _ h => by simp at h)
  rw [hpos, bind_ok]
  change ∃ v', vec_insert_at v pos gap = ok v' ∧
    List.Perm v'.val (gap :: v.val) ∧
    v'.val.Pairwise (fun a b => a.begin.val ≤ b.begin.val)
  obtain ⟨v', hv', hv'_val⟩ := vec_insert_at_spec v pos gap hcap hpos_le
  refine ⟨v', hv', ?_, ?_⟩
  · rw [hv'_val]; exact perm_insert_at v.val gap pos.val
  · rw [hv'_val]
    refine pairwise_insert_at hp hbefore ?_
    intro k hk hkge
    have hpos_lt : pos.val < v.val.length := by omega
    have h0 := Nat.le_of_lt (hafter0 hpos_lt)
    rcases Nat.eq_or_lt_of_le hkge with rfl | hlt
    · exact h0
    · exact le_trans h0 (List.pairwise_iff_getElem.mp hp pos.val k hpos_lt hk hlt)

-- ============================================================================
-- 13. Mathematical Lemmas: `SortedCoalesced`, `sumLengths`, `overlapLen`, `excessBytes`
-- ============================================================================

theorem sortedCoalesced_to_sortedDisjoint {rs : List Range} (h : SortedCoalesced rs) :
    SortedDisjoint rs := by
  induction rs with
  | nil => trivial
  | cons r₁ rest ih =>
    cases rest with
    | nil => exact h
    | cons r₂ tail =>
      rcases h with ⟨hv, hlt, hrest⟩
      exact ⟨hv, Nat.le_of_lt hlt, ih hrest⟩

theorem sortedCoalesced_allRangesValid {rs : List Range} (h : SortedCoalesced rs) :
    AllRangesValid rs :=
  sortedDisjoint_allRangesValid (sortedCoalesced_to_sortedDisjoint h)

theorem sortedCoalesced_head_lt_all {r₁ : Range} {rest : List Range}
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
      unfold RangeEnd at hlt h2 ⊢
      unfold RangeValid at hv2
      omega

theorem sortedCoalesced_end_lt_begin_of_lt {rs : List Range} (h : SortedCoalesced rs) :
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

theorem sortedCoalesced_unique_idx {rs : List Range} (h : SortedCoalesced rs)
    {i j : Nat} (hi : i < rs.length) (hj : j < rs.length)
    (heq : rs[i]'hi = rs[j]'hj) : i = j := by
  rcases Nat.lt_trichotomy i j with hlt | rfl | hgt
  · have h1 := sortedCoalesced_end_lt_begin_of_lt h hi hj hlt
    rw [heq] at h1
    unfold RangeEnd at h1; omega
  · rfl
  · have h1 := sortedCoalesced_end_lt_begin_of_lt h hj hi hgt
    rw [heq] at h1
    unfold RangeEnd at h1; omega

theorem sortedCoalesced_sublist :
    ∀ {rs₂ rs₁ : List Range},
      SortedCoalesced rs₂ → List.Sublist rs₁ rs₂ → SortedCoalesced rs₁ := by
  intro rs₂
  induction rs₂ with
  | nil =>
    intro rs₁ _ hsub
    cases hsub; trivial
  | cons a rest ih =>
    intro rs₁ h hsub
    have hrest : SortedCoalesced rest := by
      cases rest with | nil => trivial | cons _ _ => exact h.2.2
    cases hsub with
    | cons _ hsub' => exact ih hrest hsub'
    | cons_cons _ hsub' =>
      rename_i l₁
      cases l₁ with
      | nil => exact sortedCoalesced_allRangesValid h a (by simp)
      | cons x xs =>
        refine ⟨sortedCoalesced_allRangesValid h a (by simp), ?_, ih hrest hsub'⟩
        have hx_mem : x ∈ rest := hsub'.subset (by simp)
        exact sortedCoalesced_head_lt_all h x hx_mem

theorem sortedDisjoint_sublist :
    ∀ {rs₂ rs₁ : List Range},
      SortedDisjoint rs₂ → List.Sublist rs₁ rs₂ → SortedDisjoint rs₁ := by
  intro rs₂
  induction rs₂ with
  | nil =>
    intro rs₁ _ hsub
    cases hsub; trivial
  | cons a rest ih =>
    intro rs₁ h hsub
    have hrest : SortedDisjoint rest := by
      cases rest with | nil => trivial | cons _ _ => exact h.2.2
    cases hsub with
    | cons _ hsub' => exact ih hrest hsub'
    | cons_cons _ hsub' =>
      rename_i l₁
      cases l₁ with
      | nil => exact sortedDisjoint_allRangesValid h a (by simp)
      | cons x xs =>
        refine ⟨sortedDisjoint_allRangesValid h a (by simp), ?_, ih hrest hsub'⟩
        have hx_mem : x ∈ rest := hsub'.subset (by simp)
        exact sortedDisjoint_head_le_all h x hx_mem

theorem sortedCoalesced_of_getElem {rs : List Range}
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
      refine ⟨hval r₁ (by simp), hadj 0 (by simp), ih ?_ ?_⟩
      · intro r hr; exact hval r (by simp [hr])
      · intro i hi; exact hadj (i + 1) (by simp at hi ⊢; omega)

theorem sortedCoalesced_eq_of_same_bytes :
    ∀ {a b : List Range},
      SortedCoalesced a →
      SortedCoalesced b →
      (∀ addr, InRangeList a addr ↔ InRangeList b addr) →
      a = b := by
  intro a
  induction a with
  | nil =>
    intro b _ hb hsame
    cases b with
    | nil => rfl
    | cons b₁ rest =>
      have hv := sortedCoalesced_allRangesValid hb b₁ (by simp)
      have hin : InRangeList (b₁ :: rest) b₁.begin.val :=
        ⟨b₁, by simp, le_refl _, by unfold RangeEnd; unfold RangeValid at hv; omega⟩
      have hnil := (hsame b₁.begin.val).mpr hin
      rcases hnil with ⟨_, hmem, _⟩; cases hmem
  | cons a₁ arest ih =>
    intro b ha hb hsame
    cases b with
    | nil =>
      have hv := sortedCoalesced_allRangesValid ha a₁ (by simp)
      have hin : InRangeList (a₁ :: arest) a₁.begin.val :=
        ⟨a₁, by simp, le_refl _, by unfold RangeEnd; unfold RangeValid at hv; omega⟩
      have hnil := (hsame a₁.begin.val).mp hin
      rcases hnil with ⟨_, hmem, _⟩; cases hmem
    | cons b₁ brest =>
      have hva := sortedCoalesced_allRangesValid ha a₁ (by simp)
      have hvb := sortedCoalesced_allRangesValid hb b₁ (by simp)
      have ha_min : ∀ r ∈ a₁ :: arest, a₁.begin.val ≤ r.begin.val := by
        intro r hr
        simp only [List.mem_cons] at hr
        rcases hr with rfl | hmem
        · exact le_refl _
        · have := sortedCoalesced_head_lt_all ha r hmem
          unfold RangeEnd at this; omega
      have hb_min : ∀ r ∈ b₁ :: brest, b₁.begin.val ≤ r.begin.val := by
        intro r hr
        simp only [List.mem_cons] at hr
        rcases hr with rfl | hmem
        · exact le_refl _
        · have := sortedCoalesced_head_lt_all hb r hmem
          unfold RangeEnd at this; omega
      have hab_b : b₁.begin.val ≤ a₁.begin.val := by
        have hin : InRangeList (a₁ :: arest) a₁.begin.val :=
          ⟨a₁, by simp, le_refl _, by unfold RangeEnd; unfold RangeValid at hva; omega⟩
        obtain ⟨r, hr, h1, _⟩ := (hsame a₁.begin.val).mp hin
        exact le_trans (hb_min r hr) h1
      have hba_b : a₁.begin.val ≤ b₁.begin.val := by
        have hin : InRangeList (b₁ :: brest) b₁.begin.val :=
          ⟨b₁, by simp, le_refl _, by unfold RangeEnd; unfold RangeValid at hvb; omega⟩
        obtain ⟨r, hr, h1, _⟩ := (hsame b₁.begin.val).mpr hin
        exact le_trans (ha_min r hr) h1
      have hbeg : a₁.begin.val = b₁.begin.val := by omega
      have ha_end_not : ¬ InRangeList (a₁ :: arest) (RangeEnd a₁) := by
        rintro ⟨r, hr, h1, h2⟩
        simp only [List.mem_cons] at hr
        rcases hr with rfl | hmem
        · omega
        · have := sortedCoalesced_head_lt_all ha r hmem; omega
      have hb_end_not : ¬ InRangeList (b₁ :: brest) (RangeEnd b₁) := by
        rintro ⟨r, hr, h1, h2⟩
        simp only [List.mem_cons] at hr
        rcases hr with rfl | hmem
        · omega
        · have := sortedCoalesced_head_lt_all hb r hmem; omega
      have hend : RangeEnd a₁ = RangeEnd b₁ := by
        by_contra hne
        rcases Nat.lt_or_gt_of_ne hne with hlt | hgt
        · have hin : InRangeList (b₁ :: brest) (RangeEnd a₁) :=
            ⟨b₁, by simp, by unfold RangeEnd; omega, hlt⟩
          exact ha_end_not ((hsame (RangeEnd a₁)).mpr hin)
        · have hin : InRangeList (a₁ :: arest) (RangeEnd b₁) :=
            ⟨a₁, by simp, by unfold RangeEnd; omega, hgt⟩
          exact hb_end_not ((hsame (RangeEnd b₁)).mp hin)
      have hhead : a₁ = b₁ := by
        rcases a₁ with ⟨ab, al⟩
        rcases b₁ with ⟨bb, bl⟩
        unfold RangeEnd at hend; dsimp at hbeg hend
        have h1 : ab = bb := UScalar.eq_of_val_eq hbeg
        have h2 : al = bl := UScalar.eq_of_val_eq (by omega)
        simp [h1, h2]
      subst hhead
      have ha_tail : SortedCoalesced arest := by
        cases arest with | nil => trivial | cons _ _ => exact ha.2.2
      have hb_tail : SortedCoalesced brest := by
        cases brest with | nil => trivial | cons _ _ => exact hb.2.2
      congr 1
      apply ih ha_tail hb_tail
      intro addr
      constructor
      · intro ⟨r, hr, haddr⟩
        have hgt := sortedCoalesced_head_lt_all ha r hr
        have hin := (hsame addr).mp ⟨r, List.mem_cons_of_mem _ hr, haddr⟩
        rcases hin with ⟨r', hr', haddr'⟩
        simp only [List.mem_cons] at hr'
        rcases hr' with rfl | hmem'
        · unfold InRange at haddr haddr'; omega
        · exact ⟨r', hmem', haddr'⟩
      · intro ⟨r, hr, haddr⟩
        have hgt := sortedCoalesced_head_lt_all hb r hr
        have hin := (hsame addr).mpr ⟨r, List.mem_cons_of_mem _ hr, haddr⟩
        rcases hin with ⟨r', hr', haddr'⟩
        simp only [List.mem_cons] at hr'
        rcases hr' with rfl | hmem'
        · unfold InRange at haddr haddr'; omega
        · exact ⟨r', hmem', haddr'⟩

theorem sumLengths_append (a b : List Range) :
    sumLengths (a ++ b) = sumLengths a + sumLengths b := by
  induction a with
  | nil => simp [sumLengths]
  | cons x xs ih => simp [sumLengths, ih]; omega

theorem sumLengths_perm {a b : List Range} (h : List.Perm a b) :
    sumLengths a = sumLengths b := by
  induction h with
  | nil => rfl
  | cons _ _ ih => simp [sumLengths, ih]
  | swap _ _ _ => simp [sumLengths]; omega
  | trans _ _ ih1 ih2 => exact Eq.trans ih1 ih2

theorem interLen_comm (a b : Range) : interLen a b = interLen b a := by
  unfold interLen; omega

theorem interLen_zero_of_not_overlap {a b : Range}
    (ha : RangeValid a) (hb : RangeValid b) (h : ¬ RangesOverlap a b) :
    interLen a b = 0 := by
  unfold RangesOverlap RangeEnd at h
  unfold RangeValid RangeEnd at ha hb
  unfold interLen RangeEnd
  omega

theorem overlapLen_append (r : Range) (a b : List Range) :
    overlapLen r (a ++ b) = overlapLen r a + overlapLen r b := by
  induction a with
  | nil => simp [overlapLen]
  | cons x xs ih => simp [overlapLen, ih]; omega

theorem overlapLen_le_suffix (a : Range) :
    ∀ (bs : List Range) (L : Nat),
      SortedDisjoint bs →
      (∀ b ∈ bs, L ≤ b.begin.val) →
      overlapLen a bs ≤ RangeEnd a - max a.begin.val L := by
  intro bs
  induction bs with
  | nil => intro L _ _; simp [overlapLen]
  | cons b₁ rest ih =>
    intro L hsd hL
    have hrest_sd : SortedDisjoint rest := by
      cases rest with | nil => trivial | cons _ _ => exact hsd.2.2
    have hrest_L : ∀ b ∈ rest, RangeEnd b₁ ≤ b.begin.val := sortedDisjoint_head_le_all hsd
    have hih := ih (RangeEnd b₁) hrest_sd hrest_L
    have hb₁_L : L ≤ b₁.begin.val := hL b₁ (by simp)
    have hvb₁ := sortedDisjoint_allRangesValid hsd b₁ (by simp)
    simp only [overlapLen]
    unfold interLen RangeEnd at hih ⊢
    unfold RangeValid RangeEnd at hvb₁
    omega

theorem overlapLen_le_length (a : Range) (bs : List Range) (hsd : SortedDisjoint bs) :
    overlapLen a bs ≤ a.length.val := by
  have h := overlapLen_le_suffix a bs 0 hsd (fun _ _ => Nat.zero_le _)
  unfold RangeEnd at h
  omega

theorem overlapLen_ge_of_covered (bs : List Range) (hsd : SortedDisjoint bs) :
    ∀ (a : Range) (L : Nat),
      a.begin.val ≤ L →
      L ≤ RangeEnd a →
      (∀ addr, L ≤ addr → addr < RangeEnd a → InRangeList bs addr) →
      RangeEnd a - L ≤ overlapLen a bs := by
  induction bs with
  | nil =>
    intro a L hLa hLe hcov
    by_cases heq : L = RangeEnd a
    · simp [overlapLen, heq]
    · exfalso
      obtain ⟨_, hmem, _⟩ := hcov L (le_refl _) (by omega)
      cases hmem
  | cons b₁ rest ih =>
    intro a L hLa hLe hcov
    have hrest_sd : SortedDisjoint rest := by
      cases rest with | nil => trivial | cons _ _ => exact hsd.2.2
    have hvb₁ := sortedDisjoint_allRangesValid hsd b₁ (by simp)
    by_cases hdone : L = RangeEnd a
    · simp [hdone]
    · by_cases hskip : RangeEnd b₁ ≤ L
      · have hcov' : ∀ addr, L ≤ addr → addr < RangeEnd a → InRangeList rest addr := by
          intro addr h1 h2
          obtain ⟨r, hr, haddr⟩ := hcov addr h1 h2
          simp only [List.mem_cons] at hr
          rcases hr with rfl | hmem
          · unfold InRange at haddr; omega
          · exact ⟨r, hmem, haddr⟩
        have hih := ih hrest_sd a L hLa hLe hcov'
        simp only [overlapLen]; omega
      · have hb₁_le : b₁.begin.val ≤ L := by
          obtain ⟨r, hr, haddr⟩ := hcov L (le_refl _) (by omega)
          simp only [List.mem_cons] at hr
          rcases hr with rfl | hmem
          · exact haddr.1
          · have hlt := sortedDisjoint_head_le_all hsd r hmem
            unfold InRange at haddr; omega
        by_cases hcover_all : RangeEnd a ≤ RangeEnd b₁
        · simp only [overlapLen]
          unfold interLen
          omega
        · have hcov' : ∀ addr, RangeEnd b₁ ≤ addr → addr < RangeEnd a → InRangeList rest addr := by
            intro addr h1 h2
            obtain ⟨r, hr, haddr⟩ := hcov addr (by omega) h2
            simp only [List.mem_cons] at hr
            rcases hr with rfl | hmem
            · unfold InRange at haddr; omega
            · exact ⟨r, hmem, haddr⟩
          have hih := ih hrest_sd a (RangeEnd b₁) (by omega) (by omega) hcov'
          simp only [overlapLen]
          unfold interLen
          omega

theorem overlapLen_eq_length_of_covered {a : Range} {bs : List Range}
    (hsd : SortedDisjoint bs) (hcov : ∀ addr, InRange a addr → InRangeList bs addr) :
    overlapLen a bs = a.length.val := by
  have hle := overlapLen_le_length a bs hsd
  have hge := overlapLen_ge_of_covered bs hsd a a.begin.val (le_refl _)
    (by unfold RangeEnd; omega) (fun addr h1 h2 => hcov addr ⟨h1, h2⟩)
  unfold RangeEnd at hge
  omega

def sumOverlap : List Range → List Range → Nat
  | [], _ => 0
  | a :: rest, bs => overlapLen a bs + sumOverlap rest bs

theorem sumOverlap_comm (xs bs : List Range) :
    sumOverlap xs bs = sumOverlap bs xs := by
  induction xs with
  | nil =>
    induction bs with
    | nil => rfl
    | cons b rest ihb => simp [sumOverlap, overlapLen, ← ihb]
  | cons a rest iha =>
    have hstep : ∀ (bs : List Range),
        sumOverlap bs (a :: rest) = overlapLen a bs + sumOverlap bs rest := by
      intro bs
      induction bs with
      | nil => simp [sumOverlap, overlapLen]
      | cons b bs' ihb =>
        simp only [sumOverlap, overlapLen, ihb, interLen_comm a b]
        omega
    rw [hstep, sumOverlap, iha]

theorem sumOverlap_le_sumLengths (xs bs : List Range) (hsd : SortedDisjoint bs) :
    sumOverlap xs bs ≤ sumLengths xs := by
  induction xs with
  | nil => simp [sumOverlap, sumLengths]
  | cons a rest ih =>
    simp only [sumOverlap, sumLengths]
    have h1 := overlapLen_le_length a bs hsd
    omega

theorem sumLengths_le_of_covered {xs bs : List Range}
    (ha : SortedDisjoint xs) (hb : SortedDisjoint bs)
    (hcov : ∀ addr, InRangeList xs addr → InRangeList bs addr) :
    sumLengths xs ≤ sumLengths bs := by
  have heq : sumOverlap xs bs = sumLengths xs := by
    clear ha
    induction xs with
    | nil => simp [sumOverlap, sumLengths]
    | cons a rest ih =>
      simp only [sumOverlap, sumLengths]
      have h1 : overlapLen a bs = a.length.val :=
        overlapLen_eq_length_of_covered hb (fun addr hin => hcov addr ⟨a, by simp, hin⟩)
      have h2 := ih (fun addr ⟨r, hr, hin⟩ => hcov addr ⟨r, List.mem_cons_of_mem _ hr, hin⟩)
      omega
  calc sumLengths xs
      = sumOverlap xs bs := heq.symm
    _ = sumOverlap bs xs := sumOverlap_comm xs bs
    _ ≤ sumLengths bs := sumOverlap_le_sumLengths bs xs ha

theorem excessBytes_append (a b goal : List Range) :
    excessBytes (a ++ b) goal = excessBytes a goal + excessBytes b goal := by
  induction a with
  | nil => simp [excessBytes]
  | cons x xs ih => simp [excessBytes, ih]; omega

theorem overlapLen_shorten_unused {old_r new_r : Range} {goal : List Range}
    (hsub_b : old_r.begin.val ≤ new_r.begin.val)
    (hsub_e : RangeEnd new_r ≤ RangeEnd old_r)
    (hunused : ∀ addr, InRange old_r addr → ¬ InRange new_r addr → ¬ InRangeList goal addr) :
    overlapLen new_r goal = overlapLen old_r goal := by
  induction goal with
  | nil => rfl
  | cons g rest ih =>
    simp only [overlapLen]
    have h1 : interLen new_r g = interLen old_r g := by
      unfold interLen
      by_cases hov : max old_r.begin.val g.begin.val < min (RangeEnd old_r) (RangeEnd g)
      · have hlo : new_r.begin.val ≤ max old_r.begin.val g.begin.val := by
          by_contra hlt
          have hin_old : InRange old_r (max old_r.begin.val g.begin.val) :=
            ⟨Nat.le_max_left _ _, lt_of_lt_of_le hov (Nat.min_le_left _ _)⟩
          have hnot_new : ¬ InRange new_r (max old_r.begin.val g.begin.val) := by
            intro h; have := h.1; omega
          have hin_g : InRange g (max old_r.begin.val g.begin.val) :=
            ⟨Nat.le_max_right _ _, lt_of_lt_of_le hov (Nat.min_le_right _ _)⟩
          exact hunused _ hin_old hnot_new ⟨g, by simp, hin_g⟩
        have hhi : min (RangeEnd old_r) (RangeEnd g) ≤ RangeEnd new_r := by
          by_contra hlt
          let a := min (RangeEnd old_r) (RangeEnd g) - 1
          have hin_old : InRange old_r a := by
            unfold InRange; dsimp [a]; omega
          have hnot_new : ¬ InRange new_r a := by
            intro h; have := h.2; dsimp [a] at this; omega
          have hin_g : InRange g a := by
            unfold InRange; dsimp [a]; omega
          exact hunused a hin_old hnot_new ⟨g, by simp, hin_g⟩
        omega
      · omega
    have h2 := ih (fun addr h1 h2 ⟨r, hr, haddr⟩ =>
      hunused addr h1 h2 ⟨r, List.mem_cons_of_mem _ hr, haddr⟩)
    omega

theorem overlapLen_split_disjoint {r left gap right : Range} {goal : List Range}
    (hgoal : AllRangesValid goal)
    (hgap : RangeValid gap)
    (hlb : left.begin.val = r.begin.val)
    (hle : RangeEnd left = gap.begin.val)
    (hrb : right.begin.val = RangeEnd gap)
    (hre : RangeEnd right = RangeEnd r)
    (hlv : RangeValid left)
    (hrv : RangeValid right)
    (hdisj : ∀ g ∈ goal, ¬ RangesOverlap gap g) :
    overlapLen r goal = overlapLen left goal + overlapLen right goal := by
  induction goal with
  | nil => simp [overlapLen]
  | cons g rest ih =>
    simp only [overlapLen]
    have hvg := hgoal g (by simp)
    have hng := hdisj g (by simp)
    have h1 : interLen r g = interLen left g + interLen right g := by
      unfold RangesOverlap RangeEnd at hng
      unfold RangeValid RangeEnd at hvg hgap hlv hrv
      unfold interLen
      unfold RangeEnd at hle hrb hre ⊢
      omega
    have h2 := ih (fun x hx => hgoal x (by simp [hx])) (fun x hx => hdisj x (by simp [hx]))
    omega

theorem overlapLen_merge_covered {first second merged : Range} {goal : List Range}
    (hsd : SortedDisjoint goal)
    (hfv : RangeValid first) (hsv : RangeValid second)
    (hlt : RangeEnd first < second.begin.val)
    (hmb : merged.begin.val = first.begin.val)
    (hme : RangeEnd merged = RangeEnd second)
    (hcov : ∃ g ∈ goal, g.begin.val ≤ RangeEnd first ∧ second.begin.val ≤ RangeEnd g) :
    overlapLen merged goal =
      overlapLen first goal + (second.begin.val - RangeEnd first) + overlapLen second goal := by
  induction goal with
  | nil => rcases hcov with ⟨_, h, _⟩; cases h
  | cons g rest ih =>
    have hvg := sortedDisjoint_allRangesValid hsd g (by simp)
    have hrest_sd : SortedDisjoint rest := by
      cases rest with | nil => trivial | cons _ _ => exact hsd.2.2
    simp only [overlapLen]
    rcases hcov with ⟨g₀, hg₀, hcov1, hcov2⟩
    simp only [List.mem_cons] at hg₀
    rcases hg₀ with heq | hg₀_rest
    · subst heq
      have h1 : interLen merged g₀ =
          interLen first g₀ + (second.begin.val - RangeEnd first) + interLen second g₀ := by
        unfold RangeValid RangeEnd at hvg hfv hsv
        unfold interLen
        unfold RangeEnd at hlt hme hcov1 hcov2 ⊢
        omega
      have h2 : overlapLen merged rest = overlapLen first rest + overlapLen second rest := by
        have hall : ∀ x ∈ rest, RangeEnd g₀ ≤ x.begin.val := sortedDisjoint_head_le_all hsd
        clear hsd hrest_sd h1 ih
        induction rest with
        | nil => simp [overlapLen]
        | cons x xs ihx =>
          simp only [overlapLen]
          have hx := hall x (by simp)
          have hx1 : interLen merged x = interLen first x + interLen second x := by
            unfold RangeValid RangeEnd at hvg hfv hsv
            unfold interLen
            unfold RangeEnd at hlt hme hcov1 hcov2 hx ⊢
            omega
          have hx2 := ihx (fun y hy => hall y (by simp [hy]))
          omega
      omega
    · have hgle := sortedDisjoint_head_le_all hsd g₀ hg₀_rest
      have h1 : interLen merged g = interLen first g + interLen second g := by
        unfold RangeValid RangeEnd at hvg hfv hsv
        unfold interLen
        unfold RangeEnd at hlt hme hcov1 hcov2 hgle ⊢
        omega
      have h2 := ih hrest_sd ⟨g₀, hg₀_rest, hcov1, hcov2⟩
      omega

theorem perm_sublist_exists {α : Type _} {s₁ l₁ l₂ : List α}
    (hsub : List.Sublist s₁ l₁) (hp : List.Perm l₁ l₂) :
    ∃ s₂, List.Perm s₁ s₂ ∧ List.Sublist s₂ l₂ := by
  induction hp generalizing s₁ with
  | nil =>
    cases hsub
    exact ⟨[], List.Perm.nil, List.Sublist.slnil⟩
  | cons x hp' ih =>
    cases hsub with
    | cons _ hsub' =>
      obtain ⟨s₂, hps, hsub2⟩ := ih hsub'
      exact ⟨s₂, hps, List.Sublist.cons x hsub2⟩
    | cons_cons _ hsub' =>
      obtain ⟨s₂, hps, hsub2⟩ := ih hsub'
      exact ⟨x :: s₂, List.Perm.cons x hps, List.Sublist.cons_cons x hsub2⟩
  | swap x y l =>
    cases hsub with
    | cons _ h1 =>
      cases h1 with
      | cons _ h2 => exact ⟨_, List.Perm.refl _, List.Sublist.cons x (List.Sublist.cons y h2)⟩
      | cons_cons _ h2 => exact ⟨_, List.Perm.refl _, List.Sublist.cons_cons x (List.Sublist.cons y h2)⟩
    | cons_cons _ h1 =>
      cases h1 with
      | cons _ h2 => exact ⟨_, List.Perm.refl _, List.Sublist.cons x (List.Sublist.cons_cons y h2)⟩
      | cons_cons _ h2 =>
        exact ⟨x :: y :: _, List.Perm.swap _ _ _, List.Sublist.cons_cons x (List.Sublist.cons_cons y h2)⟩
  | trans _ _ ih1 ih2 =>
    obtain ⟨s₂, hp1, hsub2⟩ := ih1 hsub
    obtain ⟨s₃, hp2, hsub3⟩ := ih2 hsub2
    exact ⟨s₃, hp1.trans hp2, hsub3⟩

theorem sumLengths_sublist_le_take_desc :
    ∀ {xs sub : List Range} {t : Nat},
      xs.Pairwise geDesc →
      List.Sublist sub xs →
      sub.length ≤ t →
      sumLengths sub ≤ sumLengths (xs.take t) := by
  intro xs
  induction xs with
  | nil =>
    intro sub t _ hsub _
    cases hsub; simp [sumLengths]
  | cons x rest ih =>
    intro sub t hp hsub hlen
    cases t with
    | zero =>
      have hnil : sub = [] := List.eq_nil_of_length_eq_zero (by omega)
      subst hnil; simp [sumLengths]
    | succ t' =>
      simp only [List.take_succ_cons, sumLengths]
      have hp_rest : rest.Pairwise geDesc := (List.pairwise_cons.mp hp).2
      have hhead : ∀ y ∈ rest, y.length.val ≤ x.length.val := by
        intro y hy
        have hge := (List.pairwise_cons.mp hp).1 y hy
        unfold geDesc at hge; omega
      cases hsub with
      | cons_cons _ hsub' =>
        rename_i sub'
        simp only [List.length_cons] at hlen
        simp only [sumLengths]
        have hih := ih (t := t') hp_rest hsub' (by omega)
        omega
      | cons _ hsub' =>
        cases sub with
        | nil => simp [sumLengths]
        | cons y sub' =>
          simp only [List.length_cons] at hlen
          simp only [sumLengths]
          have hy_mem : y ∈ rest := hsub'.subset (by simp)
          have hy_le : y.length.val ≤ x.length.val := hhead y hy_mem
          have hsub'' : List.Sublist sub' rest := List.Sublist.trans (List.sublist_cons_self y sub') hsub'
          have hih := ih (t := t') hp_rest hsub'' (by omega)
          omega


end SysmemProtectedRanges.Proof.Base

namespace SysmemProtectedRanges.Proof

export Base (
  align_requested_range_spec
  subtract_ranges_spec
  find_range_to_delete_spec
  find_range_to_shorten_spec
  find_best_split_spec
  find_best_merge_spec
  can_zero_sub_range_spec
  compute_unprotected_ranges_spec
)

end SysmemProtectedRanges.Proof
