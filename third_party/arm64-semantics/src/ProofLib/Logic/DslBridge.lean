/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Dsl
public import ProofLib.Logic.ABI
public import ProofLib.Logic.Core
public import ProofLib.Logic.Hoare
public import ProofLib.Logic.World
public import ProofLib.Core.ObjUnit
import ProofLib.Process.ElfInit

/-!
# Ground Specification DSL Bridge (`ProofLib.Logic.DslBridge`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`).
- **Purpose**: Bridges `Carbon.AbiCallOk` machine-code proofs into opt-in ground `Specs.Dsl`
  library contracts (`Specs.Dsl.subroutine_ok`, `Specs.Dsl.elfSubroutineOk`,
  `Specs.Dsl.ElfLib.subroutineOk`) with zero machine re-proving:
  1. Exact bijection `toGroundHeap` / `ofGroundHeap` between `Specs.Dsl.Heap` and
     `Carbon.GroundHeap` preserving `Disjoint`, `union`, `GhostValid`, `Matches`, and `Sub`.
  2. State-independent exact embedding `toDslExact` (via `GroundHoldsExactBupd`, supporting
     both initialized `ptsTo` / `ghostNatMapFrag` and uninitialized `ptsToUninit` / `StackBelow`)
     and state-indexed embedding `toDslAt` (via `GroundHoldsAt`, for allocator pools and runtime
     environments).
  3. Compositional `GroundPeel` typeclass and ground-DSL ↔ `AtomSep` translation lemmas for
     `pointsTo8`, `pointsToBytes`, `pointsToBytesRO`, `pointsTo16`/`32`/`64`/`128`, `memRegion`,
     and `stackFrame` / `stackFrameAt`.
  4. Core adequacy bridges `Carbon.AbiCallOk.to_subroutine_ok`, `to_elfSubroutineOk`, and
     `to_elfLib_subroutineOk`, plus OS- and ABI-parametric `Specs.Dsl.Core` bridges
     (`abiCallOk_to_subroutine_ok_with`, `abiCallOk_fixedX18_to_subroutine_ok_core`) supporting
     `.sysv`, `.fixedX18`, and `.fixedX18PreserveTpidr` over arbitrary `CpuState OsExt VmExt`
     without Linux `SigStateInv` or `Program.pureMem`.
-/

set_option autoImplicit false

public section

namespace Carbon.DslBridge

open Arm64 Arm64.Process Carbon

/-! ## 1. Exact Bijection `Specs.Dsl.Heap ↔ Carbon.GroundHeap` -/

/-- Convert a `Specs.Dsl.HeapCell` into a `Carbon.GroundCell`. -/
@[expose] def toGroundCell : Specs.Dsl.HeapCell → GroundCell
  | .rw b => .rw b
  | .ro b => .ro b
  | .protNone => .protNone
  | .lazy => .lazy

/-- Convert a `Carbon.GroundCell` into a `Specs.Dsl.HeapCell`. -/
@[expose] def ofGroundCell : GroundCell → Specs.Dsl.HeapCell
  | .rw b => .rw b
  | .ro b => .ro b
  | .protNone => .protNone
  | .lazy => .lazy

@[simp] theorem ofGroundCell_toGroundCell (c : Specs.Dsl.HeapCell) :
    ofGroundCell (toGroundCell c) = c := by cases c <;> rfl

@[simp] theorem toGroundCell_ofGroundCell (c : GroundCell) :
    toGroundCell (ofGroundCell c) = c := by cases c <;> rfl

/-- Convert a `Specs.Dsl.Heap` into a `Carbon.GroundHeap`. -/
@[expose] def toGroundHeap (h : Specs.Dsl.Heap) : GroundHeap where
  phys a := (h.phys a).map toGroundCell
  auth := h.auth
  frag := h.frag

/-- Convert a `Carbon.GroundHeap` into a `Specs.Dsl.Heap`. -/
@[expose] def ofGroundHeap (h : GroundHeap) : Specs.Dsl.Heap where
  phys a := (h.phys a).map ofGroundCell
  auth := h.auth
  frag := h.frag

@[simp] theorem ofGroundHeap_toGroundHeap (h : Specs.Dsl.Heap) :
    ofGroundHeap (toGroundHeap h) = h := by
  cases h with
  | mk p a f =>
    dsimp only [ofGroundHeap, toGroundHeap]
    congr 1; funext x
    cases p x with
    | none => rfl
    | some c => simp [ofGroundCell_toGroundCell]

@[simp] theorem toGroundHeap_ofGroundHeap (h : GroundHeap) :
    toGroundHeap (ofGroundHeap h) = h := by
  cases h with
  | mk p a f =>
    dsimp only [ofGroundHeap, toGroundHeap]
    congr 1; funext x
    cases p x with
    | none => rfl
    | some c => simp [toGroundCell_ofGroundCell]

private theorem bv64_add_sub_toNat (addr a : BitVec 64) :
    addr + BitVec.ofNat 64 (a - addr).toNat = a := by
  rw [BitVec.ofNat_toNat, BitVec.setWidth_eq]
  bv_omega

private theorem bv64_sub_toNat_zero {x a : BitVec 64} (h : (x - a).toNat = 0) : x = a := by
  have h0 : x - a = 0#64 := BitVec.eq_of_toNat_eq h
  bv_omega

theorem gh_disjoint_empty_left (h : GroundHeap) : GroundHeap.empty.Disjoint h :=
  ⟨fun _ => Or.inl rfl, fun _ => Or.inl rfl, fun _ _ => Or.inl rfl,
   fun _ _ _ _ hc => by rcases hc with ⟨ha, _⟩ | ⟨_, hf⟩ <;> simp [GroundHeap.empty] at *⟩

theorem gh_union_empty_left (h : GroundHeap) : GroundHeap.empty.union h = h := by
  cases h; rfl

theorem gh_union_assoc (a b c : GroundHeap) :
    (a.union b).union c = a.union (b.union c) := by
  refine GroundHeap.ext (funext fun x => ?_) (funext fun γ => ?_) (funext fun γ => funext fun k => ?_)
  · dsimp only [GroundHeap.union]; cases a.phys x <;> rfl
  · dsimp only [GroundHeap.union]; cases a.auth γ <;> rfl
  · dsimp only [GroundHeap.union]; cases a.frag γ k <;> rfl

theorem gh_union_comm_of_disjoint {a b : GroundHeap} (hd : a.Disjoint b) :
    a.union b = b.union a := by
  refine GroundHeap.ext (funext fun x => ?_) (funext fun γ => ?_) (funext fun γ => funext fun k => ?_)
  · dsimp only [GroundHeap.union]
    rcases hd.1 x with h1 | h2 | ⟨v, h1, h2⟩
    · rw [h1]; cases b.phys x <;> rfl
    · rw [h2]; cases a.phys x <;> rfl
    · rw [h1, h2]
  · dsimp only [GroundHeap.union]
    rcases hd.2.1 γ with h1 | h2
    · rw [h1]; cases b.auth γ <;> rfl
    · rw [h2]; cases a.auth γ <;> rfl
  · dsimp only [GroundHeap.union]
    rcases hd.2.2.1 γ k with h1 | h2
    · rw [h1]; cases b.frag γ k <;> rfl
    · rw [h2]; cases a.frag γ k <;> rfl

theorem gh_sub_union_left (h1 h2 : GroundHeap) : h1.Sub (h1.union h2) := by
  refine ⟨fun a c hc => Or.inl (by dsimp only [GroundHeap.union]; rw [hc]),
    fun γ m hm => by dsimp only [GroundHeap.union]; rw [hm],
    fun γ k v hv => by dsimp only [GroundHeap.union]; rw [hv]⟩

theorem gh_sub_union_right {h1 h2 : GroundHeap} (hd : h1.Disjoint h2) :
    h2.Sub (h1.union h2) := by
  refine ⟨fun a c hc => ?_, fun γ m hm => ?_, fun γ k v hv => ?_⟩
  · dsimp only [GroundHeap.union]
    rcases hd.1 a with h1n | h2n | ⟨b, h1r, h2r⟩
    · rw [h1n]; exact Or.inl hc
    · rw [h2n] at hc; cases hc
    · rw [h2r] at hc; injection hc with heq; subst heq; rw [h1r]; exact Or.inl rfl
  · dsimp only [GroundHeap.union]
    rcases hd.2.1 γ with h1n | h2n
    · rw [h1n]; exact hm
    · rw [h2n] at hm; cases hm
  · dsimp only [GroundHeap.union]
    rcases hd.2.2.1 γ k with h1n | h2n
    · rw [h1n]; exact hv
    · rw [h2n] at hv; cases hv

theorem gh_disjoint_union_left {a b c : GroundHeap}
    (hac : a.Disjoint c) (hbc : b.Disjoint c) : (a.union b).Disjoint c := by
  refine ⟨fun x => ?_, fun γ => ?_, fun γ k => ?_, fun γ m k v h => ?_⟩
  · dsimp only [GroundHeap.union]
    cases ha : a.phys x with
    | none => exact hbc.1 x
    | some ca =>
      rcases hac.1 x with h1 | h2 | ⟨b0, h1, h2⟩
      · rw [h1] at ha; cases ha
      · exact Or.inr (Or.inl h2)
      · rw [ha] at h1; injection h1 with hca; subst hca; exact Or.inr (Or.inr ⟨b0, rfl, h2⟩)
  · dsimp only [GroundHeap.union]
    cases ha : a.auth γ with
    | none => exact hbc.2.1 γ
    | some _ =>
      rcases hac.2.1 γ with h1 | h2
      · rw [h1] at ha; cases ha
      · exact Or.inr h2
  · dsimp only [GroundHeap.union]
    cases ha : a.frag γ k with
    | none => exact hbc.2.2.1 γ k
    | some _ =>
      rcases hac.2.2.1 γ k with h1 | h2
      · rw [h1] at ha; cases ha
      · exact Or.inr h2
  · dsimp only [GroundHeap.union] at h
    rcases h with ⟨ha, hc⟩ | ⟨hc, hf⟩
    · cases haa : a.auth γ with
      | none => rw [haa] at ha; exact hbc.2.2.2 γ m k v (Or.inl ⟨ha, hc⟩)
      | some m0 => rw [haa] at ha; injection ha with hm; subst hm; exact hac.2.2.2 γ m0 k v (Or.inl ⟨haa, hc⟩)
    · cases hfa : a.frag γ k with
      | none => rw [hfa] at hf; exact hbc.2.2.2 γ m k v (Or.inr ⟨hc, hf⟩)
      | some v0 => rw [hfa] at hf; injection hf with hv; subst hv; exact hac.2.2.2 γ m k v0 (Or.inr ⟨hc, hfa⟩)

@[simp] theorem toGroundHeap_empty : toGroundHeap Specs.Dsl.Heap.empty = GroundHeap.empty := rfl

@[simp] theorem ofGroundHeap_empty : ofGroundHeap GroundHeap.empty = Specs.Dsl.Heap.empty := rfl

theorem toGroundHeap_union (h1 h2 : Specs.Dsl.Heap) :
    toGroundHeap (h1.union h2) = (toGroundHeap h1).union (toGroundHeap h2) := by
  refine GroundHeap.ext (funext fun a => ?_) rfl rfl
  dsimp only [toGroundHeap, Specs.Dsl.Heap.union, GroundHeap.union]
  cases h1.phys a <;> rfl

theorem ofGroundHeap_union (h1 h2 : GroundHeap) :
    ofGroundHeap (h1.union h2) = (ofGroundHeap h1).union (ofGroundHeap h2) := by
  have := toGroundHeap_union (ofGroundHeap h1) (ofGroundHeap h2)
  rw [toGroundHeap_ofGroundHeap, toGroundHeap_ofGroundHeap] at this
  rw [← this, ofGroundHeap_toGroundHeap]

theorem toGroundHeap_disjoint_iff (h1 h2 : Specs.Dsl.Heap) :
    (toGroundHeap h1).Disjoint (toGroundHeap h2) ↔ h1.Disjoint h2 := by
  constructor
  · rintro ⟨hp, ha, hf, hcons⟩
    refine ⟨fun a => ?_, ha, hf, hcons⟩
    rcases hp a with h1n | h2n | ⟨b, h1r, h2r⟩
    · cases h : h1.phys a with
      | none => exact Or.inl rfl
      | some c => simp [toGroundHeap, h] at h1n
    · cases h : h2.phys a with
      | none => exact Or.inr (Or.inl rfl)
      | some c => simp [toGroundHeap, h] at h2n
    · cases h1c : h1.phys a with
      | none => simp [toGroundHeap, h1c] at h1r
      | some c1 =>
        cases h2c : h2.phys a with
        | none => simp [toGroundHeap, h2c] at h2r
        | some c2 =>
          simp [toGroundHeap, h1c] at h1r
          simp [toGroundHeap, h2c] at h2r
          cases c1 <;> cases h1r
          cases c2 <;> cases h2r
          exact Or.inr (Or.inr ⟨b, rfl, rfl⟩)
  · rintro ⟨hp, ha, hf, hcons⟩
    refine ⟨fun a => ?_, ha, hf, hcons⟩
    rcases hp a with h1n | h2n | ⟨b, h1r, h2r⟩
    · exact Or.inl (by simp [toGroundHeap, h1n])
    · exact Or.inr (Or.inl (by simp [toGroundHeap, h2n]))
    · exact Or.inr (Or.inr ⟨b, by simp [toGroundHeap, h1r, toGroundCell],
        by simp [toGroundHeap, h2r, toGroundCell]⟩)

theorem ofGroundHeap_disjoint_iff (h1 h2 : GroundHeap) :
    (ofGroundHeap h1).Disjoint (ofGroundHeap h2) ↔ h1.Disjoint h2 := by
  rw [← toGroundHeap_disjoint_iff, toGroundHeap_ofGroundHeap, toGroundHeap_ofGroundHeap]

private theorem mem_metaReadable_iff_not_isLazyFree (m : Memory) (a : BitVec 64) :
    m.metaReadable a = true ↔ m.isLazyFree a = false := by
  dsimp only [Mem.metaReadable, Mem.isLazyFree]
  cases m.cells a with
  | none => simp
  | some cell =>
    rcases cell with ⟨pv, b⟩
    cases pv with
    | none => simp
    | some pv =>
      rcases pv with ⟨p, v⟩
      cases v with
      | mk lf an =>
        change (!lf = true) ↔ lf = false
        cases lf <;> simp

theorem toGroundHeap_matches_iff (h : Specs.Dsl.Heap) (m : Memory) :
    (toGroundHeap h).Matches m ↔ h.Matches m := by
  constructor
  · rintro ⟨hp, hgv⟩
    refine ⟨fun a c hc => ?_, hgv⟩
    have h1 := hp a (toGroundCell c) (by simp [toGroundHeap, hc])
    cases c with
    | rw b => exact ⟨h1.1, h1.2.1, (mem_metaReadable_iff_not_isLazyFree m a).mpr h1.2.2⟩
    | ro b => exact ⟨h1.1, h1.2.1, (mem_metaReadable_iff_not_isLazyFree m a).mpr h1.2.2⟩
    | protNone => exact ⟨h1.1, (mem_metaReadable_iff_not_isLazyFree m a).mpr h1.2⟩
    | lazy => exact h1
  · rintro ⟨hp, hgv⟩
    refine ⟨fun a c hc => ?_, hgv⟩
    cases h0 : h.phys a with
    | none => simp [toGroundHeap, h0] at hc
    | some c0 =>
      simp [toGroundHeap, h0] at hc
      subst hc
      have h1 := hp a c0 h0
      cases c0 with
      | rw b => exact ⟨h1.1, h1.2.1, (mem_metaReadable_iff_not_isLazyFree m a).mp h1.2.2⟩
      | ro b => exact ⟨h1.1, h1.2.1, (mem_metaReadable_iff_not_isLazyFree m a).mp h1.2.2⟩
      | protNone => exact ⟨h1.1, (mem_metaReadable_iff_not_isLazyFree m a).mp h1.2⟩
      | lazy => exact h1

theorem ofGroundHeap_matches_iff (h : GroundHeap) (m : Memory) :
    (ofGroundHeap h).Matches m ↔ h.Matches m := by
  rw [← toGroundHeap_matches_iff, toGroundHeap_ofGroundHeap]

/-! ## 2. Exact (`GroundHoldsExactBupd` / `toDslExact`) and State-Indexed (`toDslAt`) Embeddings -/

/-- State-independent ground-heap satisfaction modulo a frame-preserving basic update (`|==>`),
    covering both initialized points-to/ghost assertions (`ptsTo`, `ghostNatMapFrag`) and
    uninitialized assertions (`ptsToUninit`, `StackBelow`). -/
@[expose] def GroundHoldsExactBupd (h : GroundHeap) (P : Carbon.SepProp) : Prop :=
  ∃ P' : Carbon.SepProp, (P' ⊢ |==> P) ∧ GroundHoldsExact h P'

namespace GroundHoldsExactBupd

theorem of_exact {h : GroundHeap} {P : Carbon.SepProp} (hp : GroundHoldsExact h P) :
    GroundHoldsExactBupd h P :=
  ⟨P, bupd_intro P, hp⟩

theorem bupd_mono {h : GroundHeap} {P Q : Carbon.SepProp}
    (hent : P ⊢ |==> Q) (hp : GroundHoldsExactBupd h P) : GroundHoldsExactBupd h Q := by
  obtain ⟨P', hP', hh⟩ := hp
  exact ⟨P', Entails.trans hP' (Entails.trans (Carbon.bupd_mono hent) (Entails.of_eq (bupd_trans Q))), hh⟩

theorem entails {h : GroundHeap} {P Q : Carbon.SepProp}
    (hent : P ⊢ Q) (hp : GroundHoldsExactBupd h P) : GroundHoldsExactBupd h Q :=
  hp.bupd_mono (Entails.trans hent (bupd_intro Q))

theorem emp : GroundHoldsExactBupd GroundHeap.empty Carbon.emp :=
  of_exact GroundHoldsExact.emp

theorem pure {φ : Prop} (hφ : φ) : GroundHoldsExactBupd GroundHeap.empty ⌜φ⌝ :=
  of_exact (GroundHoldsExact.pure hφ)

theorem sep {h1 h2 : GroundHeap} {P1 P2 : Carbon.SepProp}
    (hd : h1.Disjoint h2)
    (hp1 : GroundHoldsExactBupd h1 P1) (hp2 : GroundHoldsExactBupd h2 P2) :
    GroundHoldsExactBupd (h1.union h2) (P1 ∗ P2) := by
  obtain ⟨P1', h1', hh1⟩ := hp1
  obtain ⟨P2', h2', hh2⟩ := hp2
  refine ⟨P1' ∗ P2', ?_, GroundHoldsExact.sep hd hh1 hh2⟩
  exact Entails.trans (sepConj_mono h1' h2') (bupd_sepConj _ _)

theorem exists_intro {α : Sort _} {h : GroundHeap} {Φ : α → Carbon.SepProp}
    (x : α) (hp : GroundHoldsExactBupd h (Φ x)) :
    GroundHoldsExactBupd h (∃ₛ y, Φ y) :=
  hp.entails (sepExists_intro Φ x)

theorem or_intro_left {h : GroundHeap} {P Q : Carbon.SepProp}
    (hp : GroundHoldsExactBupd h P) : GroundHoldsExactBupd h (P ∨ₛ Q) :=
  hp.entails (sepOr_intro_left P Q)

theorem or_intro_right {h : GroundHeap} {P Q : Carbon.SepProp}
    (hq : GroundHoldsExactBupd h Q) : GroundHoldsExactBupd h (P ∨ₛ Q) :=
  hq.entails (sepOr_intro_right P Q)

theorem ptsTo_full (addr : BitVec 64) (bs : List (BitVec 8)) (hlen : bs.length ≤ 2 ^ 64) :
    GroundHoldsExactBupd
      { phys := fun a => if h : (a - addr).toNat < bs.length then some (.rw (bs[(a - addr).toNat]'h)) else none }
      (ptsTo addr .full bs) :=
  of_exact (GroundHoldsExact.ptsTo_full addr bs hlen)

theorem ptsTo_discarded (addr : BitVec 64) (bs : List (BitVec 8)) (hlen : bs.length ≤ 2 ^ 64) :
    GroundHoldsExactBupd
      { phys := fun a => if h : (a - addr).toNat < bs.length then some (.ro (bs[(a - addr).toNat]'h)) else none }
      (ptsTo addr .discarded bs) :=
  of_exact (GroundHoldsExact.ptsTo_discarded addr bs hlen)

theorem ptsToUninit {V : Type} (addr : BitVec 64) (len : Nat) (m : Mem V) (hlen : len ≤ 2 ^ 64) :
    GroundHoldsExactBupd
      { phys := fun a => if (a - addr).toNat < len then some (.rw (m.read8 a)) else none }
      (Carbon.ptsToUninit addr len) := by
  let bs : List (BitVec 8) := List.ofFn (fun i : Fin len => m.read8 (addr + BitVec.ofNat 64 i.val))
  have hbs_len : bs.length = len := List.length_ofFn
  have hh_eq :
      ({ phys := fun a => if (a - addr).toNat < len then some (.rw (m.read8 a)) else none } : GroundHeap) =
      { phys := fun a => if h : (a - addr).toNat < bs.length then some (.rw (bs[(a - addr).toNat]'h)) else none } := by
    refine GroundHeap.ext (funext fun a => ?_) rfl rfl
    by_cases ha : (a - addr).toNat < len
    · have ha' : (a - addr).toNat < bs.length := hbs_len.symm ▸ ha
      simp only [ha, ha', ↓reduceIte, ↓reduceDIte]
      have hidx : bs[(a - addr).toNat]'ha' = m.read8 (addr + BitVec.ofNat 64 (a - addr).toNat) := by
        simp [bs]
      rw [hidx, bv64_add_sub_toNat]
    · have ha' : ¬ (a - addr).toNat < bs.length := by omega
      simp only [ha, ha', ↓reduceIte, ↓reduceDIte]
  rw [hh_eq]
  refine ⟨ptsTo addr .full bs, ?_, GroundHoldsExact.ptsTo_full addr bs (by omega)⟩
  simpa [hbs_len] using ptsTo_uninit_of_full addr bs

theorem protNoneRange (addr : BitVec 64) (len : Nat) (hlen : len ≤ 2 ^ 64) :
    GroundHoldsExactBupd
      { phys := fun a => if (a - addr).toNat < len then some .protNone else none }
      (Carbon.protNoneRange addr len) :=
  of_exact (GroundHoldsExact.protNoneRange addr len hlen)

theorem ptsToLazyFree (addr : BitVec 64) (len : Nat) (hlen : len ≤ 2 ^ 64) :
    GroundHoldsExactBupd
      { phys := fun a => if (a - addr).toNat < len then some .lazy else none }
      (Carbon.ptsToLazyFree addr len) :=
  of_exact (GroundHoldsExact.ptsToLazyFree addr len hlen)

theorem ghostNatMapFrag_full (γ : GName) (k : Nat) (bs : List (BitVec 8)) :
    GroundHoldsExactBupd
      { frag := fun γ' k' => if γ' = γ ∧ k' = k then some bs else none }
      (Carbon.ghostNatMapFrag γ k .full bs) :=
  of_exact (GroundHoldsExact.ghostNatMapFrag_full γ k bs)

theorem ghostNatMapAuth (γ : GName) (m : Nat → Option (List (BitVec 8))) :
    GroundHoldsExactBupd
      { auth := fun γ' => if γ' = γ then some m else none }
      (Carbon.ghostNatMapAuth γ m) :=
  of_exact (GroundHoldsExact.ghostNatMapAuth γ m)

theorem to_holdsAt_bupd {s : State} {h : GroundHeap} {P : Carbon.SepProp}
    (hva : UserVaMappedMem s.mem) (hsig : SigStateInvState s) (hm : h.Matches s.mem)
    (hp : GroundHoldsExactBupd h P) :
    ∃ P' : Carbon.SepProp, (P' ⊢ |==> P) ∧ GroundHoldsAt s h P' := by
  obtain ⟨P', hupd, hh⟩ := hp
  exact ⟨P', hupd, GroundHoldsExact.to_holdsAt hva hsig hm hh⟩

theorem sep_holdsAt_bupd {s : State} {h1 h2 : GroundHeap} {P1 P2 : Carbon.SepProp}
    (hd : h1.Disjoint h2) (hm1 : h1.Matches s.mem)
    (hp1 : GroundHoldsExactBupd h1 P1) (hp2 : GroundHoldsAt s h2 P2) :
    ∃ P1' : Carbon.SepProp,
      ((P1' ∗ P2) ⊢ |==> (P1 ∗ P2)) ∧ GroundHoldsAt s (h1.union h2) (P1' ∗ P2) := by
  obtain ⟨P1', h1', hh1⟩ := hp1
  refine ⟨P1', Entails.trans (sepConj_mono h1' (Entails.refl _)) (bupd_frame_r _ _),
    GroundHoldsExact.sep_holdsAt hd hm1 hh1 hp2⟩

end GroundHoldsExactBupd

/-- State-independent ground `Specs.Dsl.SepProp` embedding of an `AtomSep` `SepProp` via
    `GroundHoldsExactBupd` (compatible with `Specs.Dsl.CType.SemType`). -/
@[expose] def toDslExact (P : Carbon.SepProp) : Specs.Dsl.SepProp :=
  ⟨fun h => GroundHoldsExactBupd (toGroundHeap h) P⟩

/-- State-indexed ground `Specs.Dsl.SepProp` embedding of an `AtomSep` `SepProp` via `GroundHoldsAt`
    (for allocator pools and runtime environments passed in `c_env` / `rust_env`). -/
@[expose] def toDslAt (s : State) (P : Carbon.SepProp) : Specs.Dsl.SepProp :=
  ⟨fun h => GroundHoldsAt s (toGroundHeap h) P⟩

theorem toDslExact_entails {P Q : Carbon.SepProp} (h : P ⊢ Q) :
    Specs.Dsl.Entails (toDslExact P) (toDslExact Q) :=
  fun _ hp => hp.entails h

theorem toDslAt_entails {s : State} {P Q : Carbon.SepProp} (h : P ⊢ Q) :
    Specs.Dsl.Entails (toDslAt s P) (toDslAt s Q) :=
  fun _ hp => hp.entails h

/-! ## 3. Compositional Ground Peeling (`GroundPeel`) -/

/-- Typeclass witnessing that `P : Carbon.SepProp` can be peeled from `GroundHoldsAt s h (P ∗ Q)`
    into a disjoint exact sub-heap `h1` (`GroundHoldsExactBupd h1 P`) and remainder `h2`
    (`GroundHoldsAt s h2 Q`) with `(h1.union h2).Sub h`. -/
class GroundPeel (P : Carbon.SepProp) : Prop where
  peel : ∀ {s : State} {h : GroundHeap} {Q : Carbon.SepProp},
    GroundHoldsAt s h (P ∗ Q) →
    ∃ h1 h2 : GroundHeap,
      h1.Disjoint h2 ∧ (h1.union h2).Sub h ∧
      GroundHoldsExactBupd h1 P ∧ GroundHoldsAt s h2 Q

namespace GroundPeel

theorem of_bientails {P Q : Carbon.SepProp} (hPQ : P ⊢ Q) (hQP : Q ⊢ P) [hq : GroundPeel Q] :
    GroundPeel P where
  peel hp := by
    have hp' := hp.entails (sepConj_mono hPQ (Entails.refl _))
    obtain ⟨h1, h2, hd, hsub, h1q, h2r⟩ := hq.peel hp'
    exact ⟨h1, h2, hd, hsub, h1q.entails hQP, h2r⟩

theorem of_eq {P Q : Carbon.SepProp} (heq : P = Q) [hq : GroundPeel Q] : GroundPeel P :=
  heq ▸ hq

instance emp : GroundPeel Carbon.emp where
  peel {s h Q} hp := by
    refine ⟨GroundHeap.empty, h, gh_disjoint_empty_left h, ?_,
      GroundHoldsExactBupd.emp, hp.entails (by rw [emp_sepConj]; exact Entails.refl _)⟩
    rw [gh_union_empty_left]; exact GroundHeap.sub_refl h

instance pure (φ : Prop) : GroundPeel ⌜φ⌝ where
  peel {s h Q} hp := by
    obtain ⟨hφ, hq⟩ := GroundHoldsAt.pure_sep_elim hp
    refine ⟨GroundHeap.empty, h, gh_disjoint_empty_left h, ?_,
      GroundHoldsExactBupd.pure hφ, hq⟩
    rw [gh_union_empty_left]; exact GroundHeap.sub_refl h

instance sepConj (P1 P2 : Carbon.SepProp) [h1 : GroundPeel P1] [h2 : GroundPeel P2] :
    GroundPeel (P1 ∗ P2) where
  peel {s h Q} hp := by
    have hp' : GroundHoldsAt s h (P1 ∗ (P2 ∗ Q)) :=
      hp.entails (by rw [sepConj_assoc]; exact Entails.refl _)
    obtain ⟨ha, hmid, hd1, hsub1, hpa, hpmid⟩ := h1.peel hp'
    obtain ⟨hb, hc, hd2, hsub2, hpb, hpc⟩ := h2.peel hpmid
    have hd_ab : ha.Disjoint hb :=
      GroundHeap.disjoint_symm
        (GroundHeap.sub_disjoint_left (GroundHeap.sub_trans (gh_sub_union_left hb hc) hsub2)
          (GroundHeap.disjoint_symm hd1))
    have hd_ab_c : (ha.union hb).Disjoint hc := by
      have hd_ac : ha.Disjoint hc :=
        GroundHeap.disjoint_symm
          (GroundHeap.sub_disjoint_left (GroundHeap.sub_trans (gh_sub_union_right hd2) hsub2)
            (GroundHeap.disjoint_symm hd1))
      exact gh_disjoint_union_left hd_ac hd2
    have hsub_all : ((ha.union hb).union hc).Sub h := by
      rw [gh_union_assoc]
      exact GroundHeap.sub_trans (GroundHeap.sub_union (GroundHeap.sub_refl ha) hsub2 hd1) hsub1
    exact ⟨ha.union hb, hc, hd_ab_c, hsub_all,
      GroundHoldsExactBupd.sep hd_ab hpa hpb, hpc⟩

instance sepExists {α : Sort _} (Φ : α → Carbon.SepProp) [hΦ : ∀ x, GroundPeel (Φ x)] :
    GroundPeel (∃ₛ x, Φ x) where
  peel {s h Q} hp := by
    have hp' : GroundHoldsAt s h (∃ₛ x, Φ x ∗ Q) :=
      hp.entails (by rw [sepExists_sepConj_left]; exact Entails.refl _)
    obtain ⟨x, hpx⟩ := GroundHoldsAt.exists_elim hp'
    obtain ⟨h1, h2, hd, hsub, hp1, hp2⟩ := (hΦ x).peel hpx
    exact ⟨h1, h2, hd, hsub, GroundHoldsExactBupd.exists_intro x hp1, hp2⟩

instance sepOr (P1 P2 : Carbon.SepProp) [h1 : GroundPeel P1] [h2 : GroundPeel P2] :
    GroundPeel (P1 ∨ₛ P2) where
  peel {s h Q} hp := by
    have hp' : GroundHoldsAt s h ((P1 ∗ Q) ∨ₛ (P2 ∗ Q)) :=
      hp.entails (by rw [sepOr_sepConj_left]; exact Entails.refl _)
    rcases GroundHoldsAt.or_elim hp' with hleft | hright
    · obtain ⟨ha, hb, hd, hsub, hpa, hpb⟩ := h1.peel hleft
      exact ⟨ha, hb, hd, hsub, GroundHoldsExactBupd.or_intro_left hpa, hpb⟩
    · obtain ⟨ha, hb, hd, hsub, hpa, hpb⟩ := h2.peel hright
      exact ⟨ha, hb, hd, hsub, GroundHoldsExactBupd.or_intro_right hpa, hpb⟩

instance ptsTo_full (addr : BitVec 64) (bs : List (BitVec 8)) :
    GroundPeel (ptsTo addr .full bs) where
  peel hp := by
    obtain ⟨hlen, h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_ptsTo_full hp
    exact ⟨_, h2, hd, hsub, GroundHoldsExactBupd.ptsTo_full addr bs hlen, hp2⟩

instance ptsTo_discarded (addr : BitVec 64) (bs : List (BitVec 8)) :
    GroundPeel (ptsTo addr .discarded bs) where
  peel hp := by
    obtain ⟨hlen, h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_ptsTo_discarded hp
    exact ⟨_, h2, hd, hsub, GroundHoldsExactBupd.ptsTo_discarded addr bs hlen, hp2⟩

instance ptsToUninit (addr : BitVec 64) (len : Nat) :
    GroundPeel (Carbon.ptsToUninit addr len) where
  peel {s h Q} hp := by
    obtain ⟨hlen, h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_ptsToUninit hp
    exact ⟨_, h2, hd, hsub, GroundHoldsExactBupd.ptsToUninit addr len s.mem hlen, hp2⟩

instance protNoneRange (addr : BitVec 64) (len : Nat) :
    GroundPeel (Carbon.protNoneRange addr len) where
  peel hp := by
    obtain ⟨hlen, h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_protNoneRange hp
    exact ⟨_, h2, hd, hsub, GroundHoldsExactBupd.protNoneRange addr len hlen, hp2⟩

instance ptsToLazyFree (addr : BitVec 64) (len : Nat) :
    GroundPeel (Carbon.ptsToLazyFree addr len) where
  peel hp := by
    obtain ⟨hlen, h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_ptsToLazyFree hp
    exact ⟨_, h2, hd, hsub, GroundHoldsExactBupd.ptsToLazyFree addr len hlen, hp2⟩

instance ghostNatMapFrag_full (γ : GName) (k : Nat) (bs : List (BitVec 8)) :
    GroundPeel (Carbon.ghostNatMapFrag γ k .full bs) where
  peel hp := by
    obtain ⟨h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_ghostNatMapFrag_full hp
    exact ⟨_, h2, hd, hsub, GroundHoldsExactBupd.ghostNatMapFrag_full γ k bs, hp2⟩

instance ptsToU16_full (addr : BitVec 64) (v : BitVec 16) :
    GroundPeel (ptsToU16 addr .full v) := by unfold ptsToU16; infer_instance
instance ptsToU32_full (addr : BitVec 64) (v : BitVec 32) :
    GroundPeel (ptsToU32 addr .full v) := by unfold ptsToU32; infer_instance
instance ptsToU64_full (addr : BitVec 64) (v : BitVec 64) :
    GroundPeel (ptsToU64 addr .full v) := by unfold ptsToU64; infer_instance
instance ptsToU128_full (addr : BitVec 64) (v : BitVec 128) :
    GroundPeel (ptsToU128 addr .full v) := by unfold ptsToU128; infer_instance

instance ptsToU16_discarded (addr : BitVec 64) (v : BitVec 16) :
    GroundPeel (ptsToU16 addr .discarded v) := by unfold ptsToU16; infer_instance
instance ptsToU32_discarded (addr : BitVec 64) (v : BitVec 32) :
    GroundPeel (ptsToU32 addr .discarded v) := by unfold ptsToU32; infer_instance
instance ptsToU64_discarded (addr : BitVec 64) (v : BitVec 64) :
    GroundPeel (ptsToU64 addr .discarded v) := by unfold ptsToU64; infer_instance
instance ptsToU128_discarded (addr : BitVec 64) (v : BitVec 128) :
    GroundPeel (ptsToU128 addr .discarded v) := by unfold ptsToU128; infer_instance

instance stackBelow (sp : BitVec 64) (cap : Nat) :
    GroundPeel (StackBelow sp cap) := by unfold StackBelow; infer_instance

/-- Peel any `[GroundPeel P]` directly into `toDslExact P` + remaining `GroundHoldsAt s h2 Q`. -/
theorem peel_toDslExact {s : State} {h : GroundHeap} {P Q : Carbon.SepProp} [hp : GroundPeel P]
    (hPQ : GroundHoldsAt s h (P ∗ Q)) :
    ∃ (h1 : Specs.Dsl.Heap) (h2 : GroundHeap),
      (toGroundHeap h1).Disjoint h2 ∧
      ((toGroundHeap h1).union h2).Sub h ∧
      (toDslExact P).holds h1 ∧
      GroundHoldsAt s h2 Q := by
  obtain ⟨g1, g2, hd, hsub, hg1, hg2⟩ := hp.peel hPQ
  refine ⟨ofGroundHeap g1, g2, ?_, ?_, ?_, hg2⟩
  · simpa using hd
  · simpa using hsub
  · dsimp only [toDslExact]; simpa using hg1

/-- Peel a standalone `[GroundPeel P]` from `GroundHoldsAt s h P` into `toDslExact P`. -/
theorem peel_sole_toDslExact {s : State} {h : GroundHeap} {P : Carbon.SepProp} [hp : GroundPeel P]
    (hP : GroundHoldsAt s h P) :
    ∃ h1 : Specs.Dsl.Heap, (toGroundHeap h1).Sub h ∧ (toDslExact P).holds h1 := by
  have hP' : GroundHoldsAt s h (P ∗ Carbon.emp) :=
    hP.entails (by rw [sepConj_emp]; exact Entails.refl _)
  obtain ⟨h1, h2, _, hsub, hh1, _⟩ := peel_toDslExact hP'
  exact ⟨h1, GroundHeap.sub_trans (gh_sub_union_left (toGroundHeap h1) h2) hsub, hh1⟩

end GroundPeel

/-! ## 4. Ground-DSL ↔ `AtomSep` Assertions (Precondition Intro & Postcondition Peeling) -/

theorem dsl_pointsTo8_to_exact {h : Specs.Dsl.Heap} {a : BitVec 64} {v : BitVec 8}
    (hp : (Specs.Dsl.pointsTo8 a v).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (ptsTo a .full [v]) := by
  subst hp
  have hlen : ([v] : List (BitVec 8)).length ≤ 2 ^ 64 := by simp
  have heq : toGroundHeap (Specs.Dsl.Heap.singleton a v) =
      { phys := fun x =>
          if hx : (x - a).toNat < ([v] : List (BitVec 8)).length then
            some (.rw (([v] : List (BitVec 8))[(x - a).toNat]'hx))
          else none } := by
    refine GroundHeap.ext (funext fun x => ?_) rfl rfl
    dsimp only [toGroundHeap, Specs.Dsl.Heap.singleton]
    by_cases hxa : x = a
    · subst hxa; simp [toGroundCell]
    · have hne : (x == a) = false := beq_false_of_ne hxa
      have hge : ¬ ((x - a).toNat < 1) := fun hlt => hxa (bv64_sub_toNat_zero (by omega))
      rw [hne]
      simp only [Bool.false_eq_true, ↓reduceIte, Option.map_none, List.length_singleton, hge, ↓reduceDIte]
  rw [heq]
  exact GroundHoldsExactBupd.ptsTo_full a [v] hlen

theorem dsl_pointsToBytes_to_exact {h : Specs.Dsl.Heap} {a : BitVec 64} {bs : List (BitVec 8)}
    (hlen : bs.length ≤ 2 ^ 64)
    (hp : (Specs.Dsl.pointsToBytes a bs).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (ptsTo a .full bs) := by
  induction bs generalizing a h with
  | nil =>
    have hh : h = Specs.Dsl.Heap.empty := hp
    subst hh
    simpa only [toGroundHeap_empty, ptsTo_nil] using GroundHoldsExactBupd.emp
  | cons b rest ih =>
    rcases hp with ⟨h1, h2, hd, rfl, hp1, hp2⟩
    have h1' := dsl_pointsTo8_to_exact hp1
    have h2' := ih (a := a + 1#64) (by simp at hlen; omega) hp2
    have hd' := (toGroundHeap_disjoint_iff h1 h2).mpr hd
    rw [toGroundHeap_union]
    have hsep := GroundHoldsExactBupd.sep hd' h1' h2'
    have happ : ptsTo a .full (b :: rest) = (ptsTo a .full [b] ∗ ptsTo (a + 1#64) .full rest) := by
      have h := ptsTo_append (addr := a) (dq := .full) (bs1 := [b]) (bs2 := rest)
        (by simp at hlen ⊢; omega)
      simpa using h
    rw [happ]
    exact hsep

theorem dsl_pointsTo8RO_to_exact {h : Specs.Dsl.Heap} {a : BitVec 64} {v : BitVec 8}
    (hp : (Specs.Dsl.pointsTo8RO a v).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (ptsTo a .discarded [v]) := by
  subst hp
  have hlen : ([v] : List (BitVec 8)).length ≤ 2 ^ 64 := by simp
  have heq : toGroundHeap (Specs.Dsl.Heap.singletonRO a v) =
      { phys := fun x =>
          if hx : (x - a).toNat < ([v] : List (BitVec 8)).length then
            some (.ro (([v] : List (BitVec 8))[(x - a).toNat]'hx))
          else none } := by
    refine GroundHeap.ext (funext fun x => ?_) rfl rfl
    dsimp only [toGroundHeap, Specs.Dsl.Heap.singletonRO]
    by_cases hxa : x = a
    · subst hxa; simp [toGroundCell]
    · have hne : (x == a) = false := beq_false_of_ne hxa
      have hge : ¬ ((x - a).toNat < 1) := fun hlt => hxa (bv64_sub_toNat_zero (by omega))
      rw [hne]
      simp only [Bool.false_eq_true, ↓reduceIte, Option.map_none, List.length_singleton, hge, ↓reduceDIte]
  rw [heq]
  exact GroundHoldsExactBupd.ptsTo_discarded a [v] hlen

theorem dsl_pointsToBytesRO_to_exact {h : Specs.Dsl.Heap} {a : BitVec 64} {bs : List (BitVec 8)}
    (hlen : bs.length ≤ 2 ^ 64)
    (hp : (Specs.Dsl.pointsToBytesRO a bs).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (ptsTo a .discarded bs) := by
  induction bs generalizing a h with
  | nil =>
    have hh : h = Specs.Dsl.Heap.empty := hp
    subst hh
    simpa only [toGroundHeap_empty, ptsTo_nil] using GroundHoldsExactBupd.emp
  | cons b rest ih =>
    rcases hp with ⟨h1, h2, hd, rfl, hp1, hp2⟩
    have h1' := dsl_pointsTo8RO_to_exact hp1
    have h2' := ih (a := a + 1#64) (by simp at hlen; omega) hp2
    have hd' := (toGroundHeap_disjoint_iff h1 h2).mpr hd
    rw [toGroundHeap_union]
    have hsep := GroundHoldsExactBupd.sep hd' h1' h2'
    have happ : ptsTo a .discarded (b :: rest) =
        (ptsTo a .discarded [b] ∗ ptsTo (a + 1#64) .discarded rest) := by
      have h := ptsTo_append (addr := a) (dq := .discarded) (bs1 := [b]) (bs2 := rest)
        (by simp at hlen ⊢; omega)
      simpa using h
    rw [happ]
    exact hsep

theorem dsl_memRegion_to_exact {h : Specs.Dsl.Heap} {base : BitVec 64} {len : Nat}
    (hlen : len ≤ 2 ^ 64)
    (hp : (Specs.Dsl.memRegion base len).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (Carbon.ptsToUninit base len) := by
  rcases hp with ⟨m, rfl⟩
  have heq : toGroundHeap (Specs.Dsl.regionHeap base len m) =
      { phys := fun a => if (a - base).toNat < len then some (.rw (m.read8 a)) else none } := by
    refine GroundHeap.ext (funext fun a => ?_) rfl rfl
    dsimp only [toGroundHeap, Specs.Dsl.regionHeap, Specs.Dsl.InRegion]
    by_cases ha : (a - base).toNat < len <;> simp only [ha, ↓reduceIte, Option.map_some, Option.map_none, toGroundCell]
  rw [heq]
  exact GroundHoldsExactBupd.ptsToUninit base len m hlen

theorem dsl_stackFrame_to_stackBelow {h : Specs.Dsl.Heap} {s0 : State} {len : Nat}
    (hle : len ≤ s0.sp.toNat)
    (hp : (Specs.Dsl.stackFrame s0 len).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (StackBelow s0.sp len) := by
  have hlen : len ≤ 2 ^ 64 := Nat.le_trans hle (Nat.le_of_lt s0.sp.isLt)
  have hu := dsl_memRegion_to_exact hlen hp
  have hsep := GroundHoldsExactBupd.sep (gh_disjoint_empty_left _)
    (GroundHoldsExactBupd.pure hle) hu
  simpa [gh_union_empty_left, StackBelow] using hsep

private theorem dsl_disjoint_empty_right (h : Specs.Dsl.Heap) : h.Disjoint Specs.Dsl.Heap.empty :=
  ⟨fun _ => Or.inr (Or.inl rfl), fun _ => Or.inr rfl, fun _ _ => Or.inr rfl,
   fun _ _ _ _ hc => by
     rcases hc with ⟨_, hf⟩ | ⟨ha, _⟩
     · dsimp only [Specs.Dsl.Heap.empty] at hf; cases hf
     · dsimp only [Specs.Dsl.Heap.empty] at ha; cases ha⟩

private theorem dsl_union_empty_right (h : Specs.Dsl.Heap) : h.union Specs.Dsl.Heap.empty = h := by
  cases h with
  | mk p a f =>
    dsimp only [Specs.Dsl.Heap.union, Specs.Dsl.Heap.empty]
    congr 1
    · funext x; cases p x <;> rfl
    · funext x; cases a x <;> rfl
    · funext x k; cases f x k <;> rfl

theorem dsl_pointsTo64_to_exact {h : Specs.Dsl.Heap} {a v : BitVec 64}
    (hp : (Specs.Dsl.pointsTo64 a v).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (ptsToU64 a .full v) := by
  rcases hp with ⟨h0, r0, hd0, rfl, hp0, h1, r1, hd1, rfl, hp1, h2, r2, hd2, rfl, hp2,
    h3, r3, hd3, rfl, hp3, h4, r4, hd4, rfl, hp4, h5, r5, hd5, rfl, hp5,
    h6, h7, hd6, rfl, hp6, hp7⟩
  have hb : (Specs.Dsl.pointsToBytes a (leBytes64 v)).holds
      (h0.union (h1.union (h2.union (h3.union (h4.union (h5.union (h6.union h7))))))) := by
    refine ⟨h0, _, hd0, rfl, by simpa using hp0,
      h1, _, hd1, rfl, by simpa using hp1,
      h2, _, hd2, rfl, by simpa [BitVec.add_assoc] using hp2,
      h3, _, hd3, rfl, by simpa [BitVec.add_assoc] using hp3,
      h4, _, hd4, rfl, by simpa [BitVec.add_assoc] using hp4,
      h5, _, hd5, rfl, by simpa [BitVec.add_assoc] using hp5,
      h6, h7.union Specs.Dsl.Heap.empty,
        by simpa [dsl_union_empty_right] using hd6, by rw [dsl_union_empty_right],
        by simpa [BitVec.add_assoc] using hp6,
      h7, Specs.Dsl.Heap.empty, dsl_disjoint_empty_right h7, rfl,
        by simpa [BitVec.add_assoc] using hp7, rfl⟩
  exact dsl_pointsToBytes_to_exact (by simp [leBytes64]) hb

theorem dsl_pointsTo32_to_exact {h : Specs.Dsl.Heap} {a : BitVec 64} {v : BitVec 32}
    (hp : (Specs.Dsl.pointsTo32 a v).holds h) :
    GroundHoldsExactBupd (toGroundHeap h) (ptsToU32 a .full v) := by
  rcases hp with ⟨h0, r0, hd0, rfl, hp0, h1, r1, hd1, rfl, hp1, h2, h3, hd2, rfl, hp2, hp3⟩
  have hb : (Specs.Dsl.pointsToBytes a (leBytes32 v)).holds (h0.union (h1.union (h2.union h3))) := by
    refine ⟨h0, _, hd0, rfl, by simpa using hp0,
      h1, _, hd1, rfl, by simpa using hp1,
      h2, h3.union Specs.Dsl.Heap.empty,
        by simpa [dsl_union_empty_right] using hd2, by rw [dsl_union_empty_right],
        by simpa [BitVec.add_assoc] using hp2,
      h3, Specs.Dsl.Heap.empty, dsl_disjoint_empty_right h3, rfl,
        by simpa [BitVec.add_assoc] using hp3, rfl⟩
  exact dsl_pointsToBytes_to_exact (by simp [leBytes32]) hb

private theorem pointsToBytes_holds_of_rw_range (a : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64) :
    (Specs.Dsl.pointsToBytes a bs).holds
      (ofGroundHeap { phys := fun x =>
        if hx : (x - a).toNat < bs.length then some (.rw (bs[(x - a).toNat]'hx)) else none }) := by
  induction bs generalizing a with
  | nil =>
    dsimp only [Specs.Dsl.pointsToBytes, Specs.Dsl.emp, ofGroundHeap]
    have hnone : (fun x : BitVec 64 =>
        Option.map ofGroundCell (if hx : (x - a).toNat < 0 then
          some (.rw (([] : List (BitVec 8))[(x - a).toNat]'hx)) else none)) = fun _ => none := by
      funext x; simp
    exact congrArg (fun p => Specs.Dsl.Heap.mk p _ _) hnone
  | cons b rest ih =>
    have hrest_len : rest.length ≤ 2 ^ 64 := by simp at hlen; omega
    let h1 : Specs.Dsl.Heap := Specs.Dsl.Heap.singleton a b
    let h2g : GroundHeap :=
      { phys := fun x =>
          if hx : (x - (a + 1#64)).toNat < rest.length then
            some (GroundCell.rw (rest[(x - (a + 1#64)).toNat]'hx))
          else none }
    let h2 : Specs.Dsl.Heap := ofGroundHeap h2g
    have hd : h1.Disjoint h2 := by
      refine ⟨fun x => ?_, fun _ => Or.inl rfl, fun _ _ => Or.inl rfl,
        fun _ _ _ _ hc => by
          rcases hc with ⟨ha, _⟩ | ⟨ha, _⟩
          · dsimp only [h1, Specs.Dsl.Heap.singleton] at ha; cases ha
          · dsimp only [h2, h2g, ofGroundHeap] at ha; cases ha⟩
      by_cases hxa : x = a
      · subst hxa
        right; left
        dsimp only [h2, h2g, ofGroundHeap]
        have hsub : (x - (x + 1#64)).toNat = 2 ^ 64 - 1 := by
          have : x - (x + 1#64) = BitVec.ofNat 64 (2 ^ 64 - 1) := by bv_omega
          rw [this]; decide
        have hge : ¬ ((x - (x + 1#64)).toNat < rest.length) := by
          simp at hlen; omega
        simp only [hge, ↓reduceDIte, Option.map_none]
      · left
        have hne : (x == a) = false := beq_false_of_ne hxa
        dsimp only [h1, Specs.Dsl.Heap.singleton]
        rw [hne]; rfl
    let htotg : GroundHeap :=
      { phys := fun x =>
          if hx : (x - a).toNat < (b :: rest).length then
            some (GroundCell.rw ((b :: rest)[(x - a).toNat]'hx))
          else none }
    have hunion : ofGroundHeap htotg = h1.union h2 := by
      dsimp only [htotg, h1, h2, h2g, ofGroundHeap, Specs.Dsl.Heap.union, Specs.Dsl.Heap.singleton]
      congr 1; funext x
      by_cases hxa : x = a
      · subst hxa; simp [ofGroundCell]
      · have hne : (x == a) = false := beq_false_of_ne hxa
        have hpos : 0 < (x - a).toNat :=
          Classical.byContradiction fun h0 => hxa (bv64_sub_toNat_zero (by omega))
        have hsub1 : (x - (a + 1#64)).toNat = (x - a).toNat - 1 := by
          have h1e : x - (a + 1#64) = (x - a) - 1#64 := by bv_omega
          rw [h1e, BitVec.toNat_sub_of_le (by change 1 ≤ (x - a).toNat; omega)]
          rfl
        simp only [hne]
        by_cases hlt : (x - a).toNat < rest.length + 1
        · have hlt2 : (x - (a + 1#64)).toNat < rest.length := by omega
          simp only [List.length_cons, hlt, hlt2, ↓reduceDIte, Option.map_some, ofGroundCell,
            Bool.false_eq_true, ↓reduceIte]
          have helem : (b :: rest)[(x - a).toNat]'hlt = rest[(x - (a + 1#64)).toNat]'hlt2 := by
            have hidx : ∀ {i j : Nat} (hi : i < (b :: rest).length) (hj : j < rest.length),
                i = j + 1 → (b :: rest)[i]'hi = rest[j]'hj := by
              intro i j hi hj hij; subst hij; rfl
            exact hidx hlt hlt2 (by omega)
          rw [helem]
        · have hlt2 : ¬ ((x - (a + 1#64)).toNat < rest.length) := by omega
          simp only [List.length_cons, hlt, hlt2, ↓reduceDIte, Option.map_none,
            Bool.false_eq_true, ↓reduceIte]
    exact ⟨h1, h2, hd, hunion, rfl, ih (a := a + 1#64) hrest_len⟩

/-- Peel `ptsTo addr .full bs` from `GroundHoldsAt s h (ptsTo addr .full bs ∗ Q)` directly into
    `Specs.Dsl.pointsToBytes addr bs`. -/
theorem peel_ptsTo_full_to_pointsToBytes {s : State} {h : GroundHeap}
    {addr : BitVec 64} {bs : List (BitVec 8)} {Q : Carbon.SepProp}
    (hp : GroundHoldsAt s h (ptsTo addr .full bs ∗ Q)) :
    ∃ (h1 : Specs.Dsl.Heap) (h2 : GroundHeap),
      (toGroundHeap h1).Disjoint h2 ∧
      ((toGroundHeap h1).union h2).Sub h ∧
      (Specs.Dsl.pointsToBytes addr bs).holds h1 ∧
      GroundHoldsAt s h2 Q := by
  obtain ⟨hlen, h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_ptsTo_full hp
  refine ⟨ofGroundHeap _, h2, by simpa using hd, by simpa using hsub,
    pointsToBytes_holds_of_rw_range addr bs hlen, hp2⟩

/-- Peel `ptsToUninit addr len` from `GroundHoldsAt s h (ptsToUninit addr len ∗ Q)` directly into
    `Specs.Dsl.memRegion addr len`. -/
theorem peel_ptsToUninit_to_memRegion {s : State} {h : GroundHeap}
    {addr : BitVec 64} {len : Nat} {Q : Carbon.SepProp}
    (hp : GroundHoldsAt s h (Carbon.ptsToUninit addr len ∗ Q)) :
    ∃ (h1 : Specs.Dsl.Heap) (h2 : GroundHeap),
      (toGroundHeap h1).Disjoint h2 ∧
      ((toGroundHeap h1).union h2).Sub h ∧
      (Specs.Dsl.memRegion addr len).holds h1 ∧
      GroundHoldsAt s h2 Q := by
  obtain ⟨_, h2, hd, hsub, hp2⟩ := GroundHoldsAt.peel_ptsToUninit hp
  let mU : Mem Unit := Mem.ofFn s.mem.read8
  have heq : toGroundHeap (Specs.Dsl.regionHeap addr len mU) =
      { phys := fun a => if (a - addr).toNat < len then some (.rw (s.mem.read8 a)) else none } := by
    refine GroundHeap.ext (funext fun a => ?_) rfl rfl
    dsimp only [toGroundHeap, Specs.Dsl.regionHeap, Specs.Dsl.InRegion, mU, Mem.ofFn, Mem.read8]
    by_cases ha : (a - addr).toNat < len <;> simp only [ha, ↓reduceIte, Option.map_some, Option.map_none, toGroundCell]
  exact ⟨Specs.Dsl.regionHeap addr len mU, h2, heq ▸ hd, heq ▸ hsub, ⟨mU, rfl⟩, hp2⟩

/-- Peel `StackBelow sp cap` from `GroundHoldsAt s h (StackBelow sp cap ∗ Q)` directly into
    `Specs.Dsl.memRegion (sp - BitVec.ofNat 64 cap) cap` (i.e. `Specs.Dsl.stackFrame sf cap` when
    `sf.sp = sp`). -/
theorem peel_stackBelow_to_memRegion {s : State} {h : GroundHeap}
    {sp : BitVec 64} {cap : Nat} {Q : Carbon.SepProp}
    (hp : GroundHoldsAt s h (StackBelow sp cap ∗ Q)) :
    ∃ (h1 : Specs.Dsl.Heap) (h2 : GroundHeap),
      (toGroundHeap h1).Disjoint h2 ∧
      ((toGroundHeap h1).union h2).Sub h ∧
      (Specs.Dsl.memRegion (sp - BitVec.ofNat 64 cap) cap).holds h1 ∧
      GroundHoldsAt s h2 Q := by
  have hp' : GroundHoldsAt s h (⌜cap ≤ sp.toNat⌝ ∗ (Carbon.ptsToUninit (sp - BitVec.ofNat 64 cap) cap ∗ Q)) :=
    hp.entails (by unfold StackBelow; rw [sepConj_assoc]; exact Entails.refl _)
  exact peel_ptsToUninit_to_memRegion (GroundHoldsAt.pure_sep_elim hp').2

/-- Peel `ptsToU64 addr .full v` from `GroundHoldsAt s h (ptsToU64 addr .full v ∗ Q)` directly into
    `Specs.Dsl.pointsTo64 addr v`. -/
theorem peel_ptsToU64_full_to_pointsTo64 {s : State} {h : GroundHeap}
    {addr v : BitVec 64} {Q : Carbon.SepProp}
    (hp : GroundHoldsAt s h (ptsToU64 addr .full v ∗ Q)) :
    ∃ (h1 : Specs.Dsl.Heap) (h2 : GroundHeap),
      (toGroundHeap h1).Disjoint h2 ∧
      ((toGroundHeap h1).union h2).Sub h ∧
      (Specs.Dsl.pointsTo64 addr v).holds h1 ∧
      GroundHoldsAt s h2 Q := by
  obtain ⟨h1, h2, hd, hsub, hbs, hp2⟩ := peel_ptsTo_full_to_pointsToBytes hp
  rcases hbs with ⟨b0, r0, hd0, rfl, hb0, b1, r1, hd1, rfl, hb1, b2, r2, hd2, rfl, hb2,
    b3, r3, hd3, rfl, hb3, b4, r4, hd4, rfl, hb4, b5, r5, hd5, rfl, hb5,
    b6, r6, hd6, rfl, hb6, b7, r7, hd7, rfl, hb7, hr7⟩
  have hr7e : r7 = Specs.Dsl.Heap.empty := hr7
  subst hr7e
  have he := dsl_union_empty_right b7
  rw [he] at hd6 hd5 hd4 hd3 hd2 hd1 hd0 hd hsub
  refine ⟨_, h2, hd, hsub, ?_, hp2⟩
  refine ⟨b0, _, hd0, rfl, by simpa using hb0,
    b1, _, hd1, rfl, by simpa using hb1,
    b2, _, hd2, rfl, by simpa [BitVec.add_assoc] using hb2,
    b3, _, hd3, rfl, by simpa [BitVec.add_assoc] using hb3,
    b4, _, hd4, rfl, by simpa [BitVec.add_assoc] using hb4,
    b5, _, hd5, rfl, by simpa [BitVec.add_assoc] using hb5,
    b6, b7, hd6, rfl, by simpa [BitVec.add_assoc] using hb6,
    by simpa [BitVec.add_assoc] using hb7⟩

/-! ## 5. Core Adequacy Bridge (`Carbon.AbiCallOk.to_subroutine_ok` & `ElfLib`) -/

/-- Translate `AtomSep`'s `CalleeSavedPreserved (MachineRegs.ofState s0) (MachineRegs.ofState sf)`
    into `Specs.Dsl.CallingConventionPreserved s0 sf`. -/
theorem calleeSaved_to_dsl {s0 sf : State}
    (h : Carbon.CalleeSavedPreserved (MachineRegs.ofState s0) (MachineRegs.ofState sf)) :
    Specs.Dsl.CallingConventionPreserved s0 sf := by
  refine ⟨h.sp_eq, h.x19_eq, h.x20_eq, h.x21_eq, h.x22_eq, h.x23_eq, h.x24_eq, h.x25_eq,
    h.x26_eq, h.x27_eq, h.x28_eq, h.x29_eq, ?_⟩
  dsimp only [Specs.Dsl.calleeSavedVRegs]
  refine Prod.ext h.d8_eq (Prod.ext h.d9_eq (Prod.ext h.d10_eq (Prod.ext h.d11_eq
    (Prod.ext h.d12_eq (Prod.ext h.d13_eq (Prod.ext h.d14_eq h.d15_eq))))))

/-- Universal bridge discharging `Specs.Dsl.subroutine_ok codeLoaded entry dslSpec` from
    existing `Carbon.AbiCallOk (fun _ => False) entry ctx abiSpec` proofs with zero machine
    re-proving, preserving an arbitrary ground caller frame `R : Specs.Dsl.SepProp` (both physical
    memory and `.authNatMap` ghost state). -/
theorem abiCallOk_to_subroutine_ok {α : Type}
    {codeLoaded : Memory → Prop} {entry : BitVec 64} {dslSpec : Specs.Dsl.Spec α}
    {frozenDom : BitVec 64 → Bool} {ctx : Carbon.SepProp}
    (hfrozen : ∀ m, codeLoaded m → ∀ a, frozenDom a = true →
      (m.perm a = some Perm.rx ∨ m.perm a = some Perm.ro) ∧ m.isLazyFree a = false)
    (hctx : ∀ m, codeLoaded m → memPool m frozenDom ⊢ |==> ctx)
    (hbridge : ∀ (x : α) (s0 : State) (h_pre : Specs.Dsl.Heap),
      Specs.Dsl.AapcsEntry s0 entry →
      Specs.Dsl.WellFormedEntry s0 →
      codeLoaded s0.mem →
      (dslSpec.pre x s0).holds h_pre →
      h_pre.Matches s0.mem →
      ∃ (cap : Nat) (abiSpec : AbiSpec) (P_pre' : Carbon.SepProp),
        abiSpec.stackNeed ≤ cap ∧
        AbiCallOk (fun _ => False) entry ctx abiSpec ∧
        GroundHoldsAt s0 (toGroundHeap h_pre) P_pre' ∧
        (P_pre' ⊢ |==> (StackBelow s0.sp cap ∗ abiSpec.pre (MachineRegs.ofState s0))) ∧
        (∀ rb', SepNoStop (abiSpec.post (MachineRegs.ofState s0) rb')) ∧
        (∀ (sf : State) (h_post : GroundHeap),
          sf.pc = s0.readReg64 Reg.lr →
          sf.status = .Running →
          Carbon.CalleeSavedPreserved (MachineRegs.ofState s0) (MachineRegs.ofState sf) →
          GroundHoldsAt sf h_post
            (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) (MachineRegs.ofState sf)) →
          ∃ h_dsl : Specs.Dsl.Heap,
            (toGroundHeap h_dsl).Sub h_post ∧ (dslSpec.post x s0 sf).holds h_dsl)) :
    Specs.Dsl.subroutine_ok codeLoaded entry dslSpec := by
  intro x R s0 haapcs hwf hcode ⟨h_tot, ⟨h_pre, h_fr, hd, h_tot_eq, hpre_dsl, hfr_dsl⟩, htot_match⟩
  subst h_tot_eq
  have hd_g : (toGroundHeap h_pre).Disjoint (toGroundHeap h_fr) :=
    (toGroundHeap_disjoint_iff h_pre h_fr).mpr hd
  have hm_tot_g : ((toGroundHeap h_pre).union (toGroundHeap h_fr)).Matches s0.mem := by
    rw [← toGroundHeap_union]; exact (toGroundHeap_matches_iff _ _).mpr htot_match
  have hm_pre : h_pre.Matches s0.mem :=
    (toGroundHeap_matches_iff h_pre s0.mem).mp (GroundHeap.matches_union_left hd_g hm_tot_g)
  obtain ⟨cap, abiSpec, P_pre', hcap, habi, hpre_at, hbupd_pre, hns_post, hpost_extract⟩ :=
    hbridge x s0 h_pre haapcs hwf hcode hpre_dsl hm_pre
  have hsp16 : (MachineRegs.ofState s0).sp.toNat % 16 = 0 := by
    have hsp := haapcs.2.2
    simp only [CpuState.spAligned, beq_iff_eq] at hsp
    have h4 : (s0.sp &&& 15#64).toNat = s0.sp.toNat % 16 := by
      have : (15#64 : BitVec 64) = BitVec.ofNat 64 (2 ^ 4 - 1) := rfl
      rw [BitVec.toNat_and]
      change s0.sp.toNat &&& 15 = s0.sp.toNat % 16
      exact Nat.and_two_pow_sub_one_eq_mod s0.sp.toNat 4
    have h0 : (s0.sp &&& 15#64).toNat = 0 := by rw [hsp]; rfl
    change s0.sp.toNat % 16 = 0
    omega
  have hreaches_raw := habi (MachineRegs.ofState s0) cap hsp16 hcap
  have hreaches_bupd :
      Reaches (fun _ => False) entry
        (ctx ∗ regsOwn (MachineRegs.ofState s0) ∗ P_pre')
        (fun pc' => ∃ₛ rb',
          ⌜pc' = (MachineRegs.ofState s0).x30 ∧
            Carbon.CalleeSavedPreserved (MachineRegs.ofState s0) rb'⌝ ∗
          regsOwn rb' ∗
          (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) rb')) := by
    have hpre_step :
        (ctx ∗ regsOwn (MachineRegs.ofState s0) ∗ P_pre') ⊢
          |==> (ctx ∗ regsOwn (MachineRegs.ofState s0) ∗
            StackBelow (MachineRegs.ofState s0).sp cap ∗ abiSpec.pre (MachineRegs.ofState s0)) := by
      refine Entails.trans
        (sepConj_mono (Entails.refl _) (sepConj_mono (Entails.refl _) hbupd_pre)) ?_
      refine Entails.trans (sepConj_mono (Entails.refl _) (bupd_frame_l _ _)) ?_
      refine Entails.trans (bupd_frame_l _ _) ?_
      apply bupd_mono
      exact Entails.refl _
    refine Reaches.bupd_left hpre_step ?_
    refine Reaches.mono_post (fun pc' => ?_) hreaches_raw
    rw [sepExists_sepConj_right]
    refine sepExists_elim fun rb' => ?_
    refine Entails.trans ?_ (sepExists_intro _ rb')
    rw [← sepConj_assoc ⌜pc' = (MachineRegs.ofState s0).x30⌝,
      pure_sepConj_pure]
    exact Entails.refl _
  haveI : ∀ (_pc' : BitVec 64) (rb' : MachineRegs),
      SepNoStop (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) rb') :=
    fun _ rb' => @sepNoStop_sepConj _ _ (sepNoStop_stackBelow _ _) (hns_post rb')
  obtain ⟨sf, h_post, hsteps, hsf_run, ⟨hsf_pc, hcs⟩, hd_post, hm_post_union, hpost_at⟩ :=
    Reaches.ground_adequacy
      (hrun := haapcs.2.1) (hpc := haapcs.1)
      (hva := hwf.1) (hsig := hwf.2)
      (hd := hd_g) (hm := hm_tot_g)
      (hfrozen := hfrozen s0.mem hcode)
      (hctx := hctx s0.mem hcode)
      (hpre := hpre_at)
      hreaches_bupd
  obtain ⟨h_dsl, hsub_dsl, hdsl_post⟩ := hpost_extract sf h_post hsf_pc hsf_run hcs hpost_at
  have hd_dsl_fr_g : (toGroundHeap h_dsl).Disjoint (toGroundHeap h_fr) :=
    GroundHeap.sub_disjoint_left hsub_dsl hd_post
  have hm_dsl_fr_g : ((toGroundHeap h_dsl).union (toGroundHeap h_fr)).Matches sf.mem :=
    GroundHeap.sub_union_matches_left hsub_dsl hd_post hm_post_union
  refine ⟨sf, hsteps, Or.inl ⟨⟨hsf_pc, hcs.sp_eq, hsf_run⟩, ⟨calleeSaved_to_dsl hcs, trivial, trivial⟩, ?_⟩⟩
  refine ⟨h_dsl.union h_fr,
    ⟨h_dsl, h_fr, (toGroundHeap_disjoint_iff _ _).mp hd_dsl_fr_g, rfl, hdsl_post, hfr_dsl⟩, ?_⟩
  exact (toGroundHeap_matches_iff _ _).mp (by rw [toGroundHeap_union]; exact hm_dsl_fr_g)

/-! ## 6. `ElfCodeLoaded` → `memPool` Context Extraction & Non-Vacuity Init -/

/-- Boolean domain of all read-execute (`Perm.rx`) and read-only (`Perm.ro`) `PT_LOAD` segment bytes
    in `img`. -/
@[expose] def elfFrozenDom (img : ElfImage) (a : BitVec 64) : Bool :=
  img.segments.any fun reg =>
    (reg.perm == Perm.rx || reg.perm == Perm.ro) &&
    decide (reg.start.toNat ≤ a.toNat ∧ a.toNat < reg.start.toNat + reg.bytes.length)

/-- Every address in `elfFrozenDom img` is mapped `.rx` or `.ro` and non-`lazyFree` under
    `Specs.Dsl.ElfCodeLoaded img m`. -/
theorem elfFrozenDom_spec {img : ElfImage} {m : Memory}
    (hcode : Specs.Dsl.ElfCodeLoaded img m) :
    ∀ a, elfFrozenDom img a = true →
      (m.perm a = some Perm.rx ∨ m.perm a = some Perm.ro) ∧ m.isLazyFree a = false := by
  intro a ha
  unfold elfFrozenDom at ha
  rw [List.any_eq_true] at ha
  obtain ⟨reg, hmem, hcond⟩ := ha
  simp only [Bool.and_eq_true, Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq] at hcond
  obtain ⟨hperm, hlo, hhi⟩ := hcond
  have hi : a.toNat - reg.start.toNat < reg.bytes.length := by omega
  have haddr : reg.start + BitVec.ofNat 64 (a.toNat - reg.start.toNat) = a := by
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_add, BitVec.toNat_ofNat]
    have ha_lt : a.toNat < 2 ^ 64 := a.isLt
    have hr_lt : reg.start.toNat < 2 ^ 64 := reg.start.isLt
    have hsub_lt : a.toNat - reg.start.toNat < 2 ^ 64 := by omega
    rw [Nat.mod_eq_of_lt hsub_lt, Nat.add_sub_cancel' hlo, Nat.mod_eq_of_lt ha_lt]
  have hc := hcode reg hmem hperm (a.toNat - reg.start.toNat) hi
  rw [haddr] at hc
  refine ⟨?_, hc.2.1⟩
  rcases hperm with h | h <;> rw [h] at hc
  · exact Or.inl hc.1
  · exact Or.inr hc.1

/-- Canonical valid `ProcessInputs` used as a reference for static ELF segment extraction. -/
def refProcessInputs : ProcessInputs :=
  { argv := [[]] }

theorem refProcessInputs_valid : refProcessInputs.Valid := by
  refine ⟨?_, ⟨?_, ?_⟩, ?_⟩
  · refine ⟨by decide, ⟨by simp [refProcessInputs], by simp [refProcessInputs], by simp [refProcessInputs]⟩,
      by simp [refProcessInputs, MAX_ARG_STRLEN, Arm64.Obj.pageSize], by simp [refProcessInputs, PATH_MAX], ?_⟩
    simp only [refProcessInputs, argBytes, argLimit, Arm64.Process.defaultStackSize, Arm64.Obj.pageSize]
    decide
  · refine ⟨by decide, by decide, ⟨by decide, by decide⟩, by decide,
      ⟨by decide, by simp [refProcessInputs]⟩, by simp [refProcessInputs],
      by decide, by simp [refProcessInputs]⟩
  · refine ⟨⟨by decide, by decide⟩, ⟨by decide, by decide⟩, by decide, by decide, by decide⟩
  · refine ⟨⟨by simp [refProcessInputs], by simp [refProcessInputs]⟩,
      by simp [refProcessInputs], by simp [refProcessInputs],
      by simp [refProcessInputs], by simp [refProcessInputs]⟩

private theorem loadCellAt_find_rx_or_ro (regs : List Snapshot.Region) (a : BitVec 64)
    (p : Perm) (v : LinuxVmMeta) (b : BitVec 8)
    (hcell : Snapshot.loadCellAt regs a = some (some (p, v), b)) :
    ∃ (reg : Snapshot.Region), reg ∈ regs ∧
      ∃ hlt : (a - reg.start).toNat < reg.bytes.length,
        reg.perm = p ∧ reg.bytes[(a - reg.start).toNat]'hlt = b := by
  induction regs with
  | nil => simp [Snapshot.loadCellAt] at hcell
  | cons reg rest ih =>
    unfold Snapshot.loadCellAt at hcell
    rw [List.findSome?_cons] at hcell
    by_cases hlt : (a - reg.start).toNat < reg.bytes.length
    · simp only [hlt, ↓reduceDIte] at hcell
      injection hcell with hpair
      injection hpair with hpv hb
      injection hpv with hpv'
      injection hpv' with hp _
      exact ⟨reg, List.mem_cons_self, hlt, hp, hb⟩
    · simp only [hlt, ↓reduceDIte] at hcell
      obtain ⟨r, hr, h1, h2, h3⟩ := ih hcell
      exact ⟨r, List.mem_cons_of_mem _ hr, h1, h2, h3⟩

private theorem except_ite_err_ok {ε α : Type} {c : Prop} [Decidable c]
    {msg : ε} {k : Except ε α} {v : α}
    (h : (if c then Except.error msg else k) = Except.ok v) :
    ¬ c ∧ k = Except.ok v := by
  by_cases hc : c
  · simp [hc] at h
  · simp [hc] at h; exact ⟨hc, h⟩

private theorem except_bind_ite_err_ok {ε α : Type} {c : Prop} [Decidable c]
    {msg : ε} {k : PUnit → Except ε α} {v : α}
    (h : ((if c then Except.error msg else Pure.pure PUnit.unit) >>= k) = Except.ok v) :
    ¬ c ∧ k PUnit.unit = Except.ok v := by
  by_cases hc : c
  · simp [hc, Bind.bind, Except.bind] at h
  · simp [hc, Bind.bind, Except.bind, Pure.pure, Except.pure] at h; exact ⟨hc, h⟩

private theorem except_bind_ok {ε α β : Type} {m : Except ε α} {f : α → Except ε β} {v : β}
    (h : (m >>= f) = Except.ok v) :
    ∃ x, m = Except.ok x ∧ f x = Except.ok v := by
  cases m with
  | error _ => cases h
  | ok x => exact ⟨x, rfl, h⟩

private theorem loadState_extract {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    img.WellFormed = true ∧
    ∃ (sp : BitVec 64) (stackRegion : Snapshot.Region),
      buildInitialStack img inputs = .ok (sp, stackRegion) ∧
      stackRegion.perm = Perm.rw ∧
      s0.mem = Mem.mapZero ⟨Snapshot.loadCellAt (img.segments ++ [stackRegion])⟩
        (BitVec.ofNat 64 (inputs.init.stackTop.toNat - inputs.init.stackSize))
        inputs.init.stackSize ∧
      s0.sigMask = 0#64 ∧
      s0.sigPending = 0#64 := by
  unfold ElfImage.loadState at hload
  dsimp only at hload
  have h1 := except_ite_err_ok hload
  have hwf : img.WellFormed = true := by
    cases hw : img.WellFormed with
    | true => rfl
    | false => exact False.elim (h1.1 (by simp [hw]))
  have h2 := except_ite_err_ok h1.2
  have h3 := except_ite_err_ok h2.2
  obtain ⟨⟨sp, stackRegion⟩, hst, hs0⟩ := except_bind_ok h3.2
  simp only [Pure.pure, Except.pure, Except.ok.injEq] at hs0
  have hstack_perm : stackRegion.perm = Perm.rw := by
    unfold buildInitialStack at hst
    dsimp only [Bind.bind, Pure.pure, Except.pure] at hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    obtain ⟨_, hst⟩ := by first | exact except_ite_err_ok hst | exact except_bind_ite_err_ok hst
    injection hst with hpair
    have hsr := congrArg Prod.snd hpair
    subst hsr; rfl
  exact ⟨hwf, sp, stackRegion, hst, hstack_perm, by rw [← hs0], by rw [← hs0]; rfl, by rw [← hs0]; rfl⟩

/-- Any memory `m` satisfying `Specs.Dsl.ElfCodeLoaded img m` agrees byte-for-byte with any
    loaded state `s_ref` (`img.loadState inputs = .ok s_ref`) on every `Perm.rx` and `Perm.ro`
    address of `s_ref.mem`. -/
theorem elfCodeLoaded_agrees_with_loadState {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s_ref : State} {m : Memory}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s_ref)
    (hcode : Specs.Dsl.ElfCodeLoaded img m) :
    ∀ a, (s_ref.mem.perm a = some Perm.rx ∨ s_ref.mem.perm a = some Perm.ro) →
      elfFrozenDom img a = true ∧
      m.perm a = s_ref.mem.perm a ∧
      m.isLazyFree a = false ∧
      m.read8 a = s_ref.mem.read8 a := by
  let _ := hparse
  obtain ⟨hwf, sp, stackRegion, _, hstack_perm, hmem_eq, _, _⟩ := loadState_extract hload
  intro a hrxro
  have hcell_base :
      ∃ p v b, Snapshot.loadCellAt (img.segments ++ [stackRegion]) a = some (some (p, v), b) ∧
        s_ref.mem.perm a = some p ∧ s_ref.mem.read8 a = b ∧
        (p = Perm.rx ∨ p = Perm.ro) := by
    have hc_eq : s_ref.mem.cells a =
        (Mem.mapZero ⟨Snapshot.loadCellAt (img.segments ++ [stackRegion])⟩
          (BitVec.ofNat 64 (inputs.init.stackTop.toNat - inputs.init.stackSize))
          inputs.init.stackSize).cells a := by rw [hmem_eq]
    dsimp only [Mem.mapZero] at hc_eq
    cases hc : Snapshot.loadCellAt (img.segments ++ [stackRegion]) a with
    | none =>
      simp only [Mem.perm, hc] at hc_eq
      split at hc_eq
      · simp only [Mem.perm, hc_eq] at hrxro
        rcases hrxro with h | h <;> cases h
      · simp only [Mem.perm, hc_eq] at hrxro
        rcases hrxro with h | h <;> cases h
    | some pair =>
      rcases pair with ⟨mp, b⟩
      cases mp with
      | none =>
        simp only [Mem.perm, hc] at hc_eq
        split at hc_eq
        · simp only [Mem.perm, hc_eq] at hrxro
          rcases hrxro with h | h <;> cases h
        · simp only [Mem.perm, hc_eq] at hrxro
          rcases hrxro with h | h <;> cases h
      | some pv =>
        rcases pv with ⟨p, v⟩
        simp only [Mem.perm, hc, Option.mapped, Option.isSome, Bool.not_true,
          Bool.and_false, Bool.false_eq_true, ↓reduceIte] at hc_eq
        have hperm_eq : s_ref.mem.perm a = some p := by simp [Mem.perm, hc_eq]
        have hread_eq : s_ref.mem.read8 a = b := by simp [Mem.read8, hc_eq]
        rw [hperm_eq] at hrxro
        have hp_rxro : p = Perm.rx ∨ p = Perm.ro := by
          rcases hrxro with h | h <;> (injection h with h'; first | exact Or.inl h' | exact Or.inr h')
        exact ⟨p, v, b, rfl, hperm_eq, hread_eq, hp_rxro⟩
  obtain ⟨p, v, b, hcell, hperm_eq, hread_eq, hp_rxro⟩ := hcell_base
  obtain ⟨reg, hreg_mem, hlt, hreg_perm, hbyte_eq⟩ :=
    loadCellAt_find_rx_or_ro (img.segments ++ [stackRegion]) a p v b hcell
  have hreg_in : reg ∈ img.segments := by
    rcases List.mem_append.mp hreg_mem with h1 | h2
    · exact h1
    · rw [List.mem_singleton] at h2; subst h2
      rw [hstack_perm] at hreg_perm
      rcases hp_rxro with h | h <;> rw [h] at hreg_perm <;> cases hreg_perm
  have hreg_rxro : reg.perm = Perm.rx ∨ reg.perm = Perm.ro := hreg_perm ▸ hp_rxro
  have hreg_bound : reg.start.toNat + reg.bytes.length ≤ 2 ^ 64 := by
    simp only [ElfImage.WellFormed, Bool.and_eq_true, List.all_eq_true,
      decide_eq_true_eq] at hwf
    exact Nat.le_trans (hwf.2 reg hreg_in) (Nat.le_of_lt img.brkStart.isLt)
  have ha_bounds : reg.start.toNat ≤ a.toNat ∧ a.toNat < reg.start.toNat + reg.bytes.length := by
    have hsub : (a - reg.start).toNat =
        if reg.start.toNat ≤ a.toNat then a.toNat - reg.start.toNat
        else 2 ^ 64 + a.toNat - reg.start.toNat := by
      by_cases hle : reg.start.toNat ≤ a.toNat
      · simp [hle, BitVec.toNat_sub_of_le hle]
      · simp only [hle, ↓reduceIte, BitVec.toNat_sub]
        have ha_lt : a.toNat < 2 ^ 64 := a.isLt
        have hr_lt : reg.start.toNat < 2 ^ 64 := reg.start.isLt
        omega
    rw [hsub] at hlt
    split at hlt <;> omega
  have hdom : elfFrozenDom img a = true := by
    unfold elfFrozenDom
    rw [List.any_eq_true]
    refine ⟨reg, hreg_in, ?_⟩
    simp only [Bool.and_eq_true, Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq]
    exact ⟨hreg_rxro, ha_bounds⟩
  have hc := hcode reg hreg_in hreg_rxro (a - reg.start).toNat hlt
  rw [bv64_add_sub_toNat] at hc
  exact ⟨hdom, by rw [hc.1, hreg_perm, hperm_eq], hc.2.1,
    by rw [hc.2.2, hbyte_eq, hread_eq]⟩

/-- Combine two frozen-pool extractions using `memPool_frozen_dup` (no interval disjointness needed). -/
theorem memPool_elfFrozenDom_sep {img : ElfImage} {m : Memory} {P Q : Carbon.SepProp}
    (hcode : Specs.Dsl.ElfCodeLoaded img m)
    (hP : memPool m (elfFrozenDom img) ⊢ P)
    (hQ : memPool m (elfFrozenDom img) ⊢ Q) :
    memPool m (elfFrozenDom img) ⊢ (P ∗ Q) := by
  rw [memPool_frozen_dup m (elfFrozenDom_spec hcode)]
  exact sepConj_mono hP hQ

/-- Pointwise `memPool` extraction for a read-only or read-execute byte slice (`Perm.ro` / `Perm.rx`). -/
theorem memPool_range_ro_or_rx (m : Memory) (addr : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64)
    (hcells : ∀ i (hi : i < bs.length),
      (m.perm (addr + BitVec.ofNat 64 i) = some Perm.ro ∨
       m.perm (addr + BitVec.ofNat 64 i) = some Perm.rx) ∧
      m.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
      m.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) :
    memPool m (addrRangeDom addr bs.length) ⊢ ptsTo addr .discarded bs := by
  induction bs generalizing addr with
  | nil =>
    rw [ptsTo_nil]; exact affine_elim _
  | cons b rest ih =>
    have hsub1 : ∀ a, addrRangeDom addr 1 a = true → addrRangeDom addr (b :: rest).length a = true := by
      intro a ha
      simp only [addrRangeDom, decide_eq_true_eq, List.length_cons] at ha ⊢; omega
    have hsplit : memPool m (addrRangeDom addr (b :: rest).length) ⊢
        (memPool m (addrRangeDom addr 1) ∗ memPool m (addrRangeDom (addr + 1#64) rest.length)) := by
      rw [memPool_carve m hsub1]
      refine sepConj_mono (Entails.refl _) (memPool_sub m fun a ha => ?_)
      simp only [addrRangeDom, Bool.and_eq_true, Bool.not_eq_true', decide_eq_true_eq,
        decide_eq_false_iff_not, List.length_cons] at ha ⊢
      have hne : a ≠ addr := by
        intro ha_eq
        rw [ha_eq] at ha
        have hsub : (addr - (addr + 1#64)).toNat = 2 ^ 64 - 1 := by
          have : addr - (addr + 1#64) = BitVec.ofNat 64 (2 ^ 64 - 1) := by bv_omega
          rw [this]; decide
        simp at hlen; omega
      have hpos : 0 < (a - addr).toNat :=
        Classical.byContradiction fun h0 => hne (bv64_sub_toNat_zero (by omega))
      have hsub1_eq : (a - (addr + 1#64)).toNat = (a - addr).toNat - 1 := by
        have h1e : a - (addr + 1#64) = (a - addr) - 1#64 := by bv_omega
        rw [h1e, BitVec.toNat_sub_of_le (by change 1 ≤ (a - addr).toNat; omega)]
        rfl
      omega
    have h0 := hcells 0 (by simp)
    have hhead : memPool m (addrRangeDom addr 1) ⊢ ptsTo addr .discarded [b] := by
      change memPool m (addrRangeDom addr ([b] : List (BitVec 8)).length) ⊢ _
      rcases h0.1 with hro | hrx
      · exact Entails.of_eq (memPool_range_ro m addr [b] (by simp) fun i hi => by
          have hi0 : i = 0 := by simp at hi; omega
          subst hi0
          exact ⟨hro, h0.2.1, h0.2.2⟩)
      · have hrx_eq := memPool_range_rx m addr [b] (by simp) fun i hi => by
          have hi0 : i = 0 := by simp at hi; omega
          subst hi0
          exact ⟨hrx, h0.2.1, h0.2.2⟩
        rw [hrx_eq]; exact sepConj_elim_right _ _
    have htail : memPool m (addrRangeDom (addr + 1#64) rest.length) ⊢
        ptsTo (addr + 1#64) .discarded rest := by
      refine ih (addr + 1#64) (by simp at hlen; omega) fun i hi => ?_
      have hi' : i + 1 < (b :: rest).length := by simp; omega
      have haddr_eq : (addr + 1#64) + BitVec.ofNat 64 i = addr + BitVec.ofNat 64 (i + 1) := by
        bv_omega
      have hc := hcells (i + 1) hi'
      simpa [haddr_eq] using hc
    have happ : ptsTo addr .discarded (b :: rest) =
        (ptsTo addr .discarded [b] ∗ ptsTo (addr + 1#64) .discarded rest) := by
      have h := ptsTo_append (addr := addr) (dq := .discarded) (bs1 := [b]) (bs2 := rest)
        (by simp at hlen ⊢; omega)
      simpa using h
    rw [happ]
    exact Entails.trans hsplit (sepConj_mono hhead htail)

/-- Every state produced by `ElfImage.loadState` on a parsed ELF satisfies `Specs.Dsl.ElfCodeLoaded`. -/
theorem elfCodeLoaded_of_loadState {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0) :
    Specs.Dsl.ElfCodeLoaded img s0.mem := by
  let _ := hparse
  obtain ⟨hwf, sp, stackRegion, _, _, hmem_eq, _, _⟩ := loadState_extract hload
  simp only [ElfImage.WellFormed, Bool.and_eq_true, List.all_eq_true,
    decide_eq_true_eq] at hwf
  have hdisj : regionsDisjointAndAligned img.segments = true := hwf.1.1.1.2
  intro reg hreg_mem _ i hi
  have hbrk_reg : reg.start.toNat + reg.bytes.length ≤ img.brkStart.toNat := hwf.2 reg hreg_mem
  have hbrk_lt : img.brkStart.toNat < 2 ^ 64 := img.brkStart.isLt
  let a := reg.start + BitVec.ofNat 64 i
  have ha_nat : a.toNat = reg.start.toNat + i := by
    change (reg.start + BitVec.ofNat 64 i).toNat = reg.start.toNat + i
    rw [BitVec.toNat_add, BitVec.toNat_ofNat]
    have : i < 2 ^ 64 := by omega
    rw [Nat.mod_eq_of_lt this, Nat.mod_eq_of_lt (by omega)]
  have hcell : ∃ v : LinuxVmMeta,
      Snapshot.loadCellAt (img.segments ++ [stackRegion]) a =
        some (some (reg.perm, v), reg.bytes[i]'hi) ∧ v.lazyFree = false := by
    have hwalk : ∀ (regs : List Snapshot.Region),
        regionsDisjointAndAligned regs = true →
        reg ∈ regs →
        ∃ v : LinuxVmMeta,
          Snapshot.loadCellAt (regs ++ [stackRegion]) a =
            some (some (reg.perm, v), reg.bytes[i]'hi) ∧ v.lazyFree = false := by
      intro regs
      induction regs with
      | nil => intro _ h; cases h
      | cons q qs ih =>
        intro hd hmem
        have hq_ok :
            (∀ r ∈ qs, q.start.toNat + q.bytes.length ≤ r.start.toNat) ∧
            regionsDisjointAndAligned qs = true := by
          cases qs with
          | nil =>
            exact ⟨fun _ h => (nomatch h), rfl⟩
          | cons q2 qs2 =>
            unfold regionsDisjointAndAligned at hd
            simp only [Bool.and_eq_true, decide_eq_true_eq] at hd
            have htail : regionsDisjointAndAligned (q2 :: qs2) = true := hd.2
            have hchain : ∀ r ∈ (q2 :: qs2), q2.start.toNat ≤ r.start.toNat := by
              clear hmem hd ih
              induction qs2 generalizing q2 with
              | nil =>
                intro r hr; rw [List.mem_singleton] at hr; subst hr; exact Nat.le_refl _
              | cons q3 qs3 ih2 =>
                intro r hr
                unfold regionsDisjointAndAligned at htail
                simp only [Bool.and_eq_true, decide_eq_true_eq] at htail
                rcases List.mem_cons.mp hr with rfl | hr'
                · exact Nat.le_refl _
                · exact Nat.le_trans (by omega) (ih2 q3 htail.2 r hr')
            refine ⟨fun r hr => ?_, htail⟩
            have := hchain r hr
            omega
        rcases List.mem_cons.mp hmem with rfl | hmem'
        · unfold Snapshot.loadCellAt
          rw [List.cons_append, List.findSome?_cons]
          have hsub_eq : (a - reg.start).toNat = i := by
            change ((reg.start + BitVec.ofNat 64 i) - reg.start).toNat = i
            rw [BitVec.add_comm reg.start (BitVec.ofNat 64 i), BitVec.add_sub_cancel, BitVec.toNat_ofNat]
            exact Nat.mod_eq_of_lt (by omega)
          have hlt : (a - reg.start).toNat < reg.bytes.length := by omega
          simp only [hlt, ↓reduceDIte]
          refine ⟨{ lazyFree := false, anon := if (a - reg.start).toNat < reg.nonAnonLen then false else true },
            ?_, rfl⟩
          simp [hsub_eq]
        · have hq_le : q.start.toNat + q.bytes.length ≤ reg.start.toNat := hq_ok.1 reg hmem'
          have hnlt : ¬ ((a - q.start).toNat < q.bytes.length) := by
            have hsub_ge : (a - q.start).toNat = a.toNat - q.start.toNat :=
              BitVec.toNat_sub_of_le (BitVec.le_def.mpr (by omega))
            omega
          unfold Snapshot.loadCellAt
          rw [List.cons_append, List.findSome?_cons]
          simp only [hnlt, ↓reduceDIte]
          exact ih hq_ok.2 hmem'
    exact hwalk img.segments hdisj hreg_mem
  obtain ⟨v, hcell, hv_lf⟩ := hcell
  rw [hmem_eq]
  have hm_cells :
      (Mem.mapZero ⟨Snapshot.loadCellAt (img.segments ++ [stackRegion])⟩
        (BitVec.ofNat 64 (inputs.init.stackTop.toNat - inputs.init.stackSize))
        inputs.init.stackSize).cells a = some (some (reg.perm, v), reg.bytes[i]'hi) := by
    simp [Mem.mapZero, Mem.perm, hcell]
  refine ⟨?_, ?_, ?_⟩
  · dsimp only [Mem.perm]; rw [hm_cells]
  · dsimp only [Mem.isLazyFree]; rw [hm_cells]; exact hv_lf
  · dsimp only [Mem.read8]; rw [hm_cells]

/-- Every state produced by `ElfImage.loadState` on valid inputs satisfies
    `Specs.Dsl.WellFormedEntry s0` (`UserVaMapped ∧ SigStateInv`). -/
theorem wellFormedEntry_of_loadState {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hload : img.loadState inputs = .ok s0) :
    Specs.Dsl.WellFormedEntry s0 := by
  obtain ⟨_, _, _, _, _, _, hmask, hpend⟩ := loadState_extract hload
  refine ⟨elf_loadState_userVaMapped hvalid.2.1.2.top_aligned.2 hload, ?_⟩
  unfold Specs.Dsl.SigStateInv
  rw [hmask, hpend]
  exact ⟨by decide, by decide⟩

/-- Typeclass witnessing that a persistent code/rodata assertion `P` can be transported from any
    reference loaded state `s_ref` to any memory `m` satisfying `Specs.Dsl.ElfCodeLoaded img m`. -/
class SepCodeFromLoadState (img : ElfImage) (P : Carbon.SepProp) : Prop where
  transport : ∀ {s_ref : State} {h : GroundHeap} {m : Memory},
    Specs.Dsl.ElfCodeLoaded img s_ref.mem →
    Specs.Dsl.ElfCodeLoaded img m →
    (∀ a, (s_ref.mem.perm a = some Perm.rx ∨ s_ref.mem.perm a = some Perm.ro) →
      elfFrozenDom img a = true ∧ m.perm a = s_ref.mem.perm a ∧
      m.isLazyFree a = false ∧ m.read8 a = s_ref.mem.read8 a) →
    GroundHoldsAt s_ref h P →
    memPool m (elfFrozenDom img) ⊢ P

namespace SepCodeFromLoadState

instance emp (img : ElfImage) : SepCodeFromLoadState img Carbon.emp where
  transport _ _ _ _ := affine_elim _

instance pure (img : ElfImage) (φ : Prop) : SepCodeFromLoadState img ⌜φ⌝ where
  transport _ _ _ hp := pure_intro (GroundHoldsAt.pure_elim hp)

instance sepConj (img : ElfImage) (P Q : Carbon.SepProp)
    [hP : SepCodeFromLoadState img P] [hQ : SepCodeFromLoadState img Q] :
    SepCodeFromLoadState img (P ∗ Q) where
  transport hcode_ref hcode hagree hp :=
    memPool_elfFrozenDom_sep hcode
      (hP.transport hcode_ref hcode hagree (hp.entails (sepConj_elim_left _ _)))
      (hQ.transport hcode_ref hcode hagree (hp.entails (sepConj_elim_right _ _)))

instance sepExists (img : ElfImage) {α : Sort _} (Φ : α → Carbon.SepProp)
    [hΦ : ∀ x, SepCodeFromLoadState img (Φ x)] :
    SepCodeFromLoadState img (∃ₛ x, Φ x) where
  transport hcode_ref hcode hagree hp := by
    obtain ⟨x, hpx⟩ := GroundHoldsAt.exists_elim hp
    exact Entails.trans ((hΦ x).transport hcode_ref hcode hagree hpx) (sepExists_intro Φ x)

instance codeAt (img : ElfImage) (addr : BitVec 64) (bs : List (BitVec 8)) :
    SepCodeFromLoadState img (Carbon.codeAt addr bs) where
  transport {s_ref _ m} _ _ hagree hp := by
    obtain ⟨hlen, hpts⟩ := GroundHoldsAt.codeAt_sound hp
    have hsub : ∀ a, addrRangeDom addr bs.length a = true → elfFrozenDom img a = true := by
      intro a ha
      simp only [addrRangeDom, decide_eq_true_eq] at ha
      have hp_i := hpts (a - addr).toNat ha
      rw [bv64_add_sub_toNat] at hp_i
      exact (hagree a (Or.inl hp_i.1)).1
    have hrx : memPool m (addrRangeDom addr bs.length) =
        (Carbon.codeAt addr bs ∗ ptsTo addr .discarded bs) := by
      refine memPool_range_rx m addr bs hlen fun i hi => ?_
      have hp_i := hpts i hi
      have hag := hagree (addr + BitVec.ofNat 64 i) (Or.inl hp_i.1)
      exact ⟨hag.2.1.trans hp_i.1, hag.2.2.1, hag.2.2.2.trans hp_i.2.2⟩
    refine Entails.trans (memPool_sub m hsub) ?_
    rw [hrx]
    exact sepConj_elim_left _ _

instance codeAtomLoaded (img : ElfImage) (atom : Carbon.ObjLink.CodeAtom)
    (pl : Carbon.ObjLink.LinkPlacement) :
    SepCodeFromLoadState img (Carbon.ObjLink.CodeAtomLoaded atom pl) := by
  unfold Carbon.ObjLink.CodeAtomLoaded; infer_instance

/-- Transport `RODataAtomLoaded atom pl` once its address range lies inside `elfFrozenDom img`
    (satisfied by all `.rodata` atoms in `Perm.ro` or `Perm.rx` `PT_LOAD` segments). -/
theorem roDataAtomLoaded {img : ElfImage} {atom : Carbon.ObjLink.ObjDataAtom}
    {pl : Carbon.ObjLink.LinkPlacement}
    (hdom : ∀ i, i < atom.size → elfFrozenDom img (pl.atomAddr atom.id + BitVec.ofNat 64 i) = true) :
    SepCodeFromLoadState img (Carbon.ObjLink.RODataAtomLoaded atom pl) where
  transport {s_ref _ m} hcode_ref hcode hagree hp := by
    unfold Carbon.ObjLink.RODataAtomLoaded at hp ⊢
    obtain ⟨slice, hp_s⟩ := GroundHoldsAt.exists_elim hp
    obtain ⟨hreal, hpts_at⟩ := GroundHoldsAt.pure_sep_elim hp_s
    obtain ⟨hlen, hpts⟩ := GroundHoldsAt.ptsTo_discarded_sound hpts_at
    have hsl_len : slice.length = atom.size :=
      (Carbon.ObjLink.dataAtomRealizesSlice_bounds hreal).1
    have hsub : ∀ a, addrRangeDom (pl.atomAddr atom.id) slice.length a = true →
        elfFrozenDom img a = true := by
      intro a ha
      simp only [addrRangeDom, decide_eq_true_eq] at ha
      rw [← bv64_add_sub_toNat (pl.atomAddr atom.id) a]
      exact hdom (a - pl.atomAddr atom.id).toNat (hsl_len ▸ ha)
    have hcells : ∀ i (hi : i < slice.length),
        (m.perm (pl.atomAddr atom.id + BitVec.ofNat 64 i) = some Perm.ro ∨
         m.perm (pl.atomAddr atom.id + BitVec.ofNat 64 i) = some Perm.rx) ∧
        m.isLazyFree (pl.atomAddr atom.id + BitVec.ofNat 64 i) = false ∧
        m.read8 (pl.atomAddr atom.id + BitVec.ofNat 64 i) = slice[i]'hi := by
      intro i hi
      let a := pl.atomAddr atom.id + BitVec.ofNat 64 i
      have ha_dom : elfFrozenDom img a = true := hdom i (hsl_len ▸ hi)
      have ha_ref := elfFrozenDom_spec hcode_ref a ha_dom
      have hag := hagree a ha_ref.1
      have hp_i := hpts i hi
      refine ⟨?_, hag.2.2.1, hag.2.2.2.trans hp_i.2.2⟩
      rw [hag.2.1]
      rcases ha_ref.1 with hrx | hro
      · exact Or.inr hrx
      · exact Or.inl hro
    have hpts_ent : memPool m (elfFrozenDom img) ⊢ ptsTo (pl.atomAddr atom.id) .discarded slice :=
      Entails.trans (memPool_sub m hsub)
        (memPool_range_ro_or_rx m (pl.atomAddr atom.id) slice hlen hcells)
    refine Entails.trans ?_ (sepExists_intro _ slice)
    exact pure_sepConj_intro_left hreal hpts_ent

end SepCodeFromLoadState

/-- Re-use any existing `elab_static_carve` proof (`memPool s_ref.mem dom_ref ⊢ |==> (P ∗ Q)`)
    to extract `P` directly from `memPool m (elfFrozenDom img)` for ANY runtime memory `m`
    satisfying `Specs.Dsl.ElfCodeLoaded img m`. -/
theorem memPool_elfFrozenDom_of_loadState_carve {elfBytes : List (BitVec 8)} {img : ElfImage}
    {dom_ref : BitVec 64 → Bool} {P Q : Carbon.SepProp} {m : Memory}
    [SepNoStop P] [hcode_p : SepCodeFromLoadState img P]
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hwf : img.WellFormed = true)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hcarve : ∀ s_ref, img.loadState refProcessInputs = .ok s_ref →
      memPool s_ref.mem dom_ref ⊢ |==> (P ∗ Q))
    (hcode : Specs.Dsl.ElfCodeLoaded img m) :
    memPool m (elfFrozenDom img) ⊢ P := by
  obtain ⟨s_ref, hload⟩ := Carbon.Process.loadState_ok_of_valid hwf hbrk refProcessInputs_valid
  have hwf_ref := wellFormedEntry_of_loadState refProcessInputs_valid hload
  have hcode_ref := elfCodeLoaded_of_loadState hparse hload
  have hagree := elfCodeLoaded_agrees_with_loadState hparse hload hcode
  have hupd_P : memPool s_ref.mem dom_ref ⊢ |==> P :=
    Entails.trans (hcarve s_ref hload) (bupd_mono (sepConj_elim_left P Q))
  obtain ⟨h_P, _, hP_at⟩ := GroundHoldsAt.of_memPool_bupd hwf_ref.1 hwf_ref.2 hupd_P
  exact hcode_p.transport hcode_ref hcode hagree hP_at

/-- Whole-ELF `Specs.Dsl.elfSubroutineOk` convenience wrapper around `abiCallOk_to_subroutine_ok`. -/
theorem abiCallOk_to_elfSubroutineOk {α : Type}
    {elfBytes : List (BitVec 8)} {img : ElfImage} {sym : String} {entry : BitVec 64}
    {dslSpec : Specs.Dsl.Spec α} {ctx : Carbon.SepProp}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hsym : Specs.Dsl.findSymbolAddr? img sym = some entry)
    (hctx : ∀ m, Specs.Dsl.ElfCodeLoaded img m → memPool m (elfFrozenDom img) ⊢ |==> ctx)
    (hbridge : ∀ (x : α) (s0 : State) (h_pre : Specs.Dsl.Heap),
      Specs.Dsl.AapcsEntry s0 entry →
      Specs.Dsl.WellFormedEntry s0 →
      Specs.Dsl.ElfCodeLoaded img s0.mem →
      (dslSpec.pre x s0).holds h_pre →
      h_pre.Matches s0.mem →
      ∃ (cap : Nat) (abiSpec : AbiSpec) (P_pre' : Carbon.SepProp),
        abiSpec.stackNeed ≤ cap ∧
        AbiCallOk (fun _ => False) entry ctx abiSpec ∧
        GroundHoldsAt s0 (toGroundHeap h_pre) P_pre' ∧
        (P_pre' ⊢ |==> (StackBelow s0.sp cap ∗ abiSpec.pre (MachineRegs.ofState s0))) ∧
        (∀ rb', SepNoStop (abiSpec.post (MachineRegs.ofState s0) rb')) ∧
        (∀ (sf : State) (h_post : GroundHeap),
          sf.pc = s0.readReg64 Reg.lr →
          sf.status = .Running →
          Carbon.CalleeSavedPreserved (MachineRegs.ofState s0) (MachineRegs.ofState sf) →
          GroundHoldsAt sf h_post
            (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) (MachineRegs.ofState sf)) →
          ∃ h_dsl : Specs.Dsl.Heap,
            (toGroundHeap h_dsl).Sub h_post ∧ (dslSpec.post x s0 sf).holds h_dsl)) :
    Specs.Dsl.elfSubroutineOk elfBytes sym dslSpec :=
  ⟨img, entry, hparse, hsym,
    abiCallOk_to_subroutine_ok (fun _ hc => elfFrozenDom_spec hc) hctx hbridge⟩

/-- Whole-ELF `Specs.Dsl.ElfLib.subroutineOk` convenience wrapper around `abiCallOk_to_subroutine_ok`. -/
theorem abiCallOk_to_elfLib_subroutineOk {σ α : Type} [Specs.Dsl.ToBaseSpec σ α]
    {lib : Specs.Dsl.ElfLib} {img : ElfImage} {sym : String} {entry : BitVec 64}
    {spec : σ} {ctx : Carbon.SepProp}
    (hparse : ElfImage.parse lib.bytes = .ok img)
    (hsym : Specs.Dsl.findSymbolAddr? img sym = some entry)
    (hctx : ∀ m, Specs.Dsl.ElfCodeLoaded img m → memPool m (elfFrozenDom img) ⊢ |==> ctx)
    (hbridge : ∀ (x : α) (s0 : State) (h_pre : Specs.Dsl.Heap),
      Specs.Dsl.AapcsEntry s0 entry →
      Specs.Dsl.WellFormedEntry s0 →
      Specs.Dsl.ElfCodeLoaded img s0.mem →
      ((Specs.Dsl.ToBaseSpecFor.toBaseSpec spec img.phdrVaddr).pre x s0).holds h_pre →
      h_pre.Matches s0.mem →
      ∃ (cap : Nat) (abiSpec : AbiSpec) (P_pre' : Carbon.SepProp),
        abiSpec.stackNeed ≤ cap ∧
        AbiCallOk (fun _ => False) entry ctx abiSpec ∧
        GroundHoldsAt s0 (toGroundHeap h_pre) P_pre' ∧
        (P_pre' ⊢ |==> (StackBelow s0.sp cap ∗ abiSpec.pre (MachineRegs.ofState s0))) ∧
        (∀ rb', SepNoStop (abiSpec.post (MachineRegs.ofState s0) rb')) ∧
        (∀ (sf : State) (h_post : GroundHeap),
          sf.pc = s0.readReg64 Reg.lr →
          sf.status = .Running →
          Carbon.CalleeSavedPreserved (MachineRegs.ofState s0) (MachineRegs.ofState sf) →
          GroundHoldsAt sf h_post
            (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) (MachineRegs.ofState sf)) →
          ∃ h_dsl : Specs.Dsl.Heap,
            (toGroundHeap h_dsl).Sub h_post ∧
            ((Specs.Dsl.ToBaseSpecFor.toBaseSpec spec img.phdrVaddr).post x s0 sf).holds h_dsl)) :
    lib.subroutineOk sym spec :=
  ⟨img, entry, hparse, hsym,
    abiCallOk_to_subroutine_ok (fun _ hc => elfFrozenDom_spec hc) hctx hbridge⟩

/-- Non-vacuity initialization helper: lifts any `stateBaseWorldAt g s0 ⊢ |==> (regsOwn rb ∗ P)`
    into a ground `Specs.Dsl.SepProp` satisfaction witness `s0.mem ⊨ toDslAt s0 P`. -/
theorem dsl_init_of_stateBaseWorldAt_bupd (g : VaGranularity) {s0 : State} {rb : MachineRegs}
    {P : Carbon.SepProp} [SepNoStop P]
    (hwf : Specs.Dsl.WellFormedEntry s0)
    (hupd : stateBaseWorldAt g s0 ⊢ |==> (regsOwn rb ∗ P)) :
    rb = MachineRegs.ofState s0 ∧ Specs.Dsl.Satisfies (toDslAt s0 P) s0.mem := by
  obtain ⟨hrb, h, hm, hp⟩ := GroundHoldsAt.of_stateBaseWorldAt_bupd g hwf.1 hwf.2 hupd
  refine ⟨hrb, ofGroundHeap h, ?_, (ofGroundHeap_matches_iff h s0.mem).mpr hm⟩
  dsimp only [toDslAt]
  simpa using hp

/-! ## 6. OS- & ABI-Parametric Bridge to `Specs.Dsl.Core` (`subroutine_ok_with`) -/

/-- Well-behaved per-byte VM metadata policy: stores dirty the target byte so `readable` holds
    after `onWrite` (satisfied definitionally by `Unit` and `LinuxVmMeta`). -/
class LawfulVmMeta (V : Type) extends VmMeta V where
  readable_onWrite : ∀ v : V, readable (onWrite v) = true

instance : LawfulVmMeta Unit where
  readable_onWrite _ := rfl

instance : LawfulVmMeta LinuxVmMeta where
  readable_onWrite _ := rfl

/-- Embed an arbitrary architectural `Mem VmExt` into `Memory` (`Mem LinuxVmMeta`), preserving
    `read8`, `perm`, and `metaReadable` at every address. -/
@[expose] def toLinuxMem {VmExt : Type} [VmMeta VmExt] (m : Mem VmExt) : Memory :=
  ⟨fun a =>
    match m.cells a with
    | none => none
    | some (none, b) => some (none, b)
    | some (some (p, v), b) =>
      some (some (p, { lazyFree := !VmMeta.readable v, anon := true }), b)⟩

/-- Embed an arbitrary `CpuState OsExt VmExt` into `Arm64.State` with default `LinuxOsState := {}`
    (so `SigStateInvState` holds unconditionally by `rfl`). -/
@[expose] def toLinuxState {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) : State :=
  { regs      := s.regs
    vregs     := s.vregs
    sp        := s.sp
    pc        := s.pc
    pstate    := s.pstate
    mem       := toLinuxMem s.mem
    tpidrEl0  := s.tpidrEl0
    fpsr      := s.fpsr
    dit       := s.dit
    exclFails := s.exclFails
    status    := s.status
    symtab    := s.symtab
    os        := {} }

/-- OS-independent 48-bit canonical AArch64 user virtual-address bound on `Mem VmExt`
    (satisfied on Linux, Fuchsia/Zircon userland `< 2^48`, Android, and Apple/Windows arm64,
    with zero Linux `SigStateInv` requirement). -/
@[expose] def UserVaMappedCore {VmExt : Type} (m : Mem VmExt) : Prop :=
  ∀ a : BitVec 64, (m.perm a).mapped = true → a.toNat < 2 ^ 48

/-- Executable memory in `m` contains no raw `SVC #0` (`0xd4000001`) supervisor-call instruction. -/
@[expose] def NoSvcInMem {VmExt : Type} (m : Mem VmExt) : Prop :=
  ∀ pc : BitVec 64,
    pc.toNat % 4 = 0 →
    m.canExec pc 4 = true →
    Arm64.decode (m.read32 pc) ≠ some (.system false 0#16)

/-- Combined OS-independent entry invariant for pure/memory subroutines bridged to `Specs.Dsl.Core`:
    canonical 48-bit user virtual addresses and absence of raw `SVC #0` instructions in executable
    memory. -/
@[expose] def CoreSubroutineEntry {OsExt VmExt : Type} (s : CpuState OsExt VmExt) : Prop :=
  UserVaMappedCore s.mem ∧ NoSvcInMem s.mem

@[simp] theorem toLinuxMem_perm {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).perm a = m.perm a := by
  dsimp only [toLinuxMem, Mem.perm]
  cases m.cells a with
  | none => rfl
  | some p => rcases p with ⟨_ | ⟨_, _⟩, _⟩ <;> rfl

@[simp] theorem toLinuxMem_read8 {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).read8 a = m.read8 a := by
  dsimp only [toLinuxMem, Mem.read8]
  cases m.cells a with
  | none => rfl
  | some p => rcases p with ⟨_ | ⟨_, _⟩, _⟩ <;> rfl

@[simp] theorem toLinuxMem_metaReadable {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).metaReadable a = m.metaReadable a := by
  dsimp only [toLinuxMem, Mem.metaReadable, VmMeta.readable]
  cases m.cells a with
  | none => rfl
  | some p =>
    rcases p with ⟨_ | ⟨_, v⟩, _⟩
    · rfl
    · exact Bool.not_not (VmMeta.readable v)

@[simp] theorem toLinuxMem_isLazyFree {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).isLazyFree a = !m.metaReadable a := by
  dsimp only [toLinuxMem, Mem.isLazyFree, Mem.metaReadable]
  cases m.cells a with
  | none => rfl
  | some p => rcases p with ⟨_ | ⟨_, _⟩, _⟩ <;> rfl

@[simp] theorem toLinuxMem_read16 {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).read16 a = m.read16 a := by simp [Mem.read16]

@[simp] theorem toLinuxMem_read32 {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).read32 a = m.read32 a := by simp [Mem.read32]

@[simp] theorem toLinuxMem_read64 {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).read64 a = m.read64 a := by simp [Mem.read64]

@[simp] theorem toLinuxMem_read128 {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    (toLinuxMem m).read128 a = m.read128 a := by simp [Mem.read128]

@[simp] theorem toLinuxMem_readSized {V : Type} [VmMeta V] (m : Mem V)
    (sz : MemWidth) (signed : Bool) (a : BitVec 64) :
    (toLinuxMem m).readSized sz signed a = m.readSized sz signed a := by
  cases sz <;> simp [Mem.readSized]

@[simp] theorem toLinuxMem_readSimdSized {V : Type} [VmMeta V] (m : Mem V)
    (sz : SimdMemSize) (a : BitVec 64) :
    (toLinuxMem m).readSimdSized sz a = m.readSimdSized sz a := by
  cases sz <;> simp [Mem.readSimdSized]

@[simp] theorem toLinuxMem_allPerm {V : Type} [VmMeta V] (m : Mem V)
    (p : Option Perm → Bool) (a : BitVec 64) :
    ∀ n : Nat, (toLinuxMem m).allPerm p a n = m.allPerm p a n
  | 0 => rfl
  | n + 1 => by simp [Mem.allPerm, toLinuxMem_allPerm m p (a + 1#64) n]

@[simp] theorem toLinuxMem_allMetaReadable {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) :
    ∀ n : Nat, (toLinuxMem m).allMetaReadable a n = m.allMetaReadable a n
  | 0 => rfl
  | n + 1 => by simp [Mem.allMetaReadable, toLinuxMem_allMetaReadable m (a + 1#64) n]

@[simp] theorem toLinuxMem_canRead {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) (n : Nat) :
    (toLinuxMem m).canRead a n = m.canRead a n := by
  simp [Mem.canRead]

@[simp] theorem toLinuxMem_canWrite {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) (n : Nat) :
    (toLinuxMem m).canWrite a n = m.canWrite a n := by
  simp [Mem.canWrite]

@[simp] theorem toLinuxMem_canExec {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) (n : Nat) :
    (toLinuxMem m).canExec a n = m.canExec a n := by
  simp [Mem.canExec]

theorem dslHeap_matches_toLinuxMem_iff {V : Type} [VmMeta V] (h : Specs.Dsl.Heap) (m : Mem V) :
    h.Matches (toLinuxMem m) ↔ h.Matches m := by
  constructor <;> rintro ⟨hp, hg⟩ <;> refine ⟨fun a c hc => ?_, hg⟩
  · have := hp a c hc; cases c <;> simpa using this
  · have := hp a c hc; cases c <;> simpa using this

theorem userVaMapped_toLinuxMem {V : Type} [VmMeta V] {m : Mem V} (h : UserVaMappedCore m) :
    UserVaMappedMem (toLinuxMem m) := by
  intro a hm; exact h a (by simpa using hm)

theorem sigStateInv_toLinuxState {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) : SigStateInvState (toLinuxState s) :=
  show (0#64 : BitVec 64) &&& ~~~0#64 = 0#64 ∧ (0#64 : BitVec 64) &&& ~~~SIGABRT_BIT = 0#64 from
    ⟨rfl, rfl⟩

@[simp] theorem toLinuxMem_write8 {V : Type} [LawfulVmMeta V]
    (m : Mem V) (a : BitVec 64) (val : BitVec 8) :
    toLinuxMem (m.write8 a val) = (toLinuxMem m).write8 a val := by
  apply Mem.ext; funext x
  dsimp only [toLinuxMem, Mem.write8]
  by_cases hx : x = a
  · subst hx
    simp only [↓reduceIte]
    cases m.cells x with
    | none => rfl
    | some p =>
      rcases p with ⟨_ | ⟨perm, v⟩, _⟩
      · rfl
      · simp [LawfulVmMeta.readable_onWrite v]
        rfl
  · simp [hx]

@[simp] theorem toLinuxMem_write16 {V : Type} [LawfulVmMeta V]
    (m : Mem V) (a : BitVec 64) (val : BitVec 16) :
    toLinuxMem (m.write16 a val) = (toLinuxMem m).write16 a val := by
  simp [Mem.write16]

@[simp] theorem toLinuxMem_write32 {V : Type} [LawfulVmMeta V]
    (m : Mem V) (a : BitVec 64) (val : BitVec 32) :
    toLinuxMem (m.write32 a val) = (toLinuxMem m).write32 a val := by
  simp [Mem.write32]

@[simp] theorem toLinuxMem_write64 {V : Type} [LawfulVmMeta V]
    (m : Mem V) (a : BitVec 64) (val : BitVec 64) :
    toLinuxMem (m.write64 a val) = (toLinuxMem m).write64 a val := by
  simp [Mem.write64]

@[simp] theorem toLinuxMem_write128 {V : Type} [LawfulVmMeta V]
    (m : Mem V) (a : BitVec 64) (val : BitVec 128) :
    toLinuxMem (m.write128 a val) = (toLinuxMem m).write128 a val := by
  simp [Mem.write128]

@[simp] theorem toLinuxMem_writeSized {V : Type} [LawfulVmMeta V]
    (m : Mem V) (sz : MemWidth) (a : BitVec 64) (val : BitVec 64) :
    toLinuxMem (m.writeSized sz a val) = (toLinuxMem m).writeSized sz a val := by
  cases sz <;> simp [Mem.writeSized]

@[simp] theorem toLinuxMem_writeSimdSized {V : Type} [LawfulVmMeta V]
    (m : Mem V) (sz : SimdMemSize) (a : BitVec 64) (val : BitVec 128) :
    toLinuxMem (m.writeSimdSized sz a val) = (toLinuxMem m).writeSimdSized sz a val := by
  cases sz <;> simp [Mem.writeSimdSized]

@[simp] theorem toLinuxMem_simdStoreRegs {V : Type} [LawfulVmMeta V]
    (sz : SimdMemSize) (rd : BitVec 5 → BitVec 128) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (m : Mem V),
      toLinuxMem (simdStoreRegs sz rd k vt ea m) =
        simdStoreRegs sz rd k vt ea (toLinuxMem m)
  | 0, _, _, _ => rfl
  | k + 1, vt, ea, m => by
    simp [simdStoreRegs, toLinuxMem_simdStoreRegs sz rd k (vt + 1#5)]

private def ExecMemPreserved {V : Type} (m m' : Mem V) : Prop :=
  (∀ a, m'.perm a = m.perm a) ∧
  (∀ a, (m.perm a).x = true → m'.read8 a = m.read8 a)

private theorem execMemPreserved_refl {V : Type} (m : Mem V) : ExecMemPreserved m m :=
  ⟨fun _ => rfl, fun _ _ => rfl⟩

private theorem execMemPreserved_trans {V : Type} {m1 m2 m3 : Mem V}
    (h1 : ExecMemPreserved m1 m2) (h2 : ExecMemPreserved m2 m3) :
    ExecMemPreserved m1 m3 :=
  ⟨fun a => (h2.1 a).trans (h1.1 a),
   fun a hx => (h2.2 a (by rw [h1.1 a]; exact hx)).trans (h1.2 a hx)⟩

private theorem perm_write8_any {V : Type} [VmMeta V] (m : Mem V) (ea : BitVec 64) (v : BitVec 8)
    (a : BitVec 64) : (m.write8 ea v).perm a = m.perm a := by
  dsimp only [Mem.write8, Mem.perm]
  by_cases h : a = ea
  · subst h; simp only [↓reduceIte]
    cases m.cells a with
    | none => rfl
    | some p => rcases p with ⟨_ | ⟨_, _⟩, _⟩ <;> rfl
  · simp [h]

private theorem read8_write8_ne_any {V : Type} [VmMeta V] (m : Mem V) {ea a : BitVec 64}
    (v : BitVec 8) (hne : a ≠ ea) : (m.write8 ea v).read8 a = m.read8 a := by
  simp [Mem.write8, Mem.read8, hne]

private theorem allPerm_not_x_at {V : Type} {m : Mem V} {base : BitVec 64} :
    ∀ {n k : Nat}, k < n →
      m.allPerm (fun p => p.w && !p.x) base n = true →
      (m.perm (base + BitVec.ofNat 64 k)).x = false
  | 0, _, hk, _ => absurd hk (Nat.not_lt_zero _)
  | n + 1, 0, _, h => by
    simp only [Mem.allPerm, Bool.and_eq_true, Bool.not_eq_true'] at h
    simpa using h.1.2
  | n + 1, k + 1, hk, h => by
    simp only [Mem.allPerm, Bool.and_eq_true] at h
    have hrec := allPerm_not_x_at (m := m) (base := base + 1#64) (Nat.lt_of_succ_lt_succ hk) h.2
    have hadd : (base + 1#64) + BitVec.ofNat 64 k = base + BitVec.ofNat 64 (k + 1) := by
      rw [BitVec.add_assoc]; congr 1; bv_omega
    rwa [hadd] at hrec

private theorem canWrite_not_x_at {V : Type} {m : Mem V} {base : BitVec 64} {n k : Nat}
    (hk : k < n) (hcw : m.canWrite base n = true) :
    (m.perm (base + BitVec.ofNat 64 k)).x = false := by
  unfold Mem.canWrite at hcw
  exact allPerm_not_x_at hk hcw

private theorem execMemPreserved_write8_of_not_x {V : Type} [VmMeta V]
    {m : Mem V} {ea : BitVec 64} (val : BitVec 8) (hnx : (m.perm ea).x = false) :
    ExecMemPreserved m (m.write8 ea val) := by
  refine ⟨perm_write8_any m ea val, fun a hx => ?_⟩
  apply read8_write8_ne_any
  intro heq; subst heq; rw [hnx] at hx; cases hx

private theorem execMemPreserved_write8 {V : Type} [VmMeta V]
    {m0 m : Mem V} {ea : BitVec 64} {val : BitVec 8}
    (hm : ExecMemPreserved m0 m) (hnx : (m0.perm ea).x = false) :
    ExecMemPreserved m0 (m.write8 ea val) :=
  execMemPreserved_trans hm (execMemPreserved_write8_of_not_x val (by rw [hm.1 ea]; exact hnx))

private theorem execMemPreserved_write16 {V : Type} [VmMeta V]
    {m0 m : Mem V} {ea : BitVec 64} {val : BitVec 16}
    (hm : ExecMemPreserved m0 m) (hcw : m0.canWrite ea 2 = true) :
    ExecMemPreserved m0 (m.write16 ea val) := by
  unfold Mem.write16
  refine execMemPreserved_write8 (execMemPreserved_write8 hm ?_) ?_
  · simpa using canWrite_not_x_at (k := 0) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 1) (by decide) hcw

private theorem execMemPreserved_write32 {V : Type} [VmMeta V]
    {m0 m : Mem V} {ea : BitVec 64} {val : BitVec 32}
    (hm : ExecMemPreserved m0 m) (hcw : m0.canWrite ea 4 = true) :
    ExecMemPreserved m0 (m.write32 ea val) := by
  unfold Mem.write32
  refine execMemPreserved_write8 (execMemPreserved_write8
    (execMemPreserved_write8 (execMemPreserved_write8 hm ?_) ?_) ?_) ?_
  · simpa using canWrite_not_x_at (k := 0) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 1) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 2) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 3) (by decide) hcw

private theorem execMemPreserved_write64 {V : Type} [VmMeta V]
    {m0 m : Mem V} {ea : BitVec 64} {val : BitVec 64}
    (hm : ExecMemPreserved m0 m) (hcw : m0.canWrite ea 8 = true) :
    ExecMemPreserved m0 (m.write64 ea val) := by
  unfold Mem.write64
  refine execMemPreserved_write8 (execMemPreserved_write8 (execMemPreserved_write8
    (execMemPreserved_write8 (execMemPreserved_write8 (execMemPreserved_write8
      (execMemPreserved_write8 (execMemPreserved_write8 hm ?_) ?_) ?_) ?_) ?_) ?_) ?_) ?_
  · simpa using canWrite_not_x_at (k := 0) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 1) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 2) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 3) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 4) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 5) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 6) (by decide) hcw
  · simpa using canWrite_not_x_at (k := 7) (by decide) hcw

private theorem allPerm_split {V : Type} {m : Mem V} {p : Option Perm → Bool} :
    ∀ (a b : Nat) (ea : BitVec 64),
      m.allPerm p ea (a + b) = true →
      m.allPerm p ea a = true ∧ m.allPerm p (ea + BitVec.ofNat 64 a) b = true
  | 0, b, ea, h => ⟨rfl, by simpa using h⟩
  | a + 1, b, ea, h => by
    rw [Nat.succ_add] at h
    simp only [Mem.allPerm, Bool.and_eq_true] at h ⊢
    obtain ⟨ha, hb⟩ := allPerm_split a b (ea + 1#64) h.2
    refine ⟨⟨h.1, ha⟩, ?_⟩
    have hadd : (ea + 1#64) + BitVec.ofNat 64 a = ea + BitVec.ofNat 64 (a + 1) := by
      rw [BitVec.add_assoc]; congr 1; bv_omega
    rwa [hadd] at hb

private theorem canWrite_split {V : Type} {m : Mem V} {ea : BitVec 64} {a b : Nat}
    (hcw : m.canWrite ea (a + b) = true) :
    m.canWrite ea a = true ∧ m.canWrite (ea + BitVec.ofNat 64 a) b = true :=
  allPerm_split a b ea hcw

private theorem execMemPreserved_write128 {V : Type} [VmMeta V]
    {m0 m : Mem V} {ea : BitVec 64} {val : BitVec 128}
    (hm : ExecMemPreserved m0 m) (hcw : m0.canWrite ea 16 = true) :
    ExecMemPreserved m0 (m.write128 ea val) := by
  unfold Mem.write128
  obtain ⟨hcw1, hcw2⟩ := canWrite_split (a := 8) (b := 8) hcw
  exact execMemPreserved_write64 (execMemPreserved_write64 hm hcw1) hcw2

private theorem execMemPreserved_writeSized {V : Type} [VmMeta V]
    {m0 m : Mem V} {sz : MemWidth} {ea : BitVec 64} {val : BitVec 64}
    (hm : ExecMemPreserved m0 m) (hcw : m0.canWrite ea sz.bytes = true) :
    ExecMemPreserved m0 (m.writeSized sz ea val) := by
  cases sz with
  | B8 => exact execMemPreserved_write8 hm (by simpa using canWrite_not_x_at (k := 0) (by decide) hcw)
  | H16 => exact execMemPreserved_write16 hm hcw
  | W32 => exact execMemPreserved_write32 hm hcw
  | X64 => exact execMemPreserved_write64 hm hcw

private theorem execMemPreserved_writeSimdSized {V : Type} [VmMeta V]
    {m0 m : Mem V} {sz : SimdMemSize} {ea : BitVec 64} {val : BitVec 128}
    (hm : ExecMemPreserved m0 m) (hcw : m0.canWrite ea sz.bytes = true) :
    ExecMemPreserved m0 (m.writeSimdSized sz ea val) := by
  cases sz with
  | B8 => exact execMemPreserved_write8 hm (by simpa using canWrite_not_x_at (k := 0) (by decide) hcw)
  | H16 => exact execMemPreserved_write16 hm hcw
  | S32 => exact execMemPreserved_write32 hm hcw
  | D64 => exact execMemPreserved_write64 hm hcw
  | Q128 => exact execMemPreserved_write128 hm hcw

private theorem execMemPreserved_simdStoreRegs {V : Type} [VmMeta V]
    {m0 : Mem V} (sz : SimdMemSize) (rd : BitVec 5 → BitVec 128) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) {m : Mem V},
      ExecMemPreserved m0 m →
      m0.canWrite ea (k * sz.bytes) = true →
      ExecMemPreserved m0 (simdStoreRegs sz rd k vt ea m)
  | 0, _, _, _, hm, _ => hm
  | k + 1, vt, ea, m, hm, hcw => by
    rw [Nat.succ_mul, Nat.add_comm] at hcw
    obtain ⟨hcw1, hcw_rest⟩ := canWrite_split hcw
    exact execMemPreserved_simdStoreRegs sz rd k (vt + 1#5) (ea + BitVec.ofNat 64 sz.bytes)
      (execMemPreserved_writeSimdSized hm hcw1) hcw_rest

private theorem allPerm_of_perm_eq {V : Type} {m m' : Mem V}
    (hperm : ∀ a, m'.perm a = m.perm a) (p : Option Perm → Bool) :
    ∀ (n : Nat) (ea : BitVec 64), m'.allPerm p ea n = m.allPerm p ea n
  | 0, _ => rfl
  | n + 1, ea => by simp [Mem.allPerm, hperm ea, allPerm_of_perm_eq hperm p n (ea + 1#64)]

private theorem noSvcInMem_of_execMemPreserved {V : Type} {m m' : Mem V}
    (hns : NoSvcInMem m) (hp : ExecMemPreserved m m') : NoSvcInMem m' := by
  intro pc halign hexec
  have hexec0 : m.canExec pc 4 = true := by
    unfold Mem.canExec at hexec ⊢
    rwa [allPerm_of_perm_eq hp.1 _ 4 pc] at hexec
  have hr32 : m'.read32 pc = m.read32 pc := by
    simp only [Mem.allPerm, Mem.canExec, Bool.and_eq_true] at hexec0
    have hx0 : (m.perm (pc + 0#64)).x = true := by simpa using hexec0.1
    have hx1 : (m.perm (pc + 1#64)).x = true := by simpa using hexec0.2.1
    have hx2 : (m.perm (pc + 2#64)).x = true := by simpa [BitVec.add_assoc] using hexec0.2.2.1
    have hx3 : (m.perm (pc + 3#64)).x = true := by simpa [BitVec.add_assoc] using hexec0.2.2.2.1
    simp only [Mem.read32, hp.2 _ hx0, hp.2 _ hx1, hp.2 _ hx2, hp.2 _ hx3]
  rw [hr32]
  exact hns pc halign hexec0

@[simp] private theorem toLinuxState_regs {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).regs = s.regs := rfl
@[simp] private theorem toLinuxState_vregs {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).vregs = s.vregs := rfl
@[simp] private theorem toLinuxState_sp {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).sp = s.sp := rfl
@[simp] private theorem toLinuxState_pc {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).pc = s.pc := rfl
@[simp] private theorem toLinuxState_pstate {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).pstate = s.pstate := rfl
@[simp] private theorem toLinuxState_mem {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).mem = toLinuxMem s.mem := rfl
@[simp] private theorem toLinuxState_tpidrEl0 {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).tpidrEl0 = s.tpidrEl0 := rfl
@[simp] private theorem toLinuxState_fpsr {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).fpsr = s.fpsr := rfl
@[simp] private theorem toLinuxState_dit {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).dit = s.dit := rfl
@[simp] private theorem toLinuxState_exclFails {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).exclFails = s.exclFails := rfl
@[simp] private theorem toLinuxState_status {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).status = s.status := rfl
@[simp] private theorem toLinuxState_symtab {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).symtab = s.symtab := rfl
@[simp] private theorem toLinuxState_machineRegs {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    MachineRegs.ofState (toLinuxState s) = MachineRegs.ofState s := rfl

@[simp] private theorem toLinuxState_readReg64 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (r : Reg) : (toLinuxState s).readReg64 r = s.readReg64 r := by
  cases r <;> rfl
@[simp] private theorem toLinuxState_readReg32 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (r : Reg) : (toLinuxState s).readReg32 r = s.readReg32 r := by
  simp [CpuState.readReg32]
@[simp] private theorem toLinuxState_readReg {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (w : Width) (r : Reg) : (toLinuxState s).readReg w r = s.readReg w r := by
  cases w <;> simp [CpuState.readReg]
@[simp] private theorem toLinuxState_readVReg128 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (i : BitVec 5) : (toLinuxState s).readVReg128 i = s.readVReg128 i := rfl
@[simp] private theorem toLinuxState_readVReg64 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (i : BitVec 5) : (toLinuxState s).readVReg64 i = s.readVReg64 i := rfl
@[simp] private theorem toLinuxState_readVReg32 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (i : BitVec 5) : (toLinuxState s).readVReg32 i = s.readVReg32 i := rfl
@[simp] private theorem toLinuxState_exclWillFail {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) : (toLinuxState s).exclWillFail = s.exclWillFail := rfl
@[simp] private theorem toLinuxState_checkRegSPAligned {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (r : Reg) : checkRegSPAligned (toLinuxState s) r = checkRegSPAligned s r := by
  cases r <;> rfl
@[simp] private theorem toLinuxState_checkAddrSPAligned {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (a : AddrMode) :
    checkAddrSPAligned (toLinuxState s) a = checkAddrSPAligned s a := by
  simp [checkAddrSPAligned]
@[simp] private theorem toLinuxState_evalAddrMode {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (a : AddrMode) :
    evalAddrMode (toLinuxState s) a = evalAddrMode s a := by
  cases a <;> simp [evalAddrMode]

private theorem toLinuxState_writeReg64 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (r : Reg) (v : BitVec 64) :
    (toLinuxState s).writeReg64 r v = toLinuxState (s.writeReg64 r v) := by
  cases r with
  | gpr idx => dsimp only [CpuState.writeReg64]; split <;> rfl
  | sp | xzr => rfl
private theorem toLinuxState_writeReg32 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (r : Reg) (v : BitVec 32) :
    (toLinuxState s).writeReg32 r v = toLinuxState (s.writeReg32 r v) := by
  simp only [CpuState.writeReg32, toLinuxState_writeReg64]
private theorem toLinuxState_writeReg {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (w : Width) (r : Reg) (v : BitVec 64) :
    (toLinuxState s).writeReg w r v = toLinuxState (s.writeReg w r v) := by
  cases w
  · exact toLinuxState_writeReg32 s r _
  · exact toLinuxState_writeReg64 s r v
private theorem toLinuxState_writeVReg128 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (i : BitVec 5) (v : BitVec 128) :
    (toLinuxState s).writeVReg128 i v = toLinuxState (s.writeVReg128 i v) := rfl
private theorem toLinuxState_writeVReg64 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (i : BitVec 5) (v : BitVec 64) :
    (toLinuxState s).writeVReg64 i v = toLinuxState (s.writeVReg64 i v) := rfl
private theorem toLinuxState_writeVReg32 {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (i : BitVec 5) (v : BitVec 32) :
    (toLinuxState s).writeVReg32 i v = toLinuxState (s.writeVReg32 i v) := rfl
private theorem toLinuxState_advancePC {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).advancePC = toLinuxState s.advancePC := rfl
private theorem toLinuxState_setPC {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (pc : BitVec 64) :
    (toLinuxState s).setPC pc = toLinuxState (s.setPC pc) := rfl
private theorem toLinuxState_setPState {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (ps : PState) :
    (toLinuxState s).setPState ps = toLinuxState (s.setPState ps) := rfl
private theorem toLinuxState_setFpsr {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (f : BitVec 32) :
    (toLinuxState s).setFpsr f = toLinuxState (s.setFpsr f) := rfl
private theorem toLinuxState_orFpsr {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (f : BitVec 32) :
    (toLinuxState s).orFpsr f = toLinuxState (s.orFpsr f) := rfl
private theorem toLinuxState_setDit {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (d : Bool) :
    (toLinuxState s).setDit d = toLinuxState (s.setDit d) := rfl
private theorem toLinuxState_setStatus {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (st : ExecStatus) :
    (toLinuxState s).setStatus st = toLinuxState (s.setStatus st) := rfl
private theorem toLinuxState_stepExclOracle {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    (toLinuxState s).stepExclOracle = toLinuxState s.stepExclOracle := rfl
private theorem toLinuxState_setMem {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (m : Mem VmExt) :
    (toLinuxState s).setMem (toLinuxMem m) = toLinuxState (s.setMem m) := rfl
private theorem toLinuxState_noSyscalls {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    noSyscalls (toLinuxState s) = toLinuxState (noSyscalls s) := rfl
private theorem toLinuxState_applySimdResult {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (rd : BitVec 5) (r : Except String (BitVec 128)) :
    applySimdResult (toLinuxState s) rd r = toLinuxState (applySimdResult s rd r) := by
  cases r <;> rfl
private theorem toLinuxState_applySimdSatResult {OsExt VmExt : Type} [VmMeta VmExt]
    (s : CpuState OsExt VmExt) (rd : BitVec 5) (r : Except String (BitVec 128)) (f : Option (BitVec 32)) :
    applySimdSatResult (toLinuxState s) rd r f = toLinuxState (applySimdSatResult s rd r f) := by
  cases r <;> cases f <;> rfl
private theorem toLinuxState_simdLoadRegs {OsExt VmExt : Type} [VmMeta VmExt]
    (sz : SimdMemSize) (m : Mem VmExt) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (s : CpuState OsExt VmExt),
      simdLoadRegs sz (toLinuxMem m) k vt ea (toLinuxState s) =
        toLinuxState (simdLoadRegs sz m k vt ea s)
  | 0, _, _, _ => rfl
  | k + 1, vt, ea, s => by
    simp [simdLoadRegs, toLinuxState_writeVReg128,
      toLinuxState_simdLoadRegs sz m k (vt + 1#5) (ea + BitVec.ofNat 64 sz.bytes)]

private def CoreInstRel {OsExt VmExt : Type} [VmMeta VmExt]
    (m0 : Mem VmExt) (os0 : OsExt) (s' : CpuState OsExt VmExt) (s_lin' : State) : Prop :=
  s_lin' = toLinuxState s' ∧ ExecMemPreserved m0 s'.mem ∧ s'.os = os0

private theorem coreInstRel_refl {OsExt VmExt : Type} [VmMeta VmExt] (s : CpuState OsExt VmExt) :
    CoreInstRel s.mem s.os s (toLinuxState s) :=
  ⟨rfl, execMemPreserved_refl s.mem, rfl⟩

private theorem coreInstRel_ite {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {c : Prop} [Decidable c] {a b : CpuState OsExt VmExt} {a' b' : State}
    (ht : c → CoreInstRel m0 os0 a a') (hf : ¬ c → CoreInstRel m0 os0 b b') :
    CoreInstRel m0 os0 (if c then a else b) (if c then a' else b') := by
  by_cases hc : c
  · simp only [hc, ↓reduceIte]; exact ht hc
  · simp only [hc, ↓reduceIte]; exact hf hc

private theorem coreInstRel_writeReg64 {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (r : Reg) (v : BitVec 64)
    (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.writeReg64 r v) (s_lin.writeReg64 r v) :=
  ⟨by rw [h.1, toLinuxState_writeReg64], h.2.1, h.2.2⟩

private theorem of_not_not_true {b : Bool} (h : ¬((!b) = true)) : b = true := by
  cases b <;> simp at h ⊢

private theorem of_not_nand_true {b1 b2 : Bool} (h : ¬((!(b1 && b2)) = true)) :
    b1 = true ∧ b2 = true := by
  cases b1 <;> cases b2 <;> simp at h ⊢

private theorem canWrite_two_mul {V : Type} {m : Mem V} {ea : BitVec 64} {n : Nat}
    (hcw : m.canWrite ea (2 * n) = true) :
    m.canWrite ea n = true ∧ m.canWrite (ea + BitVec.ofNat 64 n) n = true := by
  have heq : 2 * n = n + n := Nat.two_mul n
  rw [heq] at hcw
  exact canWrite_split hcw

private theorem coreInstRel_writeReg32 {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (r : Reg) (v : BitVec 32)
    (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.writeReg32 r v) (s_lin.writeReg32 r v) :=
  coreInstRel_writeReg64 r _ h

private theorem coreInstRel_writeReg {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (w : Width) (r : Reg) (v : BitVec 64)
    (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.writeReg w r v) (s_lin.writeReg w r v) := by
  cases w
  · exact coreInstRel_writeReg32 r _ h
  · exact coreInstRel_writeReg64 r v h

private theorem coreInstRel_writeVReg128 {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (i : BitVec 5) (v : BitVec 128)
    (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.writeVReg128 i v) (s_lin.writeVReg128 i v) :=
  ⟨by rw [h.1, toLinuxState_writeVReg128], h.2.1, h.2.2⟩

private theorem coreInstRel_writeVReg64 {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (i : BitVec 5) (v : BitVec 64)
    (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.writeVReg64 i v) (s_lin.writeVReg64 i v) :=
  ⟨by rw [h.1, toLinuxState_writeVReg64], h.2.1, h.2.2⟩

private theorem coreInstRel_writeVReg32 {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (i : BitVec 5) (v : BitVec 32)
    (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.writeVReg32 i v) (s_lin.writeVReg32 i v) :=
  ⟨by rw [h.1, toLinuxState_writeVReg32], h.2.1, h.2.2⟩

private theorem coreInstRel_advancePC {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 s.advancePC s_lin.advancePC :=
  ⟨by rw [h.1, toLinuxState_advancePC], h.2.1, h.2.2⟩

private theorem coreInstRel_setPC {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (pc : BitVec 64) (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.setPC pc) (s_lin.setPC pc) :=
  ⟨by rw [h.1, toLinuxState_setPC], h.2.1, h.2.2⟩

private theorem coreInstRel_setPState {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (ps : PState) (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.setPState ps) (s_lin.setPState ps) :=
  ⟨by rw [h.1, toLinuxState_setPState], h.2.1, h.2.2⟩

private theorem coreInstRel_setFpsr {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (f : BitVec 32) (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.setFpsr f) (s_lin.setFpsr f) :=
  ⟨by rw [h.1, toLinuxState_setFpsr], h.2.1, h.2.2⟩

private theorem coreInstRel_orFpsr {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (f : BitVec 32) (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.orFpsr f) (s_lin.orFpsr f) :=
  ⟨by rw [h.1, toLinuxState_orFpsr], h.2.1, h.2.2⟩

private theorem coreInstRel_setDit {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (d : Bool) (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.setDit d) (s_lin.setDit d) :=
  ⟨by rw [h.1, toLinuxState_setDit], h.2.1, h.2.2⟩

private theorem coreInstRel_setStatus {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (st : ExecStatus) (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (s.setStatus st) (s_lin.setStatus st) :=
  ⟨by rw [h.1, toLinuxState_setStatus], h.2.1, h.2.2⟩

private theorem coreInstRel_stepExclOracle {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 s.stepExclOracle s_lin.stepExclOracle :=
  ⟨by rw [h.1, toLinuxState_stepExclOracle], h.2.1, h.2.2⟩

private theorem coreInstRel_applySimdResult {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (rd : BitVec 5) (r : Except String (BitVec 128))
    (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (applySimdResult s rd r) (applySimdResult s_lin rd r) := by
  cases r
  · exact coreInstRel_setStatus _ h
  · exact coreInstRel_advancePC (coreInstRel_writeVReg128 rd _ h)

private theorem coreInstRel_applySimdSatResult {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} (rd : BitVec 5) (r : Except String (BitVec 128))
    (f : Option (BitVec 32)) (h : CoreInstRel m0 os0 s s_lin) :
    CoreInstRel m0 os0 (applySimdSatResult s rd r f) (applySimdSatResult s_lin rd r f) := by
  cases r with
  | error _ => exact coreInstRel_setStatus _ h
  | ok _ =>
    cases f with
    | none => exact coreInstRel_advancePC (coreInstRel_writeVReg128 rd _ h)
    | some fl => exact coreInstRel_advancePC (coreInstRel_orFpsr fl (coreInstRel_writeVReg128 rd _ h))

private theorem coreInstRel_simdLoadRegs {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    (sz : SimdMemSize) (m : Mem VmExt) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) {s : CpuState OsExt VmExt} {s_lin : State},
      CoreInstRel m0 os0 s s_lin →
      CoreInstRel m0 os0 (simdLoadRegs sz m k vt ea s) (simdLoadRegs sz (toLinuxMem m) k vt ea s_lin)
  | 0, _, _, _, _, h => h
  | k + 1, vt, ea, _, _, h => by
    simp only [simdLoadRegs, toLinuxMem_readSimdSized]
    exact coreInstRel_simdLoadRegs sz m k (vt + 1#5) (ea + BitVec.ofNat 64 sz.bytes)
      (coreInstRel_writeVReg128 vt _ h)

private theorem coreInstRel_setMem {OsExt VmExt : Type} [VmMeta VmExt] {m0 : Mem VmExt} {os0 : OsExt}
    {s : CpuState OsExt VmExt} {s_lin : State} {m' : Mem VmExt} {m_lin' : Memory}
    (hs : CoreInstRel m0 os0 s s_lin) (hm_eq : m_lin' = toLinuxMem m')
    (hm_pres : ExecMemPreserved m0 m') :
    CoreInstRel m0 os0 (s.setMem m') (s_lin.setMem m_lin') :=
  ⟨by rw [hs.1, hm_eq, toLinuxState_setMem], hm_pres, hs.2.2⟩

private theorem execInstWithSvc_eq_noSyscalls_of_ne_svc_core {OsExt VmExt : Type} [VmMeta VmExt]
    (svc : CpuState OsExt VmExt → CpuState OsExt VmExt) (inst : Instr)
    (hne : inst ≠ .system false 0#16) (s : CpuState OsExt VmExt) :
    execInstWithSvc svc inst s = execInstWithSvc noSyscalls inst s := by
  cases inst with
  | system isHalt imm =>
    dsimp only [execInstWithSvc]
    cases isHalt
    · simp only [Bool.false_eq_true, ↓reduceIte]
      have himm : (imm == 0#16) = false := beq_false_of_ne fun h => hne (h ▸ rfl)
      simp [himm]
    · rfl
  | _ => rfl

private theorem coreInstRel_execLdp {OsExt VmExt : Type} [VmMeta VmExt]
    (w : Width) (signed : Bool) (rt1 rt2 : Reg) (addr : AddrMode)
    (s : CpuState OsExt VmExt) :
    CoreInstRel s.mem s.os (execLdp w signed rt1 rt2 addr s)
      (execLdp w signed rt1 rt2 addr (toLinuxState s)) := by
  have hrefl := coreInstRel_refl s
  dsimp only [execLdp]
  simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
    toLinuxMem_canRead, toLinuxMem_readSized]
  apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
  intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
  intro _
  cases (evalAddrMode s addr).2 with
  | none =>
    exact coreInstRel_advancePC (coreInstRel_writeReg _ rt2 _ (coreInstRel_writeReg _ rt1 _ hrefl))
  | some p =>
    rcases p with ⟨base, newBase⟩
    exact coreInstRel_advancePC (coreInstRel_writeReg _ rt2 _
      (coreInstRel_writeReg _ rt1 _ (coreInstRel_writeReg64 base newBase hrefl)))

private theorem coreInstRel_execStp {OsExt VmExt : Type} [LawfulVmMeta VmExt]
    (w : Width) (rt1 rt2 : Reg) (addr : AddrMode) (s : CpuState OsExt VmExt) :
    CoreInstRel s.mem s.os (execStp w rt1 rt2 addr s)
      (execStp w rt1 rt2 addr (toLinuxState s)) := by
  have hrefl := coreInstRel_refl s
  cases w <;> {
    dsimp only [execStp]
    simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
      toLinuxMem_canWrite, toLinuxState_readReg64]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw
    have hcw_both := of_not_nand_true hcw_raw
    cases (evalAddrMode s addr).2 with
    | none =>
      exact coreInstRel_advancePC (coreInstRel_setMem hrefl
        (by rw [toLinuxMem_writeSized, toLinuxMem_writeSized])
        (execMemPreserved_writeSized (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw_both.1) hcw_both.2))
    | some p =>
      rcases p with ⟨base, newBase⟩
      exact coreInstRel_advancePC (coreInstRel_writeReg64 base newBase (coreInstRel_setMem hrefl
        (by rw [toLinuxMem_writeSized, toLinuxMem_writeSized])
        (execMemPreserved_writeSized (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw_both.1) hcw_both.2)))
  }

private def isMemOrAtomicInst : Instr → Bool
  | .ldr .. | .str .. | .ldp .. | .stp .. | .ldnp .. | .stnp ..
  | .ldpSimd .. | .stpSimd .. | .ldrSimd .. | .strSimd .. | .stnpSimd ..
  | .st1SinglePost .. | .simdLdSt1Single .. | .simdLdSt1Multi .. | .simdLdStMulti ..
  | .dcZva .. | .ldarStlr .. | .ldxr .. | .stxr .. | .ldxp .. | .stxp ..
  | .cas .. | .casp .. | .atomicRmw .. | .ldapurStlur .. => true
  | _ => false

private theorem coreInstRel_execInst_mem_atomics {OsExt VmExt : Type} [LawfulVmMeta VmExt]
    (inst : Instr) (s : CpuState OsExt VmExt)
    (hkind : isMemOrAtomicInst inst = true) :
    CoreInstRel s.mem s.os
      (execInstWithSvc noSyscalls inst s)
      (execInstWithSvc noSyscalls inst (toLinuxState s)) := by
  have hrefl := coreInstRel_refl s
  cases inst with
  | ldr w sz signed rt addr =>
    dsimp only [execInstWithSvc, execLdr]
    simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    cases (evalAddrMode s addr).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeReg w rt _ hrefl)
    | some p =>
      rcases p with ⟨base, newBase⟩
      exact coreInstRel_advancePC (coreInstRel_writeReg w rt _ (coreInstRel_writeReg64 base newBase hrefl))
  | str sz rt addr =>
    dsimp only [execInstWithSvc, execStr]
    simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
      toLinuxMem_canWrite, toLinuxState_readReg64]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := of_not_not_true hcw_raw
    cases (evalAddrMode s addr).2 with
    | none =>
      exact coreInstRel_advancePC (coreInstRel_setMem hrefl (toLinuxMem_writeSized s.mem _ _ _).symm
        (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw))
    | some p =>
      rcases p with ⟨base, newBase⟩
      exact coreInstRel_advancePC (coreInstRel_writeReg64 base newBase
        (coreInstRel_setMem hrefl (toLinuxMem_writeSized s.mem _ _ _).symm
          (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw)))
  | ldp w signed rt1 rt2 addr => exact coreInstRel_execLdp w signed rt1 rt2 addr s
  | stp w rt1 rt2 addr => exact coreInstRel_execStp w rt1 rt2 addr s
  | ldnp sz rn rt rt2 offset => exact coreInstRel_execLdp _ false rt rt2 (.Offset rn offset) s
  | stnp sz rn rt rt2 offset => exact coreInstRel_execStp _ rt rt2 (.Offset rn offset) s
  | ldpSimd sz vt1 vt2 addr =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_readSimdSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    cases (evalAddrMode s addr).2 with
    | none =>
      exact coreInstRel_advancePC (coreInstRel_writeVReg128 vt2 _ (coreInstRel_writeVReg128 vt1 _ hrefl))
    | some p =>
      rcases p with ⟨base, newBase⟩
      exact coreInstRel_advancePC (coreInstRel_writeVReg128 vt2 _
        (coreInstRel_writeVReg128 vt1 _ (coreInstRel_writeReg64 base newBase hrefl)))
  | stpSimd sz vt1 vt2 addr =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
      toLinuxMem_canWrite, toLinuxState_readVReg128]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := of_not_nand_true hcw_raw
    cases (evalAddrMode s addr).2 with
    | none =>
      exact coreInstRel_advancePC (coreInstRel_setMem hrefl
        (by rw [toLinuxMem_writeSimdSized, toLinuxMem_writeSimdSized])
        (execMemPreserved_writeSimdSized (execMemPreserved_writeSimdSized (execMemPreserved_refl s.mem) hcw.1) hcw.2))
    | some p =>
      rcases p with ⟨base, newBase⟩
      exact coreInstRel_advancePC (coreInstRel_writeReg64 base newBase (coreInstRel_setMem hrefl
        (by rw [toLinuxMem_writeSimdSized, toLinuxMem_writeSimdSized])
        (execMemPreserved_writeSimdSized (execMemPreserved_writeSimdSized (execMemPreserved_refl s.mem) hcw.1) hcw.2)))
  | ldrSimd sz vt addr =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_readSimdSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    cases (evalAddrMode s addr).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeVReg128 vt _ hrefl)
    | some p =>
      rcases p with ⟨base, newBase⟩
      exact coreInstRel_advancePC (coreInstRel_writeVReg128 vt _ (coreInstRel_writeReg64 base newBase hrefl))
  | strSimd sz vt addr =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkAddrSPAligned, toLinuxState_evalAddrMode, toLinuxState_mem,
      toLinuxMem_canWrite, toLinuxState_readVReg128]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := of_not_not_true hcw_raw
    cases (evalAddrMode s addr).2 with
    | none =>
      exact coreInstRel_advancePC (coreInstRel_setMem hrefl (toLinuxMem_writeSimdSized s.mem _ _ _).symm
        (execMemPreserved_writeSimdSized (execMemPreserved_refl s.mem) hcw))
    | some p =>
      rcases p with ⟨base, newBase⟩
      exact coreInstRel_advancePC (coreInstRel_writeReg64 base newBase
        (coreInstRel_setMem hrefl (toLinuxMem_writeSimdSized s.mem _ _ _).symm
          (execMemPreserved_writeSimdSized (execMemPreserved_refl s.mem) hcw)))
  | stnpSimd sz vt1 vt2 rn offset =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_readVReg128,
      toLinuxState_mem, toLinuxMem_canWrite]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := of_not_nand_true hcw_raw
    exact coreInstRel_advancePC (coreInstRel_setMem hrefl
      (by rw [toLinuxMem_writeSimdSized, toLinuxMem_writeSimdSized])
      (execMemPreserved_writeSimdSized (execMemPreserved_writeSimdSized (execMemPreserved_refl s.mem) hcw.1) hcw.2))
  | st1SinglePost q rm opcode sBit size rn vt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_readVReg128,
      toLinuxState_mem, toLinuxMem_canWrite]
    apply coreInstRel_ite; · intro _; exact ⟨rfl, execMemPreserved_refl s.mem, rfl⟩
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := of_not_not_true hcw_raw
    by_cases h0 : opcode.extractLsb' 1 2 == 0#2
    · simp only [h0, ↓reduceIte] at hcw ⊢
      exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ (coreInstRel_setMem hrefl
        (toLinuxMem_write8 s.mem _ _).symm
        (execMemPreserved_write8 (execMemPreserved_refl s.mem) (by simpa using canWrite_not_x_at (k := 0) (by decide) hcw))))
    · simp only [h0, Bool.false_eq_true, ↓reduceIte] at hcw ⊢
      by_cases h1 : opcode.extractLsb' 1 2 == 1#2
      · simp only [h1, ↓reduceIte] at hcw ⊢
        exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ (coreInstRel_setMem hrefl
          (toLinuxMem_write16 s.mem _ _).symm
          (execMemPreserved_write16 (execMemPreserved_refl s.mem) hcw)))
      · simp only [h1, Bool.false_eq_true, ↓reduceIte] at hcw ⊢
        by_cases h2 : size.extractLsb' 0 1 == 0#1
        · simp only [h2, ↓reduceIte] at hcw ⊢
          exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ (coreInstRel_setMem hrefl
            (toLinuxMem_write32 s.mem _ _).symm
            (execMemPreserved_write32 (execMemPreserved_refl s.mem) hcw)))
        · simp only [h2, Bool.false_eq_true, ↓reduceIte] at hcw ⊢
          exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ (coreInstRel_setMem hrefl
            (toLinuxMem_write64 s.mem _ _).symm
            (execMemPreserved_write64 (execMemPreserved_refl s.mem) hcw)))
  | simdLdSt1Single isLoad q postIdx rm opcode sBit size rn vt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_readVReg128,
      toLinuxState_mem, toLinuxMem_canRead, toLinuxMem_canWrite, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact ⟨rfl, execMemPreserved_refl s.mem, rfl⟩
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro hcw_raw; have hcw := of_not_not_true hcw_raw
      cases postIdx
      · exact coreInstRel_advancePC (coreInstRel_setMem hrefl (toLinuxMem_writeSized s.mem _ _ _).symm
          (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw))
      · exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _
          (coreInstRel_setMem hrefl (toLinuxMem_writeSized s.mem _ _ _).symm
            (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw)))
    · simp only [↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro _
      cases postIdx
      · exact coreInstRel_advancePC (coreInstRel_writeVReg128 vt _ hrefl)
      · exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ (coreInstRel_writeVReg128 vt _ hrefl))
  | simdLdSt1Multi isLoad q _ nregs rn postIdx rm vt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64,
      toLinuxState_mem, toLinuxMem_canRead, toLinuxMem_canWrite]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro hcw_raw; have hcw := of_not_not_true hcw_raw
      have hr_eq : (toLinuxState s).readVReg128 = s.readVReg128 := rfl
      rw [hr_eq]
      cases postIdx
      · exact coreInstRel_advancePC (coreInstRel_setMem hrefl
          (toLinuxMem_simdStoreRegs (SimdMemSize.ofQ q) s.readVReg128 nregs vt (s.readReg64 rn) s.mem).symm
          (execMemPreserved_simdStoreRegs (SimdMemSize.ofQ q) s.readVReg128 nregs vt (s.readReg64 rn)
            (execMemPreserved_refl s.mem) hcw))
      · exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ (coreInstRel_setMem hrefl
          (toLinuxMem_simdStoreRegs (SimdMemSize.ofQ q) s.readVReg128 nregs vt (s.readReg64 rn) s.mem).symm
          (execMemPreserved_simdStoreRegs (SimdMemSize.ofQ q) s.readVReg128 nregs vt (s.readReg64 rn)
            (execMemPreserved_refl s.mem) hcw)))
    · simp only [↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro _
      have hld := coreInstRel_simdLoadRegs (SimdMemSize.ofQ q) s.mem nregs vt (s.readReg64 rn) hrefl
      cases postIdx
      · exact coreInstRel_advancePC hld
      · exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ hld)
  | simdLdStMulti isLoad q size selem rn postIdx rm vt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64,
      toLinuxState_mem, toLinuxMem_canRead, toLinuxMem_canWrite, toLinuxMem_readSimdSized]
    apply coreInstRel_ite; · intro _; exact ⟨rfl, execMemPreserved_refl s.mem, rfl⟩
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro hcw_raw; have hcw := of_not_not_true hcw_raw
      have hr_eq : (toLinuxState s).readVReg128 = s.readVReg128 := rfl
      rw [hr_eq]
      cases postIdx
      · exact coreInstRel_advancePC (coreInstRel_setMem hrefl
          (toLinuxMem_simdStoreRegs (SimdMemSize.ofQ q) _ selem vt (s.readReg64 rn) s.mem).symm
          (execMemPreserved_simdStoreRegs (SimdMemSize.ofQ q) _ selem vt (s.readReg64 rn)
            (execMemPreserved_refl s.mem) hcw))
      · exact coreInstRel_advancePC (coreInstRel_writeReg64 rn _ (coreInstRel_setMem hrefl
          (toLinuxMem_simdStoreRegs (SimdMemSize.ofQ q) _ selem vt (s.readReg64 rn) s.mem).symm
          (execMemPreserved_simdStoreRegs (SimdMemSize.ofQ q) _ selem vt (s.readReg64 rn)
            (execMemPreserved_refl s.mem) hcw)))
    · simp only [↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro _
      by_cases h3 : selem >= 3 <;> simp only [h3, ↓reduceIte] <;>
        by_cases h4 : selem >= 4 <;> simp only [h4, ↓reduceIte] <;>
        cases postIdx <;>
        repeat (first
          | apply coreInstRel_advancePC
          | apply coreInstRel_writeReg64
          | apply coreInstRel_writeVReg128
          | exact hrefl)
  | dcZva rt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_readReg64, toLinuxState_mem, toLinuxMem_canWrite]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := of_not_not_true hcw_raw
    exact coreInstRel_advancePC (coreInstRel_setMem hrefl
      (toLinuxMem_simdStoreRegs .Q128 (fun _ => 0#128) 4 0#5 _ s.mem).symm
      (execMemPreserved_simdStoreRegs .Q128 (fun _ => 0#128) 4 0#5 _
        (execMemPreserved_refl s.mem) hcw))
  | ldarStlr sz isLoad rn rt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_canWrite, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro hcw_raw; have hcw := of_not_not_true hcw_raw
      exact coreInstRel_advancePC (coreInstRel_setMem hrefl
        (toLinuxMem_writeSized s.mem _ _ _).symm
        (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw))
    · simp only [↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro _
      exact coreInstRel_advancePC (coreInstRel_writeReg _ rt _ hrefl)
  | ldxr sz _ rn rt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    exact coreInstRel_advancePC (coreInstRel_writeReg _ rt _ hrefl)
  | stxr sz _ rs rn rt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canWrite, toLinuxState_exclWillFail]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := of_not_not_true hcw_raw
    apply coreInstRel_ite
    · intro _; exact coreInstRel_advancePC (coreInstRel_writeReg .W32 rs 1#64 (coreInstRel_stepExclOracle hrefl))
    · intro _
      exact coreInstRel_advancePC (coreInstRel_writeReg .W32 rs 0#64
        (coreInstRel_setMem (coreInstRel_stepExclOracle hrefl)
          (toLinuxMem_writeSized s.mem _ _ _).symm
          (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw)))
  | ldxp sz _ rn rt rt2 =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    exact coreInstRel_advancePC (coreInstRel_writeReg _ rt2 _ (coreInstRel_writeReg _ rt _ hrefl))
  | stxp sz _ rs rn rt rt2 =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canWrite, toLinuxState_exclWillFail]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; obtain ⟨hcw1, hcw2⟩ := canWrite_two_mul (of_not_not_true hcw_raw)
    apply coreInstRel_ite
    · intro _; exact coreInstRel_advancePC (coreInstRel_writeReg .W32 rs 1#64 (coreInstRel_stepExclOracle hrefl))
    · intro _
      exact coreInstRel_advancePC (coreInstRel_writeReg .W32 rs 0#64
        (coreInstRel_setMem (coreInstRel_stepExclOracle hrefl)
          (by rw [toLinuxMem_writeSized, toLinuxMem_writeSized])
          (execMemPreserved_writeSized (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw1) hcw2)))
  | cas sz _ _ rs rn rt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_canWrite, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := (of_not_nand_true hcw_raw).2
    refine coreInstRel_advancePC (coreInstRel_writeReg _ rs _ ?_)
    apply coreInstRel_ite
    · intro _
      exact coreInstRel_setMem hrefl (toLinuxMem_writeSized s.mem _ _ _).symm
        (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw)
    · intro _; exact hrefl
  | casp sz _ _ rs rs2 rn rt rt2 =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_readReg,
      toLinuxState_mem, toLinuxMem_canRead, toLinuxMem_canWrite, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; obtain ⟨hcw1, hcw2⟩ := canWrite_two_mul (of_not_nand_true hcw_raw).2
    refine coreInstRel_advancePC (coreInstRel_writeReg _ rs2 _ (coreInstRel_writeReg _ rs _ ?_))
    apply coreInstRel_ite
    · intro _
      exact coreInstRel_setMem hrefl
        (by rw [toLinuxMem_writeSized, toLinuxMem_writeSized])
        (execMemPreserved_writeSized (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw1) hcw2)
    · intro _; exact hrefl
  | atomicRmw op sz _ _ rs rn rt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_canWrite, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro hcw_raw; have hcw := (of_not_nand_true hcw_raw).2
    exact coreInstRel_advancePC (coreInstRel_writeReg _ rt _
      (coreInstRel_setMem hrefl (toLinuxMem_writeSized s.mem _ _ _).symm
        (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw)))
  | ldapurStlur sz opc rn rt offset =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_checkRegSPAligned, toLinuxState_readReg64, toLinuxState_mem,
      toLinuxMem_canRead, toLinuxMem_canWrite, toLinuxMem_readSized]
    apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
    intro _
    by_cases h0 : opc == 0#2
    · simp only [h0, ↓reduceIte]
      apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro _; apply coreInstRel_ite; · intro _; exact coreInstRel_setStatus _ hrefl
      intro hcw_raw; have hcw := of_not_not_true hcw_raw
      exact coreInstRel_advancePC (coreInstRel_setMem hrefl
        (toLinuxMem_writeSized s.mem _ _ _).symm
        (execMemPreserved_writeSized (execMemPreserved_refl s.mem) hcw))
    · simp only [h0, Bool.false_eq_true, ↓reduceIte]
      repeat (first
        | (apply coreInstRel_ite <;> intro _)
        | exact coreInstRel_advancePC (coreInstRel_writeReg _ _ _ hrefl)
        | exact coreInstRel_setStatus _ hrefl
        | exact hrefl)
  | _ => cases hkind

private theorem coreInstRel_execInst_noSyscalls {OsExt VmExt : Type} [LawfulVmMeta VmExt]
    (inst : Instr) (s : CpuState OsExt VmExt) :
    CoreInstRel s.mem s.os
      (execInstWithSvc noSyscalls inst s)
      (execInstWithSvc noSyscalls inst (toLinuxState s)) := by
  cases hm : isMemOrAtomicInst inst
  case true => exact coreInstRel_execInst_mem_atomics inst s hm
  case false =>
  have hrefl := coreInstRel_refl s
  cases inst with
  | addSubImm w op rd rn imm12 shift12 =>
    dsimp only [execInstWithSvc, execAddSubImm]
    simp only [toLinuxState_readReg]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeReg w rd _ hrefl)
    | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps (coreInstRel_writeReg w rd _ hrefl))
  | addSubExt w op rd rn rm ext amount =>
    dsimp only [execInstWithSvc, execAddSubExt]
    simp only [toLinuxState_readReg, toLinuxState_readReg64]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeReg w rd _ hrefl)
    | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps (coreInstRel_writeReg w rd _ hrefl))
  | addSubShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execAddSubShift]
    simp only [toLinuxState_readReg]
    cases (evalAddSub w op (s.readReg w rn) _ none).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeReg w rd _ hrefl)
    | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps (coreInstRel_writeReg w rd _ hrefl))
  | addSubCarry w op rd rn rm =>
    dsimp only [execInstWithSvc, execAddSubCarry]
    simp only [toLinuxState_readReg, toLinuxState_pstate]
    cases (evalAddSub w op (s.readReg w rn) (s.readReg w rm) (some s.pstate.c)).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeReg w rd _ hrefl)
    | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps (coreInstRel_writeReg w rd _ hrefl))
  | logicalImm w op rd rn mask =>
    dsimp only [execInstWithSvc, execLogicalImm]
    simp only [toLinuxState_readReg, toLinuxState_pstate]
    cases (evalLogical w op (s.readReg w rn) mask s.pstate).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeReg w rd _ hrefl)
    | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps (coreInstRel_writeReg w rd _ hrefl))
  | logicalShift w op rd rn rm shift amount =>
    dsimp only [execInstWithSvc, execLogicalShift]
    simp only [toLinuxState_readReg, toLinuxState_pstate]
    cases (evalLogical w op (s.readReg w rn) _ s.pstate).2 with
    | none => exact coreInstRel_advancePC (coreInstRel_writeReg w rd _ hrefl)
    | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps (coreInstRel_writeReg w rd _ hrefl))
  | condCompareReg w isSub rn rm nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    simp only [toLinuxState_pstate, toLinuxState_readReg]
    apply coreInstRel_ite
    · intro _
      cases (evalAddSub w _ (s.readReg w rn) _ none).2 with
      | none => exact coreInstRel_advancePC hrefl
      | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps hrefl)
    · intro _; exact coreInstRel_advancePC (coreInstRel_setPState _ hrefl)
  | condCompareImm w isSub rn imm5 nzcv cond =>
    dsimp only [execInstWithSvc, execCondCompare]
    simp only [toLinuxState_pstate, toLinuxState_readReg]
    apply coreInstRel_ite
    · intro _
      cases (evalAddSub w _ (s.readReg w rn) _ none).2 with
      | none => exact coreInstRel_advancePC hrefl
      | some ps => exact coreInstRel_advancePC (coreInstRel_setPState ps hrefl)
    · intro _; exact coreInstRel_advancePC (coreInstRel_setPState _ hrefl)
  | sysReg isRead sysreg rt =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_tpidrEl0, toLinuxState_pstate, toLinuxState_readReg64,
      toLinuxState_fpsr, toLinuxState_dit]
    repeat (first
      | (apply coreInstRel_ite <;> intro _)
      | exact coreInstRel_advancePC (coreInstRel_writeReg64 _ _ hrefl)
      | exact coreInstRel_advancePC (coreInstRel_setPState _ hrefl)
      | exact coreInstRel_advancePC (coreInstRel_setFpsr _ hrefl)
      | exact coreInstRel_advancePC (coreInstRel_setDit _ hrefl)
      | exact coreInstRel_advancePC ⟨rfl, execMemPreserved_refl s.mem, rfl⟩
      | exact coreInstRel_advancePC hrefl
      | exact ⟨rfl, execMemPreserved_refl s.mem, rfl⟩)
  | simdThreeSame q u size rm opcode rn rd =>
    dsimp only [execInstWithSvc]
    simp only [toLinuxState_readVReg128]
    apply coreInstRel_ite
    · intro _
      rcases u with _ | _ <;> rcases size with ⟨⟨_ | _ | _ | _ | _, hlt⟩⟩ <;>
        first
        | exact ⟨rfl, execMemPreserved_refl s.mem, rfl⟩
        | (try simp only [toLinuxState_readVReg32, toLinuxState_readVReg64];
           exact coreInstRel_applySimdSatResult rd _ _ hrefl)
        | omega
    · intro _
      repeat (first
        | (apply coreInstRel_ite <;> intro _)
        | exact ⟨rfl, execMemPreserved_refl s.mem, rfl⟩
        | exact coreInstRel_advancePC (coreInstRel_orFpsr _ (coreInstRel_writeVReg128 _ _ hrefl))
        | exact coreInstRel_advancePC (coreInstRel_writeVReg128 _ _ hrefl)
        | exact coreInstRel_applySimdSatResult rd _ _ hrefl)
  | _ =>
    first
    | (exfalso; exact Bool.noConfusion hm)
    | (dsimp only [execInstWithSvc, noSyscalls, execLdrLit, execMoveWide, execBitfield,
        execCondSelect, execDataProc1, execDataProc2, execDataProc3];
       repeat (first
        | rw [toLinuxState_pc]
        | rw [toLinuxState_pstate]
        | rw [toLinuxState_fpsr]
        | rw [toLinuxState_dit]
        | rw [toLinuxState_checkRegSPAligned]
        | rw [toLinuxState_readReg64]
        | rw [toLinuxState_readReg32]
        | rw [toLinuxState_readReg]
        | rw [toLinuxState_readVReg128]
        | rw [toLinuxState_readVReg64]
        | rw [toLinuxState_readVReg32]
        | rw [toLinuxState_mem]
        | rw [toLinuxMem_canRead]
        | rw [toLinuxMem_readSized]
        | rw [toLinuxMem_readSimdSized]);
       repeat (first
        | (apply coreInstRel_ite <;> intro _)
        | exact hrefl
        | exact ⟨rfl, execMemPreserved_refl s.mem, rfl⟩
        | apply coreInstRel_advancePC
        | apply coreInstRel_setPC
        | apply coreInstRel_setPState
        | apply coreInstRel_setFpsr
        | apply coreInstRel_orFpsr
        | apply coreInstRel_setDit
        | apply coreInstRel_setStatus
        | apply coreInstRel_stepExclOracle
        | apply coreInstRel_writeReg64
        | apply coreInstRel_writeReg32
        | apply coreInstRel_writeReg
        | apply coreInstRel_writeVReg128
        | apply coreInstRel_writeVReg64
        | apply coreInstRel_writeVReg32
        | apply coreInstRel_applySimdResult
        | apply coreInstRel_applySimdSatResult))

private theorem steps_pureMem_not_running_eq {s1 sf : State}
    (hsteps : Steps Program.pureMem s1 sf) (hnr : s1.status ≠ .Running) : sf = s1 := by
  cases hsteps with
  | refl => rfl
  | step h1 _ =>
    cases h1 with
    | exec hr _ | halt_unmapped hr _ _ | extern hr _ _ _ | extern_fault hr _ _ =>
      exact absurd hr hnr

/-- Lift a non-faulting `Steps Program.pureMem (toLinuxState s0) sf_lin` trace (starting from a
    state with `NoSvcInMem s0.mem`) to an exact `Steps prog s0 sf` trace over any hook-free
    `prog : CpuProgram OsExt VmExt`, preserving `s0.os` and `sf_lin = toLinuxState sf`. -/
theorem steps_of_steps_pureMem_toLinuxState {OsExt VmExt : Type} [LawfulVmMeta VmExt]
    {prog : CpuProgram OsExt VmExt}
    (hno_hooks : ∀ pc : BitVec 64, prog.externAt? pc = none)
    {s0 : CpuState OsExt VmExt} {s0_lin sf_lin : State}
    (hsteps : Steps Program.pureMem s0_lin sf_lin)
    (heq0 : s0_lin = toLinuxState s0)
    (hrunf : sf_lin.status = .Running)
    (hns0 : NoSvcInMem s0.mem) :
    ∃ sf : CpuState OsExt VmExt,
      Steps prog s0 sf ∧ sf_lin = toLinuxState sf ∧ sf.os = s0.os := by
  induction hsteps generalizing s0 with
  | refl =>
    exact ⟨s0, .refl s0, heq0, rfl⟩
  | @step s1_lin s2_lin sf_lin h1 hrest ih =>
    subst heq0
    cases h1 with
    | extern _ hext _ _ => cases hext
    | extern_fault _ hext _ => cases hext
    | halt_unmapped _ _ _ =>
      have hsf_eq := steps_pureMem_not_running_eq hrest (by simp)
      rw [hsf_eq] at hrunf
      cases hrunf
    | @exec inst hrun hfetch_lin =>
      have hfetch_parts : s0.pc.toNat % 4 = 0 ∧ s0.mem.canExec s0.pc 4 = true ∧
          Arm64.decode (s0.mem.read32 s0.pc) = some inst := by
        unfold CpuProgram.fetchMem at hfetch_lin
        have hext_lin : Program.pureMem.externAt? (toLinuxState s0).pc = none := rfl
        rw [hext_lin] at hfetch_lin
        simp only [Option.isSome_none, Bool.false_eq_true, ↓reduceIte,
          toLinuxState_pc, toLinuxState_mem, toLinuxMem_canExec, toLinuxMem_read32] at hfetch_lin
        by_cases ha : s0.pc.toNat % 4 ≠ 0
        · simp [ha] at hfetch_lin
        · have ha' : s0.pc.toNat % 4 = 0 := Classical.not_not.mp ha
          simp only [ha', ne_eq, not_true_eq_false, ↓reduceIte] at hfetch_lin
          by_cases hc : (!s0.mem.canExec s0.pc 4) = true
          · simp [hc] at hfetch_lin
          · have hc' : s0.mem.canExec s0.pc 4 = true := of_not_not_true hc
            simp only [hc', Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hfetch_lin
            exact ⟨ha', hc', hfetch_lin⟩
      have hne_svc : inst ≠ .system false 0#16 := by
        intro hsvc
        exact hns0 s0.pc hfetch_parts.1 hfetch_parts.2.1 (hsvc ▸ hfetch_parts.2.2)
      have hfetch_core : prog.fetchMem s0.mem s0.pc = some inst := by
        unfold CpuProgram.fetchMem
        rw [hno_hooks s0.pc]
        simp [hfetch_parts.1, hfetch_parts.2.1, hfetch_parts.2.2]
      have hstep_core : Step prog s0 (prog.evalInst inst s0) :=
        Step.exec (by simpa using hrun) hfetch_core
      have heval_core : prog.evalInst inst s0 = execInstWithSvc noSyscalls inst s0 :=
        execInstWithSvc_eq_noSyscalls_of_ne_svc_core (evalSvc prog.svc) inst hne_svc s0
      have heval_lin : Program.pureMem.evalInst inst (toLinuxState s0) =
          execInstWithSvc noSyscalls inst (toLinuxState s0) :=
        execInstWithSvc_eq_noSyscalls_of_ne_svc_core (evalSvc Program.pureMem.svc) inst hne_svc (toLinuxState s0)
      obtain ⟨hrel_eq, hrel_mem, hos1⟩ := coreInstRel_execInst_noSyscalls inst s0
      have hs2_eq : Program.pureMem.evalInst inst (toLinuxState s0) =
          toLinuxState (prog.evalInst inst s0) := by
        rw [heval_lin, heval_core]; exact hrel_eq
      have hns1 : NoSvcInMem (prog.evalInst inst s0).mem :=
        noSvcInMem_of_execMemPreserved hns0 (heval_core ▸ hrel_mem)
      have hos1' : (prog.evalInst inst s0).os = s0.os := heval_core ▸ hos1
      obtain ⟨sf, hsteps_rest, hsf_eq, hos_rest⟩ := ih hs2_eq hrunf hns1
      exact ⟨sf, Steps.step hstep_core hsteps_rest, hsf_eq, hos_rest.trans hos1'⟩

/-- Map `Specs.Dsl.X18Policy` to `AtomSep`'s `AbiFlavor` (`.callerClobbered ↦ .sysv`,
    `.reserved ↦ .fixedX18`). -/
@[expose] def abiFlavorOfX18Policy : Specs.Dsl.X18Policy → AbiFlavor
  | .callerClobbered => .sysv
  | .reserved => .fixedX18

private theorem calleeSaved_to_dsl_core {OsExt VmExt : Type}
    {s0 sf : CpuState OsExt VmExt}
    (h : Carbon.CalleeSavedPreserved (MachineRegs.ofState s0) (MachineRegs.ofState sf)) :
    Specs.Dsl.CallingConventionPreserved s0 sf := by
  refine ⟨h.sp_eq, h.x19_eq, h.x20_eq, h.x21_eq, h.x22_eq, h.x23_eq, h.x24_eq, h.x25_eq,
    h.x26_eq, h.x27_eq, h.x28_eq, h.x29_eq, ?_⟩
  dsimp only [Specs.Dsl.calleeSavedVRegs]
  refine Prod.ext h.d8_eq (Prod.ext h.d9_eq (Prod.ext h.d10_eq (Prod.ext h.d11_eq
    (Prod.ext h.d12_eq (Prod.ext h.d13_eq (Prod.ext h.d14_eq h.d15_eq))))))

private theorem gh_disjoint_empty_right (h : GroundHeap) : h.Disjoint GroundHeap.empty :=
  GroundHeap.disjoint_symm (gh_disjoint_empty_left h)

private theorem gh_union_empty_right (h : GroundHeap) : h.union GroundHeap.empty = h := by
  rw [gh_union_comm_of_disjoint (gh_disjoint_empty_right h), gh_union_empty_left]

/-- OS- and ABI-parametric bridge discharging `Specs.Dsl.subroutine_ok_with abi prog codeLoaded
    entry dslSpec entryInv` over **any** `CpuState OsExt VmExt` (`[LawfulVmMeta VmExt]`, e.g.
    `Mem Unit` on Fuchsia/Zircon or bare-metal) and **any** `abi : Specs.Dsl.AbiPolicy`
    (`.sysv`, `.fixedX18`, or `.fixedX18PreserveTpidr`) from a standard `Carbon.AbiCallOk` proof,
    requiring only `CoreSubroutineEntry` (`UserVaMappedCore ∧ NoSvcInMem`) and hook-freedom on
    `prog` — **zero** Linux `SigStateInv` or `Program.pureMem` assumptions. -/
theorem abiCallOk_to_subroutine_ok_with {OsExt VmExt α : Type} [LawfulVmMeta VmExt]
    {abi : Specs.Dsl.AbiPolicy} {prog : CpuProgram OsExt VmExt}
    {codeLoaded : Mem VmExt → Prop} {entry : BitVec 64}
    {dslSpec : Specs.Dsl.SpecFor OsExt VmExt α}
    {entryInv : CpuState OsExt VmExt → Prop}
    {frozenDom : BitVec 64 → Bool} {ctx : Carbon.SepProp}
    (hno_hooks : ∀ pc : BitVec 64, prog.externAt? pc = none)
    (hinv_core : ∀ s0, entryInv s0 → codeLoaded s0.mem → CoreSubroutineEntry s0)
    (hfrozen : ∀ m, codeLoaded m → ∀ a, frozenDom a = true →
      (m.perm a = some Perm.rx ∨ m.perm a = some Perm.ro) ∧ m.metaReadable a = true)
    (hctx : ∀ m, codeLoaded m → memPool (toLinuxMem m) frozenDom ⊢ |==> ctx)
    (hbridge : ∀ (x : α) (s0 : CpuState OsExt VmExt) (h_pre : Specs.Dsl.Heap),
      Specs.Dsl.AapcsEntry s0 entry →
      entryInv s0 →
      codeLoaded s0.mem →
      (dslSpec.pre x s0).holds h_pre →
      h_pre.Matches s0.mem →
      ∃ (cap : Nat) (abiSpec : AbiSpec) (P_pre' : Carbon.SepProp),
        abiSpec.stackNeed ≤ cap ∧
        AbiCallOk (fun _ => False) entry ctx abiSpec (abiFlavorOfX18Policy abi.x18) ∧
        GroundHoldsAt (toLinuxState s0) (toGroundHeap h_pre) P_pre' ∧
        (P_pre' ⊢ |==> (StackBelow s0.sp cap ∗ abiSpec.pre (MachineRegs.ofState s0))) ∧
        (∀ rb', SepNoStop (abiSpec.post (MachineRegs.ofState s0) rb')) ∧
        (∀ (sf : CpuState OsExt VmExt) (h_post : GroundHeap),
          sf.pc = s0.readReg64 Reg.lr →
          sf.status = .Running →
          sf.os = s0.os →
          Specs.Dsl.CallingConventionPreserved s0 sf →
          abi.x18.Preserved s0 sf →
          GroundHoldsAt (toLinuxState sf) h_post
            (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) (MachineRegs.ofState sf)) →
          abi.tpidr.Preserved s0 sf ∧
          ∃ h_dsl : Specs.Dsl.Heap,
            (toGroundHeap h_dsl).Sub h_post ∧ (dslSpec.post x s0 sf).holds h_dsl)) :
    Specs.Dsl.subroutine_ok_with abi prog codeLoaded entry dslSpec entryInv := by
  intro x R s0 haapcs hinv hcode ⟨h_tot, ⟨h_pre, h_fr, hd, h_tot_eq, hpre_dsl, hfr_dsl⟩, htot_match⟩
  subst h_tot_eq
  obtain ⟨hva_core, hns_mem⟩ := hinv_core s0 hinv hcode
  have hva_lin : UserVaMappedMem (toLinuxState s0).mem := userVaMapped_toLinuxMem hva_core
  have hsig_lin : SigStateInvState (toLinuxState s0) := sigStateInv_toLinuxState s0
  have hd_g : (toGroundHeap h_pre).Disjoint (toGroundHeap h_fr) :=
    (toGroundHeap_disjoint_iff h_pre h_fr).mpr hd
  have htot_match_lin : (h_pre.union h_fr).Matches (toLinuxState s0).mem :=
    (dslHeap_matches_toLinuxMem_iff _ s0.mem).mpr htot_match
  have hm_tot_g : ((toGroundHeap h_pre).union (toGroundHeap h_fr)).Matches (toLinuxState s0).mem := by
    rw [← toGroundHeap_union]; exact (toGroundHeap_matches_iff _ _).mpr htot_match_lin
  have hm_pre_lin : h_pre.Matches (toLinuxState s0).mem :=
    (toGroundHeap_matches_iff h_pre _).mp (GroundHeap.matches_union_left hd_g hm_tot_g)
  have hm_pre : h_pre.Matches s0.mem :=
    (dslHeap_matches_toLinuxMem_iff h_pre s0.mem).mp hm_pre_lin
  obtain ⟨cap, abiSpec, P_pre', hcap, habi, hpre_at, hbupd_pre, hns_post, hpost_extract⟩ :=
    hbridge x s0 h_pre haapcs hinv hcode hpre_dsl hm_pre
  have hsp16 : (MachineRegs.ofState (toLinuxState s0)).sp.toNat % 16 = 0 := by
    have hsp := haapcs.2.2
    simp only [CpuState.spAligned, beq_iff_eq] at hsp
    have h4 : (s0.sp &&& 15#64).toNat = s0.sp.toNat % 16 := by
      have : (15#64 : BitVec 64) = BitVec.ofNat 64 (2 ^ 4 - 1) := rfl
      rw [BitVec.toNat_and]
      change s0.sp.toNat &&& 15 = s0.sp.toNat % 16
      exact Nat.and_two_pow_sub_one_eq_mod s0.sp.toNat 4
    have h0 : (s0.sp &&& 15#64).toNat = 0 := by rw [hsp]; rfl
    change s0.sp.toNat % 16 = 0
    omega
  have hfrozen_lin : ∀ a, frozenDom a = true →
      (((toLinuxState s0).mem.perm a = some Perm.rx ∨ (toLinuxState s0).mem.perm a = some Perm.ro) ∧
        (toLinuxState s0).mem.isLazyFree a = false) := by
    intro a ha
    obtain ⟨hp, hmr⟩ := hfrozen s0.mem hcode a ha
    exact ⟨by simpa using hp, by simp [hmr]⟩
  have hpre_step :
      (ctx ∗ regsOwn (MachineRegs.ofState (toLinuxState s0)) ∗ P_pre') ⊢
        |==> (ctx ∗ regsOwn (MachineRegs.ofState (toLinuxState s0)) ∗
          StackBelow (MachineRegs.ofState (toLinuxState s0)).sp cap ∗
          abiSpec.pre (MachineRegs.ofState (toLinuxState s0))) := by
    refine Entails.trans
      (sepConj_mono (Entails.refl _) (sepConj_mono (Entails.refl _) hbupd_pre)) ?_
    refine Entails.trans (sepConj_mono (Entails.refl _) (bupd_frame_l _ _)) ?_
    refine Entails.trans (bupd_frame_l _ _) ?_
    exact bupd_mono (Entails.refl _)
  haveI : ∀ (_pc' : BitVec 64) (rb' : MachineRegs),
      SepNoStop (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) rb') :=
    fun _ rb' => @sepNoStop_sepConj _ _ (sepNoStop_stackBelow _ _) (hns_post rb')
  have hreaches_unified :
      Reaches (fun _ => False) entry
        (ctx ∗ regsOwn (MachineRegs.ofState (toLinuxState s0)) ∗ P_pre')
        (fun pc' => ∃ₛ rb',
          ⌜pc' = (MachineRegs.ofState s0).x30 ∧
            Carbon.CalleeSavedPreserved (MachineRegs.ofState s0) rb' ∧
            (abi.x18 = .reserved → rb'.x18 = (MachineRegs.ofState s0).x18)⌝ ∗
          regsOwn rb' ∗
          (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) rb')) := by
    refine Reaches.bupd_left hpre_step ?_
    cases hx18_pol : abi.x18 with
    | callerClobbered =>
      rw [hx18_pol] at habi
      have hraw := habi (MachineRegs.ofState (toLinuxState s0)) cap hsp16 hcap
      refine Reaches.mono_post (fun pc' => ?_) hraw
      rw [sepExists_sepConj_right]
      refine sepExists_elim fun rb' => ?_
      refine Entails.trans ?_ (sepExists_intro _ rb')
      rw [← sepConj_assoc ⌜pc' = _⌝, pure_sepConj_pure]
      refine sepConj_mono (pure_elim fun ⟨hpc', hcs⟩ => pure_intro ⟨hpc', hcs, fun h => nomatch h⟩) (Entails.refl _)
    | reserved =>
      rw [hx18_pol] at habi
      have hraw := habi (MachineRegs.ofState (toLinuxState s0)) cap hsp16 hcap
      refine Reaches.mono_post (fun pc' => ?_) hraw
      rw [sepExists_sepConj_right]
      refine sepExists_elim fun rb' => ?_
      refine Entails.trans ?_ (sepExists_intro _ rb')
      rw [← sepConj_assoc ⌜pc' = _⌝, pure_sepConj_pure]
      refine sepConj_mono (pure_elim fun ⟨hpc', hcs, hx18⟩ => pure_intro ⟨hpc', hcs, fun _ => hx18⟩) (Entails.refl _)
  obtain ⟨sf_lin, h_post, hsteps_lin, hsf_lin_run, ⟨hsf_lin_pc, hcs_lin, hx18_lin⟩,
      hd_post, hm_post_union_lin, hpost_at_lin⟩ :=
    Reaches.ground_adequacy
      (hrun := haapcs.2.1) (hpc := haapcs.1)
      (hva := hva_lin) (hsig := hsig_lin)
      (hd := hd_g) (hm := hm_tot_g)
      (hfrozen := hfrozen_lin)
      (hctx := hctx s0.mem hcode)
      (hpre := hpre_at)
      hreaches_unified
  obtain ⟨sf, hsteps_core, hsf_eq, hos_eq⟩ :=
    steps_of_steps_pureMem_toLinuxState hno_hooks hsteps_lin rfl hsf_lin_run hns_mem
  subst hsf_eq
  have hsf_pc : sf.pc = s0.readReg64 Reg.lr := by
    have hl : (MachineRegs.ofState s0).x30 = s0.readReg64 Reg.lr := rfl
    simpa [hl] using hsf_lin_pc
  have hsf_run : sf.status = .Running := hsf_lin_run
  have hcs_dsl : Specs.Dsl.CallingConventionPreserved s0 sf := calleeSaved_to_dsl_core hcs_lin
  have hx18_dsl : abi.x18.Preserved s0 sf := by
    cases hx : abi.x18 with
    | callerClobbered => trivial
    | reserved => exact hx18_lin hx
  obtain ⟨htpidr_dsl, h_dsl, hsub_dsl, hdsl_post⟩ :=
    hpost_extract sf h_post hsf_pc hsf_run hos_eq hcs_dsl hx18_dsl hpost_at_lin
  have hd_dsl_fr_g : (toGroundHeap h_dsl).Disjoint (toGroundHeap h_fr) :=
    GroundHeap.sub_disjoint_left hsub_dsl hd_post
  have hm_dsl_fr_lin : ((toGroundHeap h_dsl).union (toGroundHeap h_fr)).Matches (toLinuxState sf).mem :=
    GroundHeap.sub_union_matches_left hsub_dsl hd_post hm_post_union_lin
  have hm_dsl_fr_dsl_lin : (h_dsl.union h_fr).Matches (toLinuxState sf).mem :=
    (toGroundHeap_matches_iff _ _).mp (by rw [toGroundHeap_union]; exact hm_dsl_fr_lin)
  have hm_dsl_fr : (h_dsl.union h_fr).Matches sf.mem :=
    (dslHeap_matches_toLinuxMem_iff _ sf.mem).mp hm_dsl_fr_dsl_lin
  refine ⟨sf, hsteps_core, Or.inl ⟨⟨hsf_pc, hcs_dsl.1, hsf_run⟩, ⟨hcs_dsl, hx18_dsl, htpidr_dsl⟩, ?_⟩⟩
  exact ⟨h_dsl.union h_fr,
    ⟨h_dsl, h_fr, (toGroundHeap_disjoint_iff _ _).mp hd_dsl_fr_g, rfl, hdsl_post, hfr_dsl⟩,
    hm_dsl_fr⟩

/-- Turnkey Fuchsia / `-Zfixed-x18` convenience wrapper around `abiCallOk_to_subroutine_ok_with`:
    automatically frames `tpidrOwn .full s0.tpidrEl0` across any `AbiCallOk (flavor := .fixedX18)`
    proof whose precondition embeds via `GroundHoldsExactBupd`, discharging
    `Specs.Dsl.subroutine_ok_with .fixedX18PreserveTpidr prog` (preserving **both** `X18` and
    `TPIDR_EL0`) with zero `tpidrOwn` boilerplate in `abiSpec`. -/
theorem abiCallOk_fixedX18_to_subroutine_ok_core {OsExt VmExt α : Type} [LawfulVmMeta VmExt]
    {prog : CpuProgram OsExt VmExt} {codeLoaded : Mem VmExt → Prop} {entry : BitVec 64}
    {dslSpec : Specs.Dsl.SpecFor OsExt VmExt α}
    {entryInv : CpuState OsExt VmExt → Prop}
    {frozenDom : BitVec 64 → Bool} {ctx : Carbon.SepProp}
    (hno_hooks : ∀ pc : BitVec 64, prog.externAt? pc = none)
    (hinv_core : ∀ s0, entryInv s0 → codeLoaded s0.mem → CoreSubroutineEntry s0)
    (hfrozen : ∀ m, codeLoaded m → ∀ a, frozenDom a = true →
      (m.perm a = some Perm.rx ∨ m.perm a = some Perm.ro) ∧ m.metaReadable a = true)
    (hctx : ∀ m, codeLoaded m → memPool (toLinuxMem m) frozenDom ⊢ |==> ctx)
    (hbridge : ∀ (x : α) (s0 : CpuState OsExt VmExt) (h_pre : Specs.Dsl.Heap),
      Specs.Dsl.AapcsEntry s0 entry →
      entryInv s0 →
      codeLoaded s0.mem →
      (dslSpec.pre x s0).holds h_pre →
      h_pre.Matches s0.mem →
      ∃ (cap : Nat) (abiSpec : AbiSpec),
        abiSpec.stackNeed ≤ cap ∧
        AbiCallOk (fun _ => False) entry ctx abiSpec .fixedX18 ∧
        GroundHoldsExactBupd (toGroundHeap h_pre)
          (StackBelow s0.sp cap ∗ abiSpec.pre (MachineRegs.ofState s0)) ∧
        (∀ rb', SepNoStop (abiSpec.post (MachineRegs.ofState s0) rb')) ∧
        (∀ (sf : CpuState OsExt VmExt) (h_post : GroundHeap),
          sf.pc = s0.readReg64 Reg.lr →
          sf.status = .Running →
          sf.os = s0.os →
          Specs.Dsl.CallingConventionPreservedWith .fixedX18PreserveTpidr s0 sf →
          GroundHoldsAt (toLinuxState sf) h_post
            (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) (MachineRegs.ofState sf)) →
          ∃ h_dsl : Specs.Dsl.Heap,
            (toGroundHeap h_dsl).Sub h_post ∧ (dslSpec.post x s0 sf).holds h_dsl)) :
    Specs.Dsl.subroutine_ok_with .fixedX18PreserveTpidr prog codeLoaded entry dslSpec entryInv := by
  refine abiCallOk_to_subroutine_ok_with hno_hooks hinv_core hfrozen hctx ?_
  intro x s0 h_pre haapcs hinv hcode hpre_dsl hm_pre
  obtain ⟨cap, abiSpec, hcap, habi, ⟨P_exact, hupd_exact, hh_exact⟩, hns_post, hpost_extract⟩ :=
    hbridge x s0 h_pre haapcs hinv hcode hpre_dsl hm_pre
  obtain ⟨hva_core, _⟩ := hinv_core s0 hinv hcode
  have hva_lin : UserVaMappedMem (toLinuxState s0).mem := userVaMapped_toLinuxMem hva_core
  have hsig_lin : SigStateInvState (toLinuxState s0) := sigStateInv_toLinuxState s0
  have hm_pre_g : (toGroundHeap h_pre).Matches (toLinuxState s0).mem :=
    (toGroundHeap_matches_iff _ _).mpr ((dslHeap_matches_toLinuxMem_iff _ s0.mem).mpr hm_pre)
  have htpidr0 : GroundHoldsAt (toLinuxState s0) GroundHeap.empty (tpidrOwn .full s0.tpidrEl0) :=
    GroundHoldsAt.tpidrOwn_full_holdsAt hva_lin hsig_lin
  have hpre_at : GroundHoldsAt (toLinuxState s0) (toGroundHeap h_pre)
      (P_exact ∗ tpidrOwn .full s0.tpidrEl0) := by
    have hsep := GroundHoldsExact.sep_holdsAt
      (gh_disjoint_empty_right (toGroundHeap h_pre)) hm_pre_g hh_exact htpidr0
    rwa [gh_union_empty_right] at hsep
  let framedSpec : AbiSpec := abiSpec.frame (tpidrOwn .full s0.tpidrEl0)
  have habi_framed : AbiCallOk (fun _ => False) entry ctx framedSpec .fixedX18 :=
    AbiCallOk.frame (tpidrOwn .full s0.tpidrEl0) habi
  have hbupd_framed :
      (P_exact ∗ tpidrOwn .full s0.tpidrEl0) ⊢
        |==> (StackBelow s0.sp cap ∗ framedSpec.pre (MachineRegs.ofState s0)) := by
    dsimp only [framedSpec, AbiSpec.frame]
    rw [← sepConj_assoc]
    exact Entails.trans (sepConj_mono hupd_exact (Entails.refl _)) (bupd_frame_r _ _)
  have hns_framed : ∀ rb', SepNoStop (framedSpec.post (MachineRegs.ofState s0) rb') :=
    fun rb' => @sepNoStop_sepConj _ _ (hns_post rb') (sepNoStop_tpidrOwn _ _)
  refine ⟨cap, framedSpec, P_exact ∗ tpidrOwn .full s0.tpidrEl0,
    hcap, habi_framed, hpre_at, hbupd_framed, hns_framed, ?_⟩
  intro sf h_post hpc hrun hos hcs hx18 hpost_at
  have htpidr_at : GroundHoldsAt (toLinuxState sf) h_post (tpidrOwn .full s0.tpidrEl0) :=
    hpost_at.entails (by
      dsimp only [framedSpec, AbiSpec.frame]
      exact Entails.trans (sepConj_elim_right _ _) (sepConj_elim_right _ _))
  have htpidr_eq : sf.tpidrEl0 = s0.tpidrEl0 :=
    GroundHoldsAt.tpidrOwn_sound htpidr_at
  have hpost_clean : GroundHoldsAt (toLinuxState sf) h_post
      (StackBelow s0.sp cap ∗ abiSpec.post (MachineRegs.ofState s0) (MachineRegs.ofState sf)) :=
    hpost_at.entails (by
      dsimp only [framedSpec, AbiSpec.frame]
      exact sepConj_mono (Entails.refl _) (sepConj_elim_left _ _))
  exact ⟨htpidr_eq, hpost_extract sf h_post hpc hrun hos ⟨hcs, hx18, htpidr_eq⟩ hpost_clean⟩

end Carbon.DslBridge

end
