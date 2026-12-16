/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Linux.State

/-!
# Ground Partial-Heap Definitions (`ProofLib.Core.GroundDefs`)

- **Layer / Role**: Pure data definitions (`ProofLib:Proof`, zero `Iris` imports, imported publicly
  by `ProofLib.Logic.Core` and `ProofLib.Core.GroundBridge`).
- **Purpose**: Defines the byte-granular ground partial heap carrier (`GroundCell`, `GroundHeap`)
  and its algebraic relations (`Disjoint`, `union`, `GhostValid`, `PhysMatches`, `Matches`, `Sub`)
  used at the sealed `ProofLib.Logic.Core` boundary for bridging ground separation-logic
  specifications to `AtomSep`'s `SepProp` and `Reaches`.
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64

/-- Ground physical cell mirroring the 4 non-fractional data-memory states of `DataCellUR`. -/
inductive GroundCell where
  | rw (b : BitVec 8)
  | ro (b : BitVec 8)
  | protNone
  | lazy
  deriving DecidableEq, Repr, Inhabited

/-- Ground partial heap mirroring byte-granular physical memory plus `.authNatMap` ghost state. -/
@[ext]
structure GroundHeap where
  phys : BitVec 64 → Option GroundCell := fun _ => none
  auth : Nat → Option (Nat → Option (List (BitVec 8))) := fun _ => none
  frag : Nat → Nat → Option (List (BitVec 8)) := fun _ _ => none

namespace GroundHeap

def empty : GroundHeap := {}

instance : Inhabited GroundHeap := ⟨empty⟩

def Disjoint (h1 h2 : GroundHeap) : Prop :=
  (∀ a, h1.phys a = none ∨ h2.phys a = none ∨
    ∃ b, h1.phys a = some (.ro b) ∧ h2.phys a = some (.ro b)) ∧
  (∀ γ, h1.auth γ = none ∨ h2.auth γ = none) ∧
  (∀ γ k, h1.frag γ k = none ∨ h2.frag γ k = none) ∧
  (∀ γ m k v,
    ((h1.auth γ = some m ∧ h2.frag γ k = some v) ∨
     (h2.auth γ = some m ∧ h1.frag γ k = some v)) → m k = some v)

def union (h1 h2 : GroundHeap) : GroundHeap where
  phys a :=
    match h1.phys a with
    | some c => some c
    | none => h2.phys a
  auth γ :=
    match h1.auth γ with
    | some m => some m
    | none => h2.auth γ
  frag γ k :=
    match h1.frag γ k with
    | some v => some v
    | none => h2.frag γ k

def GhostValid (h : GroundHeap) : Prop :=
  (∃ bound : Nat, ∀ γ, bound ≤ γ → h.auth γ = none ∧ ∀ k, h.frag γ k = none) ∧
  (∀ γ, ∃ boundK : Nat, ∀ k, boundK ≤ k → h.frag γ k = none) ∧
  (∀ γ m k v, h.auth γ = some m → h.frag γ k = some v → m k = some v)

def PhysMatches (phys : BitVec 64 → Option GroundCell) (m : Memory) : Prop :=
  ∀ a c, phys a = some c →
    match c with
    | .rw b => m.read8 a = b ∧ m.perm a = some Perm.rw ∧ m.isLazyFree a = false
    | .ro b => m.read8 a = b ∧ (m.perm a).r = true ∧ m.isLazyFree a = false
    | .protNone => m.perm a = some Perm.protNone ∧ m.isLazyFree a = false
    | .lazy => m.perm a = some Perm.rw

def Matches (h : GroundHeap) (m : Memory) : Prop :=
  PhysMatches h.phys m ∧ h.GhostValid

/-- Sub-heap ordering allowing `.ro b` to strengthen to `.rw b` in the larger heap. -/
def Sub (h1 h2 : GroundHeap) : Prop :=
  (∀ a c, h1.phys a = some c →
    h2.phys a = some c ∨ ∃ b, c = .ro b ∧ h2.phys a = some (.rw b)) ∧
  (∀ γ m, h1.auth γ = some m → h2.auth γ = some m) ∧
  (∀ γ k v, h1.frag γ k = some v → h2.frag γ k = some v)

theorem empty_ghostValid : empty.GhostValid :=
  ⟨⟨0, fun _ _ => ⟨rfl, fun _ => rfl⟩⟩, fun _ => ⟨0, fun _ _ => rfl⟩,
    fun _ _ _ _ h => nomatch h⟩

theorem empty_sub (h : GroundHeap) : empty.Sub h :=
  ⟨(fun _ _ hc => nomatch hc), (fun _ _ ha => nomatch ha), (fun _ _ _ hf => nomatch hf)⟩

theorem sub_refl (h : GroundHeap) : h.Sub h :=
  ⟨fun _ _ hc => .inl hc, fun _ _ ha => ha, fun _ _ _ hf => hf⟩

theorem sub_trans {h1 h2 h3 : GroundHeap} (h12 : h1.Sub h2) (h23 : h2.Sub h3) : h1.Sub h3 := by
  refine ⟨fun a c hc => ?_, fun γ m ha => h23.2.1 γ m (h12.2.1 γ m ha),
    fun γ k v hf => h23.2.2 γ k v (h12.2.2 γ k v hf)⟩
  rcases h12.1 a c hc with h2c | ⟨b, rfl, h2rw⟩
  · exact h23.1 a c h2c
  · rcases h23.1 a (.rw b) h2rw with h3rw | ⟨_, hne, _⟩
    · exact .inr ⟨b, rfl, h3rw⟩
    · nomatch hne

theorem disjoint_symm {h1 h2 : GroundHeap} (h : h1.Disjoint h2) : h2.Disjoint h1 := by
  refine ⟨fun a => ?_, fun γ => (h.2.1 γ).symm, fun γ k => (h.2.2.1 γ k).symm,
    fun γ m k v hv => h.2.2.2 γ m k v hv.symm⟩
  rcases h.1 a with h1n | h2n | ⟨b, h1b, h2b⟩
  · exact .inr (.inl h1n)
  · exact .inl h2n
  · exact .inr (.inr ⟨b, h2b, h1b⟩)

theorem sub_disjoint_left {h1 h2 hf : GroundHeap} (hsub : h1.Sub h2) (hd : h2.Disjoint hf) :
    h1.Disjoint hf := by
  refine ⟨fun a => ?_, fun γ => ?_, fun γ k => ?_, fun γ m k v hv => ?_⟩
  · cases hc : h1.phys a with
    | none => exact .inl rfl
    | some c =>
      rcases hsub.1 a c hc with h2c | ⟨b, rfl, h2rw⟩
      · rcases hd.1 a with h2n | hfn | ⟨b, h2ro, hfro⟩
        · rw [h2c] at h2n; nomatch h2n
        · exact .inr (.inl hfn)
        · rw [h2c] at h2ro; injection h2ro with heq; subst heq
          exact .inr (.inr ⟨b, rfl, hfro⟩)
      · rcases hd.1 a with h2n | hfn | ⟨_, h2ro, _⟩
        · rw [h2rw] at h2n; nomatch h2n
        · exact .inr (.inl hfn)
        · rw [h2rw] at h2ro; nomatch h2ro
  · cases ha : h1.auth γ with
    | none => exact .inl rfl
    | some m =>
      have h2a := hsub.2.1 γ m ha
      rcases hd.2.1 γ with h2n | hfn
      · rw [h2a] at h2n; nomatch h2n
      · exact .inr hfn
  · cases hf1 : h1.frag γ k with
    | none => exact .inl rfl
    | some v =>
      have h2f := hsub.2.2 γ k v hf1
      rcases hd.2.2.1 γ k with h2n | hfn
      · rw [h2f] at h2n; nomatch h2n
      · exact .inr hfn
  · rcases hv with ⟨ha1, hff⟩ | ⟨haf, hf1⟩
    · exact hd.2.2.2 γ m k v (.inl ⟨hsub.2.1 γ m ha1, hff⟩)
    · exact hd.2.2.2 γ m k v (.inr ⟨haf, hsub.2.2 γ k v hf1⟩)

theorem sub_disjoint_both {h1 h1' h2 h2' : GroundHeap}
    (hs1 : h1'.Sub h1) (hs2 : h2'.Sub h2) (hd : h1.Disjoint h2) : h1'.Disjoint h2' :=
  disjoint_symm (sub_disjoint_left hs2 (disjoint_symm (sub_disjoint_left hs1 hd)))

theorem sub_union {h1 h1' h2 h2' : GroundHeap}
    (hs1 : h1'.Sub h1) (hs2 : h2'.Sub h2) (hd : h1.Disjoint h2) :
    (h1'.union h2').Sub (h1.union h2) := by
  refine ⟨fun a c hc => ?_, fun γ m ha => ?_, fun γ k v hf => ?_⟩
  · dsimp only [union] at hc ⊢
    cases h1'a : h1'.phys a with
    | some c1 =>
      rw [h1'a] at hc; injection hc with heq; subst heq
      rcases hs1.1 a c1 h1'a with h1c | ⟨b, rfl, h1rw⟩
      · rw [h1c]; exact .inl rfl
      · rw [h1rw]; exact .inr ⟨b, rfl, rfl⟩
    | none =>
      rw [h1'a] at hc
      rcases hs2.1 a c hc with h2c | ⟨b, rfl, h2rw⟩
      · cases h1a : h1.phys a with
        | none => rw [h2c]; exact .inl rfl
        | some c1 =>
          rcases hd.1 a with h1n | h2n | ⟨b, h1ro, h2ro⟩
          · rw [h1a] at h1n; nomatch h1n
          · rw [h2c] at h2n; nomatch h2n
          · rw [h1a] at h1ro; rw [h2c] at h2ro
            injection h1ro with e1; injection h2ro with e2
            subst e1; subst e2; exact .inl rfl
      · cases h1a : h1.phys a with
        | none => rw [h2rw]; exact .inr ⟨b, rfl, rfl⟩
        | some _ =>
          rcases hd.1 a with h1n | h2n | ⟨_, _, h2ro⟩
          · rw [h1a] at h1n; nomatch h1n
          · rw [h2rw] at h2n; nomatch h2n
          · rw [h2rw] at h2ro; nomatch h2ro
  · dsimp only [union] at ha ⊢
    cases h1'a : h1'.auth γ with
    | some m1 =>
      rw [h1'a] at ha; injection ha with heq; subst heq
      rw [hs1.2.1 γ m1 h1'a]
    | none =>
      rw [h1'a] at ha
      have h2m := hs2.2.1 γ m ha
      rcases hd.2.1 γ with h1n | h2n
      · rw [h1n, h2m]
      · rw [h2m] at h2n; nomatch h2n
  · dsimp only [union] at hf ⊢
    cases h1'f : h1'.frag γ k with
    | some v1 =>
      rw [h1'f] at hf; injection hf with heq; subst heq
      rw [hs1.2.2 γ k v1 h1'f]
    | none =>
      rw [h1'f] at hf
      have h2v := hs2.2.2 γ k v hf
      rcases hd.2.2.1 γ k with h1n | h2n
      · rw [h1n, h2v]
      · rw [h2v] at h2n; nomatch h2n

theorem sub_matches {h1 h2 : GroundHeap} {m : Memory}
    (hsub : h1.Sub h2) (hm : h2.Matches m) : h1.Matches m := by
  refine ⟨fun a c hc => ?_, ?_, ?_, ?_⟩
  · rcases hsub.1 a c hc with h2c | ⟨b, rfl, h2rw⟩
    · exact hm.1 a c h2c
    · obtain ⟨hr, hp, hlf⟩ := hm.1 a (.rw b) h2rw
      exact ⟨hr, by rw [hp]; rfl, hlf⟩
  · obtain ⟨B, hB⟩ := hm.2.1
    refine ⟨B, fun γ hγ => ⟨?_, fun k => ?_⟩⟩
    · cases ha : h1.auth γ with
      | none => rfl
      | some f => have := hsub.2.1 γ f ha; rw [(hB γ hγ).1] at this; nomatch this
    · cases hf : h1.frag γ k with
      | none => rfl
      | some v => have := hsub.2.2 γ k v hf; rw [(hB γ hγ).2 k] at this; nomatch this
  · intro γ
    obtain ⟨BK, hBK⟩ := hm.2.2.1 γ
    refine ⟨BK, fun k hk => ?_⟩
    cases hf : h1.frag γ k with
    | none => rfl
    | some v => have := hsub.2.2 γ k v hf; rw [hBK k hk] at this; nomatch this
  · intro γ f k v ha hf
    exact hm.2.2.2 γ f k v (hsub.2.1 γ f ha) (hsub.2.2 γ k v hf)

theorem sub_union_matches_left {h1 h2 hf : GroundHeap} {m : Memory}
    (hsub : h1.Sub h2) (hd : h2.Disjoint hf) (hm : (h2.union hf).Matches m) :
    (h1.union hf).Matches m :=
  sub_matches (sub_union hsub (sub_refl hf) hd) hm

theorem matches_union_left {h1 h2 : GroundHeap} {m : Memory}
    (_hd : h1.Disjoint h2) (hm : (h1.union h2).Matches m) : h1.Matches m := by
  refine sub_matches ?_ hm
  refine ⟨fun a c hc => .inl (by simp [union, hc]),
    fun γ f ha => by simp [union, ha],
    fun γ k v hf => by simp [union, hf]⟩

theorem matches_union_right {h1 h2 : GroundHeap} {m : Memory}
    (hd : h1.Disjoint h2) (hm : (h1.union h2).Matches m) : h2.Matches m := by
  refine sub_matches ?_ hm
  refine ⟨fun a c hc => .inl ?_, fun γ f ha => ?_, fun γ k v hf => ?_⟩
  · dsimp only [union]
    cases h1a : h1.phys a with
    | none => exact hc
    | some c1 =>
      rcases hd.1 a with h1n | h2n | ⟨b, h1ro, h2ro⟩
      · rw [h1a] at h1n; nomatch h1n
      · rw [hc] at h2n; nomatch h2n
      · rw [h1a] at h1ro; rw [hc] at h2ro
        injection h1ro with e1; injection h2ro with e2
        subst e1; subst e2; rfl
  · dsimp only [union]
    rcases hd.2.1 γ with h1n | h2n
    · rw [h1n, ha]
    · rw [ha] at h2n; nomatch h2n
  · dsimp only [union]
    rcases hd.2.2.1 γ k with h1n | h2n
    · rw [h1n, hf]
    · rw [hf] at h2n; nomatch h2n

theorem ghostValid_union {h1 h2 : GroundHeap}
    (hd : h1.Disjoint h2) (hv1 : h1.GhostValid) (hv2 : h2.GhostValid) :
    (h1.union h2).GhostValid := by
  obtain ⟨⟨B1, hB1⟩, hK1, hA1⟩ := hv1
  obtain ⟨⟨B2, hB2⟩, hK2, hA2⟩ := hv2
  refine ⟨⟨max B1 B2, fun γ hγ => ⟨?_, fun k => ?_⟩⟩, fun γ => ?_, fun γ m k v ha hf => ?_⟩
  · dsimp only [union]
    rw [(hB1 γ (Nat.le_trans (Nat.le_max_left _ _) hγ)).1,
        (hB2 γ (Nat.le_trans (Nat.le_max_right _ _) hγ)).1]
  · dsimp only [union]
    rw [(hB1 γ (Nat.le_trans (Nat.le_max_left _ _) hγ)).2 k,
        (hB2 γ (Nat.le_trans (Nat.le_max_right _ _) hγ)).2 k]
  · obtain ⟨K1, hK1'⟩ := hK1 γ
    obtain ⟨K2, hK2'⟩ := hK2 γ
    refine ⟨max K1 K2, fun k hk => ?_⟩
    dsimp only [union]
    rw [hK1' k (Nat.le_trans (Nat.le_max_left _ _) hk),
        hK2' k (Nat.le_trans (Nat.le_max_right _ _) hk)]
  · dsimp only [union] at ha hf
    cases h1a : h1.auth γ with
    | some m1 =>
      rw [h1a] at ha; injection ha with heq; subst heq
      cases h1f : h1.frag γ k with
      | some v1 =>
        rw [h1f] at hf; injection hf with heq2; subst heq2
        exact hA1 γ m1 k v1 h1a h1f
      | none =>
        rw [h1f] at hf
        exact hd.2.2.2 γ m1 k v (.inl ⟨h1a, hf⟩)
    | none =>
      rw [h1a] at ha
      cases h1f : h1.frag γ k with
      | some v1 =>
        rw [h1f] at hf; injection hf with heq2; subst heq2
        exact hd.2.2.2 γ m k v1 (.inr ⟨ha, h1f⟩)
      | none =>
        rw [h1f] at hf
        exact hA2 γ m k v ha hf

theorem union_matches {h1 h2 : GroundHeap} {m : Memory}
    (hd : h1.Disjoint h2) (hm1 : h1.Matches m) (hm2 : h2.Matches m) :
    (h1.union h2).Matches m := by
  refine ⟨fun a c hc => ?_, ghostValid_union hd hm1.2 hm2.2⟩
  dsimp only [union] at hc
  cases h1a : h1.phys a with
  | some c1 =>
    rw [h1a] at hc; injection hc with heq; subst heq
    exact hm1.1 a c1 h1a
  | none =>
    rw [h1a] at hc
    exact hm2.1 a c hc

end GroundHeap

end Carbon
