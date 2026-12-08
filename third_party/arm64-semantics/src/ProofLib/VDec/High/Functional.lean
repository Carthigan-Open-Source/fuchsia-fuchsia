/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.High.Lens
public import ProofLib.VDec.Extract.StateBridge
public import ProofLib.ABI.RustRepr
public import ProofLib.Sep.Array
import ProofLib.Logic.SepProp
import ProofLib.Sep.Tactics

/-!
# Typed Functional ABI & Non-Separating Borrow Bridges (`VDec.High.Functional`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides high-level functional-mode proof combinators over `AtomSep`'s sealed
  `SepProp` and `VDec.Extract`:
  1. Non-separating read-only borrows `RO R P := ∃ F, R ⊢ P ∗ F` (supporting overlapping or
     aliased `&T` inputs such as `x.eq(&x)` via persistent `.discarded` shares without manual
     `Dfrac` splitting) and `dq`-parametric `structOwnRO`.
  2. Pointer validity `ValidPtr` and address-carrying slice borrows `StrRef` aligned with
     `Carbon.ABI.Rust.RustSliceOwn`.
  3. `AbiRepr` / `LawfulAbiRepr` typeclasses with scalar (`BitVec 8`..`BitVec 128`),
     `StructCodec`, and niche `Option StrRef` representations.
  4. `PartialInit α`, byte-level `outSliceOwn`, and typed `OutSliceRepr` for sound early-return
     and capacity out-slice specifications.
  5. Typed value-passing `AbiSpec` and `AbiCallOk` bridges (`functionalROAbiSpec`,
     `functionalMutAbiSpec`, `functionalMutRetAbiSpec`, `functionalSretAbiSpec`) lifting pure
     `StructA → StructB` specifications directly from `VDec.Extract` with zero `List RWRegion`
     exposure in caller contracts.
-/

public section

set_option autoImplicit false

namespace VDec.High

open Arm64 Arm64.Process Carbon Carbon.ABI.Rust VDec.Extract

/-! ## 1. Read-Only Struct Ownership (`roBytesOwn` / `structOwnRO`) & Non-Separating `RO` Borrows -/

/-- `dq`-parametric read-only byte-list ownership over `List (Option (BitVec 8))`:
    initialized bytes require `ptsTo base dq [b]`, while padding (`none`) bytes require `emp`. -/
@[expose] def roBytesOwnAux (dq : Dfrac) (base : BitVec 64) :
    List (Option (BitVec 8)) → SepProp
  | [] => emp
  | some b :: rest => ptsTo base dq [b] ∗ roBytesOwnAux dq (base + 1#64) rest
  | none :: rest => roBytesOwnAux dq (base + 1#64) rest

/-- `dq`-parametric read-only ownership of an optional-byte buffer with 64-bit length bound. -/
@[expose] def roBytesOwn (dq : Dfrac) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) : SepProp :=
  ⌜obs.length ≤ 2 ^ 64⌝ ∗ roBytesOwnAux dq base obs

/-- `dq`-parametric read-only ownership of a typed struct `s : S` at `base` via `StructCodec S`. -/
@[expose] def structOwnRO {S : Type} (c : StructCodec S) (dq : Dfrac)
    (base : BitVec 64) (s : S) : SepProp :=
  roBytesOwn dq base (c.encode s)

instance instSepPersistent_roBytesOwnAux_discarded (base : BitVec 64)
    (obs : List (Option (BitVec 8))) :
    SepPersistent (roBytesOwnAux .discarded base obs) := by
  induction obs generalizing base with
  | nil => unfold roBytesOwnAux; infer_instance
  | cons ob rest ih =>
    cases ob with
    | none => exact ih (base + 1#64)
    | some b =>
      haveI := ih (base + 1#64)
      unfold roBytesOwnAux
      infer_instance

instance instSepPersistent_roBytesOwn_discarded (base : BitVec 64)
    (obs : List (Option (BitVec 8))) :
    SepPersistent (roBytesOwn .discarded base obs) := by
  unfold roBytesOwn
  infer_instance

instance instSepPersistent_structOwnRO_discarded {S : Type} (c : StructCodec S)
    (base : BitVec 64) (s : S) :
    SepPersistent (structOwnRO c .discarded base s) := by
  unfold structOwnRO
  infer_instance

private theorem ptsTo_eq_roBytesOwnAux_map_some (dq : Dfrac) (base : BitVec 64)
    (bs : List (BitVec 8)) (h : bs.length ≤ 2 ^ 64) :
    ptsTo base dq bs = roBytesOwnAux dq base (bs.map some) := by
  induction bs generalizing base with
  | nil => simp [roBytesOwnAux]
  | cons b rest ih =>
    have hrest : rest.length ≤ 2 ^ 64 := by simp at h; omega
    have h1 : [b].length + rest.length ≤ 2 ^ 64 := by simp at h ⊢; omega
    rw [show b :: rest = [b] ++ rest from rfl, ptsTo_append h1]
    simp only [List.length_singleton]
    exact congrArg (ptsTo base dq [b] ∗ ·) (ih (base + 1#64) hrest)

/-- Convert `ptsTo base dq bs` into `roBytesOwn dq base (bs.map some)`. -/
theorem ptsTo_to_roBytesOwn (dq : Dfrac) (base : BitVec 64) (bs : List (BitVec 8)) :
    ptsTo base dq bs ⊢ roBytesOwn dq base (bs.map some) := by
  refine Entails.trans (extract_pers (ptsTo_length_le base dq bs)) ?_
  refine pure_sepConj_elim_left fun hlen => ?_
  exact pure_sepConj_intro_left (by simpa using hlen)
    (Entails.of_eq (ptsTo_eq_roBytesOwnAux_map_some dq base bs hlen))

/-- Recover `ptsTo base dq bs` from `roBytesOwn dq base (bs.map some)`. -/
theorem roBytesOwn_to_ptsTo (dq : Dfrac) (base : BitVec 64) (bs : List (BitVec 8)) :
    roBytesOwn dq base (bs.map some) ⊢ ptsTo base dq bs := by
  unfold roBytesOwn
  refine pure_sepConj_elim_left fun hlen => ?_
  rw [List.length_map] at hlen
  exact Entails.of_eq (ptsTo_eq_roBytesOwnAux_map_some dq base bs hlen).symm

private theorem rwBytesOwnAux_to_roBytesOwnAux (base : BitVec 64)
    (obs : List (Option (BitVec 8))) :
    rwBytesOwnAux base obs ⊢ roBytesOwnAux .full base obs := by
  induction obs generalizing base with
  | nil => exact Entails.refl _
  | cons ob rest ih =>
    cases ob with
    | some b => exact sepConj_mono_right _ (ih (base + 1#64))
    | none => exact Entails.trans (sepConj_elim_right _ _) (ih (base + 1#64))

/-- Weaken exclusive `rwBytesOwn` to full `roBytesOwn`, dropping padding bytes. -/
theorem rwBytesOwn_to_roBytesOwn (base : BitVec 64) (obs : List (Option (BitVec 8))) :
    rwBytesOwn base obs ⊢ roBytesOwn .full base obs :=
  sepConj_mono_right _ (rwBytesOwnAux_to_roBytesOwnAux base obs)

private theorem roBytesOwnAux_persist (dq : Dfrac) (base : BitVec 64)
    (obs : List (Option (BitVec 8))) :
    roBytesOwnAux dq base obs ⊢ |==> roBytesOwnAux .discarded base obs := by
  induction obs generalizing base with
  | nil => exact bupd_intro _
  | cons ob rest ih =>
    cases ob with
    | none => exact ih (base + 1#64)
    | some b =>
      exact Entails.trans (sepConj_mono (ptsTo_persist base dq [b]) (ih (base + 1#64)))
        (bupd_sepConj _ _)

/-- Freeze `roBytesOwn dq` into persistent `roBytesOwn .discarded` via `|==>`. -/
theorem roBytesOwn_persist (dq : Dfrac) (base : BitVec 64) (obs : List (Option (BitVec 8))) :
    roBytesOwn dq base obs ⊢ |==> roBytesOwn .discarded base obs :=
  Entails.trans (sepConj_mono_right _ (roBytesOwnAux_persist dq base obs)) (bupd_frame_l _ _)

/-- Weaken exclusive `structOwn` to full read-only `structOwnRO`. -/
theorem structOwn_to_structOwnRO_full {S : Type} (c : StructCodec S) (base : BitVec 64) (s : S) :
    structOwn c base s ⊢ structOwnRO c .full base s :=
  rwBytesOwn_to_roBytesOwn base (c.encode s)

/-- Freeze exclusive `structOwn` into persistent `structOwnRO c .discarded` via `|==>`. -/
theorem structOwn_to_structOwnRO_persist {S : Type} (c : StructCodec S)
    (base : BitVec 64) (s : S) :
    structOwn c base s ⊢ |==> structOwnRO c .discarded base s :=
  Entails.trans (structOwn_to_structOwnRO_full c base s) (roBytesOwn_persist .full base (c.encode s))

/-- Construct `structOwnRO` from `ptsTo base dq bs` when every encoded byte is initialized. -/
theorem structOwnRO_of_ptsTo {S : Type} (c : StructCodec S) (dq : Dfrac)
    (base : BitVec 64) (s : S) (bs : List (BitVec 8)) (h : c.encode s = bs.map some) :
    ptsTo base dq bs ⊢ structOwnRO c dq base s := by
  unfold structOwnRO
  rw [h]
  exact ptsTo_to_roBytesOwn dq base bs

/-- Recover `ptsTo base dq bs` from `structOwnRO` when every encoded byte is initialized. -/
theorem ptsTo_of_structOwnRO {S : Type} (c : StructCodec S) (dq : Dfrac)
    (base : BitVec 64) (s : S) (bs : List (BitVec 8)) (h : c.encode s = bs.map some) :
    structOwnRO c dq base s ⊢ ptsTo base dq bs := by
  unfold structOwnRO
  rw [h]
  exact roBytesOwn_to_ptsTo dq base bs

/-- `regionsOwn` distributes over list append. -/
theorem regionsOwn_append (r1 r2 : List SepRegion) :
    regionsOwn (r1 ++ r2) = (regionsOwn r1 ∗ regionsOwn r2) := by
  induction r1 with
  | nil => simp [regionsOwn]
  | cons r rest ih =>
    rcases r with ⟨base, dq, bs⟩
    simp only [List.cons_append, regionsOwn, ih, sepConj_assoc]

/-- `regionsOwn` is persistent whenever every region carries `Dfrac.discarded`. -/
theorem sepPersistent_regionsOwn_discarded {regs : List SepRegion}
    (h : ∀ r ∈ regs, r.2.1 = .discarded) :
    SepPersistent (regionsOwn regs) := by
  induction regs with
  | nil => unfold regionsOwn; infer_instance
  | cons r rest ih =>
    rcases r with ⟨base, dq, bs⟩
    have hdq : dq = .discarded := h (base, dq, bs) List.mem_cons_self
    subst hdq
    haveI := ih fun r' hr' => h r' (List.mem_cons_of_mem _ hr')
    unfold regionsOwn
    infer_instance

/-- Non-separating read-only borrow witness: `P` is readable inside the caller's ambient heap `R`
    without consuming or separating it from other `&T` borrows (so aliased calls like `x.eq(&x)`
    are valid without manual `Dfrac` splitting). -/
@[expose] def RO (R P : SepProp) : Prop :=
  ∃ F, R ⊢ P ∗ F

namespace RO

theorem refl (P : SepProp) : RO P P :=
  ⟨emp, by rw [sepConj_emp]; exact Entails.refl P⟩

theorem emp_right (R : SepProp) : RO R emp :=
  ⟨R, by rw [emp_sepConj]; exact Entails.refl R⟩

theorem mono_left {R₁ R₂ P : SepProp} (h : R₁ ⊢ R₂) (hro : RO R₂ P) : RO R₁ P :=
  let ⟨F, hF⟩ := hro; ⟨F, Entails.trans h hF⟩

theorem mono_right {R P Q : SepProp} (h : P ⊢ Q) (hro : RO R P) : RO R Q :=
  let ⟨F, hF⟩ := hro; ⟨F, Entails.trans hF (sepConj_mono_left F h)⟩

theorem of_sep_left (P Q : SepProp) : RO (P ∗ Q) P :=
  ⟨Q, Entails.refl _⟩

theorem of_sep_right (P Q : SepProp) : RO (P ∗ Q) Q :=
  ⟨P, by rw [sepConj_comm]; exact Entails.refl _⟩

theorem trans {R M P : SepProp} (h1 : RO R M) (h2 : RO M P) : RO R P := by
  obtain ⟨F₁, hF₁⟩ := h1
  obtain ⟨F₂, hF₂⟩ := h2
  refine ⟨F₂ ∗ F₁, Entails.trans hF₁ ?_⟩
  rw [← sepConj_assoc]
  exact sepConj_mono_left F₁ hF₂

/-- Duplicate an `RO` witness freely so the same `&T` borrow can be supplied to multiple
    read-only parameters (e.g. `x.eq(&x)`). -/
theorem dup {R P : SepProp} (h : RO R P) : RO R P ∧ RO R P := ⟨h, h⟩

/-- Project `RO R P` to direct affine entailment `R ⊢ P`. -/
theorem to_entails {R P : SepProp} (hro : RO R P) : R ⊢ P :=
  let ⟨F, hF⟩ := hro; Entails.trans hF (sepConj_elim_left P F)

/-- Eliminate `RO R P` into any entailment `R ⊢ Q` proved uniformly for all frames `F`. -/
theorem entails_elim {R P Q : SepProp} (hro : RO R P) (h : ∀ F, (P ∗ F) ⊢ Q) : R ⊢ Q :=
  let ⟨F, hF⟩ := hro; Entails.trans hF (h F)

/-- Construct `RO R P` from any entailment `R ⊢ P` into a persistent assertion `P`. -/
theorem of_persistent {R P : SepProp} [SepPersistent P] (h : R ⊢ P) : RO R P :=
  ⟨R, extract_pers h⟩

/-- Extract a persistent `RO`-borrowed resource `P` alongside the intact ambient heap `R`. -/
theorem extract_self {R P : SepProp} [SepPersistent P] (hro : RO R P) : R ⊢ P ∗ R :=
  extract_pers hro.to_entails

/-- Combine two `RO` borrows from the same ambient heap `R` when the first is persistent,
    even when `P` and `Q` overlap or alias identically. -/
theorem sep_persistent {R P Q : SepProp} [SepPersistent P]
    (hp : RO R P) (hq : RO R Q) : RO R (P ∗ Q) := by
  obtain ⟨F, hF⟩ := hq
  refine ⟨F, Entails.trans hp.extract_self ?_⟩
  rw [sepConj_assoc]
  exact sepConj_mono_right P hF

/-- Duplicate a persistent `RO`-borrowed resource into `RO R (P ∗ P)` for aliased `&T` calls
    such as `x.eq(&x)` without manual `Dfrac` splitting. -/
theorem dup_sep {R P : SepProp} [SepPersistent P] (hp : RO R P) : RO R (P ∗ P) :=
  hp.sep_persistent hp

/-- Construct `RO R (ptsTo addr .discarded bs)` directly from `R ⊢ ptsTo addr .discarded bs`. -/
theorem of_ptsTo_discarded {R : SepProp} {addr : BitVec 64} {bs : List (BitVec 8)}
    (h : R ⊢ ptsTo addr .discarded bs) : RO R (ptsTo addr .discarded bs) :=
  of_persistent h

/-- General `dq`-parametric constructor for `RO R (ptsTo addr dq bs)`. -/
theorem of_ptsTo_dq {R F : SepProp} {addr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (h : R ⊢ ptsTo addr dq bs ∗ F) : RO R (ptsTo addr dq bs) :=
  ⟨F, h⟩

/-- Project the prefix of a split `ptsTo` under `RO`. -/
theorem ptsTo_split_left {R : SepProp} {addr : BitVec 64} {dq : Dfrac}
    {bs1 bs2 : List (BitVec 8)} (h : bs1.length + bs2.length ≤ 2 ^ 64)
    (hro : RO R (ptsTo addr dq (bs1 ++ bs2))) : RO R (ptsTo addr dq bs1) := by
  rw [ptsTo_append h] at hro
  exact hro.trans (of_sep_left _ _)

/-- Project the suffix of a split `ptsTo` under `RO`. -/
theorem ptsTo_split_right {R : SepProp} {addr : BitVec 64} {dq : Dfrac}
    {bs1 bs2 : List (BitVec 8)} (h : bs1.length + bs2.length ≤ 2 ^ 64)
    (hro : RO R (ptsTo addr dq (bs1 ++ bs2))) :
    RO R (ptsTo (addr + BitVec.ofNat 64 bs1.length) dq bs2) := by
  rw [ptsTo_append h] at hro
  exact hro.trans (of_sep_right _ _)

/-- Construct `RO R (structOwnRO c .discarded base s)` from `R ⊢ structOwnRO c .discarded base s`. -/
theorem of_structOwn_discarded {S : Type} {R : SepProp} {c : StructCodec S}
    {base : BitVec 64} {s : S}
    (h : R ⊢ structOwnRO c .discarded base s) : RO R (structOwnRO c .discarded base s) :=
  of_persistent h

/-- General `dq`-parametric constructor for `RO R (structOwnRO c dq base s)`. -/
theorem of_structOwn_dq {S : Type} {R F : SepProp} {c : StructCodec S}
    {dq : Dfrac} {base : BitVec 64} {s : S}
    (h : R ⊢ structOwnRO c dq base s ∗ F) : RO R (structOwnRO c dq base s) :=
  ⟨F, h⟩

/-- Weaken an `RO`-borrowed exclusive `structOwn` into `structOwnRO c .full`. -/
theorem structOwn_to_ro {S : Type} {R : SepProp} {c : StructCodec S}
    {base : BitVec 64} {s : S}
    (hro : RO R (structOwn c base s)) : RO R (structOwnRO c .full base s) :=
  hro.mono_right (structOwn_to_structOwnRO_full c base s)

/-- Unwrap `RO R (structOwn c base s)` to `RO R (ptsTo base .full bs)` for initialized structs. -/
theorem structOwn_to_ptsTo {S : Type} {R : SepProp} {c : StructCodec S}
    {base : BitVec 64} {s : S} {bs : List (BitVec 8)}
    (h : c.encode s = bs.map some) (hro : RO R (structOwn c base s)) :
    RO R (ptsTo base .full bs) :=
  hro.mono_right (ptsTo_of_structOwn c base s bs h)

/-- Wrap `RO R (ptsTo base .full bs)` as `RO R (structOwn c base s)` for initialized structs. -/
theorem structOwn_of_ptsTo {S : Type} {R : SepProp} {c : StructCodec S}
    {base : BitVec 64} {s : S} {bs : List (BitVec 8)}
    (h : c.encode s = bs.map some) (hro : RO R (ptsTo base .full bs)) :
    RO R (structOwn c base s) :=
  hro.mono_right (VDec.High.structOwn_of_ptsTo c base s bs h)

/-- Unwrap `RO R (structOwnRO c dq base s)` to `RO R (ptsTo base dq bs)` for initialized structs. -/
theorem structOwnRO_to_ptsTo {S : Type} {R : SepProp} {c : StructCodec S}
    {dq : Dfrac} {base : BitVec 64} {s : S} {bs : List (BitVec 8)}
    (h : c.encode s = bs.map some) (hro : RO R (structOwnRO c dq base s)) :
    RO R (ptsTo base dq bs) :=
  hro.mono_right (ptsTo_of_structOwnRO c dq base s bs h)

/-- Wrap `RO R (ptsTo base dq bs)` as `RO R (structOwnRO c dq base s)` for initialized structs. -/
theorem of_ptsTo_to_structOwnRO {S : Type} {R : SepProp} {c : StructCodec S}
    {dq : Dfrac} {base : BitVec 64} {s : S} {bs : List (BitVec 8)}
    (h : c.encode s = bs.map some) (hro : RO R (ptsTo base dq bs)) :
    RO R (structOwnRO c dq base s) :=
  hro.mono_right (structOwnRO_of_ptsTo c dq base s bs h)

/-- Lift per-region `RO` witnesses over a list of `.discarded` regions into `RO R (regionsOwn regs)`. -/
theorem of_regionsOwn_discarded {R : SepProp} {regs : List SepRegion}
    (hdq : ∀ r ∈ regs, r.2.1 = .discarded)
    (hmem : ∀ r ∈ regs, RO R (ptsTo r.1 r.2.1 r.2.2)) :
    RO R (regionsOwn regs) := by
  induction regs with
  | nil => exact emp_right R
  | cons r rest ih =>
    rcases r with ⟨base, dq, bs⟩
    have hq : dq = .discarded := hdq (base, dq, bs) List.mem_cons_self
    subst hq
    have hhead : RO R (ptsTo base .discarded bs) := hmem (base, .discarded, bs) List.mem_cons_self
    have htail : RO R (regionsOwn rest) :=
      ih (fun r' hr' => hdq r' (List.mem_cons_of_mem _ hr'))
        (fun r' hr' => hmem r' (List.mem_cons_of_mem _ hr'))
    exact hhead.sep_persistent htail

end RO

/-! ## 2. `ValidPtr` & `StrRef` -/

/-- Pointer validity: non-null and non-wrapping over `[p, p + n)`.
    Supports niche `Option<&T>` decoding and affine pointer-bump bounds. -/
@[expose] def ValidPtr (p : BitVec 64) (n : Nat) : Prop :=
  p ≠ 0#64 ∧ p.toNat + n < 2 ^ 64

namespace ValidPtr

theorem ne_zero {p : BitVec 64} {n : Nat} (h : ValidPtr p n) : p ≠ 0#64 := h.1

theorem no_wrap {p : BitVec 64} {n : Nat} (h : ValidPtr p n) : p.toNat + n < 2 ^ 64 := h.2

theorem toNat_pos {p : BitVec 64} {n : Nat} (h : ValidPtr p n) : 0 < p.toNat :=
  Nat.pos_iff_ne_zero.mpr fun hz => h.1 (BitVec.eq_of_toNat_eq (by simpa using hz))

theorem mono {p : BitVec 64} {m n : Nat} (h : ValidPtr p n) (hmn : m ≤ n) : ValidPtr p m :=
  ⟨h.1, by have := h.2; omega⟩

theorem toNat_add {p : BitVec 64} {n k : Nat} (h : ValidPtr p n) (hk : k ≤ n) :
    (p + BitVec.ofNat 64 k).toNat = p.toNat + k := by
  have hlt : p.toNat + n < 2 ^ 64 := h.2
  rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega),
      Nat.mod_eq_of_lt (by omega)]

theorem add_ne_zero {p : BitVec 64} {n k : Nat} (h : ValidPtr p n) (hk : k ≤ n) :
    p + BitVec.ofNat 64 k ≠ 0#64 := by
  intro heq
  have hpos := h.toNat_pos
  have hadd := h.toNat_add hk
  have hz : (p + BitVec.ofNat 64 k).toNat = 0 := by rw [heq]; rfl
  omega

theorem subslice {p : BitVec 64} {n off m : Nat} (h : ValidPtr p n) (hm : off + m ≤ n) :
    ValidPtr (p + BitVec.ofNat 64 off) m := by
  refine ⟨h.add_ne_zero (by omega), ?_⟩
  rw [h.toNat_add (by omega)]
  have := h.2
  omega

/-- Construct `ValidPtr` from a canonical non-null user virtual-address bound (`≤ USER_VA_LIMIT`). -/
theorem of_user_va {p : BitVec 64} {n : Nat}
    (hne : p ≠ 0#64) (hva : p.toNat + n ≤ USER_VA_LIMIT) :
    ValidPtr p n :=
  ⟨hne, by unfold USER_VA_LIMIT at hva; omega⟩

/-- Niche `Option` pointer decoding: a valid pointer is never null. -/
theorem option_niche_some {p : BitVec 64} {n : Nat} (h : ValidPtr p n) :
    (if p == 0#64 then none else some p) = some p := by
  have hbeq : (p == 0#64) = false := beq_false_of_ne h.1
  simp [hbeq]

end ValidPtr

/-- Address-carrying fat pointer representation for borrowed `&str` / `&[u8]` values. -/
structure StrRef where
  addr : BitVec 64
  len  : BitVec 64
  deriving DecidableEq, Repr

namespace StrRef

/-- Pure validity predicate for a `StrRef` backing `bs`, matching `Carbon.ABI.Rust.RustSliceOwn`. -/
@[expose] def valid (r : StrRef) (bs : List (BitVec 8)) : Prop :=
  r.addr ≠ 0#64 ∧ r.addr.toNat + bs.length ≤ USER_VA_LIMIT ∧ bs.length = r.len.toNat

/-- Ownership of the bytes referenced by `r : StrRef`, aligned with `Carbon.ABI.Rust.RustSliceOwn`. -/
@[expose] def own (dq : Dfrac) (r : StrRef) (bs : List (BitVec 8)) : SepProp :=
  RustSliceOwn dq r.addr r.len bs

theorem own_eq_valid_ptsTo (dq : Dfrac) (r : StrRef) (bs : List (BitVec 8)) :
    StrRef.own dq r bs = (⌜StrRef.valid r bs⌝ ∗ ptsTo r.addr dq bs) := rfl

theorem valid_to_validPtr {r : StrRef} {bs : List (BitVec 8)} (h : StrRef.valid r bs) :
    ValidPtr r.addr bs.length :=
  ValidPtr.of_user_va h.1 h.2.1

theorem own_to_valid (dq : Dfrac) (r : StrRef) (bs : List (BitVec 8)) :
    StrRef.own dq r bs ⊢ ⌜StrRef.valid r bs⌝ :=
  sepConj_elim_left _ _

instance instSepPersistent_own_discarded (r : StrRef) (bs : List (BitVec 8)) :
    SepPersistent (StrRef.own .discarded r bs) := by
  unfold StrRef.own
  infer_instance

/-- Split a `StrRef.own` slice at byte index `k ≤ bs.length`. -/
theorem own_split {dq : Dfrac} {r : StrRef} {bs : List (BitVec 8)}
    (k : Nat) (hk : k ≤ bs.length) :
    StrRef.own dq r bs ⊢
      (StrRef.own dq ⟨r.addr, BitVec.ofNat 64 k⟩ (bs.take k) ∗
       StrRef.own dq ⟨r.addr + BitVec.ofNat 64 k, BitVec.ofNat 64 (bs.length - k)⟩ (bs.drop k)) :=
  RustSliceOwn.split k hk

/-- Extract an arbitrary read-only subslice from a `.discarded` `StrRef.own`. -/
theorem own_subslice_discarded {r : StrRef} {bs : List (BitVec 8)}
    (off subLen : Nat) (hsub : off + subLen ≤ bs.length) :
    StrRef.own .discarded r bs ⊢
      StrRef.own .discarded ⟨r.addr + BitVec.ofNat 64 off, BitVec.ofNat 64 subLen⟩
        ((bs.drop off).take subLen) :=
  RustSliceOwn.subslice_discarded off subLen hsub

end StrRef

/-! ## 3. `AbiRepr` & `LawfulAbiRepr` -/

/-- Typed ABI representation connecting a pure Lean value `α` to its AArch64 memory footprint,
    with sound reclamation back to `ptsToUninit p size` via `|==>`. -/
class AbiRepr (α : Type) where
  size : Nat
  own : BitVec 64 → α → SepProp
  valid : α → Prop := fun _ => True
  to_uninit : ∀ p v, valid v → own p v ⊢ |==> ptsToUninit p size

/-- Non-vacuity refinement of `AbiRepr`: every valid value `v : α` is realizable from a concrete
    `size`-byte buffer `bs`, ruling out vacuous instances such as `own _ _ := ⌜False⌝`. -/
class LawfulAbiRepr (α : Type) extends AbiRepr α where
  of_bytes : ∀ p v, valid v → ∃ bs : List (BitVec 8), bs.length = size ∧ (ptsTo p .full bs ⊢ own p v)

instance instAbiReprU8 : AbiRepr (BitVec 8) where
  size := 1
  own p v := ptsToU8 p .full v
  to_uninit p v _ := ptsTo_uninit_of_full p [v]

instance instAbiReprU16 : AbiRepr (BitVec 16) where
  size := 2
  own p v := ptsToU16 p .full v
  to_uninit p v _ := by
    have h := ptsTo_uninit_of_full p (leBytes16 v)
    simpa [ptsToU16, length_leBytes16] using h

instance instAbiReprU32 : AbiRepr (BitVec 32) where
  size := 4
  own p v := ptsToU32 p .full v
  to_uninit p v _ := by
    have h := ptsTo_uninit_of_full p (leBytes32 v)
    simpa [ptsToU32, length_leBytes32] using h

instance instAbiReprU64 : AbiRepr (BitVec 64) where
  size := 8
  own p v := ptsToU64 p .full v
  to_uninit p v _ := by
    have h := ptsTo_uninit_of_full p (leBytes64 v)
    simpa [ptsToU64, length_leBytes64] using h

instance instAbiReprU128 : AbiRepr (BitVec 128) where
  size := 16
  own p v := ptsToU128 p .full v
  to_uninit p v _ := by
    have h := ptsTo_uninit_of_full p (leBytes128 v)
    simpa [ptsToU128, length_leBytes128] using h

instance instLawfulAbiReprU8 : LawfulAbiRepr (BitVec 8) where
  toAbiRepr := instAbiReprU8
  of_bytes _ v _ := ⟨[v], rfl, Entails.refl _⟩

instance instLawfulAbiReprU16 : LawfulAbiRepr (BitVec 16) where
  toAbiRepr := instAbiReprU16
  of_bytes _ v _ := ⟨leBytes16 v, length_leBytes16 v, Entails.refl _⟩

instance instLawfulAbiReprU32 : LawfulAbiRepr (BitVec 32) where
  toAbiRepr := instAbiReprU32
  of_bytes _ v _ := ⟨leBytes32 v, length_leBytes32 v, Entails.refl _⟩

instance instLawfulAbiReprU64 : LawfulAbiRepr (BitVec 64) where
  toAbiRepr := instAbiReprU64
  of_bytes _ v _ := ⟨leBytes64 v, length_leBytes64 v, Entails.refl _⟩

instance instLawfulAbiReprU128 : LawfulAbiRepr (BitVec 128) where
  toAbiRepr := instAbiReprU128
  of_bytes _ v _ := ⟨leBytes128 v, length_leBytes128 v, Entails.refl _⟩

/-- Bridge any `StructCodec S` into `AbiRepr S` using `structOwn` and `rwBytesOwn_to_ptsToUninit`. -/
@[instance_reducible, expose] def StructCodec.toAbiRepr {S : Type} (c : StructCodec S) : AbiRepr S where
  size := c.size
  own := structOwn c
  valid := fun _ => True
  to_uninit p s _ := by
    have h := rwBytesOwn_to_ptsToUninit p (c.encode s)
    rwa [c.encode_len s] at h

/-- Bridge any fully-initialized `StructCodec S` into `LawfulAbiRepr S`. -/
@[instance_reducible, expose] def StructCodec.toLawfulAbiRepr {S : Type} (c : StructCodec S)
    (hinit : ∀ s, ∃ bs : List (BitVec 8), c.encode s = bs.map some) :
    LawfulAbiRepr S where
  toAbiRepr := c.toAbiRepr
  of_bytes p s _ := by
    obtain ⟨bs, hbs⟩ := hinit s
    have hlen : bs.length = c.size := by
      have := c.encode_len s
      rw [hbs, List.length_map] at this
      exact this
    exact ⟨bs, hlen, structOwn_of_ptsTo c p s bs hbs⟩

/-- Convenience `LawfulAbiRepr S` for codecs built with `StructCodec.ofBytes`. -/
@[instance_reducible, expose] def StructCodec.toLawfulAbiRepr_ofBytes {S : Type} (size : Nat)
    (decode : List (BitVec 8) → Option S) (encode : S → List (BitVec 8))
    (encode_len : ∀ s, (encode s).length = size)
    (decode_encode : ∀ s, decode (encode s) = some s) :
    LawfulAbiRepr S :=
  (StructCodec.ofBytes size decode encode encode_len decode_encode).toLawfulAbiRepr
    (fun s => ⟨encode s, rfl⟩)

/-- Niche memory representation for `Option StrRef` (`Option<&str>` / `Option<&[u8]>`):
    - `none`: null pointer at `p` plus uninitialized 8-byte payload at `p + 8`.
    - `some r`: non-null pointer `r.addr` at `p` and length `r.len` at `p + 8`. -/
@[expose] def OptionStrRefRepr (p : BitVec 64) : Option StrRef → SepProp
  | none => ptsTo p .full (leBytes64 0#64) ∗ ptsToUninit (p + 8#64) 8
  | some r =>
      ⌜r.addr ≠ 0#64⌝ ∗
        ptsTo p .full (leBytes64 r.addr) ∗ ptsTo (p + 8#64) .full (leBytes64 r.len)

/-- Pure validity predicate for `Option StrRef` niche encoding. -/
@[expose] def OptionStrRefValid : Option StrRef → Prop
  | none => True
  | some r => r.addr ≠ 0#64

/-- Reclaim `OptionStrRefRepr p v` back into `ptsToUninit p 16` via `|==>`. -/
theorem optionStrRefRepr_to_ptsToUninit (p : BitVec 64) (v : Option StrRef) :
    OptionStrRefRepr p v ⊢ |==> ptsToUninit p 16 := by
  cases v with
  | none =>
    unfold OptionStrRefRepr
    have hsplit : ptsToUninit p 16 = (ptsToUninit p 8 ∗ ptsToUninit (p + 8#64) 8) :=
      ptsToUninit_add (addr := p) (m := 8) (n := 8) (by decide)
    rw [hsplit]
    have h0 : ptsTo p .full (leBytes64 0#64) ⊢ |==> ptsToUninit p 8 := by
      simpa [length_leBytes64] using ptsTo_uninit_of_full p (leBytes64 0#64)
    exact Entails.trans (sepConj_mono_left _ h0) (bupd_frame_r _ _)
  | some r =>
    unfold OptionStrRefRepr
    refine pure_sepConj_elim_left fun _ => ?_
    have hsplit : ptsToUninit p 16 = (ptsToUninit p 8 ∗ ptsToUninit (p + 8#64) 8) :=
      ptsToUninit_add (addr := p) (m := 8) (n := 8) (by decide)
    rw [hsplit]
    have h0 : ptsTo p .full (leBytes64 r.addr) ⊢ |==> ptsToUninit p 8 := by
      simpa [length_leBytes64] using ptsTo_uninit_of_full p (leBytes64 r.addr)
    have h1 : ptsTo (p + 8#64) .full (leBytes64 r.len) ⊢ |==> ptsToUninit (p + 8#64) 8 := by
      simpa [length_leBytes64] using ptsTo_uninit_of_full (p + 8#64) (leBytes64 r.len)
    exact Entails.trans (sepConj_mono h0 h1) (bupd_sepConj _ _)

/-- `AbiRepr` instance for niche-encoded `Option StrRef`. -/
instance optionStrRefAbiRepr : AbiRepr (Option StrRef) where
  size := 16
  own := OptionStrRefRepr
  valid := OptionStrRefValid
  to_uninit p v _ := optionStrRefRepr_to_ptsToUninit p v

/-- Relational two-word discharge for `Option StrRef` via `|==>`:
    - When `v = none`, any payload word `w1` is forgotten into `ptsToUninit (p + 8#64) 8`.
    - When `v = some r`, requires `w0 = r.addr`, `w1 = r.len`, and `r.addr ≠ 0#64`. -/
theorem optionStrRefRepr_of_words_bupd {p w0 w1 : BitVec 64} {v : Option StrRef}
    (h : match v with
      | none => w0 = 0#64
      | some r => w0 = r.addr ∧ w1 = r.len ∧ r.addr ≠ 0#64) :
    (ptsTo p .full (leBytes64 w0) ∗ ptsTo (p + 8#64) .full (leBytes64 w1)) ⊢
      |==> OptionStrRefRepr p v := by
  cases v with
  | none =>
    subst h
    unfold OptionStrRefRepr
    have h1 : ptsTo (p + 8#64) .full (leBytes64 w1) ⊢ |==> ptsToUninit (p + 8#64) 8 := by
      simpa [length_leBytes64] using ptsTo_uninit_of_full (p + 8#64) (leBytes64 w1)
    exact Entails.trans (sepConj_mono_right _ h1) (bupd_frame_l _ _)
  | some r =>
    rcases h with ⟨rfl, rfl, hne⟩
    unfold OptionStrRefRepr
    exact Entails.trans (pure_sepConj_intro_left hne (Entails.refl _)) (bupd_intro _)

/-- Non-vacuity witness for `Option StrRef` via `|==>`. -/
theorem optionStrRefRepr_of_bytes_bupd (p : BitVec 64) (v : Option StrRef)
    (hval : OptionStrRefValid v) :
    ∃ bs : List (BitVec 8), bs.length = 16 ∧ (ptsTo p .full bs ⊢ |==> OptionStrRefRepr p v) := by
  cases v with
  | none =>
    refine ⟨leBytes64 0#64 ++ leBytes64 0#64, by simp, ?_⟩
    rw [ptsTo_append (by simp)]
    simp only [length_leBytes64]
    exact optionStrRefRepr_of_words_bupd (v := none) rfl
  | some r =>
    refine ⟨leBytes64 r.addr ++ leBytes64 r.len, by simp, ?_⟩
    rw [ptsTo_append (by simp)]
    simp only [length_leBytes64]
    exact optionStrRefRepr_of_words_bupd (v := some r) ⟨rfl, rfl, hval⟩

/-! ## 4. `PartialInit α` & `OutSliceRepr` -/

/-- Partial initialization state for out/`sret` buffers so early-return paths never unsoundly
    assume full initialization. -/
inductive PartialInit (α : Type) where
  | full (v : α)
  | uninit
  | raw (bs : List (BitVec 8))

namespace PartialInit

/-- Ownership predicate for a `PartialInit α` buffer at `p`. -/
@[expose] def own {α : Type} [R : AbiRepr α] (p : BitVec 64) : PartialInit α → SepProp
  | .full v => R.own p v
  | .uninit => ptsToUninit p R.size
  | .raw bs => ⌜bs.length = R.size⌝ ∗ ptsTo p .full bs

/-- Pure validity predicate for a `PartialInit α` value. -/
@[expose] def valid {α : Type} [R : AbiRepr α] : PartialInit α → Prop
  | .full v => R.valid v
  | .uninit => True
  | .raw bs => bs.length = R.size

/-- Reclaim any valid `PartialInit α` buffer back into `ptsToUninit p R.size` via `|==>`. -/
theorem to_uninit {α : Type} [R : AbiRepr α] (p : BitVec 64) (pi : PartialInit α)
    (hval : PartialInit.valid pi) :
    PartialInit.own p pi ⊢ |==> ptsToUninit p R.size := by
  cases pi with
  | full v => exact R.to_uninit p v hval
  | uninit => exact bupd_intro _
  | raw bs =>
    unfold PartialInit.own
    refine pure_sepConj_elim_left fun hlen => ?_
    rw [← hlen]
    exact ptsTo_uninit_of_full p bs

/-- Collapse a `PartialInit α` back into `R.own p v` when proved fully initialized. -/
theorem collapse_full {α : Type} [R : AbiRepr α] {p : BitVec 64} {pi : PartialInit α} {v : α}
    (hfull : pi = .full v) :
    PartialInit.own p pi = R.own p v := by
  subst hfull; rfl

/-- Inject `ptsToUninit p R.size` into `PartialInit.own p .uninit`. -/
theorem of_uninit {α : Type} [R : AbiRepr α] (p : BitVec 64) :
    ptsToUninit p R.size ⊢ PartialInit.own p (.uninit : PartialInit α) :=
  Entails.refl _

/-- Inject `R.own p v` into `PartialInit.own p (.full v)`. -/
theorem of_full {α : Type} [R : AbiRepr α] (p : BitVec 64) (v : α) :
    R.own p v ⊢ PartialInit.own p (.full v) :=
  Entails.refl _

/-- Inject a raw `R.size`-byte `ptsTo` into `PartialInit.own p (.raw bs)`. -/
theorem of_raw {α : Type} [R : AbiRepr α] (p : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length = R.size) :
    ptsTo p .full bs ⊢ PartialInit.own (α := α) p (.raw bs) :=
  pure_sepConj_intro_left hlen (Entails.refl _)

instance instAbiRepr {α : Type} [R : AbiRepr α] : AbiRepr (PartialInit α) where
  size := R.size
  own := PartialInit.own
  valid := PartialInit.valid
  to_uninit := PartialInit.to_uninit

end PartialInit

/-- Byte-level capacity out-slice ownership: initialized prefix `init` at `p` followed by
    `cap - init.length` uninitialized tail bytes at `p + init.length`. -/
@[expose] def outSliceOwn (p : BitVec 64) (cap : Nat) (init : List (BitVec 8)) : SepProp :=
  ptsTo p .full init ∗ ptsToUninit (p + BitVec.ofNat 64 init.length) (cap - init.length)

/-- Reclaim a byte-level `outSliceOwn p cap init` (`init.length ≤ cap`) back into
    `ptsToUninit p cap` via `|==>`. -/
theorem outSliceOwn_to_ptsToUninit (p : BitVec 64) (cap : Nat) (init : List (BitVec 8))
    (hle : init.length ≤ cap) :
    outSliceOwn p cap init ⊢ |==> ptsToUninit p cap := by
  unfold outSliceOwn
  by_cases hinit : init = []
  · subst hinit
    simp only [ptsTo_nil, List.length_nil, Nat.sub_zero, BitVec.add_zero]
    rw [emp_sepConj]
    exact bupd_intro _
  · by_cases htail : cap - init.length = 0
    · have heq : init.length = cap := by omega
      rw [htail, ptsToUninit_zero, sepConj_emp, ← heq]
      exact ptsTo_uninit_of_full p init
    · have hpos : 0 < cap - init.length := by omega
      have h1 : ptsTo p .full init ⊢
          ⌜p.toNat + init.length ≤ USER_VA_LIMIT⌝ ∗ ptsTo p .full init :=
        extract_pers (ptsTo_va_bound hinit)
      have h2 : ptsToUninit (p + BitVec.ofNat 64 init.length) (cap - init.length) ⊢
          ⌜(p + BitVec.ofNat 64 init.length).toNat + (cap - init.length) ≤ USER_VA_LIMIT⌝ ∗
            ptsToUninit (p + BitVec.ofNat 64 init.length) (cap - init.length) :=
        extract_pers (ptsToUninit_va_bound hpos)
      refine Entails.trans (sepConj_mono h1 h2) ?_
      rw [sepConj_assoc]
      refine pure_sepConj_elim_left fun hva1 => ?_
      rw [sepConj_left_comm]
      refine pure_sepConj_elim_left fun hva2 => ?_
      have hcap : init.length + (cap - init.length) ≤ 2 ^ 64 := by
        unfold USER_VA_LIMIT at hva1 hva2
        have hadd : (p + BitVec.ofNat 64 init.length).toNat = p.toNat + init.length := by
          rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt (by omega),
              Nat.mod_eq_of_lt (by omega)]
        omega
      have hsum : init.length + (cap - init.length) = cap := by omega
      have hsplit : ptsToUninit p cap =
          (ptsToUninit p init.length ∗
            ptsToUninit (p + BitVec.ofNat 64 init.length) (cap - init.length)) := by
        have h := ptsToUninit_add (addr := p) hcap
        rwa [hsum] at h
      rw [hsplit]
      exact Entails.trans (sepConj_mono_left _ (ptsTo_uninit_of_full p init)) (bupd_frame_r _ _)

/-- An empty byte-level out-slice equals `ptsToUninit p cap`. -/
theorem outSliceOwn_empty (p : BitVec 64) (cap : Nat) :
    outSliceOwn p cap [] = ptsToUninit p cap := by
  unfold outSliceOwn
  simp only [ptsTo_nil, List.length_nil, Nat.sub_zero, BitVec.add_zero, emp_sepConj]

/-- A full byte-level out-slice (`init.length = cap`) equals `ptsTo p .full init`. -/
theorem outSliceOwn_full (p : BitVec 64) (cap : Nat) (init : List (BitVec 8))
    (hfull : init.length = cap) :
    outSliceOwn p cap init = ptsTo p .full init := by
  unfold outSliceOwn
  have hsub : cap - init.length = 0 := by omega
  rw [hsub, ptsToUninit_zero, sepConj_emp]

/-- Typed capacity out-slice representation: `xs` initialized elements (`xs.length ≤ cap`) encoded
    at `stride` bytes each via `PtsToArray`, followed by an uninitialized tail of
    `stride * (cap - xs.length)` bytes. -/
@[expose] def OutSliceRepr {α : Type} (stride : Nat) (encode : α → List (BitVec 8))
    (base : BitVec 64) (cap : Nat) (xs : List α) : SepProp :=
  ⌜xs.length ≤ cap⌝ ∗
    PtsToArray base .full stride encode xs ∗
    ptsToUninit (base + BitVec.ofNat 64 (stride * xs.length)) (stride * (cap - xs.length))

namespace OutSliceRepr

/-- Reclaim a typed `OutSliceRepr` back into `ptsToUninit base (stride * cap)` via `|==>`. -/
theorem to_ptsToUninit {α : Type} (stride : Nat) (encode : α → List (BitVec 8))
    (base : BitVec 64) (cap : Nat) (xs : List α)
    (henc : ∀ x ∈ xs, (encode x).length = stride)
    (hcap : stride * cap ≤ 2 ^ 64) :
    OutSliceRepr stride encode base cap xs ⊢ |==> ptsToUninit base (stride * cap) := by
  unfold OutSliceRepr
  refine pure_sepConj_elim_left fun hle => ?_
  have hlen : stride * xs.length + stride * (cap - xs.length) = stride * cap := by
    rw [← Nat.mul_add, Nat.add_sub_of_le hle]
  have h264 : stride * xs.length ≤ 2 ^ 64 := by
    have := Nat.mul_le_mul_left stride hle
    omega
  rw [← hlen, ptsToUninit_add (by omega)]
  exact Entails.trans
    (sepConj_mono_left _ (PtsToArray_to_ptsToUninit henc h264))
    (bupd_frame_r _ _)

/-- Construct an empty `OutSliceRepr` directly from `ptsToUninit base (stride * cap)`. -/
theorem empty {α : Type} (stride : Nat) (encode : α → List (BitVec 8))
    (base : BitVec 64) (cap : Nat) :
    ptsToUninit base (stride * cap) ⊢ OutSliceRepr stride encode base cap [] := by
  unfold OutSliceRepr
  refine pure_sepConj_intro_left (Nat.zero_le cap) ?_
  simp only [PtsToArray_nil, emp_sepConj, List.length_nil, Nat.mul_zero,
    BitVec.add_zero, Nat.sub_zero]
  exact Entails.refl _

/-- Collapse a full `OutSliceRepr` (`xs.length = cap`) into `PtsToArray base .full stride encode xs`. -/
theorem full {α : Type} (stride : Nat) (encode : α → List (BitVec 8))
    (base : BitVec 64) (cap : Nat) (xs : List α) (hfull : xs.length = cap) :
    OutSliceRepr stride encode base cap xs ⊢ PtsToArray base .full stride encode xs := by
  unfold OutSliceRepr
  refine pure_sepConj_elim_left fun _ => ?_
  have hsub : cap - xs.length = 0 := by omega
  rw [hsub, Nat.mul_zero, ptsToUninit_zero, sepConj_emp]
  exact Entails.refl _

end OutSliceRepr

/-! ## 5. Typed Value-Passing `AbiSpec` & `AbiCallOk` Bridges -/

/-- General context-aware `bupd` consequence rule for `AbiCallOk` with an arbitrary invariant
    frame `R`: duplicates persistent `ctx` into the precondition, frames `R` across the call,
    and permits a frame-preserving basic update (`|==>`) in the postcondition. -/
theorem abiCallOk_conseq_bupd_frame_ctx
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {spec target : AbiSpec} (R : SepProp)
    (hneed : spec.stackNeed ≤ target.stackNeed)
    (hpre : ∀ rb, ctx ∗ target.pre rb ⊢ spec.pre rb ∗ R)
    (hpost : ∀ rb rb', spec.post rb rb' ∗ R ⊢ |==> target.post rb rb')
    (hok : AbiCallOk onExit entry ctx spec) :
    AbiCallOk onExit entry ctx target := by
  intro rb cap hsp hcap
  have hbase := Reaches.frame R (hok rb cap hsp (Nat.le_trans hneed hcap))
  have hpre' :
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ target.pre rb) ⊢
      ((ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ spec.pre rb) ∗ R) := by
    refine Entails.trans (Entails.of_eq (pers_dup_left ctx _)) ?_
    refine Entails.trans (Entails.of_eq (by sep_perm :
      (ctx ∗ ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ target.pre rb) =
      (ctx ∗ regsOwn rb ∗ StackBelow rb.sp cap ∗ (ctx ∗ target.pre rb)))) ?_
    refine Entails.trans
      (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpre rb)))) ?_
    exact Entails.of_eq (by sep_perm)
  refine Reaches.trans (Reaches.mono_pre hpre' hbase) fun pc' => ?_
  have hstep :
      ((⌜pc' = rb.x30⌝ ∗ ∃ₛ rb', ⌜CalleeSavedPreserved rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ spec.post rb rb') ∗ R) ⊢
      |==> (⌜pc' = rb.x30⌝ ∗ ∃ₛ rb', ⌜CalleeSavedPreserved rb rb'⌝ ∗
          regsOwn rb' ∗ StackBelow rb.sp cap ∗ target.post rb rb') := by
    rw [sepConj_assoc, sepExists_sepConj_left]
    have hinner : ∀ rb' : MachineRegs,
        ((⌜CalleeSavedPreserved rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
            spec.post rb rb') ∗ R) ⊢
        |==> (⌜CalleeSavedPreserved rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
            target.post rb rb') := by
      intro rb'
      refine Entails.trans (Entails.of_eq (by sep_perm :
        ((⌜CalleeSavedPreserved rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
            spec.post rb rb') ∗ R) =
        (⌜CalleeSavedPreserved rb rb'⌝ ∗ regsOwn rb' ∗ StackBelow rb.sp cap ∗
            (spec.post rb rb' ∗ R)))) ?_
      refine Entails.trans
        (sepConj_mono_right _ (sepConj_mono_right _ (sepConj_mono_right _ (hpost rb rb')))) ?_
      refine Entails.trans (sepConj_mono_right _ (sepConj_mono_right _ (bupd_frame_l _ _))) ?_
      refine Entails.trans (sepConj_mono_right _ (bupd_frame_l _ _)) ?_
      exact bupd_frame_l _ _
    refine Entails.trans (sepConj_mono_right _ (sepExists_mono hinner)) ?_
    exact Entails.trans (sepConj_mono_right _ (bupd_sepExists _)) (bupd_frame_l _ _)
  exact Reaches.bupd_left hstep (Reaches.refl_post onExit pc'
    (fun pc' => ⌜pc' = rb.x30⌝ ∗ ∃ₛ rb', ⌜CalleeSavedPreserved rb rb'⌝ ∗
      regsOwn rb' ∗ StackBelow rb.sp cap ∗ target.post rb rb'))

/-! ### Read-Only Functional `AbiSpec` (`functionalROAbiSpec`) -/

/-- Typed read-only `AbiSpec` parameterized by an ambient read-only heap `R` (containing one or
    more `&T` borrows, possibly aliased via `RO`) and returning `retFn rb` in `x0` while preserving
    `R` verbatim. -/
@[expose] def functionalROAbiSpec (stackNeed : Nat)
    (preP : MachineRegs → Prop)
    (R : SepProp)
    (retFn : MachineRegs → BitVec 64) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ R
  post := fun rb rb' => ⌜rb'.x0 = retFn rb⌝ ∗ R

theorem functionalROAbiSpec_frameX16 {stackNeed : Nat}
    {preP : MachineRegs → Prop} {R : SepProp} {retFn : MachineRegs → BitVec 64}
    (hpre : ∀ rb v, preP { rb with x16 := v } = preP rb)
    (hret : ∀ rb v, retFn { rb with x16 := v } = retFn rb) :
    (functionalROAbiSpec stackNeed preP R retFn).FrameX16 :=
  ⟨fun rb v => by simp [functionalROAbiSpec, hpre rb v],
   fun rb _ v => by simp [functionalROAbiSpec, hret rb v]⟩

theorem functionalROAbiSpec_frameX30 {stackNeed : Nat}
    {preP : MachineRegs → Prop} {R : SepProp} {retFn : MachineRegs → BitVec 64}
    (hpre : ∀ rb v, preP { rb with x30 := v } = preP rb)
    (hret : ∀ rb v, retFn { rb with x30 := v } = retFn rb) :
    (functionalROAbiSpec stackNeed preP R retFn).FrameX30 :=
  ⟨fun rb v => by simp [functionalROAbiSpec, hpre rb v],
   fun rb _ v => by simp [functionalROAbiSpec, hret rb v]⟩

/-- Lift a `VDec.Extract.pureAbiSpec` `AbiCallOk` judgment into `functionalROAbiSpec` using
    non-separating `RO` borrows over persistent `regionsOwn (regsOf rb)` (e.g., all `.discarded`
    regions via `sepPersistent_regionsOwn_discarded`). Supports overlapping/aliased `&T` inputs
    such as `x.eq(&x)` without manual `Dfrac` splitting. -/
theorem abiCallOk_functionalRO
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed targetStackNeed : Nat}
    {preP preP' : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {R : SepProp}
    {retFn : MachineRegs → BitVec 64}
    (hneed : stackNeed ≤ targetStackNeed)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hpers : ∀ rb, preP rb → SepPersistent (regionsOwn (regsOf rb)))
    (hro : ∀ rb, preP rb → RO (ctx ∗ R) (regionsOwn (regsOf rb)))
    (hok : AbiCallOk onExit entry ctx (pureAbiSpec stackNeed preP' regsOf retFn)) :
    AbiCallOk onExit entry ctx (functionalROAbiSpec targetStackNeed preP R retFn) := by
  refine abiCallOk_conseq_bupd_frame_ctx R hneed ?_ ?_ hok
  · intro rb
    simp only [functionalROAbiSpec, pureAbiSpec]
    rw [sepConj_left_comm]
    refine pure_sepConj_elim_left fun hp => ?_
    haveI := hpers rb hp
    have hextract : (ctx ∗ R) ⊢ regionsOwn (regsOf rb) ∗ (ctx ∗ R) := (hro rb hp).extract_self
    refine Entails.trans hextract ?_
    rw [sepConj_assoc]
    refine pure_sepConj_intro_left (hpreP rb hp) ?_
    exact sepConj_mono_right _ (sepConj_elim_right ctx R)
  · intro rb rb'
    simp only [functionalROAbiSpec, pureAbiSpec]
    rw [sepConj_assoc]
    refine Entails.trans (sepConj_mono_right _ (sepConj_elim_right (regionsOwn (regsOf rb)) R)) ?_
    exact bupd_intro _

/-- Non-persistent exact-split variant of `abiCallOk_functionalRO`: lifts `pureAbiSpec` into
    `functionalROAbiSpec` for exclusive/fractional (`dq = .full` / `.own q`) read-only borrows
    when `R` splits cleanly into `regionsOwn (regsOf rb) ∗ F`. -/
theorem abiCallOk_functionalRO_of_split
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {stackNeed targetStackNeed : Nat}
    {preP preP' : MachineRegs → Prop}
    {regsOf : MachineRegs → List SepRegion}
    {R F : SepProp}
    {retFn : MachineRegs → BitVec 64}
    (hneed : stackNeed ≤ targetStackNeed)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hsplit : ∀ rb, preP rb → (ctx ∗ R) ⊢ regionsOwn (regsOf rb) ∗ F)
    (hjoin : ∀ rb, (regionsOwn (regsOf rb) ∗ F) ⊢ R)
    (hok : AbiCallOk onExit entry ctx (pureAbiSpec stackNeed preP' regsOf retFn)) :
    AbiCallOk onExit entry ctx (functionalROAbiSpec targetStackNeed preP R retFn) := by
  refine abiCallOk_conseq_bupd_frame_ctx F hneed ?_ ?_ hok
  · intro rb
    simp only [functionalROAbiSpec, pureAbiSpec]
    rw [sepConj_left_comm]
    refine pure_sepConj_elim_left fun hp => ?_
    refine Entails.trans (hsplit rb hp) ?_
    rw [sepConj_assoc]
    exact pure_sepConj_intro_left (hpreP rb hp) (Entails.refl _)
  · intro rb rb'
    simp only [functionalROAbiSpec, pureAbiSpec]
    rw [sepConj_assoc]
    exact Entails.trans (sepConj_mono_right _ (hjoin rb)) (bupd_intro _)

/-! ### In-Place `&mut S` Functional `AbiSpec` (`functionalMutAbiSpec` / `functionalMutRetAbiSpec`) -/

/-- Typed value-passing `AbiSpec` for an in-place `&mut S` transform `f : S → S` on the struct
    at `ptrOf rb` (typically `rb.x0`), with zero `List RWRegion` exposure in caller contracts.
    Additional shared read-only inputs live in `R`, separated from `&mut S` by `∗`. -/
@[expose] def functionalMutAbiSpec {S : Type} (c : StructCodec S) (stackNeed : Nat)
    (ptrOf : MachineRegs → BitVec 64)
    (s : S)
    (preP : MachineRegs → Prop)
    (R : SepProp)
    (f : S → S) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ structOwn c (ptrOf rb) s ∗ R
  post := fun rb _ => structOwn c (ptrOf rb) (f s) ∗ R

theorem functionalMutAbiSpec_frameX16 {S : Type} {c : StructCodec S} {stackNeed : Nat}
    {ptrOf : MachineRegs → BitVec 64} {s : S} {preP : MachineRegs → Prop}
    {R : SepProp} {f : S → S}
    (hptr : ∀ rb v, ptrOf { rb with x16 := v } = ptrOf rb)
    (hpre : ∀ rb v, preP { rb with x16 := v } = preP rb) :
    (functionalMutAbiSpec c stackNeed ptrOf s preP R f).FrameX16 :=
  ⟨fun rb v => by simp [functionalMutAbiSpec, hptr rb v, hpre rb v],
   fun rb _ v => by simp [functionalMutAbiSpec, hptr rb v]⟩

theorem functionalMutAbiSpec_frameX30 {S : Type} {c : StructCodec S} {stackNeed : Nat}
    {ptrOf : MachineRegs → BitVec 64} {s : S} {preP : MachineRegs → Prop}
    {R : SepProp} {f : S → S}
    (hptr : ∀ rb v, ptrOf { rb with x30 := v } = ptrOf rb)
    (hpre : ∀ rb v, preP { rb with x30 := v } = preP rb) :
    (functionalMutAbiSpec c stackNeed ptrOf s preP R f).FrameX30 :=
  ⟨fun rb v => by simp [functionalMutAbiSpec, hptr rb v, hpre rb v],
   fun rb _ v => by simp [functionalMutAbiSpec, hptr rb v]⟩

/-- Lift a `VDec.Extract.stateVoidAbiSpec` `AbiCallOk` judgment with general `bupd` post-cleanup
    into `functionalMutAbiSpec`. -/
theorem abiCallOk_functionalMut_bupd {S : Type}
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {c : StructCodec S} {stackNeed targetStackNeed : Nat}
    {ptrOf : MachineRegs → BitVec 64} {s : S}
    {preP preP' : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {rwOut : MachineRegs → List RWRegion}
    {R : SepProp} {f : S → S}
    (hneed : stackNeed ≤ targetStackNeed)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hpers : ∀ rb, preP rb → SepPersistent (regionsOwn (roOf rb)))
    (hro : ∀ rb, preP rb → RO (ctx ∗ R) (regionsOwn (roOf rb)))
    (hpost : ∀ rb, rwRegionsOwn (rwOut rb) ⊢ |==> structOwn c (ptrOf rb) (f s))
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP' roOf (fun rb => [(ptrOf rb, c.encode s)]) rwOut)) :
    AbiCallOk onExit entry ctx (functionalMutAbiSpec c targetStackNeed ptrOf s preP R f) := by
  refine abiCallOk_conseq_bupd_frame_ctx R hneed ?_ ?_ hok
  · intro rb
    simp only [functionalMutAbiSpec, stateVoidAbiSpec]
    rw [sepConj_left_comm]
    refine pure_sepConj_elim_left fun hp => ?_
    haveI := hpers rb hp
    have hro' : (ctx ∗ R) ⊢ regionsOwn (roOf rb) ∗ R :=
      Entails.trans (hro rb hp).extract_self (sepConj_mono_right _ (sepConj_elim_right ctx R))
    have hmut : structOwn c (ptrOf rb) s ⊢ rwRegionsOwn [(ptrOf rb, c.encode s)] :=
      structOwn_to_rwRegionsOwn_singleton c (ptrOf rb) s
    refine Entails.trans (Entails.of_eq (by sep_perm :
      (ctx ∗ structOwn c (ptrOf rb) s ∗ R) = (structOwn c (ptrOf rb) s ∗ (ctx ∗ R)))) ?_
    refine Entails.trans (sepConj_mono hmut hro') ?_
    rw [sepConj_assoc]
    refine pure_sepConj_intro_left (hpreP rb hp) ?_
    exact Entails.of_eq (by sep_perm)
  · intro rb _
    simp only [functionalMutAbiSpec, stateVoidAbiSpec]
    refine Entails.trans (sepConj_mono_left R (sepConj_elim_left _ _)) ?_
    refine Entails.trans (sepConj_mono_left R (hpost rb)) ?_
    exact bupd_frame_r _ _

/-- Lift a `VDec.Extract.stateVoidAbiSpec` `AbiCallOk` judgment directly into
    `functionalMutAbiSpec` when `rwOut rb = [(ptrOf rb, c.encode (f s))]`. -/
theorem abiCallOk_functionalMut {S : Type}
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {c : StructCodec S} {stackNeed targetStackNeed : Nat}
    {ptrOf : MachineRegs → BitVec 64} {s : S}
    {preP preP' : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {R : SepProp} {f : S → S}
    (hneed : stackNeed ≤ targetStackNeed)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hpers : ∀ rb, preP rb → SepPersistent (regionsOwn (roOf rb)))
    (hro : ∀ rb, preP rb → RO (ctx ∗ R) (regionsOwn (roOf rb)))
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP' roOf
        (fun rb => [(ptrOf rb, c.encode s)])
        (fun rb => [(ptrOf rb, c.encode (f s))]))) :
    AbiCallOk onExit entry ctx (functionalMutAbiSpec c targetStackNeed ptrOf s preP R f) :=
  abiCallOk_functionalMut_bupd hneed hpreP hpers hro
    (fun rb => Entails.trans (rwRegionsOwn_singleton_to_structOwn c (ptrOf rb) (f s)) (bupd_intro _))
    hok

/-- Typed value-passing `AbiSpec` for an in-place `&mut S` transform `f : S → S` that also returns
    a scalar `retFn rb` in `x0`. -/
@[expose] def functionalMutRetAbiSpec {S : Type} (c : StructCodec S) (stackNeed : Nat)
    (ptrOf : MachineRegs → BitVec 64)
    (s : S)
    (preP : MachineRegs → Prop)
    (R : SepProp)
    (retFn : MachineRegs → BitVec 64)
    (f : S → S) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb => ⌜preP rb⌝ ∗ structOwn c (ptrOf rb) s ∗ R
  post := fun rb rb' => ⌜rb'.x0 = retFn rb⌝ ∗ structOwn c (ptrOf rb) (f s) ∗ R

theorem functionalMutRetAbiSpec_frameX16 {S : Type} {c : StructCodec S} {stackNeed : Nat}
    {ptrOf : MachineRegs → BitVec 64} {s : S} {preP : MachineRegs → Prop}
    {R : SepProp} {retFn : MachineRegs → BitVec 64} {f : S → S}
    (hptr : ∀ rb v, ptrOf { rb with x16 := v } = ptrOf rb)
    (hpre : ∀ rb v, preP { rb with x16 := v } = preP rb)
    (hret : ∀ rb v, retFn { rb with x16 := v } = retFn rb) :
    (functionalMutRetAbiSpec c stackNeed ptrOf s preP R retFn f).FrameX16 :=
  ⟨fun rb v => by simp [functionalMutRetAbiSpec, hptr rb v, hpre rb v],
   fun rb _ v => by simp [functionalMutRetAbiSpec, hptr rb v, hret rb v]⟩

theorem functionalMutRetAbiSpec_frameX30 {S : Type} {c : StructCodec S} {stackNeed : Nat}
    {ptrOf : MachineRegs → BitVec 64} {s : S} {preP : MachineRegs → Prop}
    {R : SepProp} {retFn : MachineRegs → BitVec 64} {f : S → S}
    (hptr : ∀ rb v, ptrOf { rb with x30 := v } = ptrOf rb)
    (hpre : ∀ rb v, preP { rb with x30 := v } = preP rb)
    (hret : ∀ rb v, retFn { rb with x30 := v } = retFn rb) :
    (functionalMutRetAbiSpec c stackNeed ptrOf s preP R retFn f).FrameX30 :=
  ⟨fun rb v => by simp [functionalMutRetAbiSpec, hptr rb v, hpre rb v],
   fun rb _ v => by simp [functionalMutRetAbiSpec, hptr rb v, hret rb v]⟩

/-- Lift a `VDec.Extract.stateAbiSpec` `AbiCallOk` judgment into `functionalMutRetAbiSpec`. -/
theorem abiCallOk_functionalMutRet {S : Type}
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {c : StructCodec S} {stackNeed targetStackNeed : Nat}
    {ptrOf : MachineRegs → BitVec 64} {s : S}
    {preP preP' : MachineRegs → Prop}
    {roOf : MachineRegs → List SepRegion}
    {R : SepProp} {retFn : MachineRegs → BitVec 64} {f : S → S}
    (hneed : stackNeed ≤ targetStackNeed)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hpers : ∀ rb, preP rb → SepPersistent (regionsOwn (roOf rb)))
    (hro : ∀ rb, preP rb → RO (ctx ∗ R) (regionsOwn (roOf rb)))
    (hok : AbiCallOk onExit entry ctx
      (stateAbiSpec stackNeed preP' roOf
        (fun rb => [(ptrOf rb, c.encode s)])
        retFn
        (fun rb => [(ptrOf rb, c.encode (f s))]))) :
    AbiCallOk onExit entry ctx (functionalMutRetAbiSpec c targetStackNeed ptrOf s preP R retFn f) := by
  refine abiCallOk_conseq_bupd_frame_ctx R hneed ?_ ?_ hok
  · intro rb
    simp only [functionalMutRetAbiSpec, stateAbiSpec]
    rw [sepConj_left_comm]
    refine pure_sepConj_elim_left fun hp => ?_
    haveI := hpers rb hp
    have hro' : (ctx ∗ R) ⊢ regionsOwn (roOf rb) ∗ R :=
      Entails.trans (hro rb hp).extract_self (sepConj_mono_right _ (sepConj_elim_right ctx R))
    have hmut : structOwn c (ptrOf rb) s ⊢ rwRegionsOwn [(ptrOf rb, c.encode s)] :=
      structOwn_to_rwRegionsOwn_singleton c (ptrOf rb) s
    refine Entails.trans (Entails.of_eq (by sep_perm :
      (ctx ∗ structOwn c (ptrOf rb) s ∗ R) = (structOwn c (ptrOf rb) s ∗ (ctx ∗ R)))) ?_
    refine Entails.trans (sepConj_mono hmut hro') ?_
    rw [sepConj_assoc]
    refine pure_sepConj_intro_left (hpreP rb hp) ?_
    exact Entails.of_eq (by sep_perm)
  · intro rb rb'
    simp only [functionalMutRetAbiSpec, stateAbiSpec]
    have hret : rwRegionsOwn [(ptrOf rb, c.encode (f s))] ⊢ structOwn c (ptrOf rb) (f s) :=
      rwRegionsOwn_singleton_to_structOwn c (ptrOf rb) (f s)
    refine Entails.trans (Entails.of_eq (by sep_perm :
      ((⌜rb'.x0 = retFn rb⌝ ∗ rwRegionsOwn [(ptrOf rb, c.encode (f s))] ∗
          regionsOwn (roOf rb)) ∗ R) =
      (⌜rb'.x0 = retFn rb⌝ ∗ (rwRegionsOwn [(ptrOf rb, c.encode (f s))] ∗
          regionsOwn (roOf rb)) ∗ R))) ?_
    refine Entails.trans (sepConj_mono_right _ (sepConj_mono_left R (sepConj_elim_left _ _))) ?_
    refine Entails.trans (sepConj_mono_right _ (sepConj_mono_left R hret)) ?_
    exact bupd_intro _

/-! ### Pure `&S1 → sret S2` Functional `AbiSpec` (`functionalSretAbiSpec`) -/

/-- Typed value-passing `AbiSpec` for a pure struct-to-struct (`&S1 → sret S2`) function
    `f : S1 → S2` reading `s1 : S1` at `inPtrOf rb` (with arbitrary share `dq : Dfrac`) and
    initializing an uninitialized `c2.size`-byte output buffer at `outPtrOf rb` (typically `rb.x8`
    for AAPCS64 `sret`, or `rb.x0` for C out-parameters) to `f s1`. -/
@[expose] def functionalSretAbiSpec {S1 S2 : Type}
    (c1 : StructCodec S1) (c2 : StructCodec S2) (stackNeed : Nat)
    (inPtrOf outPtrOf : MachineRegs → BitVec 64)
    (dq : Dfrac) (s1 : S1)
    (preP : MachineRegs → Prop)
    (R : SepProp)
    (f : S1 → S2) : AbiSpec where
  stackNeed := stackNeed
  pre := fun rb =>
    ⌜preP rb⌝ ∗ structOwnRO c1 dq (inPtrOf rb) s1 ∗ ptsToUninit (outPtrOf rb) c2.size ∗ R
  post := fun rb _ =>
    structOwnRO c1 dq (inPtrOf rb) s1 ∗ structOwn c2 (outPtrOf rb) (f s1) ∗ R

theorem functionalSretAbiSpec_frameX16 {S1 S2 : Type}
    {c1 : StructCodec S1} {c2 : StructCodec S2} {stackNeed : Nat}
    {inPtrOf outPtrOf : MachineRegs → BitVec 64} {dq : Dfrac} {s1 : S1}
    {preP : MachineRegs → Prop} {R : SepProp} {f : S1 → S2}
    (hin : ∀ rb v, inPtrOf { rb with x16 := v } = inPtrOf rb)
    (hout : ∀ rb v, outPtrOf { rb with x16 := v } = outPtrOf rb)
    (hpre : ∀ rb v, preP { rb with x16 := v } = preP rb) :
    (functionalSretAbiSpec c1 c2 stackNeed inPtrOf outPtrOf dq s1 preP R f).FrameX16 :=
  ⟨fun rb v => by simp [functionalSretAbiSpec, hin rb v, hout rb v, hpre rb v],
   fun rb _ v => by simp [functionalSretAbiSpec, hin rb v, hout rb v]⟩

theorem functionalSretAbiSpec_frameX30 {S1 S2 : Type}
    {c1 : StructCodec S1} {c2 : StructCodec S2} {stackNeed : Nat}
    {inPtrOf outPtrOf : MachineRegs → BitVec 64} {dq : Dfrac} {s1 : S1}
    {preP : MachineRegs → Prop} {R : SepProp} {f : S1 → S2}
    (hin : ∀ rb v, inPtrOf { rb with x30 := v } = inPtrOf rb)
    (hout : ∀ rb v, outPtrOf { rb with x30 := v } = outPtrOf rb)
    (hpre : ∀ rb v, preP { rb with x30 := v } = preP rb) :
    (functionalSretAbiSpec c1 c2 stackNeed inPtrOf outPtrOf dq s1 preP R f).FrameX30 :=
  ⟨fun rb v => by simp [functionalSretAbiSpec, hin rb v, hout rb v, hpre rb v],
   fun rb _ v => by simp [functionalSretAbiSpec, hin rb v, hout rb v]⟩

/-- Lift a `VDec.Extract.stateVoidAbiSpec` `AbiCallOk` judgment (e.g. from
    `liftFnAtom_extractState_sret_void_sound`) with general `bupd` post-cleanup into
    `functionalSretAbiSpec`. -/
theorem abiCallOk_functionalSret_bupd {S1 S2 : Type}
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {c1 : StructCodec S1} {c2 : StructCodec S2} {stackNeed targetStackNeed : Nat}
    {inPtrOf outPtrOf : MachineRegs → BitVec 64}
    {dq : Dfrac} {s1 : S1} {bs1 : List (BitVec 8)}
    {preP preP' : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {rwOut : MachineRegs → List RWRegion}
    {R : SepProp} {f : S1 → S2}
    (hneed : stackNeed ≤ targetStackNeed)
    (hinit : c1.encode s1 = bs1.map some)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hpers : ∀ rb, preP rb → SepPersistent (regionsOwn (extraRo rb)))
    (hro : ∀ rb, preP rb → RO (ctx ∗ R) (regionsOwn (extraRo rb)))
    (hpost : ∀ rb, rwRegionsOwn (rwOut rb) ⊢ |==> structOwn c2 (outPtrOf rb) (f s1))
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP'
        (fun rb => (inPtrOf rb, dq, bs1) :: extraRo rb)
        (fun rb => [(outPtrOf rb, List.replicate c2.size none)])
        rwOut)) :
    AbiCallOk onExit entry ctx
      (functionalSretAbiSpec c1 c2 targetStackNeed inPtrOf outPtrOf dq s1 preP R f) := by
  refine abiCallOk_conseq_bupd_frame_ctx R hneed ?_ ?_ hok
  · intro rb
    simp only [functionalSretAbiSpec, stateVoidAbiSpec, regionsOwn, rwRegionsOwn, sepConj_emp]
    rw [sepConj_left_comm]
    refine pure_sepConj_elim_left fun hp => ?_
    haveI := hpers rb hp
    have hro' : (ctx ∗ R) ⊢ regionsOwn (extraRo rb) ∗ R :=
      Entails.trans (hro rb hp).extract_self (sepConj_mono_right _ (sepConj_elim_right ctx R))
    have hin : structOwnRO c1 dq (inPtrOf rb) s1 ⊢ ptsTo (inPtrOf rb) dq bs1 :=
      ptsTo_of_structOwnRO c1 dq (inPtrOf rb) s1 bs1 hinit
    have hout : ptsToUninit (outPtrOf rb) c2.size ⊢
        rwBytesOwn (outPtrOf rb) (List.replicate c2.size none) :=
      ptsToUninit_to_rwBytesOwn (outPtrOf rb) c2.size
    refine Entails.trans (Entails.of_eq (by sep_perm :
      (ctx ∗ structOwnRO c1 dq (inPtrOf rb) s1 ∗ ptsToUninit (outPtrOf rb) c2.size ∗ R) =
      (ptsToUninit (outPtrOf rb) c2.size ∗ structOwnRO c1 dq (inPtrOf rb) s1 ∗ (ctx ∗ R)))) ?_
    refine Entails.trans (sepConj_mono hout (sepConj_mono hin hro')) ?_
    rw [sepConj_assoc]
    refine pure_sepConj_intro_left (hpreP rb hp) ?_
    exact Entails.of_eq (by sep_perm)
  · intro rb _
    simp only [functionalSretAbiSpec, stateVoidAbiSpec, regionsOwn]
    have hinBack : ptsTo (inPtrOf rb) dq bs1 ⊢ structOwnRO c1 dq (inPtrOf rb) s1 :=
      structOwnRO_of_ptsTo c1 dq (inPtrOf rb) s1 bs1 hinit
    refine Entails.trans (Entails.of_eq (by sep_perm :
      ((rwRegionsOwn (rwOut rb) ∗ (ptsTo (inPtrOf rb) dq bs1 ∗ regionsOwn (extraRo rb))) ∗ R) =
      ((ptsTo (inPtrOf rb) dq bs1 ∗ regionsOwn (extraRo rb)) ∗
        rwRegionsOwn (rwOut rb) ∗ R))) ?_
    refine Entails.trans (sepConj_mono_left _ (sepConj_elim_left _ _)) ?_
    refine Entails.trans (sepConj_mono hinBack (sepConj_mono_left R (hpost rb))) ?_
    refine Entails.trans (sepConj_mono_right _ (bupd_frame_r _ _)) ?_
    exact bupd_frame_l _ _

/-- Lift a `VDec.Extract.stateVoidAbiSpec` `AbiCallOk` judgment (e.g. from
    `liftFnAtom_extractState_sret_void_sound`) directly into `functionalSretAbiSpec` when
    `rwOut rb = [(outPtrOf rb, c2.encode (f s1))]`. -/
theorem abiCallOk_functionalSret {S1 S2 : Type}
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {c1 : StructCodec S1} {c2 : StructCodec S2} {stackNeed targetStackNeed : Nat}
    {inPtrOf outPtrOf : MachineRegs → BitVec 64}
    {dq : Dfrac} {s1 : S1} {bs1 : List (BitVec 8)}
    {preP preP' : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {R : SepProp} {f : S1 → S2}
    (hneed : stackNeed ≤ targetStackNeed)
    (hinit : c1.encode s1 = bs1.map some)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hpers : ∀ rb, preP rb → SepPersistent (regionsOwn (extraRo rb)))
    (hro : ∀ rb, preP rb → RO (ctx ∗ R) (regionsOwn (extraRo rb)))
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP'
        (fun rb => (inPtrOf rb, dq, bs1) :: extraRo rb)
        (fun rb => [(outPtrOf rb, List.replicate c2.size none)])
        (fun rb => [(outPtrOf rb, c2.encode (f s1))]))) :
    AbiCallOk onExit entry ctx
      (functionalSretAbiSpec c1 c2 targetStackNeed inPtrOf outPtrOf dq s1 preP R f) :=
  abiCallOk_functionalSret_bupd hneed hinit hpreP hpers hro
    (fun rb => Entails.trans (rwRegionsOwn_singleton_to_structOwn c2 (outPtrOf rb) (f s1))
      (bupd_intro _))
    hok

/-- `RO`-borrowed `&S1 → sret S2` corollary: when `&S1` lives inside the ambient read-only heap `R`
    as a `.discarded` `RO` borrow, callers need not split `&S1` out of `R` at all. -/
theorem abiCallOk_functionalSret_ro {S1 S2 : Type}
    {onExit : ProcessOutcome → Prop} {entry : BitVec 64} {ctx : SepProp} [SepPersistent ctx]
    {c1 : StructCodec S1} {c2 : StructCodec S2} {stackNeed targetStackNeed : Nat}
    {inPtrOf outPtrOf : MachineRegs → BitVec 64}
    {s1 : S1} {bs1 : List (BitVec 8)}
    {preP preP' : MachineRegs → Prop}
    {extraRo : MachineRegs → List SepRegion}
    {R : SepProp} {f : S1 → S2}
    (hneed : stackNeed ≤ targetStackNeed)
    (hinit : c1.encode s1 = bs1.map some)
    (hpreP : ∀ rb, preP rb → preP' rb)
    (hroIn : ∀ rb, preP rb → RO (ctx ∗ R) (structOwnRO c1 .discarded (inPtrOf rb) s1))
    (hpers : ∀ rb, preP rb → SepPersistent (regionsOwn (extraRo rb)))
    (hroExtra : ∀ rb, preP rb → RO (ctx ∗ R) (regionsOwn (extraRo rb)))
    (hok : AbiCallOk onExit entry ctx
      (stateVoidAbiSpec stackNeed preP'
        (fun rb => (inPtrOf rb, .discarded, bs1) :: extraRo rb)
        (fun rb => [(outPtrOf rb, List.replicate c2.size none)])
        (fun rb => [(outPtrOf rb, c2.encode (f s1))]))) :
    AbiCallOk onExit entry ctx
      { stackNeed := targetStackNeed
        pre := fun rb => ⌜preP rb⌝ ∗ ptsToUninit (outPtrOf rb) c2.size ∗ R
        post := fun rb _ => structOwn c2 (outPtrOf rb) (f s1) ∗ R } := by
  have hsret := abiCallOk_functionalSret (dq := .discarded) hneed hinit hpreP hpers hroExtra hok
  refine abiCallOk_conseq_bupd_frame_ctx
    (spec := functionalSretAbiSpec c1 c2 targetStackNeed inPtrOf outPtrOf .discarded s1 preP R f)
    emp (Nat.le_refl targetStackNeed) ?_ ?_ hsret
  · intro rb
    simp only [functionalSretAbiSpec, sepConj_emp]
    rw [sepConj_left_comm]
    refine pure_sepConj_elim_left fun hp => ?_
    have hin : (ctx ∗ R) ⊢ structOwnRO c1 .discarded (inPtrOf rb) s1 ∗ R :=
      Entails.trans (hroIn rb hp).extract_self (sepConj_mono_right _ (sepConj_elim_right ctx R))
    refine Entails.trans (Entails.of_eq (by sep_perm :
      (ctx ∗ ptsToUninit (outPtrOf rb) c2.size ∗ R) =
      (ptsToUninit (outPtrOf rb) c2.size ∗ (ctx ∗ R)))) ?_
    refine Entails.trans (sepConj_mono_right _ hin) ?_
    refine pure_sepConj_intro_left hp ?_
    exact Entails.of_eq (by sep_perm)
  · intro rb _
    simp only [functionalSretAbiSpec, sepConj_emp]
    exact Entails.trans
      (sepConj_elim_right (structOwnRO c1 .discarded (inPtrOf rb) s1)
        (structOwn c2 (outPtrOf rb) (f s1) ∗ R))
      (bupd_intro _)

end VDec.High

end
