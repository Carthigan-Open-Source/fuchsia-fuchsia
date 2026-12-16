-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Assumptions
import Spec
import Extracted

/-!
# Formal Correctness Proofs for `sysmem_region_bookkeeper_core` (`proof/Proof.lean`)

Discharges all 6 top-level contract theorems declared in `spec/Contract.lean`:
1. `SysmemRegionBookkeeper.Proof.new_valid`
2. `SysmemRegionBookkeeper.Proof.intersect_spec`
3. `SysmemRegionBookkeeper.Proof.add_region_spec`
4. `SysmemRegionBookkeeper.Proof.subtract_region_spec`
5. `SysmemRegionBookkeeper.Proof.get_region_spec`
6. `SysmemRegionBookkeeper.Proof.return_region_spec`
-/

set_option maxRecDepth 8192
set_option maxHeartbeats 1000000

namespace SysmemRegionBookkeeper.Proof

open Aeneas Aeneas.Std Result
open sysmem_region_bookkeeper_core
open SysmemRegionBookkeeper.Assumptions
open SysmemRegionBookkeeper.Spec

-- ============================================================================
-- Section 0: Result / WP Bridge and Basic Spec Lemmas
-- ============================================================================

private theorem spec_to_ok {α : Type _} {m : Result α} {p : α → Prop} (h : m ⦃ p ⦄) :
    ∃ x, m = .ok x ∧ p x := by
  cases m with
  | ret r => exact ⟨r, rfl, (WP.spec_ok r).mp h⟩
  | vis e k => exact ((WP.spec_vis e k).mp h).elim
  | div => exact (WP.spec_div.mp h).elim

private theorem spec_to_ok_pair {α β : Type _} {m : Result (α × β)} {p : α → β → Prop}
    (h : m ⦃ q => p q.1 q.2 ⦄) :
    ∃ a b, m = .ok (a, b) ∧ p a b := by
  obtain ⟨⟨a, b⟩, hm, hp⟩ := spec_to_ok h
  exact ⟨a, b, hm, hp⟩

private theorem u64_rmax_eq : U64.rMax = U64.max := by
  simp [U64.rMax, U64.max, U64.numBits]

private theorem u64_le_max (x : U64) : x.val ≤ U64.max := by
  have h := x.hBounds
  simp only [U64.max, U64.numBits, UScalarTy.numBits] at h ⊢
  omega

private theorem usize_le_max (x : Usize) : x.val ≤ Usize.max := by
  have h := x.hBounds
  simp only [Usize.max, Usize.numBits, UScalarTy.numBits] at h ⊢
  omega

@[simp]
private theorem vec_deref_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.deref v).val = v.val := by
  simp [alloc.vec.Vec.deref]

private theorem vec_len_val {α : Type _} (v : alloc.vec.Vec α) :
    (alloc.vec.Vec.len v).val = v.val.length := by
  simp [alloc.vec.Vec.len]

private theorem region_ext {a b : Region} (hb : a.base = b.base) (hs : a.size = b.size) :
    a = b := by
  cases a; cases b; simp_all

private theorem regionsOverlap_iff_exists (a b : Region) :
    RegionsOverlap a b ↔ ∃ addr, InRegion a addr ∧ InRegion b addr := by
  constructor
  · rintro ⟨ha, hb, h1, h2⟩
    refine ⟨max a.base.val b.base.val, ?_, ?_⟩
    · simp only [InRegion, RegionEnd] at *; omega
    · simp only [InRegion, RegionEnd] at *; omega
  · rintro ⟨addr, ⟨ha1, ha2⟩, ⟨hb1, hb2⟩⟩
    simp only [RegionsOverlap, RegionEnd] at *
    omega

private theorem crossDisjoint_iff_byte_disjoint (avail alloc : List Region) :
    CrossDisjoint avail alloc ↔
      ∀ addr, ¬ (InRegionList avail addr ∧ InRegionList alloc addr) := by
  constructor
  · intro hcd addr ⟨⟨a, ha, hia⟩, ⟨b, hb, hib⟩⟩
    exact hcd a ha b hb ((regionsOverlap_iff_exists a b).mpr ⟨addr, hia, hib⟩)
  · intro hbd a ha b hb hov
    obtain ⟨addr, hia, hib⟩ := (regionsOverlap_iff_exists a b).mp hov
    exact hbd addr ⟨⟨a, ha, hia⟩, ⟨b, hb, hib⟩⟩

private theorem inRegionList_nil (addr : Nat) : ¬ InRegionList [] addr := by
  rintro ⟨_, h, _⟩; exact List.not_mem_nil h

private theorem inRegionList_cons (r : Region) (rs : List Region) (addr : Nat) :
    InRegionList (r :: rs) addr ↔ InRegion r addr ∨ InRegionList rs addr := by
  simp only [InRegionList, List.mem_cons]
  constructor
  · rintro ⟨x, rfl | hx, hix⟩
    · exact Or.inl hix
    · exact Or.inr ⟨x, hx, hix⟩
  · rintro (hr | ⟨x, hx, hix⟩)
    · exact ⟨r, Or.inl rfl, hr⟩
    · exact ⟨x, Or.inr hx, hix⟩

private theorem inRegionList_append (l₁ l₂ : List Region) (addr : Nat) :
    InRegionList (l₁ ++ l₂) addr ↔ InRegionList l₁ addr ∨ InRegionList l₂ addr := by
  simp only [InRegionList, List.mem_append]
  constructor
  · rintro ⟨x, hx | hx, hix⟩
    · exact Or.inl ⟨x, hx, hix⟩
    · exact Or.inr ⟨x, hx, hix⟩
  · rintro (⟨x, hx, hix⟩ | ⟨x, hx, hix⟩)
    · exact ⟨x, Or.inl hx, hix⟩
    · exact ⟨x, Or.inr hx, hix⟩

private theorem sumSizes_nil : sumSizes [] = 0 := rfl

private theorem sumSizes_cons (r : Region) (rs : List Region) :
    sumSizes (r :: rs) = r.size.val + sumSizes rs := rfl

private theorem sumSizes_append (l₁ l₂ : List Region) :
    sumSizes (l₁ ++ l₂) = sumSizes l₁ + sumSizes l₂ := by
  induction l₁ with
  | nil => simp [sumSizes]
  | cons r rs ih => simp [sumSizes, ih, Nat.add_assoc]

private theorem sumSizes_take_cons_drop (l : List Region) (idx : Nat) (r : Region) :
    sumSizes (l.take idx ++ r :: l.drop idx) = sumSizes l + r.size.val := by
  have hsplit := List.take_append_drop idx l
  calc sumSizes (l.take idx ++ r :: l.drop idx)
      = sumSizes (l.take idx) + (r.size.val + sumSizes (l.drop idx)) := by
          rw [sumSizes_append, sumSizes_cons]
    _ = (sumSizes (l.take idx) + sumSizes (l.drop idx)) + r.size.val := by omega
    _ = sumSizes (l.take idx ++ l.drop idx) + r.size.val := by rw [sumSizes_append]
    _ = sumSizes l + r.size.val := by rw [hsplit]

private theorem list_take_drop_split {α : Type _} (l : List α) (idx : Nat) (h : idx < l.length) :
    l = l.take idx ++ l[idx] :: l.drop (idx + 1) := by
  have h1 : l = l.take idx ++ l.drop idx := (List.take_append_drop idx l).symm
  have h2 : l.drop idx = l[idx] :: l.drop (idx + 1) := List.drop_eq_getElem_cons h
  rw [h2] at h1
  exact h1

private theorem sumSizes_erase_split (l : List Region) (idx : Nat) (h : idx < l.length) :
    sumSizes (l.take idx ++ l.drop (idx + 1)) + l[idx].size.val = sumSizes l := by
  have hsplit := list_take_drop_split l idx h
  conv => rhs; rw [hsplit]
  rw [sumSizes_append, sumSizes_append, sumSizes_cons]
  omega

private theorem inRegionList_insert_split (l : List Region) (idx : Nat) (r : Region) (addr : Nat) :
    InRegionList (l.take idx ++ r :: l.drop idx) addr ↔
      InRegionList l addr ∨ InRegion r addr := by
  have hsplit : l = l.take idx ++ l.drop idx := (List.take_append_drop idx l).symm
  rw [inRegionList_append, inRegionList_cons]
  conv => rhs; rw [hsplit, inRegionList_append]
  tauto

private theorem mem_insert_split {α : Type _} (l : List α) (idx : Nat) (r x : α) :
    x ∈ l.take idx ++ r :: l.drop idx ↔ x = r ∨ x ∈ l := by
  have hsplit : l = l.take idx ++ l.drop idx := (List.take_append_drop idx l).symm
  simp only [List.mem_append, List.mem_cons]
  conv => rhs; rw [hsplit]; simp only [List.mem_append]
  tauto

-- ============================================================================
-- Section 1: Index-Based Characterization of SortedCoalesced / SortedDisjoint
-- ============================================================================

private def SortedCoalescedIdx (l : List Region) : Prop :=
  (∀ i (hi : i < l.length), RegionValid l[i]) ∧
  (∀ i (hi : i + 1 < l.length), RegionEnd l[i] < l[i + 1].base.val)

private def SortedDisjointIdx (l : List Region) : Prop :=
  (∀ i (hi : i < l.length), RegionValid l[i]) ∧
  (∀ i (hi : i + 1 < l.length), RegionEnd l[i] ≤ l[i + 1].base.val)

private theorem sortedCoalesced_iff_idx (l : List Region) :
    SortedCoalesced l ↔ SortedCoalescedIdx l := by
  induction l with
  | nil =>
    simp [SortedCoalesced, SortedCoalescedIdx]
  | cons r₁ rest ih =>
    cases rest with
    | nil =>
      constructor
      · intro hv
        refine ⟨?_, ?_⟩
        · intro i hi
          have : i = 0 := by simp at hi; omega
          subst this; exact hv
        · intro i hi; simp at hi
      · rintro ⟨hv, _⟩
        exact hv 0 (by simp)
    | cons r₂ tl =>
      constructor
      · rintro ⟨hv₁, hgap, hrest⟩
        obtain ⟨hvr, hgr⟩ := ih.mp hrest
        refine ⟨?_, ?_⟩
        · intro i hi
          cases i with
          | zero => exact hv₁
          | succ k => exact hvr k (by simp at hi ⊢; omega)
        · intro i hi
          cases i with
          | zero => exact hgap
          | succ k => exact hgr k (by simp at hi ⊢; omega)
      · rintro ⟨hv, hg⟩
        refine ⟨hv 0 (by simp), hg 0 (by simp), ih.mpr ⟨?_, ?_⟩⟩
        · intro i hi
          exact hv (i + 1) (by simp at hi ⊢; omega)
        · intro i hi
          exact hg (i + 1) (by simp at hi ⊢; omega)

private theorem sortedDisjoint_iff_idx (l : List Region) :
    SortedDisjoint l ↔ SortedDisjointIdx l := by
  induction l with
  | nil =>
    simp [SortedDisjoint, SortedDisjointIdx]
  | cons r₁ rest ih =>
    cases rest with
    | nil =>
      constructor
      · intro hv
        refine ⟨?_, ?_⟩
        · intro i hi
          have : i = 0 := by simp at hi; omega
          subst this; exact hv
        · intro i hi; simp at hi
      · rintro ⟨hv, _⟩
        exact hv 0 (by simp)
    | cons r₂ tl =>
      constructor
      · rintro ⟨hv₁, hgap, hrest⟩
        obtain ⟨hvr, hgr⟩ := ih.mp hrest
        refine ⟨?_, ?_⟩
        · intro i hi
          cases i with
          | zero => exact hv₁
          | succ k => exact hvr k (by simp at hi ⊢; omega)
        · intro i hi
          cases i with
          | zero => exact hgap
          | succ k => exact hgr k (by simp at hi ⊢; omega)
      · rintro ⟨hv, hg⟩
        refine ⟨hv 0 (by simp), hg 0 (by simp), ih.mpr ⟨?_, ?_⟩⟩
        · intro i hi
          exact hv (i + 1) (by simp at hi ⊢; omega)
        · intro i hi
          exact hg (i + 1) (by simp at hi ⊢; omega)

private theorem sortedCoalesced_mem_valid {l : List Region} (hs : SortedCoalesced l)
    {r : Region} (hr : r ∈ l) : RegionValid r := by
  obtain ⟨hv, _⟩ := (sortedCoalesced_iff_idx l).mp hs
  obtain ⟨i, hi, rfl⟩ := List.getElem_of_mem hr
  exact hv i hi

private theorem sortedDisjoint_mem_valid {l : List Region} (hs : SortedDisjoint l)
    {r : Region} (hr : r ∈ l) : RegionValid r := by
  obtain ⟨hv, _⟩ := (sortedDisjoint_iff_idx l).mp hs
  obtain ⟨i, hi, rfl⟩ := List.getElem_of_mem hr
  exact hv i hi

private theorem sortedCoalesced_lt_of_lt {l : List Region} (hs : SortedCoalesced l)
    {i j : Nat} (hi : i < l.length) (hj : j < l.length) (hij : i < j) :
    RegionEnd l[i] < l[j].base.val := by
  obtain ⟨hv, hg⟩ := (sortedCoalesced_iff_idx l).mp hs
  induction j with
  | zero => omega
  | succ k ih =>
    by_cases hki : i = k
    · subst hki; exact hg i hj
    · have hik : i < k := by omega
      have hk : k < l.length := by omega
      have h1 := ih hk hik
      have h2 := hg k hj
      have hvk := (hv k hk).1
      simp only [RegionEnd] at *
      omega

private theorem sortedDisjoint_le_of_lt {l : List Region} (hs : SortedDisjoint l)
    {i j : Nat} (hi : i < l.length) (hj : j < l.length) (hij : i < j) :
    RegionEnd l[i] ≤ l[j].base.val := by
  obtain ⟨hv, hg⟩ := (sortedDisjoint_iff_idx l).mp hs
  induction j with
  | zero => omega
  | succ k ih =>
    by_cases hki : i = k
    · subst hki; exact hg i hj
    · have hik : i < k := by omega
      have hk : k < l.length := by omega
      have h1 := ih hk hik
      have h2 := hg k hj
      have hvk := (hv k hk).1
      simp only [RegionEnd] at *
      omega

private theorem sortedCoalesced_base_lt_of_lt {l : List Region} (hs : SortedCoalesced l)
    {i j : Nat} (hi : i < l.length) (hj : j < l.length) (hij : i < j) :
    l[i].base.val < l[j].base.val := by
  have h1 := sortedCoalesced_lt_of_lt hs hi hj hij
  have h2 := ((sortedCoalesced_iff_idx l).mp hs).1 i hi
  simp only [RegionValid, RegionEnd] at *
  omega

private theorem sortedDisjoint_base_lt_of_lt {l : List Region} (hs : SortedDisjoint l)
    {i j : Nat} (hi : i < l.length) (hj : j < l.length) (hij : i < j) :
    l[i].base.val < l[j].base.val := by
  have h1 := sortedDisjoint_le_of_lt hs hi hj hij
  have h2 := ((sortedDisjoint_iff_idx l).mp hs).1 i hi
  simp only [RegionValid, RegionEnd] at *
  omega

private theorem sortedCoalesced_disjoint_idx {l : List Region} (hs : SortedCoalesced l)
    {i j : Nat} (hi : i < l.length) (hj : j < l.length) (hne : i ≠ j)
    (addr : Nat) (h1 : InRegion l[i] addr) : ¬ InRegion l[j] addr := by
  intro h2
  rcases Nat.lt_or_gt_of_ne hne with hlt | hgt
  · have := sortedCoalesced_lt_of_lt hs hi hj hlt
    simp only [InRegion, RegionEnd] at *; omega
  · have := sortedCoalesced_lt_of_lt hs hj hi hgt
    simp only [InRegion, RegionEnd] at *; omega

private theorem sortedDisjoint_disjoint_idx {l : List Region} (hs : SortedDisjoint l)
    {i j : Nat} (hi : i < l.length) (hj : j < l.length) (hne : i ≠ j)
    (addr : Nat) (h1 : InRegion l[i] addr) : ¬ InRegion l[j] addr := by
  intro h2
  rcases Nat.lt_or_gt_of_ne hne with hlt | hgt
  · have := sortedDisjoint_le_of_lt hs hi hj hlt
    simp only [InRegion, RegionEnd] at *; omega
  · have := sortedDisjoint_le_of_lt hs hj hi hgt
    simp only [InRegion, RegionEnd] at *; omega

private theorem length_erase_split {α : Type _} (l : List α) (idx : Nat) (h : idx < l.length) :
    (l.take idx ++ l.drop (idx + 1)).length = l.length - 1 := by
  simp [List.length_take, List.length_drop]
  omega

private theorem getElem_erase_split {α : Type _} (l : List α) (idx : Nat) (h : idx < l.length)
    (k : Nat) (hk : k < (l.take idx ++ l.drop (idx + 1)).length) :
    (l.take idx ++ l.drop (idx + 1))[k] =
      if hlt : k < idx then l[k]'(by omega) else l[k + 1]'(by
        have := length_erase_split l idx h; omega) := by
  have htake : (l.take idx).length = idx := List.length_take_of_le (Nat.le_of_lt h)
  rw [List.getElem_append]
  by_cases hlt : k < idx
  · simp [htake, hlt]
  · simp only [htake, hlt, ↓reduceDIte, List.getElem_drop]
    congr 1; omega

private theorem length_insert_split {α : Type _} (l : List α) (idx : Nat) (r : α)
    (h : idx ≤ l.length) :
    (l.take idx ++ r :: l.drop idx).length = l.length + 1 := by
  simp [List.length_take, List.length_drop]
  omega

private theorem getElem_insert_split {α : Type _} (l : List α) (idx : Nat) (r : α)
    (h : idx ≤ l.length)
    (k : Nat) (hk : k < (l.take idx ++ r :: l.drop idx).length) :
    (l.take idx ++ r :: l.drop idx)[k] =
      if hlt : k < idx then l[k]'(by omega)
      else if heq : k = idx then r
      else l[k - 1]'(by have := length_insert_split l idx r h; omega) := by
  have htake : (l.take idx).length = idx := List.length_take_of_le h
  rw [List.getElem_append]
  by_cases hlt : k < idx
  · simp [htake, hlt]
  · simp only [htake, hlt, ↓reduceDIte]
    by_cases heq : k = idx
    · subst heq; simp
    · simp only [heq, ↓reduceDIte]
      have hne : 0 < k - idx := by omega
      obtain ⟨m, hm⟩ : ∃ m, k - idx = m + 1 := ⟨k - idx - 1, by omega⟩
      have hlen_in := length_insert_split l idx r h
      have h1 : (r :: l.drop idx)[k - idx]'(by simp [List.length_drop]; omega) =
          (r :: l.drop idx)[m + 1]'(by simp [List.length_drop]; omega) := by
        congr 1
      rw [h1, List.getElem_cons_succ, List.getElem_drop]
      congr 1; omega

private theorem sortedCoalesced_erase_split {l : List Region} (hs : SortedCoalesced l)
    (idx : Nat) (h : idx < l.length) :
    SortedCoalesced (l.take idx ++ l.drop (idx + 1)) := by
  rw [sortedCoalesced_iff_idx]
  obtain ⟨hv, _⟩ := (sortedCoalesced_iff_idx l).mp hs
  have hlen := length_erase_split l idx h
  refine ⟨?_, ?_⟩
  · intro i hi
    rw [getElem_erase_split l idx h i hi]
    split <;> exact hv _ _
  · intro i hi
    rw [getElem_erase_split l idx h i (by omega),
        getElem_erase_split l idx h (i + 1) hi]
    split <;> split
    · exact sortedCoalesced_lt_of_lt hs _ _ (by omega)
    · exact sortedCoalesced_lt_of_lt hs _ _ (by omega)
    · omega
    · exact sortedCoalesced_lt_of_lt hs _ _ (by omega)

private theorem sortedDisjoint_erase_split {l : List Region} (hs : SortedDisjoint l)
    (idx : Nat) (h : idx < l.length) :
    SortedDisjoint (l.take idx ++ l.drop (idx + 1)) := by
  rw [sortedDisjoint_iff_idx]
  obtain ⟨hv, _⟩ := (sortedDisjoint_iff_idx l).mp hs
  have hlen := length_erase_split l idx h
  refine ⟨?_, ?_⟩
  · intro i hi
    rw [getElem_erase_split l idx h i hi]
    split <;> exact hv _ _
  · intro i hi
    rw [getElem_erase_split l idx h i (by omega),
        getElem_erase_split l idx h (i + 1) hi]
    split <;> split
    · exact sortedDisjoint_le_of_lt hs _ _ (by omega)
    · exact sortedDisjoint_le_of_lt hs _ _ (by omega)
    · omega
    · exact sortedDisjoint_le_of_lt hs _ _ (by omega)

private theorem sortedCoalesced_insert_split {l : List Region} (hs : SortedCoalesced l)
    (idx : Nat) (r : Region) (hidx : idx ≤ l.length) (hr : RegionValid r)
    (hprev : ∀ h : 0 < idx, RegionEnd (l[idx - 1]'(by omega)) < r.base.val)
    (hnext : ∀ h : idx < l.length, RegionEnd r < l[idx].base.val) :
    SortedCoalesced (l.take idx ++ r :: l.drop idx) := by
  rw [sortedCoalesced_iff_idx]
  obtain ⟨hv, hg⟩ := (sortedCoalesced_iff_idx l).mp hs
  have hlen := length_insert_split l idx r hidx
  refine ⟨?_, ?_⟩
  · intro i hi
    rw [getElem_insert_split l idx r hidx i hi]
    split
    · exact hv _ _
    · split
      · exact hr
      · exact hv _ _
  · intro i hi
    rw [getElem_insert_split l idx r hidx i (by omega),
        getElem_insert_split l idx r hidx (i + 1) hi]
    by_cases h1 : i + 1 < idx
    · have h2 : i < idx := by omega
      simp only [h1, h2, ↓reduceDIte]
      exact hg i (by omega)
    · by_cases h2 : i + 1 = idx
      · have h3 : i < idx := by omega
        simp only [h3, ↓reduceDIte, h2]
        have hpos : 0 < idx := by omega
        have heq : i = idx - 1 := by omega
        simpa [heq] using hprev hpos
      · by_cases h3 : i = idx
        · simp only [h3, ↓reduceDIte]
          have hlt : idx < l.length := by omega
          have heq : i + 1 - 1 = idx := by omega
          simpa [heq] using hnext hlt
        · have h4 : ¬ i < idx := by omega
          have h5 : ¬ i + 1 < idx := by omega
          simp only [h4, h3, ↓reduceDIte, h5, h2]
          have heq : i + 1 - 1 = (i - 1) + 1 := by omega
          simpa [heq] using hg (i - 1) (by omega)

private theorem sortedDisjoint_insert_split {l : List Region} (hs : SortedDisjoint l)
    (idx : Nat) (r : Region) (hidx : idx ≤ l.length) (hr : RegionValid r)
    (hprev : ∀ h : 0 < idx, RegionEnd (l[idx - 1]'(by omega)) ≤ r.base.val)
    (hnext : ∀ h : idx < l.length, RegionEnd r ≤ l[idx].base.val) :
    SortedDisjoint (l.take idx ++ r :: l.drop idx) := by
  rw [sortedDisjoint_iff_idx]
  obtain ⟨hv, hg⟩ := (sortedDisjoint_iff_idx l).mp hs
  have hlen := length_insert_split l idx r hidx
  refine ⟨?_, ?_⟩
  · intro i hi
    rw [getElem_insert_split l idx r hidx i hi]
    split
    · exact hv _ _
    · split
      · exact hr
      · exact hv _ _
  · intro i hi
    rw [getElem_insert_split l idx r hidx i (by omega),
        getElem_insert_split l idx r hidx (i + 1) hi]
    by_cases h1 : i + 1 < idx
    · have h2 : i < idx := by omega
      simp only [h1, h2, ↓reduceDIte]
      exact hg i (by omega)
    · by_cases h2 : i + 1 = idx
      · have h3 : i < idx := by omega
        simp only [h3, ↓reduceDIte, h2]
        have hpos : 0 < idx := by omega
        have heq : i = idx - 1 := by omega
        simpa [heq] using hprev hpos
      · by_cases h3 : i = idx
        · simp only [h3, ↓reduceDIte]
          have hlt : idx < l.length := by omega
          have heq : i + 1 - 1 = idx := by omega
          simpa [heq] using hnext hlt
        · have h4 : ¬ i < idx := by omega
          have h5 : ¬ i + 1 < idx := by omega
          simp only [h4, h3, ↓reduceDIte, h5, h2]
          have heq : i + 1 - 1 = (i - 1) + 1 := by omega
          simpa [heq] using hg (i - 1) (by omega)

private theorem inRegionList_erase_split_disjoint {l : List Region} (idx : Nat) (h : idx < l.length)
    (hdisj : ∀ j (hj : j < l.length), j ≠ idx → ∀ addr, InRegion l[idx] addr → ¬ InRegion l[j] addr)
    (addr : Nat) :
    InRegionList (l.take idx ++ l.drop (idx + 1)) addr ↔
      InRegionList l addr ∧ ¬ InRegion l[idx] addr := by
  have hlen := length_erase_split l idx h
  constructor
  · rintro ⟨r, hr, hir⟩
    obtain ⟨k, hk, rfl⟩ := List.getElem_of_mem hr
    rw [getElem_erase_split l idx h k hk] at hir
    split at hir
    · rename_i hlt
      refine ⟨⟨l[k], List.getElem_mem _, hir⟩, ?_⟩
      intro hi; exact hdisj k (by omega) (by omega) addr hi hir
    · rename_i hge
      refine ⟨⟨l[k + 1], List.getElem_mem _, hir⟩, ?_⟩
      intro hi; exact hdisj (k + 1) (by omega) (by omega) addr hi hir
  · rintro ⟨⟨r, hr, hir⟩, hni⟩
    obtain ⟨j, hj, rfl⟩ := List.getElem_of_mem hr
    have hne : j ≠ idx := by intro heq; subst heq; exact hni hir
    by_cases hlt : j < idx
    · refine ⟨l[j], ?_, hir⟩
      have heq : (l.take idx ++ l.drop (idx + 1))[j]'(by omega) = l[j] := by
        rw [getElem_erase_split l idx h j (by omega)]
        simp [hlt]
      rw [← heq]; exact List.getElem_mem _
    · refine ⟨l[j], ?_, hir⟩
      have heq : (l.take idx ++ l.drop (idx + 1))[j - 1]'(by omega) = l[j] := by
        rw [getElem_erase_split l idx h (j - 1) (by omega)]
        have h1 : ¬ j - 1 < idx := by omega
        simp only [h1, ↓reduceDIte]
        congr 1; omega
      rw [← heq]; exact List.getElem_mem _

private theorem not_mem_erase_split_of_sortedDisjoint {l : List Region}
    (hs : SortedDisjoint l) (idx : Nat) (h : idx < l.length) :
    l[idx] ∉ l.take idx ++ l.drop (idx + 1) := by
  intro hmem
  obtain ⟨k, hk, heq⟩ := List.getElem_of_mem hmem
  have hlen := length_erase_split l idx h
  rw [getElem_erase_split l idx h k hk] at heq
  split at heq
  · rename_i hlt
    have := sortedDisjoint_base_lt_of_lt hs (by omega) h hlt
    rw [heq] at this; omega
  · rename_i hge
    have hlt2 : idx < k + 1 := by omega
    have := sortedDisjoint_base_lt_of_lt hs h (by omega) hlt2
    rw [heq] at this; omega

-- ============================================================================
-- Section 2: Scalar Arithmetic Helper Specs
-- ============================================================================

private theorem is_power_of_two_u64_spec (x : U64) :
    is_power_of_two_u64 x ⦃ b => b = true → 0 < x.val ⦄ := by
  unfold is_power_of_two_u64
  split
  · rename_i hne
    have hpos : 0 < x.val := by scalar_tac
    step*
  · simp

private theorem checked_add_u64_spec (a b : U64) :
    checked_add_u64 a b ⦃ res =>
      match res with
      | none => U64.max < a.val + b.val
      | some c => c.val = a.val + b.val ∧ a.val + b.val ≤ U64.max ⦄ := by
  unfold checked_add_u64
  have hble : b.val ≤ U64.rMax := by rw [u64_rmax_eq]; exact u64_le_max b
  step as ⟨i, hi⟩
  rw [u64_rmax_eq] at hi
  split
  · rename_i hgt
    simp only [WP.spec_ok]
    have hgt' : i.val < a.val := by scalar_tac
    omega
  · rename_i hle
    have hle' : a.val ≤ i.val := by scalar_tac
    have hbm : b.val ≤ U64.max := u64_le_max b
    have hsum : a.val + b.val ≤ U64.max := by omega
    step as ⟨i1, hi1⟩
    exact ⟨hi1, hsum⟩

private theorem check_round_up_u64_spec (val multiple : U64) :
    check_round_up_u64 val multiple ⦃ res =>
      match res with
      | none =>
          multiple.val = 0 ∨
          ∀ ab : Nat, val.val ≤ ab → ab % multiple.val = 0 → U64.max < ab
      | some b =>
          0 < multiple.val ∧
          val.val ≤ b.val ∧
          b.val % multiple.val = 0 ∧
          ∀ ab : Nat, val.val ≤ ab → ab % multiple.val = 0 → b.val ≤ ab ⦄ := by
  unfold check_round_up_u64
  split
  · rename_i hzero
    simp only [WP.spec_ok]
    left; scalar_tac
  · rename_i hnz
    have hm_pos : 0 < multiple.val := by scalar_tac
    step as ⟨rem, hrem⟩
    split
    · rename_i hrem0
      simp only [WP.spec_ok]
      refine ⟨hm_pos, le_refl _, ?_, ?_⟩
      · have : rem.val = 0 := by scalar_tac
        omega
      · intro ab hab _; exact hab
    · rename_i hrem_nz
      have hrem_pos : 0 < rem.val := by scalar_tac
      have hrem_lt : rem.val < multiple.val := by
        rw [hrem]; exact Nat.mod_lt _ hm_pos
      step as ⟨delta, hdelta⟩
      have hdle : delta.val ≤ U64.rMax := by rw [u64_rmax_eq]; exact u64_le_max delta
      step as ⟨i, hi⟩
      rw [u64_rmax_eq] at hi
      have hmin_aligned : ∀ ab : Nat, val.val ≤ ab → ab % multiple.val = 0 →
          val.val + delta.val ≤ ab := by
        intro ab hab hmod
        have hval_eq : val.val = (val.val / multiple.val) * multiple.val + rem.val := by
          rw [hrem, Nat.mul_comm]; exact (Nat.div_add_mod val.val multiple.val).symm
        have hab_eq : ab = (ab / multiple.val) * multiple.val := by
          have := Nat.div_add_mod ab multiple.val
          rw [hmod, Nat.add_zero, Nat.mul_comm] at this
          exact this.symm
        have hq : val.val / multiple.val < ab / multiple.val := by
          by_contra hle
          have hle' : ab / multiple.val ≤ val.val / multiple.val := Nat.le_of_not_lt hle
          have hmul : (ab / multiple.val) * multiple.val ≤ (val.val / multiple.val) * multiple.val :=
            Nat.mul_le_mul_right multiple.val hle'
          omega
        have hq1 : (val.val / multiple.val + 1) * multiple.val ≤ (ab / multiple.val) * multiple.val :=
          Nat.mul_le_mul_right multiple.val hq
        rw [Nat.add_mul, Nat.one_mul] at hq1
        omega
      split
      · rename_i hgt
        simp only [WP.spec_ok]
        right
        intro ab hab hmod
        have := hmin_aligned ab hab hmod
        have hgt' : i.val < val.val := by scalar_tac
        omega
      · rename_i hle
        have hle' : val.val ≤ i.val := by scalar_tac
        have hdm : delta.val ≤ U64.max := u64_le_max delta
        have hsum : val.val + delta.val ≤ U64.max := by omega
        step as ⟨i1, hi1⟩
        refine ⟨hm_pos, by omega, ?_, ?_⟩
        · have hval_eq : val.val + delta.val = (val.val / multiple.val + 1) * multiple.val := by
            have := Nat.div_add_mod val.val multiple.val
            rw [Nat.add_mul, Nat.one_mul, Nat.mul_comm]
            omega
          rw [hi1, hval_eq, Nat.mul_mod_left]
        · intro ab hab hmod
          have := hmin_aligned ab hab hmod
          omega

-- ============================================================================
-- Section 3: Vec & Slice Helper Specs
-- ============================================================================

private theorem vec_insert_at_spec (v : alloc.vec.Vec Region) (idx : Usize) (val : Region)
    (hidx : idx.val ≤ v.val.length) (hcap : v.val.length < Usize.max) :
    vec_insert_at v idx val ⦃ v' =>
      v'.val = v.val.take idx.val ++ val :: v.val.drop idx.val ⦄ := by
  unfold vec_insert_at
  step as ⟨v1, hv1⟩
  have hv1_len : v1.val.length = v.val.length + 1 := by simp [hv1]
  have hv1_len_u : (alloc.vec.Vec.len v1).val = v.val.length + 1 := by
    rw [vec_len_val, hv1_len]
  step as ⟨i1, hi1⟩
  have hi1_val : i1.val = v.val.length := by omega
  have hloop :
      vec_insert_at_loop v1 idx i1 ⦃ v2 =>
        ∃ (hv2_len : v2.val.length = v.val.length + 1),
          (∀ k (hk : k < idx.val), v2.val[k]'(by omega) = v.val[k]'(by omega)) ∧
          (∀ k (hk : k < v.val.length + 1) (hgt : idx.val < k),
            v2.val[k]'(by omega) = v.val[k - 1]'(by omega)) ⦄ := by
    unfold vec_insert_at_loop
    let inv : (alloc.vec.Vec Region × Usize) → Prop := fun (vc, ic) =>
      ∃ (hlen : vc.val.length = v.val.length + 1) (hle1 : idx.val ≤ ic.val) (hle2 : ic.val ≤ v.val.length),
        (∀ k (hk : k < ic.val), vc.val[k]'(by omega) = v.val[k]'(by omega)) ∧
        (∀ k (hk : k < v.val.length + 1) (hgt : ic.val < k),
          vc.val[k]'(by omega) = v.val[k - 1]'(by omega))
    apply loop.spec_decr_nat (fun s => s.2.val) inv
    · rintro ⟨vc, ic⟩ ⟨hlen, hle1, hle2, hlt, hgt⟩
      dsimp only
      unfold vec_insert_at_loop.body
      split
      · rename_i hcmp
        have hic_gt : idx.val < ic.val := by scalar_tac
        step as ⟨ic1, hic1⟩
        have hic1_lt : ic1.val < vc.length := by simp [alloc.vec.Vec.length]; omega
        step as ⟨r, hr⟩
        have hic_lt : ic.val < vc.length := by simp [alloc.vec.Vec.length]; omega
        step as ⟨_, back, _, hback⟩
        subst hback
        refine ⟨⟨by simp [hlen], by omega, by omega, ?_, ?_⟩, by omega⟩
        · intro k hkl
          simp only [alloc.vec.Vec.set_val_eq]
          rw [List.getElem_set_ne (by omega)]
          exact hlt k (by omega)
        · intro k hk hkg
          simp only [alloc.vec.Vec.set_val_eq]
          by_cases hkeq : k = ic.val
          · subst hkeq
            rw [List.getElem_set_self, hr]
            have h1 := hlt ic1.val (by omega)
            simpa [hic1] using h1
          · rw [List.getElem_set_ne (by omega)]
            exact hgt k hk (by omega)
      · rename_i hcmp
        simp only [WP.spec_ok]
        have heq : ic.val = idx.val := by scalar_tac
        refine ⟨hlen, ?_, ?_⟩
        · intro k hkl; exact hlt k (by omega)
        · intro k hk hkg; exact hgt k hk (by omega)
    · refine ⟨hv1_len, by omega, by omega, ?_, ?_⟩
      · intro k hkl
        have hkl' : k < v.val.length := by omega
        simp [hv1, List.getElem_append_left hkl']
      · intro k hk hkg; omega
  apply WP.spec_bind hloop
  rintro v2 ⟨hv2_len, hv2_lt, hv2_gt⟩
  have hidx_lt : idx.val < v2.length := by simp [alloc.vec.Vec.length]; omega
  step as ⟨_, back, _, hback⟩
  subst hback
  apply List.ext_getElem
  · simp [hv2_len, length_insert_split v.val idx.val val hidx]
  · intro k hk1 hk2
    rw [getElem_insert_split v.val idx.val val hidx k hk2]
    simp only [alloc.vec.Vec.set_val_eq]
    by_cases hlt : k < idx.val
    · simp only [hlt, ↓reduceDIte]
      rw [List.getElem_set_ne (by omega)]
      exact hv2_lt k hlt
    · simp only [hlt, ↓reduceDIte]
      by_cases heq : k = idx.val
      · subst heq
        simp [List.getElem_set_self]
      · simp only [heq, ↓reduceDIte]
        rw [List.getElem_set_ne (by omega)]
        exact hv2_gt k (by simp [hv2_len] at hk1; omega) (by omega)

private theorem vec_remove_at_spec (v : alloc.vec.Vec Region) (idx : Usize)
    (hidx : idx.val < v.val.length) :
    vec_remove_at v idx ⦃ removed v' =>
      removed = v.val[idx.val] ∧
      v'.val = v.val.take idx.val ++ v.val.drop (idx.val + 1) ⦄ := by
  unfold vec_remove_at
  have hidx_len : idx.val < v.length := by simpa [alloc.vec.Vec.length] using hidx
  step as ⟨removed, hremoved⟩
  have hv_len_u : (alloc.vec.Vec.len v).val = v.val.length := vec_len_val v
  step as ⟨last, hlast⟩
  have hlast_val : last.val = v.val.length - 1 := by omega
  have hloop :
      vec_remove_at_loop v last idx ⦃ v1 =>
        ∃ (hv1_len : v1.val.length = v.val.length),
          (∀ k (hk : k < idx.val), v1.val[k]'(by omega) = v.val[k]'(by omega)) ∧
          (∀ k (hk1 : idx.val ≤ k) (hk2 : k < last.val),
            v1.val[k]'(by omega) = v.val[k + 1]'(by omega)) ⦄ := by
    unfold vec_remove_at_loop
    let inv : (alloc.vec.Vec Region × Usize) → Prop := fun (vc, ic) =>
      ∃ (hlen : vc.val.length = v.val.length) (hle1 : idx.val ≤ ic.val) (hle2 : ic.val ≤ last.val),
        (∀ k (hk : k < idx.val), vc.val[k]'(by omega) = v.val[k]'(by omega)) ∧
        (∀ k (hk1 : idx.val ≤ k) (hk2 : k < ic.val),
          vc.val[k]'(by omega) = v.val[k + 1]'(by omega)) ∧
        (∀ k (hk1 : ic.val ≤ k) (hk2 : k < v.val.length),
          vc.val[k]'(by omega) = v.val[k]'hk2)
    apply loop.spec_decr_nat (fun s => last.val - s.2.val) inv
    · rintro ⟨vc, ic⟩ ⟨hlen, hle1, hle2, hlt, hmid, hge⟩
      dsimp only
      unfold vec_remove_at_loop.body
      split
      · rename_i hcmp
        have hic_lt_last : ic.val < last.val := by scalar_tac
        have hlast_le : last.val ≤ Usize.max := usize_le_max last
        step as ⟨ic1, hic1⟩
        have hic1_lt : ic1.val < vc.length := by simp [alloc.vec.Vec.length]; omega
        step as ⟨r, hr⟩
        have hic_lt : ic.val < vc.length := by simp [alloc.vec.Vec.length]; omega
        step as ⟨_, back, _, hback⟩
        subst hback
        refine ⟨⟨by simp [hlen], by omega, by omega, ?_, ?_, ?_⟩, by omega⟩
        · intro k hkl
          simp only [alloc.vec.Vec.set_val_eq]
          rw [List.getElem_set_ne (by omega)]
          exact hlt k hkl
        · intro k hk1 hk2
          simp only [alloc.vec.Vec.set_val_eq]
          by_cases hkeq : k = ic.val
          · subst hkeq
            rw [List.getElem_set_self, hr]
            have h1 := hge ic1.val (by omega) (by omega)
            simpa [hic1] using h1
          · rw [List.getElem_set_ne (by omega)]
            exact hmid k hk1 (by omega)
        · intro k hk1 hk2
          simp only [alloc.vec.Vec.set_val_eq]
          rw [List.getElem_set_ne (by omega)]
          exact hge k (by omega) hk2
      · rename_i hcmp
        simp only [WP.spec_ok]
        have heq : ic.val = last.val := by scalar_tac
        refine ⟨hlen, hlt, ?_⟩
        intro k hk1 hk2
        exact hmid k hk1 (by omega)
    · refine ⟨rfl, le_refl _, by omega, ?_, ?_, ?_⟩
      · intro k _; rfl
      · intro k _ _; omega
      · intro k _ _; rfl
  apply WP.spec_bind hloop
  rintro v1 ⟨hv1_len, hv1_lt, hv1_mid⟩
  have hclone : Region.Insts.CoreCloneClone.clone removed = ok removed := rfl
  apply WP.spec_bind (alloc.vec.Vec.resize_spec Region.Insts.CoreCloneClone v1 last removed hclone)
  intro v2 hv2
  simp only [WP.spec_ok, WP.uncurry'_pair]
  refine ⟨hremoved, ?_⟩
  have hv2_take : v2.val = v1.val.take last.val := by
    rw [hv2]
    unfold List.resize
    have hsub : last.val - v1.val.length = 0 := by omega
    simp [hsub]
  rw [hv2_take]
  apply List.ext_getElem
  · simp [hv1_len, length_erase_split v.val idx.val hidx]; omega
  · intro k hk1 hk2
    rw [getElem_erase_split v.val idx.val hidx k hk2, List.getElem_take]
    by_cases hlt : k < idx.val
    · simp only [hlt, ↓reduceDIte]
      exact hv1_lt k hlt
    · simp only [hlt, ↓reduceDIte]
      have hklast : k < last.val := by simp [length_erase_split v.val idx.val hidx] at hk2; omega
      exact hv1_mid k (by omega) hklast

private theorem lower_bound_base_spec (v : Slice Region) (base : U64) :
    lower_bound_base v base ⦃ idx =>
      ∃ (hidx_le : idx.val ≤ v.val.length),
        (∀ j (hj : j < idx.val), (v.val[j]'(by omega)).base.val < base.val) ∧
        (∀ h : idx.val < v.val.length, base.val ≤ v.val[idx.val].base.val) ⦄ := by
  unfold lower_bound_base lower_bound_base_loop
  let inv : Usize → Prop := fun i =>
    ∃ (hile : i.val ≤ v.val.length),
      ∀ j (hj : j < i.val), (v.val[j]'(by omega)).base.val < base.val
  apply loop.spec_decr_nat (fun i => v.val.length - i.val) inv
  · intro i ⟨hile, hlt⟩
    unfold lower_bound_base_loop.body
    dsimp only
    split
    · rename_i hcmp
      have hilt : i.val < v.val.length := by scalar_tac
      have hilt' : i.val < v.length := by simpa [Slice.length] using hilt
      step as ⟨r, hr⟩
      split
      · rename_i hge
        simp only [WP.spec_ok]
        refine ⟨hile, hlt, ?_⟩
        intro _; rw [← hr]; scalar_tac
      · rename_i hnlt
        have hvmax : v.val.length ≤ Usize.max := v.property
        step as ⟨i2, hi2⟩
        refine ⟨⟨by omega, ?_⟩, by omega⟩
        intro j hj
        by_cases hjeq : j = i.val
        · subst hjeq; rw [← hr]; scalar_tac
        · exact hlt j (by omega)
    · rename_i hcmp
      simp only [WP.spec_ok]
      have hieq : i.val = v.val.length := by scalar_tac
      refine ⟨by scalar_tac, ?_, ?_⟩
      · intro j hj
        have : j < i.val := by scalar_tac
        exact hlt j this
      · intro h; scalar_tac
  · exact ⟨Nat.zero_le _, by intro j hj; simp at hj⟩

private theorem sortedCoalesced_to_sortedDisjoint {l : List Region} (hs : SortedCoalesced l) :
    SortedDisjoint l := by
  rw [sortedDisjoint_iff_idx]
  rw [sortedCoalesced_iff_idx] at hs
  exact ⟨hs.1, fun i hi => Nat.le_of_lt (hs.2 i hi)⟩

private theorem list_set_eq_erase_insert {α : Type} (l : List α) (idx : Nat) (x : α)
    (hidx : idx < l.length) :
    l.set idx x =
      (l.take idx ++ l.drop (idx + 1)).take idx ++ x :: (l.take idx ++ l.drop (idx + 1)).drop idx := by
  have htake : (l.take idx).length = idx := List.length_take_of_le (Nat.le_of_lt hidx)
  rw [List.take_append_of_le_length (by omega), List.take_take, Nat.min_self,
      List.drop_append_of_le_length (by omega), List.drop_eq_nil_of_le (by omega), List.nil_append]
  apply List.ext_getElem
  · simp; omega
  · intro n hn1 hn2
    by_cases hlt : n < idx
    · rw [List.getElem_set_ne (by omega), List.getElem_append_left (by omega), List.getElem_take]
    · by_cases heq : n = idx
      · subst heq
        simp [htake]
      · rw [List.getElem_set_ne (by omega), List.getElem_append_right (by omega)]
        simp only [htake]
        have hn_lt : n < l.length := by simpa using hn1
        have h1 : (x :: l.drop (idx + 1))[n - idx]'(by simp only [List.length_cons, List.length_drop]; omega) =
            (x :: l.drop (idx + 1))[(n - idx - 1) + 1]'(by simp only [List.length_cons, List.length_drop]; omega) := by
          congr 1; omega
        rw [h1, List.getElem_cons_succ, List.getElem_drop]
        congr 1; omega

private theorem has_overlap_spec (v : Slice Region) (base end_ : U64)
    (hsorted : SortedDisjoint v.val) :
    has_overlap v base end_ ⦃ b =>
      b = true ↔ ∃ r ∈ v.val, r.base.val < end_.val ∧ base.val < RegionEnd r ⦄ := by
  unfold has_overlap has_overlap_loop
  let inv : Usize → Prop := fun i =>
    ∃ (hile : i.val ≤ v.val.length),
      ∀ j (hj : j < i.val),
        ¬ ((v.val[j]'(by omega)).base.val < end_.val ∧ base.val < RegionEnd (v.val[j]'(by omega)))
  apply loop.spec_decr_nat (fun i => v.val.length - i.val) inv
  · intro i ⟨hile, hno⟩
    unfold has_overlap_loop.body
    dsimp only
    split
    · rename_i hcmp
      have hilt : i.val < v.val.length := by scalar_tac
      have hilt' : i.val < v.length := by simpa [Slice.length] using hilt
      step as ⟨r, hr⟩
      have hrv : RegionValid r := by
        rw [hr]; exact sortedDisjoint_mem_valid hsorted (List.getElem_mem hilt)
      have hvmax : v.val.length ≤ Usize.max := v.property
      split
      · rename_i hge
        simp only [WP.spec_ok]
        constructor
        · intro h; cases h
        · rintro ⟨r', hr', hlt_e, hlt_b⟩
          obtain ⟨j, hj, rfl⟩ := List.getElem_of_mem hr'
          by_cases hji : j < i.val
          · exact False.elim (hno j hji ⟨hlt_e, hlt_b⟩)
          · by_cases hjeq : j = i.val
            · subst hjeq; rw [← hr] at hlt_e; exfalso; scalar_tac
            · have hblt := sortedDisjoint_base_lt_of_lt hsorted hilt hj (by omega)
              rw [← hr] at hblt; exfalso; scalar_tac
      · rename_i hlt_e
        have hsum : r.base.val + r.size.val ≤ U64.max := hrv.2
        step as ⟨r_end, hr_end⟩
        split
        · rename_i hlt_b
          simp only [WP.spec_ok]
          constructor
          · intro _
            refine ⟨r, by rw [hr]; exact List.getElem_mem hilt, ?_, ?_⟩
            · scalar_tac
            · simp only [RegionEnd]; scalar_tac
          · intro _; trivial
        · rename_i hge_b
          step as ⟨i2, hi2⟩
          refine ⟨⟨by omega, ?_⟩, by omega⟩
          intro j hj
          by_cases hjeq : j = i.val
          · subst hjeq
            rw [← hr]
            rintro ⟨_, hb⟩
            simp only [RegionEnd] at hb
            scalar_tac
          · exact hno j (by omega)
    · rename_i hcmp
      simp only [WP.spec_ok]
      have hieq : i.val = v.val.length := by scalar_tac
      constructor
      · intro h; cases h
      · rintro ⟨r, hmem, hov⟩
        obtain ⟨j, hj, rfl⟩ := List.getElem_of_mem hmem
        exact (hno j (by omega) hov).elim
  · exact ⟨Nat.zero_le _, by intro j hj; simp at hj⟩

private theorem fit_in_region_spec (avail : Region) (size alignment : U64)
    (hvalid : RegionValid avail) (halign : 0 < alignment.val) :
    fit_in_region avail size alignment ⦃ res =>
      match res with
      | none => ¬ CanFitInRegion avail size.val alignment.val
      | some b =>
          avail.base.val ≤ b.val ∧
          b.val % alignment.val = 0 ∧
          b.val + size.val ≤ RegionEnd avail ∧
          CanFitInRegion avail size.val alignment.val ⦄ := by
  unfold fit_in_region
  split
  · rename_i hlt
    simp only [WP.spec_ok]
    rintro ⟨ab, h1, _, h3⟩
    simp only [RegionEnd] at h3
    scalar_tac
  · rename_i hge
    have hsum : avail.base.val + avail.size.val ≤ U64.max := hvalid.2
    step as ⟨avail_end, havail_end⟩
    apply WP.spec_bind (check_round_up_u64_spec avail.base alignment)
    intro o ho
    cases o with
    | none =>
      simp only [WP.spec_ok]
      rcases ho with hzero | hbig
      · omega
      · rintro ⟨ab, h1, h2, h3⟩
        have := hbig ab h1 h2
        simp only [RegionEnd] at h3
        omega
    | some b =>
      obtain ⟨_, hb_ge, hb_mod, hb_min⟩ := ho
      apply WP.spec_bind (checked_add_u64_spec b size)
      intro o1 ho1
      cases o1 with
      | none =>
        simp only [WP.spec_ok]
        rintro ⟨ab, h1, h2, h3⟩
        have := hb_min ab h1 h2
        simp only [RegionEnd] at h3
        omega
      | some e =>
        obtain ⟨he_val, _⟩ := ho1
        by_cases hle : e ≤ avail_end
        · simp only [hle, ↓reduceIte, WP.spec_ok]
          have hle' : b.val + size.val ≤ RegionEnd avail := by
            simp only [RegionEnd]; scalar_tac
          exact ⟨hb_ge, hb_mod, hle', ⟨b.val, hb_ge, hb_mod, hle'⟩⟩
        · simp only [hle, ↓reduceIte, WP.spec_ok]
          rintro ⟨ab, h1, h2, h3⟩
          have := hb_min ab h1 h2
          simp only [RegionEnd] at h3
          scalar_tac

private theorem find_best_fit_spec (available : Slice Region) (size alignment : U64)
    (hsorted : SortedCoalesced available.val) (halign : 0 < alignment.val) :
    find_best_fit available size alignment ⦃ res =>
      match res with
      | none => True
      | some (idx, ab) =>
          ∃ (hidx : idx.val < available.val.length),
            let orig := available.val[idx.val]
            orig.base.val ≤ ab.val ∧
            ab.val % alignment.val = 0 ∧
            ab.val + size.val ≤ RegionEnd orig ∧
            IsBestFit available.val size.val alignment.val orig ⦄ := by
  unfold find_best_fit find_best_fit_loop
  let inv : (Option BestFit × Usize) → Prop := fun (best, i) =>
    ∃ (hile : i.val ≤ available.val.length),
      match best with
      | none => ∀ j (hj : j < i.val), ¬ CanFitInRegion (available.val[j]'(by omega)) size.val alignment.val
      | some cur =>
          ∃ (hidx : cur.idx.val < i.val),
            let orig := available.val[cur.idx.val]'(by omega)
            cur.avail_size = orig.size ∧
            orig.base.val ≤ cur.aligned_base.val ∧
            cur.aligned_base.val % alignment.val = 0 ∧
            cur.aligned_base.val + size.val ≤ RegionEnd orig ∧
            CanFitInRegion orig size.val alignment.val ∧
            ∀ j (hj : j < i.val), CanFitInRegion (available.val[j]'(by omega)) size.val alignment.val →
              orig.size.val < (available.val[j]'(by omega)).size.val ∨
              (orig.size.val = (available.val[j]'(by omega)).size.val ∧
                orig.base.val ≤ (available.val[j]'(by omega)).base.val)
  have hloop :
      loop (fun (best1, i1) => find_best_fit_loop.body available size alignment best1 i1)
        (none, 0#usize)
        ⦃ best =>
          match best with
          | none => True
          | some cur =>
              ∃ (hidx : cur.idx.val < available.val.length),
                let orig := available.val[cur.idx.val]
                orig.base.val ≤ cur.aligned_base.val ∧
                cur.aligned_base.val % alignment.val = 0 ∧
                cur.aligned_base.val + size.val ≤ RegionEnd orig ∧
                IsBestFit available.val size.val alignment.val orig ⦄ := by
    apply loop.spec_decr_nat (fun s => available.val.length - s.2.val) inv
    · rintro ⟨best, i⟩ ⟨hile, hbest⟩
      dsimp only
      unfold find_best_fit_loop.body
      dsimp only
      split
      · rename_i hcmp
        have hilt : i.val < available.val.length := by scalar_tac
        have hilt' : i.val < available.length := by simpa [Slice.length] using hilt
        step as ⟨avail, havail⟩
        have hrv : RegionValid avail :=
          sortedCoalesced_mem_valid hsorted (by rw [havail]; exact List.getElem_mem hilt)
        apply WP.spec_bind (fit_in_region_spec avail size alignment hrv halign)
        intro o ho
        have hvmax : available.val.length ≤ Usize.max := available.property
        cases o with
        | none =>
          simp only [bind_ok]
          step as ⟨i2, hi2⟩
          refine ⟨⟨by omega, ?_⟩, by omega⟩
          cases best with
          | none =>
            intro j hj
            by_cases hjeq : j = i.val
            · subst hjeq; rw [← havail]; exact ho
            · exact hbest j (by omega)
          | some cur =>
            obtain ⟨hidx, hsize, hb1, hb2, hb3, hfit, hopt⟩ := hbest
            refine ⟨by omega, hsize, hb1, hb2, hb3, hfit, ?_⟩
            intro j hj hfitj
            by_cases hjeq : j = i.val
            · subst hjeq; rw [← havail] at hfitj; exact (ho hfitj).elim
            · exact hopt j (by omega) hfitj
        | some ab =>
          obtain ⟨hab1, hab2, hab3, hfit_avail⟩ := ho
          cases best with
          | none =>
            apply WP.spec_bind
              (Pₘ := fun best1 => best1 = some ({ idx := i, avail_size := avail.size, aligned_base := ab } : BestFit))
            · apply WP.spec_bind (Pₘ := fun p => p = (avail, true))
              · exact (WP.spec_ok _).mpr rfl
              · rintro ⟨a1, t1⟩ h; cases h; simp [WP.spec_ok]
            · rintro _ rfl
              step as ⟨i2, hi2⟩
              refine ⟨⟨by omega, ?_⟩, by omega⟩
              dsimp only
              refine ⟨by omega, by simp [havail], ?_, hab2, ?_, ?_, ?_⟩
              · simpa [havail] using hab1
              · simpa [havail] using hab3
              · simpa [havail] using hfit_avail
              · intro j hj hfitj
                by_cases hjeq : j = i.val
                · subst hjeq; right; exact ⟨rfl, le_refl _⟩
                · exact (hbest j (by omega) hfitj).elim
          | some cur =>
            obtain ⟨hidx, hsize, hb1, hb2, hb3, hfit_cur, hopt⟩ := hbest
            by_cases hlt : avail.size < cur.avail_size
            · apply WP.spec_bind
                (Pₘ := fun best1 => best1 = some ({ idx := i, avail_size := avail.size, aligned_base := ab } : BestFit))
              · apply WP.spec_bind (Pₘ := fun p => p = (avail, decide (avail.size < cur.avail_size)))
                · exact (WP.spec_ok _).mpr rfl
                · rintro ⟨a1, t1⟩ h; cases h; simp [hlt, WP.spec_ok]
              · rintro _ rfl
                step as ⟨i2, hi2⟩
                refine ⟨⟨by omega, ?_⟩, by omega⟩
                dsimp only
                refine ⟨by omega, by simp [havail], ?_, hab2, ?_, ?_, ?_⟩
                · simpa [havail] using hab1
                · simpa [havail] using hab3
                · simpa [havail] using hfit_avail
                · intro j hj hfitj
                  by_cases hjeq : j = i.val
                  · subst hjeq; right; exact ⟨rfl, le_refl _⟩
                  · left
                    have hcur_le := hopt j (by omega) hfitj
                    have hlt' : available.val[i.val].size.val < available.val[cur.idx.val].size.val := by
                      rw [← havail, ← hsize]; scalar_tac
                    rcases hcur_le with h1 | ⟨h1, _⟩ <;> omega
            · apply WP.spec_bind (Pₘ := fun best1 => best1 = some cur)
              · apply WP.spec_bind (Pₘ := fun p => p = (avail, decide (avail.size < cur.avail_size)))
                · exact (WP.spec_ok _).mpr rfl
                · rintro ⟨a1, t1⟩ h; cases h; simp [hlt, WP.spec_ok]
              · rintro _ rfl
                step as ⟨i2, hi2⟩
                refine ⟨⟨by omega, ?_⟩, by omega⟩
                refine ⟨by omega, hsize, hb1, hb2, hb3, hfit_cur, ?_⟩
                intro j hj hfitj
                by_cases hjeq : j = i.val
                · subst hjeq
                  have hle' : available.val[cur.idx.val].size.val ≤ available.val[i.val].size.val := by
                    rw [← havail, ← hsize]; scalar_tac
                  by_cases hstrict : available.val[cur.idx.val].size.val < available.val[i.val].size.val
                  · exact Or.inl hstrict
                  · right
                    refine ⟨by omega, ?_⟩
                    exact Nat.le_of_lt (sortedCoalesced_base_lt_of_lt hsorted (by omega) hilt hidx)
                · exact hopt j (by omega) hfitj
      · rename_i hcmp
        simp only [WP.spec_ok]
        have hieq : i.val = available.val.length := by scalar_tac
        cases best with
        | none => trivial
        | some cur =>
          obtain ⟨hidx, _, hb1, hb2, hb3, hfit, hopt⟩ := hbest
          refine ⟨by omega, hb1, hb2, hb3, List.getElem_mem _, hfit, ?_⟩
          intro other hmem hfit_other
          obtain ⟨j, hj, rfl⟩ := List.getElem_of_mem hmem
          exact hopt j (by omega) hfit_other
    · exact ⟨Nat.zero_le _, by intro j hj; simp at hj⟩
  apply WP.spec_bind hloop
  intro best hbest
  cases best with
  | none => simp [WP.spec_ok]
  | some cur => simp [WP.spec_ok]; exact hbest

-- ============================================================================
-- Section 4: `insert_and_coalesce_available` Spec
-- ============================================================================

private theorem insert_and_coalesce_available_spec
    (bk : RegionBookkeeper) (base end_ : U64)
    (hsorted : SortedCoalesced bk.available.val)
    (hcap : bk.available.val.length < Usize.max)
    (hlt : base.val < end_.val)
    (hno_ov : ∀ r ∈ bk.available.val, ¬ (r.base.val < end_.val ∧ base.val < RegionEnd r)) :
    RegionBookkeeper.insert_and_coalesce_available bk base end_ ⦃ bk' =>
      bk'.allocated = bk.allocated ∧
      bk'.allocated_bytes = bk.allocated_bytes ∧
      SortedCoalesced bk'.available.val ∧
      ∀ addr, InRegionList bk'.available.val addr ↔
        (InRegionList bk.available.val addr ∨ (base.val ≤ addr ∧ addr < end_.val)) ⦄ := by
  unfold RegionBookkeeper.insert_and_coalesce_available
  apply WP.spec_bind (lower_bound_base_spec (alloc.vec.Vec.deref bk.available) base)
  intro idx ⟨hidx_le, hidx_lt, hidx_ge⟩
  have hderef : (alloc.vec.Vec.deref bk.available).val = bk.available.val := vec_deref_val bk.available
  simp only [hderef] at hidx_le hidx_lt hidx_ge
  -- Establish non-overlap bounds relative to `idx`:
  have hprev_end_le : ∀ j (hj : j < idx.val), RegionEnd (bk.available.val[j]'(by omega)) ≤ base.val := by
    intro j hj
    have hbj := hidx_lt j hj
    have hno := hno_ov _ (List.getElem_mem (show j < bk.available.val.length by omega))
    omega
  have hnext_base_ge : ∀ j (hj : j < bk.available.val.length), idx.val ≤ j →
      end_.val ≤ bk.available.val[j].base.val := by
    intro j hj hge
    have hbj : base.val ≤ bk.available.val[j].base.val := by
      by_cases heq : idx.val = j
      · subst heq; exact hidx_ge hj
      · have h1 := hidx_ge (show idx.val < bk.available.val.length by omega)
        have h2 := sortedCoalesced_base_lt_of_lt hsorted
          (show idx.val < bk.available.val.length by omega) hj (by omega)
        omega
    have hrv := sortedCoalesced_mem_valid hsorted (List.getElem_mem hj)
    have hno := hno_ov _ (List.getElem_mem hj)
    simp only [RegionValid, RegionEnd] at *
    omega
  -- Step 1: check `merge_prev`
  apply WP.spec_bind
    (Pₘ := fun mp : Bool => mp = true ↔ ∃ (hpos : 0 < idx.val),
      RegionEnd (bk.available.val[idx.val - 1]'(by omega)) = base.val)
  · split
    · rename_i hpos
      have hidx_pos : 0 < idx.val := by scalar_tac
      step as ⟨i, hi⟩
      have hi_lt : i.val < bk.available.length := by simp [alloc.vec.Vec.length]; omega
      step as ⟨r, hr⟩
      step as ⟨r1, hr1⟩
      have hr_eq : r1 = r := by rw [hr1, hr]
      have hrv : RegionValid r :=
        sortedCoalesced_mem_valid hsorted (by rw [hr]; exact List.getElem_mem (by omega))
      have hsum : r.base.val + r.size.val ≤ U64.max := hrv.2
      rw [hr_eq]
      step as ⟨i2, hi2⟩
      simp only [decide_eq_true_eq]
      constructor
      · intro heq
        refine ⟨hidx_pos, ?_⟩
        have : bk.available.val[idx.val - 1]'(by omega) = r := by simpa [hi] using hr.symm
        rw [this]; simp only [RegionEnd]; scalar_tac
      · rintro ⟨_, heq⟩
        have : bk.available.val[idx.val - 1]'(by omega) = r := by simpa [hi] using hr.symm
        rw [this] at heq; simp only [RegionEnd] at heq
        apply UScalar.eq_of_val_eq; omega
    · rename_i hnpos
      simp only [WP.spec_ok]
      constructor
      · intro h; cases h
      · rintro ⟨hpos, _⟩; scalar_tac
  intro merge_prev hmp
  -- Step 2: check `merge_next`
  apply WP.spec_bind
    (Pₘ := fun mn : Bool => mn = true ↔ ∃ (hlt_idx : idx.val < bk.available.val.length),
      bk.available.val[idx.val].base.val = end_.val)
  · split
    · rename_i hlt_c
      have hidx_lt' : idx.val < bk.available.val.length := by scalar_tac
      have hidx_lt'' : idx.val < bk.available.length := by simpa [alloc.vec.Vec.length] using hidx_lt'
      step as ⟨r, hr⟩
      simp only [decide_eq_true_eq]
      constructor
      · intro heq
        refine ⟨hidx_lt', ?_⟩
        rw [← hr]; exact congrArg UScalar.val heq
      · rintro ⟨_, heq⟩
        rw [← hr] at heq; exact UScalar.eq_of_val_eq heq
    · rename_i hnlt
      simp only [WP.spec_ok]
      constructor
      · intro h; cases h
      · rintro ⟨hlt_idx, _⟩; scalar_tac
  intro merge_next hmn
  -- Step 3: 4-way dispatch
  split
  · rename_i hmp_t
    obtain ⟨hidx_pos, hprev_touch⟩ := hmp.mp hmp_t
    have hprev_lt : idx.val - 1 < bk.available.val.length := by omega
    have hprev_v : RegionValid (bk.available.val[idx.val - 1]'hprev_lt) :=
      sortedCoalesced_mem_valid hsorted (List.getElem_mem hprev_lt)
    split
    · rename_i hmn_t
      obtain ⟨hidx_lt', hnext_touch⟩ := hmn.mp hmn_t
      have hnext_v : RegionValid (bk.available.val[idx.val]'hidx_lt') :=
        sortedCoalesced_mem_valid hsorted (List.getElem_mem hidx_lt')
      step as ⟨i, hi⟩
      have hi_lt : i.val < bk.available.length := by simp [alloc.vec.Vec.length]; omega
      step as ⟨r, hr⟩
      apply WP.spec_bind (vec_remove_at_spec bk.available idx hidx_lt')
      rintro ⟨next, v1⟩ ⟨hnext_eq, hv1_eq⟩
      have hnext_sum : next.base.val + next.size.val ≤ U64.max := by
        rw [hnext_eq]; exact hnext_v.2
      step as ⟨next_end, hnext_end⟩
      have hr_eq_prev : r = bk.available.val[idx.val - 1]'hprev_lt := by simpa [hi] using hr
      have hr_base_le : r.base.val ≤ next_end.val := by
        have hnb : next.base.val = end_.val := by rw [hnext_eq]; exact hnext_touch
        have := hprev_v.1; have := hnext_v.1
        rw [hr_eq_prev]; simp only [RegionEnd] at hprev_touch; omega
      step as ⟨sz, hsz⟩
      rw [hr_eq_prev] at hsz
      have hlen_er0 := length_erase_split bk.available.val idx.val hidx_lt'
      have hv1_len : v1.val.length = bk.available.val.length - 1 := by rw [hv1_eq]; exact hlen_er0
      have hi_lt_v1 : i.val < v1.length := by simp [alloc.vec.Vec.length]; omega
      step as ⟨_, back, _, hback⟩
      subst hback
      simp only [alloc.vec.Vec.set_val_eq]
      have hv1_sorted : SortedCoalesced v1.val := by
        rw [hv1_eq]; exact sortedCoalesced_erase_split hsorted idx.val hidx_lt'
      have hi_val : i.val = idx.val - 1 := by omega
      have hrv_new : RegionValid { base := r.base, size := sz } := by
        have hnb : next.base.val = end_.val := by rw [hnext_eq]; exact hnext_touch
        have := hprev_v.1; have := hnext_v.1; have := u64_le_max next_end
        rw [hr_eq_prev]; simp only [RegionValid, RegionEnd] at hprev_touch ⊢; omega
      refine ⟨?_, ?_⟩
      · rw [hi_val, list_set_eq_erase_insert v1.val (idx.val - 1) _ (by omega)]
        have hv1_er_sorted : SortedCoalesced (v1.val.take (idx.val - 1) ++ v1.val.drop (idx.val - 1 + 1)) :=
          sortedCoalesced_erase_split hv1_sorted (idx.val - 1) (by omega)
        have hlen_er := length_erase_split v1.val (idx.val - 1) (by omega)
        refine sortedCoalesced_insert_split hv1_er_sorted (idx.val - 1) _ (by omega) hrv_new ?_ ?_
        · intro hpos2
          rw [getElem_erase_split v1.val (idx.val - 1) (by omega) (idx.val - 1 - 1) (by omega)]
          simp only [show idx.val - 1 - 1 < idx.val - 1 by omega, ↓reduceDIte]
          have hget1 : v1.val[idx.val - 1 - 1]'(by omega) = bk.available.val[idx.val - 1 - 1]'(by omega) := by
            simp only [hv1_eq]
            rw [getElem_erase_split bk.available.val idx.val hidx_lt' (idx.val - 1 - 1) (by omega)]
            simp [show idx.val - 1 - 1 < idx.val by omega]
          rw [hget1, hr_eq_prev]
          exact sortedCoalesced_lt_of_lt hsorted (by omega) hprev_lt (by omega)
        · intro hlt2
          rw [getElem_erase_split v1.val (idx.val - 1) (by omega) (idx.val - 1) (by omega)]
          simp only [show ¬ (idx.val - 1 < idx.val - 1) by omega, ↓reduceDIte]
          have hget2 : v1.val[idx.val - 1 + 1]'(by omega) = bk.available.val[idx.val + 1]'(by omega) := by
            simp only [hv1_eq]
            rw [getElem_erase_split bk.available.val idx.val hidx_lt' (idx.val - 1 + 1) (by omega)]
            simp only [show ¬ (idx.val - 1 + 1 < idx.val) by omega, ↓reduceDIte]
            congr 1; omega
          rw [hget2]
          have hgap := sortedCoalesced_lt_of_lt hsorted hidx_lt' (show idx.val + 1 < bk.available.val.length by omega) (by omega)
          have hne_eq : RegionEnd { base := r.base, size := sz } = RegionEnd (bk.available.val[idx.val]'hidx_lt') := by
            simp only [RegionEnd]; rw [hr_eq_prev, ← hnext_eq]
            have hnb : next.base.val = end_.val := by rw [hnext_eq]; exact hnext_touch
            have := hprev_v.1; simp only [RegionEnd] at hprev_touch; omega
          rw [hne_eq]; exact hgap
      · intro addr
        rw [hi_val, list_set_eq_erase_insert v1.val (idx.val - 1) _ (by omega),
            inRegionList_insert_split,
            inRegionList_erase_split_disjoint (idx.val - 1) (by omega)
              (fun j hj hne => sortedCoalesced_disjoint_idx hv1_sorted (by omega) hj hne.symm)]
        have hv1_prev : v1.val[idx.val - 1]'(by omega) = bk.available.val[idx.val - 1]'hprev_lt := by
          simp only [hv1_eq]
          rw [getElem_erase_split bk.available.val idx.val hidx_lt' (idx.val - 1) (by omega)]
          simp [show idx.val - 1 < idx.val by omega]
        rw [hv1_prev, hv1_eq,
            inRegionList_erase_split_disjoint idx.val hidx_lt'
              (fun j hj hne => sortedCoalesced_disjoint_idx hsorted hidx_lt' hj hne.symm)]
        have hne_eq : RegionEnd { base := r.base, size := sz } = RegionEnd (bk.available.val[idx.val]'hidx_lt') := by
          simp only [RegionEnd]; rw [hr_eq_prev, ← hnext_eq]
          have hnb : next.base.val = end_.val := by rw [hnext_eq]; exact hnext_touch
          have := hprev_v.1; simp only [RegionEnd] at hprev_touch; omega
        simp only [InRegion]
        rw [hne_eq, hr_eq_prev]
        simp only [RegionEnd] at hprev_touch hnext_touch ⊢
        have := hprev_v.1; have := hnext_v.1
        have hpe_eq : (bk.available.val[idx.val - 1]'hprev_lt).base.val + (bk.available.val[idx.val - 1]'hprev_lt).size.val = base.val := hprev_touch
        have hnb_eq' : (bk.available.val[idx.val]'hidx_lt').base.val = end_.val := hnext_touch
        constructor
        · rintro (⟨⟨hmem, _⟩, _⟩ | ⟨hb1, hb2⟩)
          · exact Or.inl hmem
          · by_cases h1 : addr < base.val
            · left; refine ⟨bk.available.val[idx.val - 1]'hprev_lt, List.getElem_mem hprev_lt, ?_⟩
              simp only [InRegion, RegionEnd]; omega
            · by_cases h2 : addr < end_.val
              · right; omega
              · left; refine ⟨bk.available.val[idx.val]'hidx_lt', List.getElem_mem hidx_lt', ?_⟩
                simp only [InRegion, RegionEnd]; omega
        · rintro (hmem | ⟨hb1, hb2⟩)
          · by_cases h1 : (bk.available.val[idx.val - 1]'hprev_lt).base.val ≤ addr ∧
                addr < (bk.available.val[idx.val - 1]'hprev_lt).base.val + (bk.available.val[idx.val - 1]'hprev_lt).size.val
            · right; omega
            · by_cases h2 : (bk.available.val[idx.val]'hidx_lt').base.val ≤ addr ∧
                  addr < (bk.available.val[idx.val]'hidx_lt').base.val + (bk.available.val[idx.val]'hidx_lt').size.val
              · right; omega
              · left; exact ⟨⟨hmem, h2⟩, h1⟩
          · right; omega
    · rename_i hmn_t
      step as ⟨i, hi⟩
      have hi_lt : i.val < bk.available.length := by simp [alloc.vec.Vec.length]; omega
      step as ⟨r, hr⟩
      have hr_eq_prev : r = bk.available.val[idx.val - 1]'hprev_lt := by simpa [hi] using hr
      have hrb_le : r.base.val ≤ end_.val := by
        have := hprev_v.1; rw [hr_eq_prev]; simp only [RegionEnd] at hprev_touch; omega
      step as ⟨sz, hsz⟩
      rw [hr_eq_prev] at hsz
      step as ⟨_, back, _, hback⟩
      subst hback
      simp only [alloc.vec.Vec.set_val_eq]
      have hi_val : i.val = idx.val - 1 := by omega
      have hrv_new : RegionValid { base := r.base, size := sz } := by
        have := hprev_v.1; have := u64_le_max end_
        rw [hr_eq_prev]; simp only [RegionValid, RegionEnd] at hprev_touch ⊢; omega
      refine ⟨?_, ?_⟩
      · rw [hi_val, list_set_eq_erase_insert bk.available.val (idx.val - 1) _ hprev_lt]
        have her_sorted := sortedCoalesced_erase_split hsorted (idx.val - 1) hprev_lt
        have hlen_er := length_erase_split bk.available.val (idx.val - 1) hprev_lt
        refine sortedCoalesced_insert_split her_sorted (idx.val - 1) _ (by omega) hrv_new ?_ ?_
        · intro hpos2
          rw [getElem_erase_split bk.available.val (idx.val - 1) hprev_lt (idx.val - 1 - 1) (by omega)]
          simp only [show idx.val - 1 - 1 < idx.val - 1 by omega, ↓reduceDIte]
          rw [hr_eq_prev]
          exact sortedCoalesced_lt_of_lt hsorted (by omega) hprev_lt (by omega)
        · intro hlt2
          rw [getElem_erase_split bk.available.val (idx.val - 1) hprev_lt (idx.val - 1) (by omega)]
          simp only [show ¬ (idx.val - 1 < idx.val - 1) by omega, ↓reduceDIte]
          have hidx_lt' : idx.val < bk.available.val.length := by omega
          have hge := hnext_base_ge idx.val hidx_lt' (le_refl _)
          have hne : bk.available.val[idx.val].base.val ≠ end_.val := by
            intro heq; exact hmn_t (hmn.mpr ⟨hidx_lt', heq⟩)
          have heq_idx : idx.val - 1 + 1 = idx.val := by omega
          have := hprev_v.1
          simp only [heq_idx, RegionEnd] at hprev_touch ⊢; rw [hr_eq_prev]; omega
      · intro addr
        rw [hi_val, list_set_eq_erase_insert bk.available.val (idx.val - 1) _ hprev_lt,
            inRegionList_insert_split,
            inRegionList_erase_split_disjoint (idx.val - 1) hprev_lt
              (fun j hj hne => sortedCoalesced_disjoint_idx hsorted hprev_lt hj hne.symm)]
        simp only [InRegion, RegionEnd, hr_eq_prev]
        have := hprev_v.1; simp only [RegionEnd] at hprev_touch
        constructor
        · rintro (⟨hmem, _⟩ | ⟨hb1, hb2⟩)
          · exact Or.inl hmem
          · by_cases h1 : addr < base.val
            · left; refine ⟨bk.available.val[idx.val - 1]'hprev_lt, List.getElem_mem hprev_lt, ?_⟩
              simp only [InRegion, RegionEnd]; omega
            · right; omega
        · rintro (hmem | ⟨hb1, hb2⟩)
          · by_cases h1 : (bk.available.val[idx.val - 1]'hprev_lt).base.val ≤ addr ∧
                addr < (bk.available.val[idx.val - 1]'hprev_lt).base.val + (bk.available.val[idx.val - 1]'hprev_lt).size.val
            · right; omega
            · left; exact ⟨hmem, h1⟩
          · right; omega
  · rename_i hmp_t
    split
    · rename_i hmn_t
      obtain ⟨hidx_lt', hnext_touch⟩ := hmn.mp hmn_t
      have hnext_v : RegionValid (bk.available.val[idx.val]'hidx_lt') :=
        sortedCoalesced_mem_valid hsorted (List.getElem_mem hidx_lt')
      have hidx_lt'' : idx.val < bk.available.length := by simpa [alloc.vec.Vec.length] using hidx_lt'
      step as ⟨next, hnext⟩
      have hnext_sum : next.base.val + next.size.val ≤ U64.max := by
        rw [hnext]; exact hnext_v.2
      step as ⟨next_end, hnext_end⟩
      have hnb_eq : next.base.val = end_.val := by rw [hnext]; exact hnext_touch
      have hb_le : base.val ≤ next_end.val := by have := hnext_v.1; omega
      step as ⟨sz, hsz⟩
      step as ⟨_, back, _, hback⟩
      subst hback
      simp only [alloc.vec.Vec.set_val_eq]
      have hrv_new : RegionValid { base := base, size := sz } := by
        have := hnext_v.1; have := u64_le_max next_end
        simp only [RegionValid, RegionEnd]; omega
      refine ⟨?_, ?_⟩
      · rw [list_set_eq_erase_insert bk.available.val idx.val _ hidx_lt']
        have her_sorted := sortedCoalesced_erase_split hsorted idx.val hidx_lt'
        have hlen_er := length_erase_split bk.available.val idx.val hidx_lt'
        refine sortedCoalesced_insert_split her_sorted idx.val _ (by omega) hrv_new ?_ ?_
        · intro hpos
          rw [getElem_erase_split bk.available.val idx.val hidx_lt' (idx.val - 1) (by omega)]
          simp only [show idx.val - 1 < idx.val by omega, ↓reduceDIte]
          have hle := hprev_end_le (idx.val - 1) (by omega)
          have hne : RegionEnd (bk.available.val[idx.val - 1]'(by omega)) ≠ base.val := by
            intro heq; exact hmp_t (hmp.mpr ⟨hpos, heq⟩)
          omega
        · intro hlt2
          rw [getElem_erase_split bk.available.val idx.val hidx_lt' idx.val (by omega)]
          simp only [show ¬ (idx.val < idx.val) by omega, ↓reduceDIte]
          have hgap := sortedCoalesced_lt_of_lt hsorted hidx_lt' (by omega) (Nat.lt_succ_self _)
          have hne_eq : RegionEnd { base := base, size := sz } = RegionEnd (bk.available.val[idx.val]'hidx_lt') := by
            simp only [RegionEnd]; rw [← hnext]; omega
          rw [hne_eq]; exact hgap
      · intro addr
        rw [list_set_eq_erase_insert bk.available.val idx.val _ hidx_lt',
            inRegionList_insert_split,
            inRegionList_erase_split_disjoint idx.val hidx_lt'
              (fun j hj hne => sortedCoalesced_disjoint_idx hsorted hidx_lt' hj hne.symm)]
        have hne_eq : RegionEnd { base := base, size := sz } = RegionEnd (bk.available.val[idx.val]'hidx_lt') := by
          simp only [RegionEnd]; rw [← hnext]; omega
        simp only [InRegion, hne_eq]
        have := hnext_v.1; simp only [RegionEnd] at hnext_touch ⊢
        constructor
        · rintro (⟨hmem, _⟩ | ⟨hb1, hb2⟩)
          · exact Or.inl hmem
          · by_cases h1 : addr < end_.val
            · right; omega
            · left; refine ⟨bk.available.val[idx.val]'hidx_lt', List.getElem_mem hidx_lt', ?_⟩
              simp only [InRegion, RegionEnd]; omega
        · rintro (hmem | ⟨hb1, hb2⟩)
          · by_cases h1 : (bk.available.val[idx.val]'hidx_lt').base.val ≤ addr ∧
                addr < (bk.available.val[idx.val]'hidx_lt').base.val + (bk.available.val[idx.val]'hidx_lt').size.val
            · right; omega
            · left; exact ⟨hmem, h1⟩
          · right; omega
    · rename_i hmn_t
      step as ⟨sz, hsz⟩
      apply WP.spec_bind (vec_insert_at_spec bk.available idx { base := base, size := sz } hidx_le (by omega))
      intro v2 hv2
      simp only [WP.spec_ok]
      have hrv_new : RegionValid { base := base, size := sz } := by
        have := u64_le_max end_; simp only [RegionValid, RegionEnd]; omega
      refine ⟨trivial, trivial, ?_, ?_⟩
      · rw [hv2]
        refine sortedCoalesced_insert_split hsorted idx.val _ hidx_le hrv_new ?_ ?_
        · intro hpos
          have hle := hprev_end_le (idx.val - 1) (by omega)
          have hne : RegionEnd (bk.available.val[idx.val - 1]'(by omega)) ≠ base.val := by
            intro heq; exact hmp_t (hmp.mpr ⟨hpos, heq⟩)
          dsimp only; omega
        · intro hlt2
          have hge := hnext_base_ge idx.val hlt2 (le_refl _)
          have hne : bk.available.val[idx.val].base.val ≠ end_.val := by
            intro heq; exact hmn_t (hmn.mpr ⟨hlt2, heq⟩)
          simp only [RegionEnd]; omega
      · intro addr
        rw [hv2, inRegionList_insert_split]
        simp only [InRegion, RegionEnd]
        have : base.val + sz.val = end_.val := by omega
        rw [this]

-- ============================================================================
-- Section 5: Pure List Splitting Lemmas (Shared by `subtract_region` and `get_region`)
-- ============================================================================

private def SplitLeftInv (avail_l : List Region) (avail : Region) (avail_end cut_base cut_end : Nat)
    (v1_l : List Region) (ins_idx : Nat) : Prop :=
  SortedCoalesced v1_l ∧
  v1_l.length ≤ avail_l.length ∧
  ∃ (hins_le : ins_idx ≤ v1_l.length),
    (∀ h : 0 < ins_idx, RegionEnd (v1_l[ins_idx - 1]'(by omega)) < cut_end) ∧
    (∀ h : ins_idx < v1_l.length, avail_end < v1_l[ins_idx].base.val) ∧
    ∀ addr, InRegionList v1_l addr ↔
      ((InRegionList avail_l addr ∧ ¬ InRegion avail addr) ∨
        (avail.base.val ≤ addr ∧ addr < cut_base))

private theorem split_left_some_lem
    {avail_l : List Region} (hsorted : SortedCoalesced avail_l)
    {idx : Nat} (hidx : idx < avail_l.length)
    {avail : Region} (havail_eq : avail = avail_l[idx])
    {cut_base cut_end : U64}
    (hgt : avail.base.val < cut_base.val)
    (hcut_lt : cut_base.val < cut_end.val)
    (hce_le : cut_end.val ≤ RegionEnd avail)
    {i : U64} (hi : i.val = cut_base.val - avail.base.val) :
    let v_l := avail_l.take idx ++ avail_l.drop (idx + 1)
    SplitLeftInv avail_l avail (RegionEnd avail) cut_base.val cut_end.val
      (v_l.take idx ++ { avail with size := i } :: v_l.drop idx) (idx + 1) := by
  intro v_l
  have hlen_er' := length_erase_split avail_l idx hidx
  have hlen_er : v_l.length = avail_l.length - 1 := hlen_er'
  have hv_sorted : SortedCoalesced v_l := sortedCoalesced_erase_split hsorted idx hidx
  have hv_prev_gap : ∀ h : 0 < idx, RegionEnd (v_l[idx - 1]'(by omega)) < avail.base.val := by
    intro hpos
    have hget : v_l[idx - 1]'(by omega) = avail_l[idx - 1]'(by omega) := by
      dsimp only [v_l]
      rw [getElem_erase_split avail_l idx hidx (idx - 1) (by omega)]
      simp [show idx - 1 < idx by omega]
    rw [hget, havail_eq]
    exact sortedCoalesced_lt_of_lt hsorted (show idx - 1 < avail_l.length by omega) hidx (by omega)
  have hv_next_gap : ∀ h : idx < v_l.length, RegionEnd avail < v_l[idx].base.val := by
    intro hlt
    have hget : v_l[idx]'hlt = avail_l[idx + 1]'(by omega) := by
      dsimp only [v_l]
      rw [getElem_erase_split avail_l idx hidx idx (by omega)]; simp
    rw [hget, havail_eq]
    exact sortedCoalesced_lt_of_lt hsorted hidx (by omega) (Nat.lt_succ_self _)
  have hlen_in := length_insert_split v_l idx { avail with size := i } (by omega)
  have hlv : RegionValid { avail with size := i } := by
    simp only [RegionValid, RegionEnd]
    have := u64_le_max cut_base
    exact ⟨by omega, by omega⟩
  refine ⟨?_, by omega, by omega, ?_, ?_, ?_⟩
  · refine sortedCoalesced_insert_split hv_sorted idx _ (by omega) hlv hv_prev_gap ?_
    intro hlt
    have hgap := hv_next_gap hlt
    simp only [RegionEnd] at hce_le hgap ⊢; omega
  · intro _
    have hget : (v_l.take idx ++ { avail with size := i } :: v_l.drop idx)[idx]'(by omega) =
        { avail with size := i } := by
      rw [getElem_insert_split v_l idx _ (by omega) idx (by omega)]; simp
    have hsub : idx + 1 - 1 = idx := by omega
    simp only [hsub, hget, RegionEnd]
    omega
  · intro hlt
    have hget : (v_l.take idx ++ { avail with size := i } :: v_l.drop idx)[idx + 1]'hlt =
        v_l[idx]'(by omega) := by
      rw [getElem_insert_split v_l idx _ (by omega) (idx + 1) (by omega)]
      have h1 : ¬ idx + 1 < idx := by omega
      have h2 : ¬ idx + 1 = idx := by omega
      simp only [h1, h2, ↓reduceDIte]
      congr 1
    rw [hget]; exact hv_next_gap (by omega)
  · intro addr
    rw [inRegionList_insert_split,
        inRegionList_erase_split_disjoint idx hidx
          (fun j hj hne => sortedCoalesced_disjoint_idx hsorted hidx hj hne.symm),
        ← havail_eq]
    simp only [InRegion, RegionEnd]
    have : avail.base.val + i.val = cut_base.val := by omega
    rw [this]

private theorem split_left_none_lem
    {avail_l : List Region} (hsorted : SortedCoalesced avail_l)
    {idx : Nat} (hidx : idx < avail_l.length)
    {avail : Region} (havail_eq : avail = avail_l[idx])
    {cut_base cut_end : Nat}
    (heq : cut_base = avail.base.val)
    (hcut_lt : cut_base < cut_end) :
    SplitLeftInv avail_l avail (RegionEnd avail) cut_base cut_end
      (avail_l.take idx ++ avail_l.drop (idx + 1)) idx := by
  have hlen_er := length_erase_split avail_l idx hidx
  refine ⟨sortedCoalesced_erase_split hsorted idx hidx, by omega, by omega, ?_, ?_, ?_⟩
  · intro hpos
    have hget : (avail_l.take idx ++ avail_l.drop (idx + 1))[idx - 1]'(by omega) =
        avail_l[idx - 1]'(by omega) := by
      rw [getElem_erase_split avail_l idx hidx (idx - 1) (by omega)]
      simp [show idx - 1 < idx by omega]
    rw [hget]
    have hlt := sortedCoalesced_lt_of_lt hsorted (show idx - 1 < avail_l.length by omega) hidx (by omega)
    rw [← havail_eq] at hlt; omega
  · intro hlt
    have hget : (avail_l.take idx ++ avail_l.drop (idx + 1))[idx]'hlt =
        avail_l[idx + 1]'(by omega) := by
      rw [getElem_erase_split avail_l idx hidx idx (by omega)]; simp
    rw [hget, havail_eq]
    exact sortedCoalesced_lt_of_lt hsorted hidx (by omega) (Nat.lt_succ_self _)
  · intro addr
    rw [inRegionList_erase_split_disjoint idx hidx
          (fun j hj hne => sortedCoalesced_disjoint_idx hsorted hidx hj hne.symm),
        ← havail_eq]
    constructor
    · exact Or.inl
    · rintro (h | ⟨h1, h2⟩)
      · exact h
      · omega

private theorem split_right_some_lem
    {avail_l v1_l : List Region} {idx ins_idx : Nat}
    {avail : Region} (hidx : idx < avail_l.length) (havail_eq : avail = avail_l[idx])
    {cut_base cut_end avail_end : U64}
    (havail_end : avail_end.val = RegionEnd avail)
    (hcb_ge : avail.base.val ≤ cut_base.val)
    (hcut_lt : cut_base.val < cut_end.val)
    (hlt_r : cut_end.val < avail_end.val)
    {i : U64} (hi : i.val = avail_end.val - cut_end.val)
    (hinv : SplitLeftInv avail_l avail (RegionEnd avail) cut_base.val cut_end.val v1_l ins_idx) :
    let v_out := v1_l.take ins_idx ++ { base := cut_end, size := i } :: v1_l.drop ins_idx
    SortedCoalesced v_out ∧
    ∀ addr, InRegionList v_out addr ↔
      (InRegionList avail_l addr ∧ ¬ (cut_base.val ≤ addr ∧ addr < cut_end.val)) := by
  obtain ⟨hv1_sorted, _, hins_le, hprev_gap1, hnext_gap1, hbytes1⟩ := hinv
  have hrv : RegionValid { base := cut_end, size := i } := by
    simp only [RegionValid, RegionEnd]
    have := u64_le_max avail_end
    exact ⟨by omega, by omega⟩
  refine ⟨?_, ?_⟩
  · refine sortedCoalesced_insert_split hv1_sorted ins_idx _ hins_le hrv hprev_gap1 ?_
    intro hlt2
    have hgap := hnext_gap1 hlt2
    simp only [RegionEnd] at hgap havail_end ⊢; omega
  · intro addr
    rw [inRegionList_insert_split, hbytes1]
    simp only [InRegion, RegionEnd] at havail_end ⊢
    have hsum_r : cut_end.val + i.val = avail_end.val := by omega
    rw [hsum_r]
    constructor
    · rintro ((⟨hmem, hnin⟩ | ⟨h1, h2⟩) | ⟨h1, h2⟩)
      · refine ⟨hmem, ?_⟩
        rintro ⟨hc1, hc2⟩
        exact hnin ⟨by omega, by omega⟩
      · exact ⟨⟨avail, by rw [havail_eq]; exact List.getElem_mem hidx,
                by simp only [InRegion, RegionEnd]; omega⟩, by omega⟩
      · exact ⟨⟨avail, by rw [havail_eq]; exact List.getElem_mem hidx,
                by simp only [InRegion, RegionEnd]; omega⟩, by omega⟩
    · rintro ⟨hmem, hncut⟩
      by_cases hin : avail.base.val ≤ addr ∧ addr < avail.base.val + avail.size.val
      · by_cases hltc : addr < cut_base.val
        · exact Or.inl (Or.inr ⟨hin.1, hltc⟩)
        · exact Or.inr ⟨by omega, by omega⟩
      · exact Or.inl (Or.inl ⟨hmem, hin⟩)

private theorem split_right_none_lem
    {avail_l v1_l : List Region} {idx ins_idx : Nat}
    {avail : Region} (hidx : idx < avail_l.length) (havail_eq : avail = avail_l[idx])
    {cut_base cut_end : Nat}
    (hcb_ge : avail.base.val ≤ cut_base)
    (hcb_le : cut_base ≤ cut_end)
    (heq_r : cut_end = RegionEnd avail)
    (hinv : SplitLeftInv avail_l avail (RegionEnd avail) cut_base cut_end v1_l ins_idx) :
    SortedCoalesced v1_l ∧
    ∀ addr, InRegionList v1_l addr ↔
      (InRegionList avail_l addr ∧ ¬ (cut_base ≤ addr ∧ addr < cut_end)) := by
  obtain ⟨hv1_sorted, _, _, _, _, hbytes1⟩ := hinv
  refine ⟨hv1_sorted, ?_⟩
  intro addr
  rw [hbytes1]
  simp only [InRegion, RegionEnd] at heq_r ⊢
  constructor
  · rintro (⟨hmem, hnin⟩ | ⟨h1, h2⟩)
    · refine ⟨hmem, ?_⟩
      rintro ⟨hc1, hc2⟩
      exact hnin ⟨by omega, by omega⟩
    · exact ⟨⟨avail, by rw [havail_eq]; exact List.getElem_mem hidx,
              by simp only [InRegion, RegionEnd]; omega⟩, by omega⟩
  · rintro ⟨hmem, hncut⟩
    by_cases hin : avail.base.val ≤ addr ∧ addr < avail.base.val + avail.size.val
    · exact Or.inr ⟨hin.1, by omega⟩
    · exact Or.inl ⟨hmem, hin⟩

-- ============================================================================
-- Section 6: Top-Level Contract Theorems
-- ============================================================================

/-- Discharges `SysmemRegionBookkeeper.Contract.new_valid`. -/
theorem new_valid :
    ∃ bk, RegionBookkeeper.new = .ok bk ∧
      ValidBookkeeper bk ∧
      bk.available.val = [] ∧
      bk.allocated.val = [] ∧
      bk.allocated_bytes.val = 0 := by
  refine ⟨{ available := alloc.vec.Vec.new Region,
            allocated := alloc.vec.Vec.new Region,
            allocated_bytes := 0#u64 }, rfl, ?_, rfl, rfl, rfl⟩
  refine ⟨trivial, trivial, ?_, ?_⟩
  · intro a ha; exact (List.not_mem_nil ha).elim
  · simp [sumSizes]

/-- Discharges `SysmemRegionBookkeeper.Contract.intersect_spec`. -/
theorem intersect_spec (a b : Region) :
    ∃ res, Region.intersect a b = .ok res ∧
      match res with
      | none =>
          ¬ (RegionEnd a ≤ U64.max ∧ RegionEnd b ≤ U64.max ∧ RegionsOverlap a b)
      | some c =>
          RegionEnd a ≤ U64.max ∧ RegionEnd b ≤ U64.max ∧ RegionValid c ∧
          ∀ addr, InRegion c addr ↔ (InRegion a addr ∧ InRegion b addr) := by
  apply spec_to_ok
  unfold Region.intersect
  apply WP.spec_bind (checked_add_u64_spec a.base a.size)
  intro o ho
  cases o with
  | none =>
    simp only [WP.spec_ok]
    rintro ⟨ha, _, _⟩
    simp only [RegionEnd] at ha; omega
  | some e =>
    obtain ⟨he_val, ha_le⟩ := ho
    apply WP.spec_bind (checked_add_u64_spec b.base b.size)
    intro o1 ho1
    cases o1 with
    | none =>
      simp only [WP.spec_ok]
      rintro ⟨_, hb, _⟩
      simp only [RegionEnd] at hb; omega
    | some e1 =>
      obtain ⟨he1_val, hb_le⟩ := ho1
      have hbase_spec :
          (if a.base >= b.base then ok a.base else ok b.base)
          ⦃ base => base.val = max a.base.val b.base.val ⦄ := by
        split <;> simp only [WP.spec_ok] <;> scalar_tac
      apply WP.spec_bind hbase_spec
      intro base hbase
      have hend_spec :
          (if e <= e1 then ok e else ok e1)
          ⦃ end_ => end_.val = min (RegionEnd a) (RegionEnd b) ⦄ := by
        split <;> simp only [WP.spec_ok] <;> (simp only [RegionEnd]; scalar_tac)
      apply WP.spec_bind hend_spec
      intro end_ hend
      split
      · rename_i hle
        simp only [WP.spec_ok]
        rintro ⟨_, _, ha_pos, hb_pos, h1, h2⟩
        simp only [RegionEnd] at hend h1 h2
        have : end_.val ≤ base.val := by scalar_tac
        omega
      · rename_i hgt
        step as ⟨sz, hsz⟩
        have hlt : base.val < end_.val := by scalar_tac
        have hend_max : end_.val ≤ U64.max := u64_le_max end_
        refine ⟨ha_le, hb_le, ?_, ?_⟩
        · simp only [RegionValid, RegionEnd]; exact ⟨by omega, by omega⟩
        · intro addr
          simp only [InRegion, RegionEnd] at hend ⊢
          omega

/-- Discharges `SysmemRegionBookkeeper.Contract.add_region_spec`. -/
theorem add_region_spec
    (bk : RegionBookkeeper) (region : Region)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.add_region bk region = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk
      | .Ok () =>
          RegionValid region ∧
          bk'.allocated.val = bk.allocated.val ∧
          bk'.allocated_bytes = bk.allocated_bytes ∧
          ∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∨ InRegion region addr) := by
  apply spec_to_ok_pair
  obtain ⟨hav_s, hal_s, hcd, hsum⟩ := hvalid
  obtain ⟨hcap_av, _⟩ := hcap
  unfold RegionBookkeeper.add_region
  split
  · simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
  · rename_i hnz
    have hsz_pos : 0 < region.size.val := by scalar_tac
    apply WP.spec_bind (checked_add_u64_spec region.base region.size)
    intro o ho
    cases o with
    | none =>
      simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
    | some e =>
      obtain ⟨he_val, he_le⟩ := ho
      have hrv : RegionValid region := ⟨hsz_pos, he_le⟩
      apply WP.spec_bind (has_overlap_spec (alloc.vec.Vec.deref bk.available) region.base e
          (by simpa [vec_deref_val] using sortedCoalesced_to_sortedDisjoint hav_s))
      intro b hb
      simp only [vec_deref_val] at hb
      split
      · simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
      · rename_i hbf
        have hno_av : ∀ r ∈ bk.available.val, ¬ (r.base.val < e.val ∧ region.base.val < RegionEnd r) := by
          intro r hr hov
          have : b = true := hb.mpr ⟨r, hr, hov⟩
          exact hbf this
        apply WP.spec_bind (has_overlap_spec (alloc.vec.Vec.deref bk.allocated) region.base e
            (by simpa [vec_deref_val] using hal_s))
        intro b1 hb1
        simp only [vec_deref_val] at hb1
        split
        · simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
        · rename_i hb1f
          have hno_al : ∀ r ∈ bk.allocated.val, ¬ (r.base.val < e.val ∧ region.base.val < RegionEnd r) := by
            intro r hr hov
            have : b1 = true := hb1.mpr ⟨r, hr, hov⟩
            exact hb1f this
          apply WP.spec_bind
            (insert_and_coalesce_available_spec bk region.base e hav_s (by omega) (by omega) hno_av)
          intro bk' ⟨hal_eq, hab_eq, hav_s', hbytes⟩
          simp only [WP.spec_ok]
          have hbytes' : ∀ addr, InRegionList bk'.available.val addr ↔
              (InRegionList bk.available.val addr ∨ InRegion region addr) := by
            intro addr
            rw [hbytes addr]
            simp only [InRegion, RegionEnd, he_val]
          have hcd' : CrossDisjoint bk'.available.val bk'.allocated.val := by
            rw [crossDisjoint_iff_byte_disjoint]
            intro addr ⟨hav_in, hal_in⟩
            rw [hal_eq] at hal_in
            rcases (hbytes' addr).mp hav_in with hav_old | hreg_in
            · exact (crossDisjoint_iff_byte_disjoint _ _).mp hcd addr ⟨hav_old, hal_in⟩
            · obtain ⟨a, ha_mem, ha_in⟩ := hal_in
              have hno := hno_al a ha_mem
              simp only [InRegion, RegionEnd] at hreg_in ha_in hno
              omega
          refine ⟨⟨hav_s', by rw [hal_eq]; exact hal_s, hcd', by rw [hal_eq, hab_eq]; exact hsum⟩,
                  hrv, by rw [hal_eq], hab_eq, hbytes'⟩

/-- Discharges `SysmemRegionBookkeeper.Contract.subtract_region_spec`. -/
theorem subtract_region_spec
    (bk : RegionBookkeeper) (region : Region)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.subtract_region bk region = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk
      | .Ok () =>
          RegionValid region ∧
          (∀ addr, InRegion region addr → InRegionList bk.available.val addr) ∧
          bk'.allocated.val = bk.allocated.val ∧
          bk'.allocated_bytes.val = bk.allocated_bytes.val + region.size.val ∧
          ∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∧ ¬ InRegion region addr) := by
  apply spec_to_ok_pair
  obtain ⟨hav_s, hal_s, hcd, hsum⟩ := hvalid
  obtain ⟨hcap_av, _⟩ := hcap
  unfold RegionBookkeeper.subtract_region
  split
  · simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
  · rename_i hnz
    have hsz_pos : 0 < region.size.val := by scalar_tac
    apply WP.spec_bind (checked_add_u64_spec region.base region.size)
    intro o ho
    cases o with
    | none =>
      simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
    | some e =>
      obtain ⟨he_val, he_le⟩ := ho
      have hrv : RegionValid region := ⟨hsz_pos, he_le⟩
      apply WP.spec_bind (checked_add_u64_spec bk.allocated_bytes region.size)
      intro o1 ho1
      cases o1 with
      | none =>
        simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
      | some b =>
        obtain ⟨hb_val, _⟩ := ho1
        have hloop :
            RegionBookkeeper.subtract_region_loop bk.available region.base e 0#usize ⦃ found =>
              match found with
              | none => True
              | some idx =>
                  ∃ (hidx : idx.val < bk.available.val.length),
                    bk.available.val[idx.val].base.val ≤ region.base.val ∧
                    e.val ≤ RegionEnd bk.available.val[idx.val] ⦄ := by
          unfold RegionBookkeeper.subtract_region_loop
          apply loop.spec_decr_nat (fun i => bk.available.val.length - i.val)
            (fun i => i.val ≤ bk.available.val.length)
          · intro i hile
            unfold RegionBookkeeper.subtract_region_loop.body
            dsimp only
            split
            · rename_i hcmp
              have hilt : i.val < bk.available.val.length := by scalar_tac
              have hilt' : i.val < bk.available.length := by simpa [alloc.vec.Vec.length] using hilt
              step as ⟨r, hr⟩
              have hrv_r : RegionValid r :=
                sortedCoalesced_mem_valid hav_s (by rw [hr]; exact List.getElem_mem hilt)
              have hvmax : bk.available.val.length ≤ Usize.max := bk.available.property
              split
              · simp only [WP.spec_ok]
              · rename_i hle_b
                have hsum_r : r.base.val + r.size.val ≤ U64.max := hrv_r.2
                step as ⟨r_end, hr_end⟩
                split
                · rename_i h2
                  simp only [WP.spec_ok]
                  refine ⟨hilt, ?_, ?_⟩
                  · rw [← hr]; scalar_tac
                  · rw [← hr]; simp only [RegionEnd]; scalar_tac
                · step as ⟨i3, hi3⟩
                  exact ⟨by omega, by omega⟩
            · simp only [WP.spec_ok]
          · exact Nat.zero_le _
        apply WP.spec_bind hloop
        intro found hfound
        cases found with
        | none =>
          simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
        | some idx =>
          obtain ⟨hidx, hbase_le, hend_le⟩ := hfound
          dsimp only
          have hidx' : idx.val < bk.available.length := by simpa [alloc.vec.Vec.length] using hidx
          step as ⟨avail, havail_eq⟩
          have havail_v : RegionValid avail :=
            sortedCoalesced_mem_valid hav_s (by rw [havail_eq]; exact List.getElem_mem hidx)
          have havail_sum : avail.base.val + avail.size.val ≤ U64.max := havail_v.2
          step as ⟨avail_end, havail_end⟩
          have hcov : ∀ addr, InRegion region addr → InRegionList bk.available.val addr := by
            intro addr haddr
            refine ⟨bk.available.val[idx.val], List.getElem_mem hidx, ?_⟩
            simp only [InRegion, RegionEnd] at haddr hend_le ⊢; omega
          have hfinish : ∀ v_out : alloc.vec.Vec Region,
              SortedCoalesced v_out.val →
              (∀ addr, InRegionList v_out.val addr ↔
                (InRegionList bk.available.val addr ∧ ¬ (region.base.val ≤ addr ∧ addr < e.val))) →
              ValidBookkeeper { bk with available := v_out, allocated_bytes := b } ∧
              RegionValid region ∧
              (∀ addr, InRegion region addr → InRegionList bk.available.val addr) ∧
              bk.allocated.val = bk.allocated.val ∧
              b.val = bk.allocated_bytes.val + region.size.val ∧
              ∀ addr, InRegionList v_out.val addr ↔
                (InRegionList bk.available.val addr ∧ ¬ InRegion region addr) := by
            intro v_out hv_s' hbytes
            have hbytes' : ∀ addr, InRegionList v_out.val addr ↔
                (InRegionList bk.available.val addr ∧ ¬ InRegion region addr) := by
              intro addr; rw [hbytes addr]; simp only [InRegion, RegionEnd, he_val]
            have hcd' : CrossDisjoint v_out.val bk.allocated.val := by
              rw [crossDisjoint_iff_byte_disjoint]
              intro addr ⟨hav_in, hal_in⟩
              exact (crossDisjoint_iff_byte_disjoint _ _).mp hcd addr ⟨((hbytes' addr).mp hav_in).1, hal_in⟩
            exact ⟨⟨hv_s', hal_s, hcd', by dsimp only; omega⟩, hrv, hcov, rfl, hb_val, hbytes'⟩
          split
          · rename_i hleft_t
            have hleft : avail.base.val < region.base.val := by scalar_tac
            split
            · rename_i hright_t
              have hright : e.val < avail_end.val := by scalar_tac
              step as ⟨lsz, hlsz⟩
              step as ⟨_, back, _, hback⟩
              subst hback
              step as ⟨idx1, hidx1⟩
              step as ⟨rsz, hrsz⟩
              have hv1_eq : (bk.available.set idx { avail with size := lsz }).val =
                  (bk.available.val.take idx.val ++ bk.available.val.drop (idx.val + 1)).take idx.val ++
                    { avail with size := lsz } :: (bk.available.val.take idx.val ++ bk.available.val.drop (idx.val + 1)).drop idx.val := by
                simp only [alloc.vec.Vec.set_val_eq]
                exact list_set_eq_erase_insert bk.available.val idx.val _ hidx
              have hinv := split_left_some_lem (cut_end := e) hav_s hidx havail_eq hleft (by omega)
                (by rw [havail_eq]; exact hend_le) hlsz
              dsimp only at hinv
              rw [← hv1_eq] at hinv
              have ⟨_, hv1_len_le, hins_le, _, _, _⟩ := hinv
              have hv1_len : (bk.available.set idx { avail with size := lsz }).val.length = bk.available.val.length := by
                simp
              apply WP.spec_bind (vec_insert_at_spec (bk.available.set idx { avail with size := lsz }) idx1 { base := e, size := rsz } (by omega) (by omega))
              intro v2 hv2
              have ⟨hv2_s, hv2_b⟩ := split_right_some_lem hidx havail_eq
                (by simp only [RegionEnd]; exact havail_end)
                (by rw [havail_eq]; exact hbase_le) (by omega) hright hrsz hinv
              rw [hidx1] at hv2
              rw [← hv2] at hv2_s hv2_b
              simp only [WP.spec_ok]
              have hf := hfinish v2 hv2_s hv2_b
              exact ⟨hf.1, hf.2.1, hf.2.2.1, trivial, hf.2.2.2.2.1, hf.2.2.2.2.2⟩
            · rename_i hright_f
              step as ⟨lsz, hlsz⟩
              step as ⟨_, back, _, hback⟩
              subst hback
              have hv1_eq : (bk.available.set idx { avail with size := lsz }).val =
                  (bk.available.val.take idx.val ++ bk.available.val.drop (idx.val + 1)).take idx.val ++
                    { avail with size := lsz } :: (bk.available.val.take idx.val ++ bk.available.val.drop (idx.val + 1)).drop idx.val := by
                simp only [alloc.vec.Vec.set_val_eq]
                exact list_set_eq_erase_insert bk.available.val idx.val _ hidx
              have hinv := split_left_some_lem (cut_end := e) hav_s hidx havail_eq hleft (by omega)
                (by rw [havail_eq]; exact hend_le) hlsz
              dsimp only at hinv
              rw [← hv1_eq] at hinv
              have heq_r : e.val = RegionEnd avail := by
                rw [← havail_eq] at hend_le; simp only [RegionEnd] at hend_le ⊢; scalar_tac
              have ⟨hv1_s, hv1_b⟩ := split_right_none_lem hidx havail_eq
                (by rw [havail_eq]; exact hbase_le) (by omega) heq_r hinv
              have hf := hfinish (bk.available.set idx { avail with size := lsz }) hv1_s hv1_b
              exact ⟨hf.1, hf.2.1, hf.2.2.1, hf.2.2.2.2.1, hf.2.2.2.2.2⟩
          · rename_i hleft_f
            have heq_l : region.base.val = avail.base.val := by
              rw [← havail_eq] at hbase_le; scalar_tac
            split
            · rename_i hright_t
              have hright : e.val < avail_end.val := by scalar_tac
              step as ⟨rsz, hrsz⟩
              step as ⟨_, back, _, hback⟩
              subst hback
              have hv1_eq : (bk.available.set idx { base := e, size := rsz }).val =
                  (bk.available.val.take idx.val ++ bk.available.val.drop (idx.val + 1)).take idx.val ++
                    { base := e, size := rsz } :: (bk.available.val.take idx.val ++ bk.available.val.drop (idx.val + 1)).drop idx.val := by
                simp only [alloc.vec.Vec.set_val_eq]
                exact list_set_eq_erase_insert bk.available.val idx.val _ hidx
              have hinv := split_left_none_lem (cut_end := e) hav_s hidx havail_eq heq_l (by omega)
              have ⟨hv1_s, hv1_b⟩ := split_right_some_lem hidx havail_eq
                (by simp only [RegionEnd]; exact havail_end)
                (by rw [havail_eq]; exact hbase_le) (by omega) hright hrsz hinv
              rw [← hv1_eq] at hv1_s hv1_b
              have hf := hfinish (bk.available.set idx { base := e, size := rsz }) hv1_s hv1_b
              exact ⟨hf.1, hf.2.1, hf.2.2.1, hf.2.2.2.2.1, hf.2.2.2.2.2⟩
            · rename_i hright_f
              apply WP.spec_bind (vec_remove_at_spec bk.available idx hidx)
              rintro ⟨_, v1⟩ ⟨_, hv1⟩
              have hinv := split_left_none_lem (cut_end := e) hav_s hidx havail_eq heq_l (by omega)
              rw [← hv1] at hinv
              have heq_r : e.val = RegionEnd avail := by
                rw [← havail_eq] at hend_le; simp only [RegionEnd] at hend_le ⊢; scalar_tac
              have ⟨hv1_s, hv1_b⟩ := split_right_none_lem hidx havail_eq
                (by rw [havail_eq]; exact hbase_le) (by omega) heq_r hinv
              have hf := hfinish v1 hv1_s hv1_b
              exact (WP.spec_ok _).mpr ⟨hf.1, hf.2.1, hf.2.2.1, rfl, hf.2.2.2.2.1, hf.2.2.2.2.2⟩

/-- Discharges `SysmemRegionBookkeeper.Contract.get_region_spec`. -/
theorem get_region_spec
    (bk : RegionBookkeeper) (size alignment : U64)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.get_region bk size alignment = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk
      | .Ok r =>
          RegionValid r ∧
          r.size = size ∧
          0 < alignment.val ∧
          r.base.val % alignment.val = 0 ∧
          r ∈ bk'.allocated.val ∧
          bk'.allocated_bytes.val = bk.allocated_bytes.val + size.val ∧
          (∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∧ ¬ InRegion r addr)) ∧
          (∀ addr, InRegionList bk'.allocated.val addr ↔
            (InRegionList bk.allocated.val addr ∨ InRegion r addr)) ∧
          ∃ orig, IsBestFit bk.available.val size.val alignment.val orig ∧
            ∀ addr, InRegion r addr → InRegion orig addr := by
  apply spec_to_ok_pair
  obtain ⟨hav_s, hal_s, hcd, hsum⟩ := hvalid
  obtain ⟨hcap_av, hcap_al⟩ := hcap
  unfold RegionBookkeeper.get_region
  split
  · simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
  · rename_i hnz
    have hsz_pos : 0 < size.val := by scalar_tac
    apply WP.spec_bind (is_power_of_two_u64_spec alignment)
    intro b hb
    split
    · rename_i hb_true
      have halign_pos : 0 < alignment.val := hb hb_true
      apply WP.spec_bind (checked_add_u64_spec bk.allocated_bytes size)
      intro o ho
      cases o with
      | none =>
        simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
      | some b1 =>
        obtain ⟨hb1_val, _⟩ := ho
        apply WP.spec_bind
          (find_best_fit_spec (alloc.vec.Vec.deref bk.available) size alignment
            (by simpa using hav_s) halign_pos)
        intro o1 ho1
        cases o1 with
        | none =>
          simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩
        | some pair =>
          rcases pair with ⟨best_idx, best_aligned_base⟩
          simp only [vec_deref_val] at ho1
          obtain ⟨hidx, hbase_ge, hmod, hend_le, hbest⟩ := ho1
          have horig_v : RegionValid bk.available.val[best_idx.val] :=
            sortedCoalesced_mem_valid hav_s (List.getElem_mem hidx)
          have halloc_sum : best_aligned_base.val + size.val ≤ U64.max := by
            have := horig_v.2; omega
          have hidx' : best_idx.val < bk.available.length := by simpa [alloc.vec.Vec.length] using hidx
          step as ⟨avail, havail_eq⟩
          have havail_v : RegionValid avail := by rw [havail_eq]; exact horig_v
          have havail_sum : avail.base.val + avail.size.val ≤ U64.max := havail_v.2
          step as ⟨avail_end, havail_end⟩
          step as ⟨alloc_end, halloc_end⟩
          apply WP.spec_bind
            (Pₘ := fun v2 => SortedCoalesced v2.val ∧
              ∀ addr, InRegionList v2.val addr ↔
                (InRegionList bk.available.val addr ∧
                  ¬ (best_aligned_base.val ≤ addr ∧ addr < alloc_end.val)))
          · split
            · rename_i hleft_t
              have hleft : avail.base.val < best_aligned_base.val := by scalar_tac
              split
              · rename_i hright_t
                have hright : alloc_end.val < avail_end.val := by scalar_tac
                step as ⟨lsz, hlsz⟩
                step as ⟨_, back, _, hback⟩
                subst hback
                step as ⟨idx1, hidx1⟩
                step as ⟨rsz, hrsz⟩
                have hv1_eq : (bk.available.set best_idx { avail with size := lsz }).val =
                    (bk.available.val.take best_idx.val ++ bk.available.val.drop (best_idx.val + 1)).take best_idx.val ++
                      { avail with size := lsz } :: (bk.available.val.take best_idx.val ++ bk.available.val.drop (best_idx.val + 1)).drop best_idx.val := by
                  simp only [alloc.vec.Vec.set_val_eq]
                  exact list_set_eq_erase_insert bk.available.val best_idx.val _ hidx
                have hinv := split_left_some_lem (cut_end := alloc_end) hav_s hidx havail_eq hleft (by omega)
                  (by rw [havail_eq]; omega) hlsz
                dsimp only at hinv
                rw [← hv1_eq] at hinv
                have ⟨_, hv1_len_le, hins_le, _, _, _⟩ := hinv
                have hv1_len : (bk.available.set best_idx { avail with size := lsz }).val.length = bk.available.val.length := by
                  simp
                apply WP.spec_mono (vec_insert_at_spec (bk.available.set best_idx { avail with size := lsz }) idx1 { base := alloc_end, size := rsz } (by omega) (by omega))
                intro v2 hv2
                have ⟨hv2_s, hv2_b⟩ := split_right_some_lem hidx havail_eq
                  (by simp only [RegionEnd]; exact havail_end)
                  (by rw [havail_eq]; exact hbase_ge) (by omega) hright hrsz hinv
                rw [hidx1] at hv2
                rw [← hv2] at hv2_s hv2_b
                exact ⟨hv2_s, hv2_b⟩
              · rename_i hright_f
                step as ⟨lsz, hlsz⟩
                step as ⟨_, back, _, hback⟩
                subst hback
                have hv1_eq : (bk.available.set best_idx { avail with size := lsz }).val =
                    (bk.available.val.take best_idx.val ++ bk.available.val.drop (best_idx.val + 1)).take best_idx.val ++
                      { avail with size := lsz } :: (bk.available.val.take best_idx.val ++ bk.available.val.drop (best_idx.val + 1)).drop best_idx.val := by
                  simp only [alloc.vec.Vec.set_val_eq]
                  exact list_set_eq_erase_insert bk.available.val best_idx.val _ hidx
                have hinv := split_left_some_lem (cut_end := alloc_end) hav_s hidx havail_eq hleft (by omega)
                  (by rw [havail_eq]; omega) hlsz
                dsimp only at hinv
                rw [← hv1_eq] at hinv
                have heq_r : alloc_end.val = RegionEnd avail := by
                  rw [← havail_eq] at hend_le; simp only [RegionEnd] at hend_le ⊢; scalar_tac
                have ⟨hv1_s, hv1_b⟩ := split_right_none_lem hidx havail_eq
                  (by rw [havail_eq]; exact hbase_ge) (by omega) heq_r hinv
                exact ⟨hv1_s, hv1_b⟩
            · rename_i hleft_f
              have heq_l : best_aligned_base.val = avail.base.val := by
                rw [← havail_eq] at hbase_ge; scalar_tac
              split
              · rename_i hright_t
                have hright : alloc_end.val < avail_end.val := by scalar_tac
                step as ⟨rsz, hrsz⟩
                step as ⟨_, back, _, hback⟩
                subst hback
                have hv1_eq : (bk.available.set best_idx { base := alloc_end, size := rsz }).val =
                    (bk.available.val.take best_idx.val ++ bk.available.val.drop (best_idx.val + 1)).take best_idx.val ++
                      { base := alloc_end, size := rsz } :: (bk.available.val.take best_idx.val ++ bk.available.val.drop (best_idx.val + 1)).drop best_idx.val := by
                  simp only [alloc.vec.Vec.set_val_eq]
                  exact list_set_eq_erase_insert bk.available.val best_idx.val _ hidx
                have hinv := split_left_none_lem (cut_end := alloc_end) hav_s hidx havail_eq heq_l (by omega)
                have ⟨hv1_s, hv1_b⟩ := split_right_some_lem hidx havail_eq
                  (by simp only [RegionEnd]; exact havail_end)
                  (by rw [havail_eq]; exact hbase_ge) (by omega) hright hrsz hinv
                rw [← hv1_eq] at hv1_s hv1_b
                exact ⟨hv1_s, hv1_b⟩
              · rename_i hright_f
                apply WP.spec_bind (vec_remove_at_spec bk.available best_idx hidx)
                rintro ⟨_, v1⟩ ⟨_, hv1⟩
                have hinv := split_left_none_lem (cut_end := alloc_end) hav_s hidx havail_eq heq_l (by omega)
                rw [← hv1] at hinv
                have heq_r : alloc_end.val = RegionEnd avail := by
                  rw [← havail_eq] at hend_le; simp only [RegionEnd] at hend_le ⊢; scalar_tac
                exact (WP.spec_ok _).mpr (split_right_none_lem hidx havail_eq
                  (by rw [havail_eq]; exact hbase_ge) (by omega) heq_r hinv)
          ·
              intro v2 ⟨hv2_sorted, hv2_bytes⟩
              let alloc_region : Region := { base := best_aligned_base, size := size }
              have halloc_v : RegionValid alloc_region := ⟨hsz_pos, halloc_sum⟩
              apply WP.spec_bind (lower_bound_base_spec (alloc.vec.Vec.deref bk.allocated) best_aligned_base)
              intro alloc_idx ⟨hal_le, hal_lt, hal_ge⟩
              simp only [vec_deref_val] at hal_le hal_lt hal_ge
              apply WP.spec_bind (vec_insert_at_spec bk.allocated alloc_idx alloc_region hal_le (by omega))
              intro v3 hv3
              have hsub_orig : ∀ addr, InRegion alloc_region addr →
                  InRegion bk.available.val[best_idx.val] addr := by
                intro addr ⟨h1, h2⟩
                simp only [InRegion, RegionEnd, alloc_region] at h1 h2 hend_le ⊢
                omega
              have hdisj_al : ∀ a ∈ bk.allocated.val, ¬ RegionsOverlap a alloc_region := by
                intro a ha hov
                obtain ⟨addr, hia, hir⟩ := (regionsOverlap_iff_exists a alloc_region).mp hov
                exact (crossDisjoint_iff_byte_disjoint _ _).mp hcd addr
                  ⟨⟨bk.available.val[best_idx.val], List.getElem_mem hidx, hsub_orig addr hir⟩,
                   ⟨a, ha, hia⟩⟩
              have hv3_sorted : SortedDisjoint v3.val := by
                rw [hv3]
                refine sortedDisjoint_insert_split hal_s alloc_idx.val alloc_region hal_le halloc_v ?_ ?_
                · intro hpos
                  have hlt_b := hal_lt (alloc_idx.val - 1) (by omega)
                  have hrv_a := sortedDisjoint_mem_valid hal_s
                    (List.getElem_mem (show alloc_idx.val - 1 < bk.allocated.val.length by omega))
                  have hno := hdisj_al _
                    (List.getElem_mem (show alloc_idx.val - 1 < bk.allocated.val.length by omega))
                  simp only [RegionsOverlap, RegionValid, RegionEnd, alloc_region] at hno hrv_a ⊢
                  omega
                · intro hlt
                  have hge_b := hal_ge hlt
                  have hrv_a := sortedDisjoint_mem_valid hal_s (List.getElem_mem hlt)
                  have hno := hdisj_al _ (List.getElem_mem hlt)
                  simp only [RegionsOverlap, RegionValid, RegionEnd, alloc_region] at hno hrv_a ⊢
                  omega
              have hv2_bytes' : ∀ addr, InRegionList v2.val addr ↔
                  (InRegionList bk.available.val addr ∧ ¬ InRegion alloc_region addr) := by
                intro addr
                rw [hv2_bytes addr]
                simp only [InRegion, RegionEnd, alloc_region, halloc_end]
              have hv3_bytes : ∀ addr, InRegionList v3.val addr ↔
                  (InRegionList bk.allocated.val addr ∨ InRegion alloc_region addr) := by
                intro addr; rw [hv3, inRegionList_insert_split]
              have hcd' : CrossDisjoint v2.val v3.val := by
                rw [crossDisjoint_iff_byte_disjoint]
                intro addr ⟨hav_in, hal_in⟩
                obtain ⟨hav_old, hnreg⟩ := (hv2_bytes' addr).mp hav_in
                rcases (hv3_bytes addr).mp hal_in with hal_old | hreg_in
                · exact (crossDisjoint_iff_byte_disjoint _ _).mp hcd addr ⟨hav_old, hal_old⟩
                · exact hnreg hreg_in
              have hsum' : sumSizes v3.val ≤ b1.val := by
                rw [hv3, sumSizes_take_cons_drop]
                simp only [alloc_region]; omega
              have hmem_al : alloc_region ∈ v3.val := by
                rw [hv3, mem_insert_split]; exact Or.inl rfl
              simp only [WP.spec_ok]
              exact ⟨⟨hv2_sorted, hv3_sorted, hcd', hsum'⟩,
                halloc_v, trivial, halign_pos, hmod, hmem_al, hb1_val,
                hv2_bytes', hv3_bytes,
                ⟨bk.available.val[best_idx.val], hbest, hsub_orig⟩⟩
    · simp only [WP.spec_ok]; exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, trivial⟩

/-- Discharges `SysmemRegionBookkeeper.Contract.return_region_spec`. -/
theorem return_region_spec
    (bk : RegionBookkeeper) (region : Region)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.return_region bk region = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk ∧ region ∉ bk.allocated.val
      | .Ok () =>
          region ∈ bk.allocated.val ∧
          region ∉ bk'.allocated.val ∧
          bk'.allocated_bytes.val + region.size.val = bk.allocated_bytes.val ∧
          (∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∨ InRegion region addr)) ∧
          (∀ addr, InRegionList bk'.allocated.val addr ↔
            (InRegionList bk.allocated.val addr ∧ ¬ InRegion region addr)) := by
  apply spec_to_ok_pair
  obtain ⟨hav_s, hal_s, hcd, hsum⟩ := hvalid
  obtain ⟨hcap_av, _⟩ := hcap
  unfold RegionBookkeeper.return_region
  have hloop :
      RegionBookkeeper.return_region_loop bk region 0#usize ⦃ p =>
        p.1 = bk.available ∧ p.2.1 = bk.allocated ∧ p.2.2.1 = bk.allocated_bytes ∧
        p.2.2.2.1 = region ∧
        match p.2.2.2.2 with
        | none => region ∉ bk.allocated.val
        | some idx =>
            ∃ (hidx : idx.val < bk.allocated.val.length),
              bk.allocated.val[idx.val] = region ⦄ := by
    unfold RegionBookkeeper.return_region_loop
    let inv : Usize → Prop := fun i =>
      ∃ (hile : i.val ≤ bk.allocated.val.length),
        ∀ j (hj : j < i.val), bk.allocated.val[j]'(by omega) ≠ region
    apply loop.spec_decr_nat (fun i => bk.allocated.val.length - i.val) inv
    · intro i ⟨hile, hno⟩
      unfold RegionBookkeeper.return_region_loop.body
      dsimp only
      split
      · rename_i hcmp
        have hilt : i.val < bk.allocated.val.length := by scalar_tac
        have hilt' : i.val < bk.allocated.length := by simpa [alloc.vec.Vec.length] using hilt
        step as ⟨r, hr⟩
        have hvmax : bk.allocated.val.length ≤ Usize.max := bk.allocated.property
        split
        · rename_i hgt
          simp only [WP.spec_ok]
          refine ⟨trivial, trivial, trivial, trivial, ?_⟩
          intro hmem
          obtain ⟨j, hj, hjeq⟩ := List.getElem_of_mem hmem
          by_cases hji : j < i.val
          · exact hno j hji hjeq
          · by_cases hj_eq : j = i.val
            · subst hj_eq; rw [← hr] at hjeq; rw [hjeq] at hgt; scalar_tac
            · have hblt := sortedDisjoint_base_lt_of_lt hal_s hilt hj (by omega)
              rw [← hr, hjeq] at hblt; scalar_tac
        · rename_i hle_b
          split
          · rename_i hb_eq
            split
            · rename_i hs_eq
              simp only [WP.spec_ok]
              refine ⟨trivial, trivial, trivial, trivial, hilt, ?_⟩
              rw [← hr]
              exact region_ext hb_eq hs_eq
            · rename_i hs_ne
              step as ⟨i2, hi2⟩
              refine ⟨⟨by omega, ?_⟩, by omega⟩
              intro j hj
              by_cases hjeq : j = i.val
              · subst hjeq; rw [← hr]; intro hreg; exact hs_ne (congrArg Region.size hreg)
              · exact hno j (by omega)
          · rename_i hb_ne
            step as ⟨i2, hi2⟩
            refine ⟨⟨by omega, ?_⟩, by omega⟩
            intro j hj
            by_cases hjeq : j = i.val
            · subst hjeq; rw [← hr]; intro hreg; exact hb_ne (congrArg Region.base hreg)
            · exact hno j (by omega)
      · rename_i hcmp
        simp only [WP.spec_ok]
        have hieq : i.val = bk.allocated.val.length := by scalar_tac
        refine ⟨trivial, trivial, trivial, trivial, ?_⟩
        intro hmem
        obtain ⟨j, hj, hjeq⟩ := List.getElem_of_mem hmem
        exact hno j (by omega) hjeq
    · exact ⟨Nat.zero_le _, by intro j hj; simp at hj⟩
  apply WP.spec_bind hloop
  rintro ⟨v, v1, ab, reg1, found⟩ ⟨hv_eq, hv1_eq, hab_eq, hreg1_eq, hfound⟩
  dsimp only at hv_eq hv1_eq hab_eq hreg1_eq hfound
  subst hv_eq hv1_eq hab_eq hreg1_eq
  cases found with
  | none =>
    apply (WP.spec_ok _).mpr
    exact ⟨⟨hav_s, hal_s, hcd, hsum⟩, rfl, hfound⟩
  | some idx =>
    obtain ⟨hidx, hreg_eq⟩ := hfound
    change
      (if bk.allocated_bytes < reg1.size then
        ok ((core.result.Result.Err BookkeeperError.InvalidArgs : core.result.Result Unit BookkeeperError), bk)
      else do
        let (removed, v2) ← vec_remove_at bk.allocated idx
        let «end» ← removed.base + removed.size
        let i1 ← bk.allocated_bytes - removed.size
        let self1 ←
          RegionBookkeeper.insert_and_coalesce_available
            { available := bk.available, allocated := v2, allocated_bytes := i1 }
            removed.base «end»
        ok (core.result.Result.Ok (), self1)) ⦃ _ ⦄
    split
    · rename_i hlt_ab
      exfalso
      have he := sumSizes_erase_split bk.allocated.val idx.val hidx
      rw [hreg_eq] at he
      scalar_tac
    · rename_i hge
      apply WP.spec_bind (vec_remove_at_spec bk.allocated idx hidx)
      rintro ⟨removed, v2⟩ ⟨hrem_eq, hv2_eq⟩
      have hrem_is_reg : removed = reg1 := by rw [hrem_eq, hreg_eq]
      subst removed
      have hreg_mem : reg1 ∈ bk.allocated.val := by
        rw [← hreg_eq]; exact List.getElem_mem hidx
      have hreg_v : RegionValid reg1 := sortedDisjoint_mem_valid hal_s hreg_mem
      have hreg_sum : reg1.base.val + reg1.size.val ≤ U64.max := hreg_v.2
      step as ⟨end_, hend⟩
      have hreg_base : (bk.allocated.val[idx.val]'hidx).base.val = reg1.base.val := by rw [hreg_eq]
      have hreg_size : (bk.allocated.val[idx.val]'hidx).size.val = reg1.size.val := by rw [hreg_eq]
      have hend' : end_.val = reg1.base.val + reg1.size.val := by omega
      have hab_ge : reg1.size.val ≤ bk.allocated_bytes.val := by scalar_tac
      step as ⟨i1, hi1⟩
      have hi1' : i1.val = bk.allocated_bytes.val - reg1.size.val := by omega
      have hno_av : ∀ r ∈ bk.available.val, ¬ (r.base.val < end_.val ∧ reg1.base.val < RegionEnd r) := by
        intro r hr hov
        have hrv_r := sortedCoalesced_mem_valid hav_s hr
        have hov' : RegionsOverlap r reg1 := by
          refine ⟨hrv_r.1, hreg_v.1, ?_, ?_⟩
          · simp only [RegionEnd]; omega
          · exact hov.2
        exact hcd r hr reg1 hreg_mem hov'
      let bk_mid : RegionBookkeeper := { available := bk.available, allocated := v2, allocated_bytes := i1 }
      have hmid_cap : bk_mid.available.val.length < Usize.max := by
        simp only [bk_mid]; omega
      rw [hreg_eq]
      apply WP.spec_bind
        (insert_and_coalesce_available_spec bk_mid reg1.base end_ hav_s hmid_cap
          (by have := hreg_v.1; omega) hno_av)
      intro bk' ⟨hal_eq, hab_eq, hav_s', hbytes_av⟩
      have hbytes_av' : ∀ addr, InRegionList bk'.available.val addr ↔
          (InRegionList bk.available.val addr ∨ InRegion reg1 addr) := by
        intro addr
        rw [hbytes_av addr]
        simp only [bk_mid, InRegion, RegionEnd, hend']
      have hv2_sorted : SortedDisjoint v2.val := by
        rw [hv2_eq]; exact sortedDisjoint_erase_split hal_s idx.val hidx
      have hv2_not_mem : reg1 ∉ v2.val := by
        rw [hv2_eq, ← hreg_eq]
        exact not_mem_erase_split_of_sortedDisjoint hal_s idx.val hidx
      have hv2_bytes : ∀ addr, InRegionList v2.val addr ↔
          (InRegionList bk.allocated.val addr ∧ ¬ InRegion reg1 addr) := by
        intro addr
        rw [hv2_eq, inRegionList_erase_split_disjoint idx.val hidx
            (fun j hj hne => sortedDisjoint_disjoint_idx hal_s hidx hj hne.symm),
            hreg_eq]
      have hcd' : CrossDisjoint bk'.available.val bk'.allocated.val := by
        rw [crossDisjoint_iff_byte_disjoint, hal_eq]
        intro addr ⟨hav_in, hal_in⟩
        obtain ⟨hal_old, hnreg⟩ := (hv2_bytes addr).mp hal_in
        rcases (hbytes_av' addr).mp hav_in with hav_old | hreg_in
        · exact (crossDisjoint_iff_byte_disjoint _ _).mp hcd addr ⟨hav_old, hal_old⟩
        · exact hnreg hreg_in
      have hsum' : sumSizes bk'.allocated.val ≤ bk'.allocated_bytes.val := by
        rw [hal_eq, hab_eq]
        simp only [bk_mid]
        have he := sumSizes_erase_split bk.allocated.val idx.val hidx
        rw [hreg_eq] at he
        rw [hv2_eq]
        omega
      simp only [WP.spec_ok]
      exact ⟨⟨hav_s', by rw [hal_eq]; exact hv2_sorted, hcd', hsum'⟩,
              hreg_mem, by rw [hal_eq]; exact hv2_not_mem,
              by rw [hab_eq]; simp only [bk_mid]; omega,
              hbytes_av', by intro addr; rw [hal_eq]; exact hv2_bytes addr⟩

end SysmemRegionBookkeeper.Proof
