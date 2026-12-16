/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.State
public import ProofLib.VDec.Extract.Sound
import ProofLib.Sep.Focus
import ProofLib.Sep.Tactics

/-!
# Once-and-for-All Soundness of `VDec.Extract.State` (`VDec.Extract.StateSound`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Connects the state-passing read-write `LowIR` evaluator (`evalStateOps`,
  `evalStateFuel`, `evalState`) directly to `VDec.IR.wpOps` and `VDec.IR.IRReaches` over
  `Carbon.SepProp`. Forces `.full` on initialized RW bytes and `ptsToUninit` on uninitialized RW
  bytes, enforces pairwise disjointness across all `rwRegions` and `roRegions` via `∗`, and
  discharges store updates inside `wpOps` via `wpOps_bupd` so no `|==>` escapes.
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Carbon VDec.IR

/-! ## Read-Write Region Ownership Predicates -/

/-- Byte-by-byte exclusive ownership of a possibly partially initialized buffer:
    `some b` owns `ptsTo base .full [b]`, while `none` owns `ptsToUninit base 1`. -/
@[expose] def rwBytesOwnAux (base : BitVec 64) : List (Option (BitVec 8)) → SepProp
  | [] => emp
  | some b :: rest => ptsTo base .full [b] ∗ rwBytesOwnAux (base + 1#64) rest
  | none :: rest => ptsToUninit base 1 ∗ rwBytesOwnAux (base + 1#64) rest

/-- Exclusive ownership of a read-write byte buffer carrying its 64-bit address-space length bound. -/
@[expose] def rwBytesOwn (base : BitVec 64) (obs : List (Option (BitVec 8))) : SepProp :=
  ⌜obs.length ≤ 2 ^ 64⌝ ∗ rwBytesOwnAux base obs

/-- Separating conjunction of read-write region ownership over a list of `RWRegion`s. -/
@[expose] def rwRegionsOwn : List RWRegion → SepProp
  | [] => emp
  | (base, obs) :: rest => rwBytesOwn base obs ∗ rwRegionsOwn rest

/-! ## Pure Address & Length Helpers -/

private theorem addr_eq_base_add_sub_toNat' (base addr : BitVec 64) :
    addr = base + BitVec.ofNat 64 (addr - base).toNat := by
  have h1 : BitVec.ofNat 64 (addr - base).toNat = addr - base := by
    apply BitVec.eq_of_toNat_eq
    simp [BitVec.toNat_ofNat]
  rw [h1, BitVec.add_comm, BitVec.sub_add_cancel]

private theorem base_add_one_add_ofNat (base : BitVec 64) (n : Nat) :
    (base + 1#64) + BitVec.ofNat 64 n = base + BitVec.ofNat 64 (n + 1) := by
  rw [BitVec.add_assoc]
  congr 1
  apply BitVec.eq_of_toNat_eq
  simp [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.add_comm]

private theorem encodeStoreVal_len (w : MemWidth) (v : Val) :
    (encodeStoreVal w v).length = w.bytes := by
  cases w <;> rfl

/-- 128-bit little-endian encode-after-decode round-trip on an exact 16-byte list. -/
protected theorem _root_.Arm64.leBytes128_word128OfBytesLE {bs : List (BitVec 8)}
    (h : bs.length = 16) :
    Arm64.leBytes128 (Arm64.word128OfBytesLE bs 0) = bs := by
  rw [Carbon.Pure.leBytes128_word128OfBytesLE (by omega : 0 + 16 ≤ bs.length),
      List.drop_zero, List.take_of_length_le (by omega)]

/-! ## Bridge Lemmas (`rwBytesOwn` ↔ `ptsTo` / `ptsToUninit`) -/

theorem rwBytesOwnAux_append (base : BitVec 64) (obs1 obs2 : List (Option (BitVec 8))) :
    rwBytesOwnAux base (obs1 ++ obs2) =
      (rwBytesOwnAux base obs1 ∗ rwBytesOwnAux (base + BitVec.ofNat 64 obs1.length) obs2) := by
  induction obs1 generalizing base with
  | nil =>
      simp only [List.nil_append, List.length_nil, rwBytesOwnAux, BitVec.add_zero, emp_sepConj]
  | cons ob rest ih =>
      cases ob with
      | some b =>
          simp only [List.cons_append, List.length_cons, rwBytesOwnAux]
          rw [ih (base + 1#64), base_add_one_add_ofNat, sepConj_assoc]
      | none =>
          simp only [List.cons_append, List.length_cons, rwBytesOwnAux]
          rw [ih (base + 1#64), base_add_one_add_ofNat, sepConj_assoc]

theorem rwBytesOwn_append {base : BitVec 64} {obs1 obs2 : List (Option (BitVec 8))}
    (h : obs1.length + obs2.length ≤ 2 ^ 64) :
    rwBytesOwn base (obs1 ++ obs2) =
      (rwBytesOwn base obs1 ∗ rwBytesOwn (base + BitVec.ofNat 64 obs1.length) obs2) := by
  have h12 : (obs1 ++ obs2).length ≤ 2 ^ 64 := by simp; omega
  have h1 : obs1.length ≤ 2 ^ 64 := by omega
  have h2 : obs2.length ≤ 2 ^ 64 := by omega
  have hp12 : (⌜(obs1 ++ obs2).length ≤ 2 ^ 64⌝ : SepProp) = emp := by
    rw [propext ⟨fun _ => trivial, fun _ => h12⟩, pure_true]
  have hp1 : (⌜obs1.length ≤ 2 ^ 64⌝ : SepProp) = emp := by
    rw [propext ⟨fun _ => trivial, fun _ => h1⟩, pure_true]
  have hp2 : (⌜obs2.length ≤ 2 ^ 64⌝ : SepProp) = emp := by
    rw [propext ⟨fun _ => trivial, fun _ => h2⟩, pure_true]
  unfold rwBytesOwn
  rw [hp12, hp1, hp2, emp_sepConj, emp_sepConj, emp_sepConj, rwBytesOwnAux_append]

private theorem ptsTo_eq_rwBytesOwnAux {base : BitVec 64} {bs : List (BitVec 8)}
    (h : bs.length ≤ 2 ^ 64) :
    ptsTo base .full bs = rwBytesOwnAux base (bs.map some) := by
  induction bs generalizing base with
  | nil =>
      simp only [List.map_nil, rwBytesOwnAux, ptsTo_nil]
  | cons b rest ih =>
      have hlen : [b].length + rest.length ≤ 2 ^ 64 := by simp at h ⊢; omega
      have hrest : rest.length ≤ 2 ^ 64 := by simp at h; omega
      have hcons : b :: rest = [b] ++ rest := rfl
      rw [hcons, ptsTo_append hlen]
      simp only [List.length_singleton, List.singleton_append, List.map_cons, rwBytesOwnAux]
      rw [ih hrest]

theorem ptsTo_to_rwBytesOwn (base : BitVec 64) (bs : List (BitVec 8)) :
    ptsTo base .full bs ⊢ rwBytesOwn base (bs.map some) := by
  refine Entails.trans (assert_pure_left (ptsTo_length_le base .full bs)) ?_
  apply pure_sepConj_elim_left
  intro hlen
  unfold rwBytesOwn
  refine pure_sepConj_intro_left (by simpa using hlen) ?_
  exact Entails.of_eq (ptsTo_eq_rwBytesOwnAux hlen)

theorem rwBytesOwn_to_ptsTo (base : BitVec 64) (bs : List (BitVec 8)) :
    rwBytesOwn base (bs.map some) ⊢ ptsTo base .full bs := by
  unfold rwBytesOwn
  apply pure_sepConj_elim_left
  intro hlen
  have hlen' : bs.length ≤ 2 ^ 64 := by simpa using hlen
  exact Entails.of_eq (ptsTo_eq_rwBytesOwnAux hlen').symm

private theorem ptsToUninit_eq_rwBytesOwnAux {base : BitVec 64} {len : Nat}
    (h : len ≤ 2 ^ 64) :
    ptsToUninit base len = rwBytesOwnAux base (List.replicate len none) := by
  induction len generalizing base with
  | zero =>
      simp only [List.replicate_zero, rwBytesOwnAux, ptsToUninit_zero]
  | succ n ih =>
      have hadd : 1 + n ≤ 2 ^ 64 := by omega
      have hn : n ≤ 2 ^ 64 := by omega
      have hsucc : n + 1 = 1 + n := by omega
      rw [hsucc, ptsToUninit_add hadd]
      simp only [← hsucc, List.replicate_succ, rwBytesOwnAux]
      rw [ih hn]

theorem ptsToUninit_to_rwBytesOwn (base : BitVec 64) (len : Nat) :
    ptsToUninit base len ⊢ rwBytesOwn base (List.replicate len none) := by
  refine Entails.trans (assert_pure_left (ptsToUninit_length_le base len)) ?_
  apply pure_sepConj_elim_left
  intro hlen
  unfold rwBytesOwn
  refine pure_sepConj_intro_left (by simpa using hlen) ?_
  exact Entails.of_eq (ptsToUninit_eq_rwBytesOwnAux hlen)

theorem rwBytesOwn_to_ptsToUninit_exact (base : BitVec 64) (len : Nat) :
    rwBytesOwn base (List.replicate len none) ⊢ ptsToUninit base len := by
  unfold rwBytesOwn
  apply pure_sepConj_elim_left
  intro hlen
  have hlen' : len ≤ 2 ^ 64 := by simpa using hlen
  exact Entails.of_eq (ptsToUninit_eq_rwBytesOwnAux hlen').symm

private theorem rwBytesOwnAux_to_ptsToUninit {base : BitVec 64}
    {obs : List (Option (BitVec 8))} (h : obs.length ≤ 2 ^ 64) :
    rwBytesOwnAux base obs ⊢ |==> ptsToUninit base obs.length := by
  induction obs generalizing base with
  | nil =>
      simp only [rwBytesOwnAux, List.length_nil, ptsToUninit_zero]
      exact bupd_intro emp
  | cons ob rest ih =>
      have hrest : rest.length ≤ 2 ^ 64 := by simp at h; omega
      have h1r : 1 + rest.length ≤ 2 ^ 64 := by simp at h; omega
      have hlen_eq : (ob :: rest).length = 1 + rest.length := by simp; omega
      rw [hlen_eq, ptsToUninit_add h1r]
      cases ob with
      | some b =>
          dsimp only [rwBytesOwnAux]
          have hhd : ptsTo base .full [b] ⊢ |==> ptsToUninit base 1 :=
            ptsTo_uninit_of_full base [b]
          exact Entails.trans (sepConj_mono hhd (ih hrest)) (bupd_sepConj _ _)
      | none =>
          dsimp only [rwBytesOwnAux]
          have hhd : ptsToUninit base 1 ⊢ |==> ptsToUninit base 1 := bupd_intro _
          exact Entails.trans (sepConj_mono hhd (ih hrest)) (bupd_sepConj _ _)

theorem rwBytesOwn_to_ptsToUninit (base : BitVec 64) (obs : List (Option (BitVec 8))) :
    rwBytesOwn base obs ⊢ |==> ptsToUninit base obs.length := by
  unfold rwBytesOwn
  apply pure_sepConj_elim_left
  intro hlen
  exact rwBytesOwnAux_to_ptsToUninit hlen

/-- Non-empty `rwBytesOwn` entails the canonical user virtual-address bound. -/
theorem rwBytesOwn_va_bound {base : BitVec 64} {obs : List (Option (BitVec 8))}
    (hpos : 0 < obs.length) :
    rwBytesOwn base obs ⊢ ⌜base.toNat + obs.length ≤ USER_VA_LIMIT⌝ :=
  Entails.trans (rwBytesOwn_to_ptsToUninit base obs)
    (Entails.trans (bupd_mono (ptsToUninit_va_bound hpos)) bupd_pure_elim_sep)

/-- Separating conjunction of `rwBytesOwn` and `ptsTo` entails address-range disjointness. -/
theorem rwBytesOwn_disjoint_ptsTo (a1 : BitVec 64) (obs : List (Option (BitVec 8)))
    (a2 : BitVec 64) (dq : Dfrac) (bs : List (BitVec 8)) :
    (rwBytesOwn a1 obs ∗ ptsTo a2 dq bs) ⊢
      ⌜obs.length = 0 ∨ bs.length = 0 ∨
        a1.toNat + obs.length ≤ a2.toNat ∨ a2.toNat + bs.length ≤ a1.toNat⌝ :=
  Entails.trans (sepConj_mono_left (ptsTo a2 dq bs) (rwBytesOwn_to_ptsToUninit a1 obs))
    (Entails.trans (bupd_frame_r _ _)
      (Entails.trans (bupd_mono ptsToUninit_disjoint_ptsTo) bupd_pure_elim_sep))

/-- Separating conjunction of two `rwBytesOwn` regions entails address-range disjointness. -/
theorem rwBytesOwn_disjoint_rwBytesOwn (a1 : BitVec 64) (obs1 : List (Option (BitVec 8)))
    (a2 : BitVec 64) (obs2 : List (Option (BitVec 8))) :
    (rwBytesOwn a1 obs1 ∗ rwBytesOwn a2 obs2) ⊢
      ⌜obs1.length = 0 ∨ obs2.length = 0 ∨
        a1.toNat + obs1.length ≤ a2.toNat ∨ a2.toNat + obs2.length ≤ a1.toNat⌝ :=
  Entails.trans
    (sepConj_mono (rwBytesOwn_to_ptsToUninit a1 obs1) (rwBytesOwn_to_ptsToUninit a2 obs2))
    (Entails.trans (bupd_sepConj _ _)
      (Entails.trans (bupd_mono ptsToUninit_disjoint_uninit) bupd_pure_elim_sep))

/-- Direct non-overlap fact for `readRWRegions` / `writeRWRegions` when reading an RO `ptsTo`
    region separated by `∗` from an RW `rwBytesOwn` region. -/
theorem rwBytesOwn_ptsTo_noOverlap (a1 : BitVec 64) (obs : List (Option (BitVec 8)))
    (a2 : BitVec 64) (dq : Dfrac) (bs : List (BitVec 8)) :
    (rwBytesOwn a1 obs ∗ ptsTo a2 dq bs) ⊢
      ⌜∀ off w, 0 < w → off + w ≤ bs.length →
        ¬ ((a2 + BitVec.ofNat 64 off - a1).toNat + w ≤ obs.length)⌝ := by
  by_cases h1 : obs.length = 0
  · exact pure_intro fun _ _ hw _ hle => by omega
  · by_cases h2 : bs.length = 0
    · exact pure_intro fun _ _ hw hoff _ => by omega
    · have hva1 : (rwBytesOwn a1 obs ∗ ptsTo a2 dq bs) ⊢ ⌜a1.toNat + obs.length ≤ USER_VA_LIMIT⌝ :=
        Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_va_bound (Nat.pos_of_ne_zero h1))
      have hne2 : bs ≠ [] := fun hnil => h2 (by simp [hnil])
      have hva2 : (rwBytesOwn a1 obs ∗ ptsTo a2 dq bs) ⊢ ⌜a2.toNat + bs.length ≤ USER_VA_LIMIT⌝ :=
        Entails.trans (sepConj_elim_right _ _) (ptsTo_va_bound hne2)
      refine Entails.trans (assert_pure_left hva1) ?_
      apply pure_sepConj_elim_left; intro hva1'
      refine Entails.trans (assert_pure_left hva2) ?_
      apply pure_sepConj_elim_left; intro hva2'
      refine Entails.trans (assert_pure_left (rwBytesOwn_disjoint_ptsTo a1 obs a2 dq bs)) ?_
      apply pure_sepConj_elim_left; intro hdisj
      have hdisj' : a1.toNat + obs.length ≤ a2.toNat ∨ a2.toNat + bs.length ≤ a1.toNat := by
        rcases hdisj with h | h | h | h
        · exact absurd h h1
        · exact absurd h h2
        · exact Or.inl h
        · exact Or.inr h
      have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
      exact pure_intro fun off w hw hoff =>
        not_in_region_of_disjoint rfl hw hoff (Nat.le_trans hva1' hlim)
          (Nat.le_trans hva2' hlim) hdisj'

/-- Direct non-overlap fact for `readRWRegions` / `writeRWRegions` across two disjoint
    `rwBytesOwn` regions separated by `∗`. -/
theorem rwBytesOwn_rwBytesOwn_noOverlap (a1 : BitVec 64) (obs1 : List (Option (BitVec 8)))
    (a2 : BitVec 64) (obs2 : List (Option (BitVec 8))) :
    (rwBytesOwn a1 obs1 ∗ rwBytesOwn a2 obs2) ⊢
      ⌜∀ off w, 0 < w → off + w ≤ obs2.length →
        ¬ ((a2 + BitVec.ofNat 64 off - a1).toNat + w ≤ obs1.length)⌝ := by
  by_cases h1 : obs1.length = 0
  · exact pure_intro fun _ _ hw _ hle => by omega
  · by_cases h2 : obs2.length = 0
    · exact pure_intro fun _ _ hw hoff _ => by omega
    · have hva1 : (rwBytesOwn a1 obs1 ∗ rwBytesOwn a2 obs2) ⊢ ⌜a1.toNat + obs1.length ≤ USER_VA_LIMIT⌝ :=
        Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_va_bound (Nat.pos_of_ne_zero h1))
      have hva2 : (rwBytesOwn a1 obs1 ∗ rwBytesOwn a2 obs2) ⊢ ⌜a2.toNat + obs2.length ≤ USER_VA_LIMIT⌝ :=
        Entails.trans (sepConj_elim_right _ _) (rwBytesOwn_va_bound (Nat.pos_of_ne_zero h2))
      refine Entails.trans (assert_pure_left hva1) ?_
      apply pure_sepConj_elim_left; intro hva1'
      refine Entails.trans (assert_pure_left hva2) ?_
      apply pure_sepConj_elim_left; intro hva2'
      refine Entails.trans (assert_pure_left (rwBytesOwn_disjoint_rwBytesOwn a1 obs1 a2 obs2)) ?_
      apply pure_sepConj_elim_left; intro hdisj
      have hdisj' : a1.toNat + obs1.length ≤ a2.toNat ∨ a2.toNat + obs2.length ≤ a1.toNat := by
        rcases hdisj with h | h | h | h
        · exact absurd h h1
        · exact absurd h h2
        · exact Or.inl h
        · exact Or.inr h
      have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
      exact pure_intro fun off w hw hoff =>
        not_in_region_of_disjoint rfl hw hoff (Nat.le_trans hva1' hlim)
          (Nat.le_trans hva2' hlim) hdisj'

/-! ## Pairwise Disjointness & Virtual-Address Bounds Extraction -/

/-- Extract the canonical user virtual-address bound from a non-empty `ptsTo` while
    preserving ownership. -/
theorem ptsTo_extract_va_bound {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hpos : 0 < bs.length) :
    ptsTo base dq bs ⊢ ⌜base.toNat + bs.length ≤ USER_VA_LIMIT⌝ ∗ ptsTo base dq bs :=
  assert_pure_left (ptsTo_va_bound (by intro hnil; simp [hnil] at hpos))

/-- Extract the canonical user virtual-address bound from a non-empty `rwBytesOwn` while
    preserving ownership. -/
theorem rwBytesOwn_extract_va_bound {base : BitVec 64} {obs : List (Option (BitVec 8))}
    (hpos : 0 < obs.length) :
    rwBytesOwn base obs ⊢ ⌜base.toNat + obs.length ≤ USER_VA_LIMIT⌝ ∗ rwBytesOwn base obs :=
  assert_pure_left (rwBytesOwn_va_bound hpos)

/-- Unconditional 64-bit non-wrap bound from `ptsTo` (holds even when `bs = []`). -/
theorem ptsTo_bound64 (base : BitVec 64) (dq : Dfrac) (bs : List (BitVec 8)) :
    ptsTo base dq bs ⊢ ⌜base.toNat + bs.length ≤ 2 ^ 64⌝ := by
  by_cases h : bs.length = 0
  · exact pure_intro (by have := base.isLt; omega)
  · have hne : bs ≠ [] := fun hnil => h (by simp [hnil])
    have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
    exact Entails.trans (ptsTo_va_bound hne)
      (pure_elim fun hva => pure_intro (Nat.le_trans hva hlim))

/-- Unconditional 64-bit non-wrap bound from `rwBytesOwn` (holds even when `obs = []`). -/
theorem rwBytesOwn_bound64 (base : BitVec 64) (obs : List (Option (BitVec 8))) :
    rwBytesOwn base obs ⊢ ⌜base.toNat + obs.length ≤ 2 ^ 64⌝ := by
  by_cases h : obs.length = 0
  · exact pure_intro (by have := base.isLt; omega)
  · have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
    exact Entails.trans (rwBytesOwn_va_bound (Nat.pos_of_ne_zero h))
      (pure_elim fun hva => pure_intro (Nat.le_trans hva hlim))

/-- From `rwRegionsOwn (r :: rest)`, the head region `r` is address-range disjoint from every
    region `r' ∈ rest`. -/
theorem rwRegionsOwn_disjoint_head (r : RWRegion) (rest : List RWRegion) :
    rwRegionsOwn (r :: rest) ⊢
      ⌜∀ r' ∈ rest,
        r.2.length = 0 ∨ r'.2.length = 0 ∨
          r.1.toNat + r.2.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ r.1.toNat⌝ := by
  rcases r with ⟨a1, obs1⟩
  induction rest with
  | nil => exact pure_intro fun _ h => False.elim (List.not_mem_nil h)
  | cons hd tl ih =>
      rcases hd with ⟨a2, obs2⟩
      have h1 : rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
          ⌜obs1.length = 0 ∨ obs2.length = 0 ∨
            a1.toNat + obs1.length ≤ a2.toNat ∨ a2.toNat + obs2.length ≤ a1.toNat⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
            (rwBytesOwn a1 obs1 ∗ rwBytesOwn a2 obs2) ∗ rwRegionsOwn tl) ?_
        exact Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_disjoint_rwBytesOwn a1 obs1 a2 obs2)
      have h2 : rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
          ⌜∀ r' ∈ tl,
            obs1.length = 0 ∨ r'.2.length = 0 ∨
              a1.toNat + obs1.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ a1.toNat⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
            rwRegionsOwn ((a1, obs1) :: tl) ∗ rwBytesOwn a2 obs2) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans h2 ?_
      refine pure_elim fun htl => pure_intro fun r' hr' => ?_
      rcases List.mem_cons.mp hr' with rfl | hmem
      · exact hhd
      · exact htl r' hmem

/-- From `rwRegionsOwn (r :: rest)`, no non-empty access inside any tail region `r' ∈ rest`
    lands inside the head region `r`. -/
theorem rwRegionsOwn_noOverlap_head (r : RWRegion) (rest : List RWRegion) :
    rwRegionsOwn (r :: rest) ⊢
      ⌜∀ r' ∈ rest, ∀ off w, 0 < w → off + w ≤ r'.2.length →
        ¬ ((r'.1 + BitVec.ofNat 64 off - r.1).toNat + w ≤ r.2.length)⌝ := by
  rcases r with ⟨a1, obs1⟩
  induction rest with
  | nil => exact pure_intro fun _ h => False.elim (List.not_mem_nil h)
  | cons hd tl ih =>
      rcases hd with ⟨a2, obs2⟩
      have h1 : rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
          ⌜∀ off w, 0 < w → off + w ≤ obs2.length →
            ¬ ((a2 + BitVec.ofNat 64 off - a1).toNat + w ≤ obs1.length)⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
            (rwBytesOwn a1 obs1 ∗ rwBytesOwn a2 obs2) ∗ rwRegionsOwn tl) ?_
        exact Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_rwBytesOwn_noOverlap a1 obs1 a2 obs2)
      have h2 : rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
          ⌜∀ r' ∈ tl, ∀ off w, 0 < w → off + w ≤ r'.2.length →
            ¬ ((r'.1 + BitVec.ofNat 64 off - a1).toNat + w ≤ obs1.length)⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs1) :: (a2, obs2) :: tl) ⊢
            rwRegionsOwn ((a1, obs1) :: tl) ∗ rwBytesOwn a2 obs2) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans h2 ?_
      refine pure_elim fun htl => pure_intro fun r' hr' => ?_
      rcases List.mem_cons.mp hr' with rfl | hmem
      · exact hhd
      · exact htl r' hmem

/-- Pairwise spatial disjointness and canonical user virtual-address bounds for a list of
    read-write regions `rw`. -/
@[expose] def RWRegionsDisjoint : List RWRegion → Prop
  | [] => True
  | r :: rest =>
      (0 < r.2.length → r.1.toNat + r.2.length ≤ USER_VA_LIMIT) ∧
      (∀ r' ∈ rest,
        r.2.length = 0 ∨ r'.2.length = 0 ∨
          r.1.toNat + r.2.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ r.1.toNat) ∧
      RWRegionsDisjoint rest

/-- Extract pairwise disjointness and user VA bounds `RWRegionsDisjoint rw` from
    `rwRegionsOwn rw`. -/
theorem rwRegionsOwn_disjoint (rw : List RWRegion) :
    rwRegionsOwn rw ⊢ ⌜RWRegionsDisjoint rw⌝ := by
  induction rw with
  | nil => exact pure_intro trivial
  | cons r rest ih =>
      rcases r with ⟨base, obs⟩
      have hva : rwRegionsOwn ((base, obs) :: rest) ⊢
          ⌜0 < obs.length → base.toNat + obs.length ≤ USER_VA_LIMIT⌝ := by
        by_cases hpos : 0 < obs.length
        · refine Entails.trans (by simp only [rwRegionsOwn]; exact sepConj_elim_left _ _) ?_
          exact Entails.trans (rwBytesOwn_va_bound hpos) (pure_elim fun h => pure_intro fun _ => h)
        · exact pure_intro fun h => absurd h hpos
      have hhead := rwRegionsOwn_disjoint_head (base, obs) rest
      have hrest : rwRegionsOwn ((base, obs) :: rest) ⊢ ⌜RWRegionsDisjoint rest⌝ := by
        simp only [rwRegionsOwn]
        exact Entails.trans (sepConj_elim_right _ _) ih
      refine Entails.trans (assert_pure_left hva) ?_
      apply pure_sepConj_elim_left; intro hva'
      refine Entails.trans (assert_pure_left hhead) ?_
      apply pure_sepConj_elim_left; intro hhead'
      refine Entails.trans hrest ?_
      exact pure_elim fun hrest' => pure_intro ⟨hva', hhead', hrest'⟩

/-- Extract `RWRegionsDisjoint rw` from `rwRegionsOwn rw` while preserving ownership. -/
theorem rwRegionsOwn_extract_disjoint (rw : List RWRegion) :
    rwRegionsOwn rw ⊢ ⌜RWRegionsDisjoint rw⌝ ∗ rwRegionsOwn rw :=
  assert_pure_left (rwRegionsOwn_disjoint rw)

/-- Every non-empty region in `RWRegionsDisjoint rw` satisfies the user VA limit bound. -/
theorem RWRegionsDisjoint.va_bound {rw : List RWRegion} (hd : RWRegionsDisjoint rw)
    {r : RWRegion} (hmem : r ∈ rw) (hpos : 0 < r.2.length) :
    r.1.toNat + r.2.length ≤ USER_VA_LIMIT := by
  induction rw with
  | nil => exact False.elim (List.not_mem_nil hmem)
  | cons r0 rest ih =>
      rcases hd with ⟨hva, _, hrest⟩
      rcases List.mem_cons.mp hmem with rfl | htl
      · exact hva hpos
      · exact ih hrest htl

/-- Every region in `RWRegionsDisjoint rw` satisfies the 64-bit non-wrap bound. -/
theorem RWRegionsDisjoint.bound64 {rw : List RWRegion} (hd : RWRegionsDisjoint rw)
    {r : RWRegion} (hmem : r ∈ rw) :
    r.1.toNat + r.2.length ≤ 2 ^ 64 := by
  by_cases hpos : 0 < r.2.length
  · have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
    exact Nat.le_trans (hd.va_bound hmem hpos) hlim
  · have := r.1.isLt
    omega

/-- Under `RWRegionsDisjoint (r :: rest)`, no non-empty access inside any `r' ∈ rest`
    lands in `r`. -/
theorem RWRegionsDisjoint.noOverlap_head_addr {r : RWRegion} {rest : List RWRegion}
    (hd : RWRegionsDisjoint (r :: rest)) {r' : RWRegion} (hmem : r' ∈ rest)
    {addr : BitVec 64} {w : Nat} (hw : 0 < w) (hoff : (addr - r'.1).toNat + w ≤ r'.2.length) :
    ¬ ((addr - r.1).toNat + w ≤ r.2.length) := by
  by_cases h1 : r.2.length = 0
  · omega
  · have h2 : r'.2.length ≠ 0 := by omega
    have hdisj : r.1.toNat + r.2.length ≤ r'.1.toNat ∨ r'.1.toNat + r'.2.length ≤ r.1.toNat := by
      rcases hd.2.1 r' hmem with h | h | h | h
      · exact absurd h h1
      · exact absurd h h2
      · exact Or.inl h
      · exact Or.inr h
    exact not_in_region_of_disjoint (addr_eq_base_add_sub_toNat' r'.1 addr) hw hoff
      (hd.bound64 (List.mem_cons_self ..)) (hd.bound64 (List.mem_cons_of_mem _ hmem)) hdisj

/-- Offset form of `RWRegionsDisjoint.noOverlap_head_addr`. -/
theorem RWRegionsDisjoint.noOverlap_head {r : RWRegion} {rest : List RWRegion}
    (hd : RWRegionsDisjoint (r :: rest)) {r' : RWRegion} (hmem : r' ∈ rest)
    {off w : Nat} (hw : 0 < w) (hoff : off + w ≤ r'.2.length) :
    ¬ ((r'.1 + BitVec.ofNat 64 off - r.1).toNat + w ≤ r.2.length) := by
  have hbnd2 := hd.bound64 (List.mem_cons_of_mem _ hmem)
  have hoff_lt : off < 2 ^ 64 := by omega
  have hsub : (r'.1 + BitVec.ofNat 64 off - r'.1).toNat = off := by
    rw [BitVec.add_comm, BitVec.add_sub_cancel, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff_lt]
  exact hd.noOverlap_head_addr hmem hw (by rwa [hsub])

/-- Index-based pairwise disjointness from `RWRegionsDisjoint rw`. -/
theorem RWRegionsDisjoint.getElem_disjoint {rw : List RWRegion} (hd : RWRegionsDisjoint rw)
    {i j : Nat} (hi : i < rw.length) (hj : j < rw.length) (hne : i ≠ j) :
    rw[i].2.length = 0 ∨ rw[j].2.length = 0 ∨
      rw[i].1.toNat + rw[i].2.length ≤ rw[j].1.toNat ∨
      rw[j].1.toNat + rw[j].2.length ≤ rw[i].1.toNat := by
  induction rw generalizing i j with
  | nil => simp at hi
  | cons r rest ih =>
      rcases hd with ⟨_, hhd, hrest⟩
      cases i with
      | zero =>
          cases j with
          | zero => exact absurd rfl hne
          | succ j' =>
              have hj' : j' < rest.length := by simp at hj; omega
              simp only [List.getElem_cons_zero, List.getElem_cons_succ]
              exact hhd (rest[j']'hj') (List.getElem_mem hj')
      | succ i' =>
          cases j with
          | zero =>
              have hi' : i' < rest.length := by simp at hi; omega
              simp only [List.getElem_cons_zero, List.getElem_cons_succ]
              rcases hhd (rest[i']'hi') (List.getElem_mem hi') with h | h | h | h
              · exact Or.inr (Or.inl h)
              · exact Or.inl h
              · exact Or.inr (Or.inr (Or.inr h))
              · exact Or.inr (Or.inr (Or.inl h))
          | succ j' =>
              simp only [List.getElem_cons_succ]
              exact ih hrest (by simp at hi; omega) (by simp at hj; omega) (by omega)

/-- Spatial disjointness between every read-write region in `rw` and every read-only region in
    `ro`, together with canonical user virtual-address bounds for all non-empty regions. -/
@[expose] def RWRODisjoint (rw : List RWRegion) (ro : List ReadRegion) : Prop :=
  (∀ r ∈ rw, 0 < r.2.length → r.1.toNat + r.2.length ≤ USER_VA_LIMIT) ∧
  (∀ s ∈ ro, 0 < s.2.length → s.1.toNat + s.2.length ≤ USER_VA_LIMIT) ∧
  (∀ r ∈ rw, ∀ s ∈ ro,
    r.2.length = 0 ∨ s.2.length = 0 ∨
      r.1.toNat + r.2.length ≤ s.1.toNat ∨ s.1.toNat + s.2.length ≤ r.1.toNat)

/-- Extract user VA bounds for all non-empty RO regions in `regionsOwn ro`. -/
theorem regionsOwn_va_bounds (ro : List SepRegion) :
    regionsOwn ro ⊢
      ⌜∀ s ∈ sepRegionsToMem ro, 0 < s.2.length → s.1.toNat + s.2.length ≤ USER_VA_LIMIT⌝ := by
  induction ro with
  | nil => exact pure_intro fun _ h => False.elim (List.not_mem_nil h)
  | cons hd rest ih =>
      rcases hd with ⟨base, dq, bs⟩
      have h1 : regionsOwn ((base, dq, bs) :: rest) ⊢
          ⌜0 < bs.length → base.toNat + bs.length ≤ USER_VA_LIMIT⌝ := by
        by_cases hpos : 0 < bs.length
        · have hne : bs ≠ [] := fun hnil => by simp [hnil] at hpos
          refine Entails.trans (by simp only [regionsOwn]; exact sepConj_elim_left _ _) ?_
          exact Entails.trans (ptsTo_va_bound hne) (pure_elim fun h => pure_intro fun _ => h)
        · exact pure_intro fun h => absurd h hpos
      have h2 : regionsOwn ((base, dq, bs) :: rest) ⊢
          ⌜∀ s ∈ sepRegionsToMem rest, 0 < s.2.length → s.1.toNat + s.2.length ≤ USER_VA_LIMIT⌝ := by
        simp only [regionsOwn]
        exact Entails.trans (sepConj_elim_right _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans h2 ?_
      refine pure_elim fun htl => pure_intro fun s hs hpos => ?_
      simp only [sepRegionsToMem, List.map_cons] at hs
      rcases List.mem_cons.mp hs with rfl | hmem
      · exact hhd hpos
      · exact htl s hmem hpos

private theorem rwBytesOwn_regionsOwn_disjoint (a1 : BitVec 64) (obs : List (Option (BitVec 8)))
    (ro : List SepRegion) :
    (rwBytesOwn a1 obs ∗ regionsOwn ro) ⊢
      ⌜∀ s ∈ sepRegionsToMem ro,
        obs.length = 0 ∨ s.2.length = 0 ∨
          a1.toNat + obs.length ≤ s.1.toNat ∨ s.1.toNat + s.2.length ≤ a1.toNat⌝ := by
  induction ro with
  | nil => exact pure_intro fun _ h => False.elim (List.not_mem_nil h)
  | cons hd rest ih =>
      rcases hd with ⟨a2, dq2, bs2⟩
      have h1 : (rwBytesOwn a1 obs ∗ regionsOwn ((a2, dq2, bs2) :: rest)) ⊢
          ⌜obs.length = 0 ∨ bs2.length = 0 ∨
            a1.toNat + obs.length ≤ a2.toNat ∨ a2.toNat + bs2.length ≤ a1.toNat⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          rwBytesOwn a1 obs ∗ regionsOwn ((a2, dq2, bs2) :: rest) ⊢
            (rwBytesOwn a1 obs ∗ ptsTo a2 dq2 bs2) ∗ regionsOwn rest) ?_
        exact Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_disjoint_ptsTo a1 obs a2 dq2 bs2)
      have h2 : (rwBytesOwn a1 obs ∗ regionsOwn ((a2, dq2, bs2) :: rest)) ⊢
          ⌜∀ s ∈ sepRegionsToMem rest,
            obs.length = 0 ∨ s.2.length = 0 ∨
              a1.toNat + obs.length ≤ s.1.toNat ∨ s.1.toNat + s.2.length ≤ a1.toNat⌝ := by
        refine Entails.trans (by simp only [regionsOwn]; sep_perm :
          rwBytesOwn a1 obs ∗ regionsOwn ((a2, dq2, bs2) :: rest) ⊢
            (rwBytesOwn a1 obs ∗ regionsOwn rest) ∗ ptsTo a2 dq2 bs2) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans h2 ?_
      refine pure_elim fun htl => pure_intro fun s hs => ?_
      simp only [sepRegionsToMem, List.map_cons] at hs
      rcases List.mem_cons.mp hs with rfl | hmem
      · exact hhd
      · exact htl s hmem

private theorem rwRegionsOwn_regionsOwn_pairwise_disjoint (rw : List RWRegion)
    (ro : List SepRegion) :
    (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜∀ r ∈ rw, ∀ s ∈ sepRegionsToMem ro,
        r.2.length = 0 ∨ s.2.length = 0 ∨
          r.1.toNat + r.2.length ≤ s.1.toNat ∨ s.1.toNat + s.2.length ≤ r.1.toNat⌝ := by
  induction rw with
  | nil => exact pure_intro fun _ h => False.elim (List.not_mem_nil h)
  | cons hd rest ih =>
      rcases hd with ⟨a1, obs1⟩
      have h1 : (rwRegionsOwn ((a1, obs1) :: rest) ∗ regionsOwn ro) ⊢
          ⌜∀ s ∈ sepRegionsToMem ro,
            obs1.length = 0 ∨ s.2.length = 0 ∨
              a1.toNat + obs1.length ≤ s.1.toNat ∨ s.1.toNat + s.2.length ≤ a1.toNat⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs1) :: rest) ∗ regionsOwn ro ⊢
            (rwBytesOwn a1 obs1 ∗ regionsOwn ro) ∗ rwRegionsOwn rest) ?_
        exact Entails.trans (sepConj_elim_left _ _) (rwBytesOwn_regionsOwn_disjoint a1 obs1 ro)
      have h2 : (rwRegionsOwn ((a1, obs1) :: rest) ∗ regionsOwn ro) ⊢
          ⌜∀ r ∈ rest, ∀ s ∈ sepRegionsToMem ro,
            r.2.length = 0 ∨ s.2.length = 0 ∨
              r.1.toNat + r.2.length ≤ s.1.toNat ∨ s.1.toNat + s.2.length ≤ r.1.toNat⌝ := by
        refine Entails.trans (by simp only [rwRegionsOwn]; sep_perm :
          rwRegionsOwn ((a1, obs1) :: rest) ∗ regionsOwn ro ⊢
            (rwRegionsOwn rest ∗ regionsOwn ro) ∗ rwBytesOwn a1 obs1) ?_
        exact Entails.trans (sepConj_elim_left _ _) ih
      refine Entails.trans (assert_pure_left h1) ?_
      apply pure_sepConj_elim_left; intro hhd
      refine Entails.trans h2 ?_
      refine pure_elim fun htl => pure_intro fun r hr => ?_
      rcases List.mem_cons.mp hr with rfl | hmem
      · exact hhd
      · exact htl r hmem

/-- Extract RW-vs-RO disjointness and VA bounds `RWRODisjoint rw (sepRegionsToMem ro)` from
    `rwRegionsOwn rw ∗ regionsOwn ro`. -/
theorem rwRegionsOwn_regionsOwn_disjoint (rw : List RWRegion) (ro : List SepRegion) :
    (rwRegionsOwn rw ∗ regionsOwn ro) ⊢ ⌜RWRODisjoint rw (sepRegionsToMem ro)⌝ := by
  have hrw : (rwRegionsOwn rw ∗ regionsOwn ro) ⊢ ⌜RWRegionsDisjoint rw⌝ :=
    Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_disjoint rw)
  have hro : (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜∀ s ∈ sepRegionsToMem ro, 0 < s.2.length → s.1.toNat + s.2.length ≤ USER_VA_LIMIT⌝ :=
    Entails.trans (sepConj_elim_right _ _) (regionsOwn_va_bounds ro)
  have hpair := rwRegionsOwn_regionsOwn_pairwise_disjoint rw ro
  refine Entails.trans (assert_pure_left hrw) ?_
  apply pure_sepConj_elim_left; intro hrw'
  refine Entails.trans (assert_pure_left hro) ?_
  apply pure_sepConj_elim_left; intro hro'
  refine Entails.trans hpair ?_
  exact pure_elim fun hpair' =>
    pure_intro ⟨fun r hr hpos => hrw'.va_bound hr hpos, hro', hpair'⟩

/-- Extract both `RWRegionsDisjoint rw` and `RWRODisjoint rw (sepRegionsToMem ro)` from
    `rwRegionsOwn rw ∗ regionsOwn ro` while preserving ownership. -/
theorem rwRegionsOwn_regionsOwn_extract_disjoint (rw : List RWRegion) (ro : List SepRegion) :
    (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜RWRegionsDisjoint rw ∧ RWRODisjoint rw (sepRegionsToMem ro)⌝ ∗
        (rwRegionsOwn rw ∗ regionsOwn ro) := by
  have hcomb : (rwRegionsOwn rw ∗ regionsOwn ro) ⊢
      ⌜RWRegionsDisjoint rw ∧ RWRODisjoint rw (sepRegionsToMem ro)⌝ := by
    have hrw : (rwRegionsOwn rw ∗ regionsOwn ro) ⊢ ⌜RWRegionsDisjoint rw⌝ :=
      Entails.trans (sepConj_elim_left _ _) (rwRegionsOwn_disjoint rw)
    refine Entails.trans (assert_pure_left hrw) ?_
    apply pure_sepConj_elim_left; intro hrw'
    refine Entails.trans (rwRegionsOwn_regionsOwn_disjoint rw ro) ?_
    exact pure_elim fun hro' => pure_intro ⟨hrw', hro'⟩
  exact assert_pure_left hcomb

/-- Every non-empty RW region in `RWRODisjoint rw ro` satisfies the user VA limit bound. -/
theorem RWRODisjoint.rw_va_bound {rw : List RWRegion} {ro : List ReadRegion}
    (hd : RWRODisjoint rw ro) {r : RWRegion} (hmem : r ∈ rw) (hpos : 0 < r.2.length) :
    r.1.toNat + r.2.length ≤ USER_VA_LIMIT :=
  hd.1 r hmem hpos

/-- Every non-empty RO region in `RWRODisjoint rw ro` satisfies the user VA limit bound. -/
theorem RWRODisjoint.ro_va_bound {rw : List RWRegion} {ro : List ReadRegion}
    (hd : RWRODisjoint rw ro) {s : ReadRegion} (hmem : s ∈ ro) (hpos : 0 < s.2.length) :
    s.1.toNat + s.2.length ≤ USER_VA_LIMIT :=
  hd.2.1 s hmem hpos

/-- Every RW region in `RWRODisjoint rw ro` satisfies the 64-bit non-wrap bound. -/
theorem RWRODisjoint.rw_bound64 {rw : List RWRegion} {ro : List ReadRegion}
    (hd : RWRODisjoint rw ro) {r : RWRegion} (hmem : r ∈ rw) :
    r.1.toNat + r.2.length ≤ 2 ^ 64 := by
  by_cases hpos : 0 < r.2.length
  · have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
    exact Nat.le_trans (hd.rw_va_bound hmem hpos) hlim
  · have := r.1.isLt
    omega

/-- Every RO region in `RWRODisjoint rw ro` satisfies the 64-bit non-wrap bound. -/
theorem RWRODisjoint.ro_bound64 {rw : List RWRegion} {ro : List ReadRegion}
    (hd : RWRODisjoint rw ro) {s : ReadRegion} (hmem : s ∈ ro) :
    s.1.toNat + s.2.length ≤ 2 ^ 64 := by
  by_cases hpos : 0 < s.2.length
  · have hlim : USER_VA_LIMIT ≤ 2 ^ 64 := by decide
    exact Nat.le_trans (hd.ro_va_bound hmem hpos) hlim
  · have := s.1.isLt
    omega

/-- Under `RWRODisjoint rw ro`, no non-empty access inside `(roBase, roBs) ∈ ro` lands in any
    `r ∈ rw`. -/
theorem RWRODisjoint.noOverlap_addr {rw : List RWRegion} {ro : List ReadRegion}
    (hd : RWRODisjoint rw ro) {r : RWRegion} (hr : r ∈ rw)
    {roBase addr : BitVec 64} {roBs : List (BitVec 8)} (hro : (roBase, roBs) ∈ ro)
    {w : Nat} (hw : 0 < w) (hbnd : (addr - roBase).toNat + w ≤ roBs.length) :
    ¬ ((addr - r.1).toNat + w ≤ r.2.length) := by
  by_cases h1 : r.2.length = 0
  · omega
  · have h2 : roBs.length ≠ 0 := by omega
    have hdisj : r.1.toNat + r.2.length ≤ roBase.toNat ∨ roBase.toNat + roBs.length ≤ r.1.toNat := by
      rcases hd.2.2 r hr (roBase, roBs) hro with h | h | h | h
      · exact absurd h h1
      · exact absurd h h2
      · exact Or.inl h
      · exact Or.inr h
    exact not_in_region_of_disjoint (addr_eq_base_add_sub_toNat' roBase addr) hw hbnd
      (hd.rw_bound64 hr) (hd.ro_bound64 hro) hdisj

/-- Offset form of `RWRODisjoint.noOverlap_addr`. -/
theorem RWRODisjoint.noOverlap {rw : List RWRegion} {ro : List ReadRegion}
    (hd : RWRODisjoint rw ro) {r : RWRegion} (hr : r ∈ rw)
    {roBase : BitVec 64} {roBs : List (BitVec 8)} (hro : (roBase, roBs) ∈ ro)
    {off w : Nat} (hw : 0 < w) (hoff : off + w ≤ roBs.length) :
    ¬ ((roBase + BitVec.ofNat 64 off - r.1).toNat + w ≤ r.2.length) := by
  have hbnd2 := hd.ro_bound64 hro
  dsimp only at hbnd2
  have hoff_lt : off < 2 ^ 64 := by omega
  have hsub : (roBase + BitVec.ofNat 64 off - roBase).toNat = off := by
    rw [BitVec.add_comm, BitVec.add_sub_cancel, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff_lt]
  exact hd.noOverlap_addr hr hro hw (by rwa [hsub])

private theorem writeRWRegions_preserves_shape {rw rw' : List RWRegion}
    {addr : BitVec 64} {patch : List (BitVec 8)}
    (hwrite : writeRWRegions rw addr patch = some rw') :
    rw'.map (fun r => (r.1, r.2.length)) = rw.map (fun r => (r.1, r.2.length)) := by
  induction rw generalizing rw' with
  | nil => simp [writeRWRegions] at hwrite
  | cons r rest ih =>
      rcases r with ⟨base, obs⟩
      simp only [writeRWRegions] at hwrite
      by_cases hcond : decide ((addr - base).toNat + patch.length ≤ obs.length) = true
      · simp only [hcond, ↓reduceIte, Option.some.injEq] at hwrite
        subst hwrite
        have hbnd : (addr - base).toNat + (patch.map some).length ≤ obs.length := by
          simpa using of_decide_eq_true hcond
        simp only [List.map_cons, writeOptSlice_length hbnd]
      · have hcond' : decide ((addr - base).toNat + patch.length ≤ obs.length) = false :=
          Bool.eq_false_iff.mpr hcond
        simp only [hcond', Bool.false_eq_true, ↓reduceIte] at hwrite
        cases hrest : writeRWRegions rest addr patch with
        | none => simp [hrest] at hwrite
        | some rest' =>
            simp only [hrest, Option.map_some, Option.some.injEq] at hwrite
            subst hwrite
            simp only [List.map_cons, ih hrest]

private theorem rwRegionsDisjoint_of_shape_eq :
    ∀ {rw1 rw2 : List RWRegion},
      rw1.map (fun r => (r.1, r.2.length)) = rw2.map (fun r => (r.1, r.2.length)) →
      RWRegionsDisjoint rw2 → RWRegionsDisjoint rw1
  | [], [], _, _ => trivial
  | r1 :: rest1, r2 :: rest2, hmap, hd => by
      simp only [List.map_cons, List.cons.injEq, Prod.mk.injEq] at hmap
      rcases hmap with ⟨⟨hb, hl⟩, hrestMap⟩
      rcases hd with ⟨hva, hhd, hrest⟩
      refine ⟨?_, ?_, rwRegionsDisjoint_of_shape_eq hrestMap hrest⟩
      · rw [hb, hl]; exact hva
      · intro r' hr'
        have hmemMap : (r'.1, r'.2.length) ∈ rest2.map (fun r => (r.1, r.2.length)) := by
          rw [← hrestMap]
          exact List.mem_map_of_mem hr'
        rcases List.mem_map.mp hmemMap with ⟨r2', hr2', heq⟩
        simp only [Prod.mk.injEq] at heq
        rw [hb, hl, ← heq.1, ← heq.2]
        exact hhd r2' hr2'

private theorem rwRODisjoint_of_shape_eq {rw1 rw2 : List RWRegion} {ro : List ReadRegion}
    (hmap : rw1.map (fun r => (r.1, r.2.length)) = rw2.map (fun r => (r.1, r.2.length)))
    (hd : RWRODisjoint rw2 ro) :
    RWRODisjoint rw1 ro := by
  rcases hd with ⟨hrwVa, hroVa, hdisj⟩
  refine ⟨?_, hroVa, ?_⟩
  · intro r1 hr1 hpos
    have hmemMap : (r1.1, r1.2.length) ∈ rw2.map (fun r => (r.1, r.2.length)) := by
      rw [← hmap]; exact List.mem_map_of_mem hr1
    rcases List.mem_map.mp hmemMap with ⟨r2, hr2, heq⟩
    simp only [Prod.mk.injEq] at heq
    rw [← heq.1, ← heq.2]
    exact hrwVa r2 hr2 (by rw [heq.2]; exact hpos)
  · intro r1 hr1 s hs
    have hmemMap : (r1.1, r1.2.length) ∈ rw2.map (fun r => (r.1, r.2.length)) := by
      rw [← hmap]; exact List.mem_map_of_mem hr1
    rcases List.mem_map.mp hmemMap with ⟨r2, hr2, heq⟩
    simp only [Prod.mk.injEq] at heq
    rw [← heq.1, ← heq.2]
    exact hdisj r2 hr2 s hs

/-- `writeRWRegions` preserves region bases and lengths, hence preserves `RWRegionsDisjoint`. -/
theorem RWRegionsDisjoint.writeRWRegions {rw rw' : List RWRegion}
    {addr : BitVec 64} {patch : List (BitVec 8)}
    (hd : RWRegionsDisjoint rw) (hwrite : writeRWRegions rw addr patch = some rw') :
    RWRegionsDisjoint rw' :=
  rwRegionsDisjoint_of_shape_eq (writeRWRegions_preserves_shape hwrite) hd

/-- `writeRWRegions` preserves region bases and lengths, hence preserves `RWRODisjoint`. -/
theorem RWRODisjoint.writeRWRegions {rw rw' : List RWRegion} {ro : List ReadRegion}
    {addr : BitVec 64} {patch : List (BitVec 8)}
    (hd : RWRODisjoint rw ro) (hwrite : writeRWRegions rw addr patch = some rw') :
    RWRODisjoint rw' ro :=
  rwRODisjoint_of_shape_eq (writeRWRegions_preserves_shape hwrite) hd

/-! ## Disjointness-Driven `readRWRegions` Miss & RO `readStateMem` Reductions -/

private theorem memWidth_bytes_pos' (w : MemWidth) : 0 < w.bytes := by
  cases w <;> decide

/-- If every region in `rw` fails to contain `[addr, addr + w.bytes)`, `readRWRegions` misses. -/
theorem readRWRegions_miss_of_noOverlap {rw : List RWRegion} {addr : BitVec 64} {w : MemWidth}
    (hno : ∀ r ∈ rw, ¬ ((addr - r.1).toNat + w.bytes ≤ r.2.length)) :
    readRWRegions rw addr w = .miss := by
  induction rw with
  | nil => rfl
  | cons r rest ih =>
      rw [readRWRegions_miss_cons (hno r (List.mem_cons_self ..))]
      exact ih (fun r' hr' => hno r' (List.mem_cons_of_mem _ hr'))

/-- If every region in `rw` fails to contain `[addr, addr + 16)`, `readRWRegions16` misses. -/
theorem readRWRegions16_miss_of_noOverlap {rw : List RWRegion} {addr : BitVec 64}
    (hno : ∀ r ∈ rw, ¬ ((addr - r.1).toNat + 16 ≤ r.2.length)) :
    readRWRegions16 rw addr = .miss := by
  induction rw with
  | nil => rfl
  | cons r rest ih =>
      rw [readRWRegions16_miss_cons (hno r (List.mem_cons_self ..))]
      exact ih (fun r' hr' => hno r' (List.mem_cons_of_mem _ hr'))

/-- If every region in `rw` fails to contain `[addr, addr + 32)`, `readRWRegions32` misses. -/
theorem readRWRegions32_miss_of_noOverlap {rw : List RWRegion} {addr : BitVec 64}
    (hno : ∀ r ∈ rw, ¬ ((addr - r.1).toNat + 32 ≤ r.2.length)) :
    readRWRegions32 rw addr = .miss := by
  induction rw with
  | nil => rfl
  | cons r rest ih =>
      rw [readRWRegions32_miss_cons (hno r (List.mem_cons_self ..))]
      exact ih (fun r' hr' => hno r' (List.mem_cons_of_mem _ hr'))

/-- Under `RWRODisjoint rw ro`, any in-bounds `w`-byte access inside `(roBase, roBs) ∈ ro`
    misses every region in `rw`. -/
theorem readRWRegions_miss_of_rwRODisjoint {rw : List RWRegion} {ro : List ReadRegion}
    {roBase addr : BitVec 64} {roBs : List (BitVec 8)} {w : MemWidth}
    (hdisj : RWRODisjoint rw ro)
    (hmem : (roBase, roBs) ∈ ro)
    (hbnd : (addr - roBase).toNat + w.bytes ≤ roBs.length) :
    readRWRegions rw addr w = .miss :=
  readRWRegions_miss_of_noOverlap fun _ hr =>
    hdisj.noOverlap_addr hr hmem (memWidth_bytes_pos' w) hbnd

/-- 16-byte counterpart of `readRWRegions_miss_of_rwRODisjoint`. -/
theorem readRWRegions16_miss_of_rwRODisjoint {rw : List RWRegion} {ro : List ReadRegion}
    {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    (hdisj : RWRODisjoint rw ro)
    (hmem : (roBase, roBs) ∈ ro)
    (hbnd : (addr - roBase).toNat + 16 ≤ roBs.length) :
    readRWRegions16 rw addr = .miss :=
  readRWRegions16_miss_of_noOverlap fun _ hr =>
    hdisj.noOverlap_addr hr hmem (by decide) hbnd

/-- 32-byte counterpart of `readRWRegions_miss_of_rwRODisjoint`. -/
theorem readRWRegions32_miss_of_rwRODisjoint {rw : List RWRegion} {ro : List ReadRegion}
    {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    (hdisj : RWRODisjoint rw ro)
    (hmem : (roBase, roBs) ∈ ro)
    (hbnd : (addr - roBase).toNat + 32 ≤ roBs.length) :
    readRWRegions32 rw addr = .miss :=
  readRWRegions32_miss_of_noOverlap fun _ hr =>
    hdisj.noOverlap_addr hr hmem (by decide) hbnd

/-- Direct head-RO reduction for `readStateMem`: when every `r ∈ rw` misses `[addr, addr + w.bytes)`
    and `[addr, addr + w.bytes)` lies inside the head RO region `(roBase, roBs)`, `readStateMem`
    reads directly from `roBs`. -/
theorem readStateMem_ro_of_noOverlap {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    {roRest : List ReadRegion} {rw : List RWRegion} {w : MemWidth}
    (hno : ∀ r ∈ rw, ¬ ((addr - r.1).toNat + w.bytes ≤ r.2.length))
    (hbnd : (addr - roBase).toNat + w.bytes ≤ roBs.length) :
    readStateMem ((roBase, roBs) :: roRest) rw addr w =
      some (Carbon.Pure.readSlice roBs (addr - roBase).toNat w.bytes) :=
  readStateMem_ro_in (readRWRegions_miss_of_noOverlap hno) hbnd

/-- 16-byte counterpart of `readStateMem_ro_of_noOverlap`. -/
theorem readStateMem16_ro_of_noOverlap {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    {roRest : List ReadRegion} {rw : List RWRegion}
    (hno : ∀ r ∈ rw, ¬ ((addr - r.1).toNat + 16 ≤ r.2.length))
    (hbnd : (addr - roBase).toNat + 16 ≤ roBs.length) :
    readStateMem16 ((roBase, roBs) :: roRest) rw addr =
      some (Carbon.Pure.readSlice roBs (addr - roBase).toNat 16) :=
  readStateMem16_ro_in (readRWRegions16_miss_of_noOverlap hno) hbnd

/-- 32-byte counterpart of `readStateMem_ro_of_noOverlap`. -/
theorem readStateMem32_ro_of_noOverlap {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    {roRest : List ReadRegion} {rw : List RWRegion}
    (hno : ∀ r ∈ rw, ¬ ((addr - r.1).toNat + 32 ≤ r.2.length))
    (hbnd : (addr - roBase).toNat + 32 ≤ roBs.length) :
    readStateMem32 ((roBase, roBs) :: roRest) rw addr =
      some (Carbon.Pure.readSlice roBs (addr - roBase).toNat 32) :=
  readStateMem32_ro_in (readRWRegions32_miss_of_noOverlap hno) hbnd

/-- Direct head-RO reduction for `readStateMem` under `RWRODisjoint rw ((roBase, roBs) :: roRest)`. -/
theorem readStateMem_ro_of_rwRODisjoint {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    {roRest : List ReadRegion} {rw : List RWRegion} {w : MemWidth}
    (hdisj : RWRODisjoint rw ((roBase, roBs) :: roRest))
    (hbnd : (addr - roBase).toNat + w.bytes ≤ roBs.length) :
    readStateMem ((roBase, roBs) :: roRest) rw addr w =
      some (Carbon.Pure.readSlice roBs (addr - roBase).toNat w.bytes) :=
  readStateMem_ro_in (readRWRegions_miss_of_rwRODisjoint hdisj (List.mem_cons_self ..) hbnd) hbnd

/-- 16-byte counterpart of `readStateMem_ro_of_rwRODisjoint`. -/
theorem readStateMem16_ro_of_rwRODisjoint {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    {roRest : List ReadRegion} {rw : List RWRegion}
    (hdisj : RWRODisjoint rw ((roBase, roBs) :: roRest))
    (hbnd : (addr - roBase).toNat + 16 ≤ roBs.length) :
    readStateMem16 ((roBase, roBs) :: roRest) rw addr =
      some (Carbon.Pure.readSlice roBs (addr - roBase).toNat 16) :=
  readStateMem16_ro_in (readRWRegions16_miss_of_rwRODisjoint hdisj (List.mem_cons_self ..) hbnd) hbnd

/-- 32-byte counterpart of `readStateMem_ro_of_rwRODisjoint`. -/
theorem readStateMem32_ro_of_rwRODisjoint {roBase addr : BitVec 64} {roBs : List (BitVec 8)}
    {roRest : List ReadRegion} {rw : List RWRegion}
    (hdisj : RWRODisjoint rw ((roBase, roBs) :: roRest))
    (hbnd : (addr - roBase).toNat + 32 ≤ roBs.length) :
    readStateMem32 ((roBase, roBs) :: roRest) rw addr =
      some (Carbon.Pure.readSlice roBs (addr - roBase).toNat 32) :=
  readStateMem32_ro_in (readRWRegions32_miss_of_rwRODisjoint hdisj (List.mem_cons_self ..) hbnd) hbnd

/-- From `rwRegionsOwn rw ∗ ptsTo roBase dq roBs`, every in-bounds `w`-byte read inside
    `[roBase, roBase + roBs.length)` misses every region in `rw`. -/
theorem rwRegionsOwn_ptsTo_readRWRegions_miss (rw : List RWRegion)
    (roBase : BitVec 64) (dq : Dfrac) (roBs : List (BitVec 8)) :
    (rwRegionsOwn rw ∗ ptsTo roBase dq roBs) ⊢
      ⌜∀ (addr : BitVec 64) (w : MemWidth),
        (addr - roBase).toNat + w.bytes ≤ roBs.length →
        readRWRegions rw addr w = .miss⌝ := by
  have hro : (rwRegionsOwn rw ∗ ptsTo roBase dq roBs) ⊢
      ⌜RWRODisjoint rw [(roBase, roBs)]⌝ := by
    have h := rwRegionsOwn_regionsOwn_disjoint rw [(roBase, dq, roBs)]
    simp only [regionsOwn, sepConj_emp, sepRegionsToMem, List.map_cons, List.map_nil] at h
    exact h
  exact Entails.trans hro (pure_elim fun hdisj =>
    pure_intro fun addr w hbnd =>
      readRWRegions_miss_of_rwRODisjoint hdisj (List.mem_cons_self ..) hbnd)

/-- From `rwRegionsOwn rw ∗ ptsTo roBase dq roBs`, every in-bounds `w`-byte read inside
    `[roBase, roBase + roBs.length)` misses `rw` and reads directly from the head RO region. -/
theorem rwRegionsOwn_ptsTo_readStateMem_ro (rw : List RWRegion)
    (roBase : BitVec 64) (dq : Dfrac) (roBs : List (BitVec 8)) (roRest : List ReadRegion) :
    (rwRegionsOwn rw ∗ ptsTo roBase dq roBs) ⊢
      ⌜∀ (addr : BitVec 64) (w : MemWidth),
        (addr - roBase).toNat + w.bytes ≤ roBs.length →
        readStateMem ((roBase, roBs) :: roRest) rw addr w =
          some (Carbon.Pure.readSlice roBs (addr - roBase).toNat w.bytes)⌝ :=
  Entails.trans (rwRegionsOwn_ptsTo_readRWRegions_miss rw roBase dq roBs)
    (pure_elim fun hmiss => pure_intro fun addr w hbnd =>
      readStateMem_ro_in (hmiss addr w hbnd) hbnd)

/-- 16-byte counterpart of `rwRegionsOwn_ptsTo_readStateMem_ro`. -/
theorem rwRegionsOwn_ptsTo_readStateMem16_ro (rw : List RWRegion)
    (roBase : BitVec 64) (dq : Dfrac) (roBs : List (BitVec 8)) (roRest : List ReadRegion) :
    (rwRegionsOwn rw ∗ ptsTo roBase dq roBs) ⊢
      ⌜∀ (addr : BitVec 64),
        (addr - roBase).toNat + 16 ≤ roBs.length →
        readStateMem16 ((roBase, roBs) :: roRest) rw addr =
          some (Carbon.Pure.readSlice roBs (addr - roBase).toNat 16)⌝ := by
  have hro : (rwRegionsOwn rw ∗ ptsTo roBase dq roBs) ⊢
      ⌜RWRODisjoint rw [(roBase, roBs)]⌝ := by
    have h := rwRegionsOwn_regionsOwn_disjoint rw [(roBase, dq, roBs)]
    simp only [regionsOwn, sepConj_emp, sepRegionsToMem, List.map_cons, List.map_nil] at h
    exact h
  exact Entails.trans hro (pure_elim fun hdisj =>
    pure_intro fun addr hbnd =>
      readStateMem16_ro_in
        (readRWRegions16_miss_of_rwRODisjoint hdisj (List.mem_cons_self ..) hbnd) hbnd)

/-! ## Focusing & Soundness of `readRWRegions`, `readStateMem`, & `writeRWRegions` -/

private theorem rwBytesOwnAux_split_three {base addr : BitVec 64}
    {obs : List (Option (BitVec 8))} {off len : Nat}
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + len ≤ obs.length) :
    rwBytesOwnAux base obs =
      (rwBytesOwnAux base (obs.take off) ∗
       rwBytesOwnAux addr (readOptSlice obs off len) ∗
       rwBytesOwnAux (base + BitVec.ofNat 64 (off + len)) (obs.drop (off + len))) := by
  have hpre : (obs.take off).length = off := by simp; omega
  have hmid : (readOptSlice obs off len).length = len := readOptSlice_length hbnd
  conv => lhs; rw [split_optSlice_three hbnd]
  rw [rwBytesOwnAux_append, rwBytesOwnAux_append, List.length_append, hpre, hmid, ← haddr,
      sepConj_assoc]

/-- Every `.hit bs` read from `readRWRegions` focuses `ptsTo addr .full bs ∗ R` out of
    `rwRegionsOwn rw` and restores `rwRegionsOwn rw` unchanged. -/
theorem readRWRegions_sound {rw : List RWRegion} {addr : BitVec 64} {w : MemWidth}
    {bs : List (BitVec 8)}
    (hread : readRWRegions rw addr w = .hit bs) :
    ∃ R : SepProp,
      bs.length = w.bytes ∧
      (rwRegionsOwn rw ⊢ ptsTo addr .full bs ∗ R) ∧
      (ptsTo addr .full bs ∗ R ⊢ rwRegionsOwn rw) := by
  induction rw with
  | nil => simp [readRWRegions] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      unfold readRWRegions at hread
      dsimp only at hread
      by_cases hcond : decide ((addr - base).toNat + w.bytes ≤ obs.length) = true
      · rw [ite_eq_left hcond] at hread
        have hbnd : (addr - base).toNat + w.bytes ≤ obs.length := of_decide_eq_true hcond
        cases hopt : readOptBytes (readOptSlice obs (addr - base).toNat w.bytes) with
        | none => rw [hopt] at hread; cases hread
        | some bs' =>
            rw [hopt] at hread
            cases hread
            have hslice : readOptSlice obs (addr - base).toNat w.bytes = bs.map some :=
              readOptBytes_eq_some_iff.mp hopt
            have hlen : bs.length = w.bytes := by
              rw [readOptBytes_length hopt, readOptSlice_length hbnd]
            have haddr := addr_eq_base_add_sub_toNat' base addr
            have hsplit := rwBytesOwnAux_split_three (obs := obs) haddr hbnd
            let R : SepProp :=
              ⌜obs.length ≤ 2 ^ 64⌝ ∗
              rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
              rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + w.bytes))
                (obs.drop ((addr - base).toNat + w.bytes)) ∗
              rwRegionsOwn rest
            refine ⟨R, hlen, ?_, ?_⟩
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              rw [sepConj_assoc]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              have hfront :
                  (ptsTo addr .full bs ∗
                   ⌜obs.length ≤ 2 ^ 64⌝ ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + w.bytes))
                     (obs.drop ((addr - base).toNat + w.bytes)) ∗
                   rwRegionsOwn rest) =
                  (⌜obs.length ≤ 2 ^ 64⌝ ∗
                   ptsTo addr .full bs ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + w.bytes))
                     (obs.drop ((addr - base).toNat + w.bytes)) ∗
                   rwRegionsOwn rest) := by sep_perm
              rw [hfront]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
      · rw [ite_eq_right hcond] at hread
        rcases ih hread with ⟨R', hlen, hfwd, hbwd⟩
        refine ⟨rwBytesOwn base obs ∗ R', hlen, ?_, ?_⟩
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (sepConj_mono_right (rwBytesOwn base obs) hfwd) (by sep_perm)
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (rwBytesOwn base obs) hbwd)

/-- Every successful `readStateMem` read focuses `ptsTo addr dq bs ∗ R` out of
    `rwRegionsOwn rw ∗ regionsOwn ro` and restores both unchanged. -/
theorem readStateMem_sound {ro : List SepRegion} {rw : List RWRegion}
    {addr : BitVec 64} {w : MemWidth} {bs : List (BitVec 8)}
    (hread : readStateMem (sepRegionsToMem ro) rw addr w = some bs) :
    ∃ (dq : Dfrac) (R : SepProp),
      bs.length = w.bytes ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ptsTo addr dq bs ∗ R) ∧
      (ptsTo addr dq bs ∗ R ⊢ rwRegionsOwn rw ∗ regionsOwn ro) := by
  unfold readStateMem at hread
  cases hrw : readRWRegions rw addr w with
  | hit bs' =>
      simp only [hrw, Option.some.injEq] at hread
      subst hread
      rcases readRWRegions_sound hrw with ⟨Rrw, hlen, hfwd, hbwd⟩
      refine ⟨.full, Rrw ∗ regionsOwn ro, hlen, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_left (regionsOwn ro) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_left (regionsOwn ro) hbwd)
  | uninit => simp [hrw] at hread
  | miss =>
      simp only [hrw] at hread
      rcases readMemRegions_sound hread with ⟨dq, Rro, hlen, hfwd, hbwd⟩
      refine ⟨dq, rwRegionsOwn rw ∗ Rro, hlen, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_right (rwRegionsOwn rw) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_right (rwRegionsOwn rw) hbwd)

/-- Every `.hit bs` 16-byte read from `readRWRegions16` focuses two adjacent 8-byte `.full` slices
    out of `rwRegionsOwn rw` and restores `rwRegionsOwn rw` unchanged. -/
theorem readRWRegions16_sound {rw : List RWRegion} {addr : BitVec 64}
    {bs : List (BitVec 8)}
    (hread : readRWRegions16 rw addr = .hit bs) :
    ∃ R : SepProp,
      (bs.take 8).length = 8 ∧
      (bs.drop 8).length = 8 ∧
      (rwRegionsOwn rw ⊢ ptsTo addr .full (bs.take 8) ∗ ptsTo (addr + 8#64) .full (bs.drop 8) ∗ R) ∧
      (ptsTo addr .full (bs.take 8) ∗ ptsTo (addr + 8#64) .full (bs.drop 8) ∗ R ⊢ rwRegionsOwn rw) := by
  induction rw with
  | nil => simp [readRWRegions16] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      unfold readRWRegions16 at hread
      dsimp only at hread
      by_cases hcond : decide ((addr - base).toNat + 16 ≤ obs.length) = true
      · rw [ite_eq_left hcond] at hread
        have hbnd : (addr - base).toNat + 16 ≤ obs.length := of_decide_eq_true hcond
        cases hopt : readOptBytes (readOptSlice obs (addr - base).toNat 16) with
        | none => rw [hopt] at hread; cases hread
        | some bs' =>
            rw [hopt] at hread
            cases hread
            have hslice : readOptSlice obs (addr - base).toNat 16 = bs.map some :=
              readOptBytes_eq_some_iff.mp hopt
            have hlen : bs.length = 16 := by
              rw [readOptBytes_length hopt, readOptSlice_length hbnd]
            have hlen1 : (bs.take 8).length = 8 := by rw [List.length_take]; omega
            have hlen2 : (bs.drop 8).length = 8 := by rw [List.length_drop]; omega
            have haddr := addr_eq_base_add_sub_toNat' base addr
            have hsplit := rwBytesOwnAux_split_three (obs := obs) haddr hbnd
            have hpair :
                ptsTo addr .full bs =
                  (ptsTo addr .full (bs.take 8) ∗ ptsTo (addr + 8#64) .full (bs.drop 8)) := by
              have happ := ptsTo_append (addr := addr) (dq := .full)
                (bs1 := bs.take 8) (bs2 := bs.drop 8) (by rw [hlen1, hlen2]; decide)
              rw [List.take_append_drop, hlen1] at happ
              exact happ
            let R : SepProp :=
              ⌜obs.length ≤ 2 ^ 64⌝ ∗
              rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
              rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + 16))
                (obs.drop ((addr - base).toNat + 16)) ∗
              rwRegionsOwn rest
            refine ⟨R, hlen1, hlen2, ?_, ?_⟩
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              rw [sepConj_assoc]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264, hpair]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              have hfront :
                  (ptsTo addr .full (bs.take 8) ∗
                   ptsTo (addr + 8#64) .full (bs.drop 8) ∗
                   ⌜obs.length ≤ 2 ^ 64⌝ ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + 16))
                     (obs.drop ((addr - base).toNat + 16)) ∗
                   rwRegionsOwn rest) =
                  (⌜obs.length ≤ 2 ^ 64⌝ ∗
                   (ptsTo addr .full (bs.take 8) ∗ ptsTo (addr + 8#64) .full (bs.drop 8)) ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + 16))
                     (obs.drop ((addr - base).toNat + 16)) ∗
                   rwRegionsOwn rest) := by sep_perm
              rw [hfront]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264, hpair]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
      · rw [ite_eq_right hcond] at hread
        rcases ih hread with ⟨R', hlen1, hlen2, hfwd, hbwd⟩
        refine ⟨rwBytesOwn base obs ∗ R', hlen1, hlen2, ?_, ?_⟩
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (sepConj_mono_right (rwBytesOwn base obs) hfwd) (by sep_perm)
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (rwBytesOwn base obs) hbwd)

/-- Every successful 16-byte `readStateMem16` read focuses two adjacent 8-byte slices under a
    single fractional permission `dq` out of `rwRegionsOwn rw ∗ regionsOwn ro` and restores both
    unchanged. -/
theorem readStateMem16_sound {ro : List SepRegion} {rw : List RWRegion}
    {addr : BitVec 64} {bs : List (BitVec 8)}
    (hread : readStateMem16 (sepRegionsToMem ro) rw addr = some bs) :
    ∃ (dq : Dfrac) (R : SepProp),
      (bs.take 8).length = 8 ∧
      (bs.drop 8).length = 8 ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢
        ptsTo addr dq (bs.take 8) ∗ ptsTo (addr + 8#64) dq (bs.drop 8) ∗ R) ∧
      (ptsTo addr dq (bs.take 8) ∗ ptsTo (addr + 8#64) dq (bs.drop 8) ∗ R ⊢
        rwRegionsOwn rw ∗ regionsOwn ro) := by
  unfold readStateMem16 at hread
  cases hrw : readRWRegions16 rw addr with
  | hit bs' =>
      simp only [hrw, Option.some.injEq] at hread
      subst hread
      rcases readRWRegions16_sound hrw with ⟨Rrw, hlen1, hlen2, hfwd, hbwd⟩
      refine ⟨.full, Rrw ∗ regionsOwn ro, hlen1, hlen2, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_left (regionsOwn ro) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_left (regionsOwn ro) hbwd)
  | uninit => simp [hrw] at hread
  | miss =>
      simp only [hrw] at hread
      rcases readMemRegions16_sound hread with ⟨dq, Rro, hlen1, hlen2, hfwd, hbwd⟩
      refine ⟨dq, rwRegionsOwn rw ∗ Rro, hlen1, hlen2, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_right (rwRegionsOwn rw) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_right (rwRegionsOwn rw) hbwd)

/-- Every `.hit bs` 32-byte read from `readRWRegions32` focuses two adjacent 16-byte `.full` slices
    out of `rwRegionsOwn rw` and restores `rwRegionsOwn rw` unchanged. -/
theorem readRWRegions32_sound {rw : List RWRegion} {addr : BitVec 64}
    {bs : List (BitVec 8)}
    (hread : readRWRegions32 rw addr = .hit bs) :
    ∃ R : SepProp,
      (bs.take 16).length = 16 ∧
      (bs.drop 16).length = 16 ∧
      (rwRegionsOwn rw ⊢ ptsTo addr .full (bs.take 16) ∗ ptsTo (addr + 16#64) .full (bs.drop 16) ∗ R) ∧
      (ptsTo addr .full (bs.take 16) ∗ ptsTo (addr + 16#64) .full (bs.drop 16) ∗ R ⊢ rwRegionsOwn rw) := by
  induction rw with
  | nil => simp [readRWRegions32] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      unfold readRWRegions32 at hread
      dsimp only at hread
      by_cases hcond : decide ((addr - base).toNat + 32 ≤ obs.length) = true
      · rw [ite_eq_left hcond] at hread
        have hbnd : (addr - base).toNat + 32 ≤ obs.length := of_decide_eq_true hcond
        cases hopt : readOptBytes (readOptSlice obs (addr - base).toNat 32) with
        | none => rw [hopt] at hread; cases hread
        | some bs' =>
            rw [hopt] at hread
            cases hread
            have hslice : readOptSlice obs (addr - base).toNat 32 = bs.map some :=
              readOptBytes_eq_some_iff.mp hopt
            have hlen : bs.length = 32 := by
              rw [readOptBytes_length hopt, readOptSlice_length hbnd]
            have hlen1 : (bs.take 16).length = 16 := by rw [List.length_take]; omega
            have hlen2 : (bs.drop 16).length = 16 := by rw [List.length_drop]; omega
            have haddr := addr_eq_base_add_sub_toNat' base addr
            have hsplit := rwBytesOwnAux_split_three (obs := obs) haddr hbnd
            have hpair :
                ptsTo addr .full bs =
                  (ptsTo addr .full (bs.take 16) ∗ ptsTo (addr + 16#64) .full (bs.drop 16)) := by
              have happ := ptsTo_append (addr := addr) (dq := .full)
                (bs1 := bs.take 16) (bs2 := bs.drop 16) (by rw [hlen1, hlen2]; decide)
              rw [List.take_append_drop, hlen1] at happ
              exact happ
            let R : SepProp :=
              ⌜obs.length ≤ 2 ^ 64⌝ ∗
              rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
              rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + 32))
                (obs.drop ((addr - base).toNat + 32)) ∗
              rwRegionsOwn rest
            refine ⟨R, hlen1, hlen2, ?_, ?_⟩
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              rw [sepConj_assoc]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264, hpair]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              have hfront :
                  (ptsTo addr .full (bs.take 16) ∗
                   ptsTo (addr + 16#64) .full (bs.drop 16) ∗
                   ⌜obs.length ≤ 2 ^ 64⌝ ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + 32))
                     (obs.drop ((addr - base).toNat + 32)) ∗
                   rwRegionsOwn rest) =
                  (⌜obs.length ≤ 2 ^ 64⌝ ∗
                   (ptsTo addr .full (bs.take 16) ∗ ptsTo (addr + 16#64) .full (bs.drop 16)) ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + 32))
                     (obs.drop ((addr - base).toNat + 32)) ∗
                   rwRegionsOwn rest) := by sep_perm
              rw [hfront]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264, hpair]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
      · rw [ite_eq_right hcond] at hread
        rcases ih hread with ⟨R', hlen1, hlen2, hfwd, hbwd⟩
        refine ⟨rwBytesOwn base obs ∗ R', hlen1, hlen2, ?_, ?_⟩
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (sepConj_mono_right (rwBytesOwn base obs) hfwd) (by sep_perm)
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (rwBytesOwn base obs) hbwd)

/-- Every successful 32-byte `readStateMem32` read focuses two adjacent 16-byte slices under a
    single fractional permission `dq` out of `rwRegionsOwn rw ∗ regionsOwn ro` and restores both
    unchanged. -/
theorem readStateMem32_sound {ro : List SepRegion} {rw : List RWRegion}
    {addr : BitVec 64} {bs : List (BitVec 8)}
    (hread : readStateMem32 (sepRegionsToMem ro) rw addr = some bs) :
    ∃ (dq : Dfrac) (R : SepProp),
      (bs.take 16).length = 16 ∧
      (bs.drop 16).length = 16 ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢
        ptsTo addr dq (bs.take 16) ∗ ptsTo (addr + 16#64) dq (bs.drop 16) ∗ R) ∧
      (ptsTo addr dq (bs.take 16) ∗ ptsTo (addr + 16#64) dq (bs.drop 16) ∗ R ⊢
        rwRegionsOwn rw ∗ regionsOwn ro) := by
  unfold readStateMem32 at hread
  cases hrw : readRWRegions32 rw addr with
  | hit bs' =>
      simp only [hrw, Option.some.injEq] at hread
      subst hread
      rcases readRWRegions32_sound hrw with ⟨Rrw, hlen1, hlen2, hfwd, hbwd⟩
      refine ⟨.full, Rrw ∗ regionsOwn ro, hlen1, hlen2, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_left (regionsOwn ro) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_left (regionsOwn ro) hbwd)
  | uninit => simp [hrw] at hread
  | miss =>
      simp only [hrw] at hread
      rcases readMemRegions32_sound hread with ⟨dq, Rro, hlen1, hlen2, hfwd, hbwd⟩
      refine ⟨dq, rwRegionsOwn rw ∗ Rro, hlen1, hlen2, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_right (rwRegionsOwn rw) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_right (rwRegionsOwn rw) hbwd)

/-- Every `.hit bs` `len`-byte read from `readRWRegionsN` focuses a contiguous `.full` slice
    out of `rwRegionsOwn rw` and restores `rwRegionsOwn rw` unchanged. -/
theorem readRWRegionsN_sound {rw : List RWRegion} {addr : BitVec 64} {len : Nat}
    {bs : List (BitVec 8)}
    (hread : readRWRegionsN rw addr len = .hit bs) :
    ∃ R : SepProp,
      bs.length = len ∧
      (rwRegionsOwn rw ⊢ ptsTo addr .full bs ∗ R) ∧
      (ptsTo addr .full bs ∗ R ⊢ rwRegionsOwn rw) := by
  induction rw with
  | nil => simp [readRWRegionsN] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      unfold readRWRegionsN at hread
      dsimp only at hread
      by_cases hcond : decide ((addr - base).toNat + len ≤ obs.length) = true
      · rw [ite_eq_left hcond] at hread
        have hbnd : (addr - base).toNat + len ≤ obs.length := of_decide_eq_true hcond
        cases hopt : readOptBytes (readOptSlice obs (addr - base).toNat len) with
        | none => rw [hopt] at hread; cases hread
        | some bs' =>
            rw [hopt] at hread
            cases hread
            have hslice : readOptSlice obs (addr - base).toNat len = bs.map some :=
              readOptBytes_eq_some_iff.mp hopt
            have hlen : bs.length = len := by
              rw [readOptBytes_length hopt, readOptSlice_length hbnd]
            have haddr := addr_eq_base_add_sub_toNat' base addr
            have hsplit := rwBytesOwnAux_split_three (obs := obs) haddr hbnd
            let R : SepProp :=
              ⌜obs.length ≤ 2 ^ 64⌝ ∗
              rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
              rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + len))
                (obs.drop ((addr - base).toNat + len)) ∗
              rwRegionsOwn rest
            refine ⟨R, hlen, ?_, ?_⟩
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              rw [sepConj_assoc]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              have hfront :
                  (ptsTo addr .full bs ∗
                   ⌜obs.length ≤ 2 ^ 64⌝ ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + len))
                     (obs.drop ((addr - base).toNat + len)) ∗
                   rwRegionsOwn rest) =
                  (⌜obs.length ≤ 2 ^ 64⌝ ∗
                   ptsTo addr .full bs ∗
                   rwBytesOwnAux base (obs.take (addr - base).toNat) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 ((addr - base).toNat + len))
                     (obs.drop ((addr - base).toNat + len)) ∗
                   rwRegionsOwn rest) := by sep_perm
              rw [hfront]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : bs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
      · rw [ite_eq_right hcond] at hread
        rcases ih hread with ⟨R', hlen, hfwd, hbwd⟩
        refine ⟨rwBytesOwn base obs ∗ R', hlen, ?_, ?_⟩
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (sepConj_mono_right (rwBytesOwn base obs) hfwd) (by sep_perm)
        · dsimp only [rwRegionsOwn]
          exact Entails.trans (by sep_perm) (sepConj_mono_right (rwBytesOwn base obs) hbwd)

/-- Every successful `len`-byte `readStateMemN` read focuses a contiguous `len`-byte slice under a
    fractional permission `dq` out of `rwRegionsOwn rw ∗ regionsOwn ro` and restores both unchanged. -/
theorem readStateMemN_sound {ro : List SepRegion} {rw : List RWRegion}
    {addr : BitVec 64} {len : Nat} {bs : List (BitVec 8)}
    (hread : readStateMemN (sepRegionsToMem ro) rw addr len = some bs) :
    ∃ (dq : Dfrac) (R : SepProp),
      bs.length = len ∧
      (rwRegionsOwn rw ∗ regionsOwn ro ⊢ ptsTo addr dq bs ∗ R) ∧
      (ptsTo addr dq bs ∗ R ⊢ rwRegionsOwn rw ∗ regionsOwn ro) := by
  unfold readStateMemN at hread
  cases hrw : readRWRegionsN rw addr len with
  | hit bs' =>
      simp only [hrw, Option.some.injEq] at hread
      subst hread
      rcases readRWRegionsN_sound hrw with ⟨Rrw, hlen, hfwd, hbwd⟩
      refine ⟨.full, Rrw ∗ regionsOwn ro, hlen, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_left (regionsOwn ro) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_left (regionsOwn ro) hbwd)
  | uninit => simp [hrw] at hread
  | miss =>
      simp only [hrw] at hread
      rcases readMemRegionsN_sound hread with ⟨dq, Rro, hlen, hfwd, hbwd⟩
      refine ⟨dq, rwRegionsOwn rw ∗ Rro, hlen, ?_, ?_⟩
      · exact Entails.trans (sepConj_mono_right (rwRegionsOwn rw) hfwd) (by sep_perm)
      · exact Entails.trans (by sep_perm) (sepConj_mono_right (rwRegionsOwn rw) hbwd)

/-- Every successful `writeRWRegions` store focuses `ptsToUninit addr patch.length ∗ R` (via a
    frame-preserving basic update) and recombines `ptsTo addr .full patch ∗ R` into
    `rwRegionsOwn rw'`. Uniformly handles initialized, uninitialized, and mixed regions. -/
theorem writeRWRegions_sound {rw rw' : List RWRegion} {addr : BitVec 64}
    {patch : List (BitVec 8)}
    (hwrite : writeRWRegions rw addr patch = some rw') :
    ∃ R : SepProp,
      (rwRegionsOwn rw ⊢ |==> (ptsToUninit addr patch.length ∗ R)) ∧
      (ptsTo addr .full patch ∗ R ⊢ rwRegionsOwn rw') := by
  induction rw generalizing rw' with
  | nil => simp [writeRWRegions] at hwrite
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      unfold writeRWRegions at hwrite
      dsimp only at hwrite
      let off := (addr - base).toNat
      by_cases hcond : decide (off + patch.length ≤ obs.length) = true
      · rw [ite_eq_left hcond] at hwrite
        cases hwrite
        have hbnd : off + patch.length ≤ obs.length := of_decide_eq_true hcond
        have haddr : addr = base + BitVec.ofNat 64 off := addr_eq_base_add_sub_toNat' base addr
        have hsplit := rwBytesOwnAux_split_three (obs := obs) haddr hbnd
        have hmid_len : (readOptSlice obs off patch.length).length = patch.length :=
          readOptSlice_length hbnd
        let R : SepProp :=
          ⌜obs.length ≤ 2 ^ 64⌝ ∗
          rwBytesOwnAux base (obs.take off) ∗
          rwBytesOwnAux (base + BitVec.ofNat 64 (off + patch.length))
            (obs.drop (off + patch.length)) ∗
          rwRegionsOwn rest
        refine ⟨R, ?_, ?_⟩
        · dsimp only [rwRegionsOwn, rwBytesOwn, R]
          rw [sepConj_assoc]
          apply pure_sepConj_elim_left
          intro h264
          have hmid264 : (readOptSlice obs off patch.length).length ≤ 2 ^ 64 := by
            rw [hmid_len]; omega
          rw [hsplit]
          have hmid_upd :
              rwBytesOwnAux addr (readOptSlice obs off patch.length) ⊢
                |==> ptsToUninit addr patch.length := by
            have hu := rwBytesOwnAux_to_ptsToUninit (base := addr) hmid264
            rwa [hmid_len] at hu
          have hperm1 :
              ((rwBytesOwnAux base (obs.take off) ∗
                rwBytesOwnAux addr (readOptSlice obs off patch.length) ∗
                rwBytesOwnAux (base + BitVec.ofNat 64 (off + patch.length))
                  (obs.drop (off + patch.length))) ∗
               rwRegionsOwn rest) ⊢
              (rwBytesOwnAux addr (readOptSlice obs off patch.length) ∗ R) := by
            dsimp only [R]
            refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
            sep_perm
          exact Entails.trans hperm1
            (Entails.trans (sepConj_mono_left R hmid_upd) (bupd_frame_r _ R))
        · dsimp only [rwRegionsOwn, rwBytesOwn, R]
          have hfront :
              (ptsTo addr .full patch ∗
               ⌜obs.length ≤ 2 ^ 64⌝ ∗
               rwBytesOwnAux base (obs.take off) ∗
               rwBytesOwnAux (base + BitVec.ofNat 64 (off + patch.length))
                 (obs.drop (off + patch.length)) ∗
               rwRegionsOwn rest) =
              (⌜obs.length ≤ 2 ^ 64⌝ ∗
               ptsTo addr .full patch ∗
               rwBytesOwnAux base (obs.take off) ∗
               rwBytesOwnAux (base + BitVec.ofNat 64 (off + patch.length))
                 (obs.drop (off + patch.length)) ∗
               rwRegionsOwn rest) := by sep_perm
          rw [hfront]
          apply pure_sepConj_elim_left
          intro h264
          have hp264 : patch.length ≤ 2 ^ 64 := by omega
          have hpre_len : (obs.take off).length = off := by rw [List.length_take]; omega
          have hpm_len : (patch.map some).length = patch.length := List.length_map ..
          have hout_len : (writeOptSlice obs off (patch.map some)).length ≤ 2 ^ 64 := by
            rw [writeOptSlice_length (by rw [hpm_len]; exact hbnd)]
            exact h264
          have hout_split :
              rwBytesOwnAux base (writeOptSlice obs off (patch.map some)) =
                (rwBytesOwnAux base (obs.take off) ∗
                 rwBytesOwnAux addr (patch.map some) ∗
                 rwBytesOwnAux (base + BitVec.ofNat 64 (off + patch.length))
                   (obs.drop (off + patch.length))) := by
            unfold writeOptSlice
            rw [rwBytesOwnAux_append, rwBytesOwnAux_append, List.length_append, hpre_len,
                hpm_len, ← haddr, sepConj_assoc]
          rw [hout_split, ← ptsTo_eq_rwBytesOwnAux hp264]
          refine Entails.trans (pure_sepConj_intro_left hout_len Entails.rfl) ?_
          sep_perm
      · rw [ite_eq_right hcond] at hwrite
        cases hrec : writeRWRegions rest addr patch with
        | none => rw [hrec] at hwrite; cases hwrite
        | some rest' =>
            rw [hrec] at hwrite
            simp only [Option.map_some, Option.some.injEq] at hwrite
            subst hwrite
            rcases ih hrec with ⟨R', hfwd, hbwd⟩
            refine ⟨rwBytesOwn base obs ∗ R', ?_, ?_⟩
            · dsimp only [rwRegionsOwn]
              refine Entails.trans (sepConj_mono_right (rwBytesOwn base obs) hfwd) ?_
              refine Entails.trans (bupd_frame_l (rwBytesOwn base obs) _) ?_
              exact bupd_mono (by sep_perm)
            · dsimp only [rwRegionsOwn]
              exact Entails.trans (by sep_perm) (sepConj_mono_right (rwBytesOwn base obs) hbwd)

/-- Simultaneous read-and-update focusing lemma for atomic RMW / CAS / STXR on initialized
    `RWRegion`s: if `readRWRegions rw addr w = .hit oldBs` and `writeRWRegions rw addr newBs =
    some rw'` with `newBs.length = w.bytes`, then the same residual frame `R` focuses
    `ptsTo addr .full oldBs ∗ R` from `rwRegionsOwn rw`, restores `rwRegionsOwn rw` on `oldBs`,
    and recombines `rwRegionsOwn rw'` on `newBs`. -/
theorem readWriteRWRegions_sound {rw rw' : List RWRegion} {addr : BitVec 64} {w : MemWidth}
    {oldBs newBs : List (BitVec 8)}
    (hread : readRWRegions rw addr w = .hit oldBs)
    (hlenNew : newBs.length = w.bytes)
    (hwrite : writeRWRegions rw addr newBs = some rw') :
    ∃ R : SepProp,
      oldBs.length = w.bytes ∧
      (rwRegionsOwn rw ⊢ ptsTo addr .full oldBs ∗ R) ∧
      (ptsTo addr .full oldBs ∗ R ⊢ rwRegionsOwn rw) ∧
      (ptsTo addr .full newBs ∗ R ⊢ rwRegionsOwn rw') := by
  induction rw generalizing rw' with
  | nil => simp [readRWRegions] at hread
  | cons hd rest ih =>
      rcases hd with ⟨base, obs⟩
      unfold readRWRegions at hread
      unfold writeRWRegions at hwrite
      dsimp only at hread hwrite
      let off := (addr - base).toNat
      by_cases hcond : decide (off + w.bytes ≤ obs.length) = true
      · have hcondW : decide (off + newBs.length ≤ obs.length) = true := by
          rw [hlenNew]; exact hcond
        rw [ite_eq_left hcond] at hread
        rw [ite_eq_left hcondW] at hwrite
        cases hwrite
        have hbnd : off + w.bytes ≤ obs.length := of_decide_eq_true hcond
        cases hopt : readOptBytes (readOptSlice obs off w.bytes) with
        | none => rw [hopt] at hread; cases hread
        | some bs' =>
            rw [hopt] at hread
            cases hread
            have hslice : readOptSlice obs off w.bytes = oldBs.map some :=
              readOptBytes_eq_some_iff.mp hopt
            have hlen : oldBs.length = w.bytes := by
              rw [readOptBytes_length hopt, readOptSlice_length hbnd]
            have haddr : addr = base + BitVec.ofNat 64 off :=
              addr_eq_base_add_sub_toNat' base addr
            have hsplit := rwBytesOwnAux_split_three (obs := obs) haddr hbnd
            let R : SepProp :=
              ⌜obs.length ≤ 2 ^ 64⌝ ∗
              rwBytesOwnAux base (obs.take off) ∗
              rwBytesOwnAux (base + BitVec.ofNat 64 (off + w.bytes))
                (obs.drop (off + w.bytes)) ∗
              rwRegionsOwn rest
            refine ⟨R, hlen, ?_, ?_, ?_⟩
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              rw [sepConj_assoc]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : oldBs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              have hfront :
                  (ptsTo addr .full oldBs ∗
                   ⌜obs.length ≤ 2 ^ 64⌝ ∗
                   rwBytesOwnAux base (obs.take off) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 (off + w.bytes))
                     (obs.drop (off + w.bytes)) ∗
                   rwRegionsOwn rest) =
                  (⌜obs.length ≤ 2 ^ 64⌝ ∗
                   ptsTo addr .full oldBs ∗
                   rwBytesOwnAux base (obs.take off) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 (off + w.bytes))
                     (obs.drop (off + w.bytes)) ∗
                   rwRegionsOwn rest) := by sep_perm
              rw [hfront]
              apply pure_sepConj_elim_left
              intro h264
              have hbs264 : oldBs.length ≤ 2 ^ 64 := by omega
              rw [hsplit, hslice, ← ptsTo_eq_rwBytesOwnAux hbs264]
              refine Entails.trans (pure_sepConj_intro_left h264 Entails.rfl) ?_
              sep_perm
            · dsimp only [rwRegionsOwn, rwBytesOwn, R]
              have hfront :
                  (ptsTo addr .full newBs ∗
                   ⌜obs.length ≤ 2 ^ 64⌝ ∗
                   rwBytesOwnAux base (obs.take off) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 (off + w.bytes))
                     (obs.drop (off + w.bytes)) ∗
                   rwRegionsOwn rest) =
                  (⌜obs.length ≤ 2 ^ 64⌝ ∗
                   ptsTo addr .full newBs ∗
                   rwBytesOwnAux base (obs.take off) ∗
                   rwBytesOwnAux (base + BitVec.ofNat 64 (off + w.bytes))
                     (obs.drop (off + w.bytes)) ∗
                   rwRegionsOwn rest) := by sep_perm
              rw [hfront]
              apply pure_sepConj_elim_left
              intro h264
              have hp264 : newBs.length ≤ 2 ^ 64 := by omega
              have hpre_len : (obs.take off).length = off := by rw [List.length_take]; omega
              have hpm_len : (newBs.map some).length = w.bytes := by
                rw [List.length_map, hlenNew]
              have hout_len : (writeOptSlice obs off (newBs.map some)).length ≤ 2 ^ 64 := by
                rw [writeOptSlice_length (by rw [hpm_len]; exact hbnd)]
                exact h264
              have hout_split :
                  rwBytesOwnAux base (writeOptSlice obs off (newBs.map some)) =
                    (rwBytesOwnAux base (obs.take off) ∗
                     rwBytesOwnAux addr (newBs.map some) ∗
                     rwBytesOwnAux (base + BitVec.ofNat 64 (off + w.bytes))
                       (obs.drop (off + w.bytes))) := by
                unfold writeOptSlice
                rw [rwBytesOwnAux_append, rwBytesOwnAux_append, List.length_append, hpre_len,
                    hpm_len, ← haddr, sepConj_assoc]
              rw [hout_split, ← ptsTo_eq_rwBytesOwnAux hp264]
              refine Entails.trans (pure_sepConj_intro_left hout_len Entails.rfl) ?_
              sep_perm
      · have hcondW : decide (off + newBs.length ≤ obs.length) ≠ true := by
          rw [hlenNew]; exact hcond
        rw [ite_eq_right hcond] at hread
        rw [ite_eq_right hcondW] at hwrite
        cases hrec : writeRWRegions rest addr newBs with
        | none => rw [hrec] at hwrite; cases hwrite
        | some rest' =>
            rw [hrec] at hwrite
            simp only [Option.map_some, Option.some.injEq] at hwrite
            subst hwrite
            rcases ih hread hrec with ⟨R', hlen, hfwd, hrest, hupd⟩
            refine ⟨rwBytesOwn base obs ∗ R', hlen, ?_, ?_, ?_⟩
            · dsimp only [rwRegionsOwn]
              exact Entails.trans (sepConj_mono_right (rwBytesOwn base obs) hfwd) (by sep_perm)
            · dsimp only [rwRegionsOwn]
              exact Entails.trans (by sep_perm) (sepConj_mono_right (rwBytesOwn base obs) hrest)
            · dsimp only [rwRegionsOwn]
              exact Entails.trans (by sep_perm) (sepConj_mono_right (rwBytesOwn base obs) hupd)

/-! ## Soundness of `evalStateOps`, `evalStateFuel`, & `extractState` -/

/-- Soundness of straight-line state-passing operation evaluation into `wpOps`.
    Uses `wpOps_bupd` internally on `.store` so no `|==>` escapes to callers. -/
theorem evalStateOps_sound {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {ops : List Op} {env env' : List Val}
    {rw rw' : List RWRegion} {R : SepProp} {k : List Val → SepProp → Prop}
    (heval : evalStateOps callees.symAddr (sepRegionsToMem ro) ops env rw = some (env', rw'))
    (hk : wpOps callees ab [] env' (rwRegionsOwn rw' ∗ regionsOwn ro ∗ R) k) :
    wpOps callees ab ops env (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) k := by
  induction ops generalizing env rw with
  | nil =>
      simp only [evalStateOps, Option.some.injEq, Prod.mk.injEq] at heval
      rcases heval with ⟨rfl, rfl⟩
      exact hk
  | cons op rest ih =>
      cases op with
      | pure p args =>
          cases p with
          | allocaAddr _ _ =>
              simp [evalStateOps] at heval
          | _ =>
              simp only [evalStateOps] at heval
              apply wpOps_step
              dsimp only [wpOpStep]
              rw [evalPureOp_allocaBase_irrel callees.symAddr ab (fun _ => 0#64) _ _
                (by intro _ _ h; cases h)]
              exact ih heval
      | load w signed out64 addrIdx =>
          simp only [evalStateOps, bind, Option.bind] at heval
          cases hread : readStateMem (sepRegionsToMem ro) rw (envGet env addrIdx).as64 w with
          | none => simp [hread] at heval
          | some bs =>
              simp only [hread] at heval
              rcases readStateMem_sound hread with ⟨dq, Rmem, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rmem ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hfwd) (by sep_perm))
              · refine wpOps.conseq ?_ (ih heval)
                exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hbwd) (by sep_perm))
      | store w addrIdx valIdx =>
          simp only [evalStateOps, bind, Option.bind] at heval
          cases hwrite :
              writeRWRegions rw (envGet env addrIdx).as64 (encodeStoreVal w (envGet env valIdx)) with
          | none => simp [hwrite] at heval
          | some rw1 =>
              simp only [hwrite] at heval
              rcases writeRWRegions_sound hwrite with ⟨Rrw, hfwd, hbwd⟩
              have hlen : (encodeStoreVal w (envGet env valIdx)).length = w.bytes :=
                encodeStoreVal_len w (envGet env valIdx)
              rw [hlen] at hfwd
              refine wpOps_bupd (Q := ptsToUninit (envGet env addrIdx).as64 w.bytes ∗
                  (Rrw ∗ regionsOwn ro ∗ R)) ?_ ?_
              · refine Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hfwd) ?_
                refine Entails.trans (bupd_frame_r _ (regionsOwn ro ∗ R)) ?_
                exact bupd_mono (by sep_perm)
              · apply wpOps_step
                refine ⟨Rrw ∗ regionsOwn ro ∗ R, Or.inl Entails.rfl, ?_⟩
                refine wpOps.conseq ?_ (ih heval)
                exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hbwd) (by sep_perm))
      | loadPair64 addrIdx =>
          simp only [evalStateOps, bind, Option.bind] at heval
          cases hread : readStateMem16 (sepRegionsToMem ro) rw (envGet env addrIdx).as64 with
          | none => simp [hread] at heval
          | some bs =>
              simp only [hread] at heval
              rcases readStateMem16_sound hread with ⟨dq, Rmem, hlen1, hlen2, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs.take 8, bs.drop 8, Rmem ∗ R, hlen1, hlen2, ?_, ?_⟩
              · exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hfwd) (by sep_perm))
              · refine wpOps.conseq ?_ (ih heval)
                exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hbwd) (by sep_perm))
      | loadD addrIdx =>
          simp only [evalStateOps, bind, Option.bind] at heval
          cases hread : readStateMem (sepRegionsToMem ro) rw (envGet env addrIdx).as64 .X64 with
          | none => simp [hread] at heval
          | some bs =>
              simp only [hread] at heval
              rcases readStateMem_sound hread with ⟨dq, Rmem, hlen, hfwd, hbwd⟩
              apply wpOps_step
              refine ⟨dq, bs, Rmem ∗ R, hlen, ?_, ?_⟩
              · exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hfwd) (by sep_perm))
              · refine wpOps.conseq ?_ (ih heval)
                exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left R hbwd) (by sep_perm))
      | storePair64 addrIdx val1Idx val2Idx =>
          simp only [evalStateOps, bind, Option.bind] at heval
          let bs1 := Arm64.leBytes64 (envGet env val1Idx).as64
          let bs2 := Arm64.leBytes64 (envGet env val2Idx).as64
          cases hwrite : writeRWRegions rw (envGet env addrIdx).as64 (bs1 ++ bs2) with
          | none =>
              change (writeRWRegions rw (envGet env addrIdx).as64 (bs1 ++ bs2)).bind _ = _ at heval
              simp [hwrite] at heval
          | some rw1 =>
              change (writeRWRegions rw (envGet env addrIdx).as64 (bs1 ++ bs2)).bind _ = _ at heval
              simp only [hwrite] at heval
              rcases writeRWRegions_sound hwrite with ⟨Rrw, hfwd, hbwd⟩
              have hlen1 : bs1.length = 8 := rfl
              have hlen2 : bs2.length = 8 := rfl
              have hlen16 : (bs1 ++ bs2).length = 16 := rfl
              rw [hlen16] at hfwd
              apply wpOps_step
              refine ⟨Rrw ∗ regionsOwn ro ∗ R, ?_, ?_⟩
              · refine Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hfwd) ?_
                refine Entails.trans (bupd_frame_r _ (regionsOwn ro ∗ R)) ?_
                exact bupd_mono (by sep_perm)
              · refine wpOps.conseq ?_ (ih heval)
                have hjoin :
                    (ptsTo (envGet env addrIdx).as64 .full bs1 ∗
                     ptsTo ((envGet env addrIdx).as64 + 8#64) .full bs2) =
                      ptsTo (envGet env addrIdx).as64 .full (bs1 ++ bs2) := by
                  have happ := ptsTo_append (addr := (envGet env addrIdx).as64) (dq := .full)
                    (bs1 := bs1) (bs2 := bs2) (by rw [hlen1, hlen2]; decide)
                  rw [hlen1] at happ
                  exact happ.symm
                have hperm :
                    (ptsTo (envGet env addrIdx).as64 .full bs1 ∗
                     ptsTo ((envGet env addrIdx).as64 + 8#64) .full bs2 ∗
                     Rrw ∗ regionsOwn ro ∗ R) =
                    ((ptsTo (envGet env addrIdx).as64 .full bs1 ∗
                      ptsTo ((envGet env addrIdx).as64 + 8#64) .full bs2) ∗
                     Rrw ∗ regionsOwn ro ∗ R) := by sep_perm
                rw [hperm, hjoin]
                exact Entails.trans (by sep_perm)
                  (Entails.trans (sepConj_mono_left (regionsOwn ro ∗ R) hbwd) (by sep_perm))
      | undef64 | loadQ _ | loadPairQ _ | loadVecN _ _ _
      | storeD _ _ | storeQ _ _ | storePairQ _ _ _ | storeVecN _ _ _
      | loadAtomic _ _ _ | storeAtomic _ _ _ | atomicRmw _ _ _ _ _ | cas _ _ _ _ _ | stxr _ _ _
      | call _ _ _ | callIndirect _ _ _ =>
          simp [evalStateOps] at heval

/-- Once-and-for-all soundness of `evalStateFuel` into `IRReaches` (covers both DAGs and loops). -/
theorem evalStateFuel_sound {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args retVals : List Val}
    {rw rw' : List RWRegion} {R : SepProp}
    (heval : evalStateFuel fn callees.symAddr (sepRegionsToMem ro) fuel bid args rw =
      some (retVals, rw'))
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ R ⊢ post retVals) :
    IRReaches fn callees ab post bid args (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
  induction fuel generalizing bid args rw with
  | zero =>
      simp [evalStateFuel] at heval
  | succ fuel ih =>
      simp only [evalStateFuel, bind, Option.bind] at heval
      cases hblk : fn.blocks[bid]? with
      | none => simp [hblk] at heval
      | some blk =>
          simp only [hblk] at heval
          cases hops : evalStateOps callees.symAddr (sepRegionsToMem ro) blk.ops args.reverse rw with
          | none => simp [hops] at heval
          | some st =>
              rcases st with ⟨env, rw1⟩
              simp only [hops] at heval
              apply IRReaches.step hblk
              dsimp only [wpBlock]
              apply evalStateOps_sound hops
              apply wpOps.nil
              cases hterm : blk.term with
              | ret vs =>
                  simp only [hterm, Option.some.injEq, Prod.mk.injEq] at heval
                  rcases heval with ⟨hret, hrw⟩
                  subst hrw
                  dsimp only [wpTerm]
                  rw [hret]
                  exact hpost
              | jump tgt jargs =>
                  simp only [hterm] at heval
                  dsimp only [wpTerm]
                  exact ih heval
              | condBr c tTgt tArgs fTgt fArgs =>
                  simp only [hterm] at heval
                  dsimp only [wpTerm]
                  constructor
                  · intro ht
                    simp only [ht, ↓reduceIte] at heval
                    exact ih heval
                  · intro hf
                    simp only [hf, Bool.false_eq_true, ↓reduceIte] at heval
                    exact ih heval
              | switch scrut cases =>
                  simp only [hterm] at heval
                  cases hsw : lookupSwitch (envGet env scrut).as64 cases with
                  | none => simp [hsw] at heval
                  | some arm =>
                      rcases arm with ⟨tgt, jargs⟩
                      simp only [hsw] at heval
                      dsimp only [wpTerm]
                      exact wpSwitch_of_lookupSwitch hsw (ih heval)
              | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable =>
                  simp [hterm] at heval

/-- Disjointness-aware variant of `evalStateFuel_sound`: extracts `RWRegionsDisjoint rw` and
    `RWRODisjoint rw (sepRegionsToMem ro)` directly from `rwRegionsOwn rw ∗ regionsOwn ro`
    before evaluating `evalStateFuel`. -/
theorem evalStateFuel_sound_disjoint {fn : IRFn} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ro : List SepRegion} {post : List Val → SepProp}
    {fuel : Nat} {bid : BlockId} {args retVals : List Val}
    {rw rw' : List RWRegion} {R : SepProp}
    (heval : RWRegionsDisjoint rw → RWRODisjoint rw (sepRegionsToMem ro) →
      evalStateFuel fn callees.symAddr (sepRegionsToMem ro) fuel bid args rw =
        some (retVals, rw'))
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ R ⊢ post retVals) :
    IRReaches fn callees ab post bid args (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
  have hdisj : rwRegionsOwn rw ∗ regionsOwn ro ∗ R ⊢
      ⌜RWRegionsDisjoint rw ∧ RWRODisjoint rw (sepRegionsToMem ro)⌝ ∗
        (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
    have h1 := sepConj_mono_left R (rwRegionsOwn_regionsOwn_extract_disjoint rw ro)
    exact Entails.trans (by sep_perm) (Entails.trans h1 (by sep_perm))
  refine IRReaches.conseq hdisj (IRReaches.pure_left fun ⟨hdRW, hdRO⟩ => ?_)
  exact evalStateFuel_sound (heval hdRW hdRO) hpost

/-- Soundness corollary for acyclic state-passing functions certified by `extractState`. -/
theorem extractState_sound {fn : IRFn} {p : StateProg} {callees : CalleeEnv}
    {ab : AllocaId → BitVec 64} {ro : List SepRegion} {post : List Val → SepProp}
    {args retVals : List Val} {rw rw' : List RWRegion} {R : SepProp}
    (hextract : extractState fn = some p)
    (heval : evalState p callees.symAddr (sepRegionsToMem ro) args rw = some (retVals, rw'))
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ R ⊢ post retVals) :
    IRReaches fn callees ab post fn.entry args (rwRegionsOwn rw ∗ regionsOwn ro ∗ R) := by
  have hfn : p.fn = fn := extractState_fn hextract
  unfold evalState at heval
  rw [hfn] at heval
  exact evalStateFuel_sound heval hpost

end VDec.Extract
