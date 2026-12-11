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
-- 14. Theorem 9: `build_goal_ranges_optimal`
-- ============================================================================

private def u64OfNat (n : Nat) : Std.U64 :=
  ⟨BitVec.ofNat 64 n⟩

private theorem u64OfNat_val_of_le (n : Nat) (h : n ≤ U64.max) : (u64OfNat n).val = n := by
  change (BitVec.ofNat 64 n).toNat = n
  rw [BitVec.toNat_ofNat]
  have hmax : U64.max = 18446744073709551615 := by simp [U64.max, U64.numBits]
  have hp : 2 ^ 64 = 18446744073709551616 := by decide
  rw [hp]
  exact Nat.mod_eq_of_lt (by omega)

private def mkGap (r₁ r₂ : Range) : Range :=
  { begin := u64OfNat (RangeEnd r₁), length := u64OfNat (r₂.begin.val - RangeEnd r₁) }

private theorem mkGap_eq_of_vals {r₁ r₂ : Range} {e len : Std.U64}
    (he : e.val = RangeEnd r₁) (hlen : len.val = r₂.begin.val - RangeEnd r₁)
    (he_max : RangeEnd r₁ ≤ U64.max) :
    ({ begin := e, length := len } : Range) = mkGap r₁ r₂ := by
  unfold mkGap
  have h1 : e = u64OfNat (RangeEnd r₁) := by
    apply UScalar.eq_of_val_eq
    rw [u64OfNat_val_of_le _ he_max, he]
  have h2 : len = u64OfNat (r₂.begin.val - RangeEnd r₁) := by
    apply UScalar.eq_of_val_eq
    have hmax := u64_val_le_max r₂.begin
    rw [u64OfNat_val_of_le _ (by omega), hlen]
  simp [h1, h2]

private theorem mkGap_vals {r₁ r₂ : Range} (hv₁ : RangeValid r₁) (hlt : RangeEnd r₁ < r₂.begin.val) :
    (mkGap r₁ r₂).begin.val = RangeEnd r₁ ∧
    (mkGap r₁ r₂).length.val = r₂.begin.val - RangeEnd r₁ ∧
    RangeEnd (mkGap r₁ r₂) = r₂.begin.val ∧
    RangeValid (mkGap r₁ r₂) := by
  have hb_max := u64_val_le_max r₂.begin
  have h1 : (mkGap r₁ r₂).begin.val = RangeEnd r₁ := u64OfNat_val_of_le _ hv₁.2
  have h2 : (mkGap r₁ r₂).length.val = r₂.begin.val - RangeEnd r₁ :=
    u64OfNat_val_of_le _ (by omega)
  refine ⟨h1, h2, by unfold RangeEnd; omega, ?_⟩
  unfold RangeValid RangeEnd; omega

private def reqGaps : List Range → List Range
  | [] => []
  | [_] => []
  | r₁ :: r₂ :: rest => mkGap r₁ r₂ :: reqGaps (r₂ :: rest)

private theorem reqGaps_length (req : List Range) :
    (reqGaps req).length = req.length - 1 := by
  induction req with
  | nil => rfl
  | cons r₁ rest ih =>
    cases rest with
    | nil => rfl
    | cons r₂ tail =>
      simp only [reqGaps, List.length_cons] at ih ⊢
      omega

private theorem reqGaps_getElem (req : List Range) :
    ∀ (i : Nat) (hi : i < (reqGaps req).length),
      (reqGaps req)[i]'hi =
        mkGap (req[i]'(by rw [reqGaps_length] at hi; omega))
              (req[i + 1]'(by rw [reqGaps_length] at hi; omega)) := by
  induction req with
  | nil => intro i hi; simp [reqGaps] at hi
  | cons r₁ rest ih =>
    cases rest with
    | nil => intro i hi; simp [reqGaps] at hi
    | cons r₂ tail =>
      intro i hi
      cases i with
      | zero => rfl
      | succ i' =>
        simp only [reqGaps, List.getElem_cons_succ]
        exact ih i' (by simp [reqGaps] at hi; omega)

private theorem reqGaps_take_succ (req : List Range) :
    ∀ (i : Nat) (hi : i + 1 < req.length),
      reqGaps (req.take (i + 2)) =
        reqGaps (req.take (i + 1)) ++ [mkGap (req[i]'(by omega)) (req[i + 1]'hi)] := by
  induction req with
  | nil => intro i hi; simp at hi
  | cons r₁ rest ih =>
    intro i hi
    cases rest with
    | nil => simp at hi
    | cons r₂ tail =>
      cases i with
      | zero => simp [reqGaps]
      | succ i' =>
        simp only [List.take_succ_cons, reqGaps, List.getElem_cons_succ]
        simp only [List.length_cons] at hi
        have hih := ih i' (by simp only [List.length_cons]; omega)
        simp only [List.take_succ_cons] at hih
        rw [hih]
        rfl

private theorem reqGaps_pairwise_strict {req : List Range} (hreq : SortedCoalesced req) :
    (reqGaps req).Pairwise (fun a b => RangeEnd a < b.begin.val) := by
  rw [List.pairwise_iff_getElem]
  intro i j hi hj hlt
  rw [reqGaps_getElem req i hi, reqGaps_getElem req j hj]
  rw [reqGaps_length] at hi hj
  have hi_req : i < req.length := by omega
  have hj_req : j < req.length := by omega
  have hi1_req : i + 1 < req.length := by omega
  have hj1_req : j + 1 < req.length := by omega
  have hvi := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hi_req)
  have hvj := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hj_req)
  have hlti := sortedCoalesced_end_lt_begin_of_lt hreq hi_req hi1_req (Nat.lt_succ_self i)
  have hltj := sortedCoalesced_end_lt_begin_of_lt hreq hj_req hj1_req (Nat.lt_succ_self j)
  have hgi := mkGap_vals hvi hlti
  have hgj := mkGap_vals hvj hltj
  have hmid : (req[i + 1]'hi1_req).begin.val < RangeEnd (req[j]'hj_req) := by
    rcases Nat.eq_or_lt_of_le (show i + 1 ≤ j by omega) with heq | hlt'
    · subst heq
      have hv := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hj_req)
      unfold RangeEnd; unfold RangeValid at hv; omega
    · have hsep := sortedCoalesced_end_lt_begin_of_lt hreq hi1_req hj_req hlt'
      unfold RangeEnd at hsep ⊢; unfold RangeValid at hvj; omega
  rw [hgi.2.2.1, hgj.1]
  exact hmid

private theorem reqGaps_mem_props {req : List Range} (hreq : SortedCoalesced req)
    (hne : 0 < req.length) {g : Range} (hg : g ∈ reqGaps req) :
    RangeValid g ∧
    (req[0]'hne).begin.val < g.begin.val ∧
    RangeEnd g < RangeEnd (req[req.length - 1]'(by omega)) ∧
    InRangeList req (g.begin.val - 1) ∧
    InRangeList req (RangeEnd g) ∧
    (∀ addr, InRange g addr → ¬ InRangeList req addr) := by
  obtain ⟨i, hi, rfl⟩ := List.mem_iff_getElem.mp hg
  rw [reqGaps_getElem req i hi]
  rw [reqGaps_length] at hi
  have hi_req : i < req.length := by omega
  have hi1_req : i + 1 < req.length := by omega
  have hlast_req : req.length - 1 < req.length := by omega
  have hvi := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hi_req)
  have hvi1 := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hi1_req)
  have hlti := sortedCoalesced_end_lt_begin_of_lt hreq hi_req hi1_req (Nat.lt_succ_self i)
  have hgi := mkGap_vals hvi hlti
  have hlo : (req[0]'hne).begin.val < RangeEnd (req[i]'hi_req) := by
    have h0 := sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hreq)
      hne hi_req (Nat.zero_le i)
    unfold RangeEnd; unfold RangeValid at hvi; omega
  have hhi : (req[i + 1]'hi1_req).begin.val < RangeEnd (req[req.length - 1]'hlast_req) := by
    rcases Nat.eq_or_lt_of_le (show i + 1 ≤ req.length - 1 by omega) with heq | hlt'
    · have hget : req[i + 1]'hi1_req = req[req.length - 1]'hlast_req := by congr 1
      rw [← hget]; unfold RangeEnd; unfold RangeValid at hvi1; omega
    · have hsep := sortedCoalesced_end_lt_begin_of_lt hreq hi1_req hlast_req hlt'
      have hvlast := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hlast_req)
      unfold RangeEnd at hsep ⊢; unfold RangeValid at hvi1 hvlast; omega
  refine ⟨hgi.2.2.2, by rw [hgi.1]; exact hlo, by rw [hgi.2.2.1]; exact hhi, ?_, ?_, ?_⟩
  · rw [hgi.1]
    refine ⟨req[i]'hi_req, List.getElem_mem hi_req, ?_⟩
    unfold InRange RangeEnd; unfold RangeValid at hvi; omega
  · rw [hgi.2.2.1]
    refine ⟨req[i + 1]'hi1_req, List.getElem_mem hi1_req, ?_⟩
    unfold InRange RangeEnd; unfold RangeValid at hvi1; omega
  · intro addr haddr ⟨r, hr, hinr⟩
    obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hr
    unfold InRange at haddr hinr
    rw [hgi.1, hgi.2.2.1] at haddr
    by_cases hki : k ≤ i
    · rcases Nat.eq_or_lt_of_le hki with rfl | hlt'
      · omega
      · have hsep := sortedCoalesced_end_lt_begin_of_lt hreq hk hi_req hlt'
        unfold RangeEnd at haddr hsep hinr; unfold RangeValid at hvi; omega
    · have hge : i + 1 ≤ k := by omega
      have hb := sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hreq)
        hi1_req hk hge
      omega

private theorem reqGaps_two_mem_sep {req : List Range} (hreq : SortedCoalesced req)
    {g₁ g₂ : Range} (h₁ : g₁ ∈ reqGaps req) (h₂ : g₂ ∈ reqGaps req)
    (hlt : g₁.begin.val < g₂.begin.val) :
    RangeEnd g₁ < g₂.begin.val := by
  obtain ⟨i, hi, rfl⟩ := List.mem_iff_getElem.mp h₁
  obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp h₂
  have hp := List.pairwise_iff_getElem.mp (reqGaps_pairwise_strict hreq)
  rcases Nat.lt_trichotomy i j with hij | rfl | hji
  · exact hp i j hi hj hij
  · omega
  · have hrev := hp j i hj hi hji
    unfold RangeEnd at hrev; omega

private theorem reqGaps_nodup {req : List Range} (hreq : SortedCoalesced req) :
    (reqGaps req).Nodup := by
  have hp := reqGaps_pairwise_strict hreq
  refine hp.imp ?_
  intro a b hlt heq
  subst heq
  unfold RangeEnd at hlt; omega

private theorem build_goal_ranges_loop0_spec
    (req : Slice Range) (max_gaps : Std.Usize) (hreq : SortedCoalesced req.val)
    (hcap : req.val.length + 1 ≤ Usize.max) (hmg_cap : max_gaps.val < Usize.max)
    (_hne : 0 < req.val.length) :
    ∀ (fuel : Nat) (gaps_desc : alloc.vec.Vec Range) (i : Std.Usize) (full : List Range),
      i.val + 1 ≤ req.val.length →
      req.val.length - (i.val + 1) = fuel →
      full.Pairwise geDesc →
      List.Perm full (reqGaps (req.val.take (i.val + 1))) →
      gaps_desc.val = full.take max_gaps.val →
      ∃ res full_out, build_goal_ranges_loop0 req max_gaps gaps_desc i = ok res ∧
        full_out.Pairwise geDesc ∧
        List.Perm full_out (reqGaps req.val) ∧
        res.val = full_out.take max_gaps.val := by
  intro fuel
  induction fuel with
  | zero =>
    intro gaps_desc i full hi_le hfuel hp hperm htake_gd
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hnotlt : ¬ (i1 < Slice.len req) := by
      have := slice_len_val req; simp at hi1_val; scalar_tac
    have hbody : build_goal_ranges_loop0.body req max_gaps gaps_desc i = ok (.done gaps_desc) := by
      unfold build_goal_ranges_loop0.body
      simp only [hi1, bind_ok, hnotlt, ↓reduceIte]
    have htake : req.val.take (i.val + 1) = req.val := by
      have : i.val + 1 = req.val.length := by omega
      rw [this, List.take_length]
    rw [htake] at hperm
    refine ⟨gaps_desc, full, ?_, hp, hperm, htake_gd⟩
    unfold build_goal_ranges_loop0
    exact loop_done _ (gaps_desc, i) _ hbody
  | succ fuel ih =>
    intro gaps_desc i full hi_le hfuel hp hperm htake_gd
    obtain ⟨i1, hi1, hi1_val⟩ := usize_add_ok i 1#usize (by simp; omega)
    have hi1_eq : i1.val = i.val + 1 := by simp at hi1_val; exact hi1_val
    have hi1_lt : i1.val < req.val.length := by omega
    have hi_lt : i.val < req.val.length := by omega
    have hi1_lt_u : i1 < Slice.len req := by
      have := slice_len_val req; scalar_tac
    have hidx0 := slice_index_ok req i hi_lt
    have hidx1 := slice_index_ok req i1 hi1_lt
    set left := req.val[i.val]'hi_lt
    set right := req.val[i1.val]'hi1_lt
    have hv_left : RangeValid left := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hi_lt)
    obtain ⟨left_end, hleft_end, hleft_end_val⟩ := u64_add_ok left.begin left.length hv_left.2
    have hsep : RangeEnd left < right.begin.val := by
      have h := sortedCoalesced_end_lt_begin_of_lt hreq hi_lt hi1_lt (by omega)
      exact h
    have hlt_nat : left_end.val < right.begin.val := by unfold RangeEnd at hsep; omega
    have hlt_u : left_end < right.begin := by scalar_tac
    obtain ⟨glen, hglen, hglen_val⟩ := u64_sub_ok right.begin left_end (by omega)
    have hgap_eq : ({ begin := left_end, length := glen } : Range) = mkGap left right :=
      mkGap_eq_of_vals (by unfold RangeEnd; exact hleft_end_val) (by unfold RangeEnd; omega) hv_left.2
    obtain ⟨gd1, full1, hgd1, hfull1_perm, hfull1_pair, hgd1_take⟩ :=
      insert_gap_by_length_desc_spec gaps_desc { begin := left_end, length := glen } max_gaps full
        hmg_cap hp htake_gd
    have hbody : build_goal_ranges_loop0.body req max_gaps gaps_desc i = ok (.cont (gd1, i1)) := by
      unfold build_goal_ranges_loop0.body
      simp only [hi1, bind_ok, hi1_lt_u, ↓reduceIte, hidx0, hidx1, hleft_end, hlt_u, hglen, hgd1]
    have hperm' : List.Perm full1 (reqGaps (req.val.take (i1.val + 1))) := by
      rw [hi1_eq, reqGaps_take_succ req.val i.val (by omega)]
      have hmk : mkGap (req.val[i.val]'hi_lt) (req.val[i.val + 1]'(by omega)) = mkGap left right := by
        simp [left, right, hi1_eq]
      rw [hmk, ← hgap_eq]
      have h1 := hfull1_perm.trans (List.Perm.cons _ hperm)
      exact h1.trans (by
        have hc : List.Perm ({ begin := left_end, length := glen } :: reqGaps (req.val.take (i.val + 1)))
            (reqGaps (req.val.take (i.val + 1)) ++ [{ begin := left_end, length := glen }]) := by
          simpa using (List.perm_append_comm (l₁ := [{ begin := left_end, length := glen }])
            (l₂ := reqGaps (req.val.take (i.val + 1))))
        exact hc)
    obtain ⟨res, full_out, hres, hres_pair, hres_perm, hres_take⟩ :=
      ih gd1 i1 full1 (by omega) (by omega) hfull1_pair hperm' hgd1_take
    refine ⟨res, full_out, ?_, hres_pair, hres_perm, hres_take⟩
    unfold build_goal_ranges_loop0 at hres ⊢
    rw [loop_cont _ (gaps_desc, i) (gd1, i1) hbody]
    exact hres

private theorem build_goal_ranges_loop1_spec
    (gaps_desc : alloc.vec.Vec Range) (take_count : Std.Usize)
    (htake : take_count.val ≤ gaps_desc.val.length)
    (hcap : gaps_desc.val.length < Usize.max) :
    ∀ (fuel : Nat) (chosen : alloc.vec.Vec Range) (j : Std.Usize),
      j.val ≤ take_count.val →
      take_count.val - j.val = fuel →
      chosen.val.Pairwise (fun a b => a.begin.val ≤ b.begin.val) →
      List.Perm chosen.val (gaps_desc.val.take j.val) →
      ∃ res, build_goal_ranges_loop1 gaps_desc take_count chosen j = ok res ∧
        res.val.Pairwise (fun a b => a.begin.val ≤ b.begin.val) ∧
        List.Perm res.val (gaps_desc.val.take take_count.val) := by
  intro fuel
  induction fuel with
  | zero =>
    intro chosen j hj hfuel hp hperm
    have heq : j.val = take_count.val := by omega
    have hnotlt : ¬ (j < take_count) := by scalar_tac
    have hbody : build_goal_ranges_loop1.body gaps_desc take_count chosen j = ok (.done chosen) := by
      unfold build_goal_ranges_loop1.body; simp [hnotlt]
    rw [heq] at hperm
    refine ⟨chosen, ?_, hp, hperm⟩
    unfold build_goal_ranges_loop1; exact loop_done _ (chosen, j) _ hbody
  | succ fuel ih =>
    intro chosen j hj hfuel hp hperm
    have hlt_tc : j.val < take_count.val := by omega
    have hlt_gd : j.val < gaps_desc.val.length := by omega
    have hlt_u : j < take_count := by scalar_tac
    have hget := vec_index_ok gaps_desc j hlt_gd
    have hclen : chosen.val.length < Usize.max := by
      rw [hperm.length_eq, List.length_take_of_le (by omega)]; omega
    obtain ⟨ch1, hch1, hch1_perm, hch1_pair⟩ :=
      insert_by_begin_asc_spec chosen (gaps_desc.val[j.val]'hlt_gd) hclen hp
    obtain ⟨j1, hj1, hj1_val⟩ := usize_add_ok j 1#usize (by simp; omega)
    have hj1_eq : j1.val = j.val + 1 := by simp at hj1_val; exact hj1_val
    have hbody : build_goal_ranges_loop1.body gaps_desc take_count chosen j = ok (.cont (ch1, j1)) := by
      unfold build_goal_ranges_loop1.body
      simp only [hlt_u, ↓reduceIte, hget, bind_ok, hch1, hj1]
    have hperm' : List.Perm ch1.val (gaps_desc.val.take j1.val) := by
      rw [hj1_eq, List.take_add_one, List.getElem?_eq_getElem hlt_gd]
      have h1 := hch1_perm.trans (List.Perm.cons _ hperm)
      have h2 : List.Perm (gaps_desc.val[j.val]'hlt_gd :: gaps_desc.val.take j.val)
          (gaps_desc.val.take j.val ++ [gaps_desc.val[j.val]'hlt_gd]) := by
        simpa using (List.perm_append_comm (l₁ := [gaps_desc.val[j.val]'hlt_gd])
          (l₂ := gaps_desc.val.take j.val))
      simpa using h1.trans h2
    obtain ⟨res, hres, hres_pair, hres_perm⟩ :=
      ih ch1 j1 (by omega) (by omega) hch1_pair hperm'
    refine ⟨res, ?_, hres_pair, hres_perm⟩
    unfold build_goal_ranges_loop1 at hres ⊢
    rw [loop_cont _ (chosen, j) (ch1, j1) hbody]
    exact hres

private structure GoalBuildInv (req : List Range) (chosen : List Range)
    (r0_beg : Nat) (goal : List Range) (k : Nat) (hk : k < chosen.length) : Prop where
  hlen : goal.length = k + 1
  hsc : SortedCoalesced goal
  hends : ∀ g ∈ goal, InRangeList req g.begin.val ∧ InRangeList req (RangeEnd g - 1)
  hbound : ∀ g ∈ goal, RangeEnd g ≤ (chosen[k]'hk).begin.val
  hsum : sumLengths goal + sumLengths (chosen.take k) = (chosen[k]'hk).begin.val - r0_beg
  hbytes : ∀ addr, r0_beg ≤ addr → addr < (chosen[k]'hk).begin.val →
    (InRangeList goal addr ↔ ¬ InRangeList (chosen.take k) addr)

private theorem build_goal_ranges_loop2_spec
    (req : List Range) (chosen : alloc.vec.Vec Range)
    (hreq : SortedCoalesced req) (hne : 0 < req.length)
    (hch_ne : 0 < chosen.val.length)
    (hch_cap : chosen.val.length + 1 ≤ Usize.max)
    (hch_mem : ∀ g ∈ chosen.val, g ∈ reqGaps req)
    (hch_strict : chosen.val.Pairwise (fun a b => RangeEnd a < b.begin.val)) :
    ∀ (fuel : Nat) (goal : alloc.vec.Vec Range) (k : Std.Usize),
      (hk : k.val < chosen.val.length) →
      chosen.val.length - (k.val + 1) = fuel →
      GoalBuildInv req chosen.val (req[0]'hne).begin.val goal.val k.val hk →
      ∃ res, build_goal_ranges_loop2 chosen goal k = ok res ∧
        GoalBuildInv req chosen.val (req[0]'hne).begin.val res.val
          (chosen.val.length - 1) (by omega) := by
  intro fuel
  induction fuel with
  | zero =>
    intro goal k hk hfuel hinv
    have hkeq : k.val = chosen.val.length - 1 := by omega
    obtain ⟨i, hi, hi_val⟩ := usize_add_ok k 1#usize (by simp; omega)
    have hnotlt : ¬ (i < alloc.vec.Vec.len chosen) := by
      have := vec_len_val chosen; simp at hi_val; scalar_tac
    have hbody : build_goal_ranges_loop2.body chosen goal k = ok (.done goal) := by
      unfold build_goal_ranges_loop2.body
      simp only [hi, bind_ok, hnotlt, ↓reduceIte]
    refine ⟨goal, ?_, ?_⟩
    · unfold build_goal_ranges_loop2; exact loop_done _ (goal, k) _ hbody
    · simpa [hkeq] using hinv
  | succ fuel ih =>
    intro goal k hk hfuel hinv
    obtain ⟨i, hi, hi_val⟩ := usize_add_ok k 1#usize (by simp; omega)
    have hi_eq : i.val = k.val + 1 := by simp at hi_val; exact hi_val
    have hi_lt : i.val < chosen.val.length := by omega
    have hi_lt_u : i < alloc.vec.Vec.len chosen := by
      have := vec_len_val chosen; scalar_tac
    have hget0 := vec_index_ok chosen k hk
    have hget1 := vec_index_ok chosen i hi_lt
    set g_prev := chosen.val[k.val]'hk
    set g_next := chosen.val[i.val]'hi_lt
    have hp_prev := reqGaps_mem_props hreq hne (hch_mem g_prev (List.getElem_mem hk))
    have hp_next := reqGaps_mem_props hreq hne (hch_mem g_next (List.getElem_mem hi_lt))
    have hsep : RangeEnd g_prev < g_next.begin.val :=
      List.pairwise_iff_getElem.mp hch_strict k.val i.val hk hi_lt (by omega)
    obtain ⟨gpe, hgpe, hgpe_val⟩ := u64_add_ok g_prev.begin g_prev.length hp_prev.1.2
    obtain ⟨seg_len, hseg_len, hseg_len_val⟩ := u64_sub_ok g_next.begin gpe (by
      unfold RangeEnd at hsep; omega)
    let seg : Range := { begin := gpe, length := seg_len }
    have hpush_lt : goal.val.length < Usize.max := by rw [hinv.hlen]; omega
    obtain ⟨goal1, hgoal1, hgoal1_val⟩ := vec_push_ok goal seg hpush_lt
    have hbody : build_goal_ranges_loop2.body chosen goal k = ok (.cont (goal1, i)) := by
      unfold build_goal_ranges_loop2.body
      simp only [hi, bind_ok, hi_lt_u, ↓reduceIte, hget0, hget1, hgpe, hseg_len, hgoal1, seg]
    have hseg_val : RangeValid seg := by
      have := u64_val_le_max g_next.begin
      unfold RangeValid RangeEnd; dsimp [seg]; unfold RangeEnd at hsep; omega
    have hseg_beg : seg.begin.val = RangeEnd g_prev := by dsimp [seg]; unfold RangeEnd; omega
    have hseg_end : RangeEnd seg = g_next.begin.val := by
      unfold RangeEnd; dsimp [seg]; unfold RangeEnd at hsep; omega
    have hinv' : GoalBuildInv req chosen.val (req[0]'hne).begin.val goal1.val i.val hi_lt := by
      have htake_succ : chosen.val.take i.val = chosen.val.take k.val ++ [g_prev] := by
        rw [hi_eq, List.take_add_one, List.getElem?_eq_getElem hk]; rfl
      refine
        { hlen := by rw [hgoal1_val]; simp [hinv.hlen, hi_eq]
          hsc := by
            rw [hgoal1_val]
            have hsc_app : ∀ (rs : List Range) (x : Range),
                SortedCoalesced rs → RangeValid x →
                (∀ r ∈ rs, RangeEnd r < x.begin.val) → SortedCoalesced (rs ++ [x]) := by
              intro rs x hrs hx hlt_all
              induction rs with
              | nil => exact hx
              | cons r₁ rest ihr =>
                cases rest with
                | nil => exact ⟨hrs, hlt_all r₁ (by simp), hx⟩
                | cons r₂ tail =>
                  exact ⟨hrs.1, hrs.2.1, ihr hrs.2.2 (fun r hr => hlt_all r (by simp [hr]))⟩
            refine hsc_app goal.val seg hinv.hsc hseg_val ?_
            intro r hr
            have hle := hinv.hbound r hr
            change RangeEnd r ≤ g_prev.begin.val at hle
            have hvp := hp_prev.1
            unfold RangeValid RangeEnd at hvp
            unfold RangeEnd at hseg_beg
            omega
          hends := by
            intro g hg
            rw [hgoal1_val, List.mem_append, List.mem_singleton] at hg
            rcases hg with hg | rfl
            · exact hinv.hends g hg
            · rw [hseg_beg, hseg_end]
              exact ⟨hp_prev.2.2.2.2.1, hp_next.2.2.2.1⟩
          hbound := by
            intro g hg
            rw [hgoal1_val, List.mem_append, List.mem_singleton] at hg
            rcases hg with hg | rfl
            · have hle := hinv.hbound g hg
              change RangeEnd g ≤ g_prev.begin.val at hle
              change RangeEnd g ≤ g_next.begin.val
              unfold RangeEnd at hsep; omega
            · exact le_of_eq hseg_end
          hsum := by
            rw [hgoal1_val, htake_succ, sumLengths_append, sumLengths_append]
            simp only [sumLengths, Nat.add_zero]
            have hs := hinv.hsum
            change sumLengths goal.val + sumLengths (chosen.val.take k.val) =
              g_prev.begin.val - (req[0]'hne).begin.val at hs
            change sumLengths goal.val + seg.length.val +
              (sumLengths (chosen.val.take k.val) + g_prev.length.val) =
              g_next.begin.val - (req[0]'hne).begin.val
            have hlo_prev := hp_prev.2.1
            dsimp [seg]
            unfold RangeEnd at hsep
            omega
          hbytes := by
            intro addr hlo hhi
            change addr < g_next.begin.val at hhi
            have hmem_g : InRangeList goal1.val addr ↔ InRangeList goal.val addr ∨ InRange seg addr := by
              unfold InRangeList; rw [hgoal1_val]; simp only [List.mem_append, List.mem_singleton]
              constructor
              · rintro ⟨x, hx | rfl, ha⟩
                · exact Or.inl ⟨x, hx, ha⟩
                · exact Or.inr ha
              · rintro (⟨x, hx, ha⟩ | ha)
                · exact ⟨x, Or.inl hx, ha⟩
                · exact ⟨seg, Or.inr rfl, ha⟩
            have hmem_c : InRangeList (chosen.val.take i.val) addr ↔
                InRangeList (chosen.val.take k.val) addr ∨ InRange g_prev addr := by
              unfold InRangeList; rw [htake_succ]; simp only [List.mem_append, List.mem_singleton]
              constructor
              · rintro ⟨x, hx | rfl, ha⟩
                · exact Or.inl ⟨x, hx, ha⟩
                · exact Or.inr ha
              · rintro (⟨x, hx, ha⟩ | ha)
                · exact ⟨x, Or.inl hx, ha⟩
                · exact ⟨g_prev, Or.inr rfl, ha⟩
            rw [hmem_g, hmem_c]
            by_cases hlt_p : addr < g_prev.begin.val
            · have hnot_seg : ¬ InRange seg addr := by
                intro h; unfold InRange at h; unfold RangeEnd at hseg_beg; omega
              have hnot_gp : ¬ InRange g_prev addr := by
                intro h; unfold InRange at h; omega
              have hb := hinv.hbytes addr hlo hlt_p
              tauto
            · have hnot_goal : ¬ InRangeList goal.val addr := by
                rintro ⟨r, hr, haddr⟩
                have hle := hinv.hbound r hr
                change RangeEnd r ≤ g_prev.begin.val at hle
                unfold InRange at haddr; omega
              have hnot_prev_ch : ¬ InRangeList (chosen.val.take k.val) addr := by
                rintro ⟨c, hc, haddr⟩
                obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hc
                rw [List.getElem_take] at haddr
                have hlt_jk : j < k.val := by simp at hj; omega
                have hlt_c := List.pairwise_iff_getElem.mp hch_strict j k.val (by omega) hk hlt_jk
                change RangeEnd (chosen.val[j]'(by omega)) < g_prev.begin.val at hlt_c
                unfold InRange at haddr; omega
              by_cases hlt_pe : addr < RangeEnd g_prev
              · have hin_gp : InRange g_prev addr := ⟨by omega, hlt_pe⟩
                have hnot_seg : ¬ InRange seg addr := by
                  intro h; unfold InRange at h; omega
                tauto
              · have hin_seg : InRange seg addr := ⟨by omega, by omega⟩
                have hnot_gp : ¬ InRange g_prev addr := by
                  intro h; unfold InRange at h; omega
                tauto }
    obtain ⟨res, hres, hres_inv⟩ := ih goal1 i hi_lt (by omega) hinv'
    refine ⟨res, ?_, hres_inv⟩
    unfold build_goal_ranges_loop2 at hres ⊢
    rw [loop_cont _ (goal, k) (goal1, i) hbody]
    exact hres

-- Pure mathematical helpers for global optimality of `build_goal_ranges`

private def clipRange (lo hi : Nat) (r : Range) : Option Range :=
  let b := max r.begin.val lo
  let e := min (RangeEnd r) hi
  if b < e then some { begin := u64OfNat b, length := u64OfNat (e - b) } else none

private theorem clipRange_some_props {lo hi : Nat} {r c : Range}
    (hhi : hi ≤ U64.max) (h : clipRange lo hi r = some c) :
    c.begin.val = max r.begin.val lo ∧
    RangeEnd c = min (RangeEnd r) hi ∧
    RangeValid c ∧
    c.length.val ≤ r.length.val ∧
    lo ≤ c.begin.val ∧
    RangeEnd c ≤ hi ∧
    (∀ addr, InRange c addr ↔ InRange r addr ∧ lo ≤ addr ∧ addr < hi) := by
  unfold clipRange at h
  dsimp only at h
  by_cases hlt : max r.begin.val lo < min (RangeEnd r) hi
  · simp only [hlt, ↓reduceIte, Option.some.injEq] at h
    subst h
    have hb : (u64OfNat (max r.begin.val lo)).val = max r.begin.val lo :=
      u64OfNat_val_of_le _ (by omega)
    have hl : (u64OfNat (min (RangeEnd r) hi - max r.begin.val lo)).val =
        min (RangeEnd r) hi - max r.begin.val lo :=
      u64OfNat_val_of_le _ (by omega)
    have hend_c : RangeEnd
        ({ begin := u64OfNat (max r.begin.val lo),
           length := u64OfNat (min (RangeEnd r) hi - max r.begin.val lo) } : Range) =
        min (RangeEnd r) hi := by
      show (u64OfNat (max r.begin.val lo)).val +
        (u64OfNat (min (RangeEnd r) hi - max r.begin.val lo)).val = min (RangeEnd r) hi
      rw [hb, hl]; omega
    refine ⟨by dsimp; exact hb, hend_c,
      ⟨by dsimp; rw [hl]; omega, by rw [hend_c]; omega⟩,
      by dsimp; rw [hl]; unfold RangeEnd at hlt ⊢; omega,
      by dsimp; rw [hb]; omega, by rw [hend_c]; omega, ?_⟩
    intro addr
    unfold InRange RangeEnd at *
    dsimp; rw [hb, hl]; omega
  · simp only [hlt, ↓reduceIte] at h; cases h

private theorem filterMap_clipRange_sortedDisjoint {lo hi : Nat} (hhi : hi ≤ U64.max) :
    ∀ (rs : List Range), SortedDisjoint rs →
      SortedDisjoint (rs.filterMap (clipRange lo hi)) ∧
      (rs.filterMap (clipRange lo hi)).length ≤ rs.length ∧
      sumLengths (rs.filterMap (clipRange lo hi)) ≤ sumLengths rs := by
  intro rs
  induction rs with
  | nil => intro _; simp [sumLengths, SortedDisjoint]
  | cons r rest ih =>
    intro hsd
    have hrest_sd : SortedDisjoint rest := by
      cases rest with | nil => trivial | cons _ _ => exact hsd.2.2
    obtain ⟨ih_sd, ih_len, ih_sum⟩ := ih hrest_sd
    simp only [List.filterMap_cons]
    cases hc : clipRange lo hi r with
    | none =>
      refine ⟨ih_sd, by simp; omega, by simp [sumLengths]; omega⟩
    | some c =>
      have hp := clipRange_some_props hhi hc
      refine ⟨?_, by simp; omega, by simp [sumLengths]; omega⟩
      cases hfm : rest.filterMap (clipRange lo hi) with
      | nil => exact hp.2.2.1
      | cons c₂ tail =>
        rw [hfm] at ih_sd
        have hc₂_mem : c₂ ∈ rest.filterMap (clipRange lo hi) := by rw [hfm]; simp
        obtain ⟨r₂, hr₂_mem, hr₂_clip⟩ := List.mem_filterMap.mp hc₂_mem
        have hp₂ := clipRange_some_props hhi hr₂_clip
        have hsep := sortedDisjoint_head_le_all hsd r₂ hr₂_mem
        refine ⟨hp.2.2.1, ?_, ih_sd⟩
        omega

private def nonEmptyGaps : List Range → List Range
  | [] => []
  | [_] => []
  | r₁ :: r₂ :: rest =>
      if RangeEnd r₁ < r₂.begin.val
      then mkGap r₁ r₂ :: nonEmptyGaps (r₂ :: rest)
      else nonEmptyGaps (r₂ :: rest)

private theorem nonEmptyGaps_length_le (ts : List Range) :
    (nonEmptyGaps ts).length ≤ ts.length - 1 := by
  induction ts with
  | nil => simp [nonEmptyGaps]
  | cons r₁ rest ih =>
    cases rest with
    | nil => simp [nonEmptyGaps]
    | cons r₂ tail =>
      simp only [nonEmptyGaps, List.length_cons] at ih ⊢
      split_ifs <;> simp <;> omega

private theorem nonEmptyGaps_telescoping :
    ∀ (ts : List Range) (hne : 0 < ts.length),
      SortedDisjoint ts →
      sumLengths ts + sumLengths (nonEmptyGaps ts) =
        RangeEnd (ts[ts.length - 1]'(by omega)) - (ts[0]'hne).begin.val := by
  intro ts
  induction ts with
  | nil => intro hne; simp at hne
  | cons r₁ rest ih =>
    intro _ hsd
    cases rest with
    | nil =>
      simp [nonEmptyGaps, sumLengths, RangeEnd]
    | cons r₂ tail =>
      have hih := ih (by simp) hsd.2.2
      have hlast_eq : (r₁ :: r₂ :: tail)[(r₁ :: r₂ :: tail).length - 1]'(by simp) =
          (r₂ :: tail)[(r₂ :: tail).length - 1]'(by simp) := by
        simp
      rw [hlast_eq]
      simp only [List.getElem_cons_zero] at hih ⊢
      have hle_end : r₂.begin.val ≤ RangeEnd ((r₂ :: tail)[(r₂ :: tail).length - 1]'(by simp)) := by
        have h0 := sortedDisjoint_begin_le_begin_of_le hsd.2.2 (i := 0) (j := (r₂ :: tail).length - 1)
          (by simp) (by simp) (Nat.zero_le _)
        have hvlast := sortedDisjoint_allRangesValid hsd.2.2 _ (List.getElem_mem (show (r₂ :: tail).length - 1 < (r₂ :: tail).length by simp))
        simp only [List.getElem_cons_zero] at h0
        unfold RangeEnd; unfold RangeValid at hvlast; omega
      simp only [nonEmptyGaps, sumLengths] at hih ⊢
      by_cases hlt : RangeEnd r₁ < r₂.begin.val
      · simp only [hlt, ↓reduceIte, sumLengths]
        have hmg := mkGap_vals hsd.1 hlt
        rw [hmg.2.1]
        unfold RangeEnd at hih hlt hle_end ⊢
        omega
      · simp only [hlt, ↓reduceIte]
        have hle := hsd.2.1
        unfold RangeEnd at hih hlt hle hle_end ⊢
        omega

private theorem find_gap_containing {req : List Range} (hreq : SortedCoalesced req)
    (hne : 0 < req.length) (a b : Nat)
    (hlo : (req[0]'hne).begin.val ≤ a)
    (hlt : a < b)
    (hhi : b ≤ RangeEnd (req[req.length - 1]'(by omega)))
    (hdisj : ∀ addr, a ≤ addr → addr < b → ¬ InRangeList req addr) :
    ∃ p : Nat, ∃ hp : p + 1 < req.length,
      RangeEnd (req[p]'(by omega)) ≤ a ∧ b ≤ (req[p + 1]'hp).begin.val := by
  -- Find the first index `q` such that `a < RangeEnd req[q]`.
  have hex : ∃ q : Nat, ∃ hq : q < req.length, a < RangeEnd (req[q]'hq) :=
    ⟨req.length - 1, by omega, by omega⟩
  classical
  let q := Nat.find hex
  have hq_spec : ∃ hq : q < req.length, a < RangeEnd (req[q]'hq) := Nat.find_spec hex
  rcases hq_spec with ⟨hq_lt, hq_end⟩
  have hq_pos : 0 < q := by
    by_contra h0
    have hq0 : q = 0 := by omega
    have hq_end0 : a < RangeEnd (req[0]'hne) := by simpa [hq0] using hq_end
    exact hdisj a (le_refl _) hlt ⟨req[0]'hne, List.getElem_mem hne, hlo, hq_end0⟩
  have hprev : RangeEnd (req[q - 1]'(by omega)) ≤ a := by
    by_contra hlt_prev
    exact Nat.find_min hex (show q - 1 < q by omega) ⟨by omega, by omega⟩
  have hq_beg : b ≤ (req[q]'hq_lt).begin.val := by
    by_contra hlt_b
    by_cases ha_le : (req[q]'hq_lt).begin.val ≤ a
    · exact hdisj a (le_refl _) hlt ⟨req[q]'hq_lt, List.getElem_mem hq_lt, ha_le, hq_end⟩
    · have hvq := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem hq_lt)
      exact hdisj (req[q]'hq_lt).begin.val (by omega) (by omega)
        ⟨req[q]'hq_lt, List.getElem_mem hq_lt, le_refl _, by unfold RangeEnd; unfold RangeValid at hvq; omega⟩
  refine ⟨q - 1, by omega, hprev, ?_⟩
  have hidx_eq : q - 1 + 1 = q := by omega
  simpa [hidx_eq] using hq_beg

private theorem sublist_drop_cons {α : Type _} {l sub : List α} {start p : Nat}
    (hsp : start ≤ p) (hp : p < l.length)
    (hsub : List.Sublist sub (l.drop (p + 1))) :
    List.Sublist ((l[p]'hp) :: sub) (l.drop start) := by
  have hsplit : l.drop start = (l.drop start).take (p - start) ++ l[p]'hp :: l.drop (p + 1) := by
    apply List.ext_getElem
    · simp; omega
    · intro k hk1 hk2
      have htlen : ((l.drop start).take (p - start)).length = p - start := by simp; omega
      by_cases hlt : k < p - start
      · rw [List.getElem_append_left (by omega), List.getElem_take, List.getElem_drop]
      · have hk_ge : (List.take (p - start) (List.drop start l)).length ≤ k := by omega
        rw [List.getElem_append_right hk_ge]
        by_cases hkeq : k = p - start
        · have h0 : k - (List.take (p - start) (List.drop start l)).length = 0 := by omega
          simp only [h0, List.getElem_cons_zero, List.getElem_drop]
          congr 1; omega
        · have hs : k - (List.take (p - start) (List.drop start l)).length = (k - (p - start) - 1) + 1 := by
            omega
          simp only [hs, List.getElem_cons_succ, List.getElem_drop]
          congr 1; omega
  rw [hsplit]
  have h1 : List.Sublist (l[p]'hp :: sub) (l[p]'hp :: l.drop (p + 1)) :=
    List.Sublist.cons_cons _ hsub
  exact List.Sublist.trans h1 (List.sublist_append_right _ _)

private theorem nonEmptyGaps_dominated_by_sublist
    {req : List Range} (hreq : SortedCoalesced req) (hne : 0 < req.length) :
    ∀ (ts : List Range) (start : Nat),
      SortedDisjoint ts →
      (∀ t ∈ ts, ∃ addr, InRange t addr ∧ InRangeList req addr) →
      (∀ t ∈ ts, (req[0]'hne).begin.val ≤ t.begin.val ∧
        RangeEnd t ≤ RangeEnd (req[req.length - 1]'(by omega))) →
      (∀ g ∈ nonEmptyGaps ts, ∀ addr, InRange g addr → ¬ InRangeList req addr) →
      (∀ t ∈ ts, ∀ addr, InRange t addr → InRangeList req addr →
        ∀ k (hk : k < req.length), InRange (req[k]'hk) addr → start ≤ k) →
      ∃ sub : List Range,
        List.Sublist sub ((reqGaps req).drop start) ∧
        sub.length = (nonEmptyGaps ts).length ∧
        sumLengths (nonEmptyGaps ts) ≤ sumLengths sub := by
  intro ts
  induction ts with
  | nil =>
    intro start _ _ _ _ _
    exact ⟨[], List.nil_sublist _, rfl, Nat.zero_le _⟩
  | cons t₁ rest ih =>
    intro start hsd hne_req hbounds hdisj hstart
    cases rest with
    | nil =>
      exact ⟨[], List.nil_sublist _, rfl, Nat.zero_le _⟩
    | cons t₂ tail =>
      have hrest_sd := hsd.2.2
      have hrest_ne : ∀ t ∈ t₂ :: tail, ∃ addr, InRange t addr ∧ InRangeList req addr :=
        fun t ht => hne_req t (List.mem_cons_of_mem _ ht)
      have hrest_bounds : ∀ t ∈ t₂ :: tail, (req[0]'hne).begin.val ≤ t.begin.val ∧
          RangeEnd t ≤ RangeEnd (req[req.length - 1]'(by omega)) :=
        fun t ht => hbounds t (List.mem_cons_of_mem _ ht)
      simp only [nonEmptyGaps]
      by_cases hlt : RangeEnd t₁ < t₂.begin.val
      · simp only [hlt, ↓reduceIte]
        have hdisj_g : ∀ addr, RangeEnd t₁ ≤ addr → addr < t₂.begin.val → ¬ InRangeList req addr := by
          intro addr h1 h2
          have hg_mem : mkGap t₁ t₂ ∈ nonEmptyGaps (t₁ :: t₂ :: tail) := by
            simp [nonEmptyGaps, hlt]
          have hmg := mkGap_vals hsd.1 hlt
          exact hdisj (mkGap t₁ t₂) hg_mem addr ⟨by omega, by omega⟩
        have hb₁ := hbounds t₁ (by simp)
        have hb₂ := hbounds t₂ (by simp)
        have hv₁ := hsd.1
        obtain ⟨p, hp, hp_lo, hp_hi⟩ :=
          find_gap_containing hreq hne (RangeEnd t₁) t₂.begin.val
            (by unfold RangeEnd; unfold RangeValid at hv₁; omega) hlt
            (by have hv₂ := sortedDisjoint_allRangesValid hrest_sd t₂ (by simp)
                unfold RangeEnd at hb₂ ⊢; unfold RangeValid at hv₂; omega)
            hdisj_g
        have hstart_le_p : start ≤ p := by
          obtain ⟨a₁, ha₁_t₁, r₁, hr₁_mem, ha₁_r₁⟩ := hne_req t₁ (by simp)
          obtain ⟨k₁, hk₁, rfl⟩ := List.mem_iff_getElem.mp hr₁_mem
          have hs_k₁ := hstart t₁ (by simp) a₁ ha₁_t₁ ⟨_, List.getElem_mem hk₁, ha₁_r₁⟩ k₁ hk₁ ha₁_r₁
          have hk₁_le_p : k₁ ≤ p := by
            by_contra hgt_p
            have hge : p + 1 ≤ k₁ := by omega
            have hbeg := sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hreq)
              hp hk₁ hge
            unfold InRange at ha₁_t₁ ha₁_r₁
            omega
          omega
        have hrest_disj : ∀ g ∈ nonEmptyGaps (t₂ :: tail), ∀ addr, InRange g addr → ¬ InRangeList req addr := by
          intro g hg
          exact hdisj g (by simp [nonEmptyGaps, hlt, hg])
        have hrest_start : ∀ t ∈ t₂ :: tail, ∀ addr, InRange t addr → InRangeList req addr →
            ∀ k (hk : k < req.length), InRange (req[k]'hk) addr → p + 1 ≤ k := by
          intro t ht addr hat _ k hk hak
          have ht_ge : t₂.begin.val ≤ t.begin.val := by
            simp only [List.mem_cons] at ht
            rcases ht with rfl | ht_tail
            · exact le_refl _
            · have := sortedDisjoint_head_le_all hrest_sd t ht_tail
              unfold RangeEnd at this; omega
          by_contra hle_p
          have hkp : k ≤ p := by omega
          have hend_le : RangeEnd (req[k]'hk) ≤ RangeEnd (req[p]'(by omega)) := by
            rcases Nat.eq_or_lt_of_le hkp with rfl | hlt'
            · exact le_refl _
            · have hsep := sortedCoalesced_end_lt_begin_of_lt hreq hk (by omega) hlt'
              unfold RangeEnd at hsep ⊢; omega
          unfold InRange at hat hak
          omega
        obtain ⟨sub', hsub', hlen', hsum'⟩ :=
          ih (p + 1) hrest_sd hrest_ne hrest_bounds hrest_disj hrest_start
        have hp_gaps : p < (reqGaps req).length := by rw [reqGaps_length]; omega
        refine ⟨(reqGaps req)[p]'hp_gaps :: sub', sublist_drop_cons hstart_le_p hp_gaps hsub',
          by simp [hlen'], ?_⟩
        simp only [sumLengths]
        rw [reqGaps_getElem req p hp_gaps]
        have hmg_t := mkGap_vals hsd.1 hlt
        have hvp := sortedCoalesced_allRangesValid hreq _ (List.getElem_mem (show p < req.length by omega))
        have hlt_p := sortedCoalesced_end_lt_begin_of_lt hreq (by omega) hp (Nat.lt_succ_self p)
        have hmg_p := mkGap_vals hvp hlt_p
        omega
      · simp only [hlt, ↓reduceIte]
        have hrest_disj : ∀ g ∈ nonEmptyGaps (t₂ :: tail), ∀ addr, InRange g addr → ¬ InRangeList req addr := by
          intro g hg
          exact hdisj g (by simp [nonEmptyGaps, hlt, hg])
        have hrest_start : ∀ t ∈ t₂ :: tail, ∀ addr, InRange t addr → InRangeList req addr →
            ∀ k (hk : k < req.length), InRange (req[k]'hk) addr → start ≤ k :=
          fun t ht => hstart t (List.mem_cons_of_mem _ ht)
        exact ih start hrest_sd hrest_ne hrest_bounds hrest_disj hrest_start

private instance (r : Range) (req : List Range) : Decidable (∃ rr ∈ req, RangesOverlap r rr) :=
  inferInstance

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
  unfold build_goal_ranges
  rw [slice_is_empty_ok, bind_ok]
  by_cases hempty : coalesced_required.val.length = 0
  · simp only [hempty, decide_true, ↓reduceIte]
    have hnil : coalesced_required.val = [] := List.eq_nil_of_length_eq_zero hempty
    refine ⟨alloc.vec.Vec.new Range, rfl, ?_, ?_, ?_, ?_, ?_, ?_⟩
    · rw [vec_new_val]; trivial
    · rw [vec_new_val]; simp
    · intro addr ⟨r, hr, _⟩; rw [hnil] at hr; cases hr
    · intro g hg; rw [vec_new_val] at hg; cases hg
    · right; intro addr ⟨g, hg, _⟩; rw [vec_new_val] at hg; cases hg
    · intro other _ _ _; rw [vec_new_val]; simp [sumLengths]
  · simp only [hempty, decide_false, Bool.false_eq_true, ↓reduceIte]
    have hne : 0 < coalesced_required.val.length := by omega
    have hKne0 : K ≠ 0#usize := by
      intro h0; have := congrArg UScalar.val h0; simp at this; omega
    simp only [hKne0, ↓reduceIte]
    by_cases hleK : Slice.len coalesced_required <= K
    · simp only [hleK, ↓reduceIte]
      have hleK_nat : coalesced_required.val.length ≤ K.val := by
        have := slice_len_val coalesced_required; scalar_tac
      obtain ⟨v, hv, hv_val⟩ := clone_slice_spec coalesced_required
      refine ⟨v, hv, by rw [hv_val]; exact hreq, by rw [hv_val]; exact hleK_nat,
        by rw [hv_val]; exact fun _ h => h, ?_, Or.inr (by rw [hv_val]; exact fun _ h => h), ?_⟩
      · intro g hg
        rw [hv_val] at hg
        have hvg := sortedCoalesced_allRangesValid hreq g hg
        exact ⟨⟨g, hg, le_refl _, by unfold RangeEnd; unfold RangeValid at hvg; omega⟩,
               ⟨g, hg, by unfold RangeEnd; unfold RangeValid at hvg; omega,
                       by unfold RangeEnd; unfold RangeValid at hvg; omega⟩⟩
      · intro other hsd _ hcov
        rw [hv_val]
        exact sumLengths_le_of_covered (sortedCoalesced_to_sortedDisjoint hreq) hsd hcov
    · simp only [hleK, ↓reduceIte]
      have hgtK : K.val < coalesced_required.val.length := by
        have := slice_len_val coalesced_required; scalar_tac
      obtain ⟨max_gaps, hmg, hmg_val⟩ := usize_sub_ok K 1#usize (by simp; omega)
      rw [hmg, bind_ok]
      have hmg_eq : max_gaps.val = K.val - 1 := by simp at hmg_val; exact hmg_val
      have hperm0 : List.Perm ([] : List Range)
          (reqGaps (coalesced_required.val.take 1)) := by
        cases hlist : coalesced_required.val with
        | nil => rw [hlist] at hne; simp at hne
        | cons r₁ rest => simp [reqGaps]
      obtain ⟨gaps_desc, full_gaps, hgd, hfull_pair, hfull_perm, hgd_take⟩ :=
        build_goal_ranges_loop0_spec coalesced_required max_gaps hreq hcap (by omega) hne
          (coalesced_required.val.length - 1) (alloc.vec.Vec.new Range) 0#usize []
          (by simp; omega) (by simp) List.Pairwise.nil hperm0
          (by rw [vec_new_val]; simp)
      rw [hgd, bind_ok]
      have hfull_len : full_gaps.length = coalesced_required.val.length - 1 := by
        rw [hfull_perm.length_eq, reqGaps_length]
      have hgd_len : gaps_desc.val.length = max_gaps.val := by
        rw [hgd_take, List.length_take_of_le (by omega)]
      have hnot_mg_lt_gd : ¬ (max_gaps < alloc.vec.Vec.len gaps_desc) := by
        have := vec_len_val gaps_desc; scalar_tac
      simp only [hnot_mg_lt_gd, ↓reduceIte, bind_ok]
      have htc_eq : alloc.vec.Vec.len gaps_desc = max_gaps := by
        apply UScalar.eq_of_val_eq
        have := vec_len_val gaps_desc; omega
      rw [htc_eq]
      obtain ⟨chosen, hch, hch_pair, hch_perm_gd⟩ :=
        build_goal_ranges_loop1_spec gaps_desc max_gaps (by omega) (by omega)
          max_gaps.val (alloc.vec.Vec.new Range) 0#usize (by simp) (by simp)
          (by rw [vec_new_val]; exact List.Pairwise.nil) (by rw [vec_new_val]; simp)
      have hch_perm : List.Perm chosen.val (full_gaps.take max_gaps.val) := by
        simpa [hgd_take, List.take_take, Nat.min_self] using hch_perm_gd
      rw [hch, bind_ok]
      set r0 := coalesced_required.val[0]'hne
      have hr0_idx : Slice.index_usize coalesced_required 0#usize = ok r0 := by
        simpa [r0] using slice_index_ok coalesced_required 0#usize hne
      rw [hr0_idx, bind_ok]
      have hlen_val := slice_len_val coalesced_required
      obtain ⟨last_idx, hli, hli_val⟩ :=
        usize_sub_ok (Slice.len coalesced_required) 1#usize (by simp; omega)
      rw [hli, bind_ok]
      have hli_eq : last_idx.val = coalesced_required.val.length - 1 := by simp at hli_val; omega
      have hli_lt : last_idx.val < coalesced_required.val.length := by omega
      have hrlast_idx := slice_index_ok coalesced_required last_idx hli_lt
      rw [hrlast_idx, bind_ok]
      set rlast := coalesced_required.val[last_idx.val]'hli_lt
      have hv_r0 := sortedCoalesced_allRangesValid hreq r0 (List.getElem_mem hne)
      have hv_rlast := sortedCoalesced_allRangesValid hreq rlast (List.getElem_mem hli_lt)
      obtain ⟨last_end, hle_ok, hle_val⟩ := u64_add_ok rlast.begin rlast.length hv_rlast.2
      rw [hle_ok, bind_ok]
      have hch_len : chosen.val.length = K.val - 1 := by
        rw [hch_perm.length_eq, List.length_take_of_le (by omega), hmg_eq]
      have hspan_gt : r0.begin.val < last_end.val := by
        have h0 := sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hreq)
          hne hli_lt (Nat.zero_le _)
        change r0.begin.val ≤ rlast.begin.val at h0
        unfold RangeValid RangeEnd at hv_rlast; omega
      -- Shared optimality helper: once `sumLengths goal + sumLengths chosen = last_end - r0.begin`,
      -- `goal` is globally optimal over all valid `other` with `other.length ≤ K` covering `req`.
      have hopt : ∀ (goal_l : List Range),
          sumLengths goal_l + sumLengths chosen.val = last_end.val - r0.begin.val →
          ∀ other : List Range,
            SortedDisjoint other →
            other.length ≤ K.val →
            (∀ addr, InRangeList coalesced_required.val addr → InRangeList other addr) →
            sumLengths goal_l ≤ sumLengths other := by
        intro goal_l hgoal_sum other hother_sd hother_len hother_cov
        let clipped := other.filterMap (clipRange r0.begin.val last_end.val)
        have hcl := filterMap_clipRange_sortedDisjoint (lo := r0.begin.val) (hi := last_end.val)
          (by have := u64_val_le_max last_end; exact this) other hother_sd
        let trimmed := clipped.filter (fun r => decide (∃ rr ∈ coalesced_required.val, RangesOverlap r rr))
        have htrim_sub : List.Sublist trimmed clipped := List.filter_sublist
        have htrim_sd : SortedDisjoint trimmed := sortedDisjoint_sublist hcl.1 htrim_sub
        have htrim_len : trimmed.length ≤ K.val :=
          le_trans (le_trans htrim_sub.length_le hcl.2.1) hother_len
        have htrim_sum : sumLengths trimmed ≤ sumLengths other := by
          have hsub_sum : ∀ {a b : List Range}, List.Sublist a b → sumLengths a ≤ sumLengths b := by
            intro a b hs; induction hs with
            | slnil => exact le_refl _
            | cons _ _ ih => simp [sumLengths]; omega
            | cons_cons _ _ ih => simp [sumLengths]; omega
          exact le_trans (hsub_sum htrim_sub) hcl.2.2
        have hreq_in_span : ∀ addr, InRangeList coalesced_required.val addr →
            r0.begin.val ≤ addr ∧ addr < last_end.val := by
          rintro addr ⟨rr, hrr, haddr⟩
          obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hrr
          have hb := sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hreq)
            hne hk (Nat.zero_le k)
          change r0.begin.val ≤ (coalesced_required.val[k]'hk).begin.val at hb
          have he : RangeEnd (coalesced_required.val[k]'hk) ≤ last_end.val := by
            rcases Nat.eq_or_lt_of_le (show k ≤ last_idx.val by omega) with rfl | hlt'
            · change RangeEnd rlast ≤ last_end.val; unfold RangeEnd; omega
            · have hsep := sortedCoalesced_end_lt_begin_of_lt hreq hk hli_lt hlt'
              change RangeEnd (coalesced_required.val[k]'hk) < rlast.begin.val at hsep
              unfold RangeEnd at hsep ⊢; omega
          unfold InRange at haddr; omega
        have htrim_cov : ∀ addr, InRangeList coalesced_required.val addr → InRangeList trimmed addr := by
          intro addr haddr_req
          have hsp := hreq_in_span addr haddr_req
          obtain ⟨o, ho_mem, ho_addr⟩ := hother_cov addr haddr_req
          have hclip_eq : ∃ c, clipRange r0.begin.val last_end.val o = some c ∧ InRange c addr := by
            have hlt_be : max o.begin.val r0.begin.val < min (RangeEnd o) last_end.val := by
              unfold InRange at ho_addr; omega
            have hce : clipRange r0.begin.val last_end.val o =
                some { begin := u64OfNat (max o.begin.val r0.begin.val),
                       length := u64OfNat (min (RangeEnd o) last_end.val - max o.begin.val r0.begin.val) } := by
              unfold clipRange; dsimp only; simp only [hlt_be, ↓reduceIte]
            have hp := clipRange_some_props (u64_val_le_max last_end) hce
            exact ⟨_, hce, (hp.2.2.2.2.2.2 addr).mpr ⟨ho_addr, hsp.1, hsp.2⟩⟩
          obtain ⟨c, hc_eq, hc_addr⟩ := hclip_eq
          have hc_clip : c ∈ clipped := List.mem_filterMap.mpr ⟨o, ho_mem, hc_eq⟩
          rcases haddr_req with ⟨rr, hrr_mem, hrr_addr⟩
          have hov : RangesOverlap c rr := inRange_overlap hc_addr hrr_addr
          have hc_trim : c ∈ trimmed := List.mem_filter.mpr ⟨hc_clip, by simp; exact ⟨rr, hrr_mem, hov⟩⟩
          exact ⟨c, hc_trim, hc_addr⟩
        have htrim_bounds : ∀ t ∈ trimmed, r0.begin.val ≤ t.begin.val ∧ RangeEnd t ≤ last_end.val := by
          intro t ht
          have ht_cl := (List.mem_filter.mp ht).1
          obtain ⟨o, _, hco⟩ := List.mem_filterMap.mp ht_cl
          have hp := clipRange_some_props (by exact u64_val_le_max last_end) hco
          exact ⟨hp.2.2.2.2.1, hp.2.2.2.2.2.1⟩
        have htrim_ne : 0 < trimmed.length := by
          have hin_r0 : InRangeList coalesced_required.val r0.begin.val :=
            ⟨r0, List.getElem_mem hne, le_refl _, by unfold RangeEnd; unfold RangeValid at hv_r0; omega⟩
          obtain ⟨t, ht, _⟩ := htrim_cov _ hin_r0
          cases htl : trimmed with
          | nil => rw [htl] at ht; cases ht
          | cons _ _ => simp
        have htrim_beg : (trimmed[0]'htrim_ne).begin.val = r0.begin.val := by
          have hin_r0 : InRangeList coalesced_required.val r0.begin.val :=
            ⟨r0, List.getElem_mem hne, le_refl _, by unfold RangeEnd; unfold RangeValid at hv_r0; omega⟩
          obtain ⟨t, ht, ht_addr⟩ := htrim_cov _ hin_r0
          obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp ht
          have hle1 := sortedDisjoint_begin_le_begin_of_le htrim_sd htrim_ne hj (Nat.zero_le j)
          have hge1 := (htrim_bounds _ (List.getElem_mem htrim_ne)).1
          have := ht_addr.1
          omega
        have htrim_end : RangeEnd (trimmed[trimmed.length - 1]'(by omega)) = last_end.val := by
          have hin_last : InRangeList coalesced_required.val (last_end.val - 1) :=
            ⟨rlast, List.getElem_mem hli_lt, by unfold RangeValid at hv_rlast; omega,
              by unfold RangeEnd; unfold RangeValid at hv_rlast; omega⟩
          obtain ⟨t, ht, ht_addr⟩ := htrim_cov _ hin_last
          obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp ht
          have hle1 : RangeEnd (trimmed[j]'hj) ≤ RangeEnd (trimmed[trimmed.length - 1]'(by omega)) := by
            rcases Nat.eq_or_lt_of_le (show j ≤ trimmed.length - 1 by omega) with rfl | hlt'
            · exact le_refl _
            · have hsep := sortedDisjoint_end_le_begin_of_lt htrim_sd hj (by omega) hlt'
              unfold RangeEnd at hsep ⊢; omega
          have hge1 := (htrim_bounds _ (List.getElem_mem (show trimmed.length - 1 < trimmed.length by omega))).2
          have := ht_addr.2
          omega
        have htele := nonEmptyGaps_telescoping trimmed htrim_ne htrim_sd
        rw [htrim_beg, htrim_end] at htele
        have htrim_hits_req : ∀ t ∈ trimmed, ∃ addr, InRange t addr ∧ InRangeList coalesced_required.val addr := by
          intro t ht
          have hflt := (List.mem_filter.mp ht).2
          simp only [decide_eq_true_eq] at hflt
          rcases hflt with ⟨rr, hrr_mem, hov⟩
          refine ⟨max t.begin.val rr.begin.val, ?_, rr, hrr_mem, ?_⟩
          · unfold InRange RangeEnd; unfold RangesOverlap RangeEnd at hov; omega
          · unfold InRange RangeEnd; unfold RangesOverlap RangeEnd at hov; omega
        have htrim_gaps_disj : ∀ g ∈ nonEmptyGaps trimmed, ∀ addr, InRange g addr →
            ¬ InRangeList coalesced_required.val addr := by
          have hgen : ∀ (ts : List Range), SortedDisjoint ts →
              ∀ g ∈ nonEmptyGaps ts, ∀ addr, InRange g addr → ¬ InRangeList ts addr := by
            intro ts; induction ts with
            | nil => intro _ g hg; cases hg
            | cons x rest ihx =>
              intro hsd' g hg addr haddr ⟨y, hy, hy_addr⟩
              cases rest with
              | nil => cases hg
              | cons y₂ tail =>
                simp only [nonEmptyGaps] at hg
                by_cases hlt' : RangeEnd x < y₂.begin.val
                · simp only [hlt', ↓reduceIte, List.mem_cons] at hg
                  rcases hg with rfl | hg_rest
                  · have hmg := mkGap_vals hsd'.1 hlt'
                    simp only [List.mem_cons] at hy
                    rcases hy with rfl | hy_rest
                    · unfold InRange at haddr hy_addr; omega
                    · have hge_y : y₂.begin.val ≤ y.begin.val := by
                        rcases hy_rest with rfl | hy_t
                        · exact le_refl _
                        · have := sortedDisjoint_head_le_all hsd'.2.2 y hy_t
                          unfold RangeEnd at this; omega
                      unfold InRange at haddr hy_addr; omega
                  · simp only [List.mem_cons] at hy
                    rcases hy with rfl | hy_rest
                    · have hsub_lo : ∀ g' ∈ nonEmptyGaps (y₂ :: tail), y₂.begin.val ≤ g'.begin.val := by
                        clear ihx hg_rest hy_addr haddr hlt'
                        have hgen2 : ∀ (ls : List Range), SortedDisjoint ls →
                            ∀ g' ∈ nonEmptyGaps ls, ∀ hne' : 0 < ls.length,
                              (ls[0]'hne').begin.val ≤ g'.begin.val := by
                          intro ls; induction ls with
                          | nil => intro _ g' hg'; cases hg'
                          | cons a rs iha =>
                            intro hsd'' g' hg' _
                            cases rs with
                            | nil => cases hg'
                            | cons b tl =>
                              simp only [nonEmptyGaps] at hg'
                              split_ifs at hg' with hlt''
                              · simp only [List.mem_cons] at hg'
                                rcases hg' with rfl | hg''
                                · have hmg := mkGap_vals hsd''.1 hlt''
                                  simp only [List.getElem_cons_zero]
                                  rw [hmg.1]; unfold RangeEnd; omega
                                · have hih := iha hsd''.2.2 g' hg'' (by simp)
                                  simp only [List.getElem_cons_zero] at hih ⊢
                                  have := hsd''.2.1; unfold RangeEnd at this; omega
                              · have hih := iha hsd''.2.2 g' hg' (by simp)
                                simp only [List.getElem_cons_zero] at hih ⊢
                                have := hsd''.2.1; unfold RangeEnd at this; omega
                        exact fun g' hg' => hgen2 (y₂ :: tail) hsd'.2.2 g' hg' (by simp)
                      have hlo_g := hsub_lo g hg_rest
                      have := hsd'.2.1
                      unfold InRange at haddr hy_addr; omega
                    · exact ihx hsd'.2.2 g hg_rest addr haddr ⟨y, List.mem_cons.mpr hy_rest, hy_addr⟩
                · simp only [hlt', ↓reduceIte] at hg
                  simp only [List.mem_cons] at hy
                  rcases hy with rfl | hy_rest
                  · have hsub_lo : ∀ g' ∈ nonEmptyGaps (y₂ :: tail), y₂.begin.val ≤ g'.begin.val := by
                      have hgen2 : ∀ (ls : List Range), SortedDisjoint ls →
                          ∀ g' ∈ nonEmptyGaps ls, ∀ hne' : 0 < ls.length,
                            (ls[0]'hne').begin.val ≤ g'.begin.val := by
                        intro ls; induction ls with
                        | nil => intro _ g' hg'; cases hg'
                        | cons a rs iha =>
                          intro hsd'' g' hg' _
                          cases rs with
                          | nil => cases hg'
                          | cons b tl =>
                            simp only [nonEmptyGaps] at hg'
                            split_ifs at hg' with hlt''
                            · simp only [List.mem_cons] at hg'
                              rcases hg' with rfl | hg''
                              · have hmg := mkGap_vals hsd''.1 hlt''
                                simp only [List.getElem_cons_zero]
                                rw [hmg.1]; unfold RangeEnd; omega
                              · have hih := iha hsd''.2.2 g' hg'' (by simp)
                                simp only [List.getElem_cons_zero] at hih ⊢
                                have := hsd''.2.1; unfold RangeEnd at this; omega
                            · have hih := iha hsd''.2.2 g' hg' (by simp)
                              simp only [List.getElem_cons_zero] at hih ⊢
                              have := hsd''.2.1; unfold RangeEnd at this; omega
                      exact fun g' hg' => hgen2 (y₂ :: tail) hsd'.2.2 g' hg' (by simp)
                    have hlo_g := hsub_lo g hg
                    have := hsd'.2.1
                    unfold InRange at haddr hy_addr; omega
                  · exact ihx hsd'.2.2 g hg addr haddr ⟨y, List.mem_cons.mpr hy_rest, hy_addr⟩
          intro g hg addr haddr hreq_in
          exact hgen trimmed htrim_sd g hg addr haddr (htrim_cov addr hreq_in)
        have hlast_end_eq : last_end.val = RangeEnd (coalesced_required.val[coalesced_required.val.length - 1]'(by omega)) := by
          unfold RangeEnd; simp [rlast, hli_eq, hle_val]
        obtain ⟨sub, hsub, hsub_len, hsub_sum⟩ :=
          nonEmptyGaps_dominated_by_sublist hreq hne trimmed 0 htrim_sd htrim_hits_req
            (by intro t ht; have := htrim_bounds t ht; rw [← hlast_end_eq]; exact this)
            htrim_gaps_disj (fun _ _ _ _ _ _ _ _ => Nat.zero_le _)
        simp only [List.drop_zero] at hsub
        obtain ⟨sub2, hsub2_perm, hsub2_sub⟩ := perm_sublist_exists hsub hfull_perm.symm
        have hsub2_len : sub2.length ≤ max_gaps.val := by
          rw [← hsub2_perm.length_eq, hsub_len]
          have := nonEmptyGaps_length_le trimmed
          omega
        have hgaps_le : sumLengths (nonEmptyGaps trimmed) ≤ sumLengths chosen.val := by
          calc sumLengths (nonEmptyGaps trimmed)
              ≤ sumLengths sub := hsub_sum
            _ = sumLengths sub2 := sumLengths_perm hsub2_perm
            _ ≤ sumLengths (full_gaps.take max_gaps.val) :=
                sumLengths_sublist_le_take_desc hfull_pair hsub2_sub hsub2_len
            _ = sumLengths chosen.val := (sumLengths_perm hch_perm).symm
        omega
      rw [vec_is_empty_ok, bind_ok]
      by_cases hch_empty : chosen.val.length = 0
      · simp only [hch_empty, decide_true, ↓reduceIte]
        have hK1 : K.val = 1 := by omega
        obtain ⟨span_len, hsl, hsl_val⟩ := u64_sub_ok last_end r0.begin (by omega)
        rw [hsl, bind_ok]
        have hpush_lt : (alloc.vec.Vec.new Range).val.length < Usize.max := by
          rw [vec_new_val]; simp; have := usize_max_ge_one; omega
        let span_r : Range := { r0 with length := span_len }
        obtain ⟨goal, hgoal, hgoal_val⟩ := vec_push_ok (alloc.vec.Vec.new Range) span_r hpush_lt
        rw [vec_new_val, List.nil_append] at hgoal_val
        have hspan_valid : RangeValid span_r := by
          have := u64_val_le_max last_end
          unfold RangeValid RangeEnd; dsimp [span_r]; omega
        have hch_nil : chosen.val = [] := List.eq_nil_of_length_eq_zero hch_empty
        have hgoal_sum : sumLengths goal.val + sumLengths chosen.val = last_end.val - r0.begin.val := by
          rw [hgoal_val, hch_nil]; simp [sumLengths, span_r, hsl_val]
        refine ⟨goal, hgoal, ?_, by rw [hgoal_val]; simp; omega, ?_, ?_,
          Or.inl (by rw [hgoal_val]; simp; omega), hopt goal.val hgoal_sum⟩
        · rw [hgoal_val]; exact hspan_valid
        · intro addr ⟨rr, hrr, haddr⟩
          obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hrr
          have hb := sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hreq)
            hne hk (Nat.zero_le k)
          change r0.begin.val ≤ (coalesced_required.val[k]'hk).begin.val at hb
          have he : RangeEnd (coalesced_required.val[k]'hk) ≤ last_end.val := by
            rcases Nat.eq_or_lt_of_le (show k ≤ last_idx.val by omega) with rfl | hlt'
            · change RangeEnd rlast ≤ last_end.val; unfold RangeEnd; omega
            · have hsep := sortedCoalesced_end_lt_begin_of_lt hreq hk hli_lt hlt'
              change RangeEnd (coalesced_required.val[k]'hk) < rlast.begin.val at hsep
              unfold RangeEnd at hsep ⊢; omega
          rw [hgoal_val]
          refine ⟨span_r, by simp, ?_⟩
          unfold InRange at haddr; unfold InRange RangeEnd; dsimp [span_r]; omega
        · intro g hg
          rw [hgoal_val, List.mem_singleton] at hg
          subst hg
          refine ⟨⟨r0, List.getElem_mem hne, le_refl _, by dsimp [span_r]; unfold RangeEnd; unfold RangeValid at hv_r0; omega⟩,
                  ⟨rlast, List.getElem_mem hli_lt, ?_, ?_⟩⟩
          · unfold RangeEnd; dsimp [span_r]; unfold RangeValid at hv_rlast; omega
          · unfold RangeEnd; dsimp [span_r]; unfold RangeValid at hv_rlast; omega
      · simp only [hch_empty, decide_false, Bool.false_eq_true, ↓reduceIte]
        have hch_ne : 0 < chosen.val.length := by omega
        have hch_mem : ∀ g ∈ chosen.val, g ∈ reqGaps coalesced_required.val := by
          intro g hg
          have h1 := hch_perm.subset hg
          have h2 := List.mem_of_mem_take h1
          exact hfull_perm.subset h2
        have hch_nodup : chosen.val.Nodup := by
          have hnd1 : (reqGaps coalesced_required.val).Nodup := reqGaps_nodup hreq
          have hnd2 : full_gaps.Nodup := (hfull_perm.nodup_iff).mpr hnd1
          have hnd3 : (full_gaps.take max_gaps.val).Nodup := hnd2.sublist (List.take_sublist _ _)
          exact (hch_perm.nodup_iff).mpr hnd3
        have hch_strict : chosen.val.Pairwise (fun a b => RangeEnd a < b.begin.val) := by
          rw [List.pairwise_iff_getElem]
          intro a b ha hb hab
          have hle_b := List.pairwise_iff_getElem.mp hch_pair a b ha hb hab
          have hne_ab : chosen.val[a]'ha ≠ chosen.val[b]'hb := by
            intro heq
            have hfin : (⟨a, ha⟩ : Fin chosen.val.length) = ⟨b, hb⟩ :=
              List.nodup_iff_injective_getElem.mp hch_nodup heq
            have : a = b := congrArg Fin.val hfin
            omega
          have hlt_b : (chosen.val[a]'ha).begin.val < (chosen.val[b]'hb).begin.val := by
            rcases Nat.eq_or_lt_of_le hle_b with heq_b | hlt_b
            · exfalso
              obtain ⟨ia, hia, ha_eq⟩ := List.mem_iff_getElem.mp (hch_mem _ (List.getElem_mem ha))
              obtain ⟨ib, hib, hb_eq⟩ := List.mem_iff_getElem.mp (hch_mem _ (List.getElem_mem hb))
              have hia_ib : ia = ib := by
                rcases Nat.lt_trichotomy ia ib with h1 | rfl | h1
                · have hsep := List.pairwise_iff_getElem.mp (reqGaps_pairwise_strict hreq) ia ib hia hib h1
                  rw [ha_eq, hb_eq] at hsep; unfold RangeEnd at hsep; omega
                · rfl
                · have hsep := List.pairwise_iff_getElem.mp (reqGaps_pairwise_strict hreq) ib ia hib hia h1
                  rw [ha_eq, hb_eq] at hsep; unfold RangeEnd at hsep; omega
              subst hia_ib
              exact hne_ab (ha_eq.symm.trans hb_eq)
            · exact hlt_b
          exact reqGaps_two_mem_sep hreq (hch_mem _ (List.getElem_mem ha))
            (hch_mem _ (List.getElem_mem hb)) hlt_b
        set first_gap := chosen.val[0]'hch_ne
        have hfg_idx : alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice Range) chosen 0#usize =
            ok first_gap := by
          simpa [first_gap] using vec_index_ok chosen 0#usize hch_ne
        rw [hfg_idx, bind_ok]
        have hp_fg := reqGaps_mem_props hreq hne (hch_mem first_gap (List.getElem_mem hch_ne))
        have hfg_gt : r0.begin.val < first_gap.begin.val := hp_fg.2.1
        obtain ⟨seg0_len, hseg0_len, hseg0_len_val⟩ := u64_sub_ok first_gap.begin r0.begin (by omega)
        rw [hseg0_len, bind_ok]
        let seg0 : Range := { r0 with length := seg0_len }
        have hpush0_lt : (alloc.vec.Vec.new Range).val.length < Usize.max := by
          rw [vec_new_val]; simp; have := usize_max_ge_one; omega
        obtain ⟨goal0, hgoal0, hgoal0_val⟩ := vec_push_ok (alloc.vec.Vec.new Range) seg0 hpush0_lt
        rw [vec_new_val, List.nil_append] at hgoal0_val
        rw [hgoal0, bind_ok]
        have hseg0_valid : RangeValid seg0 := by
          have := u64_val_le_max first_gap.begin
          unfold RangeValid RangeEnd; dsimp [seg0]; omega
        have hinv0 : GoalBuildInv coalesced_required.val chosen.val r0.begin.val goal0.val 0 hch_ne :=
          { hlen := by rw [hgoal0_val]; simp
            hsc := by rw [hgoal0_val]; exact hseg0_valid
            hends := by
              intro g hg; rw [hgoal0_val, List.mem_singleton] at hg; subst hg
              refine ⟨⟨r0, List.getElem_mem hne, le_refl _, by dsimp [seg0]; unfold RangeEnd; unfold RangeValid at hv_r0; omega⟩, ?_⟩
              have hend0 : RangeEnd seg0 = first_gap.begin.val := by unfold RangeEnd; dsimp [seg0]; omega
              rw [hend0]; exact hp_fg.2.2.2.1
            hbound := by
              intro g hg; rw [hgoal0_val, List.mem_singleton] at hg; subst hg
              change RangeEnd seg0 ≤ first_gap.begin.val
              unfold RangeEnd; dsimp [seg0]; omega
            hsum := by
              rw [hgoal0_val]
              change seg0.length.val + 0 + 0 = first_gap.begin.val - r0.begin.val
              dsimp [seg0]; omega
            hbytes := by
              intro addr hlo hhi
              change addr < first_gap.begin.val at hhi
              rw [hgoal0_val]
              simp only [List.take_zero, InRangeList, List.mem_singleton, List.not_mem_nil,
                false_and, exists_false, not_false_eq_true, iff_true]
              refine ⟨seg0, rfl, ?_⟩
              unfold InRange RangeEnd; dsimp [seg0]; omega }
        obtain ⟨goal1, hgoal1, hinv1⟩ :=
          build_goal_ranges_loop2_spec coalesced_required.val chosen hreq hne hch_ne (by omega)
            hch_mem hch_strict (chosen.val.length - 1) goal0 0#usize hch_ne (by simp) hinv0
        rw [hgoal1, bind_ok]
        have hch_len_val := vec_len_val chosen
        obtain ⟨lg_idx, hlg_idx, hlg_idx_val⟩ :=
          usize_sub_ok (alloc.vec.Vec.len chosen) 1#usize (by simp; omega)
        rw [hlg_idx, bind_ok]
        have hlg_eq : lg_idx.val = chosen.val.length - 1 := by simp at hlg_idx_val; omega
        have hlg_lt : lg_idx.val < chosen.val.length := by omega
        have hlg_get := vec_index_ok chosen lg_idx hlg_lt
        rw [hlg_get, bind_ok]
        set last_gap := chosen.val[lg_idx.val]'hlg_lt
        have hp_lg := reqGaps_mem_props hreq hne (hch_mem last_gap (List.getElem_mem hlg_lt))
        obtain ⟨lge, hlge, hlge_val⟩ := u64_add_ok last_gap.begin last_gap.length hp_lg.1.2
        rw [hlge, bind_ok]
        have hlg_lt_end : lge.val < last_end.val := by
          have h1 : RangeEnd last_gap < RangeEnd (coalesced_required.val[coalesced_required.val.length - 1]'(by omega)) :=
            hp_lg.2.2.1
          have hle_eq : RangeEnd (coalesced_required.val[coalesced_required.val.length - 1]'(by omega)) =
              last_end.val := by unfold RangeEnd; simp [rlast, hli_eq, hle_val]
          rw [hle_eq] at h1
          unfold RangeEnd at h1; omega
        obtain ⟨segl_len, hsegl_len, hsegl_len_val⟩ := u64_sub_ok last_end lge (by omega)
        rw [hsegl_len, bind_ok]
        let segl : Range := { begin := lge, length := segl_len }
        have hpushl_lt : goal1.val.length < Usize.max := by rw [hinv1.hlen]; omega
        obtain ⟨goal_final, hgf, hgf_val⟩ := vec_push_ok goal1 segl hpushl_lt
        have hsegl_valid : RangeValid segl := by
          have := u64_val_le_max last_end
          unfold RangeValid RangeEnd; dsimp [segl]; omega
        have hsegl_beg : segl.begin.val = RangeEnd last_gap := by dsimp [segl]; unfold RangeEnd; omega
        have hsegl_end : RangeEnd segl = last_end.val := by unfold RangeEnd; dsimp [segl]; omega
        have htake_all : chosen.val = chosen.val.take (chosen.val.length - 1) ++ [last_gap] := by
          have h1 : chosen.val.length = (chosen.val.length - 1) + 1 := by omega
          conv => lhs; rw [← List.take_length (l := chosen.val), h1, List.take_add_one]
          simp [List.getElem?_eq_getElem (show chosen.val.length - 1 < chosen.val.length by omega),
            last_gap, hlg_eq]
        have hgoal_sum : sumLengths goal_final.val + sumLengths chosen.val =
            last_end.val - r0.begin.val := by
          rw [hgf_val, sumLengths_append, htake_all, sumLengths_append]
          simp only [sumLengths, Nat.add_zero]
          have hs := hinv1.hsum
          have hlg_eq' : chosen.val[chosen.val.length - 1]'(by omega) = last_gap := by
            simp [last_gap, hlg_eq]
          rw [hlg_eq'] at hs
          change sumLengths goal1.val + sumLengths (chosen.val.take (chosen.val.length - 1)) =
            last_gap.begin.val - r0.begin.val at hs
          have hlo_lg : r0.begin.val < last_gap.begin.val := hp_lg.2.1
          dsimp [segl]
          unfold RangeEnd at hsegl_beg; omega
        refine ⟨goal_final, hgf, ?_, by rw [hgf_val]; simp [hinv1.hlen]; omega, ?_, ?_,
          Or.inl (by rw [hgf_val]; simp [hinv1.hlen]; omega), hopt goal_final.val hgoal_sum⟩
        · rw [hgf_val]
          have hsc_app : ∀ (rs : List Range) (x : Range),
              SortedCoalesced rs → RangeValid x →
              (∀ r ∈ rs, RangeEnd r < x.begin.val) → SortedCoalesced (rs ++ [x]) := by
            intro rs x hrs hx hlt_all
            induction rs with
            | nil => exact hx
            | cons r₁ rest ihr =>
              cases rest with
              | nil => exact ⟨hrs, hlt_all r₁ (by simp), hx⟩
              | cons r₂ tail =>
                exact ⟨hrs.1, hrs.2.1, ihr hrs.2.2 (fun r hr => hlt_all r (by simp [hr]))⟩
          refine hsc_app goal1.val segl hinv1.hsc hsegl_valid ?_
          intro r hr
          have hle := hinv1.hbound r hr
          have hlg_eq' : chosen.val[chosen.val.length - 1]'(by omega) = last_gap := by
            simp [last_gap, hlg_eq]
          rw [hlg_eq'] at hle
          have hvlg := hp_lg.1
          unfold RangeValid RangeEnd at hvlg
          unfold RangeEnd at hsegl_beg; omega
        · intro addr haddr_req
          have hnot_ch : ¬ InRangeList chosen.val addr := by
            rintro ⟨c, hc, haddr_c⟩
            exact (reqGaps_mem_props hreq hne (hch_mem c hc)).2.2.2.2.2 addr haddr_c haddr_req
          have hsp : r0.begin.val ≤ addr ∧ addr < last_end.val := by
            rcases haddr_req with ⟨rr, hrr, haddr⟩
            obtain ⟨k, hk, rfl⟩ := List.mem_iff_getElem.mp hrr
            have hb := sortedDisjoint_begin_le_begin_of_le (sortedCoalesced_to_sortedDisjoint hreq)
              hne hk (Nat.zero_le k)
            change r0.begin.val ≤ (coalesced_required.val[k]'hk).begin.val at hb
            have he : RangeEnd (coalesced_required.val[k]'hk) ≤ last_end.val := by
              rcases Nat.eq_or_lt_of_le (show k ≤ last_idx.val by omega) with rfl | hlt'
              · change RangeEnd rlast ≤ last_end.val; unfold RangeEnd; omega
              · have hsep := sortedCoalesced_end_lt_begin_of_lt hreq hk hli_lt hlt'
                change RangeEnd (coalesced_required.val[k]'hk) < rlast.begin.val at hsep
                unfold RangeEnd at hsep ⊢; omega
            unfold InRange at haddr; omega
          rw [hgf_val]
          have hlg_eq' : chosen.val[chosen.val.length - 1]'(by omega) = last_gap := by
            simp [last_gap, hlg_eq]
          by_cases hlt_lg : addr < last_gap.begin.val
          · have hnot_take : ¬ InRangeList (chosen.val.take (chosen.val.length - 1)) addr := by
              rintro ⟨c, hc, ha⟩
              exact hnot_ch ⟨c, List.mem_of_mem_take hc, ha⟩
            have h1 := (hinv1.hbytes addr hsp.1 (by rw [hlg_eq']; exact hlt_lg)).mpr hnot_take
            rcases h1 with ⟨g, hg, ha⟩
            exact ⟨g, List.mem_append_left _ hg, ha⟩
          · have hnot_lg : ¬ InRange last_gap addr := fun ha =>
              hnot_ch ⟨last_gap, List.getElem_mem hlg_lt, ha⟩
            have hge_lge : RangeEnd last_gap ≤ addr := by
              by_contra hlt_e; exact hnot_lg ⟨by omega, by omega⟩
            refine ⟨segl, List.mem_append_right _ (by simp), ?_⟩
            unfold InRange; omega
        · intro g hg
          rw [hgf_val, List.mem_append, List.mem_singleton] at hg
          rcases hg with hg | rfl
          · exact hinv1.hends g hg
          · rw [hsegl_beg, hsegl_end]
            refine ⟨hp_lg.2.2.2.2.1, rlast, List.getElem_mem hli_lt, ?_, ?_⟩
            · unfold RangeValid at hv_rlast; omega
            · unfold RangeEnd; unfold RangeValid at hv_rlast; omega


end SysmemProtectedRanges.Proof
