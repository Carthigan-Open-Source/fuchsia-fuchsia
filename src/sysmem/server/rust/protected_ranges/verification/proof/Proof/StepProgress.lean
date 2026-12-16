-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Extracted
import Assumptions
import Spec
import Proof.BaseLemmas

set_option maxRecDepth 8192
set_option maxHeartbeats 800000

namespace SysmemProtectedRanges.Proof

open Aeneas Aeneas.Std Result
open sysmem_protected_ranges_core
open SysmemProtectedRanges.Assumptions
open SysmemProtectedRanges.Spec
open SysmemProtectedRanges.Proof.Base

-- ============================================================================
-- 15. Theorems 10 & 11: `plan_next_step_progress` and
--     `step_terminates_at_optimal_goal`
-- ============================================================================

private theorem overlapLen_zero_of_no_overlap (r : Range) (hr : RangeValid r) :
    ∀ (goal : List Range), AllRangesValid goal →
      (∀ g ∈ goal, ¬ RangesOverlap r g) →
      overlapLen r goal = 0 := by
  intro goal
  induction goal with
  | nil => intro _ _; rfl
  | cons g rest ih =>
    intro hval hno
    simp only [overlapLen]
    have h1 := interLen_zero_of_not_overlap hr (hval g (by simp)) (hno g (by simp))
    have h2 := ih (fun x hx => hval x (by simp [hx])) (fun x hx => hno x (by simp [hx]))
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

private theorem range_ne_implies_length_lt {old_r new_r : Range}
    (hb : old_r.begin.val ≤ new_r.begin.val)
    (he : RangeEnd new_r ≤ RangeEnd old_r)
    (hne : new_r ≠ old_r) :
    new_r.length.val < old_r.length.val := by
  unfold RangeEnd at he
  by_contra hge
  apply hne
  rcases old_r with ⟨ob, ol⟩
  rcases new_r with ⟨nb, nl⟩
  dsimp at hb he hge
  have h1 : nb = ob := UScalar.eq_of_val_eq (by omega)
  have h2 : nl = ol := UScalar.eq_of_val_eq (by omega)
  simp [h1, h2]

private theorem delete_step_preserves
    {req rs goal : List Range} {K idx : Nat}
    (hcompat : GoalCompatible req rs goal K)
    (hidx : idx < rs.length)
    (hno : ∀ g ∈ goal, ¬ RangesOverlap (rs[idx]'hidx) g) :
    let rs' := rs.take idx ++ rs.drop (idx + 1)
    GoalCompatible req rs' goal K ∧ excessBytes rs' goal < excessBytes rs goal := by
  rcases hcompat with ⟨hreq_sc, hrs_sc, hgoal_sc, hK, hrlen, hglen, hcov_r, hcov_g, hg_ends, hg_tight⟩
  set r := rs[idx]'hidx
  set rs' := rs.take idx ++ rs.drop (idx + 1)
  have hsplit : rs = rs.take idx ++ [r] ++ rs.drop (idx + 1) := list_split_at_idx rs hidx
  have hsub : List.Sublist rs' rs := by
    rw [hsplit]
    have h1 : List.Sublist (rs.take idx) (rs.take idx) := List.Sublist.refl _
    have h2 : List.Sublist (rs.drop (idx + 1)) ([r] ++ rs.drop (idx + 1)) := by
      simp only [List.singleton_append]
      exact List.Sublist.cons r (List.Sublist.refl _)
    have h12 := h1.append h2
    simp only [List.append_assoc] at h12 ⊢
    exact h12
  have hrs'_sc : SortedCoalesced rs' := sortedCoalesced_sublist hrs_sc hsub
  have hrs'_len : rs'.length ≤ K := by
    have : rs'.length = rs.length - 1 := by simp [rs']; omega
    omega
  have hrs'_cov : ∀ addr, InRangeList req addr → InRangeList rs' addr := by
    intro addr haddr_req
    obtain ⟨g, hg, haddr_g⟩ := hcov_g addr haddr_req
    obtain ⟨x, hx, haddr_x⟩ := hcov_r addr haddr_req
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hx
    have hne : k ≠ idx := by
      intro heq; subst heq
      exact hno g hg (inRange_overlap haddr_x haddr_g)
    refine ⟨rs[k]'hk, ?_, haddr_x⟩
    rw [show rs' = rs.take idx ++ rs.drop (idx + 1) from rfl, List.mem_append]
    rcases Nat.lt_or_gt_of_ne hne with hlt | hgt
    · left
      rw [List.mem_iff_getElem]
      exact ⟨k, by simp; omega, by simp⟩
    · right
      rw [List.mem_iff_getElem]
      exact ⟨k - (idx + 1), by simp; omega, by rw [List.getElem_drop]; congr 1; omega⟩
  have hvr : RangeValid r := sortedCoalesced_allRangesValid hrs_sc r (List.getElem_mem hidx)
  have hov0 : overlapLen r goal = 0 :=
    overlapLen_zero_of_no_overlap r hvr goal (sortedCoalesced_allRangesValid hgoal_sc) hno
  have hex : excessBytes rs' goal < excessBytes rs goal := by
    have h1 : excessBytes rs goal =
        excessBytes (rs.take idx) goal + (r.length.val - overlapLen r goal) +
          excessBytes (rs.drop (idx + 1)) goal := by
      conv_lhs => rw [hsplit]
      rw [excessBytes_append, excessBytes_append]
      simp [excessBytes]
    have h2 : excessBytes rs' goal =
        excessBytes (rs.take idx) goal + excessBytes (rs.drop (idx + 1)) goal := by
      dsimp [rs']; rw [excessBytes_append]
    unfold RangeValid at hvr
    omega
  exact ⟨⟨hreq_sc, hrs'_sc, hgoal_sc, hK, hrs'_len, hglen, hrs'_cov, hcov_g, hg_ends, hg_tight⟩, hex⟩

private theorem shorten_step_preserves
    {req rs goal : List Range} {K idx : Nat} {new_r : Range}
    (hcompat : GoalCompatible req rs goal K)
    (hidx : idx < rs.length)
    (hv_new : RangeValid new_r)
    (hb : (rs[idx]'hidx).begin.val ≤ new_r.begin.val)
    (he : RangeEnd new_r ≤ RangeEnd (rs[idx]'hidx))
    (hne : new_r ≠ rs[idx]'hidx)
    (hunused : ∀ addr, InRange (rs[idx]'hidx) addr → ¬ InRange new_r addr → ¬ InRangeList goal addr) :
    let rs' := rs.set idx new_r
    GoalCompatible req rs' goal K ∧ excessBytes rs' goal < excessBytes rs goal := by
  rcases hcompat with ⟨hreq_sc, hrs_sc, hgoal_sc, hK, hrlen, hglen, hcov_r, hcov_g, hg_ends, hg_tight⟩
  set old_r := rs[idx]'hidx
  set rs' := rs.set idx new_r
  have hrs'_len_eq : rs'.length = rs.length := List.length_set
  have hrs'_sc : SortedCoalesced rs' := by
    apply sortedCoalesced_of_getElem
    · intro x hx
      obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hx
      by_cases hki : k = idx
      · subst hki; simp [rs', List.getElem_set_self, hv_new]
      · simp only [rs', List.getElem_set_ne (Ne.symm hki)]
        exact sortedCoalesced_allRangesValid hrs_sc _ (List.getElem_mem (by omega))
    · intro i hi
      have hi' : i + 1 < rs.length := by omega
      have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega : i < rs.length) hi' (by omega)
      by_cases hi_eq : i = idx
      · subst hi_eq
        simp only [rs', List.getElem_set_self, List.getElem_set_ne (by omega : i ≠ i + 1)]
        change RangeEnd old_r < (rs[i + 1]'hi').begin.val at hsep
        omega
      · by_cases hi1_eq : i + 1 = idx
        · simp only [rs', List.getElem_set_ne (Ne.symm hi_eq)]
          have : (rs.set idx new_r)[i + 1]'hi = new_r := by
            simp [hi1_eq, List.getElem_set_self]
          rw [this]
          have hsep' : RangeEnd (rs[i]'(by omega)) < old_r.begin.val := by
            simpa [old_r, hi1_eq] using hsep
          omega
        · simp only [rs', List.getElem_set_ne (Ne.symm hi_eq), List.getElem_set_ne (Ne.symm hi1_eq)]
          exact hsep
  have hrs'_cov : ∀ addr, InRangeList req addr → InRangeList rs' addr := by
    intro addr haddr_req
    have haddr_g : InRangeList goal addr := hcov_g addr haddr_req
    obtain ⟨x, hx, haddr_x⟩ := hcov_r addr haddr_req
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hx
    by_cases hki : k = idx
    · subst hki
      have haddr_new : InRange new_r addr := by
        by_contra hnot
        exact hunused addr haddr_x hnot haddr_g
      refine ⟨new_r, ?_, haddr_new⟩
      rw [List.mem_iff_getElem]
      exact ⟨k, by omega, by simp [rs', List.getElem_set_self]⟩
    · refine ⟨rs[k]'hk, ?_, haddr_x⟩
      rw [List.mem_iff_getElem]
      exact ⟨k, by omega, by simp [rs', List.getElem_set_ne (Ne.symm hki)]⟩
  have hex : excessBytes rs' goal < excessBytes rs goal := by
    have hsplit_old : rs = rs.take idx ++ [old_r] ++ rs.drop (idx + 1) := list_split_at_idx rs hidx
    have hsplit_new : rs' = rs.take idx ++ [new_r] ++ rs.drop (idx + 1) :=
      list_set_as_append rs hidx new_r
    have hov_eq : overlapLen new_r goal = overlapLen old_r goal :=
      overlapLen_shorten_unused hb he hunused
    have hov_le : overlapLen new_r goal ≤ new_r.length.val :=
      overlapLen_le_length new_r goal (sortedCoalesced_to_sortedDisjoint hgoal_sc)
    have hlen_lt : new_r.length.val < old_r.length.val := range_ne_implies_length_lt hb he hne
    have h1 : excessBytes rs goal =
        excessBytes (rs.take idx) goal + (old_r.length.val - overlapLen old_r goal) +
          excessBytes (rs.drop (idx + 1)) goal := by
      conv_lhs => rw [hsplit_old]
      rw [excessBytes_append, excessBytes_append]; simp [excessBytes]
    have h2 : excessBytes rs' goal =
        excessBytes (rs.take idx) goal + (new_r.length.val - overlapLen new_r goal) +
          excessBytes (rs.drop (idx + 1)) goal := by
      conv_lhs => rw [hsplit_new]
      rw [excessBytes_append, excessBytes_append]; simp [excessBytes]
    omega
  exact ⟨⟨hreq_sc, hrs'_sc, hgoal_sc, hK, by omega, hglen, hrs'_cov, hcov_g, hg_ends, hg_tight⟩, hex⟩

private theorem apply_split_vec_spec
    {req : List Range} {ranges : alloc.vec.Vec Range} {goal : Slice Range}
    {range_to_split gap : Range}
    (hrs_sc : SortedCoalesced ranges.val)
    (hgoal_sc : SortedCoalesced goal.val)
    (hcap : ranges.val.length + 1 ≤ Usize.max)
    (hmem : range_to_split ∈ ranges.val)
    (hgap : ValidSplitGap range_to_split goal gap)
    (hcov_r : ∀ addr, InRangeList req addr → InRangeList ranges.val addr)
    (hcov_g : ∀ addr, InRangeList req addr → InRangeList goal.val addr) :
    ∃ out, apply_split_vec ranges range_to_split gap = ok out ∧
      SortedCoalesced out.val ∧
      out.val.length = ranges.val.length + 1 ∧
      (∀ addr, InRangeList req addr → InRangeList out.val addr) ∧
      excessBytes out.val goal.val < excessBytes ranges.val goal.val := by
  unfold apply_split_vec
  dsimp only
  have hderef : (alloc.vec.Vec.deref ranges).val = ranges.val := vec_deref_val ranges
  obtain ⟨o, ho, ho_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref ranges) range_to_split
  rw [ho, bind_ok]
  cases o with
  | none =>
    rw [hderef] at ho_spec
    exact False.elim (ho_spec hmem)
  | some idx =>
    rcases ho_spec with ⟨hidx_lt', hidx_eq'⟩
    have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
    have hidx_eq : ranges.val[idx.val]'hidx_lt = range_to_split := by
      simpa [hderef] using hidx_eq'
    rcases hgap with ⟨hv_gap, hgap_b_gt, hgap_e_lt, hgap_disj⟩
    have hv_rts : RangeValid range_to_split := sortedCoalesced_allRangesValid hrs_sc range_to_split hmem
    obtain ⟨orig_end, horig_end, horig_end_val⟩ :=
      u64_add_ok range_to_split.begin range_to_split.length hv_rts.2
    obtain ⟨gap_end, hgap_end, hgap_end_val⟩ := u64_add_ok gap.begin gap.length hv_gap.2
    obtain ⟨left_len, hleft_len, hleft_len_val⟩ :=
      u64_sub_ok gap.begin range_to_split.begin (by omega)
    obtain ⟨right_len, hright_len, hright_len_val⟩ :=
      u64_sub_ok orig_end gap_end (by unfold RangeEnd at hgap_e_lt; omega)
    have hmut := vec_index_mut_ok ranges idx hidx_lt
    let left_r : Range := { range_to_split with length := left_len }
    let right_r : Range := { begin := gap_end, length := right_len }
    set ranges1 := ranges.set idx left_r
    have hr1_val : ranges1.val = ranges.val.set idx.val left_r := vec_set_val ranges idx left_r
    have hr1_len : ranges1.val.length = ranges.val.length := by rw [hr1_val, List.length_set]
    obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    have hidx1_nat : idx1.val = idx.val + 1 := by simpa using hidx1_val
    obtain ⟨out, hout, hout_val⟩ :=
      vec_insert_at_spec ranges1 idx1 right_r (by omega) (by omega)
    have hout_eq : out.val =
        ranges.val.take idx.val ++ [left_r, right_r] ++ ranges.val.drop (idx.val + 1) := by
      rw [hout_val, hr1_val, hidx1_nat, list_set_as_append ranges.val hidx_lt left_r]
      have htake_len : (ranges.val.take idx.val).length = idx.val :=
        List.length_take_of_le (by omega)
      have h1 : (ranges.val.take idx.val ++ [left_r] ++ ranges.val.drop (idx.val + 1)).take (idx.val + 1) =
          ranges.val.take idx.val ++ [left_r] := by
        rw [List.take_append_of_le_length (by simp [htake_len])]
        exact List.take_of_length_le (by simp [htake_len])
      have h2 : (ranges.val.take idx.val ++ [left_r] ++ ranges.val.drop (idx.val + 1)).drop (idx.val + 1) =
          ranges.val.drop (idx.val + 1) := by
        rw [List.drop_append_of_le_length (by simp [htake_len])]
        have hlen_eq : (ranges.val.take idx.val ++ [left_r]).length = idx.val + 1 := by simp [htake_len]
        simp [hlen_eq]
      rw [h1, h2]
      simp [List.append_assoc]
    have hv_left : RangeValid left_r := by
      unfold RangeValid at hv_rts hv_gap ⊢
      unfold RangeEnd at hv_rts hv_gap hgap_e_lt ⊢
      dsimp [left_r]; omega
    have hv_right : RangeValid right_r := by
      unfold RangeValid at hv_rts hv_gap ⊢
      unfold RangeEnd at hv_rts hv_gap hgap_e_lt ⊢
      dsimp [right_r]; omega
    have hlb : left_r.begin.val = range_to_split.begin.val := rfl
    have hle : RangeEnd left_r = gap.begin.val := by
      unfold RangeEnd; dsimp [left_r]; omega
    have hrb : right_r.begin.val = RangeEnd gap := by
      unfold RangeEnd; dsimp [right_r]; omega
    have hre : RangeEnd right_r = RangeEnd range_to_split := by
      unfold RangeEnd at hgap_e_lt ⊢; dsimp [right_r]; omega
    have hout_len : out.val.length = ranges.val.length + 1 := by
      rw [hout_eq]; simp; omega
    have htake_len : (ranges.val.take idx.val).length = idx.val := List.length_take_of_le (by omega)
    have hget_out : ∀ k (hk : k < out.val.length),
        (∀ _hlt : k < idx.val, out.val[k]'hk = ranges.val[k]'(by omega)) ∧
        (k = idx.val → out.val[k]'hk = left_r) ∧
        (k = idx.val + 1 → out.val[k]'hk = right_r) ∧
        (∀ _hge : idx.val + 2 ≤ k, out.val[k]'hk = ranges.val[k - 1]'(by omega)) := by
      intro k hk
      refine ⟨?_, ?_, ?_, ?_⟩
      · intro hlt
        simp only [hout_eq, List.append_assoc]
        rw [List.getElem_append_left (by omega), List.getElem_take]
      · intro heq; subst heq
        simp only [hout_eq, List.append_assoc]
        rw [List.getElem_append_right (by omega)]
        simp [htake_len]
      · intro heq; subst heq
        simp only [hout_eq, List.append_assoc]
        rw [List.getElem_append_right (by omega)]
        have hsub1 : idx.val + 1 - (ranges.val.take idx.val).length = 1 := by omega
        simp only [hsub1, List.cons_append, List.nil_append, List.getElem_cons_succ, List.getElem_cons_zero]
      · intro hge
        simp only [hout_eq, List.append_assoc]
        rw [List.getElem_append_right (by omega)]
        have : k - (ranges.val.take idx.val).length = (k - idx.val - 2) + 2 := by omega
        simp only [this, List.cons_append, List.nil_append, List.getElem_cons_succ, List.getElem_drop]
        congr 1; omega
    have hout_sc : SortedCoalesced out.val := by
      apply sortedCoalesced_of_getElem
      · intro x hx
        obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hx
        rcases hget_out k hk with ⟨h1, h2, h3, h4⟩
        by_cases c1 : k < idx.val
        · rw [h1 c1]; exact sortedCoalesced_allRangesValid hrs_sc _ (List.getElem_mem _)
        · by_cases c2 : k = idx.val
          · rw [h2 c2]; exact hv_left
          · by_cases c3 : k = idx.val + 1
            · rw [h3 c3]; exact hv_right
            · rw [h4 (by omega)]; exact sortedCoalesced_allRangesValid hrs_sc _ (List.getElem_mem _)
      · intro i hi
        rcases hget_out i (by omega) with ⟨h1, h2, h3, h4⟩
        rcases hget_out (i + 1) hi with ⟨g1, g2, g3, g4⟩
        by_cases c1 : i + 1 < idx.val
        · rw [h1 (by omega), g1 c1]
          exact sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega) (by omega) (by omega)
        · by_cases c2 : i + 1 = idx.val
          · rw [h1 (by omega), g2 c2]
            have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega : i < ranges.val.length)
              hidx_lt (by omega)
            rw [hidx_eq] at hsep; omega
          · by_cases c3 : i = idx.val
            · rw [h2 c3, g3 (by omega)]
              unfold RangeEnd at hle hrb ⊢; unfold RangeValid at hv_gap; omega
            · by_cases c4 : i = idx.val + 1
              · rw [h3 c4, g4 (by omega)]
                have hsep := sortedCoalesced_end_lt_begin_of_lt hrs_sc hidx_lt
                  (by omega : i + 1 - 1 < ranges.val.length) (by omega)
                rw [hidx_eq] at hsep; omega
              · rw [h4 (by omega), g4 (by omega)]
                exact sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega) (by omega) (by omega)
    have hout_cov : ∀ addr, InRangeList req addr → InRangeList out.val addr := by
      intro addr haddr_req
      obtain ⟨g, hg, haddr_g⟩ := hcov_g addr haddr_req
      obtain ⟨x, hx, haddr_x⟩ := hcov_r addr haddr_req
      obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hx
      by_cases c1 : k < idx.val
      · refine ⟨ranges.val[k]'hk, ?_, haddr_x⟩
        rw [List.mem_iff_getElem]
        exact ⟨k, by omega, (hget_out k (by omega)).1 c1⟩
      · by_cases c2 : k = idx.val
        · subst c2
          rw [hidx_eq] at haddr_x
          have hnot_gap : ¬ InRange gap addr := fun haddr_gap =>
            hgap_disj g hg (inRange_overlap haddr_gap haddr_g)
          by_cases hlt_g : addr < gap.begin.val
          · refine ⟨left_r, ?_, ?_⟩
            · rw [List.mem_iff_getElem]; exact ⟨idx.val, by omega, (hget_out idx.val (by omega)).2.1 rfl⟩
            · unfold InRange at haddr_x ⊢; omega
          · refine ⟨right_r, ?_, ?_⟩
            · rw [List.mem_iff_getElem]
              exact ⟨idx.val + 1, by omega, (hget_out (idx.val + 1) (by omega)).2.2.1 rfl⟩
            · unfold InRange at haddr_x hnot_gap ⊢; omega
        · refine ⟨ranges.val[k]'hk, ?_, haddr_x⟩
          rw [List.mem_iff_getElem]
          exact ⟨k + 1, by omega, by
            have := (hget_out (k + 1) (by omega)).2.2.2 (by omega)
            simpa using this⟩
    have hex : excessBytes out.val goal.val < excessBytes ranges.val goal.val := by
      have hsplit_r : ranges.val =
          ranges.val.take idx.val ++ [range_to_split] ++ ranges.val.drop (idx.val + 1) := by
        simpa [hidx_eq] using list_split_at_idx ranges.val hidx_lt
      have hov_split : overlapLen range_to_split goal.val =
          overlapLen left_r goal.val + overlapLen right_r goal.val :=
        overlapLen_split_disjoint (sortedCoalesced_allRangesValid hgoal_sc) hv_gap
          hlb hle hrb hre hv_left hv_right hgap_disj
      have hov_l := overlapLen_le_length left_r goal.val (sortedCoalesced_to_sortedDisjoint hgoal_sc)
      have hov_r := overlapLen_le_length right_r goal.val (sortedCoalesced_to_sortedDisjoint hgoal_sc)
      have hlen_sum : left_r.length.val + gap.length.val + right_r.length.val =
          range_to_split.length.val := by
        unfold RangeEnd at hle hrb hre
        unfold RangeValid RangeEnd at hv_gap
        omega
      have h1 : excessBytes ranges.val goal.val =
          excessBytes (ranges.val.take idx.val) goal.val +
            (range_to_split.length.val - overlapLen range_to_split goal.val) +
            excessBytes (ranges.val.drop (idx.val + 1)) goal.val := by
        conv_lhs => rw [hsplit_r]
        rw [excessBytes_append, excessBytes_append]; simp [excessBytes]
      have h2 : excessBytes out.val goal.val =
          excessBytes (ranges.val.take idx.val) goal.val +
            (left_r.length.val - overlapLen left_r goal.val) +
            (right_r.length.val - overlapLen right_r goal.val) +
            excessBytes (ranges.val.drop (idx.val + 1)) goal.val := by
        conv_lhs => rw [hout_eq]
        rw [excessBytes_append, excessBytes_append]; simp [excessBytes]; omega
      unfold RangeValid at hv_gap
      omega
    refine ⟨out, ?_, hout_sc, hout_len, hout_cov, hex⟩
    dsimp only
    rw [horig_end, bind_ok, hgap_end, bind_ok, hleft_len, bind_ok, hright_len, bind_ok,
      hmut, bind_ok]
    change (do let i2 ← idx + 1#usize; vec_insert_at ranges1 i2 right_r) = ok out
    rw [hidx1, bind_ok, hout]

private theorem apply_merge_vec_spec
    {req : List Range} {ranges goal : Slice Range} {first second : Range}
    (hrs_sc : SortedCoalesced ranges.val)
    (hgoal_sc : SortedCoalesced goal.val)
    (hpair : ValidMergePair ranges goal first second)
    (hcov_r : ∀ addr, InRangeList req addr → InRangeList ranges.val addr) :
    ∃ out, apply_merge_vec ranges first second = ok out ∧
      SortedCoalesced out.val ∧
      out.val.length + 1 = ranges.val.length ∧
      (∀ r ∈ ranges.val, ∃ r' ∈ out.val, r'.begin.val ≤ r.begin.val ∧ RangeEnd r ≤ RangeEnd r') ∧
      (∀ addr, InRangeList req addr → InRangeList out.val addr) ∧
      excessBytes out.val goal.val = excessBytes ranges.val goal.val := by
  unfold apply_merge_vec
  rcases hpair with ⟨hmem_f, hmem_s, ⟨m, hm, hm_f, hm_s⟩, hgap_lt, g_cov, hg_cov, hcov1, hcov2⟩
  obtain ⟨out0, hout0, hout0_val⟩ := clone_slice_spec ranges
  rw [hout0, bind_ok]
  dsimp only
  have hderef0 : (alloc.vec.Vec.deref out0).val = ranges.val := by
    rw [vec_deref_val, hout0_val]
  obtain ⟨o, ho, ho_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out0) first
  rw [ho, bind_ok]
  cases o with
  | none =>
    rw [hderef0] at ho_spec
    exact False.elim (ho_spec hmem_f)
  | some idx =>
    rcases ho_spec with ⟨hidx_lt', hidx_eq'⟩
    have hidx_lt : idx.val < ranges.val.length := by rw [hderef0] at hidx_lt'; exact hidx_lt'
    have hidx_eq : ranges.val[idx.val]'hidx_lt = first := by simpa [hderef0] using hidx_eq'
    have hidx_m : idx.val = m :=
      sortedCoalesced_unique_idx hrs_sc hidx_lt (by omega) (by rw [hidx_eq, hm_f])
    have hmax := slice_length_le_max ranges
    obtain ⟨idx1, hidx1, hidx1_val⟩ := usize_add_ok idx 1#usize (by simp; omega)
    have hidx1_nat : idx1.val = m + 1 := by simp at hidx1_val; omega
    have hidx1_lt_out : idx1.val < out0.val.length := by rw [hout0_val]; omega
    have hidx1_lt_u : idx1 < alloc.vec.Vec.len out0 := by
      have := vec_len_val out0; scalar_tac
    have hget1 := vec_index_ok out0 idx1 hidx1_lt_out
    have hget1_val : out0.val[idx1.val]'hidx1_lt_out = second := by
      simp only [hout0_val, hidx1_nat]; exact hm_s
    have hv_f : RangeValid first := sortedCoalesced_allRangesValid hrs_sc first hmem_f
    have hv_s : RangeValid second := sortedCoalesced_allRangesValid hrs_sc second hmem_s
    obtain ⟨second_end, hsecond_end, hsecond_end_val⟩ := u64_add_ok second.begin second.length hv_s.2
    obtain ⟨rem, out1, hout1, _, hout1_val⟩ := vec_remove_at_spec out0 idx1 hidx1_lt_out
    have hmlen_ok : first.begin.val ≤ second_end.val := by
      unfold RangeValid at hv_f hv_s; unfold RangeEnd at hv_f hv_s hgap_lt; omega
    obtain ⟨mlen, hmlen, hmlen_val⟩ := u64_sub_ok second_end first.begin hmlen_ok
    have hidx_lt_out1 : idx.val < out1.val.length := by
      rw [hout1_val, hout0_val]; simp; omega
    have hmut := vec_index_mut_ok out1 idx hidx_lt_out1
    let merged_r : Range := { first with length := mlen }
    set out2 := out1.set idx merged_r
    have hout2_val : out2.val = out1.val.set idx.val merged_r := vec_set_val out1 idx merged_r
    have hout2_eq : out2.val =
        ranges.val.take m ++ [merged_r] ++ ranges.val.drop (m + 2) := by
      have hout1_eq : out1.val =
          ranges.val.take m ++ [first] ++ ranges.val.drop (m + 2) := by
        rw [hout1_val, hout0_val, hidx1_nat]
        have htake_s : ranges.val.take (m + 1) = ranges.val.take m ++ [first] := by
          rw [List.take_succ_eq_append_getElem (by omega), hm_f]
        rw [htake_s]
      rw [hout2_val, hout1_eq, hidx_m]
      have htake_len : (ranges.val.take m).length = m := List.length_take_of_le (by omega)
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
            rw [List.getElem_append_right (by omega)]
            simp [htake_len]
          · rw [List.getElem_set_ne (by omega)]
            simp only [List.append_assoc, List.getElem_append_right (show (ranges.val.take m).length ≤ k by omega)]
            have hsub1 : k - (ranges.val.take m).length = (k - m - 1) + 1 := by omega
            simp only [hsub1, List.singleton_append, List.getElem_cons_succ]
    have hv_m : RangeValid merged_r := by
      unfold RangeValid at hv_f hv_s ⊢
      unfold RangeEnd at hv_f hv_s hgap_lt ⊢
      dsimp [merged_r]; omega
    have hmb : merged_r.begin.val = first.begin.val := rfl
    have hme : RangeEnd merged_r = RangeEnd second := by
      unfold RangeEnd at hgap_lt ⊢; dsimp [merged_r]
      unfold RangeValid RangeEnd at hv_f hv_s; omega
    have hout2_len : out2.val.length + 1 = ranges.val.length := by
      rw [hout2_eq]; simp; omega
    have htake_len : (ranges.val.take m).length = m := List.length_take_of_le (by omega)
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
        rw [List.getElem_append_right (by omega)]
        simp [htake_len]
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
    have hmono_ranges : ∀ r ∈ ranges.val,
        ∃ r' ∈ out2.val, r'.begin.val ≤ r.begin.val ∧ RangeEnd r ≤ RangeEnd r' := by
      intro r hr
      obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
      by_cases c1 : k < m
      · refine ⟨ranges.val[k]'hk, ?_, le_refl _, le_refl _⟩
        rw [List.mem_iff_getElem]; exact ⟨k, by omega, (hget_out2 k (by omega)).1 c1⟩
      · by_cases c2 : k = m
        · subst c2
          rw [hm_f]
          refine ⟨merged_r, ?_, by omega, by unfold RangeEnd at hgap_lt hme ⊢; unfold RangeValid at hv_s; omega⟩
          rw [List.mem_iff_getElem]; exact ⟨k, by omega, (hget_out2 k (by omega)).2.1 rfl⟩
        · by_cases c3 : k = m + 1
          · subst c3
            rw [hm_s]
            refine ⟨merged_r, ?_, by unfold RangeValid at hv_f; unfold RangeEnd at hv_f hgap_lt; omega, by omega⟩
            rw [List.mem_iff_getElem]; exact ⟨m, by omega, (hget_out2 m (by omega)).2.1 rfl⟩
          · refine ⟨ranges.val[k]'hk, ?_, le_refl _, le_refl _⟩
            rw [List.mem_iff_getElem]
            exact ⟨k - 1, by omega, by
              have := (hget_out2 (k - 1) (by omega)).2.2 (by omega)
              simpa [show k - 1 + 1 = k by omega] using this⟩
    have hout2_cov : ∀ addr, InRangeList req addr → InRangeList out2.val addr := by
      intro addr haddr_req
      obtain ⟨r, hr, haddr_r⟩ := hcov_r addr haddr_req
      obtain ⟨r', hr', h1, h2⟩ := hmono_ranges r hr
      exact ⟨r', hr', by unfold InRange at haddr_r ⊢; omega⟩
    have hex : excessBytes out2.val goal.val = excessBytes ranges.val goal.val := by
      have hsplit_r : ranges.val =
          ranges.val.take m ++ [first, second] ++ ranges.val.drop (m + 2) := by
        simpa [hm_f, hm_s] using list_split_at_adj ranges.val hm
      have hov_m : overlapLen merged_r goal.val =
          overlapLen first goal.val + (second.begin.val - RangeEnd first) +
            overlapLen second goal.val :=
        overlapLen_merge_covered (sortedCoalesced_to_sortedDisjoint hgoal_sc)
          hv_f hv_s hgap_lt hmb hme ⟨g_cov, hg_cov, hcov1, hcov2⟩
      have hov_f := overlapLen_le_length first goal.val (sortedCoalesced_to_sortedDisjoint hgoal_sc)
      have hov_s := overlapLen_le_length second goal.val (sortedCoalesced_to_sortedDisjoint hgoal_sc)
      have hlen_m : merged_r.length.val =
          first.length.val + (second.begin.val - RangeEnd first) + second.length.val := by
        unfold RangeEnd at hme hgap_lt ⊢
        dsimp [merged_r] at hme ⊢
        unfold RangeValid RangeEnd at hv_f hv_s
        omega
      have h1 : excessBytes ranges.val goal.val =
          excessBytes (ranges.val.take m) goal.val +
            (first.length.val - overlapLen first goal.val) +
            (second.length.val - overlapLen second goal.val) +
            excessBytes (ranges.val.drop (m + 2)) goal.val := by
        conv_lhs => rw [hsplit_r]
        rw [excessBytes_append, excessBytes_append]; simp [excessBytes]; omega
      have h2 : excessBytes out2.val goal.val =
          excessBytes (ranges.val.take m) goal.val +
            (merged_r.length.val - overlapLen merged_r goal.val) +
            excessBytes (ranges.val.drop (m + 2)) goal.val := by
        conv_lhs => rw [hout2_eq]
        rw [excessBytes_append, excessBytes_append]; simp [excessBytes]
      omega
    refine ⟨out2, ?_, hout2_sc, hout2_len, hmono_ranges, hout2_cov, hex⟩
    dsimp only
    rw [hidx1, bind_ok]
    simp only [hidx1_lt_u, ↓reduceIte, hget1, bind_ok, hget1_val, hsecond_end, hout1, hmlen]
    change (do
      let (_, index_mut_back) ←
        alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice Range) out1 idx
      ok (index_mut_back merged_r)) = ok out2
    rw [hmut, bind_ok]
    rfl

private theorem length_ge_of_subset_and_hits :
    ∀ (gs rs : List Range),
      SortedCoalesced rs →
      SortedCoalesced gs →
      (∀ r ∈ rs, ∃ g ∈ gs, g.begin.val ≤ r.begin.val ∧ RangeEnd r ≤ RangeEnd g) →
      (∀ g ∈ gs, InRangeList rs g.begin.val) →
      gs.length ≤ rs.length := by
  intro gs
  induction gs with
  | nil => intro _ _ _ _ _; simp
  | cons g₁ gs' ih =>
    intro rs hrs hgs hsub hhits
    have hgs'_sc : SortedCoalesced gs' := by
      cases gs' with | nil => trivial | cons _ _ => exact hgs.2.2
    have hvg₁ : RangeValid g₁ := sortedCoalesced_allRangesValid hgs g₁ (by simp)
    cases rs with
    | nil =>
      rcases hhits g₁ (by simp) with ⟨_, hmem, _⟩; cases hmem
    | cons r₁ rs' =>
      have hrs'_sc : SortedCoalesced rs' := by
        cases rs' with | nil => trivial | cons _ _ => exact hrs.2.2
      let rs'' := rs'.filter (fun r => decide (RangeEnd g₁ < r.begin.val))
      have hrs''_sc : SortedCoalesced rs'' :=
        sortedCoalesced_sublist hrs'_sc (List.filter_sublist)
      have hsub'' : ∀ r ∈ rs'', ∃ g ∈ gs', g.begin.val ≤ r.begin.val ∧ RangeEnd r ≤ RangeEnd g := by
        intro r hr
        rw [List.mem_filter] at hr
        have hgt : RangeEnd g₁ < r.begin.val := of_decide_eq_true hr.2
        obtain ⟨g, hg, h1, h2⟩ := hsub r (List.mem_cons_of_mem _ hr.1)
        simp only [List.mem_cons] at hg
        rcases hg with rfl | hg'
        · have hvr := sortedCoalesced_allRangesValid hrs'_sc r hr.1
          unfold RangeValid at hvr; unfold RangeEnd at *; omega
        · exact ⟨g, hg', h1, h2⟩
      have hhits'' : ∀ g ∈ gs', InRangeList rs'' g.begin.val := by
        intro g hg
        have hg_gt : RangeEnd g₁ < g.begin.val := sortedCoalesced_head_lt_all hgs g hg
        obtain ⟨r, hr, haddr_r⟩ := hhits g (List.mem_cons_of_mem _ hg)
        obtain ⟨g', hg', h1, h2⟩ := hsub r hr
        have hg'_eq : g' = g := by
          by_contra hne
          obtain ⟨i, hi, rfl⟩ := List.mem_iff_getElem.mp hg'
          obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp (List.mem_cons_of_mem g₁ hg)
          have hne_ij : i ≠ j := fun h => hne (by subst h; rfl)
          rcases Nat.lt_or_gt_of_ne hne_ij with hlt | hgt
          · have hsep := sortedCoalesced_end_lt_begin_of_lt hgs hi hj hlt
            unfold InRange at haddr_r; omega
          · have hsep := sortedCoalesced_end_lt_begin_of_lt hgs hj hi hgt
            have hvg := sortedCoalesced_allRangesValid hgs _ (List.getElem_mem hj)
            unfold RangeValid at hvg; unfold InRange at haddr_r; unfold RangeEnd at *; omega
        subst hg'_eq
        have hr_gt : RangeEnd g₁ < r.begin.val := by omega
        have hr_mem' : r ∈ rs' := by
          simp only [List.mem_cons] at hr
          rcases hr with rfl | hmem'
          · exfalso
            obtain ⟨r0, hr0, haddr0⟩ := hhits g₁ (by simp)
            simp only [List.mem_cons] at hr0
            rcases hr0 with rfl | hr0'
            · unfold InRange at haddr0; unfold RangeValid at hvg₁; unfold RangeEnd at *; omega
            · have hsep := sortedCoalesced_head_lt_all hrs r0 hr0'
              unfold InRange at haddr0; unfold RangeValid at hvg₁; unfold RangeEnd at *; omega
          · exact hmem'
        refine ⟨r, List.mem_filter.mpr ⟨hr_mem', decide_eq_true hr_gt⟩, haddr_r⟩
      have hlen_le : gs'.length ≤ rs''.length := ih rs'' hrs''_sc hgs'_sc hsub'' hhits''
      have hfilt_le : rs''.length ≤ rs'.length := List.length_filter_le _ _
      simp only [List.length_cons]; omega

private theorem sortedCoalesced_eq_of_subset_and_endpoints :
    ∀ (gs rs : List Range),
      SortedCoalesced rs →
      SortedCoalesced gs →
      rs.length ≤ gs.length →
      (∀ r ∈ rs, ∃ g ∈ gs, g.begin.val ≤ r.begin.val ∧ RangeEnd r ≤ RangeEnd g) →
      (∀ g ∈ gs, InRangeList rs g.begin.val ∧ InRangeList rs (RangeEnd g - 1)) →
      rs = gs := by
  intro gs
  induction gs with
  | nil =>
    intro rs _ _ hlen _ _
    cases rs with
    | nil => rfl
    | cons _ _ => simp at hlen
  | cons g₁ gs' ih =>
    intro rs hrs hgs hlen hsub hhits
    have hgs'_sc : SortedCoalesced gs' := by
      cases gs' with | nil => trivial | cons _ _ => exact hgs.2.2
    have hvg₁ : RangeValid g₁ := sortedCoalesced_allRangesValid hgs g₁ (by simp)
    cases rs with
    | nil =>
      rcases (hhits g₁ (by simp)).1 with ⟨_, hmem, _⟩; cases hmem
    | cons r₁ rs' =>
      have hrs'_sc : SortedCoalesced rs' := by
        cases rs' with | nil => trivial | cons _ _ => exact hrs.2.2
      have hvr₁ : RangeValid r₁ := sortedCoalesced_allRangesValid hrs r₁ (by simp)
      have hr₁_beg_ge : g₁.begin.val ≤ r₁.begin.val := by
        obtain ⟨g, hg, h1, _⟩ := hsub r₁ (by simp)
        simp only [List.mem_cons] at hg
        rcases hg with rfl | hg'
        · exact h1
        · have hsep := sortedCoalesced_head_lt_all hgs g hg'
          unfold RangeValid at hvg₁; unfold RangeEnd at *; omega
      have hr₁_beg_le : r₁.begin.val ≤ g₁.begin.val := by
        obtain ⟨r, hr, haddr⟩ := (hhits g₁ (by simp)).1
        simp only [List.mem_cons] at hr
        rcases hr with rfl | hr'
        · exact haddr.1
        · have hsep := sortedCoalesced_head_lt_all hrs r hr'
          unfold RangeValid at hvr₁; unfold InRange at haddr; unfold RangeEnd at *; omega
      have hr₁_end_le : RangeEnd r₁ ≤ RangeEnd g₁ := by
        obtain ⟨g, hg, h1, h2⟩ := hsub r₁ (by simp)
        simp only [List.mem_cons] at hg
        rcases hg with rfl | hg'
        · exact h2
        · have hsep := sortedCoalesced_head_lt_all hgs g hg'
          unfold RangeValid at hvg₁; unfold RangeEnd at *; omega
      let rs'' := rs'.filter (fun r => decide (RangeEnd g₁ < r.begin.val))
      have hrs''_sc : SortedCoalesced rs'' :=
        sortedCoalesced_sublist hrs'_sc (List.filter_sublist)
      have hsub'' : ∀ r ∈ rs'', ∃ g ∈ gs', g.begin.val ≤ r.begin.val ∧ RangeEnd r ≤ RangeEnd g := by
        intro r hr
        rw [List.mem_filter] at hr
        have hgt : RangeEnd g₁ < r.begin.val := of_decide_eq_true hr.2
        obtain ⟨g, hg, h1, h2⟩ := hsub r (List.mem_cons_of_mem _ hr.1)
        simp only [List.mem_cons] at hg
        rcases hg with rfl | hg'
        · have hvr := sortedCoalesced_allRangesValid hrs'_sc r hr.1
          unfold RangeValid at hvr; unfold RangeEnd at *; omega
        · exact ⟨g, hg', h1, h2⟩
      have hhits'' : ∀ g ∈ gs', InRangeList rs'' g.begin.val := by
        intro g hg
        have hg_gt : RangeEnd g₁ < g.begin.val := sortedCoalesced_head_lt_all hgs g hg
        obtain ⟨r, hr, haddr_r⟩ := (hhits g (List.mem_cons_of_mem _ hg)).1
        obtain ⟨g', hg', h1, h2⟩ := hsub r hr
        have hg'_eq : g' = g := by
          by_contra hne
          obtain ⟨i, hi, rfl⟩ := List.mem_iff_getElem.mp hg'
          obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp (List.mem_cons_of_mem g₁ hg)
          have hne_ij : i ≠ j := fun h => hne (by subst h; rfl)
          rcases Nat.lt_or_gt_of_ne hne_ij with hlt | hgt
          · have hsep := sortedCoalesced_end_lt_begin_of_lt hgs hi hj hlt
            unfold InRange at haddr_r; omega
          · have hsep := sortedCoalesced_end_lt_begin_of_lt hgs hj hi hgt
            have hvg := sortedCoalesced_allRangesValid hgs _ (List.getElem_mem hj)
            unfold RangeValid at hvg; unfold InRange at haddr_r; unfold RangeEnd at *; omega
        subst hg'_eq
        have hr_gt : RangeEnd g₁ < r.begin.val := by omega
        have hr_mem' : r ∈ rs' := by
          simp only [List.mem_cons] at hr
          rcases hr with rfl | hmem'
          · unfold RangeValid at hvg₁; unfold RangeEnd at *; omega
          · exact hmem'
        refine ⟨r, List.mem_filter.mpr ⟨hr_mem', decide_eq_true hr_gt⟩, haddr_r⟩
      have hlen_ge : gs'.length ≤ rs''.length :=
        length_ge_of_subset_and_hits gs' rs'' hrs''_sc hgs'_sc hsub'' hhits''
      have hfilt_le : rs''.length ≤ rs'.length := List.length_filter_le _ _
      simp only [List.length_cons] at hlen
      have hfilt_eq : rs''.length = rs'.length := by omega
      have hall_gt : ∀ r ∈ rs', RangeEnd g₁ < r.begin.val := by
        have hpred : ∀ r ∈ rs', decide (RangeEnd g₁ < r.begin.val) = true := by
          have hcount := List.length_filter_eq_length_iff (p := fun r => decide (RangeEnd g₁ < r.begin.val)) (l := rs')
          exact hcount.mp hfilt_eq
        intro r hr; exact of_decide_eq_true (hpred r hr)
      have hr₁_end_ge : RangeEnd g₁ ≤ RangeEnd r₁ := by
        obtain ⟨r, hr, haddr⟩ := (hhits g₁ (by simp)).2
        simp only [List.mem_cons] at hr
        rcases hr with rfl | hr'
        · unfold InRange at haddr; omega
        · have hgt := hall_gt r hr'
          unfold InRange at haddr; omega
      have hhead : r₁ = g₁ := by
        rcases r₁ with ⟨rb, rl⟩
        rcases g₁ with ⟨gb, gl⟩
        unfold RangeEnd at hr₁_end_le hr₁_end_ge
        dsimp at hr₁_beg_ge hr₁_beg_le hr₁_end_le hr₁_end_ge
        have h1 : rb = gb := UScalar.eq_of_val_eq (by omega)
        have h2 : rl = gl := UScalar.eq_of_val_eq (by omega)
        simp [h1, h2]
      subst hhead
      congr 1
      apply ih rs' hrs'_sc hgs'_sc (by omega)
      · intro r hr
        have hgt := hall_gt r hr
        obtain ⟨g, hg, h1, h2⟩ := hsub r (List.mem_cons_of_mem _ hr)
        simp only [List.mem_cons] at hg
        rcases hg with rfl | hg'
        · have hvr := sortedCoalesced_allRangesValid hrs'_sc r hr
          unfold RangeValid at hvr; unfold RangeEnd at *; omega
        · exact ⟨g, hg', h1, h2⟩
      · intro g hg
        have hg_gt := sortedCoalesced_head_lt_all hgs g hg
        have hvg := sortedCoalesced_allRangesValid hgs g (List.mem_cons_of_mem _ hg)
        have ⟨⟨rb, hrb, hab⟩, ⟨re, hre, hae⟩⟩ := hhits g (List.mem_cons_of_mem _ hg)
        constructor
        · simp only [List.mem_cons] at hrb
          rcases hrb with rfl | hrb'
          · unfold InRange at hab; omega
          · exact ⟨rb, hrb', hab⟩
        · simp only [List.mem_cons] at hre
          rcases hre with rfl | hre'
          · unfold InRange at hae; unfold RangeValid at hvg; unfold RangeEnd at *; omega
          · exact ⟨re, hre', hae⟩

private theorem overlap_contiguous_step {r : Range} {gs : List Range}
    (hgs : SortedCoalesced gs) (hr : RangeValid r)
    {a b : Nat} (ha : a < gs.length) (hb : b < gs.length) (hlt : a < b)
    (hova : RangesOverlap r (gs[a]'ha))
    (hovb : RangesOverlap r (gs[b]'hb)) :
    RangesOverlap r (gs[a + 1]'(by omega)) := by
  have ha1 : a + 1 < gs.length := by omega
  have hva1 : RangeValid (gs[a + 1]'ha1) := sortedCoalesced_allRangesValid hgs _ (List.getElem_mem ha1)
  have hsep_a : RangeEnd (gs[a]'ha) < (gs[a + 1]'ha1).begin.val :=
    sortedCoalesced_end_lt_begin_of_lt hgs ha ha1 (by omega)
  have hb_le : (gs[a + 1]'ha1).begin.val ≤ (gs[b]'hb).begin.val :=
    sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hgs) ha1 hb (by omega)
  unfold RangesOverlap at hova hovb ⊢
  unfold RangeValid at hva1 hr
  unfold RangeEnd at *
  omega

private theorem no_merge_implies_pigeonhole
    {rs gs : List Range} {s : Nat}
    (hrs : SortedCoalesced rs) (hgs : SortedCoalesced gs)
    (hs : s < rs.length)
    (hlo_hi : ∀ i (hi : i < rs.length),
      ∃ a b, ∃ ha : a < gs.length, ∃ hb : b < gs.length,
        RangesOverlap (rs[i]'hi) (gs[a]'ha) ∧ (gs[a]'ha).begin.val ≤ (rs[i]'hi).begin.val ∧
        RangesOverlap (rs[i]'hi) (gs[b]'hb) ∧ RangeEnd (rs[i]'hi) ≤ RangeEnd (gs[b]'hb))
    (hsplit_two : ∀ a (ha : a < gs.length),
      RangesOverlap (rs[s]'hs) (gs[a]'ha) →
      (gs[a]'ha).begin.val ≤ (rs[s]'hs).begin.val →
      RangeEnd (rs[s]'hs) ≤ RangeEnd (gs[a]'ha) → False)
    (hno_merge : ∀ m (hm : m + 1 < rs.length),
      ∀ g ∈ gs, ¬ (g.begin.val ≤ RangeEnd (rs[m]'(by omega)) ∧
        (rs[m + 1]'hm).begin.val ≤ RangeEnd g)) :
    rs.length < gs.length := by
  have hstep : ∀ k (hk : k < rs.length),
      ∃ b, ∃ hb : b < gs.length,
        RangesOverlap (rs[k]'hk) (gs[b]'hb) ∧
        RangeEnd (rs[k]'hk) ≤ RangeEnd (gs[b]'hb) ∧
        k + (if s ≤ k then 1 else 0) ≤ b := by
    intro k
    induction k with
    | zero =>
      intro h0
      obtain ⟨a, b, ha, hb, hova, hba, hovb, heb⟩ := hlo_hi 0 h0
      have hab : a ≤ b := by
        by_contra hlt
        have hsep := sortedCoalesced_end_lt_begin_of_lt hgs hb ha (by omega)
        have hv0 := sortedCoalesced_allRangesValid hrs _ (List.getElem_mem h0)
        unfold RangeValid at hv0; unfold RangeEnd at *; omega
      refine ⟨b, hb, hovb, heb, ?_⟩
      split_ifs with hs0
      · have hs_eq : s = 0 := by omega
        subst hs_eq
        have hne : a ≠ b := by
          intro heq; subst heq
          exact hsplit_two a ha hova hba heb
        omega
      · omega
    | succ k ih =>
      intro hk1
      have hk : k < rs.length := by omega
      obtain ⟨b_prev, hb_prev, hov_prev, he_prev, hbound_prev⟩ := ih hk
      obtain ⟨a, b, ha, hb, hova, hba, hovb, heb⟩ := hlo_hi (k + 1) hk1
      have hab : a ≤ b := by
        by_contra hlt
        have hsep := sortedCoalesced_end_lt_begin_of_lt hgs hb ha (by omega)
        have hvk := sortedCoalesced_allRangesValid hrs _ (List.getElem_mem hk1)
        unfold RangeValid at hvk; unfold RangeEnd at *; omega
      have hsep_rs := sortedCoalesced_end_lt_begin_of_lt hrs hk hk1 (by omega)
      have hb_le_a : b_prev ≤ a := by
        by_contra hgt
        have hsep_g := sortedCoalesced_end_lt_begin_of_lt hgs ha hb_prev (by omega)
        unfold RangesOverlap at hov_prev hova
        omega
      have hb_ne_a : b_prev ≠ a := by
        intro heq; subst heq
        apply hno_merge k hk1 (gs[b_prev]'hb_prev) (List.getElem_mem hb_prev)
        unfold RangesOverlap at hov_prev hova
        exact ⟨by omega, by omega⟩
      refine ⟨b, hb, hovb, heb, ?_⟩
      by_cases hs_eq : s = k + 1
      · subst hs_eq
        have hne : a ≠ b := by
          intro heq; subst heq
          exact hsplit_two a ha hova hba heb
        split_ifs at hbound_prev ⊢ <;> omega
      · split_ifs at hbound_prev ⊢ <;> omega
  obtain ⟨b_last, hb_last, _, _, hbound⟩ := hstep (rs.length - 1) (by omega)
  have hs_le : s ≤ rs.length - 1 := by omega
  simp only [hs_le, ↓reduceIte] at hbound
  omega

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
  have hcompat_orig := hcompat
  rcases hcompat with ⟨hreq_sc, hrs_sc, hgoal_sc, hK, hrlen, hglen, hcov_r, hcov_g, hg_ends, hg_tight⟩
  have hrs_val : AllRangesValid ranges.val := sortedCoalesced_allRangesValid hrs_sc
  have hgoal_val : AllRangesValid goal.val := sortedCoalesced_allRangesValid hgoal_sc
  have hgoal_sd : SortedDisjoint goal.val := sortedCoalesced_to_sortedDisjoint hgoal_sc
  have hrs_sd : SortedDisjoint ranges.val := sortedCoalesced_to_sortedDisjoint hrs_sc
  unfold plan_next_step
  obtain ⟨beq, hbeq, hbeq_iff⟩ := slices_eq_spec ranges goal
  rw [hbeq, bind_ok]
  cases beq with
  | true =>
    have heq : ranges.val = goal.val := hbeq_iff.mp rfl
    exact ⟨StepAction.Done, by simp, fun _ => rfl, fun hne => False.elim (hne heq)⟩
  | false =>
    have hne : ranges.val ≠ goal.val := fun heq => Bool.noConfusion (hbeq_iff.mpr heq)
    simp only [Bool.false_eq_true, ↓reduceIte]
    obtain ⟨odel, hodel, hodel_spec⟩ := find_range_to_delete_full_spec ranges goal hrs_val hgoal_val
    rw [hodel, bind_ok]
    cases odel with
    | some r =>
      rcases hodel_spec with ⟨hr_mem, hr_no_ov⟩
      refine ⟨StepAction.Delete r, rfl, fun h => False.elim (hne h), fun _ => ⟨by simp, ?_⟩⟩
      unfold apply_step; dsimp only
      obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
      rw [hout, bind_ok]
      have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
      obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) r
      rw [hoidx, bind_ok]
      cases oidx with
      | none =>
        rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec hr_mem)
      | some idx =>
        rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
        have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
        have hidx_eq : ranges.val[idx.val]'hidx_lt = r := by simpa [hderef] using hidx_eq'
        obtain ⟨_, out1, hout1, _, hout1_val⟩ :=
          vec_remove_at_spec out idx (by rw [hout_val]; exact hidx_lt)
        dsimp only
        rw [hout1, bind_ok]
        have ⟨hc', hex'⟩ := delete_step_preserves hcompat_orig hidx_lt (by rw [hidx_eq]; exact hr_no_ov)
        exact ⟨out1, rfl, by rw [hout1_val, hout_val]; exact hc',
          by rw [hout1_val, hout_val]; exact hex'⟩
    | none =>
      dsimp only
      obtain ⟨osh, hosh, hosh_spec⟩ := find_range_to_shorten_full_spec ranges goal hrs_val hgoal_val
      rw [hosh, bind_ok]
      cases osh with
      | some p =>
        rcases p with ⟨old_r, new_r⟩
        rcases hosh_spec with ⟨hr_mem, hv_new, hsub_b, hsub_e, hne_r, _, hunused⟩
        refine ⟨StepAction.Shorten old_r new_r, rfl, fun h => False.elim (hne h),
          fun _ => ⟨by simp, ?_⟩⟩
        unfold apply_step; dsimp only
        obtain ⟨out, hout, hout_val⟩ := clone_slice_spec ranges
        rw [hout, bind_ok]
        have hderef : (alloc.vec.Vec.deref out).val = ranges.val := by rw [vec_deref_val, hout_val]
        obtain ⟨oidx, hoidx, hoidx_spec⟩ := find_range_idx_spec (alloc.vec.Vec.deref out) old_r
        rw [hoidx, bind_ok]
        cases oidx with
        | none =>
          rw [hderef] at hoidx_spec; exact False.elim (hoidx_spec hr_mem)
        | some idx =>
          rcases hoidx_spec with ⟨hidx_lt', hidx_eq'⟩
          have hidx_lt : idx.val < ranges.val.length := by rw [hderef] at hidx_lt'; exact hidx_lt'
          have hidx_eq : ranges.val[idx.val]'hidx_lt = old_r := by simpa [hderef] using hidx_eq'
          have hmut := vec_index_mut_ok out idx (by rw [hout_val]; exact hidx_lt)
          dsimp only
          rw [hmut, bind_ok]
          set out1 := out.set idx new_r
          have hout1_val : out1.val = ranges.val.set idx.val new_r := by
            rw [vec_set_val, hout_val]
          have ⟨hc', hex'⟩ := shorten_step_preserves hcompat_orig hidx_lt hv_new
            (by rw [hidx_eq]; exact hsub_b) (by rw [hidx_eq]; exact hsub_e)
            (by rw [hidx_eq]; exact hne_r) (by rw [hidx_eq]; exact hunused)
          exact ⟨out1, rfl, by rw [hout1_val]; exact hc', by rw [hout1_val]; exact hex'⟩
      | none =>
        dsimp only
        -- Every r ∈ ranges overlaps some g ∈ goal, and is bracketed on both ends by overlapping goals
        have hlo_hi : ∀ i (hi : i < ranges.val.length),
            ∃ a b, ∃ ha : a < goal.val.length, ∃ hb : b < goal.val.length,
              RangesOverlap (ranges.val[i]'hi) (goal.val[a]'ha) ∧
              (goal.val[a]'ha).begin.val ≤ (ranges.val[i]'hi).begin.val ∧
              RangesOverlap (ranges.val[i]'hi) (goal.val[b]'hb) ∧
              RangeEnd (ranges.val[i]'hi) ≤ RangeEnd (goal.val[b]'hb) := by
          intro i hi
          have hmem_i : ranges.val[i]'hi ∈ ranges.val := List.getElem_mem hi
          have ⟨⟨g₁, hg₁, hov₁, h1⟩, ⟨g₂, hg₂, hov₂, h2⟩⟩ :=
            hosh_spec _ hmem_i (hodel_spec _ hmem_i)
          obtain ⟨a, ha, rfl⟩ := List.mem_iff_getElem.mp hg₁
          obtain ⟨b, hb, rfl⟩ := List.mem_iff_getElem.mp hg₂
          exact ⟨a, b, ha, hb, hov₁, h1, hov₂, h2⟩
        obtain ⟨osp, hosp, hosp_spec⟩ := find_best_split_full_spec ranges goal hrs_val hgoal_sd
        rw [hosp, bind_ok]
        cases osp with
        | none =>
          exfalso
          -- No split possible: every r ∈ ranges is wholly contained in a single g ∈ goal
          have hsub_each : ∀ r ∈ ranges.val,
              ∃ g ∈ goal.val, g.begin.val ≤ r.begin.val ∧ RangeEnd r ≤ RangeEnd g := by
            intro r hr
            obtain ⟨i, hi, rfl⟩ := List.mem_iff_getElem.mp hr
            obtain ⟨a, b, ha, hb, hova, hba, hovb, heb⟩ := hlo_hi i hi
            have hab : a ≤ b := by
              by_contra hlt
              have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hb ha (by omega)
              have hvi := hrs_val _ (List.getElem_mem hi)
              unfold RangeValid at hvi; unfold RangeEnd at *; omega
            rcases Nat.eq_or_lt_of_le hab with rfl | hlt
            · exact ⟨goal.val[a]'ha, List.getElem_mem ha, hba, heb⟩
            · exfalso
              have hova1 := overlap_contiguous_step hgoal_sc (hrs_val _ (List.getElem_mem hi))
                ha hb hlt hova hovb
              have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc ha (by omega : a + 1 < goal.val.length) (by omega)
              exact hosp_spec _ (List.getElem_mem hi) a (by omega) hova hova1 hsep
          apply hne
          rcases hg_tight with hg_eq_K | hg_sub_req
          · apply sortedCoalesced_eq_of_subset_and_endpoints goal.val ranges.val hrs_sc hgoal_sc
              (by omega) hsub_each
            intro g hg
            have ⟨hb_req, he_req⟩ := hg_ends g hg
            exact ⟨hcov_r _ hb_req, hcov_r _ he_req⟩
          · apply sortedCoalesced_eq_of_same_bytes hrs_sc hgoal_sc
            intro addr
            constructor
            · rintro ⟨r, hr, haddr⟩
              obtain ⟨g, hg, h1, h2⟩ := hsub_each r hr
              exact ⟨g, hg, by unfold InRange at haddr ⊢; omega⟩
            · intro haddr_g
              exact hcov_r addr (hg_sub_req addr haddr_g)
        | some p =>
          rcases p with ⟨range_to_split, gap⟩
          rcases hosp_spec with ⟨hrts_mem, hv_gap, hgap_b_gt, hgap_e_lt, hgap_disj⟩
          dsimp only
          by_cases hlt_K : Slice.len ranges < K
          · have hlt_K_nat : ranges.val.length < K.val := by
              have := slice_len_val ranges; scalar_tac
            simp only [hlt_K, ↓reduceIte]
            refine ⟨StepAction.Split range_to_split gap, rfl, fun h => False.elim (hne h),
              fun _ => ⟨by simp, ?_⟩⟩
            unfold apply_step; dsimp only
            obtain ⟨out0, hout0, hout0_val⟩ := clone_slice_spec ranges
            rw [hout0, bind_ok]
            obtain ⟨out1, hout1, hout1_sc, hout1_len, hout1_cov, hout1_ex⟩ :=
              apply_split_vec_spec (ranges := out0) (goal := goal)
                (by rw [hout0_val]; exact hrs_sc) hgoal_sc
                (by rw [hout0_val]; omega) (by rw [hout0_val]; exact hrts_mem)
                ⟨hv_gap, hgap_b_gt, hgap_e_lt, hgap_disj⟩
                (by rw [hout0_val]; exact hcov_r) hcov_g
            rw [hout1]
            exact ⟨out1, rfl,
              ⟨hreq_sc, hout1_sc, hgoal_sc, hK, by rw [hout1_len, hout0_val]; omega, hglen,
               hout1_cov, hcov_g, hg_ends, hg_tight⟩,
              by rw [hout0_val] at hout1_ex; exact hout1_ex⟩
          · have hge_K_nat : K.val ≤ ranges.val.length := by
              have := slice_len_val ranges; scalar_tac
            have hlen_eq_K : ranges.val.length = K.val := by omega
            simp only [hlt_K, ↓reduceIte]
            obtain ⟨s, hs, hs_eq⟩ := List.mem_iff_getElem.mp hrts_mem
            have hsplit_two : ∀ a (ha : a < goal.val.length),
                RangesOverlap (ranges.val[s]'hs) (goal.val[a]'ha) →
                (goal.val[a]'ha).begin.val ≤ (ranges.val[s]'hs).begin.val →
                RangeEnd (ranges.val[s]'hs) ≤ RangeEnd (goal.val[a]'ha) → False := by
              intro a ha _ hba hea
              rw [hs_eq] at hba hea
              apply hgap_disj (goal.val[a]'ha) (List.getElem_mem ha)
              have hva := hgoal_val _ (List.getElem_mem ha)
              unfold RangesOverlap RangeEnd at *
              unfold RangeValid RangeEnd at hv_gap hva
              exact ⟨hv_gap.1, hva.1, by omega, by omega⟩
            obtain ⟨om, hom, hom_spec⟩ := find_best_merge_full_spec ranges goal hrs_sd hgoal_val
            rw [hom, bind_ok]
            cases om with
            | none =>
              exfalso
              have hno_merge : ∀ m (hm : m + 1 < ranges.val.length),
                  ∀ g ∈ goal.val, ¬ (g.begin.val ≤ RangeEnd (ranges.val[m]'(by omega)) ∧
                    (ranges.val[m + 1]'hm).begin.val ≤ RangeEnd g) := by
                intro m hm g hg
                exact hom_spec m hm (sortedCoalesced_end_lt_begin_of_lt hrs_sc (by omega) hm (by omega)) g hg
              have hlt_len := no_merge_implies_pigeonhole hrs_sc hgoal_sc hs hlo_hi hsplit_two hno_merge
              omega
            | some mp =>
              rcases mp with ⟨first, second⟩
              obtain ⟨merged, hmerged, hmerged_sc, hmerged_len, hmerged_mono, hmerged_cov, hmerged_ex⟩ :=
                apply_merge_vec_spec hrs_sc hgoal_sc hom_spec hcov_r
              change ∃ act,
                (do
                  let merged ← apply_merge_vec ranges first second
                  let s := alloc.vec.Vec.deref merged
                  let o4 ← find_best_split s goal
                  match o4 with
                  | none => ok none
                  | some p2 =>
                    let (updated_split, updated_gap) := p2
                    ok (some (StepAction.MergeThenSplit first second updated_split updated_gap))) =
                  ok (some act) ∧
                (ranges.val = goal.val → act = StepAction.Done) ∧
                (ranges.val ≠ goal.val →
                  act ≠ StepAction.Done ∧
                  ∃ ranges', apply_step ranges act = .ok ranges' ∧
                    GoalCompatible req ranges'.val goal.val K.val ∧
                    excessBytes ranges'.val goal.val < excessBytes ranges.val goal.val)
              rw [hmerged, bind_ok]
              dsimp only
              have hderef_m : (alloc.vec.Vec.deref merged).val = merged.val := vec_deref_val merged
              obtain ⟨osp2, hosp2, hosp2_spec⟩ :=
                find_best_split_full_spec (alloc.vec.Vec.deref merged) goal
                  (by rw [hderef_m]; exact sortedCoalesced_allRangesValid hmerged_sc) hgoal_sd
              rw [hosp2, bind_ok]
              cases osp2 with
              | none =>
                exfalso
                -- range_to_split overlapped two distinct goal ranges, so its superset in merged still does
                obtain ⟨a, b, ha, hb, hova, hba, hovb, heb⟩ := hlo_hi s hs
                have hab : a ≤ b := by
                  by_contra hlt
                  have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc hb ha (by omega)
                  have hvs := hrs_val _ (List.getElem_mem hs)
                  unfold RangeValid at hvs; unfold RangeEnd at *; omega
                have hne_ab : a ≠ b := by
                  intro heq; subst heq; exact hsplit_two a ha hova hba heb
                have hlt_ab : a < b := by omega
                have hova1 := overlap_contiguous_step hgoal_sc (hrs_val _ (List.getElem_mem hs))
                  ha hb hlt_ab hova hovb
                obtain ⟨r', hr'_mem, hr'_b, hr'_e⟩ := hmerged_mono _ (List.getElem_mem hs)
                have hvr' := sortedCoalesced_allRangesValid hmerged_sc r' hr'_mem
                have hova' : RangesOverlap r' (goal.val[a]'ha) := by
                  unfold RangesOverlap at hova ⊢; unfold RangeValid at hvr'
                  exact ⟨hvr'.1, hova.2.1, by omega, by omega⟩
                have hova1' : RangesOverlap r' (goal.val[a + 1]'(by omega)) := by
                  unfold RangesOverlap at hova1 ⊢; unfold RangeValid at hvr'
                  exact ⟨hvr'.1, hova1.2.1, by omega, by omega⟩
                have hsep := sortedCoalesced_end_lt_begin_of_lt hgoal_sc ha
                  (by omega : a + 1 < goal.val.length) (by omega)
                exact hosp2_spec r' (by rw [hderef_m]; exact hr'_mem) a (by omega) hova' hova1' hsep
              | some sp2 =>
                rcases sp2 with ⟨updated_split, updated_gap⟩
                rcases hosp2_spec with ⟨hu_mem', hu_vgap, hu_b_gt, hu_e_lt, hu_disj⟩
                have hu_mem : updated_split ∈ merged.val := by rw [hderef_m] at hu_mem'; exact hu_mem'
                dsimp only
                refine ⟨StepAction.MergeThenSplit first second updated_split updated_gap, rfl,
                  fun h => False.elim (hne h), fun _ => ⟨by simp, ?_⟩⟩
                unfold apply_step; dsimp only
                rw [hmerged, bind_ok]
                obtain ⟨out2, hout2, hout2_sc, hout2_len, hout2_cov, hout2_ex⟩ :=
                  apply_split_vec_spec (ranges := merged) (goal := goal)
                    hmerged_sc hgoal_sc (by omega) hu_mem
                    ⟨hu_vgap, hu_b_gt, hu_e_lt, hu_disj⟩ hmerged_cov hcov_g
                rw [hout2]
                exact ⟨out2, rfl,
                  ⟨hreq_sc, hout2_sc, hgoal_sc, hK, by omega, hglen,
                   hout2_cov, hcov_g, hg_ends, hg_tight⟩,
                  by omega⟩

theorem reaches_goal_of_compatible
    (req : List Range) (goal : Slice Range) (K : Usize)
    (hcap : K.val + 1 ≤ Usize.max) :
    ∀ (fuel : Nat) (rs : List Range),
      GoalCompatible req rs goal.val K.val →
      excessBytes rs goal.val ≤ fuel →
      ∃ n, n ≤ excessBytes rs goal.val ∧ ReachesGoalIn goal.val K n rs := by
  intro fuel
  induction fuel with
  | zero =>
    intro rs hcompat hex
    by_cases heq : rs = goal.val
    · exact ⟨0, Nat.zero_le _, ReachesGoalIn.done rs heq⟩
    · exfalso
      have hrlen : rs.length ≤ Usize.max := by
        have := hcompat.2.2.2.2.1; omega
      let s0 : Slice Range := Slice.from rs hrlen
      have hs0_val : s0.val = rs := Slice.from_val rs hrlen
      obtain ⟨act, _, _, hne_spec⟩ :=
        plan_next_step_progress req s0 goal K (by rw [hs0_val]; exact hcompat) hcap
      obtain ⟨_, ranges', _, _, hlt⟩ := hne_spec (by rw [hs0_val]; exact heq)
      rw [hs0_val] at hlt
      omega
  | succ fuel ih =>
    intro rs hcompat hex
    by_cases heq : rs = goal.val
    · exact ⟨0, Nat.zero_le _, ReachesGoalIn.done rs heq⟩
    · have hrlen : rs.length ≤ Usize.max := by
        have := hcompat.2.2.2.2.1; omega
      let s0 : Slice Range := Slice.from rs hrlen
      have hs0_val : s0.val = rs := Slice.from_val rs hrlen
      obtain ⟨act, hplan0, _, hne_spec⟩ :=
        plan_next_step_progress req s0 goal K (by rw [hs0_val]; exact hcompat) hcap
      obtain ⟨hnot_done, ranges', happly0, hcompat', hex_lt⟩ :=
        hne_spec (by rw [hs0_val]; exact heq)
      rw [hs0_val] at hex_lt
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


end SysmemProtectedRanges.Proof
