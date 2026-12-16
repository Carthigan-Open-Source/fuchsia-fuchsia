/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.Core

/-!
# Derived Separation-Logic Combinators & Big Separating Conjunction (`ProofLib.Logic.SepProp`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Provides list-indexed big separating conjunction (`sepBig`) and derived
  persistence, pure-extraction, wand, existential, and basic-update combinators built purely on
  top of the sealed `SepProp` interface from `ProofLib.Logic.Core`.
-/

public section

namespace Carbon

/-! ## Persistence Extraction & Duplication Combinators -/

/-- Duplicate a leading persistent conjunct inside a separating conjunction. -/
theorem pers_dup_left (C P : SepProp) [SepPersistent C] :
    (C ∗ P) = (C ∗ C ∗ P) := by
  rw [← sepConj_assoc, ← pers_dup C]

/-- Copy any persistent consequence `C` of `P` alongside `P` without consuming `P`. -/
theorem extract_pers {P C : SepProp} [SepPersistent C] (h : P ⊢ C) :
    P ⊢ (C ∗ P) := by
  have h1 : P ⊢ (C ∧ₛ P) := sepAnd_intro h Entails.rfl
  rwa [pers_and_eq_sepConj C P] at h1

/-- Propositional equality form of `extract_pers`. -/
theorem extract_pers_eq {P C : SepProp} [SepPersistent C] (h : P ⊢ C) :
    P = (C ∗ P) :=
  Entails.antisymm (extract_pers h) (sepConj_elim_right C P)

/-! ## Pure, Wand, Existential, & `bupd` Frame Helpers -/

/-- Commute a pure fact (`⌜φ⌝`) from the right of a separating conjunction (`∗`) to the left. -/
theorem sepConj_pure_swap (P : SepProp) (φ : Prop) :
    (P ∗ ⌜φ⌝) = (⌜φ⌝ ∗ P) :=
  sepConj_comm P ⌜φ⌝

/-- Introduce a pure fact (`⌜φ⌝`) on the right of a separating conjunction (`∗`) in the conclusion. -/
theorem pure_sepConj_intro_right {P Q : SepProp} {φ : Prop} (hφ : φ) (h : P ⊢ Q) :
    P ⊢ (Q ∗ ⌜φ⌝) := by
  rw [sepConj_comm]
  exact pure_sepConj_intro_left hφ h

/-- Eliminate a pure fact (`⌜φ⌝`) from the right of a separating conjunction (`∗`) in the premise. -/
theorem pure_sepConj_elim_right {P Q : SepProp} {φ : Prop} (h : φ → (P ⊢ Q)) :
    (P ∗ ⌜φ⌝) ⊢ Q := by
  rw [sepConj_comm]
  exact pure_sepConj_elim_left h

/-- Equivalence between entailing from a right-hand pure conjunct (`P ∗ ⌜φ⌝ ⊢ Q`) and assuming `φ`. -/
theorem pure_sepConj_right_iff {P Q : SepProp} {φ : Prop} :
    ((P ∗ ⌜φ⌝) ⊢ Q) ↔ (φ → (P ⊢ Q)) := by
  rw [sepConj_comm]
  exact pure_sepConj_left_iff

/-- Monotonicity of separation-logic existential quantification (`∃ₛ` / `sepExists`). -/
theorem sepExists_mono {α : Sort _} {Φ Ψ : α → SepProp} (h : ∀ x, Φ x ⊢ Ψ x) :
    (∃ₛ x, Φ x) ⊢ (∃ₛ x, Ψ x) :=
  sepExists_elim fun x => Entails.trans (h x) (sepExists_intro Ψ x)

/-- Congruence / extensionality for separation-logic existential quantification (`∃ₛ` / `sepExists`). -/
theorem sepExists_congr {α : Sort _} {Φ Ψ : α → SepProp} (h : ∀ x, Φ x = Ψ x) :
    (∃ₛ x, Φ x) = (∃ₛ x, Ψ x) :=
  Entails.antisymm
    (sepExists_mono fun x => Entails.of_eq (h x))
    (sepExists_mono fun x => Entails.of_eq (h x).symm)

/-- Monotonicity of separation-logic universal quantification (`∀ₛ` / `sepForall`). -/
theorem sepForall_mono {α : Sort _} {Φ Ψ : α → SepProp} (h : ∀ x, Φ x ⊢ Ψ x) :
    (∀ₛ x, Φ x) ⊢ (∀ₛ x, Ψ x) :=
  sepForall_intro fun x => Entails.trans (sepForall_elim Φ x) (h x)

/-- Reflexivity of magic wand (`-∗` / `sepImp`): `emp ⊢ (P -∗ P)`. -/
theorem sepImp_refl (P : SepProp) : emp ⊢ (P -∗ P) := by
  apply sepImp_intro
  rw [emp_sepConj]
  exact Entails.rfl

/-- Transitivity / vertical composition of magic wands (`-∗` / `sepImp`). -/
theorem sepImp_trans (P Q R : SepProp) :
    ((P -∗ Q) ∗ (Q -∗ R)) ⊢ (P -∗ R) := by
  apply sepImp_intro
  rw [sepConj_assoc, sepConj_comm (Q -∗ R) P, ← sepConj_assoc]
  exact Entails.trans
    (sepConj_mono_left (Q -∗ R) (sepImp_mp P Q))
    (sepImp_mp_symm Q R)

/-- Monadic bind for basic update / view shift (`|==>` / `bupd`). -/
theorem bupd_bind {P Q : SepProp} (h : P ⊢ |==> Q) :
    (|==> P) ⊢ (|==> Q) := by
  have h1 := bupd_mono h
  rwa [bupd_trans] at h1

/-- Frame left and right context assertions around a middle basic update / view shift (`|==>` / `bupd`). -/
theorem bupd_frame_mid {L P Q R : SepProp} (h : P ⊢ |==> Q) :
    (L ∗ P ∗ R) ⊢ |==> (L ∗ Q ∗ R) := by
  have h1 : (P ∗ R) ⊢ |==> (Q ∗ R) :=
    Entails.trans (sepConj_mono_left R h) (bupd_frame_r Q R)
  exact Entails.trans (sepConj_mono_right L h1) (bupd_frame_l L (Q ∗ R))

/-! ## Big Separating Conjunction (`sepBig`) -/

/-- Right-associated separating conjunction over a list of `SepProp`s. -/
@[expose] def sepBig : List SepProp → SepProp
  | [] => emp
  | P :: ps => P ∗ sepBig ps

/-- Big separating conjunction (`sepBig`) over the empty list simplifies to `emp`. -/
@[simp]
theorem sepBig_nil : sepBig [] = emp := rfl

/-- Unfold big separating conjunction (`sepBig`) over a cons list (`P :: ps`). -/
@[simp]
theorem sepBig_cons (P : SepProp) (ps : List SepProp) :
    sepBig (P :: ps) = (P ∗ sepBig ps) := rfl

/-- Big separating conjunction (`sepBig`) over a singleton list simplifies to its element. -/
@[simp]
theorem sepBig_singleton (P : SepProp) :
    sepBig [P] = P := by
  simp [sepBig]

/-- Split or combine big separating conjunction (`sepBig`) across list append (`++`). -/
theorem sepBig_append (ps qs : List SepProp) :
    sepBig (ps ++ qs) = (sepBig ps ∗ sepBig qs) := by
  induction ps with
  | nil => simp [sepBig]
  | cons P ps ih => simp [sepBig, ih, sepConj_assoc]

/-- Pointwise equality congruence for big separating conjunction (`sepBig`) over `List.map`. -/
theorem sepBig_map_congr {α : Type _} {xs : List α} {f g : α → SepProp}
    (h : ∀ x ∈ xs, f x = g x) :
    sepBig (xs.map f) = sepBig (xs.map g) := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp only [List.map_cons, sepBig_cons]
    rw [h x List.mem_cons_self, ih (fun y hy => h y (List.mem_cons_of_mem x hy))]

/-- Pointwise entailment monotonicity for big separating conjunction (`sepBig`) over `List.map`. -/
theorem sepBig_map_mono {α : Type _} {xs : List α} {f g : α → SepProp}
    (h : ∀ x ∈ xs, f x ⊢ g x) :
    sepBig (xs.map f) ⊢ sepBig (xs.map g) := by
  induction xs with
  | nil => exact Entails.rfl
  | cons x xs ih =>
    simp only [List.map_cons, sepBig_cons]
    exact sepConj_mono (h x List.mem_cons_self) (ih fun y hy => h y (List.mem_cons_of_mem x hy))

/-- Big separating conjunction (`sepBig`) of persistent assertions is persistent (`SepPersistent`). -/
theorem sepPersistent_sepBig {ps : List SepProp}
    (h : ∀ P ∈ ps, SepPersistent P) :
    SepPersistent (sepBig ps) := by
  induction ps with
  | nil => exact sepPersistent_emp
  | cons P ps ih =>
    have hp : SepPersistent P := h P List.mem_cons_self
    have hps : SepPersistent (sepBig ps) := ih fun Q hQ => h Q (List.mem_cons_of_mem P hQ)
    exact sepPersistent_sepConj P (sepBig ps)

/-- `sepBig` of `SepNoStop` assertions satisfies `SepNoStop`. -/
theorem sepNoStop_sepBig {ps : List SepProp}
    (h : ∀ P ∈ ps, SepNoStop P) :
    SepNoStop (sepBig ps) := by
  induction ps with
  | nil => exact sepNoStop_emp
  | cons P ps ih =>
    have hp : SepNoStop P := h P List.mem_cons_self
    have hps : SepNoStop (sepBig ps) := ih fun Q hQ => h Q (List.mem_cons_of_mem P hQ)
    exact sepNoStop_sepConj P (sepBig ps)

/-- `SepNoStop` instance for `sepBig (xs.map f)`. -/
instance instSepNoStopSepBigMap {α : Type _} (xs : List α) (f : α → SepProp)
    [hf : ∀ x, SepNoStop (f x)] : SepNoStop (sepBig (xs.map f)) :=
  sepNoStop_sepBig fun _ hmem => by
    obtain ⟨x, _, rfl⟩ := List.mem_map.mp hmem
    exact hf x

/-- Pull basic updates / view shifts (`|==>` / `bupd`) out of a big separating conjunction (`sepBig`). -/
theorem bupd_sepBig (ps : List SepProp) :
    sepBig (ps.map bupd) ⊢ |==> sepBig ps := by
  induction ps with
  | nil =>
    simp only [List.map_nil, sepBig_nil]
    exact bupd_intro emp
  | cons P ps ih =>
    simp only [List.map_cons, sepBig_cons]
    exact Entails.trans (sepConj_mono_right (|==> P) ih) (bupd_sepConj P (sepBig ps))

end Carbon
